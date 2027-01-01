use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Utc};

use super::measure::{self, Measured, Sample};
use super::model::{
    AccountView, Candidate, Decision, History, Mode, ParallelView, Pick, PickRequest, PoolView,
    Problem, ProblemCode, StateView,
};
use super::pyramid::{self, HARNESS_INSTANCE, ModelNames, Pyramid};
use super::rules::{self, Assessment, Entry, PoolInput, Settings};
use super::sources::{self, Account, Pool, Sources};
use super::store::Store;
use crate::homes::Layout;

const SAMPLE_DAYS: i64 = 14;
const MAX_PENDING_SAMPLES: usize = 100_000;
const MAX_DECISIONS: usize = 200;
const WRITE_RETRY_SECONDS: u64 = 30;
const DATABASE_MESSAGE: &str = "database is not reachable";

pub struct Setup {
    pub pyramid_path: PathBuf,
    pub effort_defaults_path: Option<PathBuf>,
    pub names: ModelNames,
    pub quota_urls: Vec<String>,
    pub state_path: PathBuf,
    pub switcher_store: PathBuf,
    pub user_home: PathBuf,
}

#[derive(Default)]
struct Inner {
    accounts: Vec<Account>,
    running: HashMap<String, u32>,
    settings: HashMap<String, Settings>,
    settings_known: bool,
    marked: HashSet<String>,
    measured: Measured,
    samples: VecDeque<Sample>,
    pending: Vec<Sample>,
    latest_sample: HashMap<(String, String, String), DateTime<Utc>>,
    history_loaded: bool,
    problems: BTreeMap<(ProblemCode, Option<String>), Problem>,
    blocked_roles: BTreeMap<String, DateTime<Utc>>,
    database_causes: BTreeMap<&'static str, String>,
    decisions: VecDeque<Decision>,
}

impl Inner {
    fn settings_of(&self, instance_id: &str) -> Settings {
        self.settings.get(instance_id).cloned().unwrap_or_default()
    }

    fn approved(&self, instance_id: &str) -> bool {
        self.settings_known && self.settings_of(instance_id).approved()
    }

    fn adopt_settings(&mut self, loaded: HashMap<String, Settings>) {
        let seen: Vec<String> = self
            .settings
            .iter()
            .filter(|(_, settings)| settings.seen_subscription)
            .map(|(id, _)| id.clone())
            .collect();
        self.settings = loaded;
        self.settings_known = true;
        for id in seen {
            self.settings.entry(id).or_default().seen_subscription = true;
        }
    }

    fn running_of(&self, instance_id: &str) -> u32 {
        self.running.get(instance_id).copied().unwrap_or(0)
    }

    fn set_problem(&mut self, code: ProblemCode, instance_id: Option<&str>, message: &str) {
        let key = (code, instance_id.map(str::to_owned));
        let since = self.problems.get(&key).map_or_else(Utc::now, |p| p.since);
        self.problems.insert(
            key.clone(),
            Problem {
                code,
                instance_id: key.1,
                message: message.to_owned(),
                since,
            },
        );
    }

    fn clear_problem(&mut self, code: ProblemCode, instance_id: Option<&str>) {
        self.problems
            .remove(&(code, instance_id.map(str::to_owned)));
    }

    fn note(&mut self, code: ProblemCode, result: &Result<(), String>) {
        match result {
            Ok(()) => self.clear_problem(code, None),
            Err(message) => self.set_problem(code, None, message),
        }
    }

    fn new_database_cause(
        &mut self,
        operation: &'static str,
        cause: Option<String>,
    ) -> Option<String> {
        let Some(cause) = cause else {
            self.database_causes.remove(operation);
            return None;
        };
        if self.database_causes.get(operation) == Some(&cause) {
            return None;
        }
        let line = format!("database {operation} failed: {cause}");
        self.database_causes.insert(operation, cause);
        Some(line)
    }

    fn problem_views(&self) -> Vec<Problem> {
        let blocked = self.blocked_roles.iter().map(|(role, since)| Problem {
            code: ProblemCode::NoAccountFree,
            instance_id: None,
            message: format!("no account free for role {role}"),
            since: *since,
        });
        self.problems.values().cloned().chain(blocked).collect()
    }

    fn note_pyramid<'a>(&mut self, pyramid: Result<Pyramid<'a>>) -> Option<Pyramid<'a>> {
        match pyramid {
            Ok(pyramid) => {
                self.clear_problem(ProblemCode::PyramidUnreadable, None);
                Some(pyramid)
            }
            Err(error) => {
                self.set_problem(ProblemCode::PyramidUnreadable, None, &format!("{error:#}"));
                None
            }
        }
    }

    fn release_free_roles(&mut self, pyramid: &Pyramid, now: DateTime<Utc>) {
        let blocked: Vec<String> = self.blocked_roles.keys().cloned().collect();
        for role in blocked {
            let free = pyramid.models(&role).is_none_or(|models| {
                self.candidates(pyramid, &role, &models, now)
                    .iter()
                    .any(|(_, _, entry)| entry.excluded().is_none())
            });
            if free {
                self.blocked_roles.remove(&role);
            }
        }
    }

    fn assess(
        &self,
        account: &Account,
        pool: Option<&Pool>,
        model: Option<&str>,
        usable: bool,
        now: DateTime<Utc>,
    ) -> (Assessment, ParallelView) {
        let settings = self.settings_of(&account.instance_id);
        let windows = pool.map_or_else(Vec::new, |pool| rules::binding(&pool.windows, model));
        let key = (
            account.instance_id.clone(),
            pool.map_or_else(String::new, |pool| pool.id.clone()),
        );
        let eur = rules::plan(&settings, account.detected_eur).eur;
        let parallel = rules::parallel(
            &settings,
            eur,
            &windows,
            self.measured.rate.get(&key).copied(),
            now,
        );
        let input = PoolInput {
            windows,
            usable,
            checked_at: account.checked_at,
            window_cost_percent: self
                .measured
                .window_cost
                .get(&key)
                .copied()
                .unwrap_or(rules::DEFAULT_WINDOW_COST_PERCENT),
        };
        (rules::assess(&input, &settings, now), parallel)
    }

    fn entry(
        &self,
        account: &Account,
        assessed: (Assessment, ParallelView),
        pool_id: &str,
        list_order: usize,
    ) -> Entry {
        let settings = self.settings_of(&account.instance_id);
        Entry {
            approved: self.approved(&account.instance_id),
            offers_model: true,
            eur: rules::plan(&settings, account.detected_eur).eur,
            reserve_percent: settings.reserve_percent,
            running: self.running_of(&account.instance_id),
            allowed: assessed.1.allowed,
            assessment: assessed.0,
            list_order,
            instance_id: account.instance_id.clone(),
            pool_id: pool_id.to_owned(),
        }
    }

    fn account_views(&self, now: DateTime<Utc>) -> Vec<AccountView> {
        let mut entries = Vec::new();
        let mut parallels = Vec::new();
        for account in &self.accounts {
            let mut parallel: Option<ParallelView> = None;
            for pool in &account.pools {
                let assessed = self.assess(account, Some(pool), None, account.usable, now);
                if parallel
                    .as_ref()
                    .is_none_or(|current| assessed.1.allowed < current.allowed)
                {
                    parallel = Some(assessed.1.clone());
                }
                entries.push(self.entry(account, assessed, &pool.id, 0));
            }
            parallels.push(parallel);
        }
        let ranks = rules::ranks(&entries, now);
        let mut ranked = entries.iter().zip(ranks);
        self.accounts
            .iter()
            .zip(parallels)
            .map(|(account, parallel)| {
                let settings = self.settings_of(&account.instance_id);
                let plan = rules::plan(&settings, account.detected_eur);
                let parallel = parallel
                    .unwrap_or_else(|| rules::parallel(&settings, plan.eur, &[], None, now));
                let pools = account
                    .pools
                    .iter()
                    .zip(ranked.by_ref())
                    .map(|(pool, (entry, rank))| PoolView {
                        id: pool.id.clone(),
                        label: pool.label.clone(),
                        phase: entry.assessment.phase,
                        rank,
                        burn_from: entry.assessment.burn_from,
                        windows: pool.windows.clone(),
                    })
                    .collect();
                AccountView {
                    instance_id: account.instance_id.clone(),
                    driver: account.driver.clone(),
                    label: account.label.clone(),
                    approved: self.approved(&account.instance_id),
                    reserve_percent: settings.reserve_percent,
                    reserve_mode: settings.reserve_mode,
                    plan,
                    parallel,
                    running: self.running_of(&account.instance_id),
                    usable: account.usable,
                    checked_at: account.checked_at,
                    pools,
                }
            })
            .collect()
    }

    fn candidates(
        &self,
        pyramid: &Pyramid,
        role: &str,
        models: &[String],
        now: DateTime<Utc>,
    ) -> Vec<(String, String, Entry)> {
        let mut candidates = Vec::new();
        for (order, model) in models.iter().enumerate() {
            if pyramid.runs_in_harness(model) {
                if let Some(entry) = self.harness_entry(model, order, now) {
                    candidates.push((model.clone(), HARNESS_INSTANCE.to_owned(), entry));
                }
                continue;
            }
            let hinted = pyramid.provider_hint(role, model).and_then(|hint| {
                self.accounts
                    .iter()
                    .find(|account| account.instance_id == hint)
            });
            let family = pyramid::default_driver(model);
            let driver = match hinted {
                Some(account) if family != Some("codex") || account.driver != "claudeAgent" => {
                    Some(account.driver.as_str())
                }
                _ => family,
            };
            let serves = |account: &&Account| match driver {
                Some(driver) => account.driver == driver,
                None => account.offers(model),
            };
            for account in self.accounts.iter().filter(serves) {
                let pool = account.pool_for(model);
                let assessed = self.assess(account, pool, Some(model), account.usable, now);
                let pool_id = pool.map_or("", |pool| pool.id.as_str());
                let mut entry = self.entry(account, assessed, pool_id, order);
                entry.offers_model = account.offers(model);
                candidates.push((model.clone(), account.instance_id.clone(), entry));
            }
        }
        candidates
    }

    fn harness_entry(&self, model: &str, order: usize, now: DateTime<Utc>) -> Option<Entry> {
        let harness = self
            .accounts
            .iter()
            .find(|account| account.instance_id == HARNESS_INSTANCE)?;
        let limits = sources::codex_account(&self.accounts);
        let account = limits.unwrap_or(harness);
        let pool = limits.and_then(|account| account.pool_for(model));
        let assessed = self.assess(account, pool, Some(model), harness.usable, now);
        let pool_id = pool.map_or("", |pool| pool.id.as_str());
        let mut entry = self.entry(account, assessed, pool_id, order);
        entry.offers_model = harness.offers(model);
        entry.instance_id = HARNESS_INSTANCE.to_owned();
        Some(entry)
    }

    fn merge_accounts(&mut self, mut accounts: Vec<Account>) {
        let empty = |account: &Account| account.pools.iter().all(|pool| pool.windows.is_empty());
        for account in &mut accounts {
            let previous = self
                .accounts
                .iter()
                .find(|previous| previous.instance_id == account.instance_id);
            if let Some(previous) = previous.filter(|previous| empty(account) && !empty(previous)) {
                account.pools = previous.pools.clone();
                account.checked_at = previous.checked_at;
                account.from_source = previous.from_source;
            }
            if account.detected_eur.is_none() {
                account.detected_eur = previous.and_then(|previous| previous.detected_eur);
            }
        }
        self.accounts = accounts;
    }

    fn record_samples(&mut self, now: DateTime<Utc>) {
        let mut fresh = Vec::new();
        for account in &self.accounts {
            let Some(at) = account.checked_at else {
                continue;
            };
            for pool in &account.pools {
                for window in &pool.windows {
                    let key = (
                        account.instance_id.clone(),
                        pool.id.clone(),
                        window.id.clone(),
                    );
                    if self.latest_sample.get(&key).is_some_and(|last| *last >= at) {
                        continue;
                    }
                    self.latest_sample.insert(key, at);
                    fresh.push(Sample {
                        instance_id: account.instance_id.clone(),
                        pool_id: pool.id.clone(),
                        window_id: window.id.clone(),
                        kind: window.kind,
                        at,
                        used_percent: window.used_percent,
                        resets_at: window.resets_at,
                        running: self.running_of(&account.instance_id),
                    });
                }
            }
        }
        self.samples.extend(fresh.iter().cloned());
        self.pending.extend(fresh);
        let cutoff = now - chrono::Duration::days(SAMPLE_DAYS);
        while self.samples.front().is_some_and(|s| s.at < cutoff) {
            self.samples.pop_front();
        }
        let overflow = self.pending.len().saturating_sub(MAX_PENDING_SAMPLES);
        self.pending.drain(..overflow);
        self.measured = measure::measure(&self.samples);
    }

    fn check_plans(&mut self) {
        let unknown: HashSet<String> = self
            .accounts
            .iter()
            .filter(|account| {
                let settings = self.settings_of(&account.instance_id);
                self.approved(&account.instance_id)
                    && settings.max_parallel.is_none()
                    && rules::plan(&settings, account.detected_eur).eur.is_none()
            })
            .map(|account| account.instance_id.clone())
            .collect();
        self.problems.retain(|(code, id), _| {
            *code != ProblemCode::PlanUnknown || id.as_ref().is_some_and(|id| unknown.contains(id))
        });
        for id in unknown {
            self.set_problem(
                ProblemCode::PlanUnknown,
                Some(&id),
                "plan size is unknown, the smallest start value applies",
            );
        }
    }

    fn check_stale(&mut self, now: DateTime<Utc>) {
        let accounts = &self.accounts;
        self.problems.retain(|(code, id), _| {
            *code != ProblemCode::UsageStale
                || accounts.iter().any(|a| Some(&a.instance_id) == id.as_ref())
        });
        let stale: Vec<(String, bool)> = self
            .accounts
            .iter()
            .map(|account| {
                let fresh = account.checked_at.is_some_and(|at| {
                    now - at <= chrono::Duration::minutes(rules::STALE_AFTER_MINUTES)
                }) && account.pools.iter().any(|pool| !pool.windows.is_empty());
                let id = account.instance_id.clone();
                let stale = !fresh && self.approved(&id);
                (id, stale)
            })
            .collect();
        for (id, stale) in stale {
            if stale {
                self.set_problem(
                    ProblemCode::UsageStale,
                    Some(&id),
                    "usage values are missing or older than 30 minutes",
                );
            } else {
                self.clear_problem(ProblemCode::UsageStale, Some(&id));
            }
        }
    }
}

fn sample_key(sample: &Sample) -> (DateTime<Utc>, &str, &str, &str) {
    (
        sample.at,
        &sample.instance_id,
        &sample.pool_id,
        &sample.window_id,
    )
}

pub struct Engine {
    setup: Setup,
    sources: Box<dyn Sources>,
    store: Mutex<Store>,
    inner: Mutex<Inner>,
    writer: Sender<Decision>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn read_cache(path: &std::path::Path) -> Option<HashMap<String, Settings>> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn write_cache(path: &std::path::Path, settings: &HashMap<String, Settings>) {
    let partial = path.with_extension("partial");
    let written = serde_json::to_vec(settings)
        .map_err(std::io::Error::other)
        .and_then(|data| std::fs::write(&partial, data))
        .and_then(|()| std::fs::rename(&partial, path));
    if let Err(error) = written {
        eprintln!("settings cache not written: {error}");
    }
}

fn with_unserved(mut candidates: Vec<Candidate>, models: &[String]) -> Vec<Candidate> {
    for model in models {
        if !candidates.iter().any(|served| served.model == *model) {
            candidates.push(Candidate::without_account(model));
        }
    }
    candidates.sort_by_key(|candidate| models.iter().position(|model| *model == candidate.model));
    candidates
}

impl Engine {
    pub fn new(
        setup: Setup,
        sources: Box<dyn Sources>,
        store: Store,
    ) -> (Self, Receiver<Decision>) {
        let (writer, queue) = channel();
        let mut inner = Inner::default();
        if let Some(settings) = read_cache(&setup.state_path) {
            inner.settings = settings;
            inner.settings_known = true;
        }
        let engine = Self {
            setup,
            sources,
            store: Mutex::new(store),
            inner: Mutex::new(inner),
            writer,
        };
        (engine, queue)
    }

    fn database<T>(&self, operation: &'static str, result: &Result<T>) {
        let cause = result.as_ref().err().map(|error| format!("{error:#}"));
        let mut inner = lock(&self.inner);
        let status = match cause {
            Some(_) => Err(DATABASE_MESSAGE.to_owned()),
            None => Ok(()),
        };
        inner.note(ProblemCode::DatabaseUnreachable, &status);
        let line = inner.new_database_cause(operation, cause);
        drop(inner);
        if let Some(line) = line {
            eprintln!("{line}");
        }
    }

    fn read_pyramid(&self) -> Result<Pyramid<'_>> {
        Pyramid::read(
            &self.setup.pyramid_path,
            self.setup.effort_defaults_path.as_deref(),
            &self.setup.names,
        )
    }

    fn recheck_blocked_roles(&self, now: DateTime<Utc>) {
        if lock(&self.inner).blocked_roles.is_empty() {
            return;
        }
        let pyramid = self.read_pyramid();
        let mut inner = lock(&self.inner);
        if let Some(pyramid) = inner.note_pyramid(pyramid) {
            inner.release_free_roles(&pyramid, now);
        }
    }

    pub fn poll(&self) {
        let refreshed = self.sources.refresh_limits();
        let now = Utc::now();
        self.read_t3(refreshed, now);
        let synced = self.sync_store(now);
        self.database("sync", &synced);
        {
            let mut inner = lock(&self.inner);
            inner.check_stale(now);
            inner.check_plans();
        }
        self.recheck_blocked_roles(now);
    }

    fn read_t3(&self, refreshed: Result<()>, now: DateTime<Utc>) {
        let mut tiers = sources::saved_plan_tiers(&self.setup.switcher_store);
        match Layout::of(&self.setup.user_home).login_files() {
            Ok(files) => tiers.extend(sources::login_plan_tiers(&files)),
            Err(error) => eprintln!("plan sizes of the logins not read: {error:#}"),
        }
        let config = self
            .sources
            .t3_config()
            .and_then(|config| sources::parse_accounts(&config, &tiers));
        let mut problem = config.as_ref().err().map(|error| format!("{error:#}"));
        let mut accounts = config.unwrap_or_else(|_| {
            let mut cached = lock(&self.inner).accounts.clone();
            cached.iter_mut().for_each(Account::forget_source_values);
            cached
        });
        let mut source_errors = Vec::new();
        if let Err(error) = refreshed {
            source_errors.push(format!("T3 limit refresh: {error:#}"));
        }
        for (index, url) in self.setup.quota_urls.iter().enumerate() {
            let applied = self
                .sources
                .quota(url)
                .and_then(|quota| sources::apply_quota(&mut accounts, &quota, now));
            if let Err(error) = applied {
                source_errors.push(format!("usage source {}: {error:#}", index + 1));
            }
        }
        let running = self
            .sources
            .t3_shell()
            .and_then(|shell| sources::running_by_account(&shell, &accounts));
        let mut inner = lock(&self.inner);
        inner.merge_accounts(accounts);
        match running {
            Ok(running) => inner.running = running,
            Err(error) => problem = Some(format!("{error:#}")),
        }
        inner.note(ProblemCode::T3Unreachable, &problem.map_or(Ok(()), Err));
        let sources = if source_errors.is_empty() {
            Ok(())
        } else {
            Err(source_errors.join("; "))
        };
        inner.note(ProblemCode::UsageSourceUnreachable, &sources);
    }

    fn sync_store(&self, now: DateTime<Utc>) -> Result<()> {
        let mut store = lock(&self.store);
        let loaded = store.settings();
        let subscribed: Vec<String> = {
            let mut inner = lock(&self.inner);
            if let Ok(loaded) = &loaded {
                inner.adopt_settings(loaded.clone());
            }
            let subscribed: Vec<String> = inner
                .accounts
                .iter()
                .filter(|account| account.subscribed())
                .map(|account| account.instance_id.clone())
                .collect();
            for id in &subscribed {
                inner
                    .settings
                    .entry(id.clone())
                    .or_default()
                    .seen_subscription = true;
            }
            if inner.settings_known {
                write_cache(&self.setup.state_path, &inner.settings);
            }
            inner.record_samples(now);
            subscribed
                .into_iter()
                .filter(|id| !inner.marked.contains(id))
                .collect()
        };
        loaded?;
        for id in subscribed {
            store.mark_subscribed(&id)?;
            lock(&self.inner).marked.insert(id);
        }
        self.load_history(&mut store, now)?;
        let pending = std::mem::take(&mut lock(&self.inner).pending);
        if let Err(error) = store.add_samples(&pending) {
            let mut inner = lock(&self.inner);
            let newer = std::mem::replace(&mut inner.pending, pending);
            inner.pending.extend(newer);
            return Err(error);
        }
        Ok(())
    }

    fn load_history(&self, store: &mut Store, now: DateTime<Utc>) -> Result<()> {
        if lock(&self.inner).history_loaded {
            return Ok(());
        }
        let stored = store.samples_since(now - chrono::Duration::days(SAMPLE_DAYS))?;
        {
            let mut inner = lock(&self.inner);
            let mut samples: Vec<Sample> = stored;
            samples.extend(inner.samples.drain(..));
            samples.sort_by(|a, b| sample_key(a).cmp(&sample_key(b)));
            samples.dedup_by(|a, b| sample_key(a) == sample_key(b));
            inner.samples = samples.into();
            inner.measured = measure::measure(&inner.samples);
        }
        let decisions = store.latest_decisions(MAX_DECISIONS as i64)?;
        let mut inner = lock(&self.inner);
        for decision in decisions {
            if inner.decisions.len() < MAX_DECISIONS
                && !inner.decisions.iter().any(|known| known.id == decision.id)
            {
                inner.decisions.push_back(decision);
            }
        }
        inner.history_loaded = true;
        Ok(())
    }

    pub fn state(&self) -> StateView {
        let now = Utc::now();
        let inner = lock(&self.inner);
        StateView {
            version: 1,
            mode: Mode::Shadow,
            generated_at: now,
            accounts: inner.account_views(now),
            problems: inner.problem_views(),
        }
    }

    pub fn account(&self, instance_id: &str) -> Option<AccountView> {
        lock(&self.inner)
            .account_views(Utc::now())
            .into_iter()
            .find(|account| account.instance_id == instance_id)
    }

    pub fn change(&self, instance_id: &str, apply: impl FnOnce(&mut Settings)) -> Result<()> {
        let mut store = lock(&self.store);
        let stored = store.settings();
        self.database("settings read", &stored);
        let stored = stored?;
        let mut settings = {
            let mut inner = lock(&self.inner);
            let mut settings = stored
                .get(instance_id)
                .cloned()
                .unwrap_or_else(|| inner.settings_of(instance_id));
            inner.adopt_settings(stored);
            settings.seen_subscription |= inner.settings_of(instance_id).seen_subscription;
            write_cache(&self.setup.state_path, &inner.settings);
            settings
        };
        apply(&mut settings);
        let saved = store.save_settings(instance_id, &settings);
        self.database("settings write", &saved);
        saved?;
        let mut inner = lock(&self.inner);
        inner.settings.insert(instance_id.to_owned(), settings);
        write_cache(&self.setup.state_path, &inner.settings);
        Ok(())
    }

    pub fn history(&self, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<History> {
        let series = lock(&self.store).series(from, to);
        self.database("history read", &series);
        let mut series = series?;
        for one in &mut series {
            one.points = measure::thin(std::mem::take(&mut one.points), measure::MAX_POINTS);
        }
        Ok(History { series })
    }

    pub fn decisions(&self, limit: usize) -> Vec<Decision> {
        lock(&self.inner)
            .decisions
            .iter()
            .take(limit.min(MAX_DECISIONS))
            .cloned()
            .collect()
    }

    pub fn pick(&self, request: PickRequest) -> Option<Decision> {
        let now = Utc::now();
        let pyramid = self.read_pyramid();
        let mut inner = lock(&self.inner);
        let pyramid = inner.note_pyramid(pyramid);
        let models = match &pyramid {
            Some(pyramid) => pyramid.models(&request.role)?,
            None => Vec::new(),
        };
        let candidates = pyramid.as_ref().map_or_else(Vec::new, |pyramid| {
            inner.candidates(pyramid, &request.role, &models, now)
        });
        let entries: Vec<Entry> = candidates.iter().map(|c| c.2.clone()).collect();
        let ranks = rules::ranks(&entries, now);
        let best = ranks.iter().position(|rank| *rank == Some(1));
        let pick = best.zip(pyramid.as_ref()).map(|(index, pyramid)| {
            let (model, instance_id, _) = &candidates[index];
            Pick {
                model: model.clone(),
                instance_id: instance_id.clone(),
                effort: pyramid.effort(&request.role, model),
            }
        });
        if pick.is_some() {
            inner.blocked_roles.remove(&request.role);
        } else if pyramid.is_some() {
            inner
                .blocked_roles
                .entry(request.role.clone())
                .or_insert(now);
        }
        let candidates = candidates
            .into_iter()
            .zip(ranks)
            .map(|((model, instance_id, entry), rank)| Candidate {
                model,
                instance_id: Some(instance_id),
                phase: entry.assessment.phase,
                rank,
                excluded: entry.excluded(),
                used_percent: entry.assessment.weekly_used,
                resets_at: entry.assessment.weekly_resets_at,
            })
            .collect();
        let decision = Decision {
            id: uuid::Uuid::new_v4().to_string(),
            at: now,
            mode: Mode::Shadow,
            reason_code: rules::reason(best.map(|index| entries[index].assessment.phase)),
            next_free_at: pick.is_none().then(|| rules::next_free(&entries)).flatten(),
            pick,
            old_pick: request.old_pick,
            role: request.role,
            source: request.source,
            candidates: with_unserved(candidates, &models),
        };
        inner.decisions.push_front(decision.clone());
        inner.decisions.truncate(MAX_DECISIONS);
        drop(inner);
        if self.writer.send(decision.clone()).is_err() {
            eprintln!("decision writer is gone");
        }
        Some(decision)
    }

    pub fn write_decisions(&self, queue: Receiver<Decision>) {
        let mut waiting: VecDeque<Decision> = VecDeque::new();
        loop {
            match queue.recv_timeout(Duration::from_secs(WRITE_RETRY_SECONDS)) {
                Ok(decision) => waiting.push_back(decision),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            waiting.extend(queue.try_iter());
            while waiting.len() > MAX_DECISIONS * 10 {
                waiting.pop_front();
            }
            while let Some(decision) = waiting.front() {
                let saved = lock(&self.store).add_decision(decision);
                self.database("decision write", &saved);
                if saved.is_err() {
                    break;
                }
                waiting.pop_front();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_database_cause_is_logged_once_per_change_and_without_the_url() {
        let url = "postgres://nobody:marker-secret@127.0.0.1:1/none";
        let mut store = Store::new(url).unwrap();
        let mut cause = || Some(format!("{:#}", store.settings().unwrap_err()));
        let mut inner = Inner::default();
        let line = inner.new_database_cause("sync", cause()).unwrap();
        assert!(line.contains("error connecting to server: "), "{line}");
        assert!(!line.contains("marker-secret"), "{line}");
        assert!(!line.contains("postgres://"), "{line}");
        assert_eq!(inner.new_database_cause("sync", cause()), None);
        assert!(inner.new_database_cause("history read", cause()).is_some());
        assert!(
            inner
                .new_database_cause("sync", Some("another cause".to_owned()))
                .is_some()
        );
        assert_eq!(inner.new_database_cause("sync", None), None);
        assert!(inner.new_database_cause("sync", cause()).is_some());
    }
}

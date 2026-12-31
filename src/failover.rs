//! Failover am Limit: Scheitert ein T3-Thread am Nutzungslimit seines Claude-Accounts, setzt der
//! Swapper ihn sofort auf einer anderen Claude-Instanz mit freiem Kontingent fort, statt dass
//! der Thread bis zum Reset wartet.
//!
//! Der Wechsel ist derselbe wie im Modellwaehler von T3: eine Nachricht mit anderer
//! `modelSelection`. T3 plant die Uebergabe selbst (native Fortsetzung oder Kontextuebergabe).
//! Gemessen wird nicht mit den Tokens des Swappers, sondern mit dem, was T3 je Instanz
//! veroeffentlicht. Zwei Instanzen mit demselben Login teilen ein Kontingent; ein Wechsel
//! zwischen ihnen waere sinnlos und wird nie versucht.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};
use chrono::{DateTime, Local, Utc};
use fs2::FileExt;
use serde::{Deserialize, Serialize};

use crate::config::LimitCompact;
use crate::limit::RESUME_MARKER;
use crate::t3::{self, ClaudeAccount, LimitedThread};
use crate::{App, log_event, log_once, unix_timestamp};

const STATE_FILE: &str = "t3-failover.json";
const LOCK_FILE: &str = ".t3-failover.lock";
const TICK_LOCK_FILE: &str = ".t3-failover-tick.lock";
const SPOKEN_KEY: &str = "t3-failover";
const REFRESH_KEY: &str = "t3-failover-refresh";
const WAITING_KEY: &str = "t3-failover-waiting:";
const MIN_PASS_SPACING_SECONDS: u64 = 20;
const REFRESH_SPACING_SECONDS: u64 = 5 * 60;
const MAX_ATTEMPTS: u32 = 3;
const TRIED_MEMORY_SECONDS: u64 = 6 * 60 * 60;
const KEEP_ENTRY_SECONDS: u64 = 24 * 60 * 60;
const UNCONFIRMED_AFTER_SECONDS: u64 = 60;
const LOAD_POINTS_PER_THREAD: f64 = 5.0;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FailoverState {
    pub last_pass: u64,
    /// Letzte Bitte an T3, die Kontingente neu zu messen.
    pub last_refresh: u64,
    pub threads: BTreeMap<String, Entry>,
    /// Threads, die gerade am Limit stehen und nicht weiterlaufen, mit dem Grund.
    pub waiting: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Entry {
    pub run_id: String,
    pub message_id: String,
    pub done: bool,
    pub attempts: u32,
    pub last_at: u64,
    /// Instanzen, auf denen dieser Thread schon am Limit gescheitert ist, mit dem Zeitpunkt.
    pub tried: BTreeMap<String, u64>,
    /// Reset des Limits, an dem der Thread auf der Instanz gescheitert ist. Nur gesetzt, wenn
    /// er bei der Fortsetzung noch bevorstand; ein vergangener Reset gibt nichts mehr frei.
    pub tried_until: BTreeMap<String, u64>,
}

impl Entry {
    fn remember_failure(&mut self, thread: &LimitedThread, now: u64) {
        self.tried.insert(thread.instance_id.clone(), now);
        match thread
            .reset_at
            .and_then(|reset| u64::try_from(reset.timestamp()).ok())
            .filter(|reset| *reset > now)
        {
            Some(reset) => {
                self.tried_until.insert(thread.instance_id.clone(), reset);
            }
            None => {
                self.tried_until.remove(&thread.instance_id);
            }
        }
    }

    /// Gibt Instanzen wieder frei, deren Limit seit dem Scheitern zurueckgesetzt wurde. Es
    /// zaehlt nur eine Messung nach dem Reset; frei gemeldet zu sein genuegt nicht, denn der
    /// Thread ist trotz einer solchen Meldung dort gescheitert.
    fn release_after_reset(&mut self, accounts: &[ClaudeAccount], now: u64) {
        let measured_after = |instance: &str, reset: u64| {
            accounts
                .iter()
                .find(|account| account.instance_id == instance)
                .and_then(|account| account.checked_at)
                .and_then(|checked| u64::try_from(checked.timestamp()).ok())
                .is_some_and(|checked| checked > reset)
        };
        let released: Vec<String> = self
            .tried_until
            .iter()
            .filter(|(instance, reset)| now > **reset && measured_after(instance, **reset))
            .map(|(instance, _)| instance.clone())
            .collect();
        for instance in released {
            self.tried.remove(&instance);
            self.tried_until.remove(&instance);
        }
    }
}

/// Warum fuer einen Thread am Limit jetzt kein Versuch gemacht wird.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Hold {
    Spacing,
    Sent { at: u64 },
    Exhausted,
}

enum Outcome {
    Settled,
    Waiting(String),
}

pub fn failover_message() -> String {
    format!(
        "{RESUME_MARKER} The previous account hit its usage limit, so this thread now continues \
         on another account. Continue where you left off."
    )
}

/// Frei heisst: benutzbar und fuer das Modell des Threads unter der Schwelle, auch im
/// modellbezogenen Wochenfenster.
fn free(account: &ClaudeAccount, model: &str, threshold: f64) -> bool {
    account.usable
        && account
            .used_percent_for(model)
            .is_some_and(|percent| percent < threshold)
}

/// Waehlt die Instanz, auf der `thread` weiterlaeuft.
///
/// 1. Die eigene Instanz, wenn ihr Account nach dem Scheitern frei gemeldet wurde, etwa weil
///    der Swapper den Login getauscht hat oder das Fenster zurueckgesetzt wurde, und der
///    Thread auf ihr nicht schon einmal fortgesetzt wurde und wieder gescheitert ist.
/// 2. Sonst die Instanz mit dem freiesten *anderen* Account. Instanzen, auf denen der Thread
///    schon gescheitert ist, und Instanzen mit demselben Login scheiden aus.
/// 3. `assigned` zaehlt je Login die Threads, die er in diesem Durchlauf schon bekommen hat.
///    Jeder verschlechtert nur die Reihenfolge unter den freien Kandidaten, damit sich ein
///    Schub verteilt; ausgeschlossen wird deshalb keiner.
pub fn choose(
    thread: &LimitedThread,
    accounts: &[ClaudeAccount],
    tried: &BTreeMap<String, u64>,
    threshold: f64,
    assigned: &HashMap<String, u32>,
) -> Option<String> {
    let source = accounts
        .iter()
        .find(|account| account.instance_id == thread.instance_id)?;
    let recovered = free(source, &thread.model, threshold)
        && !tried.contains_key(&source.instance_id)
        && matches!(
            (source.checked_at, thread.completed_at),
            (Some(checked), Some(failed)) if checked > failed
        );
    if recovered {
        return Some(source.instance_id.clone());
    }
    let source_identity = source.identity.as_ref()?;
    accounts
        .iter()
        .filter(|account| account.instance_id != source.instance_id)
        .filter(|account| !tried.contains_key(&account.instance_id))
        .filter(|account| free(account, &thread.model, threshold))
        .filter(|account| {
            account
                .identity
                .as_ref()
                .is_some_and(|identity| identity != source_identity)
        })
        .min_by(|left, right| {
            load(left, &thread.model, assigned).total_cmp(&load(right, &thread.model, assigned))
        })
        .map(|account| account.instance_id.clone())
}

fn load(account: &ClaudeAccount, model: &str, assigned: &HashMap<String, u32>) -> f64 {
    let threads = account
        .identity
        .as_ref()
        .and_then(|identity| assigned.get(identity))
        .copied()
        .unwrap_or(0);
    account.used_percent_for(model).unwrap_or(f64::MAX)
        + f64::from(threads) * LOAD_POINTS_PER_THREAD
}

fn count_assignment(accounts: &[ClaudeAccount], target: &str, assigned: &mut HashMap<String, u32>) {
    if let Some(identity) = accounts
        .iter()
        .find(|account| account.instance_id == target)
        .and_then(|account| account.identity.clone())
    {
        *assigned.entry(identity).or_insert(0) += 1;
    }
}

/// Kurz nach dem Scheitern zaehlt jeder Thread. Danach nur noch ein eigenstaendiger, solange
/// sein Limit nicht zurueckgesetzt ist: um den Reset kuemmert sich T3 selbst, und einen
/// Unterthread hat der Elternthread dann laengst ersetzt.
fn eligible(thread: &LimitedThread, limit: &LimitCompact, now: DateTime<Utc>) -> bool {
    within_window(thread, limit, now)
        || (thread.top_level && thread.reset_at.is_some_and(|reset| reset > now))
}

fn waiting_text(thread: &LimitedThread, reason: &str) -> String {
    let reset = thread.reset_at.map_or_else(
        || "unbekannt".to_owned(),
        |reset| {
            reset
                .with_timezone(&Local)
                .format("%d.%m.%Y %H:%M")
                .to_string()
        },
    );
    let scope = if thread.top_level {
        ""
    } else {
        ", Unterthread: nur kurz nach dem Scheitern"
    };
    format!(
        "wartet auf {} ({}): {reason}; eigener Reset {reset}{scope}",
        thread.instance_id, thread.model
    )
}

fn within_window(thread: &LimitedThread, limit: &LimitCompact, now: DateTime<Utc>) -> bool {
    let window =
        i64::try_from(limit.failover_window_minutes.saturating_mul(60)).unwrap_or(i64::MAX);
    thread.completed_at.is_some_and(|completed| {
        let age = now.signed_duration_since(completed).num_seconds();
        (0..=window).contains(&age)
    })
}

/// Ob der Thread in den Bereich der Konfiguration faellt: ohne Bereich jeder, sonst nur mit
/// einer der gelisteten Sitzungen (wie bei den anderen Automatiken).
fn in_scope(sessions: &[String], limit: &LimitCompact) -> bool {
    limit.scope_sessions.is_empty()
        || sessions
            .iter()
            .any(|session| limit.scope_sessions.contains(session))
}

/// Der Zustand fuer den naechsten Versuch, oder der Grund, warum jetzt keiner gemacht wird.
///
/// Der Zaehler gehoert dem Thread, nicht dem Lauf: scheitert der fortgesetzte Lauf wieder, kommt
/// eine neue Run-ID, aber `attempts` und `tried` bleiben erhalten. Der Zaehler verfaellt nach
/// `TRIED_MEMORY_SECONDS` ohne Versuch, eine Instanz in `tried` spaetestens dann, frueher nach
/// dem Reset ihres Limits.
fn next_attempt(
    saved: Option<&Entry>,
    thread: &LimitedThread,
    accounts: &[ClaudeAccount],
    now: u64,
) -> Result<Entry, Hold> {
    let mut entry = saved.cloned().unwrap_or_default();
    if now.saturating_sub(entry.last_at) >= TRIED_MEMORY_SECONDS {
        entry.attempts = 0;
    }
    entry.release_after_reset(accounts, now);
    entry
        .tried
        .retain(|_, at| now.saturating_sub(*at) < TRIED_MEMORY_SECONDS);
    let tried = &entry.tried;
    entry
        .tried_until
        .retain(|instance, _| tried.contains_key(instance));
    if entry.run_id == thread.run_id {
        if entry.done {
            return Err(Hold::Sent { at: entry.last_at });
        }
        if now.saturating_sub(entry.last_at) < MIN_PASS_SPACING_SECONDS {
            return Err(Hold::Spacing);
        }
    } else {
        entry.run_id = thread.run_id.clone();
        entry.message_id = uuid::Uuid::new_v4().to_string();
        entry.done = false;
    }
    if entry.attempts < MAX_ATTEMPTS {
        Ok(entry)
    } else {
        Err(Hold::Exhausted)
    }
}

fn held(hold: Hold, thread: &LimitedThread, now: u64) -> Outcome {
    match hold {
        Hold::Exhausted => Outcome::Waiting(waiting_text(
            thread,
            &format!("{MAX_ATTEMPTS} Versuche in sechs Stunden verbraucht"),
        )),
        Hold::Sent { at } if now.saturating_sub(at) >= UNCONFIRMED_AFTER_SECONDS => {
            Outcome::Waiting(waiting_text(
                thread,
                "Fortsetzung angenommen, aber T3 hat keinen neuen Lauf begonnen",
            ))
        }
        Hold::Sent { .. } | Hold::Spacing => Outcome::Settled,
    }
}

impl App {
    fn failover_path(&self) -> PathBuf {
        self.paths.store.join(STATE_FILE)
    }

    fn load_failover(&self) -> Result<FailoverState> {
        match fs::read(self.failover_path()) {
            Ok(data) => serde_json::from_slice(&data)
                .context("Zustand des T3-Failovers ist kein gueltiges JSON"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(FailoverState::default())
            }
            Err(error) => Err(error).context("Zustand des T3-Failovers nicht lesbar"),
        }
    }

    fn update_failover(&self, change: impl FnOnce(&mut FailoverState)) -> Result<()> {
        let lock = self.open_lock(LOCK_FILE)?;
        FileExt::lock_exclusive(&lock).context("Failover-Lock nicht zu setzen")?;
        let mut state = self.load_failover()?;
        let before = state.clone();
        change(&mut state);
        if state != before {
            let payload = serde_json::to_vec_pretty(&state)?;
            crate::atomic_write(&self.failover_path(), &payload, 0o600)?;
        }
        Ok(())
    }

    pub(crate) fn failover_tick(&self, spoken: &mut HashMap<String, String>) {
        match self.failover_pass(spoken) {
            Ok(()) => {
                spoken.remove(SPOKEN_KEY);
            }
            Err(error) => log_once(
                spoken,
                SPOKEN_KEY,
                &format!("T3-Failover fehlgeschlagen: {error:#}"),
            ),
        }
    }

    fn failover_pass(&self, spoken: &mut HashMap<String, String>) -> Result<()> {
        let tick_lock = self.open_lock(TICK_LOCK_FILE)?;
        if FileExt::try_lock_exclusive(&tick_lock).is_err() {
            return Ok(());
        }
        if !self.load_config().limit_compact.failover {
            return Ok(());
        }
        self.check_config_file()?;
        let limit = self.load_config().limit_compact;
        if !limit.failover {
            return Ok(());
        }
        let now = unix_timestamp()?;
        if now.saturating_sub(self.load_failover()?.last_pass) < MIN_PASS_SPACING_SECONDS {
            return Ok(());
        }
        self.update_failover(|state| state.last_pass = now)?;
        let client = self.t3_client(&limit);
        let clock = Utc::now();
        let threads: Vec<LimitedThread> = client
            .limited_threads()?
            .into_iter()
            .filter(|thread| eligible(thread, &limit, clock))
            .collect();
        self.update_failover(|state| {
            state.threads.retain(|id, entry| {
                threads.iter().any(|thread| &thread.id == id)
                    || now.saturating_sub(entry.last_at) < KEEP_ENTRY_SECONDS
            });
        })?;
        if threads.is_empty() {
            return self.report_waiting(BTreeMap::new(), spoken);
        }
        self.refresh_limits(&client, now, spoken)?;
        let mut rpc = client.connect()?;
        let accounts = rpc.claude_accounts()?;
        let mut assigned: HashMap<String, u32> = HashMap::new();
        let mut waiting = BTreeMap::new();
        for thread in &threads {
            let key = format!("{SPOKEN_KEY}:{}", thread.id);
            match self.failover_thread(&mut rpc, thread, &accounts, &limit, &mut assigned, now) {
                Ok(outcome) => {
                    spoken.remove(&key);
                    if let Outcome::Waiting(reason) = outcome {
                        waiting.insert(thread.id.clone(), reason);
                    }
                }
                Err(error) => log_once(
                    spoken,
                    &key,
                    &format!(
                        "T3-Failover fuer Thread {} fehlgeschlagen: {error:#}",
                        thread.id
                    ),
                ),
            }
        }
        self.report_waiting(waiting, spoken)
    }

    /// Ohne diese Bitte bliebe ein Account nach seinem Reset voll gemeldet, solange niemand die
    /// Auslastung in T3 oeffnet. Lehnt T3 ab, entscheidet der Durchlauf mit dem letzten Stand.
    pub(crate) fn refresh_limits(
        &self,
        client: &t3::Client,
        now: u64,
        spoken: &mut HashMap<String, String>,
    ) -> Result<()> {
        if now.saturating_sub(self.load_failover()?.last_refresh) < REFRESH_SPACING_SECONDS {
            return Ok(());
        }
        self.update_failover(|state| state.last_refresh = now)?;
        match client.connect().and_then(|mut rpc| rpc.refresh_limits()) {
            Ok(()) => {
                spoken.remove(REFRESH_KEY);
            }
            Err(error) => log_once(
                spoken,
                REFRESH_KEY,
                &format!("T3 misst die Kontingente nicht neu: {error:#}"),
            ),
        }
        Ok(())
    }

    fn report_waiting(
        &self,
        waiting: BTreeMap<String, String>,
        spoken: &mut HashMap<String, String>,
    ) -> Result<()> {
        spoken.retain(|key, _| {
            key.strip_prefix(WAITING_KEY)
                .is_none_or(|id| waiting.contains_key(id))
        });
        for (id, reason) in &waiting {
            log_once(
                spoken,
                &format!("{WAITING_KEY}{id}"),
                &format!("T3-Failover: Thread {id} {reason}"),
            );
        }
        self.update_failover(|state| state.waiting = waiting)
    }

    pub(crate) fn print_waiting_failovers(&self) -> Result<()> {
        for (id, reason) in self.load_failover()?.waiting {
            println!("  Thread {id} {reason}");
        }
        Ok(())
    }

    fn failover_thread(
        &self,
        rpc: &mut t3::Rpc,
        thread: &LimitedThread,
        accounts: &[ClaudeAccount],
        limit: &LimitCompact,
        assigned: &mut HashMap<String, u32>,
        now: u64,
    ) -> Result<Outcome> {
        if !accounts
            .iter()
            .any(|account| account.instance_id == thread.instance_id)
        {
            return Ok(Outcome::Settled);
        }
        if !limit.scope_sessions.is_empty() {
            let detail = rpc.thread_detail(&thread.id)?;
            if !in_scope(&detail.native_session_ids, limit) {
                return Ok(Outcome::Settled);
            }
        }
        let state = self.load_failover()?;
        let mut entry = match next_attempt(state.threads.get(&thread.id), thread, accounts, now) {
            Ok(entry) => entry,
            Err(hold) => return Ok(held(hold, thread, now)),
        };
        let Some(target) = choose(thread, accounts, &entry.tried, limit.threshold, assigned) else {
            return Ok(Outcome::Waiting(waiting_text(
                thread,
                "kein anderer Claude-Account mit freiem Kontingent",
            )));
        };
        entry.attempts += 1;
        entry.last_at = now;
        let saved = entry.clone();
        self.update_failover(|state| {
            state.threads.insert(thread.id.clone(), saved);
        })?;
        if let Err(error) =
            rpc.continue_after_limit(thread, &target, &failover_message(), &entry.message_id)
        {
            if t3::is_rejection(&error) {
                entry.message_id = uuid::Uuid::new_v4().to_string();
                let fresh = entry.clone();
                self.update_failover(|state| {
                    state.threads.insert(thread.id.clone(), fresh);
                })?;
            }
            return Err(error);
        }
        entry.done = true;
        entry.remember_failure(thread, now);
        let done = entry.clone();
        self.update_failover(|state| {
            state.threads.insert(thread.id.clone(), done);
        })?;
        count_assignment(accounts, &target, assigned);
        let how = if target == thread.instance_id {
            "bleibt auf ihrer Instanz, deren Account wieder frei ist".to_owned()
        } else {
            format!("wechselt von {} auf {target}", thread.instance_id)
        };
        log_event(&format!(
            "T3-Failover: Thread {} {how} und laeuft nach dem Limit sofort weiter",
            thread.id
        ));
        Ok(Outcome::Settled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::t3::ScopedWindow;

    fn account(id: &str, identity: &str, used: Option<f64>) -> ClaudeAccount {
        ClaudeAccount {
            five_hour: None,
            seven_day: None,
            instance_id: id.to_owned(),
            identity: Some(identity.to_owned()),
            usable: true,
            checked_at: DateTime::parse_from_rfc3339("2026-12-28T10:00:00Z")
                .ok()
                .map(|time| time.with_timezone(&Utc)),
            used_percent: used,
            scoped: Vec::new(),
        }
    }

    fn scoped(mut account: ClaudeAccount, key: &str, used: f64) -> ClaudeAccount {
        account.scoped.push(ScopedWindow {
            key: key.to_owned(),
            used_percent: used,
        });
        account
    }

    fn thread(instance: &str) -> LimitedThread {
        LimitedThread {
            id: "t".to_owned(),
            instance_id: instance.to_owned(),
            model: "claude-opus-5-6".to_owned(),
            options: None,
            run_id: "run-1".to_owned(),
            run_failed: true,
            reset_at: None,
            top_level: true,
            completed_at: DateTime::parse_from_rfc3339("2026-12-28T09:59:00Z")
                .ok()
                .map(|time| time.with_timezone(&Utc)),
        }
    }

    fn pick(
        thread: &LimitedThread,
        accounts: &[ClaudeAccount],
        tried: &[&str],
        assigned: &[(&str, u32)],
    ) -> Option<String> {
        choose(
            thread,
            accounts,
            &tried.iter().map(|id| ((*id).to_owned(), 0)).collect(),
            97.0,
            &assigned
                .iter()
                .map(|(id, count)| ((*id).to_owned(), *count))
                .collect(),
        )
    }

    #[test]
    fn a_full_account_hands_the_thread_to_the_freest_other_login() {
        let accounts = [
            account("a", "a@x|w", Some(100.0)),
            account("b", "b@x|w", Some(60.0)),
            account("c", "c@x|w", Some(20.0)),
        ];
        assert_eq!(
            pick(&thread("a"), &accounts, &[], &[]).as_deref(),
            Some("c")
        );
    }

    #[test]
    fn instances_sharing_one_login_never_hand_over_to_each_other() {
        let accounts = [
            account("a", "a@x|w", Some(100.0)),
            account("same", "a@x|w", Some(100.0)),
        ];
        assert_eq!(pick(&thread("a"), &accounts, &[], &[]), None);
        let freed = [
            account("a", "a@x|w", Some(100.0)),
            account("same", "a@x|w", Some(10.0)),
        ];
        assert_eq!(pick(&thread("a"), &freed, &[], &[]), None);
    }

    #[test]
    fn no_target_without_a_measured_free_usable_account() {
        let mut unusable = account("b", "b@x|w", Some(10.0));
        unusable.usable = false;
        let accounts = [
            account("a", "a@x|w", Some(100.0)),
            unusable,
            account("c", "c@x|w", None),
            account("d", "d@x|w", Some(97.0)),
        ];
        assert_eq!(pick(&thread("a"), &accounts, &[], &[]), None);
    }

    #[test]
    fn an_instance_that_already_failed_this_thread_is_skipped() {
        let accounts = [
            account("a", "a@x|w", Some(100.0)),
            account("b", "b@x|w", Some(10.0)),
            account("c", "c@x|w", Some(50.0)),
        ];
        assert_eq!(
            pick(&thread("a"), &accounts, &["b"], &[]).as_deref(),
            Some("c")
        );
    }

    #[test]
    fn assignments_order_the_free_logins_without_excluding_any() {
        let accounts = [
            account("a", "a@x|w", Some(100.0)),
            account("b", "b@x|w", Some(10.0)),
            account("c", "c@x|w", Some(50.0)),
        ];
        assert_eq!(
            pick(&thread("a"), &accounts, &[], &[("b@x|w", 9)]).as_deref(),
            Some("c")
        );
        assert_eq!(
            pick(
                &thread("a"),
                &accounts,
                &[],
                &[("b@x|w", 20), ("c@x|w", 20)]
            )
            .as_deref(),
            Some("b")
        );
    }

    fn pass(accounts: &[ClaudeAccount], threads: usize) -> Vec<Option<String>> {
        let mut assigned = HashMap::new();
        (0..threads)
            .map(|_| {
                let target = choose(&thread("a"), accounts, &BTreeMap::new(), 97.0, &assigned);
                if let Some(target) = &target {
                    count_assignment(accounts, target, &mut assigned);
                }
                target
            })
            .collect()
    }

    #[test]
    fn a_single_free_login_takes_every_stuck_thread_in_one_pass() {
        let accounts = [
            account("a", "a@x|w", Some(100.0)),
            account("b", "b@x|w", Some(90.0)),
        ];
        assert_eq!(pass(&accounts, 10), vec![Some("b".to_owned()); 10]);
    }

    #[test]
    fn several_free_logins_share_the_threads_of_one_pass() {
        let accounts = [
            account("a", "a@x|w", Some(100.0)),
            account("b", "b@x|w", Some(10.0)),
            account("c", "c@x|w", Some(12.0)),
        ];
        let targets: Vec<String> = pass(&accounts, 4).into_iter().flatten().collect();
        assert_eq!(targets, ["b", "c", "b", "c"]);
    }

    #[test]
    fn a_login_at_the_threshold_is_never_picked_however_loaded_the_others_are() {
        let full = [
            account("a", "a@x|w", Some(100.0)),
            account("at", "at@x|w", Some(97.0)),
            account("over", "over@x|w", Some(100.0)),
        ];
        assert_eq!(pick(&thread("a"), &full, &[], &[]), None);
        let mut with_free = full.to_vec();
        with_free.push(account("free", "free@x|w", Some(96.0)));
        assert_eq!(
            pick(&thread("a"), &with_free, &[], &[("free@x|w", 30)]).as_deref(),
            Some("free")
        );
    }

    #[test]
    fn earlier_assignments_do_not_move_a_thread_off_its_recovered_account() {
        let accounts = [recovered_source(), account("b", "b@x|w", Some(1.0))];
        assert_eq!(
            pick(&thread("a"), &accounts, &[], &[("a@x|w", 30)]).as_deref(),
            Some("a")
        );
    }

    #[test]
    fn a_recovered_account_keeps_its_own_thread() {
        let mut recovered = account("a", "a@x|w", Some(5.0));
        recovered.checked_at = DateTime::parse_from_rfc3339("2026-12-28T10:30:00Z")
            .ok()
            .map(|time| time.with_timezone(&Utc));
        let accounts = [recovered, account("b", "b@x|w", Some(1.0))];
        assert_eq!(
            pick(&thread("a"), &accounts, &[], &[]).as_deref(),
            Some("a")
        );
        let mut before_failure = account("a", "a@x|w", Some(5.0));
        before_failure.checked_at = DateTime::parse_from_rfc3339("2026-12-28T09:50:00Z")
            .ok()
            .map(|time| time.with_timezone(&Utc));
        let stale = [before_failure, account("b", "b@x|w", Some(1.0))];
        assert_eq!(pick(&thread("a"), &stale, &[], &[]).as_deref(), Some("b"));
    }

    #[test]
    fn unknown_source_instance_is_left_alone() {
        let accounts = [account("b", "b@x|w", Some(1.0))];
        assert_eq!(pick(&thread("gone"), &accounts, &[], &[]), None);
    }

    #[test]
    fn only_recent_failures_count() {
        let limit = LimitCompact::default();
        let now = DateTime::parse_from_rfc3339("2026-12-28T10:10:00Z")
            .map(|time| time.with_timezone(&Utc))
            .unwrap_or_default();
        assert!(within_window(&thread("a"), &limit, now));
        let late = now + chrono::Duration::minutes(60);
        assert!(!within_window(&thread("a"), &limit, late));
        let mut undated = thread("a");
        undated.completed_at = None;
        assert!(!within_window(&undated, &limit, now));
    }

    #[test]
    fn the_message_carries_the_swappers_own_marker() {
        assert!(crate::limit::is_own_dispatch(&failover_message()));
    }

    fn recovered_source() -> ClaudeAccount {
        let mut recovered = account("a", "a@x|w", Some(5.0));
        recovered.checked_at = DateTime::parse_from_rfc3339("2026-12-28T10:30:00Z")
            .ok()
            .map(|time| time.with_timezone(&Utc));
        recovered
    }

    #[test]
    fn a_recovered_source_that_failed_again_is_not_sent_back() {
        let accounts = [recovered_source(), account("b", "b@x|w", Some(1.0))];
        assert_eq!(
            pick(&thread("a"), &accounts, &["a"], &[]).as_deref(),
            Some("b")
        );
        let alone = [recovered_source()];
        assert_eq!(pick(&thread("a"), &alone, &[], &[]).as_deref(), Some("a"));
        assert_eq!(pick(&thread("a"), &alone, &["a"], &[]), None);
    }

    #[test]
    fn a_single_instance_never_hands_over() {
        let alone = [account("a", "a@x|w", Some(100.0))];
        assert_eq!(pick(&thread("a"), &alone, &[], &[]), None);
    }

    #[test]
    fn a_full_window_of_the_threads_model_blocks_target_and_recovery() {
        let accounts = [
            account("a", "a@x|w", Some(100.0)),
            scoped(account("b", "b@x|w", Some(10.0)), "opus_5_6", 100.0),
            scoped(account("c", "c@x|w", Some(60.0)), "fable", 100.0),
            account("d", "d@x|w", Some(90.0)),
        ];
        assert_eq!(
            pick(&thread("a"), &accounts, &[], &[]).as_deref(),
            Some("c")
        );
        let mut fable = thread("a");
        fable.model = "claude-fable-5".to_owned();
        assert_eq!(pick(&fable, &accounts, &[], &[]).as_deref(), Some("b"));
        let source = scoped(recovered_source(), "fable", 100.0);
        let only = [source, account("b", "b@x|w", Some(99.0))];
        assert_eq!(pick(&fable, &only, &[], &[]), None);
        assert_eq!(pick(&thread("a"), &only, &[], &[]).as_deref(), Some("a"));
    }

    #[test]
    fn the_first_failed_instance_is_remembered_so_no_thread_returns_to_it() {
        // Erster Lauf scheitert auf a, der Thread geht auf b; die Quelle a steht danach in `tried`.
        let tried: BTreeMap<String, u64> = [("a".to_owned(), 1_000)].into();
        // Der fortgesetzte Lauf scheitert auf b, obwohl a inzwischen frei gemeldet ist.
        let accounts = [
            account("a", "a@x|w", Some(1.0)),
            account("b", "b@x|w", Some(100.0)),
            account("c", "c@x|w", Some(80.0)),
        ];
        let choice = choose(&thread("b"), &accounts, &tried, 97.0, &HashMap::new());
        assert_eq!(choice.as_deref(), Some("c"));
        let without_c = [accounts[0].clone(), accounts[1].clone()];
        assert_eq!(
            choose(&thread("b"), &without_c, &tried, 97.0, &HashMap::new()),
            None
        );
    }

    fn failed_again(run_id: &str) -> LimitedThread {
        let mut again = thread("a");
        again.run_id = run_id.to_owned();
        again
    }

    #[test]
    fn the_attempt_limit_holds_across_new_runs_of_the_same_thread() {
        let mut saved: Option<Entry> = None;
        let mut sent = 0;
        for round in 0..10_u64 {
            let run = failed_again(&format!("run-{round}"));
            let now = 1_000 + round * 100;
            let Ok(mut entry) = next_attempt(saved.as_ref(), &run, &[], now) else {
                continue;
            };
            entry.attempts += 1;
            entry.last_at = now;
            entry.done = true;
            entry.tried.insert("a".to_owned(), now);
            sent += 1;
            saved = Some(entry);
        }
        assert_eq!(sent, MAX_ATTEMPTS);
        let held = saved.unwrap_or_default();
        assert_eq!(held.attempts, MAX_ATTEMPTS);
        assert_eq!(
            next_attempt(Some(&held), &failed_again("run-new"), &[], 2_000),
            Err(Hold::Exhausted)
        );
        let later = held.last_at + TRIED_MEMORY_SECONDS;
        let Ok(fresh) = next_attempt(Some(&held), &failed_again("run-later"), &[], later) else {
            panic!("limit must lapse after the memory time");
        };
        assert_eq!(fresh.attempts, 0);
        assert!(fresh.tried.is_empty());
    }

    #[test]
    fn a_new_run_keeps_the_tried_instances_and_a_done_run_is_left_alone() {
        let mut entry = Entry {
            run_id: "run-1".to_owned(),
            done: true,
            attempts: 1,
            last_at: 1_000,
            ..Entry::default()
        };
        entry.tried.insert("a".to_owned(), 1_000);
        assert_eq!(
            next_attempt(Some(&entry), &failed_again("run-1"), &[], 2_000),
            Err(Hold::Sent { at: 1_000 })
        );
        let Ok(next) = next_attempt(Some(&entry), &failed_again("run-2"), &[], 2_000) else {
            panic!("a new run needs a new attempt");
        };
        assert_eq!(next.attempts, 1);
        assert!(next.tried.contains_key("a"));
        assert!(!next.done);
        assert_eq!(next.run_id, "run-2");
        assert_ne!(next.message_id, entry.message_id);
        entry.done = false;
        assert_eq!(
            next_attempt(Some(&entry), &failed_again("run-1"), &[], 1_005),
            Err(Hold::Spacing)
        );
        assert!(next_attempt(Some(&entry), &failed_again("run-1"), &[], 1_030).is_ok());
    }

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .map(|time| time.with_timezone(&Utc))
            .unwrap_or_default()
    }

    fn seconds(text: &str) -> u64 {
        u64::try_from(at(text).timestamp()).unwrap_or_default()
    }

    fn measured(id: &str, used: f64, checked: &str) -> ClaudeAccount {
        let mut account = account(id, &format!("{id}@x|w"), Some(used));
        account.checked_at = Some(at(checked));
        account
    }

    fn limited(instance: &str, run: &str, failed: &str, reset: &str) -> LimitedThread {
        let mut limited = thread(instance);
        limited.run_id = run.to_owned();
        limited.completed_at = Some(at(failed));
        limited.reset_at = Some(at(reset));
        limited
    }

    #[test]
    fn a_thread_returns_to_its_first_account_once_that_limit_was_reset() {
        let limit = LimitCompact::default();
        let first = limited(
            "main",
            "run-1",
            "2026-12-29T14:36:00Z",
            "2026-12-29T20:00:00Z",
        );
        let mut entry = Entry {
            run_id: "run-1".to_owned(),
            done: true,
            attempts: 1,
            last_at: seconds("2026-12-29T14:36:30Z"),
            ..Entry::default()
        };
        entry.remember_failure(&first, entry.last_at);
        let second = limited(
            "second",
            "run-2",
            "2026-12-29T18:20:00Z",
            "2027-01-03T03:00:00Z",
        );
        let target = |now: &str, main: ClaudeAccount| {
            let accounts = [main, measured("second", 100.0, now)];
            assert!(eligible(&second, &limit, at(now)), "{now}");
            let next = next_attempt(Some(&entry), &second, &accounts, seconds(now));
            let Ok(next) = next else {
                panic!("attempt must be possible: {next:?}");
            };
            choose(&second, &accounts, &next.tried, 97.0, &HashMap::new())
        };
        let before = measured("main", 1.0, "2026-12-29T19:59:00Z");
        assert_eq!(target("2026-12-29T19:59:30Z", before.clone()), None);
        assert_eq!(target("2026-12-29T20:05:00Z", before), None);
        let after = measured("main", 0.0, "2026-12-29T20:10:00Z");
        assert_eq!(
            target("2026-12-29T20:10:30Z", after).as_deref(),
            Some("main")
        );
    }

    #[test]
    fn a_thread_that_fails_again_after_the_reset_moves_on_instead_of_retrying() {
        let failed = |run: &str, time: &str| limited("main", run, time, "2026-12-29T15:00:00Z");
        let accounts = |checked: &str| {
            [
                measured("main", 1.0, checked),
                measured("second", 40.0, checked),
            ]
        };
        let first = failed("run-1", "2026-12-29T14:50:00Z");
        let now = "2026-12-29T15:05:00Z";
        let Ok(mut entry) = next_attempt(None, &first, &accounts(now), seconds(now)) else {
            panic!("first attempt must be possible");
        };
        let chosen = choose(&first, &accounts(now), &entry.tried, 97.0, &HashMap::new());
        assert_eq!(chosen.as_deref(), Some("main"));
        entry.done = true;
        entry.last_at = seconds(now);
        entry.remember_failure(&first, entry.last_at);

        let again = failed("run-2", "2026-12-29T15:06:00Z");
        let now = "2026-12-29T15:07:00Z";
        let Ok(next) = next_attempt(Some(&entry), &again, &accounts(now), seconds(now)) else {
            panic!("second attempt must be possible");
        };
        let chosen = choose(&again, &accounts(now), &next.tried, 97.0, &HashMap::new());
        assert_eq!(chosen.as_deref(), Some("second"));
    }

    #[test]
    fn only_an_own_thread_with_a_running_limit_waits_beyond_the_window() {
        let limit = LimitCompact::default();
        let now = at("2026-12-29T21:00:00Z");
        let waiting = limited("a", "run", "2026-12-29T15:00:00Z", "2027-01-03T03:00:00Z");
        assert!(eligible(&waiting, &limit, now));
        let mut child = waiting.clone();
        child.top_level = false;
        assert!(!eligible(&child, &limit, now));
        assert!(eligible(&child, &limit, at("2026-12-29T15:10:00Z")));
        let ancient = limited("a", "run", "2026-11-02T10:00:00Z", "2026-11-02T14:00:00Z");
        assert!(!eligible(&ancient, &limit, now));
        let mut unknown = waiting;
        unknown.reset_at = None;
        assert!(!eligible(&unknown, &limit, now));
    }

    #[test]
    fn a_stalled_thread_names_its_reason() {
        let stuck = limited("a", "run", "2026-12-29T15:00:00Z", "2027-01-03T03:00:00Z");
        let says = |hold: Hold, now: u64| match held(hold, &stuck, now) {
            Outcome::Waiting(reason) => Some(reason),
            Outcome::Settled => None,
        };
        assert!(says(Hold::Exhausted, 0).is_some_and(|text| text.contains("Versuche")));
        assert_eq!(says(Hold::Spacing, 0), None);
        assert_eq!(says(Hold::Sent { at: 100 }, 120), None);
        assert!(says(Hold::Sent { at: 100 }, 200).is_some_and(|text| text.contains("keinen")));
    }

    #[test]
    fn a_state_file_without_the_new_fields_still_loads() {
        let old = r#"{"last_pass":5,"threads":{"t":{"run_id":"r","message_id":"m","done":true,
            "attempts":1,"last_at":5,"tried":{"claudeAgent":5}}}}"#;
        let state: FailoverState = serde_json::from_str(old).unwrap_or_default();
        assert_eq!(state.last_pass, 5);
        assert!(state.threads["t"].tried.contains_key("claudeAgent"));
        assert!(state.threads["t"].tried_until.is_empty());
        assert!(state.waiting.is_empty());
    }

    #[test]
    fn scope_limits_failover_to_the_listed_sessions() {
        let mut limit = LimitCompact::default();
        let sessions = vec!["s-1".to_owned()];
        assert!(in_scope(&sessions, &limit));
        assert!(in_scope(&[], &limit));
        limit.scope_sessions = vec!["s-1".to_owned(), "s-2".to_owned()];
        assert!(in_scope(&sessions, &limit));
        assert!(!in_scope(&["other".to_owned()], &limit));
        assert!(!in_scope(&[], &limit));
    }
}

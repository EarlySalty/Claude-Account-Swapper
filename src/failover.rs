//! Failover am Limit: Scheitert ein T3-Thread am Nutzungslimit seines Claude-Accounts, setzt der
//! Swapper ihn sofort auf einer anderen Claude-Instanz mit freiem Kontingent fort, statt dass
//! der Thread bis zum Reset wartet.
//!
//! Der Wechsel ist derselbe wie im Modellwaehler von T3: eine Nachricht mit anderer
//! `modelSelection`. T3 plant die Uebergabe selbst (native Fortsetzung oder Kontextuebergabe).
//! Gemessen wird nicht mit den Tokens des Swappers, sondern mit dem, was T3 je Instanz
//! veroeffentlicht. Zwei Instanzen mit demselben Login teilen ein Kontingent; ein Wechsel
//! zwischen ihnen waere sinnlos und wird nie versucht.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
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
const MIN_PASS_SPACING_SECONDS: u64 = 20;
const MAX_ATTEMPTS: u32 = 3;
const TRIED_MEMORY_SECONDS: u64 = 6 * 60 * 60;
const KEEP_ENTRY_SECONDS: u64 = 24 * 60 * 60;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FailoverState {
    pub last_pass: u64,
    pub threads: BTreeMap<String, Entry>,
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
/// 3. `taken` haelt die Logins, die in diesem Durchlauf schon einen Thread bekommen haben:
///    ein Schub von Threads soll nicht einen Account auf einmal leerlaufen lassen.
pub fn choose(
    thread: &LimitedThread,
    accounts: &[ClaudeAccount],
    tried: &BTreeMap<String, u64>,
    threshold: f64,
    taken: &HashSet<String>,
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
    if recovered
        && !source
            .identity
            .as_ref()
            .is_some_and(|id| taken.contains(id))
    {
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
                .is_some_and(|identity| identity != source_identity && !taken.contains(identity))
        })
        .min_by(|left, right| {
            left.used_percent_for(&thread.model)
                .unwrap_or(f64::MAX)
                .total_cmp(&right.used_percent_for(&thread.model).unwrap_or(f64::MAX))
        })
        .map(|account| account.instance_id.clone())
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

/// Der Zustand fuer den naechsten Versuch, oder `None`, wenn jetzt nichts zu tun ist.
///
/// Der Zaehler gehoert dem Thread, nicht dem Lauf: scheitert der fortgesetzte Lauf wieder, kommt
/// eine neue Run-ID, aber `attempts` und `tried` bleiben erhalten. Beides verfaellt erst nach
/// `TRIED_MEMORY_SECONDS` ohne Versuch.
fn next_attempt(saved: Option<&Entry>, thread: &LimitedThread, now: u64) -> Option<Entry> {
    let mut entry = saved.cloned().unwrap_or_default();
    if now.saturating_sub(entry.last_at) >= TRIED_MEMORY_SECONDS {
        entry.attempts = 0;
    }
    entry
        .tried
        .retain(|_, at| now.saturating_sub(*at) < TRIED_MEMORY_SECONDS);
    if entry.run_id == thread.run_id {
        if entry.done || now.saturating_sub(entry.last_at) < MIN_PASS_SPACING_SECONDS {
            return None;
        }
    } else {
        entry.run_id = thread.run_id.clone();
        entry.message_id = uuid::Uuid::new_v4().to_string();
        entry.done = false;
    }
    (entry.attempts < MAX_ATTEMPTS).then_some(entry)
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
            .filter(|thread| within_window(thread, &limit, clock))
            .collect();
        self.update_failover(|state| {
            state.threads.retain(|id, entry| {
                threads.iter().any(|thread| &thread.id == id)
                    || now.saturating_sub(entry.last_at) < KEEP_ENTRY_SECONDS
            });
        })?;
        if threads.is_empty() {
            return Ok(());
        }
        let mut rpc = client.connect()?;
        let accounts = rpc.claude_accounts()?;
        let mut taken: HashSet<String> = HashSet::new();
        for thread in &threads {
            let key = format!("{SPOKEN_KEY}:{}", thread.id);
            match self.failover_thread(&mut rpc, thread, &accounts, &limit, &mut taken, now) {
                Ok(()) => {
                    spoken.remove(&key);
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
        Ok(())
    }

    fn failover_thread(
        &self,
        rpc: &mut t3::Rpc,
        thread: &LimitedThread,
        accounts: &[ClaudeAccount],
        limit: &LimitCompact,
        taken: &mut HashSet<String>,
        now: u64,
    ) -> Result<()> {
        let state = self.load_failover()?;
        let Some(mut entry) = next_attempt(state.threads.get(&thread.id), thread, now) else {
            return Ok(());
        };
        if !limit.scope_sessions.is_empty() {
            let detail = rpc.thread_detail(&thread.id)?;
            if !in_scope(&detail.native_session_ids, limit) {
                return Ok(());
            }
        }
        let Some(target) = choose(thread, accounts, &entry.tried, limit.threshold, taken) else {
            return Ok(());
        };
        let identity = accounts
            .iter()
            .find(|account| account.instance_id == target)
            .and_then(|account| account.identity.clone());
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
        entry.tried.insert(thread.instance_id.clone(), now);
        let done = entry.clone();
        self.update_failover(|state| {
            state.threads.insert(thread.id.clone(), done);
        })?;
        if let Some(identity) = identity {
            taken.insert(identity);
        }
        let how = if target == thread.instance_id {
            "bleibt auf ihrer Instanz, deren Account wieder frei ist".to_owned()
        } else {
            format!("wechselt von {} auf {target}", thread.instance_id)
        };
        log_event(&format!(
            "T3-Failover: Thread {} {how} und laeuft nach dem Limit sofort weiter",
            thread.id
        ));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::t3::ScopedWindow;

    fn account(id: &str, identity: &str, used: Option<f64>) -> ClaudeAccount {
        ClaudeAccount {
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
            completed_at: DateTime::parse_from_rfc3339("2026-12-28T09:59:00Z")
                .ok()
                .map(|time| time.with_timezone(&Utc)),
        }
    }

    fn pick(
        thread: &LimitedThread,
        accounts: &[ClaudeAccount],
        tried: &[&str],
        taken: &[&str],
    ) -> Option<String> {
        choose(
            thread,
            accounts,
            &tried.iter().map(|id| ((*id).to_owned(), 0)).collect(),
            97.0,
            &taken.iter().map(|id| (*id).to_owned()).collect(),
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
    fn one_login_takes_one_thread_per_pass() {
        let accounts = [
            account("a", "a@x|w", Some(100.0)),
            account("b", "b@x|w", Some(10.0)),
            account("c", "c@x|w", Some(50.0)),
        ];
        assert_eq!(
            pick(&thread("a"), &accounts, &[], &["b@x|w"]).as_deref(),
            Some("c")
        );
        assert_eq!(
            pick(&thread("a"), &accounts, &[], &["b@x|w", "c@x|w"]),
            None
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
        let choice = choose(&thread("b"), &accounts, &tried, 97.0, &HashSet::new());
        assert_eq!(choice.as_deref(), Some("c"));
        let without_c = [accounts[0].clone(), accounts[1].clone()];
        assert_eq!(
            choose(&thread("b"), &without_c, &tried, 97.0, &HashSet::new()),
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
            let Some(mut entry) = next_attempt(saved.as_ref(), &run, now) else {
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
        assert!(next_attempt(Some(&held), &failed_again("run-new"), 2_000).is_none());
        let later = held.last_at + TRIED_MEMORY_SECONDS;
        let Some(fresh) = next_attempt(Some(&held), &failed_again("run-later"), later) else {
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
        assert!(next_attempt(Some(&entry), &failed_again("run-1"), 2_000).is_none());
        let Some(next) = next_attempt(Some(&entry), &failed_again("run-2"), 2_000) else {
            panic!("a new run needs a new attempt");
        };
        assert_eq!(next.attempts, 1);
        assert!(next.tried.contains_key("a"));
        assert!(!next.done);
        assert_eq!(next.run_id, "run-2");
        assert_ne!(next.message_id, entry.message_id);
        entry.done = false;
        assert!(next_attempt(Some(&entry), &failed_again("run-1"), 1_005).is_none());
        assert!(next_attempt(Some(&entry), &failed_again("run-1"), 1_030).is_some());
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

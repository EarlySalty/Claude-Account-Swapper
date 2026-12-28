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

fn free(account: &ClaudeAccount, threshold: f64) -> bool {
    account.usable
        && account
            .used_percent
            .is_some_and(|percent| percent < threshold)
}

/// Waehlt die Instanz, auf der `thread` weiterlaeuft.
///
/// 1. Die eigene Instanz, wenn ihr Account nach dem Scheitern frei gemeldet wurde, etwa weil
///    der Swapper den Login getauscht hat oder das Fenster zurueckgesetzt wurde.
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
    let recovered = free(source, threshold)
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
        .filter(|account| free(account, threshold))
        .filter(|account| {
            account
                .identity
                .as_ref()
                .is_some_and(|identity| identity != source_identity && !taken.contains(identity))
        })
        .min_by(|left, right| {
            left.used_percent
                .unwrap_or(f64::MAX)
                .total_cmp(&right.used_percent.unwrap_or(f64::MAX))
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
        let mut entry = state.threads.get(&thread.id).cloned().unwrap_or_default();
        if entry.run_id == thread.run_id {
            if entry.done
                || entry.attempts >= MAX_ATTEMPTS
                || now.saturating_sub(entry.last_at) < MIN_PASS_SPACING_SECONDS
            {
                return Ok(());
            }
        } else {
            entry
                .tried
                .retain(|_, at| now.saturating_sub(*at) < TRIED_MEMORY_SECONDS);
            if !entry.run_id.is_empty() {
                entry.tried.insert(thread.instance_id.clone(), now);
            }
            entry.run_id = thread.run_id.clone();
            entry.message_id = uuid::Uuid::new_v4().to_string();
            entry.done = false;
            entry.attempts = 0;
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
        rpc.continue_after_limit(thread, &target, &failover_message(), &entry.message_id)?;
        entry.done = true;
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

    fn account(id: &str, identity: &str, used: Option<f64>) -> ClaudeAccount {
        ClaudeAccount {
            instance_id: id.to_owned(),
            identity: Some(identity.to_owned()),
            usable: true,
            checked_at: DateTime::parse_from_rfc3339("2026-12-28T10:00:00Z")
                .ok()
                .map(|time| time.with_timezone(&Utc)),
            used_percent: used,
        }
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
}

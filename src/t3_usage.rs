use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::Utc;

use crate::t3::ClaudeAccount;
use crate::usage::{self, Bucket, CachedUsage, Usage};
use crate::{
    App, PACING_CACHE_MAX_AGE_SECONDS, Profile, SubscriptionInactive, USAGE_CACHE_MAX_AGE_SECONDS,
    atomic_write, limit, log_once, log_problem, needs_refresh, read_access_token, unix_timestamp,
    usage_identity,
};

const ACCOUNTS_MEMO: Duration = Duration::from_secs(30);
const ASK_T3_AFTER_SECONDS: u64 = 6 * 60;

#[derive(Debug, Clone, Copy, PartialEq)]
struct Measurement {
    five_hour: Option<Bucket>,
    seven_day: Bucket,
    checked_at: u64,
}

fn measurement_for(profile: &Profile, accounts: &[ClaudeAccount], now: u64) -> Option<Measurement> {
    let email = profile.email.trim();
    let org = profile.org_id.as_deref().map(str::trim)?;
    if email.is_empty() || org.is_empty() {
        return None;
    }
    accounts
        .iter()
        .filter(|account| {
            account
                .identity
                .as_deref()
                .and_then(|identity| identity.rsplit_once('|'))
                .is_some_and(|(known, workspace)| {
                    known.eq_ignore_ascii_case(email) && workspace == org
                })
        })
        .filter_map(|account| {
            Some(Measurement {
                five_hour: account.five_hour,
                seven_day: account.seven_day?,
                checked_at: u64::try_from(account.checked_at?.timestamp())
                    .ok()?
                    .min(now),
            })
        })
        .max_by_key(|measurement| measurement.checked_at)
}

impl App {
    pub(crate) fn usage_from_t3(&self, profile: &Profile) -> Result<Option<Usage>> {
        match self.measured_by_t3(profile) {
            Err(error) if error.downcast_ref::<SubscriptionInactive>().is_none() => {
                self.log_t3_problem(&format!("Auslastung aus T3 nicht nutzbar: {error:#}"));
                Ok(None)
            }
            result => result,
        }
    }

    fn log_t3_problem(&self, message: &str) {
        if let Ok(mut spoken) = self.error_memo.lock() {
            log_once(&mut spoken, "t3-usage", message);
        }
    }

    fn measured_by_t3(&self, profile: &Profile) -> Result<Option<Usage>> {
        if !self.paths.store.join(limit::TOKEN_FILE).exists() {
            return Ok(None);
        }
        let now = unix_timestamp()?;
        let Some(mut measurement) = measurement_for(profile, &self.t3_accounts(), now) else {
            return Ok(None);
        };
        if now.saturating_sub(measurement.checked_at) > ASK_T3_AFTER_SECONDS {
            if let Err(error) = self.ask_t3_to_measure(now) {
                self.log_t3_problem(&format!("T3 misst gerade nicht neu: {error:#}"));
            }
            if let Some(newer) = measurement_for(profile, &self.t3_accounts(), unix_timestamp()?) {
                measurement = newer;
            }
        }
        self.store_t3_measurement(profile, measurement)
    }

    fn t3_accounts(&self) -> Vec<ClaudeAccount> {
        if let Ok(memo) = self.t3_memo.lock()
            && let Some((read_at, accounts)) = memo.as_ref()
            && read_at.elapsed() < ACCOUNTS_MEMO
        {
            return accounts.clone();
        }
        let client = self.t3_client(&self.load_config().limit_compact);
        let accounts = match client.connect().and_then(|mut rpc| rpc.claude_accounts()) {
            Ok(accounts) => accounts,
            Err(error) => {
                self.log_t3_problem(&format!("Auslastung aus T3 nicht lesbar: {error:#}"));
                Vec::new()
            }
        };
        if let Ok(mut memo) = self.t3_memo.lock() {
            *memo = Some((Instant::now(), accounts.clone()));
        }
        accounts
    }

    fn ask_t3_to_measure(&self, now: u64) -> Result<()> {
        let client = self.t3_client(&self.load_config().limit_compact);
        let mut spoken = std::collections::HashMap::new();
        self.refresh_limits(&client, now, &mut spoken)?;
        if let Ok(mut memo) = self.t3_memo.lock() {
            *memo = None;
        }
        Ok(())
    }

    fn store_t3_measurement(
        &self,
        profile: &Profile,
        measurement: Measurement,
    ) -> Result<Option<Usage>> {
        let token = self
            .usage_credentials(profile)
            .ok()
            .filter(|(credentials, _)| !needs_refresh(credentials))
            .and_then(|(credentials, _)| read_access_token(&credentials).ok());
        let _gate_lock = self.lock_file("usage-gate")?;
        let now = unix_timestamp()?;
        let path = self.gate_path(profile)?;
        let new_gate = !path.exists();
        let mut gate = self.recover_gate(&path)?;
        if new_gate {
            gate.cached = self.read_cached_usage(&profile.name);
        }
        if let Some(token) = token {
            self.refresh_subscription(profile, &token, &mut gate, &path, now)?;
        }
        if gate.subscription.as_ref().is_some_and(|check| {
            check.checked_at <= unix_timestamp().unwrap_or(now) && !check.value.active
        }) {
            return Err(SubscriptionInactive.into());
        }
        let usage = usage::without_five_hour_only_for_active_paid_plans(
            Usage {
                five_hour: measurement.five_hour.unwrap_or_else(Bucket::unlimited),
                seven_day: measurement.seven_day,
            },
            gate.subscription.as_ref().map(|check| &check.value),
        )?;
        if gate
            .cached
            .is_none_or(|cached| cached.fetched_at < measurement.checked_at)
        {
            gate.previous = gate.cached;
            gate.cached = Some(CachedUsage {
                usage,
                fetched_at: measurement.checked_at,
                via_t3: true,
            });
            gate.until = 0;
            atomic_write(&path, &serde_json::to_vec(&gate)?, 0o600)?;
            if let Err(error) =
                self.remember_usage_sample(&profile.name, &usage, measurement.checked_at)
            {
                log_problem(&format!("Auslastungsverlauf nicht gespeichert: {error:#}"));
            }
        }
        Ok(gate
            .cached
            .filter(|cached| now.saturating_sub(cached.fetched_at) <= PACING_CACHE_MAX_AGE_SECONDS)
            .map(|cached| cached.usage.settled(Utc::now())))
    }

    pub(crate) fn accounts_without_figures(&self) -> Result<Vec<String>> {
        let now = unix_timestamp()?;
        let mut identities = std::collections::HashSet::new();
        Ok(self
            .load_profiles()?
            .into_iter()
            .filter(|profile| identities.insert(usage_identity(profile)))
            .filter(|profile| !self.subscription_inactive(profile))
            .filter(|profile| {
                self.read_cached_usage(&profile.name).is_none_or(|cached| {
                    now.saturating_sub(cached.fetched_at) > USAGE_CACHE_MAX_AGE_SECONDS
                })
            })
            .map(|profile| profile.name)
            .collect())
    }
}

pub(crate) fn no_figures_message(name: &str) -> String {
    format!(
        "Auslastung von {name}: seit über {} min keine Zahlen, weder von T3 noch von der API. \
         Limit-Pause und Prognose arbeiten ohne sie.",
        USAGE_CACHE_MAX_AGE_SECONDS / 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::DateTime;

    fn profile(org: &str) -> Profile {
        serde_json::from_value(serde_json::json!({
            "name": "eins", "email": "Jemand@Example.test", "org_id": org, "saved_at": 0
        }))
        .expect("profile")
    }

    fn account(workspace: &str, used: f64, checked: i64) -> ClaudeAccount {
        ClaudeAccount {
            instance_id: "claudeAgent".to_owned(),
            identity: Some(format!("jemand@example.test|{workspace}")),
            usable: true,
            checked_at: DateTime::from_timestamp(checked, 0),
            used_percent: Some(used),
            five_hour: None,
            seven_day: Some(Bucket::new(used, None)),
            scoped: Vec::new(),
        }
    }

    #[test]
    fn only_the_same_login_and_workspace_supplies_figures_and_the_newest_wins() {
        let accounts = [
            account("andere", 99.0, 900),
            account("meine", 10.0, 100),
            account("meine", 20.0, 200),
        ];
        let found = measurement_for(&profile("meine"), &accounts, 1_000).expect("match");
        assert_eq!(found.seven_day.utilization, 20.0);
        assert_eq!(found.checked_at, 200);
        assert_eq!(measurement_for(&profile("fremd"), &accounts, 1_000), None);
    }
}

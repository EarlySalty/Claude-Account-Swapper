use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use serde_json::Value;

use super::model::{Window, WindowKind};
use super::pyramid::default_driver;
use crate::t3;

const SOURCE_TIMEOUT_SECONDS: u64 = 20;
const SCOPED_PREFIX: &str = "seven_day_";
const POOL_DEFAULT: &str = "default";
const POOL_GEMINI: &str = "gemini";
const POOL_THIRD_PARTY: &str = "third-party";

#[derive(Debug, Clone, PartialEq)]
pub struct Pool {
    pub id: String,
    pub label: String,
    pub windows: Vec<Window>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Account {
    pub instance_id: String,
    pub driver: String,
    pub label: String,
    pub usable: bool,
    pub enabled: bool,
    pub checked_at: Option<DateTime<Utc>>,
    pub pools: Vec<Pool>,
    pub models: Vec<String>,
    pub models_complete: bool,
    pub detected_eur: Option<u32>,
    pub from_source: bool,
}

impl Account {
    pub fn offers(&self, model: &str) -> bool {
        let unlisted = !self.models_complete || self.models.is_empty();
        self.models.iter().any(|slug| slug == model)
            || (unlisted && default_driver(model).is_some())
    }

    pub fn forget_source_values(&mut self) {
        if self.from_source {
            self.pools = pools(&self.driver, None);
            self.checked_at = None;
            self.from_source = false;
        }
    }

    pub fn pool_for(&self, model: &str) -> Option<&Pool> {
        let wanted = if model.starts_with("gemini") {
            POOL_GEMINI
        } else {
            POOL_THIRD_PARTY
        };
        self.pools
            .iter()
            .find(|pool| pool.id == wanted)
            .or_else(|| self.pools.iter().find(|pool| pool.id == POOL_DEFAULT))
    }

    pub fn subscribed(&self) -> bool {
        self.enabled
            && (self.detected_eur.is_some()
                || self.pools.iter().any(|pool| !pool.windows.is_empty()))
    }
}

pub trait Sources: Send + Sync {
    fn refresh_limits(&self) -> Result<()>;
    fn t3_config(&self) -> Result<Value>;
    fn t3_shell(&self) -> Result<Value>;
    fn quota(&self, url: &str) -> Result<Value>;
}

pub struct LiveSources {
    pub client: t3::Client,
}

impl Sources for LiveSources {
    fn refresh_limits(&self) -> Result<()> {
        self.client.connect()?.refresh_limits()
    }

    fn t3_config(&self) -> Result<Value> {
        self.client
            .connect()?
            .call("server.getConfig", serde_json::json!({}))
    }

    fn t3_shell(&self) -> Result<Value> {
        self.client.shell()
    }

    fn quota(&self, url: &str) -> Result<Value> {
        let agent = ureq::Agent::new_with_config(
            ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_secs(SOURCE_TIMEOUT_SECONDS)))
                .http_status_as_error(false)
                .build(),
        );
        let mut response = agent.get(url).call().context("usage source unreachable")?;
        let status = response.status().as_u16();
        if status != 200 {
            bail!("usage source answered with HTTP {status}");
        }
        let body = response.body_mut().read_to_string()?;
        serde_json::from_str(&body).context("usage source returned no JSON")
    }
}

fn time(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let text = value?.as_str()?;
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

fn text<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer).and_then(Value::as_str)
}

fn window(driver: &str, value: &Value) -> Option<Window> {
    let id = value.get("id")?.as_str()?.to_owned();
    let used_percent = value.get("usedPercent")?.as_f64()?;
    let kind = match value.get("kind").and_then(Value::as_str) {
        Some("session") => WindowKind::Session,
        _ => WindowKind::Weekly,
    };
    let model_scope = (driver == "claudeAgent")
        .then(|| id.strip_prefix(SCOPED_PREFIX))
        .flatten()
        .filter(|scope| !scope.is_empty())
        .map(str::to_owned);
    Some(Window {
        label: value
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or(&id)
            .to_owned(),
        resets_at: time(value.get("resetsAt")),
        id,
        kind,
        model_scope,
        used_percent,
    })
}

fn pool_of(driver: &str, window_id: &str) -> (&'static str, &'static str) {
    if driver == "antigravity" && window_id.starts_with("gemini-") {
        (POOL_GEMINI, "Gemini")
    } else if driver == "antigravity" && window_id.starts_with("3p-") {
        (POOL_THIRD_PARTY, "Claude & GPT")
    } else {
        (POOL_DEFAULT, "Kontingent")
    }
}

fn pools(driver: &str, windows: Option<&Value>) -> Vec<Pool> {
    let mut pools: Vec<Pool> = Vec::new();
    for window in windows
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|value| window(driver, value))
    {
        let (id, label) = pool_of(driver, &window.id);
        match pools.iter_mut().find(|pool| pool.id == id) {
            Some(pool) => pool.windows.push(window),
            None => pools.push(Pool {
                id: id.to_owned(),
                label: label.to_owned(),
                windows: vec![window],
            }),
        }
    }
    if pools.is_empty() {
        pools.push(Pool {
            id: POOL_DEFAULT.to_owned(),
            label: "Kontingent".to_owned(),
            windows: Vec::new(),
        });
    }
    pools
}

fn normalized(label: &str) -> String {
    label
        .to_ascii_lowercase()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect()
}

fn eur_from_label(driver: &str, label: &str) -> Option<u32> {
    let label = normalized(label);
    match driver {
        "claudeAgent" if label.contains("max20x") => Some(200),
        "claudeAgent" if label.contains("max5x") => Some(100),
        "claudeAgent" if label.starts_with("claudepro") => Some(20),
        "codex" if label.starts_with("chatgptpro") => Some(200),
        "codex" if label.starts_with("chatgptplus") => Some(20),
        _ => None,
    }
}

fn eur_from_tier(tier: &str) -> Option<u32> {
    if tier.contains("max_20x") {
        Some(200)
    } else if tier.contains("max_5x") {
        Some(100)
    } else {
        None
    }
}

fn eur_from_profile(subscription: &Value) -> Option<u32> {
    if subscription.get("active").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    text(subscription, "/reason")
        .and_then(eur_from_tier)
        .or_else(|| (text(subscription, "/plan") == Some("pro")).then_some(20))
}

pub fn login_plan_tiers(files: &[PathBuf]) -> HashMap<String, u32> {
    files
        .iter()
        .filter_map(|file| {
            let login: Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
            let email = text(&login, "/oauthAccount/emailAddress")?.to_ascii_lowercase();
            let eur = text(&login, "/oauthAccount/organizationRateLimitTier")
                .and_then(eur_from_tier)
                .or_else(|| {
                    (text(&login, "/oauthAccount/organizationType") == Some("claude_pro"))
                        .then_some(20)
                })?;
            Some((email, eur))
        })
        .collect()
}

pub fn saved_plan_tiers(store: &Path) -> HashMap<String, u32> {
    let mut newest: HashMap<String, (u64, u32)> = HashMap::new();
    let entries = std::fs::read_dir(store).into_iter().flatten().flatten();
    for entry in entries {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("profile-check-") {
            continue;
        }
        let Some(check) = std::fs::read(entry.path())
            .ok()
            .and_then(|data| serde_json::from_slice::<Value>(&data).ok())
        else {
            continue;
        };
        let (Some(email), Some(eur)) = (
            text(&check, "/account/email"),
            check
                .pointer("/account/subscription")
                .and_then(eur_from_profile),
        ) else {
            continue;
        };
        let checked = check.get("checked_at").and_then(Value::as_u64).unwrap_or(0);
        let email = email.to_ascii_lowercase();
        if newest.get(&email).is_none_or(|(at, _)| *at <= checked) {
            newest.insert(email, (checked, eur));
        }
    }
    newest
        .into_iter()
        .map(|(email, (_, eur))| (email, eur))
        .collect()
}

fn account(provider: &Value, tiers: &HashMap<String, u32>) -> Option<Account> {
    let instance_id = provider.get("instanceId")?.as_str()?.to_owned();
    let driver = provider.get("driver")?.as_str()?.to_owned();
    let enabled = provider.get("enabled").and_then(Value::as_bool) == Some(true);
    let ready = text(provider, "/status") == Some("ready");
    let authenticated = text(provider, "/auth/status") == Some("authenticated");
    let plan_label = text(provider, "/auth/label").or_else(|| text(provider, "/auth/type"));
    let detected_eur = plan_label
        .and_then(|label| eur_from_label(&driver, label))
        .or_else(|| {
            let email = text(provider, "/auth/email")?.to_ascii_lowercase();
            (driver == "claudeAgent")
                .then(|| tiers.get(&email).copied())
                .flatten()
        });
    let models = provider
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|model| model.get("slug")?.as_str().map(str::to_owned))
        .collect();
    Some(Account {
        label: text(provider, "/displayName")
            .unwrap_or(&instance_id)
            .to_owned(),
        usable: enabled && ready && authenticated,
        enabled,
        checked_at: time(provider.pointer("/usageLimits/checkedAt")),
        pools: pools(&driver, provider.pointer("/usageLimits/windows")),
        models,
        models_complete: provider.get("modelsIncomplete").and_then(Value::as_bool) != Some(true),
        detected_eur,
        from_source: false,
        instance_id,
        driver,
    })
}

pub fn parse_accounts(config: &Value, tiers: &HashMap<String, u32>) -> Result<Vec<Account>> {
    let providers = config
        .get("providers")
        .and_then(Value::as_array)
        .context("T3 configuration has no provider list")?;
    Ok(providers
        .iter()
        .filter_map(|provider| account(provider, tiers))
        .collect())
}

pub fn apply_quota(accounts: &mut [Account], quota: &Value, now: DateTime<Utc>) -> Result<()> {
    ensure!(
        quota.get("version").and_then(Value::as_u64) == Some(1),
        "usage source has an unknown version"
    );
    let entries = quota
        .get("accounts")
        .and_then(Value::as_array)
        .context("usage source has no accounts")?;
    for entry in entries {
        let Some(id) = entry
            .get("providerInstanceId")
            .or_else(|| entry.get("id"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let Some(account) = accounts.iter_mut().find(|account| {
            account.instance_id == id && account.pools.iter().all(|pool| pool.windows.is_empty())
        }) else {
            continue;
        };
        account.pools = pools(&account.driver, entry.get("windows"));
        account.checked_at = Some(now);
        account.from_source = true;
    }
    Ok(())
}

pub fn charged_instance(accounts: &[Account], instance_id: &str, model: &str) -> String {
    let harness_run = default_driver(model) == Some("codex")
        && accounts
            .iter()
            .any(|account| account.instance_id == instance_id && account.driver == "claudeAgent");
    harness_run
        .then(|| codex_account(accounts))
        .flatten()
        .map_or_else(
            || instance_id.to_owned(),
            |account| account.instance_id.clone(),
        )
}

pub fn codex_account(accounts: &[Account]) -> Option<&Account> {
    let mut codex = accounts.iter().filter(|account| account.driver == "codex");
    accounts
        .iter()
        .find(|account| account.instance_id == "codex" && account.driver == "codex")
        .or_else(|| codex.next())
}

pub fn running_by_account(shell: &Value, accounts: &[Account]) -> Result<HashMap<String, u32>> {
    let threads = shell
        .get("threads")
        .and_then(Value::as_array)
        .context("T3 overview has no thread list")?;
    let mut running = HashMap::new();
    for thread in threads {
        let gone = ["archivedAt", "deletedAt"]
            .iter()
            .any(|field| thread.get(field).is_some_and(|value| !value.is_null()));
        let native_subagent = text(thread, "/lineage/relationshipToParent") == Some("subagent")
            && text(thread, "/creationSource") == Some("provider");
        if gone || native_subagent || !t3::is_busy(thread) {
            continue;
        }
        let Some(instance) = text(thread, "/modelSelection/instanceId")
            .or_else(|| text(thread, "/providerInstanceId"))
        else {
            continue;
        };
        let model = text(thread, "/modelSelection/model").unwrap_or_default();
        *running
            .entry(charged_instance(accounts, instance, model))
            .or_insert(0) += 1;
    }
    Ok(running)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn provider(instance: &str, driver: &str, label: &str, windows: Value) -> Value {
        json!({
            "instanceId": instance, "driver": driver, "enabled": true, "status": "ready",
            "auth": {"status": "authenticated", "email": "Someone@Example.test", "label": label},
            "usageLimits": {"checkedAt": "2030-01-01T00:00:00Z", "windows": windows},
            "models": [{"slug": "model-a"}],
        })
    }

    #[test]
    fn accounts_of_all_drivers_split_into_pools_and_plans() {
        let config = json!({"providers": [
            provider("c", "claudeAgent", "Claude Max 5x Subscription", json!([
                {"id": "seven_day_tiny", "kind": "weekly", "usedPercent": 1}
            ])),
            provider("g", "antigravity", "Account", json!([
                {"id": "gemini-5h", "kind": "session", "usedPercent": 1},
                {"id": "3p-weekly", "kind": "weekly", "usedPercent": 2}
            ])),
            provider("x", "codex", "Account", json!([
                {"id": "primary", "kind": "monthly", "label": "Monthly", "usedPercent": 3}
            ])),
            provider("o", "opencode", "Account", json!([])),
        ]});
        let accounts = parse_accounts(&config, &HashMap::new()).unwrap();
        assert_eq!(accounts[0].detected_eur, Some(100));
        assert_eq!(
            accounts[0].pools[0].windows[0].model_scope.as_deref(),
            Some("tiny")
        );
        let pools: Vec<&str> = accounts[1]
            .pools
            .iter()
            .map(|pool| pool.id.as_str())
            .collect();
        assert_eq!(pools, ["gemini", "third-party"]);
        assert_eq!(accounts[1].pool_for("gemini-x").unwrap().id, "gemini");
        assert_eq!(accounts[1].pool_for("claude-x").unwrap().id, "third-party");
        assert_eq!(accounts[2].pools[0].windows[0].kind, WindowKind::Weekly);
        assert_eq!(accounts[2].pools[0].windows[0].label, "Monthly");
        assert!(accounts[2].subscribed());
        assert!(!accounts[3].subscribed());
    }

    #[test]
    fn an_unnamed_claude_plan_takes_the_size_the_switcher_saved() {
        let store = tempfile::tempdir().unwrap();
        std::fs::write(
            store.path().join("profile-check-1.json"),
            json!({"checked_at": 5, "account": {"email": "someone@example.test",
                "subscription": {"active": true, "plan": "max",
                "reason": "rate_limit_tier=default_claude_max_20x"}}})
            .to_string(),
        )
        .unwrap();
        let config = json!({"providers": [provider("c", "claudeAgent", "Other", json!([]))]});
        let accounts = parse_accounts(&config, &saved_plan_tiers(store.path())).unwrap();
        assert_eq!(accounts[0].detected_eur, Some(200));
    }

    #[test]
    fn an_unnamed_claude_plan_takes_the_size_of_its_own_login() {
        let home = tempfile::tempdir().unwrap();
        let file = |name: &str, login: Value| {
            let path = home.path().join(name);
            std::fs::write(&path, json!({"oauthAccount": login}).to_string()).unwrap();
            path
        };
        let files = [
            home.path().join("missing.json"),
            file(
                "max.json",
                json!({"emailAddress": "Someone@example.test",
                    "organizationRateLimitTier": "default_claude_max_20x"}),
            ),
            file(
                "pro.json",
                json!({"emailAddress": "pro@example.test", "organizationType": "claude_pro"}),
            ),
            file("none.json", json!({"emailAddress": "none@example.test"})),
        ];
        let tiers = login_plan_tiers(&files);
        assert_eq!(tiers.len(), 2);
        assert_eq!(tiers["pro@example.test"], 20);
        let config = json!({"providers": [provider("c", "claudeAgent", "Other", json!([]))]});
        let accounts = parse_accounts(&config, &tiers).unwrap();
        assert_eq!(accounts[0].detected_eur, Some(200));
    }

    #[test]
    fn an_http_source_fills_only_accounts_without_windows() {
        let config = json!({"providers": [
            provider("empty", "antigravity", "Account", json!([])),
            provider("full", "antigravity", "Account", json!([
                {"id": "gemini-5h", "kind": "session", "usedPercent": 1}
            ])),
        ]});
        let mut accounts = parse_accounts(&config, &HashMap::new()).unwrap();
        let quota = json!({"version": 1, "accounts": [
            {"id": "empty", "windows": [{"id": "gemini-5h", "kind": "session", "usedPercent": 7}]},
            {"id": "full", "windows": [{"id": "gemini-5h", "kind": "session", "usedPercent": 9}]}
        ]});
        apply_quota(&mut accounts, &quota, Utc::now()).unwrap();
        assert_eq!(accounts[0].pools[0].windows[0].used_percent, 7.0);
        assert_eq!(accounts[1].pools[0].windows[0].used_percent, 1.0);
    }

    #[test]
    fn running_threads_count_per_account_without_native_subagents() {
        let config = json!({"providers": [
            provider("claude-one", "claudeAgent", "A", json!([])),
            provider("codex", "codex", "A", json!([])),
            provider("other", "antigravity", "A", json!([])),
        ]});
        let accounts = parse_accounts(&config, &HashMap::new()).unwrap();
        let thread = |status: &str, model: &str, extra: Value| {
            let mut thread = json!({"status": status, "providerInstanceId": "claude-one",
                "modelSelection": {"instanceId": "claude-one", "model": model}});
            for (key, value) in extra.as_object().unwrap() {
                thread[key] = value.clone();
            }
            thread
        };
        let shell = json!({"threads": [
            thread("running", "claude-x", json!({})),
            thread("idle", "claude-x", json!({})),
            thread("running", "gpt-6-x", json!({})),
            thread("running", "claude-x", json!({"archivedAt": "2030-01-01T00:00:00Z"})),
            thread("running", "claude-x", json!({"creationSource": "provider",
                "lineage": {"relationshipToParent": "subagent"}})),
            thread("running", "claude-x", json!({"creationSource": "server",
                "lineage": {"relationshipToParent": "subagent"}})),
        ]});
        let running = running_by_account(&shell, &accounts).unwrap();
        assert_eq!(running["claude-one"], 2);
        assert_eq!(running["codex"], 1);
        for instance in ["other", "unknown"] {
            assert_eq!(charged_instance(&accounts, instance, "gpt-6-x"), instance);
        }
        assert_eq!(
            charged_instance(&accounts, "claude-one", "gpt-6-x"),
            "codex"
        );
    }

    #[test]
    fn a_name_of_no_known_family_is_offered_only_when_listed() {
        let config = json!({"providers": [provider("a", "grok", "A", json!([]))]});
        let listed = parse_accounts(&config, &HashMap::new()).unwrap().remove(0);
        let mut empty = listed.clone();
        empty.models.clear();
        let mut incomplete = listed.clone();
        incomplete.models_complete = false;
        for account in [&empty, &incomplete] {
            for known in ["gpt-x", "claude-x", "gemini-x", "grok-x"] {
                assert!(account.offers(known), "{known}");
            }
            assert!(!account.offers("short"));
        }
        assert!(incomplete.offers("model-a"));
        assert!(!listed.offers("grok-x"));
    }
}

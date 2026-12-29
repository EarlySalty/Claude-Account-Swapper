use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use chrono::Utc;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::t3::{self, ClaudeAccount};
use crate::usage::{Bucket, CachedUsage, Candidate, Usage};
use crate::{App, USAGE_CACHE_MAX_AGE_SECONDS, atomic_write, log_once, unix_timestamp};

pub(crate) const MAIN_INSTANCE: &str = "claudeAgent";
const CLAUDE_DRIVER: &str = "claudeAgent";
const LINKED_ENTRIES: [&str; 5] = [
    "settings.json",
    "CLAUDE.md",
    "agents",
    "commands",
    "output-styles",
];
const SKILLS: &str = "skills";
const FOREIGN_SKILLS: &str = "synced";
const MEASURE_AFTER_SECONDS: u64 = 6 * 60;

#[derive(Debug, Clone)]
pub(crate) struct Layout {
    pub main: PathBuf,
    pub t3_settings: PathBuf,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Home {
    pub dir: PathBuf,
    pub instances: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Homes {
    pub main_instances: Vec<String>,
    pub separate: Vec<Home>,
}

impl Default for Homes {
    fn default() -> Self {
        Self {
            main_instances: vec![MAIN_INSTANCE.to_owned()],
            separate: Vec::new(),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Settings {
    provider_instances: BTreeMap<String, Instance>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Instance {
    driver: String,
    config: InstanceConfig,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct InstanceConfig {
    home_path: Option<String>,
}

fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

fn expanded(text: &str, user_home: &Path) -> PathBuf {
    match text.strip_prefix("~/") {
        Some(rest) => user_home.join(rest),
        None if text == "~" => user_home.to_owned(),
        None => PathBuf::from(text),
    }
}

impl Layout {
    pub(crate) fn of(user_home: &Path) -> Self {
        Self {
            main: user_home.join(".claude"),
            t3_settings: user_home.join(".t3/userdata/settings.json"),
        }
    }

    pub(crate) fn homes(&self) -> Result<Homes> {
        let data = match fs::read(&self.t3_settings) {
            Ok(data) => data,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Homes::default()),
            Err(error) => return Err(error).context("T3-Einstellungen nicht lesbar"),
        };
        let settings: Settings = serde_json::from_slice(&data)
            .map_err(|_| anyhow::anyhow!("T3-Einstellungen sind nicht zu verstehen"))?;
        let user_home = self.main.parent().unwrap_or(Path::new("/"));
        let main = canonical(&self.main);
        let mut homes = Homes {
            main_instances: Vec::new(),
            separate: Vec::new(),
        };
        if !settings.provider_instances.contains_key(MAIN_INSTANCE) {
            homes.main_instances.push(MAIN_INSTANCE.to_owned());
        }
        for (id, instance) in settings.provider_instances {
            if instance.driver != CLAUDE_DRIVER {
                continue;
            }
            let dir = instance
                .config
                .home_path
                .as_deref()
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(|path| canonical(&expanded(path, user_home)))
                .filter(|dir| *dir != main);
            let Some(dir) = dir else {
                homes.main_instances.push(id);
                continue;
            };
            match homes.separate.iter_mut().find(|home| home.dir == dir) {
                Some(home) => home.instances.push(id),
                None => homes.separate.push(Home {
                    dir,
                    instances: vec![id],
                }),
            }
        }
        Ok(homes)
    }
}

pub(crate) fn home_key(dir: &Path) -> String {
    let name = dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("home")
        .trim_start_matches('.');
    let digest = format!("{:x}", Sha256::digest(dir.as_os_str().as_encoded_bytes()));
    format!("{name}-{}", &digest[..8])
}

fn login_of(claude_json: &Path) -> Option<(String, String)> {
    let value: Value = serde_json::from_slice(&fs::read(claude_json).ok()?).ok()?;
    let text = |pointer: &str| {
        value
            .pointer(pointer)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    Some((
        text("/oauthAccount/emailAddress")?,
        text("/oauthAccount/organizationUuid")?,
    ))
}

fn measured(accounts: &[ClaudeAccount], instances: &[String], now: u64) -> Option<CachedUsage> {
    accounts
        .iter()
        .filter(|account| instances.contains(&account.instance_id))
        .filter_map(|account| {
            let checked_at = u64::try_from(account.checked_at?.timestamp()).ok()?;
            Some(CachedUsage {
                usage: Usage {
                    five_hour: account.five_hour.unwrap_or_else(Bucket::unlimited),
                    seven_day: account.seven_day?,
                },
                fetched_at: checked_at.min(now),
                via_t3: true,
            })
        })
        .max_by_key(|cached| cached.fetched_at)
}

fn report(spoken: &mut HashMap<String, String>, key: &str, message: Result<(), String>) {
    match message {
        Ok(()) => {
            spoken.remove(key);
        }
        Err(message) => log_once(spoken, key, &message),
    }
}

fn link(source: &Path, target: &Path) -> Result<(), String> {
    let existing = fs::symlink_metadata(target);
    if !source.exists() {
        if existing.is_ok() && fs::read_link(target).is_ok_and(|to| to == source) {
            fs::remove_file(target).map_err(|error| format!("{}: {error}", target.display()))?;
        }
        return Ok(());
    }
    match existing {
        Err(error) if error.kind() == ErrorKind::NotFound => symlink(source, target)
            .map_err(|error| format!("{} nicht zu verlinken: {error}", target.display())),
        Err(error) => Err(format!("{} nicht lesbar: {error}", target.display())),
        Ok(_) if canonical(target) == canonical(source) => Ok(()),
        Ok(_) => Err(format!(
            "{} ist eine eigene Datei und bleibt unangetastet; {} gilt dort nicht",
            target.display(),
            source.display()
        )),
    }
}

fn skill_names(main: &Path, home: &Path) -> Vec<std::ffi::OsString> {
    let listed = |dir: &Path| {
        fs::read_dir(dir.join(SKILLS))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.file_name())
            .collect::<Vec<_>>()
    };
    let mut names = listed(main);
    names.extend(listed(home).into_iter().filter(|name| {
        fs::read_link(home.join(SKILLS).join(name))
            .is_ok_and(|to| to == main.join(SKILLS).join(name))
    }));
    names.retain(|name| name != FOREIGN_SKILLS);
    names.sort();
    names.dedup();
    names
}

fn link_home(main: &Path, home: &Path, spoken: &mut HashMap<String, String>) {
    if !home.is_dir() || canonical(home) == canonical(main) {
        return;
    }
    for name in LINKED_ENTRIES {
        let result = link(&main.join(name), &home.join(name));
        report(spoken, &format!("link:{name}"), result);
    }
    let names = skill_names(main, home);
    if names.is_empty() {
        return;
    }
    if let Err(error) = fs::create_dir_all(home.join(SKILLS)) {
        log_once(
            spoken,
            "link:skills",
            &format!("{} nicht anzulegen: {error}", home.join(SKILLS).display()),
        );
        return;
    }
    for name in names {
        let result = link(
            &main.join(SKILLS).join(&name),
            &home.join(SKILLS).join(&name),
        );
        report(
            spoken,
            &format!("link:skills/{}", name.to_string_lossy()),
            result,
        );
    }
}

impl App {
    pub(crate) fn homes(&self) -> Result<Homes> {
        match &self.layout {
            Some(layout) => layout.homes(),
            None => Ok(Homes::default()),
        }
    }

    pub(crate) fn instances(&self) -> Vec<String> {
        match &self.account {
            Some(home) => home.instances.clone(),
            None => self.homes().unwrap_or_default().main_instances,
        }
    }

    pub(crate) fn account_key(&self) -> Option<String> {
        self.account.as_ref().map(|home| home_key(&home.dir))
    }

    pub(crate) fn scoped_file(&self, name: &str) -> PathBuf {
        let Some(key) = self.account_key() else {
            return self.paths.store.join(name);
        };
        match name.rsplit_once('.') {
            Some((stem, extension)) => self.paths.store.join(format!("{stem}-{key}.{extension}")),
            None => self.paths.store.join(format!("{name}-{key}")),
        }
    }

    pub(crate) fn for_home(&self, home: Home) -> App {
        let mut app = self.clone();
        app.paths.credentials = home.dir.join(".credentials.json");
        app.paths.claude_json = home.dir.join(".claude.json");
        app.account = Some(home);
        app.active_memo = Arc::new(Mutex::new(None));
        app.live_account_memo = Arc::new(Mutex::new(None));
        app
    }

    pub(crate) fn hook_home(&self) -> Result<Option<App>> {
        let (None, Some(layout)) = (&self.account, &self.layout) else {
            return Ok(None);
        };
        let Some(current) = self.paths.credentials.parent().map(canonical) else {
            return Ok(None);
        };
        if current == canonical(&layout.main) {
            return Ok(None);
        }
        Ok(layout
            .homes()?
            .separate
            .into_iter()
            .find(|home| home.dir == current)
            .map(|home| self.for_home(home)))
    }

    pub(crate) fn account_candidate(&self, now: u64) -> Option<Candidate> {
        let home = self.account.as_ref()?;
        let measured: Option<CachedUsage> = fs::read(self.scoped_file("instance-usage.json"))
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok());
        let profile = login_of(&self.paths.claude_json).and_then(|(email, org)| {
            self.load_profiles().ok()?.into_iter().find(|profile| {
                profile.email.trim().eq_ignore_ascii_case(&email)
                    && profile.org_id.as_deref().map(str::trim) == Some(org.as_str())
            })
        });
        let saved = profile
            .as_ref()
            .and_then(|profile| self.read_cached_usage(&profile.name));
        [measured, saved]
            .into_iter()
            .flatten()
            .filter(|cached| now.saturating_sub(cached.fetched_at) <= USAGE_CACHE_MAX_AGE_SECONDS)
            .max_by_key(|cached| cached.fetched_at)
            .map(|cached| Candidate {
                name: home_key(&home.dir),
                usage: cached.usage.settled(Utc::now()),
                stops: profile.map(|profile| profile.limits).unwrap_or_default(),
            })
    }

    fn remember_account_usage(&self, client: &t3::Client, spoken: &mut HashMap<String, String>) {
        let Some(home) = self.account.as_ref() else {
            return;
        };
        let mut read = || -> Result<()> {
            let mut accounts = client.connect()?.claude_accounts()?;
            let now = unix_timestamp()?;
            if measured(&accounts, &home.instances, now)
                .is_none_or(|cached| now.saturating_sub(cached.fetched_at) > MEASURE_AFTER_SECONDS)
            {
                self.refresh_limits(client, now, spoken)?;
                accounts = client.connect()?.claude_accounts()?;
            }
            if let Some(cached) = measured(&accounts, &home.instances, unix_timestamp()?) {
                atomic_write(
                    &self.scoped_file("instance-usage.json"),
                    &serde_json::to_vec(&cached)?,
                    0o600,
                )?;
            }
            Ok(())
        };
        let result = read().map_err(|error| {
            format!(
                "Auslastung für {} aus T3 nicht lesbar: {error:#}",
                home.dir.display()
            )
        });
        report(spoken, "home-usage", result);
    }

    pub(crate) fn separate_homes_tick(&self, spoken: &mut HashMap<String, String>) {
        let Some(layout) = &self.layout else {
            return;
        };
        let homes = match layout.homes() {
            Ok(homes) => {
                spoken.remove("homes");
                homes
            }
            Err(error) => {
                log_once(spoken, "homes", &format!("{error:#}"));
                return;
            }
        };
        for home in homes.separate {
            let app = self.for_home(home.clone());
            let Ok(mut all) = self.home_spoken.lock() else {
                return;
            };
            let spoken = all.entry(home_key(&home.dir)).or_default();
            link_home(&layout.main, &home.dir, spoken);
            let config = app.load_config();
            let client = app.t3_client(&config.limit_compact);
            app.remember_account_usage(&client, spoken);
            let result = app.limit_tick(&config, spoken).map_err(|error| {
                format!(
                    "Limit-Pause für {} fehlgeschlagen: {error:#}",
                    home.dir.display()
                )
            });
            report(spoken, "limit-error", result);
            app.subagent_compact_tick(spoken);
            app.idle_compact_tick(spoken);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn layout(root: &Path, instances: Value) -> Layout {
        let layout = Layout::of(root);
        let parent = layout.t3_settings.parent().map(Path::to_owned);
        std::fs::create_dir_all(parent.unwrap_or_default()).unwrap();
        std::fs::write(
            &layout.t3_settings,
            json!({ "providerInstances": instances }).to_string(),
        )
        .unwrap();
        layout
    }

    #[test]
    fn every_claude_instance_belongs_to_exactly_one_home() {
        let root = tempfile::tempdir().unwrap();
        let root = canonical(root.path());
        std::fs::create_dir_all(root.join(".claude")).unwrap();
        let layout = layout(
            &root,
            json!({
                "claudeAgent": { "driver": "claudeAgent", "config": { "homePath": "" } },
                "same": { "driver": "claudeAgent", "config": { "homePath": "~/.claude" } },
                "second": { "driver": "claudeAgent", "config": { "homePath": "~/.claude-2" } },
                "third": { "driver": "claudeAgent", "config": { "homePath": root.join(".claude-3") } },
                "other": { "driver": "codex", "config": { "homePath": "~/.codex" } }
            }),
        );
        let homes = layout.homes().unwrap();
        assert_eq!(homes.main_instances, vec!["claudeAgent", "same"]);
        assert_eq!(
            homes.separate,
            vec![
                Home {
                    dir: root.join(".claude-2"),
                    instances: vec!["second".to_owned()]
                },
                Home {
                    dir: root.join(".claude-3"),
                    instances: vec!["third".to_owned()]
                },
            ]
        );
    }

    #[test]
    fn links_are_created_once_and_never_replace_a_real_file() {
        let root = tempfile::tempdir().unwrap();
        let main = root.path().join("main");
        let home = root.path().join("home");
        std::fs::create_dir_all(main.join("skills/own")).unwrap();
        std::fs::create_dir_all(main.join("skills/synced")).unwrap();
        std::fs::create_dir_all(home.join("skills/synced")).unwrap();
        std::fs::write(main.join("settings.json"), "{}").unwrap();
        std::fs::write(main.join("CLAUDE.md"), "rules").unwrap();
        std::fs::write(home.join("CLAUDE.md"), "kept").unwrap();
        let mut spoken = HashMap::new();
        link_home(&main, &home, &mut spoken);
        link_home(&main, &home, &mut spoken);
        assert_eq!(
            std::fs::read_link(home.join("settings.json")).unwrap(),
            main.join("settings.json")
        );
        assert_eq!(
            std::fs::read_link(home.join("skills/own")).unwrap(),
            main.join("skills/own")
        );
        assert!(std::fs::read_link(home.join("skills/synced")).is_err());
        assert_eq!(
            std::fs::read_to_string(home.join("CLAUDE.md")).unwrap(),
            "kept"
        );
        assert_eq!(spoken.keys().collect::<Vec<_>>(), vec!["link:CLAUDE.md"]);
        std::fs::remove_dir(main.join("skills/own")).unwrap();
        link_home(&main, &home, &mut spoken);
        assert!(std::fs::symlink_metadata(home.join("skills/own")).is_err());
    }

    #[test]
    fn a_main_home_listed_as_separate_is_never_linked_onto_itself() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("settings.json"), "{}").unwrap();
        let mut spoken = HashMap::new();
        link_home(root.path(), root.path(), &mut spoken);
        assert!(std::fs::read_link(root.path().join("settings.json")).is_err());
    }
}

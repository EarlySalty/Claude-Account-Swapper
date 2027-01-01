mod engine;
mod measure;
mod model;
mod pyramid;
mod rules;
mod server;
mod sources;
mod store;

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use serde::Deserialize;

use self::engine::{Engine, Setup};
use self::pyramid::ModelNames;
use self::sources::LiveSources;
use self::store::Store;
use crate::{t3, web};

const DEFAULT_T3_URL: &str = "http://127.0.0.1:3773";
const DEFAULT_T3_BIN: &str = "~/.local/bin/t3";
const DEFAULT_DIRECTORY: &str = "~/.claude-account-distributor";
const DEFAULT_POLL_SECONDS: u64 = 300;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct QuotaSource {
    url: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Config {
    database_url: String,
    pyramid_path: String,
    t3_url: Option<String>,
    t3_bin: Option<String>,
    effort_defaults_path: Option<String>,
    #[serde(default)]
    model_aliases: HashMap<String, String>,
    #[serde(default)]
    harness_prefixes: Vec<String>,
    #[serde(default)]
    quota_sources: Vec<QuotaSource>,
    poll_seconds: Option<u64>,
    state_path: Option<String>,
}

fn expand(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => Path::new(&home).join(rest),
        _ => PathBuf::from(path),
    }
}

fn read_config(path: &Path) -> Result<Config> {
    let data = fs::read(path)
        .with_context(|| format!("Konfiguration {} ist nicht lesbar", path.display()))?;
    serde_json::from_slice(&data).map_err(|error| {
        anyhow!(
            "Konfiguration ungültig (Zeile {}, Spalte {})",
            error.line(),
            error.column()
        )
    })
}

pub fn default_socket() -> PathBuf {
    expand(DEFAULT_DIRECTORY).join("distributor.sock")
}

pub fn run(switcher_store: &Path, socket: &Path, config: &Path) -> Result<()> {
    let config = read_config(config)?;
    let names = ModelNames {
        aliases: config.model_aliases,
        harness_prefixes: config.harness_prefixes,
    };
    ensure!(
        names.is_complete(),
        "Konfiguration ungültig: modelAliases und harnessPrefixes dürfen keine leeren Einträge enthalten"
    );
    if names.harness_prefixes.is_empty() {
        eprintln!("harnessPrefixes is empty: harness models are assigned to the Codex accounts");
    }
    let store = Store::new(&config.database_url)?;
    let client = t3::Client::new(
        config.t3_url.as_deref().unwrap_or(DEFAULT_T3_URL),
        switcher_store.join("t3-bearer"),
        expand(config.t3_bin.as_deref().unwrap_or(DEFAULT_T3_BIN)),
    );
    let server = web::bind_socket(socket)?;
    fs::set_permissions(socket, fs::Permissions::from_mode(0o600))?;
    let directory = socket
        .parent()
        .context("Der Socket braucht ein Verzeichnis.")?;
    let setup = Setup {
        pyramid_path: expand(&config.pyramid_path),
        effort_defaults_path: config.effort_defaults_path.as_deref().map(expand),
        names,
        quota_urls: config.quota_sources.into_iter().map(|s| s.url).collect(),
        state_path: config
            .state_path
            .as_deref()
            .map_or_else(|| directory.join("settings.json"), expand),
        switcher_store: switcher_store.to_path_buf(),
        user_home: expand("~/"),
    };
    let (engine, queue) = Engine::new(setup, Box::new(LiveSources { client }), store);
    let engine = Arc::new(engine);
    let writer = Arc::clone(&engine);
    thread::spawn(move || writer.write_decisions(queue));
    let poller = Arc::clone(&engine);
    let pause = Duration::from_secs(config.poll_seconds.unwrap_or(DEFAULT_POLL_SECONDS).max(1));
    thread::spawn(move || {
        loop {
            if catch_unwind(AssertUnwindSafe(|| poller.poll())).is_err() {
                eprintln!("poll failed, trying again");
            }
            thread::sleep(pause);
        }
    });
    server::serve(&server, engine)
}

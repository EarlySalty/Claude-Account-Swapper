use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration as Pause, Instant};

use anyhow::{Result, bail};
use chrono::{Duration, SecondsFormat};
use postgres::config::Host;

use super::*;
use crate::distributor::engine::Setup;
use crate::distributor::pyramid::ModelNames;
use crate::distributor::rules::Settings;
use crate::distributor::sources::Sources;
use crate::distributor::store::Store;

const UNREACHABLE: &str = "postgres://nobody@127.0.0.1:1/none";

#[derive(Default, Clone)]
struct Fake {
    config: Arc<Mutex<Option<Value>>>,
    threads: Option<Value>,
    hang: Arc<AtomicBool>,
    quota: Arc<Mutex<Option<Value>>>,
    refreshed: Arc<Mutex<Option<Value>>>,
    refresh_fails: Arc<AtomicBool>,
}

impl Sources for Fake {
    fn refresh_limits(&self) -> Result<()> {
        if self.refresh_fails.load(Ordering::SeqCst) {
            bail!("refresh refused");
        }
        if let Some(config) = self.refreshed.lock().unwrap().take() {
            *self.config.lock().unwrap() = Some(config);
        }
        Ok(())
    }

    fn t3_config(&self) -> Result<Value> {
        while self.hang.load(Ordering::SeqCst) {
            thread::sleep(Pause::from_millis(10));
        }
        match self.config.lock().unwrap().clone() {
            Some(config) => Ok(config),
            None => bail!("T3 is down"),
        }
    }

    fn t3_shell(&self) -> Result<Value> {
        match &self.threads {
            Some(threads) => Ok(threads.clone()),
            None => bail!("T3 is down"),
        }
    }

    fn quota(&self, _url: &str) -> Result<Value> {
        match self.quota.lock().unwrap().clone() {
            Some(quota) => Ok(quota),
            None => bail!("bridge is down"),
        }
    }
}

fn stamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn times() -> (DateTime<Utc>, DateTime<Utc>) {
    let now = DateTime::from_timestamp_millis(Utc::now().timestamp_millis()).unwrap();
    (now, now + Duration::hours(100))
}

fn fake(instance: &str, checked: DateTime<Utc>, reset: DateTime<Utc>) -> Fake {
    Fake {
        config: Arc::new(Mutex::new(Some(json!({"providers": [{
            "instanceId": instance, "driver": "claudeAgent", "displayName": "Account A",
            "enabled": true, "status": "ready",
            "auth": {"status": "authenticated", "label": "Claude Max 5x Subscription"},
            "models": [{"slug": "claude-test-1"}],
            "usageLimits": {"checkedAt": stamp(checked), "windows": [
                {"id": "five_hour", "kind": "session", "label": "5h", "usedPercent": 10.0},
                {"id": "seven_day", "kind": "weekly", "label": "7d", "usedPercent": 10.0,
                 "resetsAt": stamp(reset)}
            ]}
        }]})))),
        threads: Some(json!({"threads": []})),
        hang: Arc::default(),
        quota: Arc::default(),
        ..Fake::default()
    }
}

fn setup(dir: &Path, quota_urls: Vec<String>) -> Setup {
    let pyramid_path = dir.join("pyramid.json");
    std::fs::write(
        &pyramid_path,
        r#"{"version":1,"rollen":{"build":{"modelle":["claude-test-1"]}}}"#,
    )
    .unwrap();
    Setup {
        pyramid_path,
        effort_defaults_path: None,
        names: ModelNames {
            harness_prefixes: vec!["gpt-h-".to_owned()],
            ..ModelNames::default()
        },
        quota_urls,
        state_path: dir.join("settings.json"),
        switcher_store: dir.to_path_buf(),
        user_home: dir.to_path_buf(),
    }
}

fn engine(setup: Setup, sources: Fake, url: &str) -> (Arc<Engine>, thread::JoinHandle<()>) {
    let (engine, queue) = Engine::new(setup, Box::new(sources), Store::new(url).unwrap());
    let engine = Arc::new(engine);
    let writer = Arc::clone(&engine);
    let handle = thread::spawn(move || writer.write_decisions(queue));
    (engine, handle)
}

fn get(engine: &Engine, url: &str) -> Reply {
    route(engine, &Method::Get, url, b"")
}

fn put(engine: &Engine, url: &str, body: &str) -> Reply {
    route(engine, &Method::Put, url, body.as_bytes())
}

const PICK: &[u8] = br#"{"role":"build","source":"test","oldPick":null}"#;

fn codes(state: &Value) -> Vec<String> {
    state["problems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|problem| problem["code"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn state_pick_and_decisions_match_the_contract() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("settings.json"), "{}").unwrap();
    let (checked, reset) = times();
    let (engine, _) = engine(
        setup(dir.path(), Vec::new()),
        fake("a", checked, reset),
        UNREACHABLE,
    );
    engine.poll();

    let state = get(&engine, "/v1/state").body;
    assert_eq!(
        state["accounts"],
        json!([{
            "instanceId": "a", "driver": "claudeAgent", "label": "Account A", "approved": true,
            "reservePercent": 30, "reserveMode": "soft",
            "plan": {"eur": 100, "source": "detected"},
            "parallel": {"allowed": 6, "start": 6, "source": "start"},
            "running": 0, "usable": true, "checkedAt": stamp(checked),
            "pools": [{
                "id": "default", "label": "Kontingent", "phase": "normal", "rank": 1,
                "burnFrom": stamp(reset - Duration::hours(35)),
                "windows": [
                    {"id": "five_hour", "kind": "session", "label": "5h", "modelScope": null,
                     "usedPercent": 10.0, "resetsAt": null},
                    {"id": "seven_day", "kind": "weekly", "label": "7d", "modelScope": null,
                     "usedPercent": 10.0, "resetsAt": stamp(reset)}
                ]
            }]
        }])
    );
    assert_eq!(state["version"], 1);
    assert_eq!(state["mode"], "shadow");
    assert_eq!(codes(&state), ["database_unreachable"]);
    assert_eq!(state["problems"][0]["instanceId"], Value::Null);

    let reply = route(&engine, &Method::Post, "/v1/pick", PICK);
    assert_eq!(reply.status, 200);
    let decision = reply.body;
    assert_eq!(
        decision,
        json!({
            "id": decision["id"], "at": decision["at"], "mode": "shadow", "role": "build",
            "source": "test", "reasonCode": "expiring_first",
            "pick": {"model": "claude-test-1", "instanceId": "a", "effort": "high"},
            "oldPick": null, "nextFreeAt": null,
            "candidates": [{
                "model": "claude-test-1", "instanceId": "a", "phase": "normal", "rank": 1,
                "excluded": null, "usedPercent": 10.0, "resetsAt": stamp(reset)
            }]
        })
    );
    assert_eq!(
        get(&engine, "/v1/decisions?limit=5").body,
        json!({"decisions": [decision]})
    );
}

#[test]
fn wrong_requests_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (checked, reset) = times();
    let (engine, _) = engine(
        setup(dir.path(), Vec::new()),
        fake("a", checked, reset),
        UNREACHABLE,
    );
    engine.poll();
    for body in [
        r#"{"reservePercent":96}"#,
        r#"{"reserveMode":"off"}"#,
        r#"{"planEur":50}"#,
        r#"{"maxParallel":0}"#,
        r#"{"approved":"yes"}"#,
        r#"{"other":1}"#,
        "[]",
    ] {
        assert_eq!(put(&engine, "/v1/accounts/a", body).status, 400, "{body}");
    }
    assert_eq!(put(&engine, "/v1/accounts/b", "{}").status, 404);
    assert_eq!(
        put(&engine, "/v1/accounts/a", r#"{"approved":true}"#).status,
        503
    );
    assert_eq!(put(&engine, "/v1/mode", r#"{"mode":"live"}"#).status, 409);
    assert_eq!(put(&engine, "/v1/mode", r#"{"mode":"shadow"}"#).status, 200);
    assert_eq!(get(&engine, "/v1/history?from=never").status, 400);
    assert_eq!(get(&engine, "/v1/history").status, 503);
    let unknown = br#"{"role":"nobody","source":"test"}"#;
    assert_eq!(
        route(&engine, &Method::Post, "/v1/pick", unknown).status,
        400
    );
}

#[test]
fn without_any_readable_settings_nothing_is_approved() {
    let dir = tempfile::tempdir().unwrap();
    let (checked, reset) = times();
    let (engine, _) = engine(
        setup(dir.path(), Vec::new()),
        fake("a", checked, reset),
        UNREACHABLE,
    );
    engine.poll();
    let decision = route(&engine, &Method::Post, "/v1/pick", PICK).body;
    assert_eq!(decision["pick"], Value::Null);
    assert_eq!(decision["reasonCode"], "none_free");
    assert_eq!(decision["candidates"][0]["excluded"], "not_approved");
}

#[test]
fn outages_show_up_as_problems_and_the_last_accounts_stay() {
    let dir = tempfile::tempdir().unwrap();
    let down = Fake::default();
    let (engine, _) = engine(
        setup(dir.path(), vec!["http://127.0.0.1:1/quota".to_owned()]),
        down,
        UNREACHABLE,
    );
    engine.poll();
    let state = get(&engine, "/v1/state").body;
    assert_eq!(
        codes(&state),
        [
            "t3_unreachable",
            "usage_source_unreachable",
            "database_unreachable"
        ]
    );
    let text = state.to_string();
    assert!(!text.contains("postgres://"), "{text}");
}

#[test]
fn a_poll_asks_t3_for_fresh_limits_and_reports_a_refusal() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("settings.json"), "{}").unwrap();
    let (_, reset) = times();
    let sources = fake("a", Utc::now() - chrono::Duration::hours(1), reset);
    let fresh = fake("a", Utc::now(), reset).config.lock().unwrap().take();
    *sources.refreshed.lock().unwrap() = fresh;
    let refresh_fails = Arc::clone(&sources.refresh_fails);
    let (engine, _) = engine(setup(dir.path(), Vec::new()), sources, UNREACHABLE);

    refresh_fails.store(true, Ordering::SeqCst);
    engine.poll();
    let refused = codes(&get(&engine, "/v1/state").body);
    assert!(refused.contains(&"usage_source_unreachable".to_owned()));
    assert!(refused.contains(&"usage_stale".to_owned()));

    refresh_fails.store(false, Ordering::SeqCst);
    engine.poll();
    let served = codes(&get(&engine, "/v1/state").body);
    assert!(!served.contains(&"usage_source_unreachable".to_owned()));
    assert!(!served.contains(&"usage_stale".to_owned()));
}

#[test]
fn a_pick_over_the_socket_answers_quickly_while_sources_hang() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("settings.json"), "{}").unwrap();
    let (checked, reset) = times();
    let sources = fake("a", checked, reset);
    let hang = Arc::clone(&sources.hang);
    let (engine, _) = engine(setup(dir.path(), Vec::new()), sources, UNREACHABLE);
    engine.poll();
    hang.store(true, Ordering::SeqCst);
    let poller = Arc::clone(&engine);
    let polling = thread::spawn(move || poller.poll());
    let socket = dir.path().join("run").join("distributor.sock");
    let server = crate::web::bind_socket(&socket).unwrap();
    thread::spawn(move || serve(&server, engine));

    let started = Instant::now();
    let mut stream = UnixStream::connect(&socket).unwrap();
    write!(
        stream,
        "POST /v1/pick HTTP/1.1\r\nHost: local\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        PICK.len()
    )
    .unwrap();
    stream.write_all(PICK).unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    let elapsed = started.elapsed();
    hang.store(false, Ordering::SeqCst);
    polling.join().unwrap();
    assert!(answer.contains("\"instanceId\":\"a\""), "{answer}");
    assert!(elapsed < Pause::from_millis(200), "{elapsed:?}");
}

fn provider(instance: &str, driver: &str, used: f64, reset: DateTime<Utc>) -> Value {
    json!({
        "instanceId": instance, "driver": driver, "enabled": true, "status": "ready",
        "auth": {"status": "authenticated", "label": "Claude Max 5x Subscription"},
        "models": [{"slug": "claude-test-1"}, {"slug": "gpt-h-test"}],
        "usageLimits": {"checkedAt": stamp(Utc::now()), "windows": [
            {"id": "seven_day", "kind": "weekly", "usedPercent": used, "resetsAt": stamp(reset)}
        ]}
    })
}

fn picked(providers: Vec<Value>, pyramid: &str) -> Value {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("settings.json"), "{}").unwrap();
    let setup = setup(dir.path(), Vec::new());
    std::fs::write(&setup.pyramid_path, pyramid).unwrap();
    let sources = Fake {
        config: Arc::new(Mutex::new(Some(json!({"providers": providers})))),
        threads: Some(json!({"threads": []})),
        ..Fake::default()
    };
    let (engine, _) = engine(setup, sources, UNREACHABLE);
    engine.poll();
    route(&engine, &Method::Post, "/v1/pick", PICK).body
}

#[test]
fn a_pin_names_only_the_provider_and_the_rule_picks_the_account() {
    let reset = times().1;
    let decision = picked(
        vec![
            provider("a", "claudeAgent", 10.0, reset),
            provider("b", "claudeAgent", 10.0, reset - Duration::hours(60)),
        ],
        r#"{"version":1,"rollen":{"build":{"modelle":["claude-test-2","claude-test-1"]}},
            "modell_provider":{"claude-test-1":"a"}}"#,
    );
    assert_eq!(decision["pick"]["instanceId"], "b");
    assert_eq!(decision["pick"]["model"], "claude-test-1");
    let candidates = decision["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 4);
    assert_eq!(candidates[0]["excluded"], "model_not_available");
    assert_eq!(candidates[2]["excluded"], Value::Null);
}

#[test]
fn a_harness_model_never_takes_the_claude_quota() {
    let reset = times().1;
    let roles = r#"{"version":1,"rollen":{"build":{"modelle":["gpt-h-test"]}}}"#;
    let claude = provider("claudeAgent", "claudeAgent", 10.0, reset);
    let alone = picked(vec![claude.clone()], roles);
    assert_eq!(alone["pick"]["instanceId"], "claudeAgent");
    assert_eq!(alone["candidates"][0]["phase"], "stale");
    assert_eq!(alone["candidates"][0]["usedPercent"], Value::Null);
    assert_eq!(alone["candidates"][0]["resetsAt"], Value::Null);
    let codex = provider("codex", "codex", 40.0, reset);
    let measured = picked(vec![claude, codex], roles);
    assert_eq!(measured["candidates"][0]["instanceId"], "claudeAgent");
    assert_eq!(measured["candidates"][0]["usedPercent"], 40.0);
}

#[test]
fn a_gpt_model_without_a_harness_prefix_stays_on_codex() {
    let reset = times().1;
    let roles = r#"{"version":1,"rollen":{"build":{"modelle":["gpt-plain-test"]}},
        "modell_provider":{"gpt-plain-test":"claudeAgent"}}"#;
    let claude = provider("claudeAgent", "claudeAgent", 10.0, reset);
    let alone = picked(vec![claude.clone()], roles);
    assert_eq!(alone["pick"], Value::Null);
    let candidates = alone["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0]["instanceId"], Value::Null);
    assert_eq!(candidates[0]["excluded"], "model_not_available");
    let codex = provider("codex", "codex", 40.0, reset);
    let both = picked(vec![claude, codex], roles);
    assert_eq!(both["candidates"].as_array().unwrap().len(), 1);
    assert_eq!(both["candidates"][0]["instanceId"], "codex");
}

#[test]
fn an_approval_survives_a_failed_read_in_both_directions() {
    for (stored, expected) in [("{}", true), (r#"{"a":{"approved":false}}"#, false)] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("settings.json"), stored).unwrap();
        let (checked, reset) = times();
        let sources = fake("a", checked, reset);
        let config = Arc::clone(&sources.config);
        let (engine, _) = engine(setup(dir.path(), Vec::new()), sources, UNREACHABLE);
        engine.poll();
        let mut empty = config.lock().unwrap().clone().unwrap();
        empty["providers"][0]["usageLimits"] = Value::Null;
        empty["providers"][0]["auth"]["label"] = Value::Null;
        for next in [Some(empty), None] {
            *config.lock().unwrap() = next;
            engine.poll();
            let account = get(&engine, "/v1/state").body["accounts"][0].clone();
            assert_eq!(account["approved"], expected);
            assert_eq!(account["pools"][0]["windows"].as_array().unwrap().len(), 2);
        }
    }
}

fn required_database(url: Option<String>, required: bool) -> Option<String> {
    assert!(url.is_some() || !required, "DATABASE_URL is required");
    url
}

fn test_database() -> Option<String> {
    required_database(
        std::env::var("DATABASE_URL").ok(),
        std::env::var_os("TB_TEST_REQUIRE_DB").is_some(),
    )
}

#[test]
#[should_panic(expected = "DATABASE_URL is required")]
fn a_required_database_that_is_missing_fails_the_test() {
    required_database(None, true);
}

fn forward(mut from: TcpStream, mut to: TcpStream) {
    thread::spawn(move || {
        let _ = std::io::copy(&mut from, &mut to);
        let _ = to.shutdown(Shutdown::Both);
    });
}

fn switched_database(url: &str) -> (String, Arc<AtomicBool>) {
    let config = postgres::Config::from_str(url).unwrap();
    let Some(Host::Tcp(host)) = config.get_hosts().first() else {
        panic!("DATABASE_URL needs a TCP host");
    };
    let port = config.get_ports().first().copied().unwrap_or(5432);
    let target = format!("{host}:{port}");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let local = listener.local_addr().unwrap().to_string();
    let switched = url.replace(&format!("@{target}/"), &format!("@{local}/"));
    assert_ne!(
        switched, url,
        "DATABASE_URL needs the form user@host:port/name"
    );
    let up = Arc::new(AtomicBool::new(false));
    let open = Arc::clone(&up);
    thread::spawn(move || {
        for client in listener.incoming().flatten() {
            if !open.load(Ordering::SeqCst) {
                continue;
            }
            let server = TcpStream::connect(&target).unwrap();
            forward(client.try_clone().unwrap(), server.try_clone().unwrap());
            forward(server, client);
        }
    });
    (switched, up)
}

#[test]
fn a_change_after_a_start_without_database_takes_every_stored_setting() {
    let Some(url) = test_database() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let id = uuid::Uuid::new_v4().simple().to_string();
    let (changed, stored) = (format!("c-{id}"), format!("s-{id}"));
    Store::new(&url)
        .unwrap()
        .save_settings(
            &stored,
            &Settings {
                reserve_percent: 55,
                ..Settings::default()
            },
        )
        .unwrap();
    let (checked, reset) = times();
    let sources = fake(&changed, checked, reset);
    {
        let mut config = sources.config.lock().unwrap();
        let providers = config.as_mut().unwrap()["providers"]
            .as_array_mut()
            .unwrap();
        let mut second = providers[0].clone();
        second["instanceId"] = json!(stored);
        providers.push(second);
    }
    let (switched, up) = switched_database(&url);
    let (engine, _) = engine(setup(dir.path(), Vec::new()), sources, &switched);
    engine.poll();
    assert_eq!(
        get(&engine, "/v1/state").body["accounts"][0]["approved"],
        false
    );

    up.store(true, Ordering::SeqCst);
    let reply = put(
        &engine,
        &format!("/v1/accounts/{changed}"),
        r#"{"approved":true}"#,
    );
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body["approved"], true);
    let state = get(&engine, "/v1/state").body;
    assert_eq!(state["accounts"][1]["approved"], true);
    assert_eq!(state["accounts"][1]["reservePercent"], 55);
    let decision = route(&engine, &Method::Post, "/v1/pick", PICK).body;
    assert_eq!(decision["pick"]["model"], "claude-test-1");
    let cached = std::fs::read_to_string(dir.path().join("settings.json")).unwrap();
    assert!(cached.contains(&stored), "{cached}");
}

fn first_window(engine: &Engine) -> (Value, Value) {
    let account = get(engine, "/v1/state").body["accounts"][0].clone();
    (
        account["pools"][0]["windows"][0]["usedPercent"].clone(),
        account["checkedAt"].clone(),
    )
}

fn quota_answer(used: f64) -> Value {
    json!({"version": 1, "accounts": [
        {"id": "a", "windows": [{"id": "five_hour", "kind": "session", "usedPercent": used}]}
    ]})
}

#[test]
fn a_quota_source_keeps_refreshing_its_accounts_while_t3_is_down() {
    let dir = tempfile::tempdir().unwrap();
    let (checked, reset) = times();
    let sources = fake("a", checked, reset);
    sources.config.lock().unwrap().as_mut().unwrap()["providers"][0]["usageLimits"] = Value::Null;
    *sources.quota.lock().unwrap() = Some(quota_answer(10.0));
    let (config, quota) = (Arc::clone(&sources.config), Arc::clone(&sources.quota));
    let urls = vec!["http://127.0.0.1:1/quota".to_owned()];
    let (engine, _) = engine(setup(dir.path(), urls), sources, UNREACHABLE);
    engine.poll();
    let (used, first) = first_window(&engine);
    assert_eq!(used, 10.0);

    *config.lock().unwrap() = None;
    *quota.lock().unwrap() = Some(quota_answer(50.0));
    thread::sleep(Pause::from_millis(5));
    engine.poll();
    let (used, second) = first_window(&engine);
    assert_eq!(used, 50.0);
    assert_ne!(second, first);

    *quota.lock().unwrap() = None;
    engine.poll();
    assert_eq!(first_window(&engine), (json!(50.0), second));

    *quota.lock().unwrap() = Some(quota_answer(60.0));
    engine.poll();
    assert_eq!(first_window(&engine).0, 60.0);
}

#[test]
fn windows_from_t3_win_over_a_quota_source_also_while_t3_is_down() {
    let dir = tempfile::tempdir().unwrap();
    let (checked, reset) = times();
    let sources = fake("a", checked, reset);
    *sources.quota.lock().unwrap() = Some(quota_answer(90.0));
    let config = Arc::clone(&sources.config);
    let urls = vec!["http://127.0.0.1:1/quota".to_owned()];
    let (engine, _) = engine(setup(dir.path(), urls), sources, UNREACHABLE);
    engine.poll();
    *config.lock().unwrap() = None;
    engine.poll();
    assert_eq!(first_window(&engine), (json!(10.0), json!(stamp(checked))));
}

fn blocked(engine: &Engine) -> Vec<String> {
    get(engine, "/v1/state").body["problems"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|problem| problem["code"] == "no_account_free")
        .map(|problem| {
            assert_eq!(problem["instanceId"], Value::Null);
            problem["message"].as_str().unwrap().to_owned()
        })
        .collect()
}

#[test]
fn every_role_keeps_its_own_no_account_free_until_accounts_are_free_again() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("settings.json"), "{}").unwrap();
    let reset = times().1;
    let setup = setup(dir.path(), Vec::new());
    std::fs::write(
        &setup.pyramid_path,
        r#"{"version":1,"rollen":{"build":{"modelle":["claude-test-1"]},
            "check":{"modelle":["gpt-plain-test"]}}}"#,
    )
    .unwrap();
    let providers = |used: f64| {
        let mut codex = provider("codex", "codex", 10.0, reset);
        codex["models"] = json!([{"slug": "gpt-plain-test"}]);
        json!({"providers": [provider("a", "claudeAgent", used, reset), codex]})
    };
    let sources = Fake {
        config: Arc::new(Mutex::new(Some(providers(99.0)))),
        threads: Some(json!({"threads": []})),
        ..Fake::default()
    };
    let config = Arc::clone(&sources.config);
    let (engine, _) = engine(setup, sources, UNREACHABLE);
    engine.poll();
    route(&engine, &Method::Post, "/v1/pick", PICK);
    let other = br#"{"role":"check","source":"test"}"#;
    let decision = route(&engine, &Method::Post, "/v1/pick", other).body;
    assert_eq!(decision["pick"]["instanceId"], "codex");
    assert_eq!(blocked(&engine), ["no account free for role build"]);
    engine.poll();
    assert_eq!(blocked(&engine), ["no account free for role build"]);

    *config.lock().unwrap() = Some(providers(10.0));
    engine.poll();
    assert_eq!(blocked(&engine), Vec::<String>::new());
}

#[test]
fn an_approved_account_with_an_unknown_plan_is_reported_until_the_plan_is_known() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("settings.json"), "{}").unwrap();
    let (checked, reset) = times();
    let sources = fake("a", checked, reset);
    sources.config.lock().unwrap().as_mut().unwrap()["providers"][0]["auth"] = json!({
        "status": "authenticated", "label": "Other", "email": "someone@example.test"});
    let (engine, _) = engine(setup(dir.path(), Vec::new()), sources, UNREACHABLE);
    engine.poll();
    let unknown = "plan_unknown".to_owned();
    assert!(codes(&get(&engine, "/v1/state").body).contains(&unknown));

    std::fs::create_dir(dir.path().join(".claude")).unwrap();
    std::fs::write(
        dir.path().join(".claude.json"),
        json!({"oauthAccount": {"emailAddress": "someone@example.test",
            "organizationRateLimitTier": "default_claude_max_20x"}})
        .to_string(),
    )
    .unwrap();
    engine.poll();
    let state = get(&engine, "/v1/state").body;
    assert!(!codes(&state).contains(&unknown));
    assert_eq!(state["accounts"][0]["parallel"]["allowed"], 12);
}

#[test]
fn a_gpt_model_follows_a_pin_to_another_driver_than_claude() {
    let reset = times().1;
    let decision = picked(
        vec![
            provider("codex", "codex", 40.0, reset),
            provider("other", "antigravity", 10.0, reset),
        ],
        r#"{"version":1,"rollen":{"build":{"modelle":["gpt-plain-test"]}},
            "modell_provider":{"gpt-plain-test":"other"}}"#,
    );
    let candidates = decision["candidates"].as_array().unwrap();
    let instances: Vec<&str> = candidates
        .iter()
        .filter(|candidate| candidate["model"] == "gpt-plain-test")
        .map(|candidate| candidate["instanceId"].as_str().unwrap())
        .collect();
    assert_eq!(instances, ["other"]);
}

#[test]
fn every_model_of_the_role_is_in_the_decision_also_without_an_account() {
    let reset = times().1;
    let claude = provider("claude", "claudeAgent", 10.0, reset);
    let roles = r#"{"version":1,"rollen":{"build":{"modelle":
        ["short","gemini-test","gpt-h-test","claude-test-1"]}}}"#;
    for providers in [
        vec![claude.clone()],
        vec![claude.clone(), provider("grok", "grok", 5.0, reset)],
    ] {
        let decision = picked(providers, roles);
        assert_eq!(decision["pick"]["instanceId"], "claude");
        let candidates = decision["candidates"].as_array().unwrap();
        let models: Vec<&str> = candidates
            .iter()
            .map(|candidate| candidate["model"].as_str().unwrap())
            .collect();
        assert_eq!(
            models,
            ["short", "gemini-test", "gpt-h-test", "claude-test-1"]
        );
        for candidate in &candidates[..3] {
            assert_eq!(candidate["excluded"], "model_not_available");
            assert_eq!(candidate["instanceId"], Value::Null);
            assert_eq!(candidate["rank"], Value::Null);
        }
        assert_eq!(candidates[3]["rank"], 1);
    }
    let mut own = claude;
    own["models"] = json!([{"slug": "model-x"}]);
    let decision = picked(vec![own], &roles.replace("short", "model-x"));
    assert_eq!(decision["pick"]["model"], "model-x");
}

#[test]
fn a_socket_server_that_stops_accepting_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, _) = engine(setup(dir.path(), Vec::new()), Fake::default(), UNREACHABLE);
    let server = crate::web::bind_socket(&dir.path().join("distributor.sock")).unwrap();
    server.unblock();
    assert!(serve(&server, engine).is_err());
}

#[test]
fn settings_history_and_decisions_survive_a_restart() {
    let Some(url) = test_database() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let instance = format!("t-{}", uuid::Uuid::new_v4().simple());
    let (checked, reset) = times();
    let (first, _) = engine(
        setup(dir.path(), Vec::new()),
        fake(&instance, checked, reset),
        &url,
    );
    first.poll();
    assert_eq!(codes(&get(&first, "/v1/state").body), Vec::<String>::new());

    let path = format!("/v1/accounts/{instance}");
    let changed = put(
        &first,
        &path,
        r#"{"approved":false,"reservePercent":50,"reserveMode":"hard","planEur":200,"maxParallel":3}"#,
    );
    assert_eq!(changed.status, 200);
    assert_eq!(changed.body["approved"], false);
    assert_eq!(changed.body["plan"], json!({"eur": 200, "source": "user"}));
    assert_eq!(
        changed.body["parallel"],
        json!({"allowed": 3, "start": 12, "source": "user"})
    );
    let decision = route(&first, &Method::Post, "/v1/pick", PICK).body;

    let history = format!(
        "/v1/history?from={}&to={}",
        stamp(checked - Duration::seconds(1)),
        stamp(checked + Duration::seconds(1))
    );
    let series = get(&first, &history).body["series"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|series| series["instanceId"] == instance.as_str())
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        series,
        [
            json!({"instanceId": instance, "poolId": "default", "windowId": "five_hour",
                "kind": "session",
                "points": [{"at": stamp(checked), "usedPercent": 10.0, "resetsAt": null}]}),
            json!({"instanceId": instance, "poolId": "default", "windowId": "seven_day",
                "kind": "weekly",
                "points": [{"at": stamp(checked), "usedPercent": 10.0, "resetsAt": stamp(reset)}]}),
        ]
    );
    thread::sleep(Pause::from_millis(500));

    let other = tempfile::tempdir().unwrap();
    let (second, _) = engine(
        setup(other.path(), Vec::new()),
        fake(&instance, checked, reset),
        &url,
    );
    second.poll();
    let account = get(&second, "/v1/state").body["accounts"][0].clone();
    assert_eq!(account["approved"], false);
    assert_eq!(account["reservePercent"], 50);
    assert_eq!(account["reserveMode"], "hard");
    let decisions = get(&second, "/v1/decisions?limit=200").body;
    assert!(
        decisions["decisions"]
            .as_array()
            .unwrap()
            .contains(&decision)
    );
    let cleared = put(&second, &path, r#"{"planEur":null,"maxParallel":null}"#);
    assert_eq!(
        cleared.body["plan"],
        json!({"eur": 100, "source": "detected"})
    );
    assert_eq!(cleared.body["approved"], false);
}

use std::io::ErrorKind;
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use tungstenite::{Message, WebSocket};

use crate::usage::Bucket;

const REQUEST_TIMEOUT_SECONDS: u64 = 15;
const RPC_TIMEOUT_SECONDS: u64 = 30;
const PROTOCOL_VERSION: &str = "2";
const BUSY_STATUSES: [&str; 5] = ["preparing", "queued", "starting", "running", "waiting"];
const DAY_SECONDS: u64 = 24 * 60 * 60;
const TOKEN_TTL_DAYS: u64 = 30;
const RENEW_MARGIN_DAYS: u64 = 5;
const RENEW_RETRY_AFTER: Duration = Duration::from_secs(10 * 60);
const FAILURE_TAIL_CHARS: usize = 400;

pub struct Client {
    base: String,
    token_path: PathBuf,
    t3_bin: PathBuf,
    proc_root: PathBuf,
    instances: Option<Vec<String>>,
    agent: ureq::Agent,
}

enum RenewalFailure {
    Fresh(anyhow::Error),
    Recent(String),
}

impl RenewalFailure {
    fn into_error(self) -> anyhow::Error {
        match self {
            Self::Fresh(error) => error,
            Self::Recent(message) => anyhow!(message),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ThreadSummary {
    pub id: String,
    pub busy: bool,
    pub settled: bool,
    pub last_run_completed_at: Option<DateTime<Utc>>,
    pub last_user_message_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub auto_resume_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ThreadDetail {
    pub native_session_ids: Vec<String>,
    pub used_tokens: Option<u64>,
    pub last_item_is_compaction: bool,
    pub last_compaction_at: Option<DateTime<Utc>>,
    pub last_foreign_message_at: Option<DateTime<Utc>>,
    pub message_ids: Vec<String>,
}

/// Ein Thread, den T3 wegen des Nutzungslimits seines Accounts angehalten hat.
#[derive(Debug, Clone, PartialEq)]
pub struct LimitedThread {
    pub id: String,
    pub instance_id: String,
    pub model: String,
    pub options: Option<Value>,
    pub run_id: String,
    pub run_failed: bool,
    pub completed_at: Option<DateTime<Utc>>,
    pub reset_at: Option<DateTime<Utc>>,
    pub top_level: bool,
}

/// Ein Claude-Account, wie T3 ihn je Provider-Instanz veroeffentlicht.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeAccount {
    pub instance_id: String,
    /// E-Mail und Workspace: gleiche Kennung heisst gleiches Kontingent.
    pub identity: Option<String>,
    pub usable: bool,
    pub checked_at: Option<DateTime<Utc>>,
    /// Hoechste Auslastung von Fuenf-Stunden- und Wochenfenster; `None` heisst unbekannt.
    pub used_percent: Option<f64>,
    pub five_hour: Option<Bucket>,
    pub seven_day: Option<Bucket>,
    /// Modellbezogene Wochenfenster (`seven_day_<modell>`): sie sperren nur das eine Modell.
    pub scoped: Vec<ScopedWindow>,
}

/// Ein modellbezogenes Wochenfenster. `key` ist der Modellname, wie T3 ihn in die Fenster-ID
/// setzt: klein geschrieben, jede Folge von Nicht-Buchstaben und -Ziffern als `_`.
#[derive(Debug, Clone, PartialEq)]
pub struct ScopedWindow {
    pub key: String,
    pub used_percent: f64,
}

/// Schreibt einen Modellnamen so wie T3 in `scopedWindowId` (klein, Rest als `_`), ohne
/// Unterstriche an den Raendern.
pub(crate) fn model_key(name: &str) -> String {
    let mut key = String::new();
    for ch in name.to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            key.push(ch);
        } else if !key.ends_with('_') {
            key.push('_');
        }
    }
    key.trim_matches('_').to_owned()
}

impl ClaudeAccount {
    /// Auslastung fuer ein Modell: die kontoweiten Fenster und jedes modellbezogene Fenster,
    /// dessen Modellname als ganze Wortfolge im Modell steckt (`fable` in `claude-fable-5`).
    /// Fenster anderer Modelle zaehlen nicht. `None` heisst unbekannt.
    pub fn used_percent_for(&self, model: &str) -> Option<f64> {
        let base = self.used_percent?;
        let model = format!("_{}_", model_key(model));
        Some(
            self.scoped
                .iter()
                .filter(|window| model.contains(&format!("_{}_", window.key)))
                .map(|window| window.used_percent)
                .fold(base, f64::max),
        )
    }
}

#[derive(Debug)]
pub struct Rejected(String);

impl std::fmt::Display for Rejected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "T3 lehnte die Anfrage ab: {}", self.0)
    }
}

impl std::error::Error for Rejected {}

pub(crate) const ENTRYPOINT_ENV: &str = "CLAUDE_CODE_ENTRYPOINT";

pub(crate) fn is_t3_entrypoint(value: Option<&str>) -> bool {
    matches!(value, Some("t3-code" | "sdk-ts"))
}

pub fn is_rejection(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Rejected>().is_some()
}

pub struct Rpc {
    socket: WebSocket<TcpStream>,
    next_id: u64,
}

impl Client {
    pub fn new(base: &str, token_path: PathBuf, t3_bin: PathBuf) -> Self {
        let agent = ureq::Agent::new_with_config(
            ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_secs(REQUEST_TIMEOUT_SECONDS)))
                .http_status_as_error(false)
                .build(),
        );
        Self {
            base: base.trim_end_matches('/').to_owned(),
            token_path,
            t3_bin,
            proc_root: PathBuf::from("/proc"),
            instances: None,
            agent,
        }
    }

    pub(crate) fn for_instances(mut self, instances: Vec<String>) -> Self {
        self.instances = Some(instances);
        self
    }

    pub(crate) fn shell(&self) -> Result<Value> {
        let body = self.authorized(|token| {
            let mut response = self
                .agent
                .get(&format!("{}/api/orchestration/shell", self.base))
                .header("Authorization", &format!("Bearer {token}"))
                .header("x-t3-orchestration-protocol", PROTOCOL_VERSION)
                .call()
                .map_err(|error| anyhow::anyhow!("T3 nicht erreichbar: {error}"))?;
            let status = response.status().as_u16();
            let body = response
                .body_mut()
                .with_config()
                .limit(256 * 1024 * 1024)
                .read_to_string()
                .context("T3-Antwort nicht lesbar")?;
            Ok((status, body))
        })?;
        serde_json::from_str(&body).context("T3 lieferte kein JSON")
    }

    pub fn claude_threads(&self) -> Result<Vec<ThreadSummary>> {
        let instances = self
            .instances
            .as_deref()
            .context("T3-Instanzen nicht bestimmt")?;
        parse_shell(&self.shell()?, instances)
    }

    /// Threads, die am Nutzungslimit stehen und die noch niemand angefasst hat.
    pub fn limited_threads(&self) -> Result<Vec<LimitedThread>> {
        parse_limited(&self.shell()?)
    }

    pub fn connect(&self) -> Result<Rpc> {
        let ticket_body = self.authorized(|token| {
            let mut response = self
                .agent
                .post(&format!("{}/api/auth/websocket-ticket", self.base))
                .header("Authorization", &format!("Bearer {token}"))
                .send_empty()
                .map_err(|error| anyhow::anyhow!("T3 nicht erreichbar: {error}"))?;
            let status = response.status().as_u16();
            let body = response
                .body_mut()
                .read_to_string()
                .context("T3-Antwort nicht lesbar")?;
            Ok((status, body))
        })?;
        let ticket: Value =
            serde_json::from_str(&ticket_body).context("T3-Ticket ist kein JSON")?;
        let ticket = ticket
            .get("ticket")
            .and_then(Value::as_str)
            .context("T3 lieferte kein Ticket")?;
        Rpc::open(&self.base, ticket)
    }

    fn authorized(&self, request: impl Fn(&str) -> Result<(u16, String)>) -> Result<String> {
        let token = match self.read_token() {
            Some(token) if self.token_is_stale() => self.renew_early(token),
            Some(token) => token,
            None => self.issue_token()?,
        };
        let (status, body) = request(&token)?;
        let (status, body) = if status == 401 || status == 403 {
            let token = self.issue_token()?;
            request(&token)?
        } else {
            (status, body)
        };
        if status != 200 {
            bail!("T3 antwortete mit HTTP {status}");
        }
        Ok(body)
    }

    fn read_token(&self) -> Option<String> {
        let token = std::fs::read_to_string(&self.token_path).ok()?;
        let token = token.trim();
        (!token.is_empty()).then(|| token.to_owned())
    }

    fn token_is_stale(&self) -> bool {
        file_age(&self.token_path)
            .is_some_and(|age| age.as_secs() >= (TOKEN_TTL_DAYS - RENEW_MARGIN_DAYS) * DAY_SECONDS)
    }

    fn renew_early(&self, token: String) -> String {
        match self.renew() {
            Ok(fresh) => fresh,
            Err(RenewalFailure::Fresh(error)) => {
                crate::log_problem(&format!(
                    "Vorzeitige T3-Erneuerung fehlgeschlagen, bisheriger Zugang gilt bis zum Ablauf: {error:#}"
                ));
                token
            }
            Err(RenewalFailure::Recent(_)) => token,
        }
    }

    fn issue_token(&self) -> Result<String> {
        self.renew().map_err(RenewalFailure::into_error)
    }

    fn renew(&self) -> Result<String, RenewalFailure> {
        let marker = self.failure_marker();
        if let Some(message) = recent_failure(&marker) {
            return Err(RenewalFailure::Recent(message));
        }
        match self.run_issue() {
            Ok(token) => {
                let _ = std::fs::remove_file(&marker);
                Ok(token)
            }
            Err(error) => {
                let _ = crate::atomic_write(&marker, format!("{error:#}").as_bytes(), 0o600);
                Err(RenewalFailure::Fresh(error))
            }
        }
    }

    fn failure_marker(&self) -> PathBuf {
        let mut name = self.token_path.clone().into_os_string();
        name.push(".failed");
        PathBuf::from(name)
    }

    fn run_issue(&self) -> Result<String> {
        let t3_bin = server_binary(&self.proc_root).unwrap_or_else(|| self.t3_bin.clone());
        let ttl = format!("{TOKEN_TTL_DAYS}d");
        let output = Command::new(&t3_bin)
            .args([
                "auth",
                "session",
                "issue",
                "--ttl",
                ttl.as_str(),
                "--label",
                "claude-account-limit-compact",
                "--scope",
                "orchestration:read",
                "--scope",
                "orchestration:operate",
                "--token-only",
            ])
            .output()
            .with_context(|| format!("{} nicht startbar", t3_bin.display()))?;
        if !output.status.success() {
            bail!(
                "T3-Zugang konnte nicht erneuert werden ({}, {}): {}",
                t3_bin.display(),
                output.status,
                failure_tail(&output)
            );
        }
        let token = String::from_utf8(output.stdout)
            .context("T3-Zugang ist kein Text")?
            .trim()
            .to_owned();
        anyhow::ensure!(!token.is_empty(), "T3 lieferte keinen Zugang");
        crate::atomic_write(&self.token_path, token.as_bytes(), 0o600)?;
        Ok(token)
    }
}

fn file_age(path: &Path) -> Option<Duration> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    SystemTime::now().duration_since(modified).ok()
}

fn recent_failure(marker: &Path) -> Option<String> {
    if file_age(marker)? >= RENEW_RETRY_AFTER {
        return None;
    }
    std::fs::read_to_string(marker).ok()
}

pub fn server_binary(proc_root: &Path) -> Option<PathBuf> {
    let uid = std::fs::metadata("/proc/self").ok()?.uid();
    let mut pids: Vec<u32> = std::fs::read_dir(proc_root)
        .ok()?
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .collect();
    pids.sort_unstable();
    pids.into_iter()
        .find_map(|pid| serve_binary(&proc_root.join(pid.to_string()), uid))
}

fn serve_binary(process: &Path, uid: u32) -> Option<PathBuf> {
    if std::fs::metadata(process).ok()?.uid() != uid {
        return None;
    }
    let raw = std::fs::read(process.join("cmdline")).ok()?;
    if raw.split(|byte| *byte == 0).nth(1) != Some(b"serve".as_slice()) {
        return None;
    }
    let exe = std::fs::read_link(process.join("exe")).ok()?;
    (exe.is_absolute() && exe.file_name()? == "t3").then_some(exe)
}

fn failure_tail(output: &Output) -> String {
    let combined = format!(
        "{} {}",
        String::from_utf8_lossy(&output.stdout).trim(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let flat = combined.split_whitespace().collect::<Vec<_>>().join(" ");
    let skip = flat.chars().count().saturating_sub(FAILURE_TAIL_CHARS);
    let tail: String = flat.chars().skip(skip).collect();
    if tail.is_empty() {
        "keine Ausgabe".to_owned()
    } else {
        tail
    }
}

impl Rpc {
    fn open(base: &str, ticket: &str) -> Result<Self> {
        let authority = base
            .strip_prefix("http://")
            .context("T3-Adresse muss mit http:// beginnen")?;
        let address = authority
            .to_socket_addrs()
            .context("T3-Adresse nicht aufloesbar")?
            .next()
            .context("T3-Adresse nicht aufloesbar")?;
        let stream =
            TcpStream::connect_timeout(&address, Duration::from_secs(REQUEST_TIMEOUT_SECONDS))
                .context("T3-WebSocket nicht erreichbar")?;
        stream.set_read_timeout(Some(Duration::from_secs(RPC_TIMEOUT_SECONDS)))?;
        stream.set_write_timeout(Some(Duration::from_secs(REQUEST_TIMEOUT_SECONDS)))?;
        let url = format!(
            "ws://{authority}/ws?orchestrationProtocol={PROTOCOL_VERSION}&wsTicket={ticket}"
        );
        let (socket, _) = tungstenite::client(url.as_str(), stream)
            .map_err(|error| anyhow::anyhow!("T3-WebSocket-Handshake fehlgeschlagen: {error}"))?;
        Ok(Self { socket, next_id: 1 })
    }

    pub fn call(&mut self, method: &str, payload: Value) -> Result<Value> {
        let id = self.next_id.to_string();
        self.next_id += 1;
        let request = json!({
            "_tag": "Request",
            "id": id,
            "tag": method,
            "payload": payload,
            "headers": [],
        });
        self.socket
            .send(Message::text(request.to_string()))
            .context("T3-Anfrage nicht gesendet")?;
        loop {
            let message = match self.socket.read() {
                Ok(message) => message,
                Err(tungstenite::Error::Io(error))
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    bail!("T3 antwortete nicht auf {method}");
                }
                Err(error) => bail!("T3-WebSocket abgebrochen: {error}"),
            };
            let Message::Text(text) = message else {
                continue;
            };
            let Ok(frame) = serde_json::from_str::<Value>(text.as_str()) else {
                continue;
            };
            if let Some(value) = exit_value(&frame, &id)? {
                return Ok(value);
            }
        }
    }

    pub fn thread_detail(&mut self, thread_id: &str) -> Result<ThreadDetail> {
        let value = self.call(
            "orchestration.getThreadProjection",
            json!({ "threadId": thread_id }),
        )?;
        parse_projection(&value)
    }

    pub fn send_message(&mut self, thread_id: &str, text: &str, message_id: &str) -> Result<()> {
        self.call(
            "orchestration.dispatchCommand",
            json!({
                "type": "message.dispatch",
                "createdBy": "system",
                "creationSource": "server",
                "commandId": format!("limit-compact:{message_id}"),
                "threadId": thread_id,
                "messageId": message_id,
                "text": text,
                "attachments": [],
                "dispatchMode": { "type": "start_immediately" },
            }),
        )
        .map(|_| ())
    }

    /// T3 misst Kontingente nur auf Anfrage; `server.getConfig` liefert den letzten Stand.
    pub fn refresh_limits(&mut self) -> Result<()> {
        self.call("server.refreshProviders", json!({ "limitsOnly": true }))
            .map(|_| ())
    }

    pub fn claude_accounts(&mut self) -> Result<Vec<ClaudeAccount>> {
        let config = self.call("server.getConfig", json!({}))?;
        parse_claude_accounts(&config)
    }

    /// Setzt einen am Limit gescheiterten Lauf fort, bei Bedarf auf einer anderen Instanz.
    /// T3 wechselt die Instanz selbst, wie beim Wechsel von Hand im Modellwaehler.
    pub fn continue_after_limit(
        &mut self,
        thread: &LimitedThread,
        target_instance: &str,
        text: &str,
        message_id: &str,
    ) -> Result<()> {
        let mut command = json!({
            "type": "message.dispatch",
            "createdBy": "system",
            "creationSource": "server",
            "commandId": format!("limit-failover:{message_id}"),
            "threadId": thread.id,
            "messageId": message_id,
            "text": text,
            "attachments": [],
            "dispatchMode": { "type": "start_immediately" },
        });
        if thread.run_failed {
            command["manualContinuationOfRunId"] = json!(thread.run_id);
        }
        if target_instance != thread.instance_id {
            let mut selection = json!({
                "instanceId": target_instance,
                "model": thread.model,
            });
            if let Some(options) = &thread.options {
                selection["options"] = options.clone();
            }
            command["modelSelection"] = selection;
        }
        self.call("orchestration.dispatchCommand", command)
            .map(|_| ())
    }
}

fn exit_value(frame: &Value, id: &str) -> Result<Option<Value>> {
    if frame.get("_tag").and_then(Value::as_str) != Some("Exit")
        || frame.get("requestId").and_then(Value::as_str) != Some(id)
    {
        return Ok(None);
    }
    let exit = frame.get("exit").context("T3-Antwort ohne Ergebnis")?;
    match exit.get("_tag").and_then(Value::as_str) {
        Some("Success") => Ok(Some(exit.get("value").cloned().unwrap_or(Value::Null))),
        _ => {
            let cause: String = exit.to_string().chars().take(400).collect();
            Err(Rejected(cause).into())
        }
    }
}

fn timestamp(value: &Value, field: &str) -> Option<DateTime<Utc>> {
    value
        .get(field)
        .and_then(Value::as_str)
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .map(|time| time.with_timezone(&Utc))
}

pub(crate) fn is_busy(thread: &Value) -> bool {
    let active_run = thread
        .get("activeRunId")
        .is_some_and(|value| !value.is_null());
    let pending = thread
        .get("pendingRuntimeRequest")
        .is_some_and(|value| !value.is_null());
    let status = thread
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|status| BUSY_STATUSES.contains(&status));
    active_run || pending || status
}

fn is_settled(thread: &Value) -> bool {
    thread.get("settledOverride").and_then(Value::as_str) == Some("settled")
}

pub fn parse_shell(value: &Value, instances: &[String]) -> Result<Vec<ThreadSummary>> {
    let threads = value
        .get("threads")
        .and_then(Value::as_array)
        .context("T3-Uebersicht ohne Thread-Liste")?;
    let mut claude_threads = Vec::new();
    for thread in threads {
        let provider = thread
            .get("providerInstanceId")
            .and_then(Value::as_str)
            .context("T3-Thread ohne providerInstanceId")?;
        if instances.iter().any(|instance| instance == provider)
            && thread.get("archivedAt").is_none_or(Value::is_null)
            && thread.get("deletedAt").is_none_or(Value::is_null)
        {
            claude_threads.push(thread);
        }
    }
    claude_threads
        .into_iter()
        .map(|thread| {
            let id = thread
                .get("id")
                .and_then(Value::as_str)
                .context("T3-Thread ohne id")?;
            Ok(ThreadSummary {
                id: id.to_owned(),
                busy: is_busy(thread),
                settled: is_settled(thread),
                last_run_completed_at: timestamp(thread, "latestRunCompletedAt"),
                last_user_message_at: timestamp(thread, "latestUserMessageAt"),
                updated_at: timestamp(thread, "updatedAt"),
                auto_resume_at: armed_resume(thread),
            })
        })
        .collect()
}

/// T3 parkt einen Thread bis zum Reset (`snoozedUntil` gleich `limitRecovery.resetAt`). Endet
/// danach noch ein Hintergrundbefehl, haengt T3 dafuer einen kurzen Lauf an, der als `completed`
/// gilt und das Scheitern in `status` verdeckt. Aufgeweckte Threads behalten ihr altes
/// `limitRecovery`, aber nicht `snoozedUntil`.
fn parked_until(thread: &Value) -> Option<DateTime<Utc>> {
    let recovery = thread.get("limitRecovery")?;
    let resumes = recovery.get("autoResume").and_then(Value::as_bool) == Some(true);
    let reset = timestamp(recovery, "resetAt")?;
    (resumes && timestamp(thread, "snoozedUntil") == Some(reset)).then_some(reset)
}

fn armed_resume(thread: &Value) -> Option<DateTime<Utc>> {
    let recovery = thread.get("limitRecovery")?;
    let armed = recovery.get("autoResume").and_then(Value::as_bool) == Some(true)
        && recovery
            .get("runId")
            .is_some_and(|run| !run.is_null() && thread.get("latestRunId") == Some(run));
    let failed = thread.get("status").and_then(Value::as_str) == Some("failed")
        && thread.get("lastErrorClass").and_then(Value::as_str) == Some("usage_limit");
    (armed && (failed || parked_until(thread).is_some()))
        .then(|| timestamp(recovery, "resetAt"))
        .flatten()
}

pub fn parse_limited(value: &Value) -> Result<Vec<LimitedThread>> {
    let threads = value
        .get("threads")
        .and_then(Value::as_array)
        .context("T3-Uebersicht ohne Thread-Liste")?;
    let text =
        |thread: &Value, field: &str| thread.get(field).and_then(Value::as_str).map(str::to_owned);
    let mut limited = Vec::new();
    for thread in threads {
        let status = thread.get("status").and_then(Value::as_str);
        let failed = status == Some("failed")
            && thread.get("lastErrorClass").and_then(Value::as_str) == Some("usage_limit");
        let parked = parked_until(thread);
        let hidden = status == Some("completed") && parked.is_some();
        let untouched = thread.get("archivedAt").is_none_or(Value::is_null)
            && thread.get("deletedAt").is_none_or(Value::is_null)
            && thread.get("activeRunId").is_none_or(Value::is_null)
            && thread
                .get("pendingRuntimeRequest")
                .is_none_or(Value::is_null)
            && !is_settled(thread);
        if !(failed || hidden) || !untouched {
            continue;
        }
        let (Some(id), Some(run_id), Some(selection)) = (
            text(thread, "id"),
            text(thread, "latestRunId"),
            thread.get("modelSelection"),
        ) else {
            continue;
        };
        let (Some(instance_id), Some(model)) = (
            selection
                .get("instanceId")
                .and_then(Value::as_str)
                .map(str::to_owned),
            selection
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_owned),
        ) else {
            continue;
        };
        limited.push(LimitedThread {
            id,
            instance_id,
            model,
            options: selection.get("options").filter(|o| !o.is_null()).cloned(),
            run_id,
            run_failed: failed,
            completed_at: timestamp(thread, "latestRunCompletedAt"),
            reset_at: timestamp(thread, "usageLimitResetAt").or(parked),
            top_level: thread
                .pointer("/lineage/relationshipToParent")
                .is_none_or(Value::is_null),
        });
    }
    Ok(limited)
}

/// Die Fenster, die jeden Claude-Lauf sperren. Modellbezogene Wochenfenster (`seven_day_` plus
/// Modellname) stehen in `ClaudeAccount::scoped` und sperren nur das eine Modell.
const COUNTED_WINDOWS: [&str; 2] = ["five_hour", "seven_day"];
const SCOPED_PREFIX: &str = "seven_day_";

fn window_id(window: &Value) -> Option<&str> {
    window.get("id").and_then(Value::as_str)
}

pub fn parse_claude_accounts(config: &Value) -> Result<Vec<ClaudeAccount>> {
    let providers = config
        .get("providers")
        .and_then(Value::as_array)
        .context("T3-Konfiguration ohne Provider-Liste")?;
    Ok(providers
        .iter()
        .filter(|provider| provider.get("driver").and_then(Value::as_str) == Some("claudeAgent"))
        .filter_map(|provider| {
            let instance_id = provider.get("instanceId")?.as_str()?.to_owned();
            let enabled = provider.get("enabled").and_then(Value::as_bool) == Some(true);
            let ready = provider.get("status").and_then(Value::as_str) == Some("ready");
            let authenticated =
                provider.pointer("/auth/status").and_then(Value::as_str) == Some("authenticated");
            let identity = match (
                provider.pointer("/auth/email").and_then(Value::as_str),
                provider
                    .pointer("/auth/workspaceId")
                    .and_then(Value::as_str),
            ) {
                (Some(email), workspace) => {
                    Some(format!("{email}|{}", workspace.unwrap_or_default()))
                }
                _ => None,
            };
            let limits = provider.get("usageLimits");
            let windows = limits
                .and_then(|limits| limits.get("windows"))
                .and_then(Value::as_array);
            let percent = |window: &Value| window.get("usedPercent")?.as_f64();
            let used_percent = windows.and_then(|windows| {
                windows
                    .iter()
                    .filter(|window| {
                        window_id(window).is_some_and(|id| COUNTED_WINDOWS.contains(&id))
                    })
                    .filter_map(percent)
                    .reduce(f64::max)
            });
            let bucket = |id: &str| {
                let window = windows?
                    .iter()
                    .find(|window| window_id(window) == Some(id))?;
                Some(Bucket::new(percent(window)?, timestamp(window, "resetsAt")))
            };
            let five_hour = bucket("five_hour");
            let seven_day = bucket("seven_day");
            let scoped = windows
                .into_iter()
                .flatten()
                .filter_map(|window| {
                    let key = model_key(window_id(window)?.strip_prefix(SCOPED_PREFIX)?);
                    (!key.is_empty()).then_some(ScopedWindow {
                        key,
                        used_percent: percent(window)?,
                    })
                })
                .collect();
            Some(ClaudeAccount {
                instance_id,
                identity,
                usable: enabled && ready && authenticated,
                checked_at: limits.and_then(|limits| timestamp(limits, "checkedAt")),
                used_percent,
                five_hour,
                seven_day,
                scoped,
            })
        })
        .collect())
}

fn by_ordinal(items: &[Value]) -> Vec<&Value> {
    let mut sorted: Vec<&Value> = items.iter().collect();
    sorted.sort_by_key(|item| item.get("ordinal").and_then(Value::as_u64).unwrap_or(0));
    sorted
}

fn required_array<'a>(value: &'a Value, field: &str) -> Result<&'a Vec<Value>> {
    value
        .get(field)
        .and_then(Value::as_array)
        .with_context(|| format!("T3-Thread-Projektion ohne {field}"))
}

fn native_session_id(thread: &Value) -> Option<Result<String>> {
    match thread.get("nativeThreadRef") {
        None => Some(Err(anyhow!("T3-Provider-Thread ohne nativeThreadRef"))),
        Some(Value::Null) => None,
        Some(reference) => Some(
            reference
                .get("nativeId")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .context("T3-Provider-Thread ohne nativeId"),
        ),
    }
}

fn own_dispatch(item: &Value) -> bool {
    item.get("text")
        .and_then(Value::as_str)
        .is_some_and(crate::limit::is_own_dispatch)
}

pub fn parse_projection(value: &Value) -> Result<ThreadDetail> {
    let native_session_ids = required_array(value, "providerThreads")?
        .iter()
        .filter_map(native_session_id)
        .collect::<Result<_>>()?;
    let used_tokens = by_ordinal(required_array(value, "providerTurns")?)
        .into_iter()
        .rev()
        .find_map(|turn| turn.pointer("/tokenUsage/usedTokens")?.as_u64());
    let items: Vec<&Value> = by_ordinal(required_array(value, "turnItems")?)
        .into_iter()
        .filter(|item| item.get("type").and_then(Value::as_str) != Some("checkpoint"))
        .collect();
    let of_type = |item: &Value, kind: &str| item.get("type").and_then(Value::as_str) == Some(kind);
    let last_item_is_compaction = items.last().is_some_and(|item| of_type(item, "compaction"));
    let last_compaction_at = items
        .iter()
        .rev()
        .find(|item| of_type(item, "compaction"))
        .and_then(|item| timestamp(item, "startedAt"));
    let last_foreign_message_at = items
        .iter()
        .filter(|item| of_type(item, "user_message"))
        .filter(|item| !own_dispatch(item))
        .filter_map(|item| timestamp(item, "startedAt"))
        .max();
    let message_ids = items
        .iter()
        .filter(|item| of_type(item, "user_message"))
        .filter_map(|item| item.get("messageId").and_then(Value::as_str))
        .map(str::to_owned)
        .collect();
    Ok(ThreadDetail {
        native_session_ids,
        used_tokens,
        last_item_is_compaction,
        last_compaction_at,
        last_foreign_message_at,
        message_ids,
    })
}

#[cfg(test)]
mod tests {
    fn main_instance() -> Vec<String> {
        vec![crate::homes::MAIN_INSTANCE.to_owned()]
    }

    #[test]
    fn threads_of_another_instance_are_listed_only_for_that_instance() {
        let shell = json!({ "threads": [
            { "id": "a", "providerInstanceId": "claudeAgent" },
            { "id": "b", "providerInstanceId": "claudeAgent_second", "status": "failed",
              "lastErrorClass": "usage_limit", "latestRunId": "r",
              "limitRecovery": { "runId": "r", "autoResume": true, "resetAt": "2027-01-03T04:00:00Z" } }
        ] });
        let ids = |threads: &[super::ThreadSummary]| {
            threads
                .iter()
                .map(|thread| thread.id.clone())
                .collect::<Vec<_>>()
        };
        let main = parse_shell(&shell, &main_instance()).unwrap();
        assert_eq!(ids(&main), vec!["a"]);
        let second = parse_shell(&shell, &["claudeAgent_second".to_owned()]).unwrap();
        assert_eq!(ids(&second), vec!["b"]);
        assert!(second[0].auto_resume_at.is_some());
    }

    fn fake_process(root: &Path, pid: &str, args: &[&str], exe: &str) {
        let dir = root.join(pid);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("cmdline"), args.join("\0") + "\0").unwrap();
        std::os::unix::fs::symlink(exe, dir.join("exe")).unwrap();
    }

    fn own_uid() -> u32 {
        std::fs::metadata("/proc/self").unwrap().uid()
    }

    #[test]
    fn server_binary_follows_the_exe_of_the_running_t3_serve_process() {
        let root = tempfile::tempdir().unwrap();
        let npm_cli = "/home/u/.local/bin/t3";
        fake_process(root.path(), "12", &[npm_cli, "auth", "session"], npm_cli);
        fake_process(
            root.path(),
            "40",
            &["/usr/bin/node", "serve"],
            "/usr/bin/node",
        );
        fake_process(root.path(), "55", &["/tmp/x/t3", "serve"], "/usr/bin/sleep");
        fake_process(root.path(), "60", &["t3", "serve"], "/home/u/t3 (deleted)");
        let server = "/home/u/.t3/runtime/versions/0.1.7/t3";
        fake_process(root.path(), "77", &["t3", "serve"], server);
        assert_eq!(
            super::server_binary(root.path()),
            Some(PathBuf::from(server))
        );
        std::fs::remove_dir_all(root.path().join("77")).unwrap();
        assert_eq!(super::server_binary(root.path()), None);
    }

    #[test]
    fn serve_binary_ignores_processes_of_other_users() {
        let root = tempfile::tempdir().unwrap();
        let server = "/home/u/.t3/runtime/versions/0.1.7/t3";
        fake_process(root.path(), "77", &[server, "serve"], server);
        let process = root.path().join("77");
        assert_eq!(
            super::serve_binary(&process, own_uid()),
            Some(PathBuf::from(server))
        );
        assert_eq!(
            super::serve_binary(&process, own_uid().wrapping_add(1)),
            None
        );
    }

    struct Renewal {
        _dir: tempfile::TempDir,
        client: Client,
        token: PathBuf,
        calls: PathBuf,
    }

    fn renewal(script_body: &str) -> Renewal {
        let dir = tempfile::tempdir().unwrap();
        let calls = dir.path().join("calls");
        let script = dir.path().join("t3");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho x >> '{}'\n{script_body}\n",
                calls.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let proc_root = dir.path().join("proc");
        std::fs::create_dir_all(&proc_root).unwrap();
        let token = dir.path().join("t3-bearer");
        let mut client = Client::new("http://127.0.0.1:1", token.clone(), script);
        client.proc_root = proc_root;
        Renewal {
            _dir: dir,
            client,
            token,
            calls,
        }
    }

    fn call_count(renewal: &Renewal) -> usize {
        std::fs::read_to_string(&renewal.calls)
            .map(|text| text.lines().count())
            .unwrap_or(0)
    }

    fn age_file(path: &Path, age: Duration) {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - age).unwrap();
    }

    const REFUSING_CLI: &str = "echo 'ServerOwnsDatabaseError: database is owned'; exit 1";

    #[test]
    fn failed_renewal_names_binary_and_cli_output_and_backs_off() {
        let renewal = renewal(REFUSING_CLI);
        let first = format!("{:#}", renewal.client.issue_token().unwrap_err());
        assert!(first.contains("ServerOwnsDatabaseError"), "{first}");
        assert!(
            first.contains(&renewal.client.t3_bin.display().to_string()),
            "{first}"
        );
        let second = format!("{:#}", renewal.client.issue_token().unwrap_err());
        assert_eq!(first, second);
        assert_eq!(call_count(&renewal), 1);
        age_file(&renewal.client.failure_marker(), RENEW_RETRY_AFTER);
        assert!(renewal.client.issue_token().is_err());
        assert_eq!(call_count(&renewal), 2);
    }

    #[test]
    fn stale_token_renews_early_and_keeps_old_token_on_failure() {
        let renewal = renewal(REFUSING_CLI);
        std::fs::write(&renewal.token, "old").unwrap();
        assert!(!renewal.client.token_is_stale());
        age_file(&renewal.token, Duration::from_secs(26 * DAY_SECONDS));
        assert!(renewal.client.token_is_stale());
        assert_eq!(renewal.client.renew_early("old".to_owned()), "old");
        assert_eq!(renewal.client.renew_early("old".to_owned()), "old");
        assert_eq!(call_count(&renewal), 1);
    }

    #[test]
    fn successful_renewal_writes_token_and_clears_failure_marker() {
        let renewal = renewal("echo fresh-token");
        std::fs::write(renewal.client.failure_marker(), "old failure").unwrap();
        age_file(&renewal.client.failure_marker(), RENEW_RETRY_AFTER);
        std::fs::write(&renewal.token, "old").unwrap();
        age_file(&renewal.token, Duration::from_secs(26 * DAY_SECONDS));
        assert_eq!(renewal.client.renew_early("old".to_owned()), "fresh-token");
        assert_eq!(
            std::fs::read_to_string(&renewal.token).unwrap(),
            "fresh-token"
        );
        assert!(!renewal.client.failure_marker().exists());
        assert!(!renewal.client.token_is_stale());
    }

    #[test]
    fn continuation_dispatches_into_the_existing_t3_chat() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            let request = socket.read().unwrap();
            let request: Value = serde_json::from_str(request.to_text().unwrap()).unwrap();
            assert_eq!(request["tag"], "orchestration.dispatchCommand");
            assert_eq!(request["payload"]["type"], "message.dispatch");
            assert_eq!(request["payload"]["threadId"], "original-chat");
            assert_eq!(request["payload"]["messageId"], "stable-resume-id");
            assert_eq!(
                request["payload"]["commandId"],
                "limit-compact:stable-resume-id"
            );
            assert_eq!(
                request["payload"]["dispatchMode"]["type"],
                "start_immediately"
            );
            assert_eq!(request["payload"]["text"], "Continue the saved task");
            socket
                .send(Message::text(
                    json!({
                        "_tag":"Exit", "requestId":request["id"],
                        "exit":{"_tag":"Success", "value":null}
                    })
                    .to_string(),
                ))
                .unwrap();
        });
        let mut rpc = Rpc::open(&format!("http://{address}"), "test-ticket").unwrap();
        rpc.send_message(
            "original-chat",
            "Continue the saved task",
            "stable-resume-id",
        )
        .unwrap();
        server.join().unwrap();
    }

    use super::*;

    #[test]
    fn projection_reads_latest_turn_and_compaction() {
        let value = json!({
            "providerThreads": [{ "nativeThreadRef": { "nativeId": "s-1" } }],
            "providerTurns": [
                { "ordinal": 2, "tokenUsage": { "usedTokens": 12351 } },
                { "ordinal": 1, "tokenUsage": { "usedTokens": 63759 } }
            ],
            "turnItems": [
                { "ordinal": 2000003, "type": "checkpoint" },
                { "ordinal": 1000001, "type": "user_message", "createdBy": "user",
                  "startedAt": "2026-10-27T21:10:00Z" },
                { "ordinal": 2000001, "type": "user_message", "createdBy": "user",
                  "creationSource": "server", "text": "[claude-account] An account has quota again.",
                  "messageId": "m-1", "startedAt": "2026-10-27T21:18:00Z" },
                { "ordinal": 2000002, "type": "compaction", "startedAt": "2026-10-27T21:18:10Z" },
                { "ordinal": 3000001, "type": "user_message", "createdBy": "user",
                  "creationSource": "server", "text": "/compact",
                  "messageId": "m-2", "startedAt": "2026-10-27T21:30:00Z" },
                { "ordinal": 3000002, "type": "compaction", "startedAt": "2026-10-27T21:30:10Z" }
            ]
        });
        let Ok(detail) = parse_projection(&value) else {
            panic!("projection must parse");
        };
        assert_eq!(detail.native_session_ids, vec!["s-1".to_owned()]);
        assert_eq!(detail.used_tokens, Some(12351));
        assert!(detail.last_item_is_compaction);
        assert!(detail.last_compaction_at.is_some());
        assert_eq!(detail.message_ids, vec!["m-1".to_owned(), "m-2".to_owned()]);
        assert_eq!(
            detail.last_foreign_message_at.map(|time| time.to_rfc3339()),
            Some("2026-10-27T21:10:00+00:00".to_owned())
        );
        assert!(parse_projection(&json!(null)).is_err());
        assert!(parse_projection(&json!({ "providerThreads": [] })).is_err());
        let with_threads = |threads: Value| json!({ "providerThreads": threads, "providerTurns": [], "turnItems": [] });
        let Ok(unloaded) = parse_projection(&with_threads(json!([{ "nativeThreadRef": null }])))
        else {
            panic!("unloaded provider thread must parse");
        };
        assert!(unloaded.native_session_ids.is_empty());
        assert!(parse_projection(&with_threads(json!([{}]))).is_err());
        assert!(parse_projection(&with_threads(json!([{ "nativeThreadRef": {} }]))).is_err());
    }

    #[test]
    fn shell_keeps_live_claude_threads_and_flags_busy_ones() {
        let value = json!({ "threads": [
            { "id": "a", "providerInstanceId": "claudeAgent", "status": "running", "activeRunId": "r" },
            { "id": "b", "providerInstanceId": "claudeAgent", "status": "completed", "activeRunId": null,
              "latestRunCompletedAt": "2026-10-27T21:18:18.404Z" },
            { "id": "c", "providerInstanceId": "codex", "status": "completed" },
            { "id": "d", "providerInstanceId": "claudeAgent", "archivedAt": "2026-10-01T00:00:00Z" },
            { "id": "e", "providerInstanceId": "claudeAgent", "settledOverride": "settled" }
        ]});
        let Ok(threads) = parse_shell(&value, &main_instance()) else {
            panic!("shell must parse");
        };
        assert_eq!(threads.len(), 3);
        assert!(!threads[1].settled);
        assert!(threads[2].settled);
        assert!(parse_shell(&json!({}), &main_instance()).is_err());
        assert!(
            parse_shell(
                &json!({ "threads": [{ "providerInstanceId": "claudeAgent" }] }),
                &main_instance()
            )
            .is_err()
        );
        assert!(parse_shell(&json!({ "threads": [{ "id": "e" }] }), &main_instance()).is_err());
        assert!(threads[0].busy);
        assert!(!threads[1].busy);
        assert!(threads[1].last_run_completed_at.is_some());
    }

    #[test]
    fn limited_threads_need_a_failed_usage_limit_run_nobody_touched() {
        let limited = json!({
            "id": "a", "status": "failed", "lastErrorClass": "usage_limit",
            "latestRunId": "run-1", "latestRunCompletedAt": "2026-12-28T10:00:00Z",
            "modelSelection": { "instanceId": "claudeAgent", "model": "claude-opus-5-6",
                "options": [{ "id": "effort", "value": "high" }] }
        });
        let with = |patch: Value| {
            let mut thread = limited.clone();
            for (key, value) in patch.as_object().into_iter().flatten() {
                thread[key] = value.clone();
            }
            thread
        };
        let value = json!({ "threads": [
            limited.clone(),
            with(json!({ "id": "b", "status": "completed" })),
            with(json!({ "id": "c", "lastErrorClass": "provider_error" })),
            with(json!({ "id": "d", "settledOverride": "settled" })),
            with(json!({ "id": "e", "activeRunId": "run-2" })),
            with(json!({ "id": "f", "archivedAt": "2026-12-01T00:00:00Z" })),
            with(json!({ "id": "g", "pendingRuntimeRequest": { "id": "x" } })),
            with(json!({ "id": "h", "latestRunId": null })),
        ]});
        let Ok(found) = parse_limited(&value) else {
            panic!("shell must parse");
        };
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "a");
        assert_eq!(found[0].run_id, "run-1");
        assert_eq!(found[0].model, "claude-opus-5-6");
        assert!(found[0].options.is_some());
        assert!(found[0].completed_at.is_some());
        assert!(found[0].run_failed);
        assert!(found[0].top_level);
        assert_eq!(found[0].reset_at, None);
        assert!(parse_limited(&json!({})).is_err());
    }

    #[test]
    fn a_parked_thread_stays_limited_when_a_background_notice_completed_after_the_failure() {
        let parked = json!({
            "id": "parked", "status": "completed", "latestRunId": "run-16",
            "latestRunCompletedAt": "2026-12-29T18:59:02Z",
            "snoozedUntil": "2027-01-03T03:00:00.000Z",
            "limitRecovery": { "runId": "run-13", "autoResume": true, "snooze": true,
                "resetAt": "2027-01-03T03:00:00.000Z" },
            "lineage": { "relationshipToParent": null },
            "modelSelection": { "instanceId": "second", "model": "claude-opus-5-6" }
        });
        let with = |id: &str, field: &str, value: Value| {
            let mut thread = parked.clone();
            thread["id"] = json!(id);
            thread[field] = value;
            thread
        };
        let mut manual = with("no-auto-resume", "status", json!("completed"));
        manual["limitRecovery"]["autoResume"] = json!(false);
        let mut child = with("child", "status", json!("failed"));
        child["lastErrorClass"] = json!("usage_limit");
        child["usageLimitResetAt"] = json!("2027-01-03T03:00:00.000Z");
        child["lineage"]["relationshipToParent"] = json!("subagent");
        let value = json!({ "threads": [
            parked.clone(),
            with("woken", "snoozedUntil", Value::Null),
            with("snoozed-by-hand", "snoozedUntil", json!("2026-12-30T08:00:00.000Z")),
            with("stopped", "status", json!("interrupted")),
            manual,
            child,
        ]});
        let Ok(found) = parse_limited(&value) else {
            panic!("shell must parse");
        };
        let ids: Vec<&str> = found.iter().map(|thread| thread.id.as_str()).collect();
        assert_eq!(ids, ["parked", "child"]);
        assert!(!found[0].run_failed);
        assert!(found[0].top_level);
        assert!(found[1].run_failed);
        assert!(!found[1].top_level);
        assert!(found.iter().all(|thread| thread.reset_at.is_some()));
    }

    #[test]
    fn claude_accounts_split_account_wide_and_model_scoped_windows() {
        let config = json!({ "providers": [
            { "instanceId": "claudeAgent", "driver": "claudeAgent", "enabled": true,
              "status": "ready",
              "auth": { "status": "authenticated", "email": "a@x.de", "workspaceId": "w" },
              "usageLimits": { "checkedAt": "2026-12-28T10:00:00Z", "windows": [
                  { "id": "seven_day", "usedPercent": 91 },
                  { "id": "five_hour", "usedPercent": 40 },
                  { "id": "seven_day_fable", "usedPercent": 100 } ] } },
            { "instanceId": "second", "driver": "claudeAgent", "enabled": true,
              "status": "ready", "auth": { "status": "unauthenticated" } },
            { "instanceId": "codex", "driver": "codex", "enabled": true }
        ]});
        let Ok(accounts) = parse_claude_accounts(&config) else {
            panic!("config must parse");
        };
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[0].used_percent, Some(91.0));
        assert_eq!(
            accounts[0].scoped,
            vec![ScopedWindow {
                key: "fable".to_owned(),
                used_percent: 100.0
            }]
        );
        assert_eq!(accounts[0].identity.as_deref(), Some("a@x.de|w"));
        assert!(accounts[0].usable);
        assert!(!accounts[1].usable);
        assert_eq!(accounts[1].used_percent, None);
        assert!(parse_claude_accounts(&json!({})).is_err());
    }

    fn scoped_account(base: Option<f64>, scoped: &[(&str, f64)]) -> ClaudeAccount {
        ClaudeAccount {
            instance_id: "a".to_owned(),
            identity: None,
            usable: true,
            checked_at: None,
            used_percent: base,
            five_hour: None,
            seven_day: None,
            scoped: scoped
                .iter()
                .map(|(key, used)| ScopedWindow {
                    key: (*key).to_owned(),
                    used_percent: *used,
                })
                .collect(),
        }
    }

    #[test]
    fn a_full_model_window_blocks_only_its_own_model() {
        let account = scoped_account(Some(10.0), &[("fable", 100.0)]);
        assert_eq!(account.used_percent_for("claude-fable-5"), Some(100.0));
        assert_eq!(account.used_percent_for("Claude Fable 5 [1m]"), Some(100.0));
        assert_eq!(account.used_percent_for("claude-opus-5-6"), Some(10.0));
        assert_eq!(account.used_percent_for("fabled"), Some(10.0));
        assert_eq!(account.used_percent_for(""), Some(10.0));
    }

    #[test]
    fn model_windows_match_whole_word_runs_and_never_lower_the_base() {
        let account = scoped_account(Some(95.0), &[("opus_4_6", 20.0), ("sonnet", 50.0)]);
        assert_eq!(account.used_percent_for("claude-opus-4-6"), Some(95.0));
        let full = scoped_account(Some(5.0), &[("opus_4_6", 99.0)]);
        assert_eq!(full.used_percent_for("claude-opus-4-6"), Some(99.0));
        assert_eq!(full.used_percent_for("claude-opus-4-7"), Some(5.0));
        assert_eq!(full.used_percent_for("claude-opus-4-60"), Some(5.0));
        assert_eq!(
            scoped_account(None, &[("fable", 100.0)]).used_percent_for("fable"),
            None
        );
    }

    #[test]
    fn scoped_window_ids_follow_the_t3_slug_rule() {
        let config = json!({ "providers": [
            { "instanceId": "a", "driver": "claudeAgent", "enabled": true,
              "usageLimits": { "windows": [
                  { "id": "seven_day_opus_4_6", "usedPercent": 70 },
                  { "id": "seven_day_", "usedPercent": 100 },
                  { "id": "seven_day_sonnet" },
                  { "id": "other", "usedPercent": 100 } ] } }
        ]});
        let Ok(accounts) = parse_claude_accounts(&config) else {
            panic!("config must parse");
        };
        assert_eq!(accounts[0].used_percent, None);
        assert_eq!(accounts[0].scoped.len(), 1);
        assert_eq!(accounts[0].scoped[0].key, "opus_4_6");
        assert_eq!(model_key("Opus 4.6"), "opus_4_6");
        assert_eq!(model_key("  --Fable!! "), "fable");
    }
}

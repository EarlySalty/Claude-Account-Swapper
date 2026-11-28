use std::io::ErrorKind;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use tungstenite::{Message, WebSocket};

const REQUEST_TIMEOUT_SECONDS: u64 = 15;
const RPC_TIMEOUT_SECONDS: u64 = 30;
const PROTOCOL_VERSION: &str = "2";
const BUSY_STATUSES: [&str; 5] = ["preparing", "queued", "starting", "running", "waiting"];
const TOKEN_RENEW_AFTER: Duration = Duration::from_secs(25 * 24 * 60 * 60);
const FAILURE_TAIL_CHARS: usize = 400;

pub struct Client {
    base: String,
    token_path: PathBuf,
    t3_bin: PathBuf,
    agent: ureq::Agent,
}

#[derive(Debug, Clone)]
pub struct ThreadSummary {
    pub id: String,
    pub busy: bool,
    pub settled: bool,
    pub last_run_completed_at: Option<DateTime<Utc>>,
    pub last_user_message_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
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

#[derive(Debug)]
pub struct Rejected(String);

impl std::fmt::Display for Rejected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "T3 lehnte die Anfrage ab: {}", self.0)
    }
}

impl std::error::Error for Rejected {}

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
            agent,
        }
    }

    pub fn claude_threads(&self) -> Result<Vec<ThreadSummary>> {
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
        let value: Value = serde_json::from_str(&body).context("T3 lieferte kein JSON")?;
        parse_shell(&value)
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
            Some(token) if self.token_is_stale() => self.issue_token().unwrap_or(token),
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
        std::fs::metadata(&self.token_path)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age >= TOKEN_RENEW_AFTER)
    }

    fn issue_token(&self) -> Result<String> {
        let t3_bin = server_binary(Path::new("/proc")).unwrap_or_else(|| self.t3_bin.clone());
        let output = Command::new(&t3_bin)
            .args([
                "auth",
                "session",
                "issue",
                "--ttl",
                "30d",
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

pub fn server_binary(proc_root: &Path) -> Option<PathBuf> {
    let mut pids: Vec<u32> = std::fs::read_dir(proc_root)
        .ok()?
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .collect();
    pids.sort_unstable();
    pids.into_iter()
        .find_map(|pid| serve_binary(&proc_root.join(pid.to_string())))
}

fn serve_binary(process: &Path) -> Option<PathBuf> {
    let raw = std::fs::read(process.join("cmdline")).ok()?;
    let mut args = raw
        .split(|byte| *byte == 0)
        .map(|part| String::from_utf8_lossy(part).into_owned());
    let program = PathBuf::from(args.next()?);
    if args.next().as_deref() != Some("serve") || program.file_name()? != "t3" {
        return None;
    }
    if program.is_absolute() {
        return Some(program);
    }
    std::fs::read_link(process.join("exe")).ok()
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

fn is_busy(thread: &Value) -> bool {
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

pub fn parse_shell(value: &Value) -> Result<Vec<ThreadSummary>> {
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
        if provider == "claudeAgent"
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
            })
        })
        .collect()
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
        .filter(|item| item.get("createdBy").and_then(Value::as_str) != Some("system"))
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
    #[test]
    fn server_binary_follows_the_running_t3_serve_process() {
        let root = tempfile::tempdir().unwrap();
        let write = |pid: &str, args: &[&str]| {
            let dir = root.path().join(pid);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("cmdline"), args.join("\0") + "\0").unwrap();
        };
        write("self", &["/bin/bash"]);
        write("12", &["/home/u/.local/bin/t3", "auth", "session", "issue"]);
        write("40", &["/usr/bin/node", "/x/t3", "serve"]);
        write("77", &["/home/u/.t3/runtime/versions/0.1.7/t3", "serve"]);
        assert_eq!(
            super::server_binary(root.path()),
            Some(PathBuf::from("/home/u/.t3/runtime/versions/0.1.7/t3"))
        );
    }

    #[test]
    fn server_binary_resolves_relative_argv0_through_exe() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("9");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("cmdline"), "t3\0serve\0").unwrap();
        std::os::unix::fs::symlink("/opt/t3/versions/0.2.0/t3", dir.join("exe")).unwrap();
        assert_eq!(
            super::server_binary(root.path()),
            Some(PathBuf::from("/opt/t3/versions/0.2.0/t3"))
        );
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(super::server_binary(root.path()), None);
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
                { "ordinal": 2000001, "type": "user_message", "createdBy": "system",
                  "messageId": "m-1", "startedAt": "2026-10-27T21:18:00Z" },
                { "ordinal": 2000002, "type": "compaction", "startedAt": "2026-10-27T21:18:10Z" }
            ]
        });
        let Ok(detail) = parse_projection(&value) else {
            panic!("projection must parse");
        };
        assert_eq!(detail.native_session_ids, vec!["s-1".to_owned()]);
        assert_eq!(detail.used_tokens, Some(12351));
        assert!(detail.last_item_is_compaction);
        assert!(detail.last_compaction_at.is_some());
        assert_eq!(detail.message_ids, vec!["m-1".to_owned()]);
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
        let Ok(threads) = parse_shell(&value) else {
            panic!("shell must parse");
        };
        assert_eq!(threads.len(), 3);
        assert!(!threads[1].settled);
        assert!(threads[2].settled);
        assert!(parse_shell(&json!({})).is_err());
        assert!(
            parse_shell(&json!({ "threads": [{ "providerInstanceId": "claudeAgent" }] })).is_err()
        );
        assert!(parse_shell(&json!({ "threads": [{ "id": "e" }] })).is_err());
        assert!(threads[0].busy);
        assert!(!threads[1].busy);
        assert!(threads[1].last_run_completed_at.is_some());
    }
}

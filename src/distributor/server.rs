use std::io::Read;
use std::sync::Arc;
use std::thread;

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use tiny_http::{Header, Method, Request, Response, Server};

use super::engine::Engine;
use super::model::{PickRequest, ReserveMode};
use super::rules::Settings;

const MAX_BODY_BYTES: u64 = 64 * 1024;
const DEFAULT_DECISIONS: usize = 50;
const DEFAULT_HISTORY_DAYS: i64 = 7;

#[derive(Debug, PartialEq)]
pub struct Reply {
    pub status: u16,
    pub body: Value,
}

fn ok(body: impl Serialize) -> Reply {
    match serde_json::to_value(body) {
        Ok(body) => Reply { status: 200, body },
        Err(_) => fail(500, "answer could not be encoded"),
    }
}

fn fail(status: u16, message: &str) -> Reply {
    Reply {
        status,
        body: json!({ "error": message }),
    }
}

#[derive(Debug, Default, PartialEq)]
struct Change {
    approved: Option<bool>,
    reserve_percent: Option<u8>,
    reserve_mode: Option<ReserveMode>,
    plan_eur: Option<Option<u32>>,
    max_parallel: Option<Option<u32>>,
}

impl Change {
    fn parse(body: &[u8]) -> Result<Self, String> {
        let value: Value = serde_json::from_slice(body).map_err(|_| "body is not JSON")?;
        let fields = value.as_object().ok_or("body is not an object")?;
        let mut change = Self::default();
        for (name, value) in fields {
            let invalid = || format!("invalid value for {name}");
            let number = |range: fn(u64) -> bool| {
                value
                    .as_u64()
                    .filter(|number| range(*number))
                    .and_then(|number| u32::try_from(number).ok())
                    .ok_or_else(invalid)
            };
            let optional = |range: fn(u64) -> bool| {
                if value.is_null() {
                    Ok(None)
                } else {
                    number(range).map(Some)
                }
            };
            match name.as_str() {
                "approved" => change.approved = Some(value.as_bool().ok_or_else(invalid)?),
                "reservePercent" => {
                    let percent = number(|n| n <= 95)?;
                    change.reserve_percent = Some(u8::try_from(percent).map_err(|_| invalid())?);
                }
                "reserveMode" => {
                    change.reserve_mode = Some(match value.as_str() {
                        Some("soft") => ReserveMode::Soft,
                        Some("hard") => ReserveMode::Hard,
                        _ => return Err(invalid()),
                    });
                }
                "planEur" => change.plan_eur = Some(optional(|n| matches!(n, 20 | 100 | 200))?),
                "maxParallel" => {
                    change.max_parallel = Some(optional(|n| (1..=50).contains(&n))?);
                }
                _ => return Err(format!("unknown field {name}")),
            }
        }
        Ok(change)
    }

    fn apply(self, settings: &mut Settings) {
        if let Some(approved) = self.approved {
            settings.approved = Some(approved);
        }
        if let Some(percent) = self.reserve_percent {
            settings.reserve_percent = percent;
        }
        if let Some(mode) = self.reserve_mode {
            settings.reserve_mode = mode;
        }
        if let Some(plan) = self.plan_eur {
            settings.plan_eur = plan;
        }
        if let Some(parallel) = self.max_parallel {
            settings.max_parallel = parallel;
        }
    }
}

fn parameter<'a>(query: &'a str, name: &str) -> Option<&'a str> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value)
}

fn decode(text: &str) -> String {
    text.replace("%3A", ":")
        .replace("%3a", ":")
        .replace("%2B", "+")
        .replace("%2b", "+")
}

fn time(query: &str, name: &str) -> Result<Option<DateTime<Utc>>, Reply> {
    parameter(query, name)
        .map(|text| {
            DateTime::parse_from_rfc3339(&decode(text))
                .map(|time| time.with_timezone(&Utc))
                .map_err(|_| fail(400, "from and to must be ISO 8601 times"))
        })
        .transpose()
}

fn history(engine: &Engine, query: &str) -> Reply {
    let range = time(query, "from").and_then(|from| Ok((from, time(query, "to")?)));
    match range {
        Ok((from, to)) => {
            let to = to.unwrap_or_else(Utc::now);
            let from = from.unwrap_or(to - chrono::Duration::days(DEFAULT_HISTORY_DAYS));
            match engine.history(from, to) {
                Ok(history) => ok(history),
                Err(_) => fail(503, "database is not reachable"),
            }
        }
        Err(reply) => reply,
    }
}

fn put_account(engine: &Engine, instance_id: &str, body: &[u8]) -> Reply {
    if engine.account(instance_id).is_none() {
        return fail(404, "unknown account");
    }
    let change = match Change::parse(body) {
        Ok(change) => change,
        Err(message) => return fail(400, &message),
    };
    if engine
        .change(instance_id, |settings| change.apply(settings))
        .is_err()
    {
        return fail(503, "database is not reachable");
    }
    match engine.account(instance_id) {
        Some(account) => ok(account),
        None => fail(404, "unknown account"),
    }
}

fn pick(engine: &Engine, body: &[u8]) -> Reply {
    let Ok(request) = serde_json::from_slice::<PickRequest>(body) else {
        return fail(400, "body needs role, source and optionally oldPick");
    };
    match engine.pick(request) {
        Some(decision) => ok(decision),
        None => fail(400, "unknown role"),
    }
}

fn put_mode(body: &[u8]) -> Reply {
    let value: Option<Value> = serde_json::from_slice(body).ok();
    let mode = value
        .as_ref()
        .and_then(Value::as_object)
        .filter(|fields| fields.len() == 1)
        .and_then(|fields| fields.get("mode"))
        .and_then(Value::as_str);
    match mode {
        Some("shadow") => ok(json!({ "mode": "shadow" })),
        Some("live") => fail(409, "live mode is not available in this stage"),
        _ => fail(400, "mode must be shadow or live"),
    }
}

pub fn route(engine: &Engine, method: &Method, url: &str, body: &[u8]) -> Reply {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    match (method, path) {
        (Method::Get, "/v1/state") => ok(engine.state()),
        (Method::Get, "/v1/history") => history(engine, query),
        (Method::Get, "/v1/decisions") => {
            let limit = match parameter(query, "limit") {
                Some(limit) => limit.parse().ok(),
                None => Some(DEFAULT_DECISIONS),
            };
            match limit {
                Some(limit) => ok(json!({ "decisions": engine.decisions(limit) })),
                None => fail(400, "limit must be a number"),
            }
        }
        (Method::Post, "/v1/pick") => pick(engine, body),
        (Method::Put, "/v1/mode") => put_mode(body),
        (Method::Put, _) => match path.strip_prefix("/v1/accounts/") {
            Some(instance_id) if !instance_id.is_empty() => put_account(engine, instance_id, body),
            _ => fail(404, "not found"),
        },
        _ => fail(404, "not found"),
    }
}

fn handle(engine: &Engine, mut request: Request) {
    let mut body = Vec::new();
    let read = request
        .as_reader()
        .take(MAX_BODY_BYTES + 1)
        .read_to_end(&mut body);
    let reply = match read {
        Ok(_) if body.len() as u64 > MAX_BODY_BYTES => fail(413, "body is too large"),
        Ok(_) => route(engine, request.method(), request.url(), &body),
        Err(_) => fail(400, "body is not readable"),
    };
    let mut response = Response::from_string(reply.body.to_string()).with_status_code(reply.status);
    if let Ok(header) = Header::from_bytes("Content-Type", "application/json") {
        response.add_header(header);
    }
    if let Err(error) = request.respond(response) {
        eprintln!("answer not delivered: {error}");
    }
}

pub fn serve(server: &Server, engine: Arc<Engine>) -> Result<()> {
    for request in server.incoming_requests() {
        let engine = Arc::clone(&engine);
        thread::spawn(move || handle(&engine, request));
    }
    bail!("Der Socket-Dienst nimmt keine Anfragen mehr an.")
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize, Serializer};

fn iso<S: Serializer>(time: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&time.to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn iso_opt<S: Serializer>(time: &Option<DateTime<Utc>>, serializer: S) -> Result<S::Ok, S::Error> {
    match time {
        Some(time) => iso(time, serializer),
        None => serializer.serialize_none(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Shadow,
    Live,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReserveMode {
    Soft,
    Hard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlanSource {
    Detected,
    User,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ParallelSource {
    Start,
    Measured,
    User,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WindowKind {
    Session,
    Weekly,
}

impl WindowKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Weekly => "weekly",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Burn,
    Normal,
    Reserved,
    Stale,
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasonCode {
    BurnDown,
    ExpiringFirst,
    ReserveSoonestReset,
    StaleOnly,
    NoneFree,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Excluded {
    NotApproved,
    Full,
    Busy,
    ModelNotAvailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProblemCode {
    T3Unreachable,
    UsageSourceUnreachable,
    UsageStale,
    PlanUnknown,
    DatabaseUnreachable,
    PyramidUnreadable,
    NoAccountFree,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StateView {
    pub version: u32,
    pub mode: Mode,
    #[serde(serialize_with = "iso")]
    pub generated_at: DateTime<Utc>,
    pub accounts: Vec<AccountView>,
    pub problems: Vec<Problem>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Problem {
    pub code: ProblemCode,
    pub instance_id: Option<String>,
    pub message: String,
    #[serde(serialize_with = "iso")]
    pub since: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountView {
    pub instance_id: String,
    pub driver: String,
    pub label: String,
    pub approved: bool,
    pub reserve_percent: u8,
    pub reserve_mode: ReserveMode,
    pub plan: PlanView,
    pub parallel: ParallelView,
    pub running: u32,
    pub usable: bool,
    #[serde(serialize_with = "iso_opt")]
    pub checked_at: Option<DateTime<Utc>>,
    pub pools: Vec<PoolView>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlanView {
    pub eur: Option<u32>,
    pub source: PlanSource,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ParallelView {
    pub allowed: u32,
    pub start: u32,
    pub source: ParallelSource,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolView {
    pub id: String,
    pub label: String,
    pub phase: Phase,
    pub rank: Option<u32>,
    #[serde(serialize_with = "iso_opt")]
    pub burn_from: Option<DateTime<Utc>>,
    pub windows: Vec<Window>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Window {
    pub id: String,
    pub kind: WindowKind,
    pub label: String,
    pub model_scope: Option<String>,
    pub used_percent: f64,
    #[serde(serialize_with = "iso_opt")]
    pub resets_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OldPick {
    pub model: String,
    pub instance_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pick {
    pub model: String,
    pub instance_id: String,
    pub effort: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Candidate {
    pub model: String,
    pub instance_id: Option<String>,
    pub phase: Phase,
    pub rank: Option<u32>,
    pub excluded: Option<Excluded>,
    pub used_percent: Option<f64>,
    #[serde(serialize_with = "iso_opt")]
    pub resets_at: Option<DateTime<Utc>>,
}

impl Candidate {
    pub fn without_account(model: &str) -> Self {
        Self {
            model: model.to_owned(),
            instance_id: None,
            phase: Phase::Stale,
            rank: None,
            excluded: Some(Excluded::ModelNotAvailable),
            used_percent: None,
            resets_at: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Decision {
    pub id: String,
    #[serde(serialize_with = "iso")]
    pub at: DateTime<Utc>,
    pub mode: Mode,
    pub role: String,
    pub source: String,
    pub reason_code: ReasonCode,
    pub pick: Option<Pick>,
    pub old_pick: Option<OldPick>,
    #[serde(serialize_with = "iso_opt")]
    pub next_free_at: Option<DateTime<Utc>>,
    pub candidates: Vec<Candidate>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PickRequest {
    pub role: String,
    pub source: String,
    #[serde(default)]
    pub old_pick: Option<OldPick>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct History {
    pub series: Vec<Series>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Series {
    pub instance_id: String,
    pub pool_id: String,
    pub window_id: String,
    pub kind: WindowKind,
    pub points: Vec<Point>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Point {
    #[serde(serialize_with = "iso")]
    pub at: DateTime<Utc>,
    pub used_percent: f64,
    #[serde(serialize_with = "iso_opt")]
    pub resets_at: Option<DateTime<Utc>>,
}

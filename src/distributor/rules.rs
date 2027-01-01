use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use super::model::{
    Excluded, ParallelSource, ParallelView, Phase, PlanSource, PlanView, ReasonCode, ReserveMode,
    Window, WindowKind,
};
use crate::t3::model_key;

pub const DEFAULT_RESERVE_PERCENT: u8 = 30;
pub const STALE_AFTER_MINUTES: i64 = 30;
pub const FULL_PERCENT: f64 = 98.0;
pub const DEFAULT_WINDOW_COST_PERCENT: f64 = 15.0;
const SESSION_HOURS: i64 = 5;
const LAST_HOUR_MINUTES: i64 = 60;
const UNKNOWN_WEEK_HOURS: f64 = 7.0 * 24.0;
const UNKNOWN_PLAN_WEIGHT_EUR: u32 = 20;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    pub approved: Option<bool>,
    pub reserve_percent: u8,
    pub reserve_mode: ReserveMode,
    pub plan_eur: Option<u32>,
    pub max_parallel: Option<u32>,
    pub seen_subscription: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            approved: None,
            reserve_percent: DEFAULT_RESERVE_PERCENT,
            reserve_mode: ReserveMode::Soft,
            plan_eur: None,
            max_parallel: None,
            seen_subscription: false,
        }
    }
}

impl Settings {
    pub fn approved(&self) -> bool {
        self.approved.unwrap_or(self.seen_subscription)
    }
}

pub fn plan(settings: &Settings, detected: Option<u32>) -> PlanView {
    match (settings.plan_eur, detected) {
        (Some(eur), _) => PlanView {
            eur: Some(eur),
            source: PlanSource::User,
        },
        (None, Some(eur)) => PlanView {
            eur: Some(eur),
            source: PlanSource::Detected,
        },
        (None, None) => PlanView {
            eur: None,
            source: PlanSource::Unknown,
        },
    }
}

pub fn start_parallel(eur: Option<u32>) -> u32 {
    match eur {
        Some(100) => 6,
        Some(200) => 12,
        _ => 2,
    }
}

pub fn parallel(
    settings: &Settings,
    eur: Option<u32>,
    windows: &[&Window],
    rate_per_agent_hour: Option<f64>,
    now: DateTime<Utc>,
) -> ParallelView {
    let start = start_parallel(eur);
    if let Some(allowed) = settings.max_parallel {
        return ParallelView {
            allowed,
            start,
            source: ParallelSource::User,
        };
    }
    let measured = rate_per_agent_hour
        .filter(|rate| *rate > 0.0)
        .and_then(|rate| {
            let session = windows
                .iter()
                .filter(|window| window.kind == WindowKind::Session)
                .max_by(|a, b| a.used_percent.total_cmp(&b.used_percent))?;
            let hours = match session.resets_at {
                Some(resets_at) => (resets_at - now).num_seconds() as f64 / 3600.0,
                None if session.used_percent <= 0.0 => 0.0,
                None => return None,
            };
            let used = if hours <= 0.0 {
                0.0
            } else {
                session.used_percent
            };
            let hours = if hours <= 0.0 {
                SESSION_HOURS as f64
            } else {
                hours
            };
            let agents = ((100.0 - used) / (rate * hours)).floor();
            Some(agents.clamp(1.0, f64::from(start * 2)) as u32)
        });
    match measured {
        Some(allowed) => ParallelView {
            allowed,
            start,
            source: ParallelSource::Measured,
        },
        None => ParallelView {
            allowed: start,
            start,
            source: ParallelSource::Start,
        },
    }
}

pub fn binding<'a>(windows: &'a [Window], model: Option<&str>) -> Vec<&'a Window> {
    let model = model.map(|model| format!("_{}_", model_key(model)));
    windows
        .iter()
        .filter(|window| match (&window.model_scope, &model) {
            (None, _) => true,
            (Some(scope), Some(model)) => model.contains(&format!("_{}_", model_key(scope))),
            (Some(_), None) => false,
        })
        .collect()
}

pub fn burn_lead(remaining_percent: f64, window_cost_percent: f64) -> Duration {
    let windows = (remaining_percent.max(0.0) / window_cost_percent.max(1.0)).ceil() as i64;
    Duration::hours(windows * SESSION_HOURS + SESSION_HOURS)
}

pub struct PoolInput<'a> {
    pub windows: Vec<&'a Window>,
    pub usable: bool,
    pub checked_at: Option<DateTime<Utc>>,
    pub window_cost_percent: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Assessment {
    pub phase: Phase,
    pub burn_from: Option<DateTime<Utc>>,
    pub weekly_used: Option<f64>,
    pub weekly_resets_at: Option<DateTime<Utc>>,
    pub blocked_until: Option<DateTime<Utc>>,
}

fn has_reset(window: &Window, now: DateTime<Utc>) -> bool {
    window.resets_at.is_some_and(|at| at <= now)
}

fn used(window: &Window, now: DateTime<Utc>) -> f64 {
    if has_reset(window, now) {
        0.0
    } else {
        window.used_percent
    }
}

pub fn assess(input: &PoolInput<'_>, settings: &Settings, now: DateTime<Utc>) -> Assessment {
    let threshold = 100.0 - f64::from(settings.reserve_percent);
    let hard = settings.reserve_mode == ReserveMode::Hard;
    let soft = !hard;
    let weekly = input
        .windows
        .iter()
        .filter(|window| window.kind == WindowKind::Weekly)
        .max_by(|a, b| used(a, now).total_cmp(&used(b, now)))
        .copied();
    let weekly_used = weekly.map(|window| used(window, now));
    let weekly_resets_at = weekly
        .and_then(|window| window.resets_at)
        .filter(|at| *at > now);
    let burn_from = match (soft, weekly_used, weekly_resets_at) {
        (true, Some(used), Some(resets_at)) => {
            Some(resets_at - burn_lead(100.0 - used, input.window_cost_percent))
        }
        _ => None,
    };
    let result = |phase, blocked_until| Assessment {
        phase,
        burn_from,
        weekly_used,
        weekly_resets_at,
        blocked_until,
    };
    if !input.usable {
        return result(Phase::Full, None);
    }
    let blocking: Vec<&&Window> = input
        .windows
        .iter()
        .filter(|window| {
            let used = used(window, now);
            used >= FULL_PERCENT || (hard && used >= threshold)
        })
        .collect();
    if !blocking.is_empty() {
        let until = blocking
            .iter()
            .map(|window| window.resets_at)
            .collect::<Option<Vec<_>>>()
            .and_then(|times| times.into_iter().max());
        return result(Phase::Full, until);
    }
    let fresh = input
        .checked_at
        .is_some_and(|at| now - at <= Duration::minutes(STALE_AFTER_MINUTES));
    if !fresh || input.windows.is_empty() {
        return result(if hard { Phase::Full } else { Phase::Stale }, None);
    }
    if burn_from.is_some_and(|from| now >= from) {
        return result(Phase::Burn, None);
    }
    let reserved = soft
        && input.windows.iter().any(|window| {
            let last_hour = window.kind == WindowKind::Session
                && window
                    .resets_at
                    .is_some_and(|at| at - now <= Duration::minutes(LAST_HOUR_MINUTES));
            !last_hour && used(window, now) >= threshold
        });
    result(
        if reserved {
            Phase::Reserved
        } else {
            Phase::Normal
        },
        None,
    )
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub approved: bool,
    pub offers_model: bool,
    pub assessment: Assessment,
    pub eur: Option<u32>,
    pub reserve_percent: u8,
    pub running: u32,
    pub allowed: u32,
    pub list_order: usize,
    pub instance_id: String,
    pub pool_id: String,
}

impl Entry {
    pub fn excluded(&self) -> Option<Excluded> {
        let allowed = match self.assessment.phase {
            Phase::Stale => self.allowed.min(1),
            _ => self.allowed,
        };
        if !self.approved {
            Some(Excluded::NotApproved)
        } else if !self.offers_model {
            Some(Excluded::ModelNotAvailable)
        } else if self.assessment.phase == Phase::Full {
            Some(Excluded::Full)
        } else if self.running >= allowed {
            Some(Excluded::Busy)
        } else {
            None
        }
    }

    fn score(&self, now: DateTime<Utc>) -> f64 {
        let used = self.assessment.weekly_used.unwrap_or(0.0);
        let remaining = (100.0 - used - f64::from(self.reserve_percent)).max(0.0);
        let hours = self
            .assessment
            .weekly_resets_at
            .map(|at| (at - now).num_seconds() as f64 / 3600.0)
            .unwrap_or(UNKNOWN_WEEK_HOURS)
            .max(1.0 / 60.0);
        let weight = f64::from(self.eur.unwrap_or(UNKNOWN_PLAN_WEIGHT_EUR));
        let load = 1.0 + f64::from(self.running) / f64::from(self.allowed.max(1));
        remaining * weight / hours / load
    }
}

fn phase_order(phase: Phase) -> u8 {
    match phase {
        Phase::Burn => 0,
        Phase::Normal => 1,
        Phase::Reserved => 2,
        Phase::Stale => 3,
        Phase::Full => 4,
    }
}

fn compare(a: &Entry, b: &Entry, now: DateTime<Utc>) -> std::cmp::Ordering {
    let reset = |entry: &Entry| {
        entry
            .assessment
            .weekly_resets_at
            .unwrap_or(DateTime::<Utc>::MAX_UTC)
    };
    phase_order(a.assessment.phase)
        .cmp(&phase_order(b.assessment.phase))
        .then_with(|| match a.assessment.phase {
            Phase::Burn | Phase::Reserved => reset(a).cmp(&reset(b)),
            Phase::Normal => b.score(now).total_cmp(&a.score(now)),
            Phase::Stale | Phase::Full => std::cmp::Ordering::Equal,
        })
        .then_with(|| a.list_order.cmp(&b.list_order))
        .then_with(|| a.instance_id.cmp(&b.instance_id))
        .then_with(|| a.pool_id.cmp(&b.pool_id))
}

pub fn ranks(entries: &[Entry], now: DateTime<Utc>) -> Vec<Option<u32>> {
    let mut eligible: Vec<usize> = (0..entries.len())
        .filter(|index| entries[*index].excluded().is_none())
        .collect();
    eligible.sort_by(|a, b| compare(&entries[*a], &entries[*b], now));
    let mut ranks = vec![None; entries.len()];
    for (position, index) in eligible.into_iter().enumerate() {
        ranks[index] = Some(position as u32 + 1);
    }
    ranks
}

pub fn reason(best: Option<Phase>) -> ReasonCode {
    match best {
        Some(Phase::Burn) => ReasonCode::BurnDown,
        Some(Phase::Normal) => ReasonCode::ExpiringFirst,
        Some(Phase::Reserved) => ReasonCode::ReserveSoonestReset,
        Some(Phase::Stale) => ReasonCode::StaleOnly,
        Some(Phase::Full) | None => ReasonCode::NoneFree,
    }
}

pub fn next_free(entries: &[Entry]) -> Option<DateTime<Utc>> {
    let waits_for_an_agent = entries
        .iter()
        .any(|entry| entry.excluded() == Some(Excluded::Busy));
    if waits_for_an_agent {
        return None;
    }
    entries
        .iter()
        .filter(|entry| entry.excluded() == Some(Excluded::Full))
        .filter_map(|entry| entry.assessment.blocked_until)
        .min()
}

#[cfg(test)]
#[path = "rules_tests.rs"]
mod tests;

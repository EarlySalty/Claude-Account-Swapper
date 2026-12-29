//! Nutzungslimits eines Claude-Accounts abfragen und daraus einen Wechsel ableiten.
//!
//! Anthropic liefert die Auslastung zum OAuth-Login, nicht zum Geraet. Damit laesst sich die
//! Auslastung eines Accounts auch dann lesen, wenn er gerade nicht aktiv ist - genau das macht
//! einen vorausschauenden Wechsel moeglich. Die Abfrage verbraucht selbst kein Kontingent.

use std::cmp::Ordering;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Standardschwelle, ab der ein Fuenf-Stunden-Fenster als verbraucht gilt.
pub const DEFAULT_SWITCH_THRESHOLD: f64 = 98.0;
/// Ein haengender Request wuerde sonst den Hintergrunddienst anhalten.
const REQUEST_TIMEOUT_SECONDS: u64 = 10;
const DEFAULT_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const DEFAULT_PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";

/// Ein Limitfenster: wie voll es ist und wann es sich zuruecksetzt.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct Bucket {
    pub utilization: f64,
    pub resets_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unlimited: bool,
}

impl Bucket {
    pub fn new(utilization: f64, resets_at: Option<DateTime<Utc>>) -> Self {
        Self {
            utilization,
            resets_at,
            unlimited: false,
        }
    }

    pub fn unlimited() -> Self {
        Self {
            utilization: 0.0,
            resets_at: None,
            unlimited: true,
        }
    }

    fn settled(self, now: DateTime<Utc>) -> Self {
        match self.resets_at {
            Some(resets_at) if resets_at <= now => Self::new(0.0, None),
            _ => self,
        }
    }
}

/// Die beiden Fenster, die ueber die Nutzbarkeit eines Accounts entscheiden.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct Usage {
    pub five_hour: Bucket,
    pub seven_day: Bucket,
}

/// Eine gemerkte Auslastung samt Abfragezeitpunkt.
///
/// Der Endpunkt ist selbst ratenbegrenzt und antwortet unter Last mit `429`. Ohne einen
/// gemerkten Stand faellt dann ausgerechnet der Account als Ziel aus, der am dringendsten
/// bewertet werden muesste. Ein Wert von vor ein paar Minuten ist dafuer allemal besser als
/// gar keiner - solange sein Alter mitgemeldet wird.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct CachedUsage {
    #[serde(flatten)]
    pub usage: Usage,
    /// Unix-Sekunden der Abfrage, die diesen Stand geliefert hat.
    pub fetched_at: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub via_t3: bool,
}

/// Wie weit ein einzelner Account benutzt werden darf.
///
/// Ohne Eintrag gilt die globale Schwelle. Wer einem Account eine Reserve lassen will - etwa
/// weil das Wochenkontingent fuer einen bestimmten Zweck freibleiben soll - setzt hier einen
/// niedrigeren Wert; der Account wird dann schon vorher verlassen.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub struct Stops {
    /// Grenze fuer das Fuenf-Stunden-Fenster in Prozent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub five_hour: Option<f64>,
    /// Grenze fuer das Wochenfenster in Prozent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seven_day: Option<f64>,
    /// Harte Grenze: dieser Account wird auch dann nicht angebrochen, wenn sonst gar kein
    /// Account mehr frei ist. Ohne das Kennzeichen ist die Grenze eine Reserve, die im
    /// Notfall genutzt wird - protokolliert, damit es nicht unbemerkt passiert.
    #[serde(default)]
    pub hard: bool,
}

impl Stops {
    fn five_hour_or(&self, fallback: f64) -> f64 {
        self.five_hour.unwrap_or(fallback)
    }

    fn seven_day_or(&self, fallback: f64) -> f64 {
        self.seven_day.unwrap_or(fallback)
    }

    pub fn is_set(&self) -> bool {
        self.five_hour.is_some() || self.seven_day.is_some()
    }
}

/// Ein Account, dessen Auslastung gelesen werden konnte, samt seiner eigenen Grenzen.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub name: String,
    pub usage: Usage,
    pub stops: Stops,
}

impl Candidate {
    /// Der Account ist unter seinen *eigenen* Grenzen - er darf regulaer benutzt werden.
    pub fn within_stops(&self, threshold: f64) -> bool {
        self.usage.is_free_with(
            self.stops.five_hour_or(threshold),
            self.stops.seven_day_or(threshold),
        )
    }

    fn has_real_quota(&self) -> bool {
        !self.stops.hard && self.usage.is_free_with(100.0, 100.0)
    }

    fn keeps_manual_pin(&self, threshold: f64) -> bool {
        self.has_real_quota() || (self.stops.hard && self.within_stops(threshold))
    }

    /// Der Account hat noch echtes Kontingent, seine eigene Reserve waere aber angebrochen.
    /// Bei einer harten Grenze gibt es diesen Fall nicht.
    fn within_global_limit(&self, threshold: f64) -> bool {
        !self.stops.hard && self.usage.is_free_with(threshold, threshold)
    }

    /// Wann dieser Account wieder benutzbar wird. Eine harte Grenze verschiebt den Zeitpunkt,
    /// eine weiche nicht: die duerfte man ja notfalls anbrechen.
    fn unblocked_at(&self, threshold: f64) -> Option<DateTime<Utc>> {
        if self.stops.hard {
            self.usage.unblocked_at_with(
                self.stops.five_hour_or(threshold),
                self.stops.seven_day_or(threshold),
            )
        } else {
            self.usage.unblocked_at_with(threshold, threshold)
        }
    }

    fn weekly_headroom(&self, threshold: f64) -> f64 {
        self.stops.seven_day_or(threshold) - self.usage.seven_day.utilization
    }

    pub fn weekly_pace(&self, threshold: f64, now: DateTime<Utc>) -> f64 {
        let hours_left = self
            .usage
            .seven_day
            .resets_at
            .map(|reset| (reset - now).num_minutes() as f64 / 60.0)
            .unwrap_or(WEEK_HOURS)
            .max(PACE_MIN_HOURS);
        self.weekly_headroom(threshold).max(0.0) / hours_left
    }

    fn five_hour_headroom(&self, threshold: f64) -> f64 {
        self.stops.five_hour_or(threshold) - self.usage.five_hour.utilization
    }

    fn describe(&self, threshold: f64) -> String {
        let five_stop = self.stops.five_hour_or(threshold);
        let seven_stop = self.stops.seven_day_or(threshold);
        let five = match self.usage.five_hour.unlimited {
            true => "ohne Limit".to_owned(),
            false => format!("{:.0}%/{five_stop:.0}%", self.usage.five_hour.utilization),
        };
        let mut text = format!(
            "5h {five}, 7d {:.0}%/{:.0}%",
            self.usage.seven_day.utilization, seven_stop
        );
        if self.stops.is_set() {
            text.push_str(if self.stops.hard {
                ", eigene Grenze (hart)"
            } else {
                ", eigene Grenze"
            });
        }
        text
    }
}

impl Usage {
    pub fn settled(self, now: DateTime<Utc>) -> Self {
        Self {
            five_hour: self.five_hour.settled(now),
            seven_day: self.seven_day.settled(now),
        }
    }

    pub fn job_window(&self) -> Option<DateTime<Utc>> {
        match self.five_hour.unlimited {
            true => self.seven_day.resets_at,
            false => self.five_hour.resets_at,
        }
    }

    pub fn job_window_seconds(&self) -> u64 {
        match self.five_hour.unlimited {
            true => 7 * 24 * 60 * 60,
            false => 5 * 60 * 60,
        }
    }

    /// Beide Fenster liegen unter der Schwelle - der Account ist benutzbar.
    pub fn is_free(&self, threshold: f64) -> bool {
        self.is_free_with(threshold, threshold)
    }

    fn is_free_with(&self, five_hour: f64, seven_day: f64) -> bool {
        self.five_hour.utilization < five_hour && self.seven_day.utilization < seven_day
    }

    /// Wann dieser Account frei wird: der spaeteste Reset unter den Fenstern, die ihn gerade
    /// blockieren. Ein Account ist erst dann wieder nutzbar, wenn *alle* vollen Fenster
    /// zurueckgesetzt sind; der frueheste Reset waere hier die falsche Auskunft.
    ///
    /// `None` heisst "nicht datierbar" - entweder blockiert nichts, oder ein blockierendes
    /// Fenster nennt keinen Zeitpunkt. Beides schliesst den Account als Wartekandidaten aus:
    /// ein unbekannter Zeitpunkt darf nie als der fruehere durchgehen.
    fn unblocked_at_with(&self, five_hour: f64, seven_day: f64) -> Option<DateTime<Utc>> {
        let mut blocked: Option<DateTime<Utc>> = None;
        for (bucket, threshold) in [(self.five_hour, five_hour), (self.seven_day, seven_day)] {
            if bucket.utilization >= threshold {
                let resets_at = bucket.resets_at?;
                blocked = Some(match blocked {
                    Some(current) => current.max(resets_at),
                    None => resets_at,
                });
            }
        }
        blocked
    }
}

/// Was mit dem aktiven Account geschehen soll. Jede Variante traegt ihre Begruendung mit:
/// eine Entscheidung ohne nachvollziehbaren Grund ist im Log wertlos.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Stay { reason: String },
    SwitchTo { name: String, reason: String },
    NoCandidate { reason: String },
}

impl Decision {
    pub fn reason(&self) -> &str {
        match self {
            Self::Stay { reason }
            | Self::SwitchTo { reason, .. }
            | Self::NoCandidate { reason } => reason,
        }
    }
}

/// Waehlt den Account, auf dem weitergearbeitet werden soll.
///
/// Rein und ohne Seiteneffekte: `accounts` enthaelt jeden Account, dessen Auslastung wirklich
/// gelesen werden konnte - unerreichbare Accounts fehlen hier bewusst, damit sie nie gewaehlt
/// werden. Fehlt darin der aktive Account, wird nicht geraten, sondern gar nicht gewechselt.
/// Die Auswahl laeuft in drei Stufen, weil eine enge eigene Grenze sonst jeden Wechsel
/// verhindern wuerde: erst Accounts unter ihrer eigenen Grenze, dann - falls es keinen gibt -
/// Accounts mit echtem Restkontingent, deren Reserve dafuer angebrochen wird, und zuletzt der
/// Account, der am fruehesten wieder frei ist.
pub fn pick_target(active: &str, accounts: &[Candidate], threshold: f64) -> Decision {
    pick_target_with(active, accounts, threshold, None)
}

pub fn manual_pin_holds(current: Option<&Candidate>, threshold: f64) -> bool {
    current.is_none_or(|candidate| candidate.keeps_manual_pin(threshold))
}

pub fn with_stale_targets(
    active: &str,
    threshold: f64,
    mut fresh: Vec<Candidate>,
    stale: Vec<Candidate>,
) -> Vec<Candidate> {
    let confirmed_target = fresh
        .iter()
        .any(|candidate| candidate.name != active && candidate.within_stops(threshold));
    if !confirmed_target {
        fresh.extend(stale);
    }
    fresh
}

pub fn recovery_target<'a>(
    active: &str,
    accounts: &'a [Candidate],
    threshold: f64,
    pacing: Option<DateTime<Utc>>,
) -> Option<&'a Candidate> {
    reactive_target(active, accounts, threshold, pacing)
        .or_else(|| {
            rank(
                pacing,
                threshold,
                accounts.iter().filter(|candidate| {
                    candidate.name != active && candidate.within_global_limit(threshold)
                }),
            )
        })
        .or_else(|| {
            rank(
                pacing,
                threshold,
                accounts
                    .iter()
                    .filter(|candidate| candidate.name != active && candidate.has_real_quota()),
            )
        })
        .or_else(|| {
            accounts
                .iter()
                .filter(|candidate| candidate.name != active)
                .filter_map(|candidate| candidate.unblocked_at(threshold).map(|at| (candidate, at)))
                .min_by(|(a, at), (b, bt)| at.cmp(bt).then_with(|| a.name.cmp(&b.name)))
                .map(|(candidate, _)| candidate)
        })
}

const WEEK_HOURS: f64 = 7.0 * 24.0;
const PACE_MIN_HOURS: f64 = 1.0;
pub const PACE_SWITCH_RATIO: f64 = 1.15;
pub const PACE_MIN_FIVE_HOUR_HEADROOM: f64 = 10.0;

pub fn pick_target_with(
    active: &str,
    accounts: &[Candidate],
    threshold: f64,
    pacing: Option<DateTime<Utc>>,
) -> Decision {
    let Some(current) = accounts.iter().find(|candidate| candidate.name == active) else {
        return Decision::NoCandidate {
            reason: format!(
                "Auslastung von `{active}` ist unbekannt; ohne sie wird nicht gewechselt"
            ),
        };
    };

    if current.within_stops(threshold) {
        if let Some(now) = pacing
            && let Some(decision) = pacing_switch(current, accounts, threshold, now)
        {
            return decision;
        }
        return Decision::Stay {
            reason: format!(
                "`{active}` ist unter seiner Grenze ({})",
                current.describe(threshold)
            ),
        };
    }

    if let Some(target) = reactive_target(active, accounts, threshold, pacing) {
        return Decision::SwitchTo {
            name: target.name.clone(),
            reason: format!(
                "`{active}` hat seine Grenze erreicht ({}); `{}` ist frei ({})",
                current.describe(threshold),
                target.name,
                target.describe(threshold)
            ),
        };
    }

    // Kein Account unter seiner eigenen Grenze. Wer noch echtes Kontingent hat, kommt jetzt
    // trotzdem in Frage - seine Reserve wird angebrochen, und genau das steht auch so im Log.
    // Der aktive Account ist hier bewusst dabei: bringt ein Wechsel nichts, bleibt er stehen.
    if let Some(target) = rank(
        pacing,
        threshold,
        accounts
            .iter()
            .filter(|candidate| candidate.within_global_limit(threshold)),
    ) {
        if target.name == active {
            return Decision::Stay {
                reason: format!(
                    "kein Account ist unter seiner Grenze; `{active}` ({}) hat noch am meisten \
                     Kontingent, seine Reserve wird angebrochen",
                    current.describe(threshold)
                ),
            };
        }
        return Decision::SwitchTo {
            name: target.name.clone(),
            reason: format!(
                "kein Account ist unter seiner Grenze; `{active}` ({}) wird verlassen, \
                 die Reserve von `{}` ({}) wird angebrochen",
                current.describe(threshold),
                target.name,
                target.describe(threshold)
            ),
        };
    }

    if current.has_real_quota() {
        return Decision::Stay {
            reason: format!(
                "alle Accounts sind ueber der Schwelle; `{active}` ({}) hat noch echtes \
                 Kontingent und bleibt aktiv",
                current.describe(threshold)
            ),
        };
    }

    if let Some(target) = rank(
        pacing,
        threshold,
        accounts
            .iter()
            .filter(|candidate| candidate.name != active && candidate.has_real_quota()),
    ) {
        return Decision::SwitchTo {
            name: target.name.clone(),
            reason: format!(
                "`{active}` ist am echten Limit ({}); `{}` hat noch echtes Kontingent ({})",
                current.describe(threshold),
                target.name,
                target.describe(threshold)
            ),
        };
    }

    // Auch kein Restkontingent. Dann gewinnt der, der am fruehesten wieder frei wird - warten
    // muss man ohnehin, die Frage ist nur, wo am kuerzesten.
    let mut soonest: Vec<(&Candidate, DateTime<Utc>)> = accounts
        .iter()
        .filter_map(|candidate| {
            candidate
                .unblocked_at(threshold)
                .map(|unblocked| (candidate, unblocked))
        })
        .collect();
    soonest.sort_by(|(left, left_at), (right, right_at)| {
        left_at
            .cmp(right_at)
            .then_with(|| left.name.cmp(&right.name))
    });
    let Some((target, unblocked)) = soonest.first() else {
        return Decision::NoCandidate {
            reason: format!("`{active}` ist voll, aber kein Account meldet ein Reset-Fenster"),
        };
    };

    if target.name == active {
        return Decision::Stay {
            reason: format!(
                "alle Accounts sind voll; `{active}` ({}) wird als erster wieder frei",
                current.describe(threshold)
            ),
        };
    }
    Decision::SwitchTo {
        name: target.name.clone(),
        reason: format!(
            "alle Accounts sind voll; `{active}` ({}) wartet laenger als `{}` ({}, frei ab {})",
            current.describe(threshold),
            target.name,
            target.describe(threshold),
            unblocked.with_timezone(&chrono::Local).format("%F %H:%M")
        ),
    }
}

fn pacing_switch(
    current: &Candidate,
    accounts: &[Candidate],
    threshold: f64,
    now: DateTime<Utc>,
) -> Option<Decision> {
    let current_pace = current.weekly_pace(threshold, now);
    let target = most_urgent(
        accounts.iter().filter(|candidate| {
            candidate.name != current.name
                && candidate.within_stops(threshold)
                && candidate.five_hour_headroom(threshold) >= PACE_MIN_FIVE_HOUR_HEADROOM
        }),
        threshold,
        now,
    )?;
    let target_pace = target.weekly_pace(threshold, now);
    if target_pace < current_pace * PACE_SWITCH_RATIO || target_pace <= 0.0 {
        return None;
    }
    Some(Decision::SwitchTo {
        name: target.name.clone(),
        reason: format!(
            "Wochenkontingent von `{}` muss schneller verbraucht werden ({:.2}%/h bis zum Reset \
             statt {:.2}%/h bei `{}`, {})",
            target.name,
            target_pace,
            current_pace,
            current.name,
            current.describe(threshold)
        ),
    })
}

pub fn reactive_target<'a>(
    active: &str,
    accounts: &'a [Candidate],
    threshold: f64,
    pacing: Option<DateTime<Utc>>,
) -> Option<&'a Candidate> {
    let free = || {
        accounts
            .iter()
            .filter(move |candidate| candidate.name != active && candidate.within_stops(threshold))
    };
    rank(
        pacing,
        threshold,
        free().filter(|candidate| {
            candidate.five_hour_headroom(threshold) >= PACE_MIN_FIVE_HOUR_HEADROOM
        }),
    )
    .or_else(|| rank(pacing, threshold, free()))
}

fn rank<'a>(
    pacing: Option<DateTime<Utc>>,
    threshold: f64,
    candidates: impl Iterator<Item = &'a Candidate>,
) -> Option<&'a Candidate> {
    match pacing {
        Some(now) => most_urgent(candidates, threshold, now),
        None => best(candidates),
    }
}

fn most_urgent<'a>(
    candidates: impl Iterator<Item = &'a Candidate>,
    threshold: f64,
    now: DateTime<Utc>,
) -> Option<&'a Candidate> {
    candidates.max_by(|left, right| {
        left.weekly_pace(threshold, now)
            .total_cmp(&right.weekly_pace(threshold, now))
            .then_with(|| compare_utilization(&right.usage, &left.usage))
            .then_with(|| right.name.cmp(&left.name))
    })
}

/// Der freieste Account einer Auswahl - deterministisch auch bei Gleichstand.
fn best<'a>(candidates: impl Iterator<Item = &'a Candidate>) -> Option<&'a Candidate> {
    candidates.min_by(|left, right| {
        compare_utilization(&left.usage, &right.usage).then_with(|| left.name.cmp(&right.name))
    })
}

/// Weniger verbrauchtes Fuenf-Stunden-Fenster gewinnt; bei Gleichstand das freiere Wochenfenster.
/// `total_cmp` statt `partial_cmp`, damit die Sortierung auch bei einem NaN aus der API haelt.
fn compare_utilization(left: &Usage, right: &Usage) -> Ordering {
    left.five_hour
        .utilization
        .total_cmp(&right.five_hour.utilization)
        .then_with(|| {
            left.seven_day
                .utilization
                .total_cmp(&right.seven_day.utilization)
        })
}

/// Fragt die Auslastung zu einem Access-Token ab.
///
/// Der Token wandert ausschliesslich in den Authorization-Header: als Kommandozeilenargument
/// stuende er in der Prozessliste, und in einer Fehlermeldung stuende er dauerhaft im Journal.
/// Deshalb enthaelt auch kein Fehlertext dieser Funktion den Token.
#[derive(Debug)]
pub struct RateLimited {
    pub retry_after: Option<u64>,
}

impl std::fmt::Display for RateLimited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "API antwortete mit HTTP 429")
    }
}

impl std::error::Error for RateLimited {}

pub fn usage_url() -> String {
    std::env::var("CLAUDE_ACCOUNT_SWITCHER_USAGE_URL")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_USAGE_URL.to_owned())
}

fn parse_retry_after(value: &str) -> Option<u64> {
    value.trim().parse::<u64>().ok().or_else(|| {
        chrono::DateTime::parse_from_rfc2822(value)
            .ok()
            .map(|date| {
                date.timestamp()
                    .saturating_sub(Utc::now().timestamp())
                    .max(0) as u64
            })
    })
}

pub fn fetch(access_token: &str) -> Result<Usage> {
    let url = usage_url();

    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(REQUEST_TIMEOUT_SECONDS)))
            // Ein 401 ist eine Aussage ueber den Login, kein Transportfehler; er soll als
            // Statuscode ankommen und nicht als anonymer Request-Fehler.
            .http_status_as_error(false)
            .build(),
    );
    let mut response = agent
        .get(&url)
        .header("Authorization", &format!("Bearer {access_token}"))
        .header("Accept", "application/json")
        .call()
        .map_err(|error| anyhow::anyhow!("Auslastung konnte nicht abgefragt werden: {error}"))?;

    let status = response.status().as_u16();
    if status == 429 {
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(parse_retry_after);
        return Err(RateLimited { retry_after }.into());
    }
    let body = response
        .body_mut()
        .read_to_string()
        .context("Antwort der Auslastungs-API konnte nicht gelesen werden")?;
    if status != 200 {
        bail!("Auslastungs-API antwortete mit HTTP {status}");
    }
    parse(&body)
}

fn profile_url() -> String {
    std::env::var("CLAUDE_ACCOUNT_SWITCHER_PROFILE_URL")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_PROFILE_URL.to_owned())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveAccount {
    pub email: String,
    pub org_id: Option<String>,
    pub subscription: Option<Subscription>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subscription {
    pub active: bool,
    pub plan: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

pub fn fetch_live_account(access_token: &str) -> Result<LiveAccount> {
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(REQUEST_TIMEOUT_SECONDS)))
            .http_status_as_error(false)
            .build(),
    );
    let mut response = agent
        .get(&profile_url())
        .header("Authorization", &format!("Bearer {access_token}"))
        .header("Accept", "application/json")
        .call()
        .map_err(|error| anyhow::anyhow!("Kontodaten konnten nicht abgefragt werden: {error}"))?;
    let status = response.status().as_u16();
    if status == 429 {
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(parse_retry_after);
        return Err(RateLimited { retry_after }.into());
    }
    let body = response
        .body_mut()
        .read_to_string()
        .context("Antwort der Profil-API konnte nicht gelesen werden")?;
    if status != 200 {
        bail!("Profil-API antwortete mit HTTP {status}");
    }
    parse_live_account(&body)
}

pub fn parse_live_account(body: &str) -> Result<LiveAccount> {
    let value: Value =
        serde_json::from_str(body).context("Profil-API lieferte kein gueltiges JSON")?;
    let email = value
        .get("account")
        .and_then(|account| {
            account
                .get("email")
                .or_else(|| account.get("email_address"))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|email| !email.is_empty())
        .map(str::to_owned)
        .context("Profil-API lieferte keine E-Mail-Adresse")?;
    let org_id = value
        .get("organization")
        .and_then(|organization| organization.get("uuid"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|uuid| !uuid.is_empty())
        .map(str::to_owned);
    let organization = &value["organization"];
    let kind = organization["organization_type"].as_str();
    let status = organization["subscription_status"].as_str();
    let max = value["account"]["has_claude_max"].as_bool();
    let pro = value["account"]["has_claude_pro"].as_bool();
    let tier = organization["rate_limit_tier"].as_str();
    let paid_active = kind
        .and_then(|kind| kind.strip_prefix("claude_"))
        .filter(|plan| !plan.is_empty() && *plan != "free")
        .filter(|_| status == Some("active"));
    let plan = match kind {
        _ if max == Some(true) => Some("max"),
        _ if pro == Some(true) => Some("pro"),
        Some("claude_team") => Some("team"),
        Some("claude_enterprise") => Some("enterprise"),
        _ => paid_active,
    };
    let inactive = kind == Some("claude_free")
        || (max != Some(true)
            && pro != Some(true)
            && matches!(
                status,
                Some("expired" | "unpaid" | "past_due" | "incomplete_expired")
            ))
        || (!matches!(kind, Some("claude_team" | "claude_enterprise"))
            && paid_active.is_none()
            && max == Some(false)
            && pro == Some(false));
    let reason = Some(format!(
        "organization_type={}, subscription_status={}, rate_limit_tier={}, has_claude_max={}, has_claude_pro={}",
        kind.unwrap_or("-"),
        status.unwrap_or("-"),
        tier.unwrap_or("-"),
        max.map_or("-".to_owned(), |value| value.to_string()),
        pro.map_or("-".to_owned(), |value| value.to_string()),
    ));
    let subscription = if inactive {
        Some(Subscription {
            active: false,
            plan: None,
            reason,
        })
    } else if status == Some("canceled") && max != Some(true) && pro != Some(true) {
        None
    } else {
        plan.map(|plan| Subscription {
            active: true,
            plan: Some(plan.to_owned()),
            reason,
        })
    };
    Ok(LiveAccount {
        email,
        org_id,
        subscription,
    })
}

pub fn parse(body: &str) -> Result<Usage> {
    let value: Value =
        serde_json::from_str(body).context("Auslastungs-API lieferte kein gueltiges JSON")?;
    let five_hour = window(&value, "five_hour")?;
    let seven_day = window(&value, "seven_day")?;
    match (five_hour, seven_day) {
        (Some(five_hour), Some(seven_day)) => Ok(Usage {
            five_hour,
            seven_day,
        }),
        (None, Some(seven_day)) => Ok(Usage {
            five_hour: Bucket::unlimited(),
            seven_day,
        }),
        (_, None) => bail!("Auslastungs-API meldet kein Wochenfenster `seven_day`"),
    }
}

pub fn without_five_hour_only_for_active_paid_plans(
    usage: Usage,
    subscription: Option<&Subscription>,
) -> Result<Usage> {
    if !usage.five_hour.unlimited {
        return Ok(usage);
    }
    let plan = subscription
        .filter(|subscription| subscription.active)
        .and_then(|subscription| subscription.plan.as_deref());
    match plan {
        Some(plan) if plan != "free" => Ok(usage),
        _ => bail!(
            "Auslastungs-API meldet kein Fünf-Stunden-Fenster, und ein aktives bezahltes Abo ist \
             nicht bestätigt ({})",
            plan.unwrap_or("ungeprüft")
        ),
    }
}

fn window(value: &Value, field: &str) -> Result<Option<Bucket>> {
    match value.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(bucket) => self::bucket(bucket, field).map(Some),
    }
}

fn bucket(bucket: &Value, field: &str) -> Result<Bucket> {
    let utilization = bucket
        .get("utilization")
        .and_then(Value::as_f64)
        .with_context(|| format!("`{field}` enthaelt keine Auslastung"))?;
    if utilization < 0.0 {
        bail!("Auslastung von `{field}` darf nicht negativ sein");
    }
    let resets_at = match bucket.get("resets_at").and_then(Value::as_str) {
        Some(text) => Some(
            DateTime::parse_from_rfc3339(text)
                .with_context(|| format!("Reset-Zeitpunkt von `{field}` ist unlesbar"))?
                .with_timezone(&Utc),
        ),
        None => None,
    };
    Ok(Bucket::new(utilization, resets_at))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .expect("Zeitstempel")
            .with_timezone(&Utc)
    }

    fn usage(five: f64, seven: f64) -> Usage {
        usage_at(five, seven, "2026-08-03T20:00:00Z", "2026-08-09T02:00:00Z")
    }

    fn named(name: &str, usage: Usage) -> Candidate {
        Candidate {
            name: name.to_owned(),
            usage,
            stops: Stops::default(),
        }
    }

    #[test]
    fn manual_pin_holds_with_quota_or_unknown_usage() {
        let free = named("a", usage(10.0, 20.0));
        let spent = named("a", usage(100.0, 20.0));
        assert!(manual_pin_holds(Some(&free), 98.0));
        assert!(!manual_pin_holds(Some(&spent), 98.0));
        assert!(manual_pin_holds(None, 98.0));
    }

    #[test]
    fn account_with_real_quota_is_not_swapped_back_and_forth() {
        let accounts = [
            named("max", usage(99.0, 87.0)),
            named("pro", usage(0.0, 98.0)),
        ];
        assert!(matches!(
            pick_target("pro", &accounts, 98.0),
            Decision::Stay { .. }
        ));
        assert!(matches!(
            pick_target("max", &accounts, 98.0),
            Decision::Stay { .. }
        ));
        let exhausted = [
            named("max", usage(100.0, 87.0)),
            named("pro", usage(0.0, 98.0)),
        ];
        match pick_target("max", &exhausted, 98.0) {
            Decision::SwitchTo { name, .. } => assert_eq!(name, "pro"),
            other => panic!("unerwartet: {other:?}"),
        }
        assert!(matches!(
            pick_target("pro", &exhausted, 98.0),
            Decision::Stay { .. }
        ));
    }

    #[test]
    fn stale_targets_only_count_without_a_confirmed_free_target() {
        let active = named("active", usage(50.0, 100.0));
        let free = named("fresh", usage(20.0, 20.0));
        let full = named("fresh", usage(100.0, 100.0));
        let stale = named("stale", usage(5.0, 5.0));
        let names = |list: Vec<Candidate>| {
            list.into_iter()
                .map(|candidate| candidate.name)
                .collect::<Vec<_>>()
        };

        let with_free = vec![active.clone(), free];
        let kept = with_stale_targets("active", 98.0, with_free, vec![stale.clone()]);
        assert_eq!(names(kept), ["active", "fresh"]);

        let with_full = vec![active.clone(), full];
        let kept = with_stale_targets("active", 98.0, with_full, vec![stale.clone()]);
        assert_eq!(names(kept), ["active", "fresh", "stale"]);

        let kept = with_stale_targets("active", 98.0, vec![active], vec![stale]);
        assert_eq!(names(kept), ["active", "stale"]);
    }

    #[test]
    fn expired_windows_are_empty_and_have_no_reset() {
        let now = at("2026-08-05T00:00:00Z");
        let settled =
            usage_at(100.0, 65.0, "2026-08-04T00:00:00Z", "2026-08-09T02:00:00Z").settled(now);
        assert_eq!(settled.five_hour.utilization, 0.0);
        assert_eq!(settled.five_hour.resets_at, None);
        assert_eq!(settled.seven_day.utilization, 65.0);
        assert!(settled.seven_day.resets_at.is_some());
    }

    #[test]
    fn live_account_reads_email_and_organization() {
        let body = r#"{"account":{"email":" work@example.test ","uuid":"a"},"organization":{"uuid":"org-1","name":"x"},"application":{}}"#;
        assert_eq!(
            parse_live_account(body).expect("account"),
            LiveAccount {
                email: "work@example.test".to_owned(),
                org_id: Some("org-1".to_owned()),
                subscription: None,
            }
        );
        let without_org = parse_live_account(r#"{"account":{"email":"a@b.c"}}"#).expect("account");
        assert_eq!(without_org.org_id, None);
        assert!(parse_live_account(r#"{"account":{"email":""}}"#).is_err());
        assert!(parse_live_account(r#"{"organization":{"uuid":"org-1"}}"#).is_err());
    }

    #[test]
    fn subscription_requires_live_entitlement_and_distinguishes_cancellation() {
        for (kind, status, max, pro, expected) in [
            ("claude_free", "canceled", false, false, false),
            ("claude_max", "canceled", false, false, false),
            ("claude_max", "canceled", true, false, true),
            ("claude_max", "past_due", true, false, true),
            ("claude_pro", "active", false, true, true),
            ("claude_team", "active", false, false, true),
        ] {
            let account = parse_live_account(&serde_json::json!({
                "account":{"email":"test@example.test","has_claude_max":max,"has_claude_pro":pro},
                "organization":{"uuid":"org","organization_type":kind,"subscription_status":status}
            }).to_string()).expect("profile");
            assert_eq!(
                account.subscription.expect("entitlement").active,
                expected,
                "{kind} {status}"
            );
        }
        assert!(parse_live_account(r#"{"account":{"email":"test@example.test"},"organization":{"organization_type":"claude_max","subscription_status":"canceled"}}"#).expect("profile").subscription.is_none());
        assert!(
            parse_live_account(
                r#"{"account":{"email":"test@example.test","has_claude_max":"false"}}"#
            )
            .expect("profile")
            .subscription
            .is_none()
        );
    }

    fn usage_at(five: f64, seven: f64, five_reset: &str, seven_reset: &str) -> Usage {
        Usage {
            five_hour: Bucket::new(five, Some(at(five_reset))),
            seven_day: Bucket::new(seven, Some(at(seven_reset))),
        }
    }

    fn accounts(entries: &[(&str, Usage)]) -> Vec<Candidate> {
        entries
            .iter()
            .map(|(name, usage)| Candidate {
                name: (*name).to_owned(),
                usage: *usage,
                stops: Stops::default(),
            })
            .collect()
    }

    fn stops(five: Option<f64>, seven: Option<f64>, hard: bool) -> Stops {
        Stops {
            five_hour: five,
            seven_day: seven,
            hard,
        }
    }

    fn accounts_with_stops(entries: &[(&str, Usage, Stops)]) -> Vec<Candidate> {
        entries
            .iter()
            .map(|(name, usage, stops)| Candidate {
                name: (*name).to_owned(),
                usage: *usage,
                stops: *stops,
            })
            .collect()
    }

    fn weekly(five: f64, seven: f64, seven_reset: &str) -> Usage {
        usage_at(five, seven, "2026-08-03T20:00:00Z", seven_reset)
    }

    fn decide(active: &str, accounts: &[Candidate]) -> Decision {
        pick_target_with(active, accounts, 98.0, Some(at("2026-08-03T18:00:00Z")))
    }

    #[test]
    fn gleichmaessiges_tempo_loest_keinen_wechsel_aus() {
        let accounts = accounts(&[
            ("a", weekly(20.0, 42.0, "2026-08-08T01:00:00Z")),
            ("b", weekly(2.0, 0.0, "2026-08-10T18:00:00Z")),
        ]);
        assert!(matches!(decide("a", &accounts), Decision::Stay { .. }));
        assert!(matches!(decide("b", &accounts), Decision::Stay { .. }));
    }

    #[test]
    fn kurz_vor_dem_reset_wird_der_rest_verbraucht() {
        let decision = decide(
            "b",
            &accounts(&[
                ("a", weekly(0.0, 60.0, "2026-08-05T06:00:00Z")),
                ("b", weekly(20.0, 30.0, "2026-08-07T22:00:00Z")),
            ]),
        );
        assert!(
            matches!(&decision, Decision::SwitchTo { name, .. } if name == "a"),
            "{decision:?}"
        );
    }

    #[test]
    fn volles_fuenf_stunden_fenster_blockiert_den_vorzug() {
        let decision = decide(
            "b",
            &accounts(&[
                ("a", weekly(92.0, 60.0, "2026-08-05T06:00:00Z")),
                ("b", weekly(20.0, 30.0, "2026-08-07T22:00:00Z")),
            ]),
        );
        assert!(matches!(decision, Decision::Stay { .. }), "{decision:?}");
    }

    #[test]
    fn beim_vollen_limit_gewinnt_der_dringendste_wochenrest() {
        let decision = decide(
            "a",
            &accounts(&[
                ("a", weekly(99.0, 50.0, "2026-08-08T00:00:00Z")),
                ("b", weekly(5.0, 5.0, "2026-08-10T00:00:00Z")),
                ("c", weekly(40.0, 70.0, "2026-08-04T12:00:00Z")),
            ]),
        );
        assert!(
            matches!(&decision, Decision::SwitchTo { name, .. } if name == "c"),
            "{decision:?}"
        );
    }

    #[test]
    fn beim_vollen_limit_schlaegt_fuenf_stunden_luft_das_wochentempo() {
        let decision = decide(
            "a",
            &accounts(&[
                ("a", weekly(98.5, 50.0, "2026-08-08T00:00:00Z")),
                ("b", weekly(20.0, 10.0, "2026-08-10T00:00:00Z")),
                ("c", weekly(96.5, 70.0, "2026-08-04T12:00:00Z")),
            ]),
        );
        assert!(
            matches!(&decision, Decision::SwitchTo { name, .. } if name == "b"),
            "{decision:?}"
        );
    }

    #[test]
    fn aktiver_account_unter_der_schwelle_bleibt() {
        let accounts = accounts(&[("a", usage(19.0, 33.0)), ("b", usage(0.0, 0.0))]);
        let decision = pick_target("a", &accounts, 98.0);
        assert!(matches!(decision, Decision::Stay { .. }), "{decision:?}");
        assert!(decision.reason().contains("5h 19%"), "{decision:?}");
    }

    #[test]
    fn schwelle_ist_erreicht_nicht_erst_ueberschritten() {
        let accounts = accounts(&[("a", usage(98.0, 10.0)), ("b", usage(5.0, 5.0))]);
        assert_eq!(
            pick_target("a", &accounts, 98.0),
            Decision::SwitchTo {
                name: "b".to_owned(),
                reason: "`a` hat seine Grenze erreicht (5h 98%/98%, 7d 10%/98%); \
                         `b` ist frei (5h 5%/98%, 7d 5%/98%)"
                    .to_owned(),
            }
        );
    }

    #[test]
    fn knapp_unter_der_schwelle_bleibt_aktiv() {
        let accounts = accounts(&[("a", usage(97.9, 10.0)), ("b", usage(0.0, 0.0))]);
        assert!(matches!(
            pick_target("a", &accounts, 98.0),
            Decision::Stay { .. }
        ));
    }

    #[test]
    fn freiester_account_gewinnt() {
        let accounts = accounts(&[
            ("a", usage(100.0, 50.0)),
            ("b", usage(40.0, 10.0)),
            ("c", usage(5.0, 90.0)),
        ]);
        match pick_target("a", &accounts, 98.0) {
            Decision::SwitchTo { name, .. } => assert_eq!(name, "c"),
            other => panic!("unerwartet: {other:?}"),
        }
    }

    #[test]
    fn bei_gleichem_fuenfstundenfenster_entscheidet_die_woche() {
        let accounts = accounts(&[
            ("a", usage(100.0, 50.0)),
            ("b", usage(20.0, 80.0)),
            ("c", usage(20.0, 30.0)),
        ]);
        match pick_target("a", &accounts, 98.0) {
            Decision::SwitchTo { name, .. } => assert_eq!(name, "c"),
            other => panic!("unerwartet: {other:?}"),
        }
    }

    #[test]
    fn gleichstand_entscheidet_der_name_und_bleibt_stabil() {
        let accounts = accounts(&[
            ("aktiv", usage(100.0, 50.0)),
            ("zeta", usage(20.0, 30.0)),
            ("alpha", usage(20.0, 30.0)),
        ]);
        match pick_target("aktiv", &accounts, 98.0) {
            Decision::SwitchTo { name, .. } => assert_eq!(name, "alpha"),
            other => panic!("unerwartet: {other:?}"),
        }
    }

    #[test]
    fn volles_wochenfenster_schliesst_einen_sonst_freien_account_aus() {
        let accounts = accounts(&[
            ("a", usage(100.0, 10.0)),
            ("b", usage(1.0, 99.0)),
            ("c", usage(70.0, 70.0)),
        ]);
        match pick_target("a", &accounts, 98.0) {
            Decision::SwitchTo { name, .. } => assert_eq!(name, "c"),
            other => panic!("unerwartet: {other:?}"),
        }
    }

    #[test]
    fn ohne_freien_account_gewinnt_der_fruehere_reset() {
        let accounts = accounts(&[
            (
                "a",
                usage_at(100.0, 10.0, "2026-08-03T23:00:00Z", "2026-08-09T02:00:00Z"),
            ),
            (
                "b",
                usage_at(100.0, 10.0, "2026-08-03T20:00:00Z", "2026-08-09T02:00:00Z"),
            ),
        ]);
        match pick_target("a", &accounts, 98.0) {
            Decision::SwitchTo { name, .. } => assert_eq!(name, "b"),
            other => panic!("unerwartet: {other:?}"),
        }
    }

    #[test]
    fn ein_volles_wochenfenster_zaehlt_als_wartezeit_nicht_das_fuenfstundenfenster() {
        // `b` waere in einer Stunde wieder frei, wenn nur das kurze Fenster zaehlte - sein
        // Wochenlimit haelt ihn aber noch tagelang blockiert. `a` ist damit schneller wieder da.
        let accounts = accounts(&[
            (
                "a",
                usage_at(100.0, 10.0, "2026-08-03T22:00:00Z", "2026-08-09T02:00:00Z"),
            ),
            (
                "b",
                usage_at(100.0, 99.0, "2026-08-03T20:00:00Z", "2026-08-09T02:00:00Z"),
            ),
        ]);
        assert!(matches!(
            pick_target("a", &accounts, 98.0),
            Decision::Stay { .. }
        ));
    }

    #[test]
    fn aktiver_account_mit_fruehestem_reset_bleibt() {
        let accounts = accounts(&[
            (
                "a",
                usage_at(100.0, 10.0, "2026-08-03T19:00:00Z", "2026-08-09T02:00:00Z"),
            ),
            (
                "b",
                usage_at(100.0, 10.0, "2026-08-03T21:00:00Z", "2026-08-09T02:00:00Z"),
            ),
        ]);
        let decision = pick_target("a", &accounts, 98.0);
        assert!(matches!(decision, Decision::Stay { .. }), "{decision:?}");
        assert!(decision.reason().contains("als erster wieder frei"));
    }

    #[test]
    fn ohne_kandidaten_wird_nicht_gewechselt() {
        let accounts = accounts(&[("a", usage(100.0, 100.0))]);
        assert!(matches!(
            pick_target("a", &accounts, 98.0),
            Decision::Stay { .. }
        ));
        assert!(matches!(
            pick_target("a", &[], 98.0),
            Decision::NoCandidate { .. }
        ));
    }

    #[test]
    fn unbekannte_auslastung_des_aktiven_accounts_verhindert_den_wechsel() {
        let accounts = accounts(&[("b", usage(0.0, 0.0))]);
        let decision = pick_target("a", &accounts, 98.0);
        assert!(
            matches!(decision, Decision::NoCandidate { .. }),
            "{decision:?}"
        );
        assert!(decision.reason().contains("unbekannt"));
    }

    #[test]
    fn echte_antwort_wird_gelesen_und_zusatzfelder_stoeren_nicht() {
        let body = r#"{"five_hour":{"utilization":19.0,"resets_at":"2026-08-03T21:19:59.205733+00:00","limit_dollars":null},
                       "seven_day":{"utilization":33.0,"resets_at":"2026-08-09T02:59:59.205758+00:00","used_dollars":null},
                       "seven_day_opus":null,"iguana_necktie":null,
                       "limits":[{"kind":"session","percent":19,"severity":"normal","resets_at":"2026-08-03T21:19:59.205733+00:00","is_active":false}],
                       "extra_usage":{"is_enabled":false}}"#;
        let usage = parse(body).expect("Antwort");
        assert_eq!(usage.five_hour.utilization, 19.0);
        assert_eq!(usage.seven_day.utilization, 33.0);
        assert_eq!(
            usage.five_hour.resets_at,
            Some(at("2026-08-03T21:19:59.205733Z"))
        );
    }

    /// Echte Antwort eines Accounts, in dessen Fuenf-Stunden-Fenster nichts verbraucht wurde:
    /// `resets_at` ist dann `null`. Das ist kein Fehler, sondern der Normalfall bei 0 %.
    #[test]
    fn ein_ungenutztes_fenster_ohne_reset_zeitpunkt_ist_kein_fehler() {
        let body = r#"{"five_hour":{"utilization":0.0,"resets_at":null},
                       "seven_day":{"utilization":100.0,"resets_at":"2026-08-04T19:59:59.038985+00:00"}}"#;
        let usage = parse(body).expect("Antwort");
        assert_eq!(usage.five_hour.resets_at, None);
        assert!(!usage.is_free(98.0), "das Wochenlimit ist voll");
    }

    /// Ein blockierender Account ohne Reset-Zeitpunkt darf nicht als der schnellste gelten:
    /// unbekannt ist nicht dasselbe wie sofort.
    #[test]
    fn ohne_datierbaren_reset_gewinnt_ein_account_das_warten_nicht() {
        let unklar = Usage {
            five_hour: Bucket::new(100.0, None),
            seven_day: Bucket::new(10.0, None),
        };
        let accounts = accounts(&[
            (
                "aktiv",
                usage_at(100.0, 10.0, "2026-08-03T23:00:00Z", "2026-08-09T02:00:00Z"),
            ),
            ("unklar", unklar),
        ]);
        let decision = pick_target("aktiv", &accounts, 98.0);
        assert!(matches!(decision, Decision::Stay { .. }), "{decision:?}");
    }

    #[test]
    fn eine_eigene_grenze_verlaesst_den_account_frueher() {
        let accounts = accounts_with_stops(&[
            ("a", usage(85.0, 20.0), stops(Some(80.0), None, false)),
            ("b", usage(50.0, 20.0), Stops::default()),
        ]);
        let decision = pick_target("a", &accounts, 98.0);
        match &decision {
            Decision::SwitchTo { name, reason } => {
                assert_eq!(name, "b");
                assert!(reason.contains("5h 85%/80%"), "{reason}");
            }
            other => panic!("unerwartet: {other:?}"),
        }
    }

    #[test]
    fn eine_eigene_wochengrenze_wirkt_genauso() {
        let accounts = accounts_with_stops(&[
            ("a", usage(10.0, 55.0), stops(None, Some(50.0), false)),
            ("b", usage(60.0, 60.0), Stops::default()),
        ]);
        match pick_target("a", &accounts, 98.0) {
            Decision::SwitchTo { name, .. } => assert_eq!(name, "b"),
            other => panic!("unerwartet: {other:?}"),
        }
    }

    #[test]
    fn ein_account_unter_seiner_grenze_bleibt_stehen() {
        let accounts = accounts_with_stops(&[
            ("a", usage(79.0, 20.0), stops(Some(80.0), None, false)),
            ("b", usage(0.0, 0.0), Stops::default()),
        ]);
        assert!(matches!(
            pick_target("a", &accounts, 98.0),
            Decision::Stay { .. }
        ));
    }

    /// Eine eigene Grenze schuetzt einen Account auch davor, als *Ziel* gewaehlt zu werden -
    /// sonst waere die Reserve wertlos.
    #[test]
    fn ein_account_ueber_seiner_grenze_wird_nicht_als_ziel_gewaehlt() {
        let accounts = accounts_with_stops(&[
            ("a", usage(100.0, 20.0), Stops::default()),
            (
                "geschont",
                usage(60.0, 20.0),
                stops(Some(50.0), None, false),
            ),
            ("normal", usage(70.0, 20.0), Stops::default()),
        ]);
        match pick_target("a", &accounts, 98.0) {
            Decision::SwitchTo { name, .. } => assert_eq!(name, "normal"),
            other => panic!("unerwartet: {other:?}"),
        }
    }

    /// Wenn kein Account mehr unter seiner Grenze ist, darf eine weiche Reserve angebrochen
    /// werden - sonst wuerde eine enge Konfiguration jede Arbeit blockieren, obwohl noch
    /// Kontingent da ist. Der Vorgang wird als solcher benannt.
    #[test]
    fn ohne_freien_account_wird_eine_weiche_reserve_angebrochen() {
        let accounts = accounts_with_stops(&[
            ("a", usage(100.0, 20.0), Stops::default()),
            ("reserve", usage(60.0, 20.0), stops(Some(50.0), None, false)),
        ]);
        match pick_target("a", &accounts, 98.0) {
            Decision::SwitchTo { name, reason } => {
                assert_eq!(name, "reserve");
                assert!(reason.contains("Reserve"), "{reason}");
            }
            other => panic!("unerwartet: {other:?}"),
        }
    }

    /// Eine harte Grenze wird auch dann nicht angebrochen, wenn sonst nichts mehr frei ist -
    /// im selben Aufbau wuerde eine weiche sofort genutzt. Der Account wartet also lieber.
    #[test]
    fn eine_harte_grenze_wird_nie_angebrochen_eine_weiche_schon() {
        let aktiv = usage_at(100.0, 20.0, "2026-08-03T20:00:00Z", "2026-08-09T02:00:00Z");
        let ziel = usage_at(60.0, 20.0, "2026-08-03T23:00:00Z", "2026-08-09T02:00:00Z");

        let hart = accounts_with_stops(&[
            ("a", aktiv, Stops::default()),
            ("ziel", ziel, stops(Some(50.0), None, true)),
        ]);
        let decision = pick_target("a", &hart, 98.0);
        assert!(matches!(decision, Decision::Stay { .. }), "{decision:?}");

        let weich = accounts_with_stops(&[
            ("a", aktiv, Stops::default()),
            ("ziel", ziel, stops(Some(50.0), None, false)),
        ]);
        match pick_target("a", &weich, 98.0) {
            Decision::SwitchTo { name, reason } => {
                assert_eq!(name, "ziel");
                assert!(reason.contains("Reserve"), "{reason}");
            }
            other => panic!("unerwartet: {other:?}"),
        }
    }

    /// Der aktive Account behaelt seine eigene Reserve, solange kein anderer besser dasteht.
    #[test]
    fn ohne_besseres_ziel_bleibt_der_aktive_account_in_seiner_reserve() {
        let accounts = accounts_with_stops(&[
            ("a", usage(60.0, 20.0), stops(Some(50.0), None, false)),
            ("b", usage(90.0, 20.0), stops(Some(50.0), None, false)),
        ]);
        let decision = pick_target("a", &accounts, 98.0);
        assert!(matches!(decision, Decision::Stay { .. }), "{decision:?}");
        assert!(decision.reason().contains("Reserve"), "{decision:?}");
    }

    /// Eine harte Grenze verschiebt auch die Wartezeit: der Account ist erst wieder nutzbar,
    /// wenn sein eigenes Fenster zurueckgesetzt ist, nicht schon bei 98 Prozent.
    #[test]
    fn eine_harte_grenze_zaehlt_auch_fuer_die_wartezeit() {
        let accounts = accounts_with_stops(&[
            (
                "a",
                usage_at(100.0, 20.0, "2026-08-03T23:00:00Z", "2026-08-09T02:00:00Z"),
                Stops::default(),
            ),
            (
                "tabu",
                usage_at(60.0, 20.0, "2026-08-03T20:00:00Z", "2026-08-09T02:00:00Z"),
                stops(Some(50.0), None, true),
            ),
        ]);
        match pick_target("a", &accounts, 98.0) {
            Decision::SwitchTo { name, .. } => assert_eq!(name, "tabu"),
            other => panic!("unerwartet: {other:?}"),
        }
    }

    #[test]
    fn missing_weekly_window_or_broken_json_is_an_error() {
        assert!(
            parse(r#"{"five_hour":{"utilization":1.0,"resets_at":"2026-08-03T21:00:00Z"}}"#)
                .is_err()
        );
        assert!(parse(r#"{"five_hour":null,"seven_day":null}"#).is_err());
        assert!(
            parse(r#"{"five_hour":{"resets_at":null},"seven_day":{"utilization":1.0}}"#).is_err()
        );
        assert!(parse("kein json").is_err());
    }

    #[test]
    fn plan_without_five_hour_window_is_unlimited_there_and_eligible() {
        for body in [
            r#"{"seven_day":{"utilization":40.0,"resets_at":"2026-08-09T02:00:00Z"},"limits":[{"kind":"weekly_all","percent":40,"is_active":true}]}"#,
            r#"{"five_hour":null,"seven_day":{"utilization":40.0,"resets_at":"2026-08-09T02:00:00Z"},"seven_day_opus":null}"#,
        ] {
            let usage = parse(body).expect("ultra-shaped usage");
            assert!(usage.five_hour.unlimited);
            assert_eq!(usage.five_hour.utilization, 0.0);
            assert_eq!(usage.five_hour.resets_at, None);
            assert_eq!(usage.seven_day.utilization, 40.0);
            assert!(usage.is_free(98.0));
            let stored = serde_json::to_string(&usage).expect("serialize");
            let restored: Usage = serde_json::from_str(&stored).expect("deserialize");
            assert_eq!(restored, usage);
        }
        let full = parse(r#"{"five_hour":{"utilization":10.0,"resets_at":null},"seven_day":{"utilization":1.0,"resets_at":null}}"#).expect("usage");
        assert!(!full.five_hour.unlimited);
        assert!(
            !serde_json::to_string(&full)
                .expect("serialize")
                .contains("unlimited")
        );
        let blocked = Usage {
            five_hour: Bucket::unlimited(),
            seven_day: Bucket::new(99.0, Some(at("2026-08-09T02:00:00Z"))),
        };
        assert!(!blocked.is_free(98.0));
    }

    #[test]
    fn missing_five_hour_window_is_accepted_only_for_a_verified_paid_plan() {
        let unlimited = Usage {
            five_hour: Bucket::unlimited(),
            seven_day: Bucket::new(10.0, None),
        };
        let subscription = |active: bool, plan: Option<&str>| Subscription {
            active,
            plan: plan.map(str::to_owned),
            reason: None,
        };
        for plan in ["ultra", "max", "pro", "team", "enterprise"] {
            assert!(
                without_five_hour_only_for_active_paid_plans(
                    unlimited,
                    Some(&subscription(true, Some(plan)))
                )
                .is_ok(),
                "{plan}"
            );
        }
        assert!(
            without_five_hour_only_for_active_paid_plans(
                unlimited,
                Some(&subscription(true, Some("free")))
            )
            .is_err()
        );
        assert!(without_five_hour_only_for_active_paid_plans(unlimited, None).is_err());
        assert!(
            without_five_hour_only_for_active_paid_plans(
                unlimited,
                Some(&subscription(false, Some("max")))
            )
            .is_err()
        );
        assert!(
            without_five_hour_only_for_active_paid_plans(
                unlimited,
                Some(&subscription(true, None))
            )
            .is_err()
        );
        let windowed = Usage {
            five_hour: Bucket::new(50.0, None),
            seven_day: Bucket::new(10.0, None),
        };
        assert!(without_five_hour_only_for_active_paid_plans(windowed, None).is_ok());
    }

    #[test]
    fn active_paid_organization_wins_over_lagging_account_flags() {
        for (kind, plan) in [("claude_max", "max"), ("claude_pro", "pro")] {
            let account = parse_live_account(&serde_json::json!({
                "account":{"email":"test@example.test","has_claude_max":false,"has_claude_pro":false},
                "organization":{"uuid":"org","organization_type":kind,"subscription_status":"active","rate_limit_tier":"default_claude_max_5x"}
            }).to_string()).expect("profile");
            let subscription = account.subscription.expect("entitlement");
            assert!(subscription.active, "{kind}");
            assert_eq!(subscription.plan.as_deref(), Some(plan));
        }
    }

    #[test]
    fn unknown_active_paid_plan_is_not_reported_inactive() {
        let account = parse_live_account(&serde_json::json!({
            "account":{"email":"test@example.test","has_claude_max":false,"has_claude_pro":false},
            "organization":{"uuid":"org","organization_type":"claude_ultra","subscription_status":"active","rate_limit_tier":"default_claude_ultra"}
        }).to_string()).expect("profile");
        let subscription = account.subscription.expect("entitlement");
        assert!(subscription.active);
        assert_eq!(subscription.plan.as_deref(), Some("ultra"));
        assert!(
            subscription
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("organization_type=claude_ultra"))
        );
        let lapsed = parse_live_account(&serde_json::json!({
            "account":{"email":"test@example.test","has_claude_max":false,"has_claude_pro":false},
            "organization":{"uuid":"org","organization_type":"claude_ultra","subscription_status":"canceled"}
        }).to_string()).expect("profile");
        assert!(lapsed.subscription.is_none_or(|value| !value.active));
    }
}

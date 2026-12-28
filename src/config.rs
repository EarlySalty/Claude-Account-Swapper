//! Dauerhafte Einstellungen des Switchers.
//!
//! Die Datei ist die einzige Quelle fuer alles, was der Hintergrunddienst tun *darf*. Sie liegt
//! bewusst nicht in der systemd-Unit: der Dienst liest sie bei jeder Pruefung neu, damit eine
//! Aenderung im Menue sofort wirkt und niemand `systemctl` bedienen muss.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::usage::DEFAULT_SWITCH_THRESHOLD;

pub const DEFAULT_PING_PROMPT: &str = "Bist du da?";
/// Der Ping soll das Fenster eroeffnen, nicht Kontingent verbrauchen; das kleinste Modell reicht.
pub const DEFAULT_PING_MODEL: &str = "haiku";
pub const DEFAULT_PING_TIMEOUT_MINUTES: u64 = 5;

pub fn effective_reserve(configured: f64, limit: f64) -> f64 {
    configured.min(limit / 3.0).max(0.0)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Bei vollem Limit selbst auf einen freien Account wechseln.
    pub auto_switch: bool,
    /// Ab dieser Auslastung in Prozent gilt ein Fenster als verbraucht.
    pub threshold: f64,
    pub weekly_pacing: bool,
    pub usage_reserve: f64,
    pub switch_lead_seconds: u64,
    pub ping: Ping,
    pub limit_compact: LimitCompact,
}

/// Startet das Fuenf-Stunden-Fenster von selbst neu, sobald es zurueckgesetzt wurde.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ping {
    pub enabled: bool,
    pub prompt: String,
    pub model: String,
    pub timeout_minutes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LimitCompact {
    pub enabled: bool,
    pub force: bool,
    pub threshold: f64,
    pub resume_below: f64,
    pub compact_from: f64,
    pub compact_lead_minutes: u64,
    pub min_context_tokens: u64,
    pub cache_ttl_minutes: u64,
    pub idle_minutes: u64,
    pub max_compactions: usize,
    pub after_subagent: bool,
    pub idle_compact_minutes: u64,
    pub scope_sessions: Vec<String>,
    pub t3_url: String,
    /// Am Limit gescheiterte T3-Threads auf einer anderen Claude-Instanz weiterlaufen lassen.
    pub failover: bool,
    /// So lange nach dem Scheitern wird ein Thread noch automatisch weitergefuehrt.
    pub failover_window_minutes: u64,
}

impl Default for LimitCompact {
    fn default() -> Self {
        Self {
            enabled: false,
            force: false,
            threshold: 97.0,
            resume_below: 80.0,
            compact_from: 85.0,
            compact_lead_minutes: 30,
            min_context_tokens: 60_000,
            cache_ttl_minutes: 55,
            idle_minutes: 2,
            max_compactions: 8,
            after_subagent: false,
            idle_compact_minutes: 0,
            scope_sessions: Vec::new(),
            t3_url: "http://127.0.0.1:3773".to_owned(),
            failover: false,
            failover_window_minutes: 30,
        }
    }
}

impl LimitCompact {
    pub fn effective_resume_below(&self) -> f64 {
        self.resume_below.min(self.threshold)
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            auto_switch: false,
            threshold: DEFAULT_SWITCH_THRESHOLD,
            weekly_pacing: true,
            usage_reserve: 5.0,
            switch_lead_seconds: 60,
            ping: Ping::default(),
            limit_compact: LimitCompact::default(),
        }
    }
}

impl Default for Ping {
    fn default() -> Self {
        Self {
            enabled: false,
            prompt: DEFAULT_PING_PROMPT.to_owned(),
            model: DEFAULT_PING_MODEL.to_owned(),
            timeout_minutes: DEFAULT_PING_TIMEOUT_MINUTES,
        }
    }
}

impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        let config: Self =
            serde_json::from_str(text).context("Einstellungen sind kein gueltiges JSON")?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            (0.0..=100.0).contains(&self.threshold),
            "Schwelle muss zwischen 0 und 100 liegen"
        );
        anyhow::ensure!(
            !self.ping.prompt.trim().is_empty(),
            "Ping-Text darf nicht leer sein"
        );
        anyhow::ensure!(
            self.ping.timeout_minutes > 0,
            "Zeitlimit des Pings muss größer als 0 sein"
        );
        anyhow::ensure!(
            (0.0..50.0).contains(&self.usage_reserve),
            "Reserve muss zwischen 0 und unter 50 Prozentpunkten liegen"
        );
        anyhow::ensure!(
            self.switch_lead_seconds <= 3600,
            "Wechselvorlauf darf höchstens eine Stunde sein"
        );
        let limit = &self.limit_compact;
        anyhow::ensure!(
            limit.idle_compact_minutes < limit.cache_ttl_minutes,
            "Ruhezeit fürs Kompaktieren muss unter dem Cache-Fenster liegen"
        );
        anyhow::ensure!(
            limit.threshold > 0.0 && limit.threshold <= 100.0,
            "Limit-Schwelle muss über 0 und höchstens bei 100 liegen"
        );
        anyhow::ensure!(
            limit.resume_below > 0.0 && limit.resume_below <= 100.0,
            "Fortsetzen-Schwelle muss über 0 und höchstens bei 100 liegen"
        );
        anyhow::ensure!(
            limit.compact_from > 0.0 && limit.compact_from <= 100.0,
            "Kompaktieren-Schwelle muss über 0 und höchstens bei 100 liegen"
        );
        anyhow::ensure!(
            limit.failover_window_minutes > 0,
            "Zeitfenster des T3-Failovers muss größer als 0 sein"
        );
        anyhow::ensure!(
            limit.t3_url.starts_with("http://"),
            "T3-Adresse muss mit http:// beginnen"
        );
        Ok(())
    }

    /// Ein Zustandssatz fuers Log. Der Dienst schreibt ihn nur, wenn er sich geaendert hat -
    /// sonst stuende dieselbe Zeile jede Minute im Journal.
    pub fn describe(&self) -> String {
        format!(
            "Auto-Wechsel {} (Schwelle {:.0}%, Wochen-Pacing {}), Fenster-Ping {}{}{}{}",
            if self.auto_switch { "an" } else { "aus" },
            self.threshold,
            if self.weekly_pacing { "an" } else { "aus" },
            if self.ping.enabled { "an" } else { "aus" },
            self.describe_limit_compact(),
            if self.limit_compact.after_subagent {
                ", Kompaktieren nach Subagent an"
            } else {
                ""
            },
            match self.limit_compact.idle_compact_minutes {
                0 => String::new(),
                minutes => format!(", Kompaktieren nach {minutes} min Ruhe an"),
            }
        ) + if self.limit_compact.failover {
            ", T3-Failover an"
        } else {
            ""
        }
    }

    fn describe_limit_compact(&self) -> String {
        let limit = &self.limit_compact;
        match (limit.enabled, limit.force) {
            (false, _) => String::new(),
            (true, false) => format!(
                ", Limit-Pause ab {:.0}% (Kompaktieren ab {:.0}% oder {} min vor der Pause, \
                 ab {} Tokens)",
                limit.threshold,
                limit.compact_from.min(limit.threshold),
                limit.compact_lead_minutes,
                limit.min_context_tokens
            ),
            (true, true) => ", Limit-Pause erzwungen".to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fehlende_felder_fallen_auf_die_standardwerte_zurueck() {
        let config = Config::parse(r#"{"ping":{"enabled":true}}"#).expect("Einstellungen");
        assert!(config.ping.enabled);
        assert_eq!(config.ping.prompt, DEFAULT_PING_PROMPT);
        assert_eq!(config.ping.model, DEFAULT_PING_MODEL);
        assert!(!config.auto_switch);
        assert_eq!(config.threshold, DEFAULT_SWITCH_THRESHOLD);
    }

    #[test]
    fn eine_leere_datei_ist_die_standardkonfiguration() {
        assert_eq!(
            Config::parse("{}").expect("Einstellungen"),
            Config::default()
        );
    }

    /// Eine unsinnige Schwelle wuerde jeden Wechsel entweder verhindern oder erzwingen; sie
    /// darf nicht stillschweigend uebernommen werden.
    #[test]
    fn unsinnige_werte_sind_ein_fehler() {
        assert!(Config::parse(r#"{"threshold":150}"#).is_err());
        assert!(Config::parse(r#"{"ping":{"prompt":"  "}}"#).is_err());
        assert!(Config::parse(r#"{"ping":{"timeout_minutes":0}}"#).is_err());
        assert!(Config::parse("kein json").is_err());
        assert!(Config::parse(r#"{"usage_reserve":50}"#).is_err());
        assert!(Config::parse(r#"{"usage_reserve":-1}"#).is_err());
        assert!(Config::parse(r#"{"switch_lead_seconds":3601}"#).is_err());
        assert!(Config::parse(r#"{"usage_reserve":0,"switch_lead_seconds":0}"#).is_ok());
    }

    #[test]
    fn niedrige_schwellen_behalten_alle_einstellungen() {
        for threshold in [0.0, 8.0, 10.0, 11.0, 98.0] {
            let text = format!(r#"{{"auto_switch":true,"threshold":{threshold}}}"#);
            let config = Config::parse(&text).expect("Einstellungen");
            assert!(config.auto_switch);
            assert_eq!(config.threshold, threshold);
            assert!(effective_reserve(config.usage_reserve, threshold) * 2.0 <= threshold);
        }
        assert_eq!(effective_reserve(5.0, 98.0), 5.0);
        assert_eq!(effective_reserve(5.0, 9.0), 3.0);
        let paused = Config::parse(r#"{"limit_compact":{"enabled":true,"threshold":70}}"#)
            .expect("Einstellungen");
        assert!(paused.limit_compact.enabled);
        assert_eq!(paused.limit_compact.effective_resume_below(), 70.0);
        assert!(Config::parse(r#"{"limit_compact":{"cache_ttl_minutes":0}}"#).is_err());
        assert!(Config::parse(r#"{"limit_compact":{"threshold":0}}"#).is_err());
    }

    #[test]
    fn der_zustandssatz_nennt_beide_schalter() {
        let mut config = Config::default();
        assert_eq!(
            config.describe(),
            "Auto-Wechsel aus (Schwelle 98%, Wochen-Pacing an), Fenster-Ping aus"
        );
        config.auto_switch = true;
        config.ping.enabled = true;
        assert_eq!(
            config.describe(),
            "Auto-Wechsel an (Schwelle 98%, Wochen-Pacing an), Fenster-Ping an"
        );
    }
}

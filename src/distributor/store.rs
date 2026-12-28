use std::collections::HashMap;
use std::str::FromStr;
use std::time::Duration;

use anyhow::{Result, anyhow};
use chrono::{DateTime, Utc};
use postgres::{Client, Config, NoTls};

use super::measure::Sample;
use super::model::{Decision, Point, ReserveMode, Series, WindowKind};
use super::rules::Settings;

const MIGRATIONS: [(i32, &str); 1] =
    [(1, include_str!("../../migrations/distributor/001_init.sql"))];
const TIMEOUT_SECONDS: u64 = 5;

pub struct Store {
    config: Config,
    client: Option<Client>,
}

fn kind_of(text: &str) -> WindowKind {
    if text == WindowKind::Session.as_str() {
        WindowKind::Session
    } else {
        WindowKind::Weekly
    }
}

fn migrate(client: &mut Client) -> Result<(), postgres::Error> {
    let mut transaction = client.transaction()?;
    transaction.batch_execute(
        "SELECT pg_advisory_xact_lock(hashtext('verteiler.migrations'));
         CREATE SCHEMA IF NOT EXISTS verteiler;
         CREATE TABLE IF NOT EXISTS verteiler.migrations (
             version integer PRIMARY KEY, applied_at timestamptz NOT NULL DEFAULT now())",
    )?;
    for (version, sql) in MIGRATIONS {
        let applied = transaction.query_opt(
            "SELECT 1 FROM verteiler.migrations WHERE version = $1",
            &[&version],
        )?;
        if applied.is_none() {
            transaction.batch_execute(sql)?;
            transaction.execute(
                "INSERT INTO verteiler.migrations (version) VALUES ($1)",
                &[&version],
            )?;
        }
    }
    transaction.commit()
}

impl Store {
    pub fn new(url: &str) -> Result<Self> {
        let mut config =
            Config::from_str(url).map_err(|_| anyhow!("databaseUrl is not a Postgres URL"))?;
        config.connect_timeout(Duration::from_secs(TIMEOUT_SECONDS));
        config.options(&format!("-c statement_timeout={}", TIMEOUT_SECONDS * 1000));
        Ok(Self {
            config,
            client: None,
        })
    }

    fn run<T>(
        &mut self,
        work: impl FnOnce(&mut Client) -> Result<T, postgres::Error>,
    ) -> Result<T> {
        let mut client = match self.client.take() {
            Some(client) if !client.is_closed() => client,
            _ => {
                let mut client = self.config.connect(NoTls)?;
                migrate(&mut client)?;
                client
            }
        };
        let result = work(&mut client)?;
        self.client = Some(client);
        Ok(result)
    }

    pub fn settings(&mut self) -> Result<HashMap<String, Settings>> {
        self.run(|client| {
            let rows = client.query(
                "SELECT instance_id, approved, reserve_percent, reserve_mode, plan_eur,
                        max_parallel, seen_subscription FROM verteiler.accounts",
                &[],
            )?;
            Ok(rows
                .iter()
                .map(|row| {
                    let mode: String = row.get(3);
                    let settings = Settings {
                        approved: row.get(1),
                        reserve_percent: u8::try_from(row.get::<_, i16>(2)).unwrap_or(0),
                        reserve_mode: if mode == "hard" {
                            ReserveMode::Hard
                        } else {
                            ReserveMode::Soft
                        },
                        plan_eur: row
                            .get::<_, Option<i32>>(4)
                            .and_then(|eur| u32::try_from(eur).ok()),
                        max_parallel: row
                            .get::<_, Option<i32>>(5)
                            .and_then(|count| u32::try_from(count).ok()),
                        seen_subscription: row.get(6),
                    };
                    (row.get(0), settings)
                })
                .collect())
        })
    }

    pub fn save_settings(&mut self, instance_id: &str, settings: &Settings) -> Result<()> {
        let mode = match settings.reserve_mode {
            ReserveMode::Soft => "soft",
            ReserveMode::Hard => "hard",
        };
        let plan = settings.plan_eur.and_then(|eur| i32::try_from(eur).ok());
        let parallel = settings
            .max_parallel
            .and_then(|count| i32::try_from(count).ok());
        self.run(|client| {
            client.execute(
                "INSERT INTO verteiler.accounts (instance_id, approved, reserve_percent,
                     reserve_mode, plan_eur, max_parallel, seen_subscription, updated_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, now())
                 ON CONFLICT (instance_id) DO UPDATE SET approved = $2, reserve_percent = $3,
                     reserve_mode = $4, plan_eur = $5, max_parallel = $6,
                     seen_subscription = verteiler.accounts.seen_subscription OR $7,
                     updated_at = now()",
                &[
                    &instance_id,
                    &settings.approved,
                    &i16::from(settings.reserve_percent),
                    &mode,
                    &plan,
                    &parallel,
                    &settings.seen_subscription,
                ],
            )
        })?;
        Ok(())
    }

    pub fn mark_subscribed(&mut self, instance_id: &str) -> Result<()> {
        let defaults = Settings::default();
        self.run(|client| {
            client.execute(
                "INSERT INTO verteiler.accounts (instance_id, reserve_percent, reserve_mode,
                     seen_subscription, updated_at) VALUES ($1, $2, 'soft', true, now())
                 ON CONFLICT (instance_id) DO UPDATE SET seen_subscription = true",
                &[&instance_id, &i16::from(defaults.reserve_percent)],
            )
        })?;
        Ok(())
    }

    pub fn add_samples(&mut self, samples: &[Sample]) -> Result<()> {
        if samples.is_empty() {
            return Ok(());
        }
        self.run(|client| {
            let mut transaction = client.transaction()?;
            let insert = transaction.prepare(
                "INSERT INTO verteiler.samples (instance_id, pool_id, window_id, kind, at,
                     used_percent, resets_at, running) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
                 ON CONFLICT DO NOTHING",
            )?;
            for sample in samples {
                transaction.execute(
                    &insert,
                    &[
                        &sample.instance_id,
                        &sample.pool_id,
                        &sample.window_id,
                        &sample.kind.as_str(),
                        &sample.at,
                        &sample.used_percent,
                        &sample.resets_at,
                        &i32::try_from(sample.running).unwrap_or(i32::MAX),
                    ],
                )?;
            }
            transaction.commit()
        })
    }

    pub fn samples_since(&mut self, since: DateTime<Utc>) -> Result<Vec<Sample>> {
        self.run(|client| {
            let rows = client.query(
                "SELECT instance_id, pool_id, window_id, kind, at, used_percent, resets_at,
                        running FROM verteiler.samples WHERE at >= $1 ORDER BY at",
                &[&since],
            )?;
            Ok(rows
                .iter()
                .map(|row| Sample {
                    instance_id: row.get(0),
                    pool_id: row.get(1),
                    window_id: row.get(2),
                    kind: kind_of(row.get(3)),
                    at: row.get(4),
                    used_percent: row.get(5),
                    resets_at: row.get(6),
                    running: u32::try_from(row.get::<_, Option<i32>>(7).unwrap_or(0)).unwrap_or(0),
                })
                .collect())
        })
    }

    pub fn series(&mut self, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Series>> {
        self.run(|client| {
            let rows = client.query(
                "SELECT instance_id, pool_id, window_id, kind, at, used_percent, resets_at
                 FROM verteiler.samples WHERE at BETWEEN $1 AND $2
                 ORDER BY instance_id, pool_id, window_id, at",
                &[&from, &to],
            )?;
            let mut series: Vec<Series> = Vec::new();
            for row in &rows {
                let instance_id: String = row.get(0);
                let pool_id: String = row.get(1);
                let window_id: String = row.get(2);
                let point = Point {
                    at: row.get(4),
                    used_percent: row.get(5),
                    resets_at: row.get(6),
                };
                match series.last_mut() {
                    Some(last)
                        if last.instance_id == instance_id
                            && last.pool_id == pool_id
                            && last.window_id == window_id =>
                    {
                        last.points.push(point);
                    }
                    _ => series.push(Series {
                        instance_id,
                        pool_id,
                        window_id,
                        kind: kind_of(row.get(3)),
                        points: vec![point],
                    }),
                }
            }
            Ok(series)
        })
    }

    pub fn add_decision(&mut self, decision: &Decision) -> Result<()> {
        let body = serde_json::to_value(decision)?;
        self.run(|client| {
            client.execute(
                "INSERT INTO verteiler.decisions (id, at, body) VALUES ($1, $2, $3)
                 ON CONFLICT DO NOTHING",
                &[&decision.id, &decision.at, &body],
            )
        })?;
        Ok(())
    }

    pub fn latest_decisions(&mut self, limit: i64) -> Result<Vec<Decision>> {
        let rows = self.run(|client| {
            client.query(
                "SELECT body FROM verteiler.decisions ORDER BY at DESC LIMIT $1",
                &[&limit],
            )
        })?;
        let decisions: Vec<Decision> = rows
            .iter()
            .filter_map(|row| serde_json::from_value(row.get(0)).ok())
            .collect();
        let unreadable = rows.len() - decisions.len();
        if unreadable > 0 {
            eprintln!("{unreadable} stored decisions are not readable");
        }
        Ok(decisions)
    }
}

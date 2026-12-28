use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Duration, Utc};

use super::model::{Point, WindowKind};

const RESET_JITTER_MINUTES: i64 = 10;
const RESET_JUMP_MINUTES: i64 = 30;
const RESET_DROP_PERCENT: f64 = 10.0;
const MIN_SESSION_DELTA: f64 = 20.0;
const MIN_WINDOWS: usize = 3;
const MIN_AGENT_HOURS: f64 = 3.0;
const MAX_SAMPLE_GAP_MINUTES: i64 = 15;
pub const MAX_POINTS: usize = 500;

#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub instance_id: String,
    pub pool_id: String,
    pub window_id: String,
    pub kind: WindowKind,
    pub at: DateTime<Utc>,
    pub used_percent: f64,
    pub resets_at: Option<DateTime<Utc>>,
    pub running: u32,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Measured {
    pub window_cost: HashMap<(String, String), f64>,
    pub rate: HashMap<(String, String), f64>,
}

pub fn account_wide(window_id: &str) -> bool {
    !window_id.starts_with("seven_day_")
}

fn same_window(a: Option<DateTime<Utc>>, b: Option<DateTime<Utc>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => (a - b).abs() <= Duration::minutes(RESET_JITTER_MINUTES),
        (None, None) => true,
        _ => false,
    }
}

fn session_windows<'a>(samples: &[&'a Sample]) -> Vec<Vec<&'a Sample>> {
    let mut groups: Vec<Vec<&Sample>> = Vec::new();
    for sample in samples {
        let continues = groups.last().is_some_and(|group| {
            let first = group[0];
            let last = group[group.len() - 1];
            same_window(first.resets_at, sample.resets_at)
                && sample.used_percent >= last.used_percent - 1.0
        });
        match groups.last_mut() {
            Some(group) if continues => group.push(sample),
            _ => groups.push(vec![sample]),
        }
    }
    groups
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    if values.len() % 2 == 1 {
        values[middle]
    } else {
        (values[middle - 1] + values[middle]) / 2.0
    }
}

fn window_cost(session: &[&Sample], weekly: &[&Sample]) -> Option<f64> {
    let weekly: HashMap<DateTime<Utc>, &Sample> =
        weekly.iter().map(|sample| (sample.at, *sample)).collect();
    let costs: Vec<f64> = session_windows(session)
        .iter()
        .filter_map(|group| {
            let (first, last) = (group.first()?, group.last()?);
            let grown = last.used_percent - first.used_percent;
            let start = weekly.get(&first.at)?;
            let end = weekly.get(&last.at)?;
            let cost = end.used_percent - start.used_percent;
            (grown >= MIN_SESSION_DELTA
                && cost > 0.0
                && same_window(start.resets_at, end.resets_at))
            .then_some(cost * 100.0 / grown)
        })
        .collect();
    (costs.len() >= MIN_WINDOWS).then(|| median(costs))
}

fn agent_rate(session: &[&Sample]) -> Option<f64> {
    let mut hours = 0.0;
    let mut used = 0.0;
    for group in session_windows(session) {
        for pair in group.windows(2) {
            let span = pair[1].at - pair[0].at;
            if pair[0].running == 0 || span > Duration::minutes(MAX_SAMPLE_GAP_MINUTES) {
                continue;
            }
            hours += f64::from(pair[0].running) * span.num_seconds() as f64 / 3600.0;
            used += (pair[1].used_percent - pair[0].used_percent).max(0.0);
        }
    }
    (hours >= MIN_AGENT_HOURS && used > 0.0).then_some(used / hours)
}

pub fn measure<'a>(samples: impl IntoIterator<Item = &'a Sample>) -> Measured {
    let mut windows: BTreeMap<(&str, &str, &str), Vec<&Sample>> = BTreeMap::new();
    for sample in samples {
        windows
            .entry((&sample.instance_id, &sample.pool_id, &sample.window_id))
            .or_default()
            .push(sample);
    }
    for series in windows.values_mut() {
        series.sort_by_key(|sample| sample.at);
    }
    let mut measured = Measured::default();
    for ((instance, pool, window), session) in &windows {
        if session.first().map(|sample| sample.kind) != Some(WindowKind::Session) {
            continue;
        }
        let key = ((*instance).to_owned(), (*pool).to_owned());
        if let Some(rate) = agent_rate(session) {
            measured.rate.insert(key.clone(), rate);
        }
        let cost = windows
            .iter()
            .filter(|((i, p, w), series)| {
                i == instance
                    && p == pool
                    && w != window
                    && account_wide(w)
                    && series.first().map(|sample| sample.kind) == Some(WindowKind::Weekly)
            })
            .filter_map(|(_, long)| window_cost(session, long))
            .max_by(f64::total_cmp);
        if let Some(cost) = cost {
            measured.window_cost.insert(key, cost);
        }
    }
    measured
}

fn resets_between(before: &Point, after: &Point) -> bool {
    let jumped = match (before.resets_at, after.resets_at) {
        (Some(a), Some(b)) => (b - a).abs() > Duration::minutes(RESET_JUMP_MINUTES),
        _ => false,
    };
    jumped || after.used_percent < before.used_percent - RESET_DROP_PERCENT
}

pub fn thin(points: Vec<Point>, limit: usize) -> Vec<Point> {
    if points.len() <= limit {
        return points;
    }
    let mut keep = vec![0, points.len() - 1];
    for index in 1..points.len() {
        if resets_between(&points[index - 1], &points[index]) {
            keep.extend([index - 1, index]);
        }
    }
    keep.sort_unstable();
    keep.dedup();
    if keep.len() > limit {
        keep.drain(1..=keep.len() - limit);
    }
    let buckets = limit - keep.len();
    let mut peaks = Vec::with_capacity(buckets);
    for bucket in 0..buckets {
        let from = bucket * points.len() / buckets;
        let to = (bucket + 1) * points.len() / buckets;
        let peak =
            (from..to).max_by(|a, b| points[*a].used_percent.total_cmp(&points[*b].used_percent));
        peaks.extend(peak);
    }
    keep.extend(peaks);
    keep.sort_unstable();
    keep.dedup();
    keep.into_iter()
        .map(|index| points[index].clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(minutes: i64) -> DateTime<Utc> {
        DateTime::<Utc>::UNIX_EPOCH + Duration::days(20_000) + Duration::minutes(minutes)
    }

    fn sample(window: &str, kind: WindowKind, minutes: i64, used: f64, reset: i64) -> Sample {
        Sample {
            instance_id: "a".to_owned(),
            pool_id: "default".to_owned(),
            window_id: window.to_owned(),
            kind,
            at: at(minutes),
            used_percent: used,
            resets_at: Some(at(reset)),
            running: 2,
        }
    }

    fn windows(count: i64, costs: &[f64]) -> Vec<Sample> {
        let mut samples = Vec::new();
        let mut week = 0.0;
        for window in 0..count {
            let start = window * 400;
            let cost = costs[window as usize];
            for (step, share) in [(0, 0.0), (1, 0.5), (2, 1.0)] {
                let minutes = start + step * 10;
                samples.push(sample(
                    "s",
                    WindowKind::Session,
                    minutes,
                    share * 50.0,
                    start + 300,
                ));
                samples.push(sample(
                    "w",
                    WindowKind::Weekly,
                    minutes,
                    week + share * cost,
                    100_000,
                ));
            }
            week += cost;
        }
        samples
    }

    #[test]
    fn window_cost_is_the_median_after_three_measured_windows() {
        let two = measure(&windows(2, &[5.0, 6.0]));
        assert!(two.window_cost.is_empty());
        let three = measure(&windows(3, &[5.0, 6.0, 20.0]));
        assert_eq!(
            three.window_cost[&("a".to_owned(), "default".to_owned())],
            12.0
        );
    }

    #[test]
    fn window_cost_comes_from_the_shortest_long_window_whatever_its_name() {
        for longer in ["a-month", "z-month"] {
            let mut samples = windows(3, &[5.0, 6.0, 7.0]);
            let month: Vec<Sample> = samples
                .iter()
                .filter(|sample| sample.window_id == "w")
                .map(|sample| Sample {
                    window_id: longer.to_owned(),
                    used_percent: sample.used_percent / 4.0,
                    ..sample.clone()
                })
                .collect();
            samples.extend(month);
            assert_eq!(
                measure(&samples).window_cost[&("a".to_owned(), "default".to_owned())],
                12.0
            );
        }
    }

    #[test]
    fn agent_rate_needs_three_measured_agent_hours() {
        let series = |minutes: i64| {
            (0..=minutes / 10)
                .map(|step| {
                    sample(
                        "s",
                        WindowKind::Session,
                        step * 10,
                        step as f64 * 2.0,
                        100_000,
                    )
                })
                .collect::<Vec<_>>()
        };
        assert!(measure(&series(80)).rate.is_empty());
        let rate = measure(&series(90)).rate[&("a".to_owned(), "default".to_owned())];
        assert!((rate - 6.0).abs() < 1e-9, "{rate}");
    }

    #[test]
    fn thinning_keeps_the_maximum_and_both_sides_of_a_reset() {
        let points: Vec<Point> = (0..3000)
            .map(|index| Point {
                at: at(index),
                used_percent: match index {
                    1234 => 99.0,
                    2000.. => 1.0,
                    _ => 50.0 + (index % 7) as f64,
                },
                resets_at: Some(at(if index < 2000 { 2000 } else { 5000 })),
            })
            .collect();
        let thinned = thin(points, MAX_POINTS);
        assert!(thinned.len() <= MAX_POINTS);
        for wanted in [0, 1234, 1999, 2000, 2999] {
            assert!(
                thinned.iter().any(|point| point.at == at(wanted)),
                "{wanted}"
            );
        }
    }
}

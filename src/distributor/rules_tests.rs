use super::*;

fn now() -> DateTime<Utc> {
    DateTime::<Utc>::UNIX_EPOCH + Duration::days(20_000)
}

fn window(kind: WindowKind, used_percent: f64, resets_in_hours: i64) -> Window {
    Window {
        id: kind.as_str().to_owned(),
        kind,
        label: String::new(),
        model_scope: None,
        used_percent,
        resets_at: Some(now() + Duration::hours(resets_in_hours)),
    }
}

fn week(used: f64, hours: i64) -> Window {
    window(WindowKind::Weekly, used, hours)
}

fn five_hour(used: f64, hours: i64) -> Window {
    window(WindowKind::Session, used, hours)
}

fn assessed(windows: &[Window], settings: &Settings, age_minutes: i64) -> Assessment {
    let input = PoolInput {
        windows: windows.iter().collect(),
        usable: true,
        checked_at: Some(now() - Duration::minutes(age_minutes)),
        window_cost_percent: DEFAULT_WINDOW_COST_PERCENT,
    };
    assess(&input, settings, now())
}

fn soft() -> Settings {
    Settings::default()
}

fn hard() -> Settings {
    Settings {
        reserve_mode: ReserveMode::Hard,
        ..Settings::default()
    }
}

fn entry(name: &str, order: usize, windows: &[Window]) -> Entry {
    Entry {
        approved: true,
        offers_model: true,
        assessment: assessed(windows, &soft(), 0),
        eur: Some(20),
        reserve_percent: DEFAULT_RESERVE_PERCENT,
        running: 0,
        allowed: 2,
        list_order: order,
        instance_id: name.to_owned(),
        pool_id: "default".to_owned(),
    }
}

fn order(entries: &[Entry]) -> Vec<&str> {
    let ranks = ranks(entries, now());
    let mut ranked: Vec<(u32, &str)> = entries
        .iter()
        .zip(ranks)
        .filter_map(|(entry, rank)| Some((rank?, entry.instance_id.as_str())))
        .collect();
    ranked.sort_unstable();
    ranked.into_iter().map(|(_, name)| name).collect()
}

#[test]
fn phase_full_at_the_limit_and_when_unusable() {
    assert_eq!(assessed(&[week(98.0, 100)], &soft(), 0).phase, Phase::Full);
    let input = PoolInput {
        windows: Vec::new(),
        usable: false,
        checked_at: None,
        window_cost_percent: DEFAULT_WINDOW_COST_PERCENT,
    };
    assert_eq!(assess(&input, &soft(), now()).phase, Phase::Full);
}

#[test]
fn phase_stale_for_old_or_missing_values() {
    assert_eq!(
        assessed(&[week(10.0, 100)], &soft(), 31).phase,
        Phase::Stale
    );
    assert_eq!(assessed(&[], &soft(), 0).phase, Phase::Stale);
    assert_eq!(
        assessed(&[week(10.0, 100)], &soft(), 30).phase,
        Phase::Normal
    );
}

#[test]
fn phase_burn_starts_the_lead_before_the_weekly_reset() {
    assert_eq!(burn_lead(100.0 - 25.0, 15.0), Duration::hours(30));
    assert_eq!(assessed(&[week(25.0, 30)], &soft(), 0).phase, Phase::Burn);
    assert_eq!(assessed(&[week(25.0, 31)], &soft(), 0).phase, Phase::Normal);
}

#[test]
fn phase_reserved_at_the_soft_threshold() {
    assert_eq!(
        assessed(&[week(70.0, 100)], &soft(), 0).phase,
        Phase::Reserved
    );
    assert_eq!(
        assessed(&[week(69.0, 100)], &soft(), 0).phase,
        Phase::Normal
    );
}

#[test]
fn phase_normal_below_the_reserve() {
    let windows = [week(10.0, 100), five_hour(10.0, 3)];
    assert_eq!(assessed(&windows, &soft(), 0).phase, Phase::Normal);
}

#[test]
fn the_five_hour_reserve_is_released_in_its_last_hour() {
    let held = [week(10.0, 100), five_hour(80.0, 2)];
    assert_eq!(assessed(&held, &soft(), 0).phase, Phase::Reserved);
    let released = [week(10.0, 100), five_hour(80.0, 1)];
    assert_eq!(assessed(&released, &soft(), 0).phase, Phase::Normal);
}

#[test]
fn a_hard_reserve_is_never_passed_and_stale_values_block() {
    let blocked = assessed(&[week(70.0, 2)], &hard(), 0);
    assert_eq!(blocked.phase, Phase::Full);
    assert_eq!(blocked.blocked_until, Some(now() + Duration::hours(2)));
    assert_eq!(assessed(&[week(10.0, 100)], &hard(), 31).phase, Phase::Full);
}

#[test]
fn a_passed_reset_counts_as_unused() {
    assert_eq!(
        assessed(&[week(100.0, -1)], &soft(), 0).phase,
        Phase::Normal
    );
}

#[test]
fn burn_then_normal_then_reserved_then_stale() {
    let mut stale = entry("stale", 0, &[week(10.0, 100)]);
    stale.assessment = assessed(&[week(10.0, 100)], &soft(), 60);
    let entries = [
        stale,
        entry("reserved", 1, &[week(80.0, 100)]),
        entry("normal", 2, &[week(10.0, 100)]),
        entry("burn", 3, &[week(10.0, 20)]),
    ];
    assert_eq!(order(&entries), ["burn", "normal", "reserved", "stale"]);
}

#[test]
fn burn_and_reserved_take_the_earliest_weekly_reset() {
    let burning = [
        entry("later", 0, &[week(10.0, 30)]),
        entry("sooner", 1, &[week(10.0, 20)]),
    ];
    assert_eq!(order(&burning), ["sooner", "later"]);
    let reserved = [
        entry("later", 0, &[week(80.0, 100)]),
        entry("sooner", 1, &[week(80.0, 90)]),
    ];
    assert_eq!(order(&reserved), ["sooner", "later"]);
}

#[test]
fn normal_order_weighs_expiry_by_plan_size_and_load() {
    let small = entry("small", 0, &[week(10.0, 100)]);
    let mut large = entry("large", 1, &[week(10.0, 100)]);
    large.eur = Some(200);
    assert_eq!(order(&[small.clone(), large]), ["large", "small"]);
    let urgent = entry("urgent", 2, &[week(10.0, 40)]);
    assert_eq!(order(&[small, urgent]), ["urgent", "small"]);
    let mut loaded = entry("loaded", 0, &[week(10.0, 100)]);
    loaded.running = 1;
    let idle = entry("idle", 1, &[week(10.0, 100)]);
    assert_eq!(order(&[loaded, idle]), ["idle", "loaded"]);
}

#[test]
fn ties_follow_the_list_order() {
    let entries = [
        entry("a", 1, &[week(10.0, 100)]),
        entry("b", 0, &[week(10.0, 100)]),
    ];
    assert_eq!(order(&entries), ["b", "a"]);
}

#[test]
fn parallel_starts_by_plan_and_follows_measured_consumption() {
    assert_eq!(
        [Some(20), Some(100), Some(200), None].map(start_parallel),
        [2, 6, 12, 2]
    );
    let windows = [five_hour(40.0, 3)];
    let windows: Vec<&Window> = windows.iter().collect();
    let measured = parallel(&soft(), Some(100), &windows, Some(5.0), now());
    assert_eq!(
        (measured.allowed, measured.source),
        (4, ParallelSource::Measured)
    );
    let capped = parallel(&soft(), Some(20), &windows, Some(0.1), now());
    assert_eq!(capped.allowed, 4);
    let floor = parallel(&soft(), Some(20), &windows, Some(90.0), now());
    assert_eq!(floor.allowed, 1);
    let chosen = Settings {
        max_parallel: Some(30),
        ..soft()
    };
    let chosen = parallel(&chosen, Some(20), &windows, Some(90.0), now());
    assert_eq!((chosen.allowed, chosen.source), (30, ParallelSource::User));
}

#[test]
fn nothing_is_picked_when_no_account_is_free_and_the_next_reset_is_named() {
    let entries = [
        entry("later", 0, &[week(99.0, 50)]),
        entry("sooner", 1, &[week(99.0, 7)]),
    ];
    assert!(order(&entries).is_empty());
    assert_eq!(next_free(&entries), Some(now() + Duration::hours(7)));
    assert_eq!(reason(None), ReasonCode::NoneFree);
}

#[test]
fn no_reset_is_named_while_an_account_only_waits_for_a_running_agent() {
    let mut busy = entry("busy", 0, &[week(10.0, 50)]);
    busy.running = busy.allowed;
    let entries = [busy, entry("full", 1, &[week(99.0, 7)])];
    assert!(order(&entries).is_empty());
    assert_eq!(next_free(&entries), None);
}

#[test]
fn an_unused_five_hour_window_without_a_reset_counts_as_a_fresh_one() {
    let mut window = five_hour(0.0, 5);
    window.resets_at = None;
    let allowed = |window: &Window| parallel(&soft(), Some(200), &[window], Some(4.0), now());
    assert_eq!(allowed(&window).source, ParallelSource::Measured);
    assert_eq!(allowed(&window).allowed, 5);
    window.used_percent = 10.0;
    assert_eq!(allowed(&window).source, ParallelSource::Start);
}

#[test]
fn only_approved_accounts_are_used_and_subscriptions_are_approved_by_default() {
    let mut off = entry("off", 0, &[week(10.0, 100)]);
    off.approved = false;
    assert_eq!(off.excluded(), Some(Excluded::NotApproved));
    assert!(!Settings::default().approved());
    let subscribed = Settings {
        seen_subscription: true,
        ..soft()
    };
    assert!(subscribed.approved());
    let refused = Settings {
        approved: Some(false),
        ..subscribed
    };
    assert!(!refused.approved());
}

#[test]
fn a_stale_account_takes_at_most_one_agent() {
    let mut stale = entry("stale", 0, &[week(10.0, 100)]);
    stale.assessment = assessed(&[week(10.0, 100)], &soft(), 60);
    stale.allowed = 6;
    assert_eq!(stale.excluded(), None);
    stale.running = 1;
    assert_eq!(stale.excluded(), Some(Excluded::Busy));
}

#[test]
fn a_model_window_binds_only_its_model() {
    let mut scoped = week(99.0, 100);
    scoped.model_scope = Some("tiny".to_owned());
    let windows = [week(10.0, 100), scoped];
    assert_eq!(binding(&windows, Some("vendor-tiny-1")).len(), 2);
    assert_eq!(binding(&windows, Some("vendor-large-1")).len(), 1);
    assert_eq!(binding(&windows, None).len(), 1);
}

use super::*;
use crate::usage_report::{
    UsageAdditionalSeatProjection, UsageDecisionSummary, UsageProjection, UsageWindowReport,
};

const ACCOUNT: &str = "claude:a";
const DAY: i64 = 86_400;

fn at(value: &str) -> OffsetDateTime {
    OffsetDateTime::parse(value, &Rfc3339).unwrap()
}

/// A weekly window two days in at 20%: linear burn reaches 70% at reset,
/// so 30 points are projected free and 2/7 of them count.
fn weekly(seat_rates: &[(&str, f64)]) -> UsageWindowReport {
    window(
        "weekly_all",
        None,
        20.0,
        Some(UsageProjection {
            method: "linear",
            confidence: "low_conservative",
            assumptions: Vec::new(),
            elapsed_seconds: 2 * DAY,
            horizon_seconds: 5 * DAY,
            burn_rate_points_per_day: 10.0,
            projected_account_percent_at_reset: 70.0,
            projected_free_headroom_points: 30.0,
            seat_projection_status: "available",
            additional_seats: seat_rates
                .iter()
                .map(|(model, per_day)| UsageAdditionalSeatProjection {
                    model: (*model).to_owned(),
                    baseline_seats: 1,
                    burn_points_per_seat_per_day: *per_day,
                    additional_seat_equivalents: 0.0,
                })
                .collect(),
        }),
    )
}

fn window(
    kind: &str,
    scope: Option<&str>,
    percent: f64,
    projection: Option<UsageProjection>,
) -> UsageWindowReport {
    UsageWindowReport {
        window_kind: kind.to_owned(),
        window_scope: scope.map(str::to_owned),
        window_start: "2026-11-29T00:00:00Z".to_owned(),
        resets_at: if kind.contains("5h") {
            "2026-12-01T03:00:00Z".to_owned()
        } else {
            "2026-12-06T00:00:00Z".to_owned()
        },
        observed_at: "2026-12-01T00:00:00Z".to_owned(),
        account_percent: Some(percent),
        last_known_percent: percent,
        sample_age_seconds: Some(60),
        climb_points_per_hour: None,
        current: true,
        freshness: "fresh",
        stale: false,
        weight_source: "prior",
        residual: None,
        possibly_inflated: true,
        self_percent: None,
        children_percent: None,
        total_percent: None,
        cap_consumed_percent: None,
        free_headroom_points: None,
        account_lower_bound_percent: None,
        free_headroom_upper_bound_points: None,
        binding_for_scoped_seats: None,
        binding_for_other_seats: None,
        credit_tokens: 0,
        residual_lower_bound_percent: 0.0,
        residual_upper_bound_percent: 0.0,
        projection,
        seats: Vec::new(),
        models: Vec::new(),
    }
}

fn report(windows: Vec<UsageWindowReport>, missing: &[&str]) -> UsageReport {
    UsageReport {
        mode: "prior",
        decision: UsageDecisionSummary {
            status: "non_actionable",
            fresh_current_windows: 1,
            stale_current_windows: 0,
            missing_current_windows: missing.iter().map(|m| (*m).to_owned()).collect(),
            reasons: Vec::new(),
            refresh_guidance: Vec::new(),
        },
        residual: None,
        possibly_inflated: true,
        generated_at: "2026-12-01T00:00:00Z".to_owned(),
        target: None,
        accounts: vec![crate::usage_report::UsageAccountReport {
            account_key: ACCOUNT.to_owned(),
            label: None,
            provider: "claude".to_owned(),
            plan_tier: None,
            active: true,
            windows,
        }],
        warnings: Vec::new(),
    }
}

fn target(name: &str, rotation: &[&str], seats: u32) -> Target {
    Target {
        name: name.to_owned(),
        cwd: "/work".to_owned(),
        argv: vec![
            "run-round".to_owned(),
            "--model".to_owned(),
            "{model}".to_owned(),
        ],
        env: BTreeMap::new(),
        seats,
        serial: false,
        lanes: None,
        timeout_seconds: DEFAULT_TIMEOUT_SECONDS,
        rotations: BTreeMap::from([(
            "claude".to_owned(),
            rotation.iter().map(|m| (*m).to_owned()).collect(),
        )]),
        cursors: BTreeMap::new(),
        paused_reason: None,
        failures_since: None,
        created_at: String::new(),
    }
}

const NOW: &str = "2026-12-01T00:00:00Z";

#[test]
fn pace_is_cautious_free_over_hours_to_reset_and_buys_whole_seats() {
    // Free 30 pts × 2/7 observed = 8.571 cautious pts over 120 h = 0.0714
    // pts/h. An Opus seat burns 0.24 pts/day = 0.01 pts/h: 7 whole seats.
    let plan = plan(
        &report(vec![weekly(&[("claude-opus-5-5", 0.24)])], &[]),
        &[target("rounds", &["claude-opus-5-5"], 1)],
        &[],
        at(NOW),
    );
    let account = &plan.accounts[0];
    assert_eq!(account.status, "spending");
    let budget = &account.windows[0];
    assert!((budget.cautious_free_points - 30.0 * 2.0 / 7.0).abs() < 1e-9);
    assert!((budget.pace_points_per_hour - 30.0 * 2.0 / 7.0 / 120.0).abs() < 1e-9);
    assert_eq!(account.launches.len(), 7);
    assert!(account
        .launches
        .iter()
        .all(|l| l.model == "claude-opus-5-5"));
}

#[test]
fn serial_target_is_reserved_once_across_accounts_and_parallel_targets_use_the_rest() {
    let mut report = report(vec![weekly(&[("opus", 0.24)])], &[]);
    let mut second = report.accounts[0].clone();
    second.account_key = "claude:b".into();
    report.accounts.push(second);
    let serial = Target {
        serial: true,
        ..target("ledger", &["opus"], 1)
    };
    let targets = [serial, target("other", &["opus"], 1)];
    let result = plan(&report, &targets, &[], at(NOW));
    assert_eq!(result.accounts[0].launches.len(), 7);
    assert_eq!(
        result.accounts[0]
            .launches
            .iter()
            .filter(|l| l.target == "ledger")
            .count(),
        1
    );
    assert!(result.accounts[1]
        .launches
        .iter()
        .all(|l| l.target == "other"));

    let flight = InFlight {
        target: "ledger".into(),
        account_key: "claude:b".into(),
        model: "opus".into(),
        seats: 1,
    };
    let result = plan(&report, &targets, &[flight], at(NOW));
    assert!(result
        .accounts
        .iter()
        .flat_map(|a| &a.launches)
        .all(|l| l.target == "other"));
}

#[test]
fn running_launches_are_charged_first_and_seats_scale_the_cost() {
    let flights = (0..3)
        .map(|_| InFlight {
            target: "rounds".to_owned(),
            account_key: ACCOUNT.to_owned(),
            model: "claude-opus-5-5".to_owned(),
            seats: 1,
        })
        .collect::<Vec<_>>();
    let report = report(vec![weekly(&[("claude-opus-5-5", 0.24)])], &[]);
    let one_seat = plan(
        &report,
        &[target("rounds", &["claude-opus-5-5"], 1)],
        &flights,
        at(NOW),
    );
    assert_eq!(one_seat.accounts[0].in_flight, 3);
    assert_eq!(one_seat.accounts[0].launches.len(), 4);
    let two_seats = plan(
        &report,
        &[target("rounds", &["claude-opus-5-5"], 2)],
        &flights,
        at(NOW),
    );
    assert_eq!(two_seats.accounts[0].launches.len(), 2);
}

#[test]
fn rotation_advances_per_launch_and_returns_the_cursor() {
    let mut rounds = target("rounds", &["claude-sonnet-5-5", "claude-opus-5-5"], 1);
    rounds.cursors.insert("claude".to_owned(), 1);
    let plan = plan(
        &report(
            vec![weekly(&[
                ("claude-opus-5-5", 0.24),
                ("claude-sonnet-5-5", 0.24),
            ])],
            &[],
        ),
        &[rounds],
        &[],
        at(NOW),
    );
    let models = plan.accounts[0]
        .launches
        .iter()
        .map(|l| l.model.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        models,
        [
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-opus-5-5"
        ]
    );
    assert_eq!(plan.cursors["rounds"]["claude"], 0);
}

#[test]
fn a_launch_that_does_not_fit_waits_without_skipping_its_turn() {
    // Fable at 1.2 pts/day = 0.05 pts/h fits once (0.0714); the next Fable
    // would not, so the target stops rather than jumping to cheaper Opus.
    let plan = plan(
        &report(
            vec![weekly(&[
                ("claude-fable-5-2", 1.2),
                ("claude-opus-5-5", 0.24),
            ])],
            &[],
        ),
        &[target(
            "rounds",
            &["claude-fable-5-2", "claude-fable-5-2", "claude-opus-5-5"],
            1,
        )],
        &[],
        at(NOW),
    );
    let account = &plan.accounts[0];
    assert_eq!(account.launches.len(), 1);
    assert_eq!(plan.cursors["rounds"]["claude"], 1);
    assert!(account.notes.iter().any(|n| n.contains("does not fit")));
}

#[test]
fn an_unseen_model_is_priced_from_the_dearest_seen_one_by_fitted_ratio() {
    let plan = plan(
        &report(vec![weekly(&[("claude-opus-5-5", 0.24)])], &[]),
        &[target("rounds", &["claude-fable-5-2"], 1)],
        &[],
        at(NOW),
    );
    let account = &plan.accounts[0];
    let fable = account.windows[0].seat_points_per_hour["claude-fable-5-2"];
    assert!((fable - 0.01 * 0.648 / 0.167).abs() < 1e-9);
    assert_eq!(
        account.windows[0].priced_from["claude-fable-5-2"],
        "claude-opus-5-5"
    );
    // 0.0714 / 0.0388 = 1.84: one whole Fable seat.
    assert_eq!(account.launches.len(), 1);
}

#[test]
fn holds_without_a_weekly_meter_or_forecast_and_on_a_full_session_window() {
    let rounds = [target("rounds", &["claude-opus-5-5"], 1)];
    let none = plan(&report(Vec::new(), &[]), &rounds, &[], at(NOW));
    assert_eq!(none.accounts[0].status, "holding");
    assert!(none.accounts[0].reasons[0].contains("no current weekly_all meter"));

    let early = plan(
        &report(vec![window("weekly_all", None, 1.0, None)], &[]),
        &rounds,
        &[],
        at(NOW),
    );
    assert_eq!(early.accounts[0].status, "holding");
    assert!(early.accounts[0].reasons[0].contains("no forecast yet"));

    let busy = plan(
        &report(
            vec![
                weekly(&[("claude-opus-5-5", 0.24)]),
                window("session_5h", None, 85.0, None),
            ],
            &[],
        ),
        &rounds,
        &[],
        at(NOW),
    );
    assert_eq!(busy.accounts[0].status, "holding");
    assert!(busy.accounts[0].reasons[0].contains("session_5h at 85%"));
    assert!(busy.accounts[0].launches.is_empty());
}

#[test]
fn meters_the_provider_stopped_sending_are_noted_not_required() {
    let plan = plan(
        &report(
            vec![weekly(&[("claude-opus-5-5", 0.24)])],
            &[
                "claude:a:session_5h",
                "claude:a:weekly_scoped",
                "codex:b:codex_300",
            ],
        ),
        &[target("rounds", &["claude-opus-5-5"], 1)],
        &[],
        at(NOW),
    );
    let account = &plan.accounts[0];
    assert_eq!(account.status, "spending");
    assert_eq!(
        account.notes[..2],
        [
            "session_5h: not published this window; not required",
            "weekly_scoped: not published this window; not required"
        ]
    );
}

#[test]
fn a_stale_meter_allows_one_launch_to_refresh_it() {
    let mut stale = weekly(&[("claude-opus-5-5", 0.24)]);
    stale.stale = true;
    stale.sample_age_seconds = Some(3 * 3600);
    let probe = plan(
        &report(vec![stale], &[]),
        &[target("rounds", &["claude-opus-5-5"], 1)],
        &[],
        at(NOW),
    );
    let account = &probe.accounts[0];
    assert_eq!(account.launches.len(), 1);
    assert!(account
        .notes
        .iter()
        .any(|n| n.contains("weekly_all 180m old") && n.contains("at most one launch")));

    // While that launch runs, the next refill waits for it instead of
    // adding one launch a minute on a meter nobody refreshed.
    let mut stale = weekly(&[("claude-opus-5-5", 0.24)]);
    stale.stale = true;
    stale.sample_age_seconds = Some(3 * 3600);
    let waiting = plan(
        &report(vec![stale], &[]),
        &[target("rounds", &["claude-opus-5-5"], 1)],
        &[flight("rounds")],
        at(NOW),
    );
    assert!(waiting.accounts[0].launches.is_empty());
    assert!(waiting.accounts[0]
        .notes
        .iter()
        .any(|n| n.contains("waiting for a running launch to refresh it")));
}

fn flight(target: &str) -> InFlight {
    InFlight {
        target: target.to_owned(),
        account_key: ACCOUNT.to_owned(),
        model: "claude-opus-5-5".to_owned(),
        seats: 1,
    }
}

fn lanes(name: &str, lanes: u32) -> Target {
    Target {
        lanes: Some(lanes),
        ..target(name, &["claude-haiku-5-5"], 1)
    }
}

/// Set at 2026-11-30T12:00Z from 20%, due 2026-12-01T12:00Z: at NOW, half
/// way, the line calls for 60%.
fn burn_by() -> BurnBy {
    BurnBy {
        provider: "claude".to_owned(),
        account_key: ACCOUNT.to_owned(),
        burn_by: "2026-12-01T12:00:00Z".to_owned(),
        set_at: "2026-11-30T12:00:00Z".to_owned(),
        start_percent: 20.0,
        resets_at: "2026-12-06T00:00:00Z".to_owned(),
        session_hold_percent: SESSION_HOLD_PERCENT,
    }
}

#[test]
fn lanes_cap_running_launches_and_refill_as_they_end() {
    // Cheap enough that the pace would buy 7 launches.
    let report = report(vec![weekly(&[("claude-haiku-5-5", 0.24)])], &[]);
    let three = [lanes("judge", 3)];
    let haiku_flight = || InFlight {
        model: "claude-haiku-5-5".to_owned(),
        ..flight("judge")
    };
    assert_eq!(
        plan(&report, &three, &[], at(NOW)).accounts[0]
            .launches
            .len(),
        3
    );
    let one_free = plan(&report, &three, &[haiku_flight(), haiku_flight()], at(NOW));
    assert_eq!(one_free.accounts[0].launches.len(), 1);
    let full = plan(
        &report,
        &three,
        &[haiku_flight(), haiku_flight(), haiku_flight()],
        at(NOW),
    );
    assert!(full.accounts[0].launches.is_empty());
    assert!(full.accounts[0]
        .notes
        .iter()
        .any(|n| n == "judge: all 3 lane(s) busy"));
}

#[test]
fn burn_by_behind_the_line_fills_every_lane_without_a_forecast_or_prices() {
    // No forecast and no seat rate: the forecast pace would hold.
    let report = report(vec![window("weekly_all", None, 20.0, None)], &[]);
    let plan = plan_with_burn_bys(&report, &[lanes("judge", 4)], &[], &[burn_by()], at(NOW));
    let account = &plan.accounts[0];
    assert_eq!(account.status, "spending");
    assert_eq!(account.launches.len(), 4);
    assert!(account.launches.iter().all(|l| l.points_per_hour == 0.0));
    let status = account.burn_by.as_ref().unwrap();
    assert!((status.schedule_percent - 60.0).abs() < 1e-9);
    assert!((status.hours_left - 12.0).abs() < 1e-9);
    assert!(!status.ahead);

    // A target with no lanes set runs up to MAX_LAUNCHES_PER_TICK.
    let unlimited = plan_with_burn_bys(
        &report,
        &[target("judge", &["claude-haiku-5-5"], 1)],
        &[],
        &[burn_by()],
        at(NOW),
    );
    assert_eq!(unlimited.accounts[0].launches.len(), MAX_LAUNCHES_PER_TICK);
}

#[test]
fn burn_by_at_or_above_the_line_starts_nothing() {
    let report = report(vec![window("weekly_all", None, 61.0, None)], &[]);
    let plan = plan_with_burn_bys(&report, &[lanes("judge", 4)], &[], &[burn_by()], at(NOW));
    let account = &plan.accounts[0];
    assert!(account.launches.is_empty());
    assert_eq!(account.status, "idle");
    assert!(account.burn_by.as_ref().unwrap().ahead);
    assert!(account.notes.iter().any(|n| n.contains("starting nothing")));
}

fn climbing(percent: f64, climb: f64) -> UsageWindowReport {
    UsageWindowReport {
        climb_points_per_hour: Some(climb),
        ..window("weekly_all", None, percent, None)
    }
}

#[test]
fn burn_by_reserves_the_climb_of_running_launches_before_starting_more() {
    // The line rises 40 points over 24 h: 60% at NOW, 60.83% in 30 min.
    let judge = [lanes("judge", 8)];
    let running = || {
        (0..4)
            .map(|_| InFlight {
                model: "claude-haiku-5-5".to_owned(),
                ..flight("judge")
            })
            .collect::<Vec<_>>()
    };
    // 50% climbing 12 pts/h reaches 56% in 30 min: 4.83 points of room at
    // 1.5 points per launch (the climb's share of each of 4 running) holds 3.
    let slow = report(vec![climbing(50.0, 12.0)], &[]);
    let plan = plan_with_burn_bys(&slow, &judge, &running(), &[burn_by()], at(NOW));
    let account = &plan.accounts[0];
    let status = account.burn_by.as_ref().unwrap();
    assert!(!status.ahead);
    assert!((status.projected_percent.unwrap() - 56.0).abs() < 1e-9);
    assert_eq!(status.room_for_launches, Some(3));
    assert_eq!(account.launches.len(), 3);
    assert!(account
        .notes
        .iter()
        .any(|n| n.contains("room under the line for 3 more")));

    // Climbing 20 pts/h it reaches 60%, under the line, but one more launch
    // (2.5 points) does not fit the 0.83 points left.
    let fast = report(vec![climbing(50.0, 20.0)], &[]);
    let plan = plan_with_burn_bys(&fast, &judge, &running(), &[burn_by()], at(NOW));
    let account = &plan.accounts[0];
    assert!(!account.burn_by.as_ref().unwrap().ahead);
    assert!(account.launches.is_empty());

    // Nothing running: no price per launch, so the free lanes fill.
    let plan = plan_with_burn_bys(&fast, &judge, &[], &[burn_by()], at(NOW));
    assert_eq!(plan.accounts[0].launches.len(), MAX_LAUNCHES_PER_TICK);
}

#[test]
fn burn_by_ignores_the_climb_of_a_stale_meter_and_probes_it() {
    // The last readings climbed fast, but the meter is now stale: its climb
    // must not hold the account ahead; one launch refreshes the meter.
    let mut stale = climbing(55.0, 20.0);
    stale.stale = true;
    stale.sample_age_seconds = Some(3600);
    let report = report(vec![stale], &[]);
    let plan = plan_with_burn_bys(&report, &[lanes("judge", 4)], &[], &[burn_by()], at(NOW));
    let account = &plan.accounts[0];
    let status = account.burn_by.as_ref().unwrap();
    assert!(!status.ahead);
    assert_eq!(status.projected_percent, None);
    assert_eq!(account.launches.len(), 1);
}

#[test]
fn burn_by_starts_nothing_when_the_climb_reaches_the_line_ahead() {
    // Under the line at NOW (55% < 60%), but at 20 pts/h it reaches 65% in
    // 30 min, past the 60.83% the line calls for then.
    let report = report(vec![climbing(55.0, 20.0)], &[]);
    let plan = plan_with_burn_bys(&report, &[lanes("judge", 4)], &[], &[burn_by()], at(NOW));
    let account = &plan.accounts[0];
    assert!(account.launches.is_empty());
    assert!(account.burn_by.as_ref().unwrap().ahead);
    assert!(account
        .notes
        .iter()
        .any(|n| n.contains("climbing 20.0 pts/h") && n.contains("starting nothing")));
}

#[test]
fn burn_by_holds_at_its_own_session_ceiling() {
    let windows = || {
        vec![
            window("weekly_all", None, 20.0, None),
            window("session_5h", None, 85.0, None),
        ]
    };
    let held = plan_with_burn_bys(
        &report(windows(), &[]),
        &[lanes("judge", 2)],
        &[],
        &[burn_by()],
        at(NOW),
    );
    assert_eq!(held.accounts[0].status, "holding");
    assert!(held.accounts[0].reasons[0].contains("holds at 80%"));
    let raised = BurnBy {
        session_hold_percent: 95.0,
        ..burn_by()
    };
    let spending = plan_with_burn_bys(
        &report(windows(), &[]),
        &[lanes("judge", 2)],
        &[],
        &[raised],
        at(NOW),
    );
    assert_eq!(spending.accounts[0].launches.len(), 2);
}

#[test]
fn burn_by_probes_a_stale_meter_once_then_fans_out_when_it_refreshes() {
    let mut stale = window("weekly_all", None, 20.0, None);
    stale.stale = true;
    stale.sample_age_seconds = Some(3600);
    let targets = [lanes("judge", 6)];
    let probe = plan_with_burn_bys(
        &report(vec![stale.clone()], &[]),
        &targets,
        &[],
        &[burn_by()],
        at(NOW),
    );
    assert_eq!(probe.accounts[0].launches.len(), 1);
    let waiting = plan_with_burn_bys(
        &report(vec![stale], &[]),
        &targets,
        &[flight("judge")],
        &[burn_by()],
        at(NOW),
    );
    assert!(waiting.accounts[0].launches.is_empty());
    // The probe's run refreshed the meter: the next minute fills the rest.
    let refreshed = plan_with_burn_bys(
        &report(vec![window("weekly_all", None, 21.0, None)], &[]),
        &targets,
        &[flight("judge")],
        &[burn_by()],
        at(NOW),
    );
    assert_eq!(refreshed.accounts[0].launches.len(), 5);
}

#[test]
fn burn_by_expires_at_its_deadline_or_a_reset() {
    let live = report(vec![window("weekly_all", None, 40.0, None)], &[]);
    assert_eq!(burn_by_expiry(&burn_by(), &live, at(NOW)), None);
    assert!(
        burn_by_expiry(&burn_by(), &live, at("2026-12-01T12:00:00Z"))
            .unwrap()
            .contains("passed")
    );
    let mut rolled = window("weekly_all", None, 2.0, None);
    rolled.resets_at = "2026-12-08T12:00:00Z".to_owned();
    assert!(
        burn_by_expiry(&burn_by(), &report(vec![rolled], &[]), at(NOW))
            .unwrap()
            .contains("reset")
    );
    // Codex reports the same window's due time a second apart (#2805).
    let mut jittered = window("weekly_all", None, 40.0, None);
    jittered.resets_at = "2026-12-06T00:00:01.000000000Z".to_owned();
    assert_eq!(
        burn_by_expiry(&burn_by(), &report(vec![jittered], &[]), at(NOW)),
        None
    );
    let mut moved = window("weekly_all", None, 40.0, None);
    moved.resets_at = "2026-12-06T00:05:01Z".to_owned();
    assert!(
        burn_by_expiry(&burn_by(), &report(vec![moved], &[]), at(NOW))
            .unwrap()
            .contains("reset")
    );
    let fell = report(vec![window("weekly_all", None, 3.0, None)], &[]);
    assert!(burn_by_expiry(&burn_by(), &fell, at(NOW))
        .unwrap()
        .contains("fell from 20% to 3%"));
    let mut other = burn_by();
    other.account_key = "claude:b".to_owned();
    assert!(burn_by_expiry(&other, &live, at(NOW))
        .unwrap()
        .contains("gone"));
}

#[test]
fn the_last_day_before_reset_ramps_to_all_of_the_forecast() {
    // A fresh week 6.5 days in, 12 h before its reset: 13/14 observed.
    let mut late = weekly(&[("claude-opus-5-5", 0.24)]);
    late.resets_at = "2026-12-01T12:00:00Z".to_owned();
    let projection = late.projection.as_mut().unwrap();
    projection.elapsed_seconds = 13 * DAY / 2;
    projection.horizon_seconds = DAY / 2;
    let plan = plan(
        &report(vec![late], &[]),
        &[target("rounds", &["claude-opus-5-5"], 1)],
        &[],
        at(NOW),
    );
    let budget = &plan.accounts[0].windows[0];
    // Half way through the ramp: half of the 1/14 gap is closed.
    let expected = 13.0 / 14.0 + (1.0 / 14.0) * 0.5;
    assert!((budget.week_fraction_observed - expected).abs() < 1e-9);
    assert!((budget.cautious_free_points - 30.0 * expected).abs() < 1e-9);
    assert!(plan.accounts[0]
        .notes
        .iter()
        .any(|n| n.contains("final 24 h before reset; counting 96%")));
}

#[test]
fn a_scoped_window_charges_only_its_models() {
    let mut scoped = weekly(&[("claude-fable-5-2", 1.2)]);
    scoped.window_kind = "weekly_scoped".to_owned();
    scoped.window_scope = Some("Fable".to_owned());
    if let Some(projection) = scoped.projection.as_mut() {
        // Nearly spent: room for no Fable seat.
        projection.projected_account_percent_at_reset = 99.9;
    }
    let plan = plan(
        &report(vec![weekly(&[("claude-opus-5-5", 0.24)]), scoped], &[]),
        &[
            target("fable", &["claude-fable-5-2"], 1),
            target("opus", &["claude-opus-5-5"], 1),
        ],
        &[],
        at(NOW),
    );
    let launches = &plan.accounts[0].launches;
    assert!(launches.iter().all(|l| l.target == "opus"));
    assert_eq!(launches.len(), 7);
}

#[test]
fn a_scoped_window_that_cannot_price_its_model_holds_the_launch() {
    // The Fable window applies but has no seat to price from; the overall
    // window could scale Fable from Opus. Without a price in every window
    // that charges it, Fable does not launch.
    let mut scoped = weekly(&[]);
    scoped.window_kind = "weekly_scoped".to_owned();
    scoped.window_scope = Some("Fable".to_owned());
    let plan = plan(
        &report(vec![weekly(&[("claude-opus-5-5", 0.24)]), scoped], &[]),
        &[target("fable", &["claude-fable-5-2"], 1)],
        &[],
        at(NOW),
    );
    let account = &plan.accounts[0];
    assert!(account.launches.is_empty());
    assert!(account
        .notes
        .iter()
        .any(|n| n.contains("no seat rate for claude-fable-5-2")));
}

const SONNET: &str = "claude-sonnet-5-5";
const FABLE: &str = "claude-fable-5-2";

/// Both meters, both models at 0.01 pts/h a seat: the pace fits 7 seats.
fn sonnet_and_fable_meters() -> (UsageWindowReport, UsageWindowReport) {
    let mut fable = weekly(&[(FABLE, 0.24)]);
    fable.window_kind = "weekly_scoped".to_owned();
    fable.window_scope = Some("Fable".to_owned());
    (weekly(&[(SONNET, 0.24), (FABLE, 0.24)]), fable)
}

fn aged(mut window: UsageWindowReport) -> UsageWindowReport {
    window.stale = true;
    window.sample_age_seconds = Some(1811 * 60);
    window
}

fn flight_on(model: &str) -> InFlight {
    InFlight {
        model: model.to_owned(),
        ..flight("rounds")
    }
}

/// One plan of target `rounds`: the account, and its launches by model.
fn plan_rounds(
    windows: Vec<UsageWindowReport>,
    rotation: &[&str],
    flights: &[InFlight],
) -> (AccountPlan, usize, usize) {
    let plan = plan(
        &report(windows, &[]),
        &[target("rounds", rotation, 1)],
        flights,
        at(NOW),
    );
    let account = plan.accounts[0].clone();
    let count = |model: &str| account.launches.iter().filter(|l| l.model == model).count();
    let (sonnet, fable) = (count(SONNET), count(FABLE));
    (account, sonnet, fable)
}

fn has_note(account: &AccountPlan, parts: &[&str]) -> bool {
    account
        .notes
        .iter()
        .any(|note| parts.iter().all(|part| note.contains(part)))
}

#[test]
fn a_stale_scoped_meter_leaves_other_models_alone() {
    // sm#2827: Sonnet never refreshes the Fable meter, so that meter going
    // stale must not limit a Sonnet-only target.
    let (all, fable) = sonnet_and_fable_meters();
    let windows = vec![all, aged(fable)];
    let (account, sonnet, _) = plan_rounds(windows.clone(), &[SONNET], &[]);
    assert_eq!(sonnet, 7);
    assert!(!has_note(&account, &["stale meter"]), "{:?}", account.notes);
    let (account, sonnet, _) = plan_rounds(windows, &[SONNET], &[flight_on(SONNET)]);
    assert_eq!(sonnet, 6);
    assert!(!has_note(&account, &["stale meter"]), "{:?}", account.notes);
}

#[test]
fn a_stale_scoped_meter_allows_its_own_models_one_launch() {
    let (all, fable) = sonnet_and_fable_meters();
    let windows = vec![all, aged(fable)];
    let (account, _, fable) = plan_rounds(windows.clone(), &[FABLE], &[]);
    assert_eq!(fable, 1);
    assert!(has_note(
        &account,
        &[
            "weekly_scoped (Fable) 1811m old",
            "at most one launch",
            FABLE
        ]
    ));
    // A running Fable launch will refresh the meter: wait for it.
    let (account, _, fable) = plan_rounds(windows.clone(), &[FABLE], &[flight_on(FABLE)]);
    assert_eq!(fable, 0);
    assert!(has_note(
        &account,
        &["weekly_scoped (Fable) 1811m old", "waiting", FABLE]
    ));
    // A running Sonnet launch will not, so Fable still gets its one.
    let (_, _, fable) = plan_rounds(windows, &[FABLE], &[flight_on(SONNET)]);
    assert_eq!(fable, 1);
}

#[test]
fn a_stale_scoped_meter_holds_only_its_models_in_a_mixed_rotation() {
    let (all, fable) = sonnet_and_fable_meters();
    let windows = vec![all, aged(fable)];
    let (account, sonnet, fable) = plan_rounds(windows.clone(), &[SONNET, FABLE], &[]);
    assert_eq!((sonnet, fable), (6, 1));
    assert!(has_note(&account, &["at most one launch", FABLE]));
    assert!(!has_note(&account, &["stale meter", SONNET]));
    let (account, sonnet, fable) =
        plan_rounds(windows.clone(), &[SONNET, FABLE], &[flight_on(FABLE)]);
    assert_eq!((sonnet, fable), (6, 0));
    assert!(has_note(&account, &["waiting", FABLE]));

    // Fable keeps its turn when the launch after it does not start either.
    let mut rounds = target("rounds", &[FABLE, SONNET], 1);
    rounds.lanes = Some(1);
    let held = plan(
        &report(windows, &[]),
        &[rounds],
        &[flight_on(FABLE)],
        at(NOW),
    );
    assert!(held.accounts[0].launches.is_empty());
    assert_eq!(
        held.cursors["rounds"].get("claude").copied().unwrap_or(0),
        0
    );
}

#[test]
fn a_stale_account_meter_limits_every_model() {
    let (all, fable) = sonnet_and_fable_meters();
    let session = window("session_5h", None, 10.0, None);
    for windows in [
        vec![aged(all.clone()), fable.clone()],
        vec![all.clone(), fable.clone(), aged(session)],
        vec![aged(all), aged(fable)],
    ] {
        for rotation in [&[SONNET][..], &[FABLE][..], &[SONNET, FABLE][..]] {
            let (account, sonnet, fable) = plan_rounds(windows.clone(), rotation, &[]);
            assert_eq!(sonnet + fable, 1, "{rotation:?}");
            assert!(has_note(&account, &["stale meter", "at most one launch"]));
            for running in [SONNET, FABLE] {
                let (account, sonnet, fable) =
                    plan_rounds(windows.clone(), rotation, &[flight_on(running)]);
                assert_eq!(sonnet + fable, 0, "{rotation:?} with {running} running");
                assert!(has_note(&account, &["stale meter", "waiting"]));
            }
        }
    }
}

#[test]
fn a_scoped_meter_without_a_budget_holds_only_its_models() {
    let (all, fable) = sonnet_and_fable_meters();
    let mut no_forecast = fable.clone();
    no_forecast.projection = None;
    let mut already_reset = fable;
    already_reset.resets_at = "2026-11-30T00:00:00Z".to_owned();
    for (scoped, why) in [
        (no_forecast, "no forecast yet"),
        (already_reset, "already reset"),
    ] {
        let windows = vec![all.clone(), scoped];
        let (account, sonnet, _) = plan_rounds(windows.clone(), &[SONNET], &[]);
        assert_eq!((account.status.as_str(), sonnet), ("spending", 7), "{why}");
        let (_, sonnet, _) = plan_rounds(windows.clone(), &[SONNET], &[flight_on(SONNET)]);
        assert_eq!(sonnet, 6, "{why}");

        for flights in [vec![], vec![flight_on(FABLE)]] {
            let (account, sonnet, fable) = plan_rounds(windows.clone(), &[SONNET, FABLE], &flights);
            assert_eq!((sonnet, fable), (7 - flights.len(), 0), "{why}");
            assert!(has_note(&account, &["weekly_scoped (Fable)", why, FABLE]));

            // Every model held: the account holds and says why, as before.
            let (account, _, fable) = plan_rounds(windows.clone(), &[FABLE], &flights);
            assert_eq!((account.status.as_str(), fable), ("holding", 0), "{why}");
            assert!(account.reasons[0].contains(why));
            assert!(account.reasons[0].contains(FABLE));
        }
    }
}

#[test]
fn paused_targets_and_other_providers_are_left_alone() {
    let mut paused = target("rounds", &["claude-opus-5-5"], 1);
    paused.paused_reason = Some("broken".to_owned());
    let mut codex_only = target("codex", &["gpt-6-sol"], 1);
    codex_only.rotations = BTreeMap::from([("codex".to_owned(), vec!["gpt-6-sol".to_owned()])]);
    let plan = plan(
        &report(vec![weekly(&[("claude-opus-5-5", 0.24)])], &[]),
        &[paused, codex_only],
        &[],
        at(NOW),
    );
    assert_eq!(plan.accounts[0].status, "idle");
    assert!(plan.accounts[0].launches.is_empty());
}

fn launch(id: &str, ended: Option<&str>, error: Option<&str>) -> Launch {
    Launch {
        id: id.to_owned(),
        target: "rounds".to_owned(),
        account_key: ACCOUNT.to_owned(),
        provider: "claude".to_owned(),
        model: "claude-opus-5-5".to_owned(),
        seats: 1,
        job_id: Some(format!("job-{id}")),
        error: error.map(str::to_owned),
        launched_at: format!("2026-12-01T0{id}:00:00Z"),
        ended_state: ended.map(str::to_owned),
    }
}

#[test]
fn three_failed_launches_in_a_row_pause_the_target() {
    let failing = [
        launch("3", Some("failed"), None),
        launch("2", None, Some("cwd missing")),
        launch("1", Some("timed_out"), None),
    ];
    let rounds = target("rounds", &["claude-opus-5-5"], 1);
    let reason = pause_reason(&rounds, &failing).unwrap();
    assert!(reason.contains("3 failed launches") && reason.contains("last: failed, job job-3"));
    let recovered = [
        launch("3", Some("failed"), None),
        launch("2", Some("succeeded"), None),
        launch("1", Some("failed"), None),
    ];
    assert_eq!(pause_reason(&rounds, &recovered), None);
    assert_eq!(pause_reason(&rounds, &failing[..2]), None);
    // Resumed after launch 1: only two failures count since.
    let resumed = Target {
        failures_since: Some("2026-12-01T01:30:00Z".to_owned()),
        ..rounds
    };
    assert_eq!(pause_reason(&resumed, &failing), None);
}

#[test]
fn ticks_run_hourly() {
    let mut last = plan(&report(Vec::new(), &[]), &[], &[], at(NOW));
    assert!(tick_due(None, at(NOW)));
    assert!(!tick_due(Some(&last), at("2026-12-01T00:59:59Z")));
    assert!(tick_due(Some(&last), at("2026-12-01T01:00:00Z")));
    last.generated_at = "garbage".to_owned();
    assert!(tick_due(Some(&last), at(NOW)));
}

#[test]
fn store_keeps_targets_cursors_launches_and_ticks() {
    let dir = std::env::temp_dir().join(format!("quota-pacer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = PacerStore::new(dir.join("messages.db"));
    let mut rounds = target("rounds", &["claude-opus-5-5"], 1);
    store.put_target(rounds.clone(), false).unwrap();
    assert!(store.put_target(rounds.clone(), false).is_err());
    let mut saved = store.target("rounds").unwrap().unwrap();
    saved.cursors.insert("claude".to_owned(), 3);
    store.save_target(&saved).unwrap();
    rounds.seats = 2;
    let replaced = store.put_target(rounds, true).unwrap();
    assert_eq!(replaced.seats, 2);
    assert_eq!(replaced.cursors["claude"], 3);

    store.record_launch(&launch("1", None, None)).unwrap();
    store
        .record_launch(&launch("2", None, Some("spawn failed")))
        .unwrap();
    let mut no_job = launch("3", None, Some("x"));
    no_job.job_id = None;
    store.record_launch(&no_job).unwrap();
    assert_eq!(
        store
            .open_launches()
            .unwrap()
            .iter()
            .map(|l| l.id.as_str())
            .collect::<Vec<_>>(),
        ["2", "1"]
    );
    store.set_ended("1", "succeeded").unwrap();
    store.set_ended("2", "failed").unwrap();
    assert!(store.open_launches().unwrap().is_empty());
    assert_eq!(store.recent_launches_of("rounds", 2).unwrap()[0].id, "3");

    let plan = plan(&report(Vec::new(), &[]), &[], &[], at(NOW));
    store.record_tick(&plan, true).unwrap();
    assert_eq!(store.last_tick().unwrap(), None);
    store.record_tick(&plan, false).unwrap();
    assert_eq!(store.last_tick().unwrap(), Some(plan));

    store.set_paused("rounds", Some("why".to_owned())).unwrap();
    assert_eq!(
        store
            .target("rounds")
            .unwrap()
            .unwrap()
            .paused_reason
            .as_deref(),
        Some("why")
    );
    assert!(store.remove_target("rounds").unwrap());
    assert!(store.targets().unwrap().is_empty());

    store.put_burn_by(&burn_by()).unwrap();
    let later = BurnBy {
        burn_by: "2026-12-01T14:00:00Z".to_owned(),
        ..burn_by()
    };
    store.put_burn_by(&later).unwrap();
    assert_eq!(store.burn_bys().unwrap(), vec![later]);
    assert!(store.remove_burn_by("claude").unwrap());
    assert!(!store.remove_burn_by("claude").unwrap());
}

#[test]
fn targets_validate_and_substitute_the_model() {
    let rounds = target("rounds", &["claude-opus-5-5"], 1);
    rounds.validate().unwrap();
    assert_eq!(
        rounds.argv_for("claude-opus-5-5"),
        ["run-round", "--model", "claude-opus-5-5"]
    );
    for broken in [
        Target {
            name: "bad name".to_owned(),
            ..rounds.clone()
        },
        Target {
            cwd: "relative".to_owned(),
            ..rounds.clone()
        },
        Target {
            seats: 0,
            ..rounds.clone()
        },
        Target {
            argv: Vec::new(),
            ..rounds.clone()
        },
        Target {
            rotations: BTreeMap::from([("gemini".to_owned(), vec!["x".to_owned()])]),
            ..rounds.clone()
        },
        Target {
            rotations: BTreeMap::from([("claude".to_owned(), Vec::new())]),
            ..rounds.clone()
        },
        Target {
            rotations: BTreeMap::from([(
                "agy".to_owned(),
                vec!["gemini-4-carbon-high".to_owned()],
            )]),
            ..rounds.clone()
        },
        Target {
            lanes: Some(0),
            ..rounds.clone()
        },
        Target {
            serial: true,
            lanes: Some(2),
            ..rounds.clone()
        },
    ] {
        assert!(broken.validate().is_err(), "{broken:?}");
    }
}

const AGY: &str = "agy:a";

/// One active agy account whose windows are `windows`.
fn agy_report(windows: Vec<UsageWindowReport>) -> UsageReport {
    let mut report = report(windows, &[]);
    let account = &mut report.accounts[0];
    account.account_key = AGY.to_owned();
    account.provider = "agy".to_owned();
    report
}

/// agy's 3P weekly bucket, priced like [`weekly`]: 0.0714 pts/h of pace.
fn agy_3p_weekly(seat_rates: &[(&str, f64)]) -> UsageWindowReport {
    UsageWindowReport {
        window_kind: "agy_3p_weekly".to_owned(),
        window_scope: Some("3P".to_owned()),
        ..weekly(seat_rates)
    }
}

/// A Gemini weekly window with plenty free; the agy pacer must ignore it.
fn agy_gemini_weekly() -> UsageWindowReport {
    UsageWindowReport {
        window_kind: "agy_gemini_weekly".to_owned(),
        ..weekly(&[("gemini-4-carbon-high", 0.01)])
    }
}

fn agy_target(name: &str, rotation: &[&str]) -> Target {
    Target {
        rotations: BTreeMap::from([(
            "agy".to_owned(),
            rotation.iter().map(|m| (*m).to_owned()).collect(),
        )]),
        ..target(name, &[], 1)
    }
}

#[test]
fn an_agy_rotation_paces_against_the_3p_bucket_and_scales_by_claude_ratios() {
    let target = agy_target("agy-rounds", &["claude-opus-5-5-high", "claude-fable-5-2"]);
    target.validate().unwrap();
    let plan = plan(
        &agy_report(vec![
            agy_gemini_weekly(),
            agy_3p_weekly(&[("claude-opus-5-5-high", 0.24)]),
        ]),
        &[target],
        &[],
        at(NOW),
    );
    let account = &plan.accounts[0];
    assert_eq!(account.account_key, AGY);
    assert_eq!(account.status, "spending");
    assert_eq!(account.windows.len(), 1);
    let budget = &account.windows[0];
    assert_eq!(budget.window_kind, "agy_3p_weekly");
    // Fable has no agy seat; Claude's fitted ratio prices it from Opus.
    let fable = budget.seat_points_per_hour["claude-fable-5-2"];
    assert!((fable - 0.01 * 0.648 / 0.167).abs() < 1e-9);
    assert_eq!(
        budget.priced_from["claude-fable-5-2"],
        "claude-opus-5-5-high"
    );
    // 0.0714 pts/h: Opus (0.01), Fable (0.0388) and Opus fit; the next
    // Fable does not.
    let models = account
        .launches
        .iter()
        .map(|launch| (launch.provider.as_str(), launch.model.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        models,
        [
            ("agy", "claude-opus-5-5-high"),
            ("agy", "claude-fable-5-2"),
            ("agy", "claude-opus-5-5-high")
        ]
    );
}

#[test]
fn the_3p_five_hour_meter_holds_an_agy_rotation() {
    let session = window("agy_3p_5h", Some("3P"), 85.0, None);
    let plan = plan(
        &agy_report(vec![
            agy_3p_weekly(&[("claude-opus-5-5-high", 0.24)]),
            session,
        ]),
        &[agy_target("agy-rounds", &["claude-opus-5-5-high"])],
        &[],
        at(NOW),
    );
    let account = &plan.accounts[0];
    assert_eq!(account.status, "holding");
    assert!(account.launches.is_empty());
    assert!(account.reasons[0].contains("agy_3p_5h at 85%"));
}

#[test]
fn an_unpriced_agy_rotation_runs_one_launch_at_a_time() {
    // Only Gemini seats this week: nothing prices a Claude model on agy.
    let report = agy_report(vec![agy_3p_weekly(&[])]);
    let rotation = [agy_target("agy-rounds", &["claude-opus-5-5-high"])];
    let probe = plan(&report, &rotation, &[], at(NOW));
    let account = &probe.accounts[0];
    assert_eq!(account.status, "spending");
    assert_eq!(account.launches.len(), 1);
    assert_eq!(account.launches[0].points_per_hour, 0.0);
    assert!(account
        .notes
        .iter()
        .any(|n| n.contains("one unpriced launch")));

    let running = InFlight {
        account_key: AGY.to_owned(),
        model: "claude-opus-5-5-high".to_owned(),
        ..flight("agy-rounds")
    };
    let waiting = plan_with_burn_bys(&report, &rotation, &[running], &[], at(NOW));
    assert!(waiting.accounts[0].launches.is_empty());

    // Nothing projected free: no probe either.
    let mut full = agy_3p_weekly(&[]);
    full.projection
        .as_mut()
        .unwrap()
        .projected_account_percent_at_reset = 100.0;
    let plan = plan(&agy_report(vec![full]), &rotation, &[], at(NOW));
    assert!(plan.accounts[0].launches.is_empty());
}

#[test]
fn an_agy_burn_by_follows_the_3p_meter() {
    let burn = BurnBy {
        provider: "agy".to_owned(),
        account_key: AGY.to_owned(),
        ..burn_by()
    };
    let report = agy_report(vec![agy_3p_weekly(&[])]);
    assert_eq!(burn_by_expiry(&burn, &report, at(NOW)), None);
    let lanes = Target {
        lanes: Some(3),
        ..agy_target("agy-rounds", &["claude-opus-5-5-high"])
    };
    let plan = plan_with_burn_bys(&report, &[lanes], &[], &[burn], at(NOW));
    let account = &plan.accounts[0];
    assert_eq!(account.launches.len(), 3);
    assert!(!account.burn_by.as_ref().unwrap().ahead);
}

#[test]
fn an_untouched_3p_bucket_starts_with_one_launch() {
    // agy omits the reset of an unused 3P bucket, so it never forecasts.
    let report = agy_report(vec![window("agy_3p_weekly", Some("3P"), 0.0, None)]);
    let rotation = [agy_target("agy-rounds", &["claude-opus-5-5-high"])];
    let started = plan(&report, &rotation, &[], at(NOW));
    let account = &started.accounts[0];
    assert_eq!(account.status, "spending");
    assert_eq!(account.launches.len(), 1);
    assert!(account.notes.iter().any(|n| n.contains("untouched")));

    let running = InFlight {
        account_key: AGY.to_owned(),
        model: "claude-opus-5-5-high".to_owned(),
        ..flight("agy-rounds")
    };
    let waiting = plan_with_burn_bys(&report, &rotation, &[running], &[], at(NOW));
    assert!(waiting.accounts[0].launches.is_empty());

    // Once used without a forecast yet, the bucket holds as any other.
    let used = agy_report(vec![window("agy_3p_weekly", Some("3P"), 2.0, None)]);
    let held = plan(&used, &rotation, &[], at(NOW));
    assert_eq!(held.accounts[0].status, "holding");
}

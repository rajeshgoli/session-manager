//! Quota pacer (sm#2694): spend each account's quota that `sm usage`
//! forecasts will go unused by its weekly reset, by launching a command the
//! owner registered.
//!
//! Once an hour, per account:
//! - **cautious free** = projected free points at reset × the fraction of
//!   the week observed (a forecast from 10% of the week counts 10%), closing
//!   the rest of the gap to all of it linearly over the last
//!   [`FINAL_RAMP_HOURS`] before the reset;
//! - **pace** = cautious free ÷ hours to reset, in points per hour;
//! - a launch costs `seats` × the model's per-seat burn (points per hour,
//!   from the same week's usage);
//! - launches still running are charged against the pace first, then the
//!   pacer starts one launch per whole launch-cost that still fits, taking
//!   models from the target's rotation in order.
//!
//! The pacer holds (starts nothing, says why) without a current weekly
//! meter, without a forecast, or while a published 5-hour meter is at
//! [`SESSION_HOLD_PERCENT`] or above. A stale meter allows one launch when
//! none is running: its run refreshes the meter for the next plan. A meter
//! scoped to a model family limits only launches that spend from it
//! (sm#2827): other models neither need it nor refresh it.
//!
//! Between hourly ticks the pacer refills: when a launch ends, or every
//! minute while a burn-by holds, it plans again with running launches
//! charged first, up to each target's lanes (sm#2799). A burn-by replaces
//! the forecast for one account with a straight line to 100% at an owner
//! deadline; see [`BurnBy`].
//!
//! [`plan`] is pure; [`PacerStore`] keeps targets, launches, burn-bys and
//! ticks.

use std::{collections::BTreeMap, path::PathBuf, time::Duration};

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

use crate::usage_report::{UsageAccountReport, UsageReport, UsageWindowReport};

/// How often the pacer recomputes the pace and launches.
pub const TICK_SECONDS: i64 = 3600;
/// A published 5-hour meter at or above this holds the account.
pub const SESSION_HOLD_PERCENT: f64 = 80.0;
/// Most launches one account gets in one tick, whatever the pace.
pub const MAX_LAUNCHES_PER_TICK: usize = 8;
/// Consecutive failed launches that pause a target.
pub const FAILURES_TO_PAUSE: usize = 3;
/// Hours before a weekly reset over which the pacer ramps from the observed
/// fraction of the forecast to all of it.
pub const FINAL_RAMP_HOURS: f64 = 24.0;
/// A weekly meter this many points under a burn-by's start means the
/// account reset early, which spends the burn-by.
pub const BURN_BY_RESET_DROP_POINTS: f64 = 5.0;
/// A weekly window's due time that moves by no more than this is the same
/// window: Codex reports it with a second of jitter between events.
pub const BURN_BY_RESET_JITTER_SECONDS: i64 = 5 * 60;
/// How far ahead a burn-by looks: about how long a launch runs. Work in
/// flight keeps spending this long after the meter reaches the line, so the
/// pacer reserves the meter's climb over it before starting more (sm#2858).
pub const BURN_BY_LOOKAHEAD_HOURS: f64 = 0.5;
/// Default run limit of one launch.
pub const DEFAULT_TIMEOUT_SECONDS: i64 = 6 * 3600;

const DB_BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const TICKS_KEPT: i64 = 500;

/// A registered command the pacer launches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Target {
    pub name: String,
    pub cwd: String,
    pub argv: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Seats one launch runs at once.
    pub seats: u32,
    /// Allow only one queued or running launch across all accounts.
    #[serde(default)]
    pub serial: bool,
    /// Most launches of this target queued or running at once, across all
    /// accounts (sm#2799). `serial` is one lane; unset means no lane limit
    /// beyond the pace, and [`MAX_LAUNCHES_PER_TICK`] under a burn-by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lanes: Option<u32>,
    pub timeout_seconds: i64,
    /// Model rotation per provider (`claude`, `codex`, `agy`); repeats set
    /// the mix. An `agy` rotation runs third-party models through agy and is
    /// paced against agy's 3P bucket (`agy_3p_weekly`), not its Gemini one.
    pub rotations: BTreeMap<String, Vec<String>>,
    /// Next rotation index per provider.
    #[serde(default)]
    pub cursors: BTreeMap<String, usize>,
    #[serde(default)]
    pub paused_reason: Option<String>,
    /// Launches before this time no longer count toward a pause: set on
    /// resume and on `--replace`.
    #[serde(default)]
    pub failures_since: Option<String>,
    #[serde(default)]
    pub created_at: String,
}

impl Target {
    pub fn validate(&self) -> Result<()> {
        if self.name.is_empty()
            || !self
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            bail!("target name must be letters, digits, '-' or '_'");
        }
        if self.argv.is_empty() {
            bail!("target command is empty");
        }
        if !self.cwd.starts_with('/') {
            bail!("target cwd must be an absolute path");
        }
        if self.seats == 0 {
            bail!("seats must be at least 1");
        }
        if self.timeout_seconds <= 0 {
            bail!("timeout must be positive");
        }
        match self.lanes {
            Some(0) => bail!("lanes must be at least 1"),
            Some(lanes) if self.serial && lanes > 1 => {
                bail!("a serial target runs one lane; drop --serial to run {lanes}")
            }
            _ => {}
        }
        if self.rotations.is_empty() || self.rotations.values().any(Vec::is_empty) {
            bail!("give at least one model rotation, each with at least one model");
        }
        if let Some(provider) = self
            .rotations
            .keys()
            .find(|provider| weekly_kind(provider).is_none())
        {
            bail!("unknown provider {provider:?} in rotation; use claude, codex or agy");
        }
        if let Some(model) = self
            .rotations
            .get("agy")
            .into_iter()
            .flatten()
            .find(|model| !agy_3p_model(model))
        {
            bail!(
                "agy rotation model {model:?} does not bill agy's 3P bucket; give third-party models such as claude-opus-5-5-high (Gemini models bill agy_gemini_weekly, which the pacer does not pace)"
            );
        }
        Ok(())
    }

    /// Launches of this target that may be queued or running at once.
    pub fn lane_cap(&self, burning: bool) -> Option<usize> {
        if self.serial {
            return Some(1);
        }
        self.lanes
            .map(|lanes| lanes as usize)
            .or(burning.then_some(MAX_LAUNCHES_PER_TICK))
    }

    /// The argv with `{model}` replaced.
    pub fn argv_for(&self, model: &str) -> Vec<String> {
        self.argv
            .iter()
            .map(|arg| arg.replace("{model}", model))
            .collect()
    }
}

/// A launch whose command is still running.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InFlight {
    pub target: String,
    pub account_key: String,
    pub model: String,
    pub seats: u32,
}

/// An owner-set deadline by which the pacer spends all of one account's
/// remaining weekly quota (sm#2799), for an early reset the owner will
/// trigger before the natural one.
///
/// While it holds, the pacer ignores seat prices and the forecast: it
/// follows a straight line from the weekly meter's reading when the deadline
/// was set to 100% at the deadline, filling every free lane while the meter
/// is below the line and starting nothing while it is at or above it.
///
/// Launches already running keep spending after the meter reaches the line.
/// So once the meter is climbing, the pacer projects it
/// [`BURN_BY_LOOKAHEAD_HOURS`] ahead at its recent climb and compares that
/// with where the line will be then: it starts nothing when the projection
/// reaches the line, and otherwise starts only as many launches as the room
/// left holds, each priced at the climb's share per running launch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BurnBy {
    pub provider: String,
    pub account_key: String,
    pub burn_by: String,
    pub set_at: String,
    /// The weekly meter when the deadline was set: the line's start.
    pub start_percent: f64,
    /// The weekly window's reset when the deadline was set; a different
    /// reset means the window rolled over and the deadline is spent.
    pub resets_at: String,
    /// The 5-hour meter reading that holds the account under this deadline.
    pub session_hold_percent: f64,
}

/// Where a burn-by stands at one plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BurnByStatus {
    pub burn_by: String,
    pub hours_left: f64,
    pub start_percent: f64,
    /// Where the line says the weekly meter should be now.
    pub schedule_percent: f64,
    pub meter_percent: f64,
    /// The meter's recent climb, points per hour, where known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub climb_points_per_hour: Option<f64>,
    /// The meter [`BURN_BY_LOOKAHEAD_HOURS`] ahead at that climb.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projected_percent: Option<f64>,
    /// Where the line will be [`BURN_BY_LOOKAHEAD_HOURS`] ahead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lookahead_schedule_percent: Option<f64>,
    /// Most launches the room under the line holds this plan, where the
    /// running launches price one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_for_launches: Option<usize>,
    /// Meter, or its projection, at or above the line: start nothing this
    /// plan.
    pub ahead: bool,
}

/// Why a stored burn-by no longer applies, or `None` while it does.
pub fn burn_by_expiry(burn: &BurnBy, report: &UsageReport, now: OffsetDateTime) -> Option<String> {
    let Ok(deadline) = OffsetDateTime::parse(&burn.burn_by, &Rfc3339) else {
        return Some(format!("deadline {:?} does not parse", burn.burn_by));
    };
    if now >= deadline {
        return Some(format!("deadline {} passed", burn.burn_by));
    }
    let Some(account) = report
        .accounts
        .iter()
        .find(|account| account.account_key == burn.account_key)
    else {
        return Some(format!("account {} is gone", burn.account_key));
    };
    if !account.active {
        return Some(format!("account {} is no longer active", burn.account_key));
    }
    let kind = weekly_kind(&burn.provider).unwrap_or_default();
    // No current weekly meter: keep the deadline; the plan holds and says why.
    let weekly = account
        .windows
        .iter()
        .find(|window| window.current && is_pacing_weekly(&burn.provider, window))?;
    if !same_reset(&weekly.resets_at, &burn.resets_at) {
        return Some(format!(
            "{kind} reset (was due {}, now due {})",
            burn.resets_at, weekly.resets_at
        ));
    }
    // A reset the meter shows before the window's due time moves.
    if weekly.last_known_percent + BURN_BY_RESET_DROP_POINTS < burn.start_percent {
        return Some(format!(
            "{kind} fell from {:.0}% to {:.0}%: the account reset",
            burn.start_percent, weekly.last_known_percent
        ));
    }
    None
}

/// Whether two reported due times name the same weekly window. Unparseable
/// values compare as text.
fn same_reset(a: &str, b: &str) -> bool {
    match (
        OffsetDateTime::parse(a, &Rfc3339),
        OffsetDateTime::parse(b, &Rfc3339),
    ) {
        (Ok(a), Ok(b)) => (a - b).whole_seconds().abs() <= BURN_BY_RESET_JITTER_SECONDS,
        _ => a == b,
    }
}

fn burn_by_status(
    burn: &BurnBy,
    weekly: &UsageWindowReport,
    in_flight: usize,
    now: OffsetDateTime,
) -> BurnByStatus {
    let parse = |value: &str| OffsetDateTime::parse(value, &Rfc3339).ok();
    let set_at = parse(&burn.set_at).unwrap_or(now);
    let deadline = parse(&burn.burn_by).unwrap_or(now);
    let span = (deadline - set_at).whole_seconds().max(1);
    let line_at = |at: OffsetDateTime| {
        let elapsed = (at - set_at).whole_seconds().clamp(0, span);
        burn.start_percent + (100.0 - burn.start_percent).max(0.0) * elapsed as f64 / span as f64
    };
    let schedule_percent = line_at(now);
    let meter = weekly.last_known_percent;
    let mut status = BurnByStatus {
        burn_by: burn.burn_by.clone(),
        hours_left: (deadline - now).whole_seconds().max(0) as f64 / 3600.0,
        start_percent: burn.start_percent,
        schedule_percent,
        meter_percent: meter,
        climb_points_per_hour: None,
        projected_percent: None,
        lookahead_schedule_percent: None,
        room_for_launches: None,
        ahead: meter >= schedule_percent,
    };
    // A stale meter's climb is history: the stale-meter rule refreshes it.
    let Some(climb) = weekly
        .climb_points_per_hour
        .filter(|climb| !weekly.stale && climb.is_finite() && *climb > 0.0)
    else {
        return status;
    };
    let lookahead = now + time::Duration::seconds((BURN_BY_LOOKAHEAD_HOURS * 3600.0) as i64);
    let projected = meter + climb * BURN_BY_LOOKAHEAD_HOURS;
    let line_ahead = line_at(lookahead);
    status.climb_points_per_hour = Some(climb);
    status.projected_percent = Some(projected);
    status.lookahead_schedule_percent = Some(line_ahead);
    status.ahead = status.ahead || projected >= line_ahead;
    if in_flight > 0 {
        // Each running launch's share of the climb prices one more. The
        // owner's own seats climb too, which only prices launches dearer.
        let per_launch = climb * BURN_BY_LOOKAHEAD_HOURS / in_flight as f64;
        let room = (line_ahead - projected).max(0.0);
        status.room_for_launches = Some((room / per_launch).floor() as usize);
    }
    status
}

/// One weekly window's budget for this tick.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowBudget {
    pub window_kind: String,
    pub window_scope: Option<String>,
    pub resets_at: String,
    pub hours_to_reset: f64,
    pub projected_free_points: f64,
    pub week_fraction_observed: f64,
    pub cautious_free_points: f64,
    /// Pace: cautious free ÷ hours to reset.
    pub pace_points_per_hour: f64,
    pub in_flight_points_per_hour: f64,
    /// Per-seat burn by model, points per hour.
    pub seat_points_per_hour: BTreeMap<String, f64>,
    /// Models priced from another model by fitted family ratio, with the
    /// model they were scaled from.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub priced_from: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannedLaunch {
    pub target: String,
    pub account_key: String,
    pub provider: String,
    pub model: String,
    pub seats: u32,
    pub points_per_hour: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountPlan {
    pub account_key: String,
    pub label: Option<String>,
    pub provider: String,
    /// `spending`, `holding`, or `idle` (nothing fits, or no target).
    pub status: String,
    pub reasons: Vec<String>,
    pub notes: Vec<String>,
    pub windows: Vec<WindowBudget>,
    pub in_flight: usize,
    pub launches: Vec<PlannedLaunch>,
    /// Set while an owner deadline paces this account instead of the forecast.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub burn_by: Option<BurnByStatus>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub generated_at: String,
    pub accounts: Vec<AccountPlan>,
    /// Rotation cursors after these launches, per target and provider.
    pub cursors: BTreeMap<String, BTreeMap<String, usize>>,
}

/// The weekly meter the pacer paces a provider's rotations against.
pub fn weekly_kind(provider: &str) -> Option<&'static str> {
    match provider {
        "claude" => Some("weekly_all"),
        "codex" => Some("codex_10080"),
        "agy" => Some("agy_3p_weekly"),
        _ => None,
    }
}

fn session_kind(provider: &str) -> Option<&'static str> {
    match provider {
        "claude" => Some("session_5h"),
        "codex" => Some("codex_300"),
        "agy" => Some("agy_3p_5h"),
        _ => None,
    }
}

/// Whether `window` is the weekly meter the pacer paces `provider` against.
/// Claude's and Codex's are unscoped; agy's 3P bucket carries scope `3P`,
/// which names the bucket, not a model family.
pub fn is_pacing_weekly(provider: &str, window: &UsageWindowReport) -> bool {
    weekly_kind(provider) == Some(window.window_kind.as_str())
        && (window.window_scope.is_none() || provider == "agy")
}

/// Whether agy bills `model` to its third-party (3P) bucket rather than its
/// Gemini one. Rows with no model fall to agy's default, a Gemini model.
pub fn agy_3p_model(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    !model.is_empty() && model != "unknown" && !model.contains("gemini")
}

fn hours_until(resets_at: &str, now: OffsetDateTime) -> Option<f64> {
    let reset = OffsetDateTime::parse(resets_at, &Rfc3339).ok()?;
    let seconds = (reset - now).whole_seconds();
    (seconds > 0).then_some(seconds as f64 / 3600.0)
}

/// The window's budget, or why it has none.
fn window_budget(window: &UsageWindowReport, now: OffsetDateTime) -> Result<WindowBudget, String> {
    let name = window_name(window);
    let projection = window
        .projection
        .as_ref()
        .ok_or_else(|| format!("{name}: no forecast yet (needs an hour of the week)"))?;
    let hours_to_reset = hours_until(&window.resets_at, now)
        .ok_or_else(|| format!("{name}: already reset; waiting for a new reading"))?;
    let span = (projection.elapsed_seconds + projection.horizon_seconds) as f64;
    let week_fraction_observed = if span > 0.0 {
        (projection.elapsed_seconds as f64 / span).clamp(0.0, 1.0)
    } else {
        0.0
    };
    // In the last day before the reset, close the gap to all of the
    // forecast: what is still free then is spent or lost.
    let ramp = (1.0 - hours_to_reset / FINAL_RAMP_HOURS).clamp(0.0, 1.0);
    let week_fraction_observed = week_fraction_observed + (1.0 - week_fraction_observed) * ramp;
    let projected_free_points = (100.0 - projection.projected_account_percent_at_reset).max(0.0);
    let cautious_free_points = projected_free_points * week_fraction_observed;
    let seat_points_per_hour = projection
        .additional_seats
        .iter()
        .filter(|seat| {
            seat.burn_points_per_seat_per_day.is_finite() && seat.burn_points_per_seat_per_day > 0.0
        })
        .map(|seat| (seat.model.clone(), seat.burn_points_per_seat_per_day / 24.0))
        .collect::<BTreeMap<_, _>>();
    Ok(WindowBudget {
        window_kind: window.window_kind.clone(),
        window_scope: window.window_scope.clone(),
        resets_at: window.resets_at.clone(),
        hours_to_reset,
        projected_free_points,
        week_fraction_observed,
        cautious_free_points,
        pace_points_per_hour: cautious_free_points / hours_to_reset,
        in_flight_points_per_hour: 0.0,
        seat_points_per_hour,
        priced_from: BTreeMap::new(),
    })
}

fn window_name(window: &UsageWindowReport) -> String {
    match &window.window_scope {
        Some(scope) => format!("{} ({scope})", window.window_kind),
        None => window.window_kind.clone(),
    }
}

fn model_matches_scope(model: &str, scope: &str) -> bool {
    let model = model.to_ascii_lowercase();
    let scope = scope.to_ascii_lowercase();
    model == scope || model.contains(&scope) || scope.contains(&model)
}

/// Whether a launch of `model` spends from this window. Only Claude's scoped
/// weekly window names a model family; agy's `3P` scope names the bucket
/// every agy rotation model bills.
fn window_charges(window_kind: &str, window_scope: Option<&str>, model: &str) -> bool {
    match window_scope {
        Some(scope) if window_kind == "weekly_scoped" => model_matches_scope(model, scope),
        _ => true,
    }
}

/// A model-scoped window that limits launches of the models it charges.
struct ScopedLimit<'a> {
    window: &'a UsageWindowReport,
    /// Launches of those models this plan may still start.
    room: usize,
}

impl ScopedLimit<'_> {
    fn charges(&self, model: &str) -> bool {
        window_charges(
            &self.window.window_kind,
            self.window.window_scope.as_deref(),
            model,
        )
    }
}

/// The `models` that spend from the limit's window, for a note.
fn charged_models(limit: &ScopedLimit, models: &[&str]) -> String {
    models
        .iter()
        .copied()
        .filter(|model| limit.charges(model))
        .collect::<Vec<_>>()
        .join(", ")
}

fn meter_age(window: &UsageWindowReport) -> String {
    format!(
        "{} {}m old",
        window_name(window),
        window.sample_age_seconds.unwrap_or(0) / 60
    )
}

/// Per-seat points per hour of `model` in `budget`: `None` when the window
/// does not charge `model` (a scoped window charges only models in its
/// scope), `Some(None)` when it does but cannot price it. A model with no
/// seat this week is scaled from the dearest seen one, recorded in
/// `priced_from`.
fn seat_rate(budget: &mut WindowBudget, provider: &str, model: &str) -> Option<Option<f64>> {
    if !window_charges(&budget.window_kind, budget.window_scope.as_deref(), model) {
        return None;
    }
    Some(scaled_seat_rate(budget, provider, model))
}

fn scaled_seat_rate(budget: &mut WindowBudget, provider: &str, model: &str) -> Option<f64> {
    if let Some(rate) = budget.seat_points_per_hour.get(model) {
        return Some(*rate);
    }
    // agy has no fitted prices of its own; its 3P models are Claude's, so
    // scale between them by Claude's family ratios.
    let provider = if provider == "agy" {
        "claude"
    } else {
        provider
    };
    let target = crate::quota_rates::pricing(provider, model);
    if target.family == "other" || target.rate <= 0.0 {
        return None;
    }
    // Scale the dearest observed model by the fitted family ratio.
    let (from, rate) = budget
        .seat_points_per_hour
        .iter()
        .filter_map(|(observed, rate)| {
            let pricing = crate::quota_rates::pricing(provider, observed);
            (pricing.family != "other" && pricing.rate > 0.0)
                .then(|| (observed.clone(), rate * target.rate / pricing.rate))
        })
        .max_by(|left, right| left.1.total_cmp(&right.1))?;
    budget.seat_points_per_hour.insert(model.to_owned(), rate);
    budget.priced_from.insert(model.to_owned(), from);
    Some(rate)
}

/// Prices `model` against every window that charges it: `None` when any
/// such window cannot price it, or none charges it.
fn launch_costs(
    budgets: &mut [WindowBudget],
    provider: &str,
    model: &str,
    seats: u32,
) -> Option<Vec<(usize, f64)>> {
    let mut costs = Vec::new();
    for (index, budget) in budgets.iter_mut().enumerate() {
        if let Some(rate) = seat_rate(budget, provider, model) {
            costs.push((index, rate? * f64::from(seats)));
        }
    }
    (!costs.is_empty()).then_some(costs)
}

/// agy's 3P weekly bucket at 0% with no forecast: agy omits the reset of a
/// bucket nobody has used since its last reset.
fn untouched_agy_bucket(provider: &str, weekly: &UsageWindowReport) -> bool {
    provider == "agy" && weekly.projection.is_none() && weekly.last_known_percent <= 0.0
}

/// An unpriced agy launch may start when the account runs and plans nothing
/// else and the forecast leaves quota free.
fn agy_probe_allowed(result: &AccountPlan, flights: &[&InFlight]) -> bool {
    flights.is_empty()
        && result.launches.is_empty()
        && result
            .windows
            .first()
            .is_some_and(|window| window.pace_points_per_hour > 0.0)
}

/// The launches for this tick. `cursors` start from each target's saved
/// cursors; the plan returns them advanced past every launch.
pub fn plan(
    report: &UsageReport,
    targets: &[Target],
    in_flight: &[InFlight],
    now: OffsetDateTime,
) -> Plan {
    plan_with_burn_bys(report, targets, in_flight, &[], now)
}

/// [`plan`] with the owner's burn-by deadlines that still apply (see
/// [`burn_by_expiry`]).
pub fn plan_with_burn_bys(
    report: &UsageReport,
    targets: &[Target],
    in_flight: &[InFlight],
    burn_bys: &[BurnBy],
    now: OffsetDateTime,
) -> Plan {
    let mut cursors = targets
        .iter()
        .map(|target| (target.name.clone(), target.cursors.clone()))
        .collect::<BTreeMap<_, _>>();
    let mut lanes_used = BTreeMap::<String, usize>::new();
    for flight in in_flight {
        *lanes_used.entry(flight.target.clone()).or_default() += 1;
    }
    let accounts = report
        .accounts
        .iter()
        .filter(|account| account.active && weekly_kind(&account.provider).is_some())
        .map(|account| {
            let burn_by = burn_bys.iter().find(|burn| {
                burn.account_key == account.account_key && burn.provider == account.provider
            });
            plan_account(
                account,
                report,
                targets,
                in_flight,
                burn_by,
                &mut cursors,
                &mut lanes_used,
                now,
            )
        })
        .collect();
    Plan {
        generated_at: now.format(&Rfc3339).unwrap_or_default(),
        accounts,
        cursors,
    }
}

#[allow(clippy::too_many_arguments)]
fn plan_account(
    account: &UsageAccountReport,
    report: &UsageReport,
    targets: &[Target],
    in_flight: &[InFlight],
    burn_by: Option<&BurnBy>,
    cursors: &mut BTreeMap<String, BTreeMap<String, usize>>,
    lanes_used: &mut BTreeMap<String, usize>,
    now: OffsetDateTime,
) -> AccountPlan {
    let provider = account.provider.as_str();
    let mut result = AccountPlan {
        account_key: account.account_key.clone(),
        label: account.label.clone(),
        provider: provider.to_owned(),
        status: "holding".to_owned(),
        reasons: Vec::new(),
        notes: Vec::new(),
        windows: Vec::new(),
        in_flight: 0,
        launches: Vec::new(),
        burn_by: None,
    };
    for missing in &report.decision.missing_current_windows {
        if let Some(kind) = missing
            .strip_prefix(&account.account_key)
            .and_then(|rest| rest.strip_prefix(':'))
        {
            result
                .notes
                .push(format!("{kind}: not published this window; not required"));
        }
    }
    let mine = targets
        .iter()
        .filter(|target| target.paused_reason.is_none())
        .filter(|target| {
            target
                .rotations
                .get(provider)
                .is_some_and(|r| !r.is_empty())
        })
        .collect::<Vec<_>>();
    let flights = in_flight
        .iter()
        .filter(|flight| flight.account_key == account.account_key)
        .collect::<Vec<_>>();
    result.in_flight = flights.len();

    let current = account
        .windows
        .iter()
        .filter(|window| window.current)
        .collect::<Vec<_>>();
    let weekly_kind = weekly_kind(provider).unwrap_or_default();
    let Some(weekly) = current
        .iter()
        .find(|window| is_pacing_weekly(provider, window))
    else {
        result.reasons.push(format!(
            "no current {weekly_kind} meter; nothing to pace against"
        ));
        return result;
    };
    // Models the active targets may launch here, each once.
    let mut models = Vec::<&str>::new();
    for model in mine.iter().flat_map(|target| &target.rotations[provider]) {
        if !models.contains(&model.as_str()) {
            models.push(model);
        }
    }
    let mut scoped_limits: Vec<ScopedLimit> = Vec::new();
    let session_hold = burn_by.map_or(SESSION_HOLD_PERCENT, |burn| burn.session_hold_percent);
    let mut stale: Vec<&UsageWindowReport> = Vec::new();
    if let Some(session) = session_kind(provider)
        .and_then(|kind| current.iter().find(|window| window.window_kind == kind))
    {
        if session.last_known_percent >= session_hold {
            result.reasons.push(format!(
                "{} at {:.0}% (holds at {session_hold:.0}%); your own seats keep the room",
                session.window_kind, session.last_known_percent
            ));
        }
        if session.stale {
            stale.push(*session);
        }
    }
    if weekly.stale {
        stale.push(weekly);
    }
    if let Some(burn) = burn_by {
        // The deadline replaces the forecast: no budget, no prices.
        let status = burn_by_status(burn, weekly, flights.len(), now);
        if status.ahead {
            match (status.projected_percent, status.lookahead_schedule_percent) {
                (Some(projected), Some(line_ahead))
                    if status.meter_percent < status.schedule_percent =>
                {
                    result.notes.push(format!(
                        "burn-by: {weekly_kind} at {:.1}%, climbing {:.1} pts/h, reaches {projected:.1}% in {:.0} min, at or above the {line_ahead:.1}% the line to 100% by {} calls for then; starting nothing",
                        status.meter_percent,
                        status.climb_points_per_hour.unwrap_or_default(),
                        BURN_BY_LOOKAHEAD_HOURS * 60.0,
                        burn.burn_by
                    ));
                }
                _ => result.notes.push(format!(
                    "burn-by: {weekly_kind} at {:.1}%, at or above the {:.1}% the line to 100% by {} calls for; starting nothing",
                    status.meter_percent, status.schedule_percent, burn.burn_by
                )),
            }
        }
        let ahead = status.ahead;
        result.burn_by = Some(status);
        if ahead || !result.reasons.is_empty() {
            result.status = if result.reasons.is_empty() {
                "idle"
            } else {
                "holding"
            }
            .to_owned();
            return result;
        }
    } else if untouched_agy_bucket(provider, weekly) {
        // agy publishes no reset for a 3P bucket nobody has used, so sm
        // dates the window from each reading and it never ages into a
        // forecast. One launch uses the bucket and starts its window.
        result.notes.push(format!(
            "{weekly_kind} untouched this week, so no forecast; one launch at a time starts it"
        ));
    } else {
        let scoped = current
            .iter()
            .filter(|window| window.window_kind == "weekly_scoped" && window.window_scope.is_some())
            .copied()
            .collect::<Vec<_>>();
        // Scoped windows with no budget hold the models they charge.
        let mut unbudgeted = Vec::new();
        for window in std::iter::once(*weekly).chain(scoped) {
            let is_scoped = window.window_kind != weekly_kind;
            match window_budget(window, now) {
                Ok(budget) => {
                    if budget.hours_to_reset < FINAL_RAMP_HOURS {
                        result.notes.push(format!(
                            "{}: final {FINAL_RAMP_HOURS:.0} h before reset; counting {:.0}% of the forecast free",
                            window_name(window),
                            budget.week_fraction_observed * 100.0
                        ));
                    }
                    result.windows.push(budget);
                    if is_scoped && window.stale {
                        scoped_limits.push(ScopedLimit { window, room: 1 });
                    }
                }
                Err(reason) if is_scoped => {
                    let limit = ScopedLimit { window, room: 0 };
                    let held = charged_models(&limit, &models);
                    unbudgeted.push(if held.is_empty() {
                        format!("{reason}; no active target spends from it")
                    } else {
                        format!("{reason}; holding {held}")
                    });
                    scoped_limits.push(limit);
                }
                Err(reason) => result.reasons.push(reason),
            }
        }
        let all_held = !models.is_empty()
            && models.iter().all(|model| {
                scoped_limits
                    .iter()
                    .any(|limit| limit.room == 0 && limit.charges(model))
            });
        if all_held || !result.reasons.is_empty() {
            result.reasons.extend(unbudgeted);
        } else {
            result.notes.extend(unbudgeted);
        }
        if !result.reasons.is_empty() {
            return result;
        }

        // Charge launches still running.
        for flight in &flights {
            match launch_costs(&mut result.windows, provider, &flight.model, flight.seats) {
                Some(costs) => {
                    for (index, cost) in costs {
                        result.windows[index].in_flight_points_per_hour += cost;
                    }
                }
                None => result.notes.push(format!(
                    "running {} launch on {} has no price; not charged",
                    flight.target, flight.model
                )),
            }
        }
    }
    let untouched = burn_by.is_none() && untouched_agy_bucket(provider, weekly);
    let mut cap = if untouched && !flights.is_empty() {
        0
    } else if untouched {
        1
    } else {
        MAX_LAUNCHES_PER_TICK
    };
    if !stale.is_empty() && cap > 0 {
        let ages = stale
            .iter()
            .map(|window| meter_age(window))
            .collect::<Vec<_>>()
            .join(", ");
        // One launch refreshes the meter; while one runs, wait for it.
        if flights.is_empty() {
            cap = 1;
            result.notes.push(format!(
                "stale meter ({ages}): at most one launch, which refreshes it"
            ));
        } else {
            cap = 0;
            result.notes.push(format!(
                "stale meter ({ages}): waiting for a running launch to refresh it"
            ));
        }
    } else if cap > 0 {
        // The same rule for a scoped meter, over its own models only.
        for limit in scoped_limits.iter_mut().filter(|limit| limit.room > 0) {
            let held = charged_models(limit, &models);
            if held.is_empty() {
                continue;
            }
            let age = meter_age(limit.window);
            if flights.iter().any(|flight| limit.charges(&flight.model)) {
                limit.room = 0;
                result.notes.push(format!(
                    "stale meter ({age}): holding {held}, waiting for a running launch to refresh it"
                ));
            } else {
                result.notes.push(format!(
                    "stale meter ({age}): at most one launch of {held}, which refreshes it"
                ));
            }
        }
    }
    if let Some(room) = result
        .burn_by
        .as_ref()
        .and_then(|status| status.room_for_launches)
    {
        if room < cap {
            cap = room;
            result.notes.push(format!(
                "burn-by: the {} running launch(es) climb the meter; room under the line for {room} more",
                flights.len()
            ));
        }
    }
    if mine.is_empty() {
        result.status = "idle".to_owned();
        result
            .notes
            .push(format!("no active pacer target has a {provider} rotation"));
        return result;
    }

    let burning = burn_by.is_some();
    let mut active = mine
        .iter()
        .map(|target| target.name.clone())
        .collect::<Vec<_>>();
    let mut unpriced = BTreeMap::<String, usize>::new();
    while result.launches.len() < cap && !active.is_empty() {
        let mut next_active = Vec::new();
        for target in mine.iter().filter(|target| active.contains(&target.name)) {
            if result.launches.len() >= cap {
                next_active.push(target.name.clone());
                continue;
            }
            let used = lanes_used.get(&target.name).copied().unwrap_or(0);
            if let Some(lanes) = target.lane_cap(burning) {
                if used >= lanes {
                    result.notes.push(if target.serial {
                        format!(
                            "{}: serial launch already queued, running or planned",
                            target.name
                        )
                    } else {
                        format!("{}: all {lanes} lane(s) busy", target.name)
                    });
                    continue;
                }
            }
            let rotation = &target.rotations[provider];
            let cursor = cursors
                .entry(target.name.clone())
                .or_default()
                .entry(provider.to_owned())
                .or_insert(0);
            // Pass over models a scoped meter holds. The cursor moves only
            // with a later model, so a held one keeps its turn until then.
            let Some(turn) = (0..rotation.len())
                .map(|offset| (*cursor + offset) % rotation.len())
                .find(|turn| {
                    !scoped_limits
                        .iter()
                        .any(|limit| limit.room == 0 && limit.charges(&rotation[*turn]))
                })
            else {
                continue;
            };
            let model = rotation[turn].clone();
            let mut points_per_hour = 0.0;
            if !burning && !untouched {
                let costs = launch_costs(&mut result.windows, provider, &model, target.seats);
                if costs.is_none() && provider == "agy" && agy_probe_allowed(&result, &flights) {
                    // No agy seat priced this model this week, and the
                    // headless runs the pacer launches book to `unassigned`,
                    // which never prices one: run one launch at a time.
                    result.notes.push(format!(
                        "{}: no agy seat priced {model} this week; one unpriced launch at a time",
                        target.name
                    ));
                    cap = result.launches.len() + 1;
                    result.launches.push(PlannedLaunch {
                        target: target.name.clone(),
                        account_key: account.account_key.clone(),
                        provider: provider.to_owned(),
                        model,
                        seats: target.seats,
                        points_per_hour: 0.0,
                    });
                    *cursor = (turn + 1) % rotation.len();
                    *lanes_used.entry(target.name.clone()).or_default() += 1;
                    continue;
                }
                let Some(costs) = costs else {
                    result.notes.push(format!(
                        "{}: no seat rate for {model} this week and no fitted price to scale; skipped",
                        target.name
                    ));
                    *cursor = (turn + 1) % rotation.len();
                    let skips = unpriced.entry(target.name.clone()).or_default();
                    *skips += 1;
                    if *skips < rotation.len() {
                        next_active.push(target.name.clone());
                    }
                    continue;
                };
                let fits = costs.iter().all(|(index, cost)| {
                    let window = &result.windows[*index];
                    window.in_flight_points_per_hour + cost <= window.pace_points_per_hour + 1e-9
                });
                if !fits {
                    let (index, cost) = costs[0];
                    let window = &result.windows[index];
                    result.notes.push(format!(
                        "{}: next launch ({model}, {cost:.3} pts/h) does not fit the {:.3} pts/h left of the pace",
                        target.name,
                        (window.pace_points_per_hour - window.in_flight_points_per_hour).max(0.0)
                    ));
                    continue;
                }
                for (index, cost) in &costs {
                    result.windows[*index].in_flight_points_per_hour += cost;
                }
                points_per_hour = costs[0].1;
            }
            for limit in scoped_limits
                .iter_mut()
                .filter(|limit| limit.charges(&model))
            {
                limit.room -= 1;
            }
            result.launches.push(PlannedLaunch {
                target: target.name.clone(),
                account_key: account.account_key.clone(),
                provider: provider.to_owned(),
                model,
                seats: target.seats,
                points_per_hour,
            });
            *cursor = (turn + 1) % rotation.len();
            *lanes_used.entry(target.name.clone()).or_default() += 1;
            if target
                .lane_cap(burning)
                .is_none_or(|lanes| used + 1 < lanes)
            {
                next_active.push(target.name.clone());
            }
        }
        active = next_active;
    }
    result.status = if result.launches.is_empty() {
        "idle"
    } else {
        "spending"
    }
    .to_owned();
    result
}

/// Targets, launches and ticks, in the sm-send database.
#[derive(Debug, Clone)]
pub struct PacerStore {
    db_path: PathBuf,
}

/// One recorded launch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Launch {
    pub id: String,
    pub target: String,
    pub account_key: String,
    pub provider: String,
    pub model: String,
    pub seats: u32,
    pub job_id: Option<String>,
    pub error: Option<String>,
    pub launched_at: String,
    /// The job's terminal state once it ended.
    pub ended_state: Option<String>,
}

impl Launch {
    pub fn failed(&self) -> bool {
        self.error.is_some()
            || self
                .ended_state
                .as_deref()
                .is_some_and(|state| state != "succeeded")
    }
}

impl PacerStore {
    pub fn new(db_path: impl Into<PathBuf>) -> Self {
        Self {
            db_path: db_path.into(),
        }
    }

    fn open(&self) -> Result<Connection> {
        if let Some(parent) = self.db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(&self.db_path)
            .with_context(|| format!("failed to open {}", self.db_path.display()))?;
        conn.busy_timeout(DB_BUSY_TIMEOUT)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS pacer_targets(
                name TEXT PRIMARY KEY,
                target_json TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS pacer_launches(
                id TEXT PRIMARY KEY,
                target TEXT NOT NULL,
                account_key TEXT NOT NULL,
                provider TEXT NOT NULL,
                model TEXT NOT NULL,
                seats INTEGER NOT NULL,
                job_id TEXT,
                error TEXT,
                launched_at TEXT NOT NULL,
                ended_state TEXT);
             CREATE INDEX IF NOT EXISTS pacer_launches_open
                ON pacer_launches(ended_state, launched_at);
             CREATE TABLE IF NOT EXISTS pacer_burn_by(
                provider TEXT PRIMARY KEY,
                burn_json TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS pacer_ticks(
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                ticked_at TEXT NOT NULL,
                dry_run INTEGER NOT NULL,
                plan_json TEXT NOT NULL);",
        )?;
        Ok(conn)
    }

    pub fn targets(&self) -> Result<Vec<Target>> {
        let conn = self.open()?;
        let mut statement = conn.prepare("SELECT target_json FROM pacer_targets ORDER BY name")?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.iter()
            .map(|json| serde_json::from_str(json).context("bad pacer target row"))
            .collect()
    }

    pub fn target(&self, name: &str) -> Result<Option<Target>> {
        let conn = self.open()?;
        conn.query_row(
            "SELECT target_json FROM pacer_targets WHERE name=?1",
            [name],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(|json| serde_json::from_str(&json).context("bad pacer target row"))
        .transpose()
    }

    /// Adds `target`; `replace` overwrites one of the same name, keeping its
    /// rotation cursors.
    pub fn put_target(&self, mut target: Target, replace: bool) -> Result<Target> {
        target.validate()?;
        if let Some(existing) = self.target(&target.name)? {
            if !replace {
                bail!(
                    "pacer target {:?} exists; pass --replace to change it",
                    target.name
                );
            }
            target.cursors = existing.cursors;
            target.created_at = existing.created_at;
            target.failures_since = Some(now_rfc3339());
        }
        self.save_target(&target)?;
        Ok(target)
    }

    pub fn save_target(&self, target: &Target) -> Result<()> {
        self.open()?.execute(
            "INSERT INTO pacer_targets(name, target_json) VALUES(?1, ?2)
             ON CONFLICT(name) DO UPDATE SET target_json=excluded.target_json",
            params![target.name, serde_json::to_string(target)?],
        )?;
        Ok(())
    }

    pub fn remove_target(&self, name: &str) -> Result<bool> {
        Ok(self
            .open()?
            .execute("DELETE FROM pacer_targets WHERE name=?1", [name])?
            > 0)
    }

    pub fn set_paused(&self, name: &str, reason: Option<String>) -> Result<Target> {
        let mut target = self
            .target(name)?
            .with_context(|| format!("no pacer target named {name:?}"))?;
        if reason.is_none() && target.paused_reason.is_some() {
            target.failures_since = Some(now_rfc3339());
        }
        target.paused_reason = reason;
        self.save_target(&target)?;
        Ok(target)
    }

    /// The owner's burn-by deadlines, one per provider.
    pub fn burn_bys(&self) -> Result<Vec<BurnBy>> {
        let conn = self.open()?;
        let mut statement =
            conn.prepare("SELECT burn_json FROM pacer_burn_by ORDER BY provider")?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.iter()
            .map(|json| serde_json::from_str(json).context("bad pacer burn-by row"))
            .collect()
    }

    /// Sets the provider's burn-by, replacing any earlier one.
    pub fn put_burn_by(&self, burn: &BurnBy) -> Result<()> {
        self.open()?.execute(
            "INSERT INTO pacer_burn_by(provider, burn_json) VALUES(?1, ?2)
             ON CONFLICT(provider) DO UPDATE SET burn_json=excluded.burn_json",
            params![burn.provider, serde_json::to_string(burn)?],
        )?;
        Ok(())
    }

    pub fn remove_burn_by(&self, provider: &str) -> Result<bool> {
        Ok(self
            .open()?
            .execute("DELETE FROM pacer_burn_by WHERE provider=?1", [provider])?
            > 0)
    }

    pub fn record_launch(&self, launch: &Launch) -> Result<()> {
        self.open()?.execute(
            "INSERT INTO pacer_launches(id, target, account_key, provider, model, seats,
                job_id, error, launched_at, ended_state)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                launch.id,
                launch.target,
                launch.account_key,
                launch.provider,
                launch.model,
                launch.seats,
                launch.job_id,
                launch.error,
                launch.launched_at,
                launch.ended_state,
            ],
        )?;
        Ok(())
    }

    pub fn set_ended(&self, id: &str, state: &str) -> Result<()> {
        self.open()?.execute(
            "UPDATE pacer_launches SET ended_state=?2 WHERE id=?1",
            params![id, state],
        )?;
        Ok(())
    }

    /// Launches that have a job and no recorded end.
    pub fn open_launches(&self) -> Result<Vec<Launch>> {
        self.launches_where("job_id IS NOT NULL AND ended_state IS NULL", i64::MAX)
    }

    pub fn recent_launches(&self, limit: i64) -> Result<Vec<Launch>> {
        self.launches_where("1", limit)
    }

    pub fn recent_launches_of(&self, target: &str, limit: i64) -> Result<Vec<Launch>> {
        let conn = self.open()?;
        let mut statement = conn.prepare(
            "SELECT id, target, account_key, provider, model, seats, job_id, error,
                    launched_at, ended_state
             FROM pacer_launches WHERE target=?1 ORDER BY launched_at DESC, id DESC LIMIT ?2",
        )?;
        let rows = statement
            .query_map(params![target, limit], launch_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn launches_where(&self, condition: &str, limit: i64) -> Result<Vec<Launch>> {
        let conn = self.open()?;
        let mut statement = conn.prepare(&format!(
            "SELECT id, target, account_key, provider, model, seats, job_id, error,
                    launched_at, ended_state
             FROM pacer_launches WHERE {condition} ORDER BY launched_at DESC, id DESC LIMIT ?1"
        ))?;
        let rows = statement
            .query_map([limit], launch_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn record_tick(&self, plan: &Plan, dry_run: bool) -> Result<()> {
        let conn = self.open()?;
        conn.execute(
            "INSERT INTO pacer_ticks(ticked_at, dry_run, plan_json) VALUES(?1, ?2, ?3)",
            params![plan.generated_at, dry_run, serde_json::to_string(plan)?],
        )?;
        conn.execute(
            "DELETE FROM pacer_ticks WHERE id <= (SELECT MAX(id) FROM pacer_ticks) - ?1",
            [TICKS_KEPT],
        )?;
        Ok(())
    }

    /// The latest tick that was not a dry run.
    pub fn last_tick(&self) -> Result<Option<Plan>> {
        self.open()?
            .query_row(
                "SELECT plan_json FROM pacer_ticks WHERE dry_run=0 ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .map(|json| serde_json::from_str(&json).context("bad pacer tick row"))
            .transpose()
    }
}

fn launch_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Launch> {
    Ok(Launch {
        id: row.get(0)?,
        target: row.get(1)?,
        account_key: row.get(2)?,
        provider: row.get(3)?,
        model: row.get(4)?,
        seats: row.get(5)?,
        job_id: row.get(6)?,
        error: row.get(7)?,
        launched_at: row.get(8)?,
        ended_state: row.get(9)?,
    })
}

/// Whether a tick is due: none yet, or the last one an hour or more ago.
pub fn tick_due(last: Option<&Plan>, now: OffsetDateTime) -> bool {
    last.and_then(|plan| OffsetDateTime::parse(&plan.generated_at, &Rfc3339).ok())
        .is_none_or(|at| (now - at).whole_seconds() >= TICK_SECONDS)
}

fn now_rfc3339() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_default()
}

/// The pause reason for `target` when its last [`FAILURES_TO_PAUSE`]
/// launches since its `failures_since` all failed; `recent` is newest first.
pub fn pause_reason(target: &Target, recent: &[Launch]) -> Option<String> {
    let counted = recent
        .iter()
        .filter(|launch| {
            target
                .failures_since
                .as_deref()
                .is_none_or(|since| launch.launched_at.as_str() >= since)
        })
        .cloned()
        .collect::<Vec<_>>();
    let last = counted.get(..FAILURES_TO_PAUSE)?;
    if !last.iter().all(Launch::failed) {
        return None;
    }
    let newest = &last[0];
    let why = newest
        .error
        .clone()
        .or_else(|| newest.ended_state.clone())
        .unwrap_or_default();
    Some(format!(
        "paused after {FAILURES_TO_PAUSE} failed launches in a row (last: {why}{}); fix the command, then `sm pacer resume`",
        newest
            .job_id
            .as_deref()
            .map(|job| format!(", job {job}"))
            .unwrap_or_default()
    ))
}

#[cfg(test)]
#[path = "quota_pacer/tests.rs"]
mod tests;

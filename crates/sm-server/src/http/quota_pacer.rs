//! The quota pacer over HTTP (sm#2694): its hourly tick and the refills
//! between ticks (sm#2799), launches through the queue as `pacer` jobs, and
//! the routes `sm pacer` calls.

use super::*;
use crate::queue::{is_terminal_queue_state, PACER_JOB_TYPE};
use crate::quota_pacer::{self, BurnBy, InFlight, Launch, PacerStore, Plan, Target};
use crate::usage_report::UsageReportOptions;

fn store(state: &AppState) -> PacerStore {
    PacerStore::new(expand_home(&state.config.sm_send.db_path))
}

fn queue_dir(state: &AppState) -> PathBuf {
    expand_home(&state.config.queue_runner_state_dir().to_string_lossy())
}

#[derive(Default)]
struct QueueSnapshot {
    running: Vec<InFlight>,
    // Launch and observed terminal queue state, pending reconciliation.
    ended: Vec<(Launch, String)>,
}

fn queue_snapshot(state: &AppState, store: &PacerStore) -> anyhow::Result<QueueSnapshot> {
    let db = queue_dir(state).join("queue_runner.db");
    let mut snapshot = QueueSnapshot::default();
    for launch in store.open_launches()? {
        let job_id = launch.job_id.as_deref().unwrap_or_default();
        match RetainedQueueStore::get_queue_job_strict_from_path(&db, job_id)? {
            Some(job) if !is_terminal_queue_state(&job.state) => snapshot.running.push(InFlight {
                target: launch.target,
                account_key: launch.account_key,
                model: launch.model,
                seats: launch.seats,
            }),
            Some(job) => snapshot.ended.push((launch, job.state)),
            None => snapshot.ended.push((launch, "missing".into())),
        }
    }
    Ok(snapshot)
}

/// Pauses every target whose last launches all failed.
fn pause_failing(store: &PacerStore) -> anyhow::Result<()> {
    for target in store.targets()? {
        if target.paused_reason.is_some() {
            continue;
        }
        let recent =
            store.recent_launches_of(&target.name, quota_pacer::FAILURES_TO_PAUSE as i64)?;
        if let Some(reason) = quota_pacer::pause_reason(&target, &recent) {
            eprintln!("quota pacer: {}: {reason}", target.name);
            store.set_paused(&target.name, Some(reason))?;
        }
    }
    Ok(())
}

/// Serializes ticks: two overlapping ticks would both spend the same pace.
static TICK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// One pacer tick. A dry run plans without launching or moving cursors.
pub(super) fn tick(state: &AppState, dry_run: bool) -> anyhow::Result<Plan> {
    let _tick = lock_tick();
    let store = store(state);
    let snapshot = queue_snapshot(state, &store)?;
    run_tick(state, &store, snapshot, dry_run)
}

fn lock_tick() -> std::sync::MutexGuard<'static, ()> {
    TICK_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn run_tick(
    state: &AppState,
    store: &PacerStore,
    snapshot: QueueSnapshot,
    dry_run: bool,
) -> anyhow::Result<Plan> {
    let report = state
        .session_store
        .usage_report_for_accounts(UsageReportOptions {
            since_reset: true,
            by_model: false,
            stale_projection: true,
        })?
        .context("usage reporting is unavailable")?;
    let now = OffsetDateTime::now_utc();
    if !dry_run {
        for (launch, ended_state) in &snapshot.ended {
            store.set_ended(&launch.id, ended_state)?;
        }
        pause_failing(store)?;
    }
    let targets = store.targets()?;
    let mut burn_bys = Vec::new();
    for burn in store.burn_bys()? {
        match quota_pacer::burn_by_expiry(&burn, &report, now) {
            None => burn_bys.push(burn),
            Some(why) if !dry_run => {
                eprintln!("quota pacer: {} burn-by cleared: {why}", burn.provider);
                store.remove_burn_by(&burn.provider)?;
            }
            Some(_) => {}
        }
    }
    let mut plan =
        quota_pacer::plan_with_burn_bys(&report, &targets, &snapshot.running, &burn_bys, now);
    if dry_run {
        return Ok(plan);
    }
    let by_name = targets
        .iter()
        .map(|target| (target.name.as_str(), target))
        .collect::<BTreeMap<_, _>>();
    let mut launched_any = false;
    for account in &mut plan.accounts {
        for planned in &account.launches {
            let Some(target) = by_name.get(planned.target.as_str()) else {
                continue;
            };
            let launch = launch(state, target, planned, now);
            match &launch.error {
                Some(error) => {
                    eprintln!("quota pacer: launch of {} failed: {error}", target.name);
                    account
                        .notes
                        .push(format!("{}: launch failed: {error}", target.name));
                }
                None => launched_any = true,
            }
            store.record_launch(&launch)?;
        }
    }
    for (name, cursors) in &plan.cursors {
        if let Some(mut target) = store.target(name)? {
            if target.cursors != *cursors {
                target.cursors = cursors.clone();
                store.save_target(&target)?;
            }
        }
    }
    if launched_any && state.config.rust_core.runtime_enabled {
        let admission = RetainedQueueStore::admit_queue_jobs_in_state_dir_continuing_after_failed_start_with_policy(
            &queue_dir(state),
            &expand_home(&state.config.sm_send.db_path),
            state.config.queue_runner.cancel_grace_seconds,
            queue_admission_policy(state),
        );
        if let Err(error) = admission {
            eprintln!("quota pacer: admission deferred: {error:#}");
        }
    }
    // A refill plans every target with running launches charged first, so
    // it is a full tick and restarts the hour.
    store.record_tick(&plan, false)?;
    Ok(plan)
}

/// Queues one launch as an app-owned `pacer` job. Never retried here: a
/// failure is recorded and the next tick or refill plans afresh.
fn launch(
    state: &AppState,
    target: &Target,
    planned: &quota_pacer::PlannedLaunch,
    now: OffsetDateTime,
) -> Launch {
    let id = crate::queue::generate_queue_job_id().replacen("job_", "pacer_", 1);
    let mut env = target.env.clone();
    for (key, value) in [
        ("SM_PACER_TARGET", target.name.clone()),
        ("SM_PACER_LAUNCH_ID", id.clone()),
        ("SM_PACER_PROVIDER", planned.provider.clone()),
        ("SM_PACER_ACCOUNT", planned.account_key.clone()),
        ("SM_PACER_MODEL", planned.model.clone()),
        ("SM_PACER_SEATS", planned.seats.to_string()),
    ] {
        env.insert(key.to_owned(), value);
    }
    let created = if !std::path::Path::new(&target.cwd).is_dir() {
        Err(anyhow::anyhow!("cwd {} does not exist", target.cwd))
    } else {
        RetainedQueueStore::create_owned_queue_job(
            &queue_dir(state),
            CreateQueueJob {
                local_submitter: None,
                job_type: PACER_JOB_TYPE.to_owned(),
                label: format!("pacer {} {}", target.name, planned.model),
                requester_session_id: None,
                notify_session_id: String::new(),
                cwd: target.cwd.clone(),
                argv: Some(target.argv_for(&planned.model)),
                script: None,
                env,
                timeout_seconds: target.timeout_seconds,
                cpu_percent: None,
                gpu_percent: None,
                memory_bytes: None,
                rank_tickets: None,
            },
            &format!("pacer:{id}"),
        )
    };
    let (job_id, error) = match created {
        Ok(job) => (Some(job.id), None),
        Err(error) => (None, Some(format!("{error:#}"))),
    };
    Launch {
        id,
        target: target.name.clone(),
        account_key: planned.account_key.clone(),
        provider: planned.provider.clone(),
        model: planned.model.clone(),
        seats: planned.seats,
        job_id,
        error,
        launched_at: now.format(&Rfc3339).unwrap_or_default(),
        ended_state: None,
    }
}

/// Whether the minute check plans between hourly ticks: a launch of an
/// active target ended and freed its lane, or a burn-by holds, which follows
/// the meter rather than the hour.
fn needs_refill(targets: &[Target], burn_bys: &[BurnBy], snapshot: &QueueSnapshot) -> bool {
    let active = |name: &str| {
        targets
            .iter()
            .any(|target| target.name == name && target.paused_reason.is_none())
    };
    if !targets.iter().any(|target| target.paused_reason.is_none()) {
        return false;
    }
    !burn_bys.is_empty()
        || snapshot
            .ended
            .iter()
            .any(|(launch, _)| active(&launch.target))
}

fn scheduled_tick(state: &AppState) -> anyhow::Result<()> {
    let _tick = lock_tick();
    let store = store(state);
    let targets = store.targets()?;
    if targets.is_empty() {
        return Ok(());
    }
    let hourly = quota_pacer::tick_due(store.last_tick()?.as_ref(), OffsetDateTime::now_utc());
    let snapshot = queue_snapshot(state, &store)?;
    if hourly || needs_refill(&targets, &store.burn_bys()?, &snapshot) {
        run_tick(state, &store, snapshot, false)?;
    }
    Ok(())
}

/// Check for hourly ticks and refills every minute.
pub(super) fn spawn(state: Arc<AppState>) {
    if !state.config.usage.enabled || !state.config.rust_core.runtime_enabled {
        return;
    }
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(60));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            if state.shutdown().is_stopped() {
                return;
            }
            let state = state.clone();
            let result = tokio::task::spawn_blocking(move || scheduled_tick(&state)).await;
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => eprintln!("quota pacer tick failed: {error:#}"),
                Err(error) => eprintln!("quota pacer tick task failed: {error}"),
            }
        }
    });
}

fn blocking_error(error: tokio::task::JoinError) -> ApiError {
    ApiError::Internal(anyhow::anyhow!("pacer task failed: {error}"))
}

fn bad_request(error: anyhow::Error) -> ApiError {
    ApiError::Status {
        status: StatusCode::BAD_REQUEST,
        detail: format!("{error:#}"),
    }
}

/// `GET /pacer`: targets, the last tick, recent launches.
pub(super) async fn get_pacer(
    State(state): State<Arc<AppState>>,
    request: Request,
) -> Result<Json<Value>, ApiError> {
    ensure_session_read_allowed(&state, &request)?;
    let store = store(&state);
    tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let targets = store.targets()?;
        let launches = store.recent_launches(20)?;
        Ok(json!({
            "tick_seconds": quota_pacer::TICK_SECONDS,
            "targets": targets,
            "burn_bys": store.burn_bys()?,
            "last_tick": store.last_tick()?,
            "recent_launches": launches,
        }))
    })
    .await
    .map_err(blocking_error)?
    .map(Json)
    .map_err(ApiError::Internal)
}

#[derive(Debug, Deserialize)]
pub(super) struct PutTargetRequest {
    target: Target,
    #[serde(default)]
    replace: bool,
}

/// `POST /pacer/targets`: register (or with `replace`, change) a target.
pub(super) async fn post_target(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(payload): Json<PutTargetRequest>,
) -> Result<Json<Value>, ApiError> {
    ensure_session_allowed_from_parts(&state.config, &headers, Some(peer_addr), "/pacer/targets")?;
    ensure_core_writes_enabled(&state)?;
    let store = store(&state);
    let mut target = payload.target;
    target.paused_reason = None;
    target.failures_since = None;
    target.cursors = BTreeMap::new();
    target.created_at = now_rfc3339();
    let saved = tokio::task::spawn_blocking(move || store.put_target(target, payload.replace))
        .await
        .map_err(blocking_error)?
        .map_err(bad_request)?;
    Ok(Json(json!({ "target": saved })))
}

/// `DELETE /pacer/targets/{name}`. Running launches finish on their own.
pub(super) async fn delete_target(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    ensure_session_allowed_from_parts(&state.config, &headers, Some(peer_addr), "/pacer/targets")?;
    ensure_core_writes_enabled(&state)?;
    let store = store(&state);
    let removed = tokio::task::spawn_blocking(move || store.remove_target(&name))
        .await
        .map_err(blocking_error)?
        .map_err(ApiError::Internal)?;
    if !removed {
        return Err(ApiError::Status {
            status: StatusCode::NOT_FOUND,
            detail: "no pacer target by that name".to_owned(),
        });
    }
    Ok(Json(json!({ "removed": true })))
}

#[derive(Debug, Deserialize)]
pub(super) struct PauseRequest {
    paused: bool,
}

/// `POST /pacer/targets/{name}/paused`: pause or resume a target.
pub(super) async fn post_paused(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(payload): Json<PauseRequest>,
) -> Result<Json<Value>, ApiError> {
    ensure_session_allowed_from_parts(&state.config, &headers, Some(peer_addr), "/pacer/targets")?;
    ensure_core_writes_enabled(&state)?;
    let store = store(&state);
    let reason = payload
        .paused
        .then(|| "paused by `sm pacer pause`".to_owned());
    let target = tokio::task::spawn_blocking(move || store.set_paused(&name, reason))
        .await
        .map_err(blocking_error)?
        .map_err(bad_request)?;
    Ok(Json(json!({ "target": target })))
}

#[derive(Debug, Deserialize)]
pub(super) struct TickRequest {
    #[serde(default)]
    dry_run: bool,
}

/// `POST /pacer/tick`: tick now (or plan only, with `dry_run`).
pub(super) async fn post_tick(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(payload): Json<TickRequest>,
) -> Result<Json<Value>, ApiError> {
    ensure_session_allowed_from_parts(&state.config, &headers, Some(peer_addr), "/pacer/tick")?;
    if !state.config.usage.enabled {
        return Err(ApiError::Status {
            status: StatusCode::SERVICE_UNAVAILABLE,
            detail: "Usage reporting is disabled".to_owned(),
        });
    }
    if !payload.dry_run {
        ensure_core_writes_enabled(&state)?;
    }
    let plan = tokio::task::spawn_blocking(move || tick(&state, payload.dry_run))
        .await
        .map_err(blocking_error)?
        .map_err(ApiError::Internal)?;
    Ok(Json(serde_json::to_value(plan)?))
}

#[derive(Debug, Deserialize)]
pub(super) struct BurnByRequest {
    provider: String,
    /// RFC 3339 deadline; absent with `clear`.
    #[serde(default)]
    burn_by: Option<String>,
    #[serde(default)]
    session_hold_percent: Option<f64>,
    #[serde(default)]
    clear: bool,
}

/// `POST /pacer/burn-by`: set (or with `clear`, drop) the deadline by which
/// the pacer spends all of the provider's active account's weekly quota.
pub(super) async fn post_burn_by(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(payload): Json<BurnByRequest>,
) -> Result<Json<Value>, ApiError> {
    ensure_session_allowed_from_parts(&state.config, &headers, Some(peer_addr), "/pacer/burn-by")?;
    ensure_core_writes_enabled(&state)?;
    if !matches!(payload.provider.as_str(), "claude" | "codex") {
        return Err(bad_request(anyhow::anyhow!(
            "unknown provider {:?}; use claude or codex",
            payload.provider
        )));
    }
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let _tick = lock_tick();
        let store = store(&state);
        if payload.clear {
            let removed = store.remove_burn_by(&payload.provider)?;
            return Ok(json!({ "cleared": removed }));
        }
        let deadline_text = payload
            .burn_by
            .context("give a deadline, for example 2026-12-10T14:00:00-08:00")?;
        let deadline = OffsetDateTime::parse(&deadline_text, &Rfc3339).with_context(|| {
            format!(
                "{deadline_text:?} is not an RFC 3339 time; for example 2026-12-10T14:00:00-08:00"
            )
        })?;
        let hold = payload
            .session_hold_percent
            .unwrap_or(quota_pacer::SESSION_HOLD_PERCENT);
        if !(hold > 0.0 && hold <= 100.0) {
            anyhow::bail!("session hold must be above 0 and at most 100 percent");
        }
        let report = state
            .session_store
            .usage_report_for_accounts(UsageReportOptions {
                since_reset: true,
                by_model: false,
                stale_projection: true,
            })?
            .context("usage reporting is unavailable")?;
        let now = OffsetDateTime::now_utc();
        let burn = new_burn_by(&report, &payload.provider, deadline, hold, now)?;
        store.put_burn_by(&burn)?;
        Ok(json!({ "burn_by": burn }))
    })
    .await
    .map_err(blocking_error)?
    .map_err(bad_request)?;
    Ok(Json(result))
}

/// The burn-by for the provider's active account: its line starts at the
/// weekly meter now.
fn new_burn_by(
    report: &crate::usage_report::UsageReport,
    provider: &str,
    deadline: OffsetDateTime,
    session_hold_percent: f64,
    now: OffsetDateTime,
) -> anyhow::Result<BurnBy> {
    if deadline <= now {
        anyhow::bail!("the deadline has passed");
    }
    let weekly_kind = if provider == "claude" {
        "weekly_all"
    } else {
        "codex_10080"
    };
    let account = report
        .accounts
        .iter()
        .find(|account| account.active && account.provider == provider)
        .with_context(|| format!("no active {provider} account"))?;
    let weekly = account
        .windows
        .iter()
        .find(|window| {
            window.current && window.window_kind == weekly_kind && window.window_scope.is_none()
        })
        .with_context(|| {
            format!(
                "{} has no current {weekly_kind} meter yet",
                account.account_key
            )
        })?;
    let resets_at = OffsetDateTime::parse(&weekly.resets_at, &Rfc3339)
        .with_context(|| format!("bad {weekly_kind} reset time {:?}", weekly.resets_at))?;
    if deadline > resets_at {
        anyhow::bail!(
            "the deadline is after the weekly reset at {}; the normal pace already spends toward that",
            weekly.resets_at
        );
    }
    Ok(BurnBy {
        provider: provider.to_owned(),
        account_key: account.account_key.clone(),
        burn_by: deadline.format(&Rfc3339)?,
        set_at: now.format(&Rfc3339)?,
        start_percent: weekly.last_known_percent,
        resets_at: weekly.resets_at.clone(),
        session_hold_percent,
    })
}

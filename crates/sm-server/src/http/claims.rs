//! Work claims HTTP surface (sm#1452, ticket #1485): `POST /claims`,
//! `POST /claims/release`, `GET /claims`, implicit PR claims, the
//! `sm spawn --ticket` reservation, the periodic GitHub sync, and the
//! open-work checks that follow it (ticket #1486).

use super::*;
use crate::work_claims::{
    closing_refs_page_query, items_query, parse_closing_refs_page, parse_items_response,
    BatchFetch, ClaimOutcome, ClaimRequest, ClaimResult, ClaimSource, ClaimView, HolderState,
    IdleSession, ItemFetch, SessionDirectory, SessionInfo, WorkClaimStore, WorkItemSource,
    WorkKind, MAX_ALIASES_PER_QUERY,
};

/// `gh api graphql`, parsed whatever the exit code (appendix D).
#[derive(Debug)]
pub(crate) struct GhCliWorkItemSource;

pub(super) fn gh_graphql_stdout(query: &str) -> Result<Vec<u8>, String> {
    let mut nonce = [0u8; 8];
    OsRng.fill_bytes(&mut nonce);
    let input = std::env::temp_dir().join(format!(
        "sm-claims-graphql-{}-{}.json",
        std::process::id(),
        nonce.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ));
    fs::write(
        &input,
        serde_json::to_vec(&json!({ "query": query })).map_err(|error| error.to_string())?,
    )
    .map_err(|error| format!("failed to write GraphQL request: {error}"))?;
    let args = vec![
        "api".to_owned(),
        "graphql".to_owned(),
        "--input".to_owned(),
        input.display().to_string(),
    ];
    let output = gh_command_output(&args, Duration::from_secs(30));
    let _ = fs::remove_file(&input);
    let output = output.map_err(|error| format!("gh api graphql failed: {error}"))?;
    if output.stdout.iter().all(u8::is_ascii_whitespace) {
        return Err(format!(
            "gh api graphql failed: {}",
            command_stderr(&output)
        ));
    }
    Ok(output.stdout)
}

impl WorkItemSource for GhCliWorkItemSource {
    fn fetch(&self, repo: &str, numbers: &[i64]) -> Result<BatchFetch, String> {
        let stdout = gh_graphql_stdout(&items_query(repo, numbers))?;
        let (mut batch, more) = parse_items_response(&stdout, numbers)?;
        for (number, cursor) in more {
            let rest = (|| {
                let mut refs = Vec::new();
                let mut cursor = Some(cursor);
                while let Some(after) = cursor {
                    let stdout = gh_graphql_stdout(&closing_refs_page_query(repo, number, &after))?;
                    let (page, next) = parse_closing_refs_page(&stdout)?;
                    refs.extend(page);
                    cursor = next;
                }
                Ok::<_, String>(refs)
            })();
            if let Some(ItemFetch::Found(item)) = batch.get_mut(&number) {
                match rest {
                    Ok(refs) => {
                        if let Some(existing) = item.closing_refs.as_mut() {
                            existing.extend(refs);
                        }
                    }
                    // Links reconcile only from a complete set.
                    Err(_) => item.closing_refs = None,
                }
            }
        }
        Ok(batch)
    }
}

pub(super) fn work_claim_store(state: &AppState) -> WorkClaimStore {
    WorkClaimStore::new(expand_home(&state.config.sm_send.db_path))
}

pub(super) fn is_retired(record: &SessionRecord) -> bool {
    matches!(
        record.completion_status.as_deref(),
        Some("retired" | "killed")
    )
}

pub(super) fn bad_request(detail: impl Into<String>) -> ApiError {
    ApiError::Status {
        status: StatusCode::BAD_REQUEST,
        detail: detail.into(),
    }
}

pub(super) fn session_info(record: &SessionRecord) -> SessionInfo {
    let state = if is_retired(record) {
        HolderState::Retired
    } else if record.is_stopped() {
        HolderState::Stopped
    } else if matches!(record.status.as_str(), "running" | "starting") {
        HolderState::Working
    } else {
        HolderState::Idle
    };
    SessionInfo {
        id: record.id.clone(),
        name: record
            .friendly_name
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| record.name.clone()),
        parent_session_id: record.parent_session_id.clone(),
        state,
        stopped_at: record.stopped_at.clone(),
    }
}

pub(super) fn session_directory(state: &AppState) -> anyhow::Result<SessionDirectory> {
    Ok(SessionDirectory::new(
        state
            .session_store
            .list_sessions(true)?
            .iter()
            .map(session_info),
    ))
}

/// The claim with its item and page links, as responses show it.
fn claim_view_json(config: &AppConfig, view: &ClaimView) -> Value {
    let mut value = serde_json::to_value(view).unwrap_or(Value::Null);
    if let Some(base) = docs::doc_browser_base_url(config) {
        value["history_url"] = json!(format!("{base}{}", view.history_path));
    }
    value
}

pub(super) fn claim_json(state: &AppState, claim_id: &str) -> Result<Value, ApiError> {
    let store = work_claim_store(state);
    let claim = store
        .claim(claim_id)?
        .ok_or(ApiError::NotFound("Claim not found"))?;
    let item = store.item(&claim.repo, claim.number)?;
    let view = ClaimView {
        title: item.as_ref().map(|i| i.title.clone()).unwrap_or_default(),
        state: item
            .as_ref()
            .map(|i| i.state.clone())
            .unwrap_or_else(|| "open".to_owned()),
        url: item.map(|i| i.url).unwrap_or_default(),
        history_path: crate::work_claims::history_path(&claim.repo, claim.number),
        claim,
    };
    Ok(claim_view_json(&state.config, &view))
}

/// Delivers queued `[sm claim]` messages now instead of at the next drain.
pub(super) fn deliver_claim_notices(state: &AppState, targets: &[String]) {
    if !state.config.rust_core.runtime_enabled {
        return;
    }
    let runtime = TmuxRuntime::from_app_config(&state.config);
    for target in targets {
        if let Err(error) = state
            .session_store
            .drain_runtime_pending_messages_for_session(target, &runtime)
        {
            eprintln!("work claim message delivery to {target} failed: {error:#}");
        }
    }
}

fn parse_kind(kind: &str) -> Result<WorkKind, ApiError> {
    WorkKind::parse(kind.trim()).ok_or_else(|| bad_request("kind must be ticket or pr"))
}

pub(super) fn validated_repo(repo: &str) -> Result<String, ApiError> {
    let repo = crate::work_claims::canonical_repo(repo);
    crate::owner_docs::validate_repo_slug(&repo).map_err(|error| bad_request(error.to_string()))?;
    Ok(repo)
}

/// The requesting session: it must exist and not be retired.
pub(super) fn claimant(state: &AppState, session_id: &str) -> Result<SessionRecord, ApiError> {
    let session_id = session_id.trim();
    let Some(session) = state.session_store.get_session(session_id)? else {
        return Err(bad_request(format!("Session {session_id} not found")));
    };
    if is_retired(&session) {
        return Err(ApiError::Status {
            status: StatusCode::CONFLICT,
            detail: format!("Session {session_id} is retired"),
        });
    }
    Ok(session)
}

/// The claim-time fetch: the item plus every `--ticket`, in one query.
async fn fetch_for_claim(
    state: &AppState,
    repo: &str,
    numbers: Vec<i64>,
) -> Result<BatchFetch, String> {
    let source = state.work_item_source.clone();
    let repo = repo.to_owned();
    tokio::task::spawn_blocking(move || source.fetch(&repo, &numbers))
        .await
        .map_err(|error| format!("fetch task failed: {error}"))?
}

async fn run_explicit_claim(
    state: &Arc<AppState>,
    request: ClaimRequest,
) -> Result<ClaimResult, ApiError> {
    run_explicit_claim_checked(state, request, false, false)
        .await
        .map(|(result, _)| result)
}

async fn run_explicit_claim_checked(
    state: &Arc<AppState>,
    request: ClaimRequest,
    check_board: bool,
    start_blocked: bool,
) -> Result<(ClaimResult, bool), ApiError> {
    if request.tickets.len() + 1 > MAX_ALIASES_PER_QUERY {
        return Err(bad_request("too many --ticket numbers"));
    }
    let mut numbers = vec![request.number];
    numbers.extend(request.tickets.iter().copied());
    let fetched = fetch_for_claim(state, &request.repo, numbers).await;
    let worker_state = state.clone();
    tokio::task::spawn_blocking(move || -> Result<(ClaimResult, bool), ApiError> {
        let _board_guard = if check_board {
            Some(
                worker_state
                    .board_lock
                    .lock()
                    .map_err(|_| anyhow::anyhow!("board lock poisoned"))?,
            )
        } else {
            None
        };
        let started_early = if check_board {
            super::board::validate_start(
                &worker_state,
                &(request.repo.clone(), request.number),
                start_blocked,
            )?
            .started_early
        } else {
            false
        };
        let sessions = session_directory(&worker_state)?;
        Ok((
            work_claim_store(&worker_state).claim_explicit(&request, fetched, &sessions)?,
            started_early,
        ))
    })
    .await
    .map_err(|error| anyhow::anyhow!("claim task failed: {error}"))?
}

/// Every outcome but a new or held claim, as an API error.
fn claim_failure(outcome: ClaimOutcome) -> ApiError {
    match outcome {
        ClaimOutcome::Collision { holders } => ApiError::StatusBody {
            status: StatusCode::CONFLICT,
            body: json!({ "outcome": "collision", "holders": holders }),
        },
        ClaimOutcome::Rejected(detail) => ApiError::Status {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            detail,
        },
        ClaimOutcome::Unreachable(detail) => ApiError::Status {
            status: StatusCode::BAD_GATEWAY,
            detail,
        },
        ClaimOutcome::Claimed { .. } | ClaimOutcome::AlreadyHeld { .. } => {
            ApiError::Internal(anyhow::anyhow!("claim succeeded"))
        }
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct PostClaimRequest {
    requester_session_id: String,
    kind: String,
    repo: String,
    number: i64,
    #[serde(default)]
    take: bool,
    #[serde(default)]
    worktree_path: Option<String>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    tickets: Vec<i64>,
}

pub(super) async fn post_claim(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(payload): Json<PostClaimRequest>,
) -> Result<Response, ApiError> {
    ensure_session_allowed_from_parts(&state.config, &headers, Some(peer_addr), "/claims")?;
    ensure_core_writes_enabled(&state)?;
    let kind = parse_kind(&payload.kind)?;
    let repo = validated_repo(&payload.repo)?;
    if payload.number <= 0 || payload.tickets.iter().any(|ticket| *ticket <= 0) {
        return Err(bad_request("numbers must be positive"));
    }
    let session = claimant(&state, &payload.requester_session_id)?;
    let request = ClaimRequest {
        repo,
        number: payload.number,
        kind,
        claimant: session_info(&session),
        source: ClaimSource::Explicit,
        take: payload.take,
        worktree_path: trimmed(&payload.worktree_path),
        branch: trimmed(&payload.branch),
        tickets: payload.tickets,
        reserve: false,
    };
    let result = run_explicit_claim(&state, request).await?;
    deliver_claim_notices(&state, &result.notified);
    match result.outcome {
        ClaimOutcome::Claimed {
            claim,
            taken,
            notes,
            warnings,
        } => {
            let mut body = json!({
                "outcome": if taken { "taken" } else { "claimed" },
                "claim": claim_json(&state, &claim.id)?,
                "notes": notes,
                "warnings": warnings,
            });
            add_worktree_naming(&state, kind, &claim.repo, &mut body);
            Ok((StatusCode::CREATED, Json(body)).into_response())
        }
        ClaimOutcome::AlreadyHeld { claim, notes } => {
            let mut body = json!({
                "outcome": "already_held",
                "claim": claim_json(&state, &claim.id)?,
                "notes": notes,
            });
            add_worktree_naming(&state, kind, &claim.repo, &mut body);
            Ok(Json(body).into_response())
        }
        outcome => Err(claim_failure(outcome)),
    }
}

/// Ticket claims tell `sm ticket --setup-worktree` where worktrees go.
fn add_worktree_naming(state: &AppState, kind: WorkKind, repo: &str, body: &mut Value) {
    if kind == WorkKind::Ticket {
        body["worktree_naming"] = worktrees::worktree_naming(&state.config, repo);
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct ReleaseClaimRequest {
    requester_session_id: String,
    kind: String,
    repo: String,
    number: i64,
}

pub(super) async fn release_claim(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(payload): Json<ReleaseClaimRequest>,
) -> Result<Json<Value>, ApiError> {
    ensure_session_allowed_from_parts(&state.config, &headers, Some(peer_addr), "/claims/release")?;
    ensure_core_writes_enabled(&state)?;
    let kind = parse_kind(&payload.kind)?;
    let repo = validated_repo(&payload.repo)?;
    let session_id = payload.requester_session_id.trim();
    let Some(claim) = work_claim_store(&state).release(session_id, &repo, payload.number, kind)?
    else {
        return Err(ApiError::Status {
            status: StatusCode::NOT_FOUND,
            detail: format!("You don't hold {} #{}.", kind.noun(), payload.number),
        });
    };
    Ok(Json(json!({ "claim": claim_json(&state, &claim.id)? })))
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct ListClaimsQuery {
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    active: Option<bool>,
}

pub(super) async fn list_claims(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ListClaimsQuery>,
    request: Request,
) -> Result<Json<Value>, ApiError> {
    ensure_owner_web_or_session_read(&state, &request)?;
    let active = query.active.unwrap_or(true);
    let store = work_claim_store(&state);
    let claims = match query
        .session
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(identifier) => {
            let session_id = resolve_session_or_registry_role(&state, identifier)?
                .map(|session| session.id)
                .unwrap_or_else(|| identifier.to_owned());
            store.claims_for_session(&session_id, active)?
        }
        None if active => store.active_claims()?,
        None => return Err(bad_request("active=false needs session=<id>")),
    };
    Ok(Json(json!({
        "claims": claims
            .iter()
            .map(|view| claim_view_json(&state.config, view))
            .collect::<Vec<_>>(),
    })))
}

/// The implicit PR claim after a Codex review request or a doc publish on a
/// PR (appendix E). Never fails the host command: a failure is logged and
/// the next sync's reconciliation records it. Returns the warning to print.
pub(super) fn record_implicit_pr_claim(
    state: &AppState,
    repo: &str,
    pr: i64,
    session_id: &str,
    source: ClaimSource,
) -> Option<String> {
    let result = (|| {
        let Some(session) = state.session_store.get_session(session_id)? else {
            return Ok(None);
        };
        let sessions = session_directory(state)?;
        work_claim_store(state).claim_implicit(repo, pr, &session_info(&session), source, &sessions)
    })();
    match result {
        Ok(Some(warnings)) if !warnings.is_empty() => Some(warnings.join("\n")),
        Ok(_) => None,
        Err(error) => {
            eprintln!(
                "implicit claim of {repo} PR #{pr} for {session_id} ({}) failed: {error:#}",
                source.as_str()
            );
            None
        }
    }
}

/// `sm spawn --ticket`: the claim, reserved under the new session's id.
pub(super) struct SpawnTicketReservation {
    pub claim_id: String,
    pub notes: Vec<String>,
    pub started_early: bool,
}

pub(super) struct SpawnTicket<'a> {
    pub session_id: &'a str,
    pub check_board: bool,
    pub start_blocked: bool,
    pub name: Option<&'a str>,
    pub parent: Option<&'a SessionRecord>,
    pub ticket: i64,
    pub repo: &'a str,
    pub worktree_path: Option<String>,
    pub branch: Option<String>,
}

pub(super) async fn reserve_spawn_ticket(
    state: &Arc<AppState>,
    spawn: SpawnTicket<'_>,
) -> Result<SpawnTicketReservation, ApiError> {
    let repo = validated_repo(spawn.repo)?;
    if spawn.ticket <= 0 {
        return Err(bad_request("ticket must be positive"));
    }
    let request = ClaimRequest {
        repo,
        number: spawn.ticket,
        kind: WorkKind::Ticket,
        claimant: SessionInfo {
            id: spawn.session_id.to_owned(),
            name: spawn
                .name
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or(spawn.session_id)
                .to_owned(),
            parent_session_id: spawn.parent.map(|parent| parent.id.clone()),
            state: HolderState::Working,
            stopped_at: None,
        },
        source: ClaimSource::Spawn,
        take: false,
        worktree_path: spawn.worktree_path,
        branch: spawn.branch,
        tickets: Vec::new(),
        reserve: true,
    };
    let (result, started_early) =
        run_explicit_claim_checked(state, request, spawn.check_board, spawn.start_blocked).await?;
    deliver_claim_notices(state, &result.notified);
    match result.outcome {
        ClaimOutcome::Claimed { claim, notes, .. } => Ok(SpawnTicketReservation {
            claim_id: claim.id,
            notes,
            started_early,
        }),
        ClaimOutcome::AlreadyHeld { .. } => Err(ApiError::Status {
            status: StatusCode::CONFLICT,
            detail: format!("Session {} already holds the ticket", spawn.session_id),
        }),
        outcome => Err(claim_failure(outcome)),
    }
}

pub(super) fn finish_spawn_ticket(
    state: &AppState,
    reservation: &SpawnTicketReservation,
    created: bool,
) -> Option<Value> {
    let store = work_claim_store(state);
    if created {
        let confirmed = session_directory(state)
            .and_then(|sessions| store.confirm_reservation(&reservation.claim_id, &sessions));
        match confirmed {
            Ok(notified) => deliver_claim_notices(state, &notified),
            // Recovery confirms it within minutes: the session exists.
            Err(error) => eprintln!(
                "spawn claim {} confirmation failed: {error:#}",
                reservation.claim_id
            ),
        }
        let claim = claim_json(state, &reservation.claim_id).ok()?;
        Some(json!({ "claim": claim, "notes": reservation.notes }))
    } else {
        if let Err(error) = store.delete_reservation(&reservation.claim_id) {
            eprintln!(
                "spawn claim {} cleanup failed: {error:#}",
                reservation.claim_id
            );
        }
        None
    }
}

/// Check B at task-complete (appendix F): marks the session's active claims
/// due before the response, then checks in the background. Never fails or
/// delays task-complete; a mark that fails is logged, and a check that fails
/// stays due for the next sync pass.
pub(super) fn schedule_check_b(state: &Arc<AppState>, session_id: &str) {
    let now = time::OffsetDateTime::now_utc();
    match work_claim_store(state).mark_check_b_due(session_id, now) {
        Ok(0) => return,
        Ok(_) => {}
        Err(error) => {
            eprintln!("Check B mark for {session_id} failed: {error:#}");
            return;
        }
    }
    let state = state.clone();
    let session_id = session_id.to_owned();
    tokio::spawn(async move {
        let task_state = state.clone();
        let result = tokio::task::spawn_blocking(move || {
            let sessions = session_directory(&task_state)?;
            let notified = work_claim_store(&task_state).run_check_b(
                &session_id,
                &sessions,
                task_state.work_item_source.as_ref(),
                time::OffsetDateTime::now_utc(),
            )?;
            deliver_claim_notices(&task_state, &notified);
            anyhow::Ok(())
        })
        .await;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!("{error:#}"),
            Err(error) => eprintln!("Check B task failed: {error}"),
        }
    });
}

/// Check C's inputs: every live session's persisted last activity and
/// whether the session feed shows it waiting on anything.
fn idle_sessions(state: &AppState) -> anyhow::Result<Vec<IdleSession>> {
    let feed = session_obligations(state).map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let waiting: BTreeSet<&str> = feed["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| {
            entry["waiting_on"]
                .as_array()
                .is_some_and(|waiting| !waiting.is_empty())
        })
        .filter_map(|entry| entry["session_id"].as_str())
        .collect();
    Ok(state
        .session_store
        .list_sessions(false)?
        .into_iter()
        .filter(|record| !is_retired(record) && !record.is_stopped())
        .map(|record| IdleSession {
            waiting: waiting.contains(record.id.as_str()),
            session_id: record.id,
            last_activity: record.last_activity,
        })
        .collect())
}

/// Startup and every sync pass: backfill once, settle old spawn
/// reservations, end claims of retired sessions, reconcile implicit claims,
/// fetch the tracked set from GitHub (appendices B, D, E), run the
/// open-work checks: A, any Check B still due, and C (appendix F), then
/// delete the worktrees retire left pending (appendix G).
pub(super) fn run_sync_pass(state: &AppState) -> anyhow::Result<()> {
    let store = work_claim_store(state);
    if !expand_home(&state.config.sm_send.db_path).exists() {
        return Ok(());
    }
    store.ensure_schema()?;
    let sessions = session_directory(state)?;
    store.backfill(&sessions)?;
    store.recover_reservations(&sessions)?;
    store.end_claims_of_retired_sessions(&sessions)?;
    store.reconcile_implicit(&sessions)?;
    let mut answered = BTreeSet::new();
    for (repo, numbers) in store.tracked_items()? {
        for chunk in numbers.chunks(MAX_ALIASES_PER_QUERY) {
            let fetched = state.work_item_source.fetch(&repo, chunk);
            match &fetched {
                Ok(batch) => answered.extend(batch.keys().map(|number| (repo.clone(), *number))),
                Err(error) => eprintln!("work claims sync of {repo} failed: {error}"),
            }
            store.record_fetch(&repo, chunk, &fetched)?;
        }
    }
    super::merge_holds::sync(state)?;
    super::docs::end_closed_pr_review_requests(state)?;
    if let Err(error) = super::docs::forward_review_replies(state) {
        eprintln!("doc review replies pass failed: {error:#}");
    }
    let now = time::OffsetDateTime::now_utc();
    let mut notified = store.run_check_a(&answered, &sessions, now)?;
    for session_id in store.sessions_due_check_b()? {
        match store.run_check_b(&session_id, &sessions, state.work_item_source.as_ref(), now) {
            Ok(sent) => notified.extend(sent),
            Err(error) => eprintln!("{error:#}"),
        }
    }
    // Waits end before Check C reads the feed, so an ended wait no longer
    // shields its seat in this pass.
    let jobs = super::agent_waits::ended_jobs(state, &store.open_waits()?);
    notified.extend(store.run_wait_endings(&answered, &jobs, &sessions, now)?);
    notified.extend(run_check_d(state, &store, &sessions, now));
    let idle = idle_sessions(state)?;
    notified.extend(store.run_check_c(
        &answered,
        &idle,
        &sessions,
        state.config.work_claims.idle_nudge(),
        now,
    )?);
    // The board shows an owner-pinned note in place of Stalled (sm#1851).
    let noted: BTreeSet<String> =
        crate::agent_notes::AgentNoteStore::new(expand_home(&state.config.sm_send.db_path))
            .all()?
            .into_keys()
            .collect();
    notified.extend(store.run_check_e(
        &idle,
        &noted,
        &sessions,
        std::time::Duration::from_secs(u64::from(state.config.board.stall_minutes) * 60),
        now,
    )?);
    notified.sort();
    notified.dedup();
    deliver_claim_notices(state, &notified);
    worktrees::run_cleanup_pass(state)?;
    Ok(())
}

/// Check D (#2605): each PR that merged recently is read once from GitHub.
/// Open P0/P1 findings go to the sessions whose claim ended with the merge,
/// or to the owner when none of them is live. A PR whose read fails is
/// retried next pass. Returns the sessions sent a message.
fn run_check_d(
    state: &AppState,
    store: &WorkClaimStore,
    sessions: &SessionDirectory,
    now: time::OffsetDateTime,
) -> Vec<String> {
    let Some(source) = state.review_findings_source.as_ref() else {
        return Vec::new();
    };
    let due = match store.merged_prs_due_findings_check(now) {
        Ok(due) => due,
        Err(error) => {
            eprintln!("merge findings check failed: {error:#}");
            return Vec::new();
        }
    };
    let mut notified = Vec::new();
    for (repo, pr) in due {
        let result = (|| -> anyhow::Result<Vec<String>> {
            let found = source
                .findings(&repo, pr)
                .map_err(|error| anyhow::anyhow!(error))?;
            let text = crate::work_claims::merge_findings::findings_check_text(pr, &found.open);
            let holders = if found.open.is_empty() {
                Vec::new()
            } else {
                store.merged_pr_holders(&repo, pr, sessions)?
            };
            if !found.open.is_empty() && holders.is_empty() {
                notify_owner_of_merged_findings(state, &repo, pr, &found)?;
            }
            store.record_findings_check(&repo, pr, &found.open, &text, &holders, now)
        })();
        match result {
            Ok(sent) => notified.extend(sent),
            Err(error) => eprintln!("merge findings check of {repo}#{pr} failed: {error:#}"),
        }
    }
    notified
}

/// The owner's copy of Check D when no holder is live; keyed, so a retry
/// after a failed record does not send it twice.
fn notify_owner_of_merged_findings(
    state: &AppState,
    repo: &str,
    pr: i64,
    found: &crate::review::findings::PrFindings,
) -> anyhow::Result<()> {
    use crate::owner_messages::{CreateOwnerMessage, NewOwnerMessage};
    let mut body = format!(
        "[PR #{pr}]({}) in {repo} merged with {} P0/P1 review finding{} nobody answered, and \
         the agent that held it is gone.\n",
        found.url,
        found.open.len(),
        if found.open.len() == 1 { "" } else { "s" }
    );
    for finding in &found.open {
        body.push_str(&format!(
            "\n- [{}]({})",
            crate::review::findings::finding_line(finding),
            finding.url
        ));
    }
    let result = messages::owner_message_store(state).create_once(
        NewOwnerMessage {
            human: state.config.owner_name.clone(),
            sender_session_id: "sm".into(),
            sender_session_name: "Session Manager".into(),
            title: format!("PR #{pr} merged with unanswered review findings"),
            body_markdown: body,
            blocking: false,
            blocked: false,
        },
        Some(&format!("merge-findings:{repo}#{pr}")),
    )?;
    match result {
        CreateOwnerMessage::Created(message) => {
            follows::notice_new_message(state, &message);
            Ok(())
        }
        // Retried next pass, while the merge is inside the check window.
        CreateOwnerMessage::UnreadCapReached => anyhow::bail!("owner unread message cap reached"),
    }
}

/// Schema at startup, then (live server only) the sync loop.
pub(super) fn init_work_claims(state: Arc<AppState>) {
    if expand_home(&state.config.sm_send.db_path).exists() {
        if let Err(error) = work_claim_store(&state).ensure_schema() {
            eprintln!("work claims schema initialization failed: {error:#}");
        }
    }
    if !state.config.rust_core.runtime_enabled {
        return;
    }
    super::agent_waits::spawn_job_wait_watcher(state.clone());
    let interval = state.config.work_claims.sync_interval();
    tokio::spawn(async move {
        loop {
            if state.shutdown().is_stopped() {
                return;
            }
            let pass_state = state.clone();
            match tokio::task::spawn_blocking(move || run_sync_pass(&pass_state)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => eprintln!("work claims sync pass failed: {error:#}"),
                Err(error) => eprintln!("work claims sync task failed: {error}"),
            }
            tokio::time::sleep(interval).await;
        }
    });
}

//! Context handoff over HTTP (sm#1651). Owner controls (Appendix I.1):
//! `GET/PUT /handoff-defaults` and `GET/PUT /sessions/{id}/handoff-policy`.
//! Execution (Appendices E-H): `POST /sessions/{id}/handoff`, starting the
//! successor when the agent's turn ends, and moving its work in order.

use super::*;
use crate::handoff::execute::{self, Brief, HandoffNote};
use crate::handoff::policy::{HandoffPhase, PolicyUpdate, MAX_DEFERRED_LAUNCH_RETRIES};
use crate::sessions::{
    HandoffAcceptOutcome, HandoffPolicyOutcome, HandoffWork, ReviewAsk, RollbackHandoffMode,
    SessionRuntimeLaunchRecord, SuccessorPlan,
};
use crate::work_claims::HandoffScope;

/// Header the `sm` client sends from inside a managed session.
pub(super) const SESSION_HEADER: &str = "x-sm-session";
const OWNER_ONLY: &str = "handoff policy is owner-only";

fn status(status: StatusCode, detail: impl Into<String>) -> ApiError {
    ApiError::Status {
        status,
        detail: detail.into(),
    }
}

/// Owner only: the usual session gate, then refuse anything that identifies
/// itself as an agent, then require a browser's `Origin` to match the host.
fn ensure_owner(
    state: &AppState,
    headers: &HeaderMap,
    peer_addr: SocketAddr,
    path: &str,
    body: Option<&Value>,
) -> Result<(), ApiError> {
    // These controls share the watch page's owner login, including a verified
    // Cloudflare browser assertion. Agent and Origin restrictions still apply.
    let mut request = Request::builder().uri(path).body(Body::empty()).unwrap();
    *request.headers_mut() = headers.clone();
    request.extensions_mut().insert(ConnectInfo(peer_addr));
    ensure_owner_page_read_allowed(state, &request)?;
    let from_agent = header_text(headers, SESSION_HEADER).is_some()
        || body.is_some_and(|body| body.get("requester_session_id").is_some());
    if from_agent {
        return Err(status(StatusCode::FORBIDDEN, OWNER_ONLY));
    }
    if let Some(origin) = header_text(headers, "origin") {
        let host =
            header_text(headers, "x-forwarded-host").or_else(|| header_text(headers, "host"));
        if !origin_matches_host(&origin, host.as_deref()) {
            return Err(status(StatusCode::FORBIDDEN, "Origin does not match host"));
        }
    }
    Ok(())
}

/// `https://sm.example.com` matches host `sm.example.com`. Non-browser
/// clients (the app, sm watch) send no Origin and skip this check.
pub(super) fn origin_matches_host(origin: &str, host: Option<&str>) -> bool {
    let Some(host) = host else {
        return false;
    };
    let Some((_, authority)) = origin.split_once("://") else {
        return false;
    };
    authority
        .trim_end_matches('/')
        .eq_ignore_ascii_case(host.trim())
}

/// Appendix C.3: a successful review request may ask its requester to hand
/// off. The ask rides in the response for the CLI to print; a failure to
/// evaluate it never fails the review request.
pub(super) fn add_review_handoff_ask(
    state: &AppState,
    requester_session_id: Option<&str>,
    ask: ReviewAsk<'_>,
    response: &mut Value,
) {
    let Some(requester) = requester_session_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return;
    };
    match state.session_store.review_handoff_ask(requester, ask) {
        Ok(Some(text)) => {
            response["handoff_ask"] = json!(text);
            match state.session_store.handoff_draft(requester) {
                Ok(draft) => response["handoff_draft"] = draft,
                Err(error) => eprintln!("handoff review draft: {error:#}"),
            }
        }
        Ok(None) => {}
        Err(error) => eprintln!("handoff ask for {requester} failed: {error:#}"),
    }
}

pub(super) async fn get_handoff_defaults(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    ensure_owner(&state, &headers, peer_addr, "/handoff-defaults", None)?;
    Ok(Json(state.session_store.handoff_defaults()?.to_json()))
}

/// Lanes, tickets and live agents whose handoff differs from the defaults (sm#2294).
pub(super) async fn get_handoff_overrides(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    ensure_owner(&state, &headers, peer_addr, "/handoff-overrides", None)?;
    Ok(Json(state.session_store.handoff_overrides_list()?))
}

pub(super) async fn put_handoff_defaults(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    ensure_owner(
        &state,
        &headers,
        peer_addr,
        "/handoff-defaults",
        Some(&body),
    )?;
    ensure_core_writes_enabled(&state)?;
    match state.session_store.update_handoff_defaults(&body)? {
        Ok(_) => Ok(Json(state.session_store.handoff_defaults()?.to_json())),
        Err(detail) => Err(status(StatusCode::BAD_REQUEST, detail)),
    }
}

pub(super) async fn get_handoff_policy(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    ensure_owner(
        &state,
        &headers,
        peer_addr,
        "/sessions/handoff-policy",
        None,
    )?;
    state
        .session_store
        .handoff_policy_view(&session_id)?
        .map(Json)
        .ok_or(ApiError::NotFound("Session not found"))
}

pub(super) async fn put_handoff_policy(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    ensure_owner(
        &state,
        &headers,
        peer_addr,
        "/sessions/handoff-policy",
        Some(&body),
    )?;
    ensure_core_writes_enabled(&state)?;
    let update =
        PolicyUpdate::parse(&body).map_err(|detail| status(StatusCode::BAD_REQUEST, detail))?;
    match state.session_store.update_handoff_policy(
        &session_id,
        &update,
        &state.config.owner_name,
    )? {
        HandoffPolicyOutcome::Updated(view) => Ok(Json(view)),
        HandoffPolicyOutcome::NotFound => Err(ApiError::NotFound("Session not found")),
        HandoffPolicyOutcome::Conflict(detail) => Err(status(StatusCode::CONFLICT, detail)),
    }
}

pub(super) async fn get_ticket_handoff_policy(
    state: State<Arc<AppState>>,
    peer: ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    path: Path<(String, String, i64)>,
) -> Result<Json<Value>, ApiError> {
    get_scoped_handoff_policy(HandoffScope::Ticket, state, peer, headers, path)
}

pub(super) async fn put_ticket_handoff_policy(
    state: State<Arc<AppState>>,
    peer: ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    path: Path<(String, String, i64)>,
    body: Json<Value>,
) -> Result<Json<Value>, ApiError> {
    put_scoped_handoff_policy(HandoffScope::Ticket, state, peer, headers, path, body)
}

/// A lane's override, keyed by its goal ticket (sm#2293).
pub(super) async fn get_lane_handoff_policy(
    state: State<Arc<AppState>>,
    peer: ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    path: Path<(String, String, i64)>,
) -> Result<Json<Value>, ApiError> {
    get_scoped_handoff_policy(HandoffScope::Lane, state, peer, headers, path)
}

pub(super) async fn put_lane_handoff_policy(
    state: State<Arc<AppState>>,
    peer: ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    path: Path<(String, String, i64)>,
    body: Json<Value>,
) -> Result<Json<Value>, ApiError> {
    put_scoped_handoff_policy(HandoffScope::Lane, state, peer, headers, path, body)
}

fn scope_route(scope: HandoffScope) -> &'static str {
    match scope {
        HandoffScope::Ticket => "/handoff-policy/ticket",
        HandoffScope::Lane => "/handoff-policy/lane",
    }
}

fn get_scoped_handoff_policy(
    scope: HandoffScope,
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((owner, repo, number)): Path<(String, String, i64)>,
) -> Result<Json<Value>, ApiError> {
    ensure_owner(&state, &headers, peer_addr, scope_route(scope), None)?;
    if number <= 0 || owner.is_empty() || repo.is_empty() {
        return Err(status(StatusCode::BAD_REQUEST, "invalid ticket"));
    }
    Ok(Json(state.session_store.scoped_handoff_policy_view(
        scope,
        &format!("{owner}/{repo}"),
        number,
    )?))
}

fn put_scoped_handoff_policy(
    scope: HandoffScope,
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    ensure_owner(&state, &headers, peer_addr, scope_route(scope), Some(&body))?;
    ensure_core_writes_enabled(&state)?;
    if number <= 0 || owner.is_empty() || repo.is_empty() {
        return Err(status(StatusCode::BAD_REQUEST, "invalid ticket"));
    }
    let update =
        PolicyUpdate::parse(&body).map_err(|detail| status(StatusCode::BAD_REQUEST, detail))?;
    match state.session_store.update_scoped_handoff_policy(
        scope,
        &format!("{owner}/{repo}"),
        number,
        &update,
    )? {
        Ok(view) => Ok(Json(view)),
        Err(detail) => Err(status(StatusCode::BAD_REQUEST, detail)),
    }
}

/// `sm handoff --link|--path` (Appendix E).
pub(super) async fn post_handoff(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    ensure_session_allowed_from_parts(
        &state.config,
        &headers,
        Some(peer_addr),
        &format!("/sessions/{session_id}/handoff"),
    )?;
    ensure_core_writes_enabled(&state)?;
    if body.get("file_path").is_some() {
        return Err(status(
            StatusCode::BAD_REQUEST,
            "sm handoff was updated; rerun sm handoff --path <file>",
        ));
    }
    let requester = body
        .get("requester_session_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let note = if body["resubmit"] == true {
        None
    } else {
        Some(
            HandoffNote::parse(body.get("note").unwrap_or(&Value::Null))
                .map_err(|detail| status(StatusCode::BAD_REQUEST, detail))?,
        )
    };
    let outcome = match note.as_ref() {
        Some(note) => state
            .session_store
            .accept_handoff(&session_id, requester, note)?,
        None => state
            .session_store
            .resubmit_handoff(&session_id, requester)?,
    };
    match outcome {
        HandoffAcceptOutcome::Accepted { ready } => {
            if ready {
                kick_handoff(state.clone(), session_id);
            }
            Ok(Json(json!({
                "status": "accepted",
                "message": execute::ACCEPTED_TEXT,
            })))
        }
        HandoffAcceptOutcome::Incomplete(missing) => Err(ApiError::StatusBody {
            status: StatusCode::CONFLICT,
            body: json!({"error":"incomplete","missing":missing,"message":incomplete_text(&missing, note.as_ref().and_then(|n|n.source_path.as_deref()))}),
        }),
        HandoffAcceptOutcome::Forbidden => Err(status(
            StatusCode::FORBIDDEN,
            "sm handoff is self-directed only",
        )),
        HandoffAcceptOutcome::NotFound => Err(ApiError::NotFound("Session not found")),
        HandoffAcceptOutcome::Conflict(detail) => Err(status(StatusCode::CONFLICT, detail)),
    }
}

fn incomplete_text(missing: &[String], path: Option<&str>) -> String {
    let command = path
        .map(|path| format!("sm handoff --path {path}"))
        .unwrap_or_else(|| "sm handoff".into());
    format!("Your note does not mention: {}.\nSay what the successor should do about each, then run `{command}` again.\n(Run it again unchanged to hand off anyway.)", missing.join(", "))
}

const SAME_LINE_ONLY: &str = "handoff notes are readable only within your own line of work";
fn ensure_note_access(
    state: &AppState,
    headers: &HeaderMap,
    peer: SocketAddr,
    id: &str,
) -> Result<(), ApiError> {
    if let Some(requester) =
        header_text(headers, SESSION_HEADER).or_else(|| header_text(headers, "x-sm-session-id"))
    {
        ensure_session_allowed_from_parts(
            &state.config,
            headers,
            Some(peer),
            &format!("/sessions/{id}/handoff-note"),
        )?;
        let line = state.session_store.handoff_line_id(&requester)?;
        if line.is_none() || line != state.session_store.handoff_line_id(id)? {
            return Err(status(StatusCode::FORBIDDEN, SAME_LINE_ONLY));
        }
        Ok(())
    } else {
        ensure_owner(state, headers, peer, "/sessions/handoff-note", None)
    }
}

pub(super) async fn get_handoff_draft(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    ensure_note_access(&state, &headers, peer, &id)?;
    ensure_core_writes_enabled(&state)?;
    if header_text(&headers, SESSION_HEADER).is_some_and(|requester| requester != id) {
        return Err(status(
            StatusCode::FORBIDDEN,
            "drafts are self-directed only",
        ));
    }
    if state.session_store.get_session(&id)?.is_none() {
        return Err(ApiError::NotFound("Session not found"));
    }
    let session = state.session_store.get_session(&id)?.unwrap();
    if session
        .handoff
        .as_ref()
        .is_some_and(|h| h["state"] == "failed" && h["note"]["kind"] == "stored")
    {
        let record = state.session_store.handoff_draft_record(&id)?;
        let path = record.as_ref().map_or_else(
            || {
                expand_home(&session.working_dir)
                    .join(".sm/handoff.md")
                    .display()
                    .to_string()
            },
            |(path, _)| path.clone(),
        );
        let sha = record.map(|(_, sha)| sha);
        return Ok(Json(json!({"path":path,"sha256":sha,"resubmit":true})));
    }
    Ok(Json(state.session_store.handoff_draft(&id)?))
}

#[derive(Default, Deserialize)]
pub(super) struct HandoffNoteQuery {
    #[serde(default)]
    line: Option<String>,
    #[serde(default)]
    own: Option<String>,
}

pub(super) async fn get_handoff_note(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<HandoffNoteQuery>,
) -> Result<Json<Value>, ApiError> {
    ensure_note_access(&state, &headers, peer, &id)?;
    if state.session_store.handoff_line_id(&id)?.is_none() {
        return Err(ApiError::NotFound("Session not found"));
    }
    Ok(Json(state.session_store.handoff_note_view(
        &id,
        query.line.as_deref() == Some("1"),
        query.own.as_deref() == Some("1"),
    )?))
}

pub(super) async fn post_handoff_source(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    ensure_note_access(&state, &headers, peer, &id)?;
    ensure_core_writes_enabled(&state)?;
    if header_text(&headers, SESSION_HEADER).is_some_and(|requester| requester != id) {
        return Err(status(
            StatusCode::FORBIDDEN,
            "source reports are self-directed only",
        ));
    }
    let removed = body["removed"]
        .as_bool()
        .ok_or_else(|| status(StatusCode::BAD_REQUEST, "removed must be boolean"))?;
    state
        .session_store
        .report_handoff_source(&id, removed, body["reason"].as_str())?;
    if body["draft_removed"] == true {
        state.session_store.remove_handoff_draft_record(&id)?;
    }
    Ok(Json(json!({"ok":true})))
}

/// Handoffs this process is driving, so the sweep never runs one twice.
fn running_handoffs() -> &'static std::sync::Mutex<BTreeSet<String>> {
    static RUNNING: std::sync::OnceLock<std::sync::Mutex<BTreeSet<String>>> =
        std::sync::OnceLock::new();
    RUNNING.get_or_init(Default::default)
}

/// Holds a predecessor id in [`running_handoffs`] until dropped.
struct RunningHandoff(String);

impl RunningHandoff {
    fn take(predecessor_id: &str) -> Option<Self> {
        let mut running = running_handoffs()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        running
            .insert(predecessor_id.to_owned())
            .then(|| Self(predecessor_id.to_owned()))
    }
}

impl Drop for RunningHandoff {
    fn drop(&mut self) {
        running_handoffs()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.0);
    }
}

/// F.1: the agent's turn ended (or had already ended). Starts the successor
/// in the background if the handoff is accepted and the agent is idle.
pub(super) fn kick_handoff(state: Arc<AppState>, session_id: String) {
    tokio::spawn(async move {
        if let Err(error) = run_handoff(state, &session_id).await {
            eprintln!("handoff of {session_id} failed: {error:#}");
        }
    });
}

/// Every two seconds: start accepted handoffs whose agent went idle (the
/// codex-fork and codex-app idle signals arrive here), resume transfers a
/// restart interrupted, and move messages that reached a predecessor after
/// its handoff. The Claude Stop hook and `sm handoff` itself kick
/// a handoff directly, so this is the backstop, not the fast path.
pub(super) fn spawn_handoff_sweeper(state: Arc<AppState>) {
    let maintenance_state = state.clone();
    tokio::spawn(async move {
        let mut daily = tokio::time::interval_at(
            // Leave the startup health/handover window outside the one-hour
            // serving requirement; a slow handover remains gated below.
            tokio::time::Instant::now() + Duration::from_secs(3660),
            Duration::from_secs(86400),
        );
        // Import legacy notes immediately; the first cold sweep waits an hour.
        let store = maintenance_state.session_store.clone();
        if let Err(error) = tokio::task::spawn_blocking(move || store.maintain_handoff_notes())
            .await
            .unwrap_or_else(|e| Err(e.into()))
        {
            eprintln!("handoff note maintenance: {error:#}");
        }
        loop {
            daily.tick().await;
            if maintenance_state.shutdown().is_stopped() {
                return;
            }
            let store = maintenance_state.session_store.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || {
                store.maintain_handoff_notes()?;
                store.sweep_cold_sessions_if_ready()?;
                Ok::<(), anyhow::Error>(())
            })
            .await
            .unwrap_or_else(|e| Err(e.into()))
            {
                eprintln!("handoff note maintenance: {error:#}");
            }
        }
    });
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(2));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            if state.shutdown().is_stopped() {
                return;
            }
            let sweep_state = state.clone();
            let work = tokio::task::spawn_blocking(move || {
                let state = sweep_state;
                match state.session_store.stranded_handoff_messages() {
                    Ok(stranded) => {
                        for (predecessor, successor) in stranded {
                            if let Err(error) = state
                                .session_store
                                .hand_off_pending_messages(&predecessor, &successor)
                            {
                                eprintln!(
                                    "moving late messages of {predecessor} failed: {error:#}"
                                );
                            }
                        }
                    }
                    Err(error) => eprintln!("handoff message sweep failed: {error:#}"),
                }
                state.session_store.pending_handoff_work()
            })
            .await
            .unwrap_or_else(|error| Err(error.into()));
            let work = match work {
                Ok(work) => work,
                Err(error) => {
                    eprintln!("handoff sweep failed: {error:#}");
                    continue;
                }
            };
            for item in work {
                let state = state.clone();
                match item {
                    HandoffWork::Start(session_id) => kick_handoff(state, session_id),
                    HandoffWork::Resume {
                        predecessor_id,
                        successor_id,
                    } => {
                        tokio::spawn(async move {
                            let Some(_running) = RunningHandoff::take(&predecessor_id) else {
                                return;
                            };
                            if let Err(error) =
                                complete_handoff(&state, &predecessor_id, &successor_id).await
                            {
                                eprintln!(
                                    "resuming the handoff of {predecessor_id} failed: {error:#}"
                                );
                            }
                        });
                    }
                    HandoffWork::RecoverFailed {
                        predecessor_id,
                        successor_id,
                    } => {
                        tokio::spawn(async move {
                            let Some(_running) = RunningHandoff::take(&predecessor_id) else {
                                return;
                            };
                            if let Err(error) = recover_failed_deferred_handoff(
                                &state,
                                &predecessor_id,
                                &successor_id,
                            )
                            .await
                            {
                                eprintln!(
                                    "recovering the failed handoff of {predecessor_id} -> {successor_id} failed: {error:#}"
                                );
                            }
                        });
                    }
                }
            }
        }
    });
}

/// Create the successor, move the work, then launch (Appendices F and G).
pub(super) async fn run_handoff(state: Arc<AppState>, predecessor_id: &str) -> anyhow::Result<()> {
    // Every Claude turn end lands here; most have no handoff to start, and
    // this read is served from the parsed-state cache.
    let accepted = state
        .session_store
        .get_session(predecessor_id)?
        .and_then(|session| session.handoff)
        .is_some_and(|record| record.get("state").and_then(Value::as_str) == Some("accepted"));
    if !accepted {
        return Ok(());
    }
    let Some(_running) = RunningHandoff::take(predecessor_id) else {
        return Ok(());
    };
    let (store, runtime, id) = (
        state.session_store.clone(),
        state.runtime(),
        predecessor_id.to_owned(),
    );
    if !tokio::task::spawn_blocking(move || store.opencode_handoff_ready(&id, &runtime)).await?? {
        return Ok(());
    }
    let Some(plan) = state.session_store.claim_handoff_start(predecessor_id)? else {
        return Ok(());
    };
    state
        .session_store
        .cleanup_handoff_before_spawn(predecessor_id)?;
    let successor = match create_successor(&state, &plan).await {
        Ok(successor) => successor,
        Err(error) => {
            state.session_store.fail_handoff(predecessor_id, &error)?;
            return Ok(());
        }
    };
    if successor.provider == "opencode" {
        state
            .session_store
            .record_opencode_handoff_successor(predecessor_id, &successor.id)?;
    }
    if !state
        .session_store
        .handoff_uses_launch_prompt(&successor.id)?
    {
        wait_for_successor_readiness(&state, &successor).await;
    }
    complete_handoff(&state, predecessor_id, &successor.id).await
}

/// A retired Auto PM seat at its handoff threshold must not be relaunched just
/// to receive one wake. Create and transfer to its successor directly, using
/// the ordinary handoff transfer table, while the predecessor stays retired.
pub(super) async fn start_retired_autopm_successor(
    state: &Arc<AppState>,
    predecessor: &SessionRecord,
) -> anyhow::Result<Option<SessionRecord>> {
    let note_path = predecessor
        .last_handoff_path
        .clone()
        .filter(|path| std::path::Path::new(path).is_absolute())
        .unwrap_or_else(|| {
            expand_home(&predecessor.working_dir)
                .join("docs/autopm/brief.md")
                .display()
                .to_string()
        });
    let note = HandoffNote {
        source: None,
        source_path: None,
        kind: crate::handoff::execute::NoteKind::Path,
        value: note_path,
    };
    let Some(plan) = state
        .session_store
        .claim_retired_handoff_start(&predecessor.id, &note)?
    else {
        return Ok(None);
    };
    let detached_worktree = match super::auto_retire::rebuild_retired_worktree(state, predecessor) {
        Ok(outcome) => outcome,
        Err(error) => {
            state
                .session_store
                .fail_handoff(&predecessor.id, &format!("{error:#}"))?;
            return Err(error);
        }
    };
    state
        .session_store
        .cleanup_handoff_before_spawn(&predecessor.id)?;
    let successor = match create_successor(state, &plan).await {
        Ok(successor) => successor,
        Err(error) => {
            state.session_store.fail_handoff(&predecessor.id, &error)?;
            return Err(anyhow::anyhow!(error));
        }
    };
    if !state
        .session_store
        .handoff_uses_launch_prompt(&successor.id)?
    {
        wait_for_successor_readiness(state, &successor).await;
    }
    let brief = move_work(state, &state.session_store, &predecessor.id, &successor.id)?;
    if let Err(error) = deliver_successor_brief(state, &predecessor.id, &successor.id, &brief).await
    {
        maybe_finalize_failed_deferred_handoff(state, &predecessor.id, &successor.id).await;
        return Err(error);
    }
    if let Some((branch, base)) = detached_worktree {
        let working_dir = expand_home(&predecessor.working_dir).display().to_string();
        let text = format!(
            "[sm] Branch {branch} is gone (merged and deleted), so your worktree {working_dir} \
             was rebuilt detached at {base}."
        );
        state.session_store.queue_handoff_notice(
            &predecessor.id,
            &successor.id,
            &text,
            &execute::detached_worktree_message_id(&predecessor.id),
            &[&successor.id, &predecessor.id],
        )?;
    }
    state
        .session_store
        .hand_off_pending_messages(&predecessor.id, &successor.id)?;
    state.session_store.finish_handoff(&predecessor.id)?;
    state.session_store.get_session(&successor.id)
}

async fn wait_for_successor_readiness(state: &Arc<AppState>, successor: &SessionRecord) {
    if !state.config.rust_core.runtime_enabled {
        return;
    }
    let runtime = state
        .runtime()
        .for_socket_name(successor.tmux_socket_name.as_deref());
    let (tmux_session, provider, store, successor_id) = (
        successor.tmux_session.clone(),
        successor.provider.clone(),
        state.session_store.clone(),
        successor.id.clone(),
    );
    let ready = tokio::task::spawn_blocking(move || {
        if provider == "opencode" {
            if store.opencode_http_ready(&successor_id)? {
                Ok(())
            } else {
                anyhow::bail!("Opencode successor is not ready")
            }
        } else {
            runtime.wait_for_initial_brief_readiness(&tmux_session, &provider)
        }
    })
    .await;
    if let Ok(Err(error)) = ready {
        eprintln!(
            "handoff successor {} not ready for its brief: {error:#}",
            successor.id
        );
    }
}

fn supports_handoff_launch_prompt(node: &str, provider: &str) -> bool {
    node == "primary" && matches!(provider, "claude" | "codex-fork" | "agy")
}

/// Atomic prompt transport, after every obligation store has transferred.
async fn deliver_successor_brief(
    state: &Arc<AppState>,
    predecessor_id: &str,
    successor_id: &str,
    brief: &PreparedBrief,
) -> anyhow::Result<()> {
    if !state
        .session_store
        .handoff_uses_launch_prompt(successor_id)?
    {
        return state.session_store.queue_handoff_notice(
            predecessor_id,
            successor_id,
            &brief.text,
            &execute::brief_message_id(predecessor_id),
            &[successor_id, predecessor_id],
        );
    }
    if let Some(status) = state
        .session_store
        .handoff_runtime_launch_status(successor_id)?
    {
        if status == "applied" {
            return Ok(());
        }
        anyhow::bail!(
            "handoff runtime launch is {status}; inspect retained diagnostics before recovery"
        );
    }
    let successor = state
        .session_store
        .get_session(successor_id)?
        .ok_or_else(|| anyhow::anyhow!("handoff successor disappeared"))?;
    let view = state
        .session_store
        .handoff_note_view(predecessor_id, false, false)?;
    let prompt = launch_prompt(&brief.ordinary, &view);
    let (prompt, intent_id, sha256) = accept_spawn_brief(
        state,
        Some(&prompt),
        SpawnBriefSource {
            kind: "stdin".into(),
            path: None,
        },
        successor.provider.clone(),
        successor.model.clone(),
        successor.reasoning_effort.clone(),
        successor.friendly_name.clone(),
        successor.parent_session_id.clone(),
        Some(successor.node.clone()),
        Some(successor.working_dir.clone()),
    )
    .map_err(|error| anyhow::anyhow!(api_error_reason(&error)))?;
    let payload = CreateCoreSessionRequest {
        provider: Some(successor.provider.clone()),
        working_dir: Some(successor.working_dir.clone()),
        model: successor.model.clone(),
        reasoning_effort: successor.reasoning_effort.clone(),
        initial_message: Some(prompt),
        spawn_brief: Some(SpawnBriefBinding { intent_id, sha256 }),
        started_by_sm: true,
        ..Default::default()
    };
    let (store, runtime, id) = (
        state.session_store.clone(),
        state
            .runtime()
            .for_socket_name(successor.tmux_socket_name.as_deref()),
        successor_id.to_owned(),
    );
    tokio::task::spawn_blocking(move || {
        store.start_handoff_session_runtime(&id, payload, &runtime)
    })
    .await??;
    Ok(())
}

fn launch_prompt(ordinary: &str, view: &Value) -> String {
    let mut lines = ordinary
        .lines()
        .filter(|line| {
            !line.starts_with("Handoff note: ")
                && *line != "Read the handoff note first, then continue the work."
        })
        .map(str::to_owned)
        .collect::<Vec<_>>();
    lines.push(String::new());
    for note in view["notes"].as_array().into_iter().flatten() {
        lines.push(format!(
            "=== Handoff note from {} ({}), {} ===\n{}",
            note["session"]["name"].as_str().unwrap_or_default(),
            note["session"]["id"].as_str().unwrap_or_default(),
            note["created_at"].as_str().unwrap_or_default(),
            note["url"]
                .as_str()
                .map(|url| format!("Read it first: {url}"))
                .unwrap_or_else(|| note["text"]
                    .as_str()
                    .unwrap_or("Handoff note (file no longer exists)")
                    .to_owned()),
        ));
    }
    // Reuse the CLI's message formatting, keeping note bytes untouched.
    let mut messages = view.clone();
    messages["notes"] = json!([]);
    messages["line_note_count"] = json!(0);
    let text = crate::sessions::handoff_notes::render_notes(&messages);
    if !text.is_empty() {
        lines.push(format!("\n{text}"));
    }
    lines.push("\n=== End of handoff ===".into());
    if view["line_note_count"].as_u64().unwrap_or(0) > 1 {
        lines.push("Earlier notes in this line: sm handoff show --line".into());
    }
    lines.push("Start from the note's next steps.".into());
    lines.join("\n")
}

/// F.2: the same provider, model, effort, worktree, machine and parent,
/// through the core create path. Local prompt-capable providers defer runtime
/// startup until after the transfer. The error is the D.6 reason.
async fn create_successor(
    state: &Arc<AppState>,
    plan: &SuccessorPlan,
) -> Result<SessionRecord, String> {
    let payload = CreateCoreSessionRequest {
        id: None,
        name: Some(plan.successor_name.clone()),
        working_dir: Some(plan.working_dir.clone()),
        provider: Some(plan.provider.clone()),
        parent_session_id: plan.parent_session_id.clone(),
        node: Some(plan.node.clone()),
        initial_message: None,
        model: plan.model.clone(),
        reasoning_effort: plan.reasoning_effort.clone(),
        wait: None,
        max_wait_seconds: None,
        spawn_prompt_source: None,
        spawn_brief: None,
        started_by_sm: true,
    };
    let log_dir = state.config.rust_core.log_dir.as_deref().map(expand_home);
    let created = if state.config.rust_core.runtime_enabled {
        if supports_handoff_launch_prompt(&plan.node, &plan.provider) {
            ensure_core_runtime_provider_supported(&payload)
                .and_then(|()| ensure_core_runtime_request_node_supported(state, &payload))
                .map_err(|error| api_error_reason(&error))?;
            return state
                .session_store
                .create_handoff_session_record(
                    payload,
                    log_dir,
                    &plan.predecessor_id,
                    state.runtime().socket_name(),
                )
                .map_err(|error| format!("{error:#}"));
        }
        if plan.provider == "opencode" {
            ensure_core_runtime_request_node_supported(state, &payload)
                .map_err(|e| api_error_reason(&e))?;
            let (store, runtime, predecessor) = (
                state.session_store.clone(),
                state.runtime(),
                plan.predecessor_id.clone(),
            );
            return tokio::task::spawn_blocking(move || {
                store.create_opencode_handoff_successor(payload, log_dir, &runtime, &predecessor)
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("{e:#}"));
        }
        match ensure_core_runtime_provider_supported(&payload)
            .and_then(|()| ensure_core_runtime_request_node_supported(state, &payload))
        {
            Ok(()) => create_runtime_core_session(state.clone(), payload, log_dir).await,
            Err(error) => Err(error),
        }
    } else {
        state
            .session_store
            .create_core_session(payload, log_dir)
            .map_err(ApiError::Internal)
    };
    created.map_err(|error| api_error_reason(&error))
}

fn api_error_reason(error: &ApiError) -> String {
    match error {
        ApiError::Internal(error) => format!("{error:#}"),
        ApiError::NotFound(detail) => (*detail).to_owned(),
        ApiError::Status { detail, .. } => detail.clone(),
        ApiError::StatusBody { body, .. } => body.to_string(),
        ApiError::Auth { detail, .. } => (*detail).to_owned(),
    }
}

/// Check whether a deferred handoff already has a non-applied launch record
/// before touching any work stores. Returns `Ok(true)` when a failed launch was
/// handled (scheduled for backoff retry, rolled back, or marked fail-closed),
/// `Ok(false)` when `complete_handoff` should proceed (fresh launch or due
/// retry superseded), or `Err` when a launch is still in-flight.
async fn resolve_existing_deferred_launch(
    state: &Arc<AppState>,
    predecessor_id: &str,
    successor_id: &str,
) -> anyhow::Result<bool> {
    if !state
        .session_store
        .handoff_uses_launch_prompt(successor_id)?
    {
        return Ok(false);
    }
    let Some(launch) = state
        .session_store
        .handoff_runtime_launch_record(successor_id)?
    else {
        return Ok(false);
    };
    if launch.status == "applied" {
        return Ok(false);
    }
    if launch.status == "failed" {
        return handle_failed_deferred_handoff_launch(
            state,
            predecessor_id,
            successor_id,
            &launch,
            true,
        )
        .await;
    }
    anyhow::bail!(
        "handoff runtime launch is {}; inspect retained diagnostics before recovery",
        launch.status
    );
}

async fn maybe_finalize_failed_deferred_handoff(
    state: &Arc<AppState>,
    predecessor_id: &str,
    successor_id: &str,
) {
    let launch = match state
        .session_store
        .handoff_uses_launch_prompt(successor_id)
        .and_then(|deferred| {
            if deferred {
                state
                    .session_store
                    .handoff_runtime_launch_record(successor_id)
            } else {
                Ok(None)
            }
        }) {
        Ok(Some(launch)) if launch.status == "failed" => launch,
        Ok(_) => return,
        Err(error) => {
            eprintln!(
                "checking failed handoff launch of {predecessor_id} -> {successor_id} failed: {error:#}"
            );
            return;
        }
    };
    if let Err(error) =
        handle_failed_deferred_handoff_launch(state, predecessor_id, successor_id, &launch, false)
            .await
    {
        eprintln!(
            "finalizing failed handoff of {predecessor_id} -> {successor_id} failed: {error:#}"
        );
    }
}

/// Decide the next action for a `failed` deferred launch in `transferring`:
/// - Not provably unsubmitted -> fail closed (retain successor & obligations).
/// - Provably unsubmitted + predecessor took new turns -> rollback + fresh re-ask.
/// - Provably unsubmitted + retries exhausted (or predecessor manually stopped)
///   -> rollback + `failed` + D.6.
/// - Provably unsubmitted + eligible for retry -> schedule durable backoff, or
///   supersede & return `Ok(false)` once the backoff window has elapsed.
async fn handle_failed_deferred_handoff_launch(
    state: &Arc<AppState>,
    predecessor_id: &str,
    successor_id: &str,
    launch: &SessionRuntimeLaunchRecord,
    allow_immediate_supersede: bool,
) -> anyhow::Result<bool> {
    handle_failed_deferred_handoff_launch_with_runtime(
        state,
        predecessor_id,
        successor_id,
        launch,
        allow_immediate_supersede,
        state.runtime(),
    )
    .await
}

async fn handle_failed_deferred_handoff_launch_with_runtime(
    state: &Arc<AppState>,
    predecessor_id: &str,
    successor_id: &str,
    launch: &SessionRuntimeLaunchRecord,
    allow_immediate_supersede: bool,
    runtime: crate::runtime::TmuxRuntime,
) -> anyhow::Result<bool> {
    let reason = launch
        .failure_reason
        .as_deref()
        .unwrap_or("successor runtime launch failed")
        .to_owned();
    let (task_state, pred, succ, launch) = (
        state.clone(),
        predecessor_id.to_owned(),
        successor_id.to_owned(),
        launch.clone(),
    );
    tokio::task::spawn_blocking(move || {
        let store = &task_state.session_store;
        let Some(pred_state) = store.handoff_predecessor_recovery_state(&pred, &succ)? else {
            return Ok(true);
        };
        let succ_resume_id = store
            .get_session(&succ)?
            .and_then(|session| session.provider_resume_id);
        let provably_unsubmitted = store.deferred_handoff_launch_provably_unsubmitted(
            &launch,
            succ_resume_id.as_deref(),
            &runtime,
        );
        if !provably_unsubmitted {
            store.fail_handoff_after_launch_failure(&pred, &succ, &reason, Some(&launch.id))?;
            return Ok(true);
        }
        if !pred_state.stopped && pred_state.took_new_turn {
            rollback_handoff_work_with_mode(
                &task_state,
                store,
                &pred,
                &succ,
                &reason,
                RollbackHandoffMode::ResetAndReask,
            )?;
            return Ok(true);
        }
        if (pred_state.stopped && !pred_state.auto_retired)
            || pred_state.record.launch_retry_count >= MAX_DEFERRED_LAUNCH_RETRIES
            || pred_state.superseded_count >= MAX_DEFERRED_LAUNCH_RETRIES as usize
        {
            rollback_handoff_work_with_mode(
                &task_state,
                store,
                &pred,
                &succ,
                &reason,
                RollbackHandoffMode::FailAndNotify,
            )?;
            return Ok(true);
        }
        if let Some(retry_at) = pred_state.record.next_retry_at.as_deref() {
            let still_waiting = time::OffsetDateTime::parse(
                retry_at.trim(),
                &time::format_description::well_known::Rfc3339,
            )
            .is_ok_and(|at| time::OffsetDateTime::now_utc() < at);
            if !allow_immediate_supersede || still_waiting {
                return Ok(true);
            }
            if store.supersede_unsubmitted_handoff_launch_for_retry(
                &pred, &succ, &launch.id, &runtime,
            )? {
                return Ok(false);
            }
            return Ok(true);
        }
        if store
            .schedule_deferred_handoff_retry(&pred, &succ, &reason)?
            .is_some()
        {
            return Ok(true);
        }
        // State changed (e.g. predecessor resumed or retries hit cap); let the
        // next sweep observe the updated state cleanly.
        Ok(true)
    })
    .await?
}

/// Auto-recover an already-`failed` deferred handoff that still retains a dead
/// successor (for example, a stranded pre-fix failure like `tsurugi-h2 -> h3`).
/// If the failed launch is provably unsubmitted, rolls back remaining
/// obligations, retires the dead successor, clears `successor_session_id`, and
/// resets/re-asks a live predecessor for a fresh handoff note. Otherwise marks
/// the launch checked so the sweeper does not re-probe it.
async fn recover_failed_deferred_handoff(
    state: &Arc<AppState>,
    predecessor_id: &str,
    successor_id: &str,
) -> anyhow::Result<()> {
    recover_failed_deferred_handoff_with_runtime(
        state,
        predecessor_id,
        successor_id,
        state.runtime(),
    )
    .await
}

async fn recover_failed_deferred_handoff_with_runtime(
    state: &Arc<AppState>,
    predecessor_id: &str,
    successor_id: &str,
    runtime: crate::runtime::TmuxRuntime,
) -> anyhow::Result<()> {
    if !state
        .session_store
        .handoff_uses_launch_prompt(successor_id)?
    {
        return Ok(());
    }
    let Some(launch) = state
        .session_store
        .handoff_runtime_launch_record(successor_id)?
    else {
        return Ok(());
    };
    if launch.status != "failed" {
        return Ok(());
    }
    let reason = launch
        .failure_reason
        .as_deref()
        .unwrap_or("successor runtime launch failed")
        .to_owned();
    let (task_state, pred, succ) = (
        state.clone(),
        predecessor_id.to_owned(),
        successor_id.to_owned(),
    );
    tokio::task::spawn_blocking(move || {
        let store = &task_state.session_store;
        let Some(pred_state) = store.handoff_predecessor_recovery_state(&pred, &succ)? else {
            return Ok(());
        };
        if pred_state.record.state != HandoffPhase::Failed
            || pred_state.record.successor_session_id.as_deref() != Some(succ.as_str())
        {
            return Ok(());
        }
        if pred_state.stopped && !pred_state.auto_retired {
            return Ok(());
        }
        let succ_resume_id = store
            .get_session(&succ)?
            .and_then(|session| session.provider_resume_id);
        let provably_unsubmitted = store.deferred_handoff_launch_provably_unsubmitted(
            &launch,
            succ_resume_id.as_deref(),
            &runtime,
        );
        if !provably_unsubmitted {
            store.mark_failed_handoff_recovery_checked(&pred, &succ, &launch.id)?;
            return Ok(());
        }
        let mode = if pred_state.auto_retired {
            RollbackHandoffMode::FailAndNotify
        } else {
            RollbackHandoffMode::ResetAndReask
        };
        rollback_handoff_work_with_mode(&task_state, store, &pred, &succ, &reason, mode)
    })
    .await?
}

/// Reverse `move_work` for a deferred handoff whose launch failed strictly
/// before brief acceptance with teardown/absence confirmed. Every SQLite update
/// is `WHERE <column> = successor`, so repeating after a crash is harmless; the
/// JSON state flip runs last.
fn rollback_handoff_work_with_mode(
    state: &AppState,
    store: &SessionStore,
    predecessor_id: &str,
    successor_id: &str,
    error: &str,
    mode: RollbackHandoffMode,
) -> anyhow::Result<()> {
    let predecessor_name = store
        .get_session(predecessor_id)?
        .map(|session| {
            session
                .friendly_name
                .clone()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or(session.name)
        })
        .unwrap_or_else(|| predecessor_id.to_owned());
    let db_path = expand_home(&state.config.sm_send.db_path);
    let claims = claims::work_claim_store(state);
    claims.hand_off(successor_id, predecessor_id, &predecessor_name)?;
    let queue = RetainedQueueStore::new(db_path);
    queue.hand_off_rows(successor_id, predecessor_id)?;
    if let Some(artifacts) = &state.managed_artifacts {
        artifacts.hand_off_building(successor_id, predecessor_id, &predecessor_name)?;
    }
    let queue_dir = expand_home(&state.config.queue_runner_state_dir().to_string_lossy());
    RetainedQueueStore::hand_off_queue_jobs(&queue_dir, successor_id, predecessor_id)?;
    docs::owner_doc_store(state).rollback_hand_off(
        successor_id,
        predecessor_id,
        &predecessor_name,
    )?;
    messages::owner_message_store(state).hand_off_assignments(successor_id, predecessor_id)?;
    crate::owner_push::OwnerPushStore::new(crate::owner_push::push_db_path(&state.config))
        .hand_off_follows(successor_id, predecessor_id, &predecessor_name)?;
    queue.rollback_handoff_messages(successor_id, predecessor_id)?;
    store.rollback_handoff_json_with_mode(
        predecessor_id,
        successor_id,
        error,
        mode,
        &state.config.owner_name,
    )?;
    super::board::request_recompute(state);
    Ok(())
}

/// G steps 1-6. Every step is safe to repeat, so a restart resumes here.
async fn complete_handoff(
    state: &Arc<AppState>,
    predecessor_id: &str,
    successor_id: &str,
) -> anyhow::Result<()> {
    let (store, runtime, id) = (
        state.session_store.clone(),
        state.runtime(),
        predecessor_id.to_owned(),
    );
    if !tokio::task::spawn_blocking(move || store.opencode_handoff_ready(&id, &runtime)).await?? {
        let (store, runtime, pred, succ) = (
            state.session_store.clone(),
            state.runtime(),
            predecessor_id.to_owned(),
            successor_id.to_owned(),
        );
        tokio::task::spawn_blocking(move || {
            store.cleanup_failed_opencode_handoff(&pred, &succ, &runtime)
        })
        .await??;
        return Ok(());
    }
    if resolve_existing_deferred_launch(state, predecessor_id, successor_id).await? {
        return Ok(());
    }
    let store = state.session_store.clone();
    let (pred, succ) = (predecessor_id.to_owned(), successor_id.to_owned());
    let task_state = state.clone();
    let brief = tokio::task::spawn_blocking(move || {
        store.with_opencode_handoff_transfer(&pred, &task_state.runtime(), || {
            move_work(&task_state, &store, &pred, &succ)
        })
    })
    .await??;
    // Step 3: the successor never acts before it holds the work, and reads
    // the brief before any message it inherits.
    if let Err(error) = deliver_successor_brief(state, predecessor_id, successor_id, &brief).await {
        maybe_finalize_failed_deferred_handoff(state, predecessor_id, successor_id).await;
        return Err(error);
    }
    state
        .session_store
        .hand_off_pending_messages(predecessor_id, successor_id)?;
    // Step 4. Sends resolve to the successor once the predecessor has
    // stopped; anything that reached it before then moves now.
    if state
        .session_store
        .get_session(predecessor_id)?
        .is_none_or(|predecessor| !predecessor.auto_retired())
    {
        retire_predecessor(state, predecessor_id, successor_id).await?;
    }
    state
        .session_store
        .hand_off_pending_messages(predecessor_id, successor_id)?;
    // Steps 5 (leftover asks) and 6.
    state.session_store.finish_handoff(predecessor_id)
}

struct PreparedBrief {
    ordinary: String,
    text: String,
}

/// G steps 1 and 2: lineage, then every row of the transfer table. Returns
/// the brief, built from what the successor now holds.
fn move_work(
    state: &AppState,
    store: &SessionStore,
    predecessor_id: &str,
    successor_id: &str,
) -> anyhow::Result<PreparedBrief> {
    // Retired Auto PM handoffs can restart before their retired claims reopen.
    if let Some(predecessor) = store.get_session(predecessor_id)? {
        if predecessor.auto_retired() {
            if let Some(retired_at) = predecessor.completed_at.as_deref() {
                claims::work_claim_store(state)
                    .reopen_retired_claims(predecessor_id, retired_at)?;
            }
        }
    }
    store.transfer_handoff_json(predecessor_id, successor_id)?;
    let successor_name = store
        .get_session(successor_id)?
        .map(|session| {
            session
                .friendly_name
                .clone()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or(session.name)
        })
        .unwrap_or_else(|| successor_id.to_owned());
    let db_path = expand_home(&state.config.sm_send.db_path);
    let claims = claims::work_claim_store(state);
    claims.hand_off(predecessor_id, successor_id, &successor_name)?;
    let queue = RetainedQueueStore::new(db_path.clone());
    queue.hand_off_rows(predecessor_id, successor_id)?;
    if let Some(artifacts) = &state.managed_artifacts {
        artifacts.hand_off_building(predecessor_id, successor_id, &successor_name)?;
    }
    let queue_dir = expand_home(&state.config.queue_runner_state_dir().to_string_lossy());
    RetainedQueueStore::hand_off_queue_jobs(&queue_dir, predecessor_id, successor_id)?;
    docs::owner_doc_store(state).hand_off(predecessor_id, successor_id, &successor_name)?;
    messages::owner_message_store(state).hand_off_assignments(predecessor_id, successor_id)?;
    crate::owner_push::OwnerPushStore::new(crate::owner_push::push_db_path(&state.config))
        .hand_off_follows(predecessor_id, successor_id, &successor_name)?;

    if store.handoff_uses_launch_prompt(successor_id)? {
        // Retarget pending input without draining it: the successor is still
        // stopped, and its first input must be the atomic launch prompt.
        queue.hand_off_messages(predecessor_id, successor_id)?;
    }
    let facts = store.handoff_facts(predecessor_id, successor_id)?;
    let held = claims.claims_for_session(successor_id, true)?;
    let branch = held.iter().find_map(|view| view.claim.branch.clone());
    let mut pending = queue.handoff_pending_items(successor_id)?;
    pending.extend(RetainedQueueStore::handoff_queue_job_items(
        &queue_dir,
        successor_id,
    )?);
    let brief = Brief {
        predecessor_name: facts.predecessor_name.clone(),
        predecessor_id: predecessor_id.to_owned(),
        percent: facts.percent,
        note: facts.note.clone(),
        working_dir: facts.working_dir.clone(),
        branch,
        claims: store.handoff_claims_text(successor_id),
        roles: facts.roles.clone(),
        pending,
        children: facts.children.clone(),
        original_brief: facts.original_brief.clone(),
    };
    Ok(PreparedBrief {
        ordinary: brief.text(),
        text: brief
            .text()
            .replace(
                &format!("Handoff note: {}", facts.note),
                &crate::sessions::handoff_notes::fallback_brief(&state.config.owner_name),
            )
            .replace(
                "Read the handoff note first, then continue the work.",
                "Run `sm handoff show`, then continue the work.",
            ),
    })
}

/// H.1: server-driven retire, which root protection does not block. The
/// claims have moved, so retire ends none and worktree cleanup finds none.
async fn retire_predecessor(
    state: &Arc<AppState>,
    predecessor_id: &str,
    successor_id: &str,
) -> anyhow::Result<()> {
    let authority = RetireAuthority::handoff(successor_id);
    let task_state = state.clone();
    let pred = predecessor_id.to_owned();
    let outcome = tokio::task::spawn_blocking(move || {
        if task_state.config.rust_core.runtime_enabled {
            let runtime = task_state.runtime();
            task_state
                .session_store
                .retire_core_session_with_runtime_authorized(&pred, authority, None, &runtime)
        } else {
            task_state
                .session_store
                .retire_core_session_authorized(&pred, authority, None)
        }
    })
    .await??;
    match outcome {
        CoreRetireOutcome::Retired(_) | CoreRetireOutcome::NotFound => {}
        other => anyhow::bail!("retiring {predecessor_id} after its handoff: {other:?}"),
    }
    if let Err(error) = teardown_btw_requests_for_session(state, predecessor_id) {
        eprintln!("handed off {predecessor_id} but BTW teardown failed: {error:#}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn deferred_handoff_restart_transfers_before_attempting_atomic_launch() {
        let root = std::env::temp_dir().join(format!(
            "sm-handoff-launch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let state_file = root.join("sessions.json");
        std::fs::write(
            &state_file,
            json!({"sessions":[
                {"id":"pred2342", "name":"worker", "provider":"claude", "working_dir":root,
                 "tmux_session":"pred2342", "status":"idle", "node":"primary",
             "created_at":"2026-10-18T00:00:00Z", "last_activity":"2026-10-18T00:00:00Z"},
                {"id":"child2342", "name":"child", "provider":"claude", "working_dir":root,
                 "tmux_session":"child2342", "status":"running", "parent_session_id":"pred2342",
             "created_at":"2026-10-18T00:00:00Z", "last_activity":"2026-10-18T00:00:00Z"}
            ]})
            .to_string(),
        )
        .unwrap();
        let mut config = AppConfig::default();
        config.paths.state_file = state_file.display().to_string();
        config.sm_send.db_path = root.join("queue.db").display().to_string();
        config.rust_core.fixture_writes_enabled = true;
        config.rust_core.runtime_enabled = false;
        let state = Arc::new(AppState::new(config.clone()));
        let note = HandoffNote {
            kind: crate::handoff::execute::NoteKind::Text,
            value: "Continue child2342; preserve `$(literal)` exactly.".into(),
            source: Some("file".into()),
            source_path: None,
        };
        state
            .session_store
            .accept_handoff("pred2342", "pred2342", &note)
            .unwrap();
        state
            .session_store
            .claim_handoff_start("pred2342")
            .unwrap()
            .unwrap();
        // Missing working directory rejects runtime creation, after the launch
        // ledger is written. A private socket keeps this away from live tmux.
        let successor = state
            .session_store
            .create_handoff_session_record(
                CreateCoreSessionRequest {
                    provider: Some("claude".into()),
                    working_dir: Some(root.join("missing").display().to_string()),
                    ..Default::default()
                },
                Some(root.clone()),
                "pred2342",
                Some(&format!("sm-2342-{}", std::process::id())),
            )
            .unwrap();
        assert_eq!(
            state
                .session_store
                .get_session("child2342")
                .unwrap()
                .unwrap()
                .parent_session_id
                .as_deref(),
            Some("pred2342")
        );
        state
            .session_store
            .queue_handoff_notice(
                "pred2342",
                "pred2342",
                "Inherited input",
                "pending2342",
                &[],
            )
            .unwrap();
        drop(state);
        let state = Arc::new(AppState::new(config));
        assert!(state
            .session_store
            .pending_handoff_work()
            .unwrap()
            .contains(&HandoffWork::Resume {
                predecessor_id: "pred2342".into(),
                successor_id: successor.id.clone()
            }));
        assert!(complete_handoff(&state, "pred2342", &successor.id)
            .await
            .is_err());
        let raw: Value =
            serde_json::from_str(&std::fs::read_to_string(&state_file).unwrap()).unwrap();
        let launch = &raw["session_runtime_launches"][0];
        assert_eq!(launch["session_id"], successor.id);
        assert_eq!(launch["force_initial_prompt_stdin"], true);
        // No tmux server answers on the private socket, so absence is unproven
        // and the launch stays fail-closed (no rollback, no replay).
        assert!(launch["unsubmitted_teardown_confirmed"].is_null());
        let prompt = launch["initial_message"].as_str().unwrap();
        assert!(prompt.contains("Children: child (child2342)"), "{prompt}");
        assert!(prompt.contains(&note.value));
        let artifact = &raw["spawn_launch_intents"][0]["artifact"];
        assert_eq!(
            std::fs::read_to_string(artifact["path"].as_str().unwrap()).unwrap(),
            prompt
        );
        let queue_store = RetainedQueueStore::new(expand_home(&state.config.sm_send.db_path));
        let queued = queue_store
            .pending_messages_for_target(&successor.id, 20)
            .unwrap();
        assert!(queued
            .iter()
            .any(|message| message.text == "Inherited input"));
        assert!(!queued
            .iter()
            .any(|message| message.id == execute::brief_message_id("pred2342")));
        assert_eq!(
            state
                .session_store
                .get_session("child2342")
                .unwrap()
                .unwrap()
                .parent_session_id
                .as_deref(),
            Some(successor.id.as_str())
        );
        let pred = state
            .session_store
            .get_session("pred2342")
            .unwrap()
            .unwrap();
        assert_eq!(
            pred.handoff
                .as_ref()
                .and_then(|h| h.get("state"))
                .and_then(Value::as_str),
            Some("failed")
        );
        assert!(state
            .session_store
            .get_session(&successor.id)
            .unwrap()
            .unwrap()
            .is_stopped());
        assert!(state
            .session_store
            .pending_handoff_work()
            .unwrap()
            .is_empty());
        assert_eq!(raw["session_runtime_launches"].as_array().unwrap().len(), 1);
        assert_eq!(raw["spawn_launch_intents"].as_array().unwrap().len(), 1);
        assert!(matches!(
            state
                .session_store
                .resubmit_handoff("pred2342", "pred2342")
                .unwrap(),
            HandoffAcceptOutcome::Conflict(_)
        ));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn pre_submission_deferred_handoff_failure_with_confirmed_absence_rolls_back_work() {
        let root = std::env::temp_dir().join(format!(
            "sm-handoff-rollback-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let state_file = root.join("sessions.json");
        std::fs::write(
            &state_file,
            json!({"sessions":[
                {"id":"pred2761rb", "name":"worker", "provider":"agy", "working_dir":root,
                 "tmux_session":"pred2761rb", "status":"idle", "node":"primary",
                 "context_monitor_enabled": true, "context_monitor_notify": "pred2761rb",
                 "created_at":"2026-12-07T00:00:00Z", "last_activity":"2026-12-07T00:00:00Z"},
                {"id":"child2761rb", "name":"child", "provider":"agy", "working_dir":root,
                 "tmux_session":"child2761rb", "status":"running", "parent_session_id":"pred2761rb",
                 "created_at":"2026-12-07T00:00:00Z", "last_activity":"2026-12-07T00:00:00Z"}
            ]})
            .to_string(),
        )
        .unwrap();
        let mut config = AppConfig::default();
        config.paths.state_file = state_file.display().to_string();
        config.sm_send.db_path = root.join("queue.db").display().to_string();
        config.rust_core.fixture_writes_enabled = true;
        config.rust_core.runtime_enabled = false;
        let state = Arc::new(AppState::new(config));
        let note = HandoffNote {
            kind: crate::handoff::execute::NoteKind::Text,
            value: "Continue child2761rb.".into(),
            source: Some("file".into()),
            source_path: None,
        };
        state
            .session_store
            .accept_handoff("pred2761rb", "pred2761rb", &note)
            .unwrap();
        state
            .session_store
            .claim_handoff_start("pred2761rb")
            .unwrap()
            .unwrap();
        let successor = state
            .session_store
            .create_handoff_session_record(
                CreateCoreSessionRequest {
                    provider: Some("agy".into()),
                    working_dir: Some(root.join("missing").display().to_string()),
                    ..Default::default()
                },
                Some(root.clone()),
                "pred2761rb",
                Some(&format!("sm-2761rb-{}", std::process::id())),
            )
            .unwrap();
        state
            .session_store
            .queue_handoff_notice(
                "pred2761rb",
                "pred2761rb",
                "Inherited input",
                "pending2761rb",
                &[],
            )
            .unwrap();
        let doc_store = docs::owner_doc_store(&state);
        let open_doc = doc_store
            .publish(
                crate::owner_docs::PublishOwnerDoc {
                    repo: "acme/widgets".into(),
                    path: "docs/working/open.html".into(),
                    pr_number: Some(2964),
                    session_id: "pred2761rb".into(),
                    session_name: Some("worker".into()),
                    title: "Open review doc".into(),
                    note: None,
                    commit_sha: "a".repeat(40),
                    blob_sha: "1".repeat(40),
                    review_requested: true,
                    checkout_root: None,
                },
                |_| true,
            )
            .unwrap()
            .doc;
        let dismissed_doc = doc_store
            .publish(
                crate::owner_docs::PublishOwnerDoc {
                    repo: "acme/widgets".into(),
                    path: "docs/working/dismissed.html".into(),
                    pr_number: Some(2965),
                    session_id: "pred2761rb".into(),
                    session_name: Some("worker".into()),
                    title: "Dismissed before rollback".into(),
                    note: None,
                    commit_sha: "b".repeat(40),
                    blob_sha: "2".repeat(40),
                    review_requested: true,
                    checkout_root: None,
                },
                |_| true,
            )
            .unwrap()
            .doc;
        let brief = move_work(&state, &state.session_store, "pred2761rb", &successor.id).unwrap();
        assert!(brief.ordinary.contains("child2761rb"));
        assert_eq!(
            doc_store
                .get(&open_doc.id)
                .unwrap()
                .unwrap()
                .author_session_id,
            successor.id
        );
        assert_eq!(
            doc_store
                .get(&dismissed_doc.id)
                .unwrap()
                .unwrap()
                .author_session_id,
            successor.id
        );
        // Even if a doc's review request closes before rollback runs, rollback
        // must still return authorship to the predecessor (#2777).
        assert!(doc_store.dismiss_review(&dismissed_doc.id).unwrap());
        // Verify transfer rewrote predecessor's self-directed context_monitor_notify.
        let transferred: Value =
            serde_json::from_str(&std::fs::read_to_string(&state_file).unwrap()).unwrap();
        let pred_after_transfer = transferred["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == "pred2761rb")
            .unwrap();
        assert_eq!(pred_after_transfer["context_monitor_notify"], successor.id);
        // Launch fails pre-submission against an authoritative absent tmux reply.
        let stub_tmux = root.join("absent-tmux");
        std::fs::write(
            &stub_tmux,
            "#!/bin/sh\necho \"can't find session: x\" >&2\nexit 1\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&stub_tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let runtime = crate::runtime::TmuxRuntime::from_config(&state.config.rust_core)
            .with_tmux_binary_for_test(stub_tmux.display().to_string());
        let (prompt, intent_id, sha256) = accept_spawn_brief(
            &state,
            Some(&brief.ordinary),
            SpawnBriefSource {
                kind: "stdin".into(),
                path: None,
            },
            "agy".into(),
            None,
            None,
            None,
            None,
            Some("primary".into()),
            Some(root.join("missing").display().to_string()),
        )
        .unwrap();
        assert!(state
            .session_store
            .start_handoff_session_runtime(
                &successor.id,
                CreateCoreSessionRequest {
                    provider: Some("agy".into()),
                    working_dir: Some(root.join("missing").display().to_string()),
                    initial_message: Some(prompt),
                    spawn_brief: Some(SpawnBriefBinding { intent_id, sha256 }),
                    started_by_sm: true,
                    ..Default::default()
                },
                &runtime,
            )
            .is_err());
        let launch = state
            .session_store
            .handoff_runtime_launch_record(&successor.id)
            .unwrap()
            .unwrap();
        assert_eq!(launch.status, "failed");
        assert!(launch.unsubmitted_teardown_confirmed);
        // Attempt 1 failed while predecessor is idle with no new turns: the
        // driver schedules durable backoff retry #1 (15s) instead of giving up
        // immediately, and the sweeper waits while `next_retry_at` is in the future.
        complete_handoff(&state, "pred2761rb", &successor.id)
            .await
            .unwrap();
        let pred = state
            .session_store
            .get_session("pred2761rb")
            .unwrap()
            .unwrap();
        assert_eq!(pred.handoff.as_ref().unwrap()["state"], "transferring");
        assert!(pred.handoff.as_ref().unwrap()["next_retry_at"]
            .as_str()
            .is_some());
        assert!(state
            .session_store
            .pending_handoff_work()
            .unwrap()
            .is_empty());

        // Simulate bounded retries exhausted (`launch_retry_count == 2`): the
        // driver rolls every obligation and message back to `pred2761rb`,
        // retires the dead successor, clears `successor_session_id`, and queues D.6.
        {
            let mut raw: Value =
                serde_json::from_str(&std::fs::read_to_string(&state_file).unwrap()).unwrap();
            raw["sessions"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|s| s["id"] == "pred2761rb")
                .unwrap()["handoff"]["launch_retry_count"] = json!(MAX_DEFERRED_LAUNCH_RETRIES);
            state
                .session_store
                .write_raw_json_value_for_test(&raw)
                .unwrap();
        }
        complete_handoff(&state, "pred2761rb", &successor.id)
            .await
            .unwrap();
        for doc_id in [&open_doc.id, &dismissed_doc.id] {
            let doc = doc_store.get(doc_id).unwrap().unwrap();
            assert_eq!(doc.author_session_id, "pred2761rb");
            assert_eq!(doc.author_session_name.as_deref(), Some("worker"));
        }
        let queue_store = RetainedQueueStore::new(expand_home(&state.config.sm_send.db_path));
        let pred_queued = queue_store
            .pending_messages_for_target("pred2761rb", 20)
            .unwrap();
        assert!(pred_queued
            .iter()
            .any(|message| message.text == "Inherited input"));
        assert!(pred_queued
            .iter()
            .any(|message| message.text.contains("sm could not start your successor:")));
        assert!(queue_store
            .pending_messages_for_target(&successor.id, 20)
            .unwrap()
            .is_empty());
        assert_eq!(
            state
                .session_store
                .get_session("child2761rb")
                .unwrap()
                .unwrap()
                .parent_session_id
                .as_deref(),
            Some("pred2761rb")
        );
        let rolled_back: Value =
            serde_json::from_str(&std::fs::read_to_string(&state_file).unwrap()).unwrap();
        let pred_raw = rolled_back["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == "pred2761rb")
            .unwrap();
        assert_eq!(pred_raw["context_monitor_notify"], "pred2761rb");
        let pred = state
            .session_store
            .get_session("pred2761rb")
            .unwrap()
            .unwrap();
        assert_eq!(pred.handoff.as_ref().unwrap()["state"], "failed");
        assert!(pred.successor_session_id.is_none());
        let succ = state
            .session_store
            .get_session(&successor.id)
            .unwrap()
            .unwrap();
        assert!(succ.is_stopped());
        assert_eq!(succ.completion_status.as_deref(), Some("retired"));
        assert!(state
            .session_store
            .pending_handoff_work()
            .unwrap()
            .is_empty());
        assert_eq!(
            state
                .session_store
                .resubmit_handoff("pred2761rb", "pred2761rb")
                .unwrap(),
            HandoffAcceptOutcome::Accepted { ready: true }
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn failed_deferred_handoff_with_uncertain_launch_exits_transferring_without_stealing_new_work(
    ) {
        let root = std::env::temp_dir().join(format!(
            "sm-handoff-uncertain-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let state_file = root.join("sessions.json");
        std::fs::write(
            &state_file,
            json!({
                "sessions":[
                    {
                        "id":"pred2761", "name":"tsurugi-h2", "provider":"agy",
                        "working_dir":root, "tmux_session":"pred2761", "status":"idle",
                        "node":"primary", "created_at":"2026-12-07T00:00:00Z",
                        "last_activity":"2026-12-07T00:00:00Z",
                        "successor_session_id":"succ2761",
                        "handoff": {
                            "state": "transferring",
                            "trigger": "context",
                            "asked_at": "2026-12-07T06:06:00Z",
                            "accepted_at": "2026-12-07T06:11:00Z",
                            "note": {"kind":"stored","value":"handoff_notes:pred2761"},
                            "successor_session_id": "succ2761"
                        }
                    },
                    {
                        "id":"succ2761", "name":"tsurugi-h3", "provider":"agy",
                        "working_dir":root, "tmux_session":"succ2761", "status":"stopped",
                        "stopped_at":"2026-12-07T06:12:00Z", "node":"primary",
                        "predecessor_session_id":"pred2761",
                        "created_at":"2026-12-07T06:11:55Z",
                        "last_activity":"2026-12-07T06:11:55Z"
                    }
                ],
                "handoff_deferred_sessions": {"succ2761": true},
                "session_runtime_launches": [{
                    "id": "launch-2761",
                    "operation_kind": "create",
                    "session_id": "succ2761",
                    "tmux_session": "succ2761",
                    "tmux_socket_name": format!("sm-2761-{}", std::process::id()),
                    "working_dir": root,
                    "log_file": root.join("succ2761.log"),
                    "provider": "agy",
                    "force_initial_prompt_stdin": true,
                    "credential_sha256": "deadbeef",
                    "status": "failed",
                    "created_at": "2026-12-07T06:11:55Z",
                    "updated_at": "2026-12-07T06:12:06Z",
                    "failure_reason": "timed out waiting for agy to become ready"
                }]
            })
            .to_string(),
        )
        .unwrap();
        let mut config = AppConfig::default();
        config.paths.state_file = state_file.display().to_string();
        config.sm_send.db_path = root.join("queue.db").display().to_string();
        config.rust_core.fixture_writes_enabled = true;
        config.rust_core.runtime_enabled = false;
        let state = Arc::new(AppState::new(config));
        // Simulate a new `sm send` queued to the live predecessor after the failed launch.
        let queue_store = RetainedQueueStore::new(expand_home(&state.config.sm_send.db_path));
        queue_store
            .enqueue_message_with_metadata(
                "pred2761",
                "Are you reachable?",
                "sequential",
                crate::queue::QueueMessageMetadata::default(),
            )
            .unwrap();

        // Sweep resumes `pred2761 -> succ2761`: it must NOT call `move_work`
        // (must not steal the new `sm send` to dead `succ2761`), must transition
        // `pred2761` to `failed`, notify it, and stop pending work (#2761).
        complete_handoff(&state, "pred2761", "succ2761")
            .await
            .unwrap();

        let pred_queued = queue_store
            .pending_messages_for_target("pred2761", 20)
            .unwrap();
        assert!(
            pred_queued
                .iter()
                .any(|message| message.text == "Are you reachable?"),
            "new sm send must remain on pred2761 instead of being stolen to dead succ2761"
        );
        assert!(pred_queued.iter().any(|message| message
            .text
            .contains("Your work was already moved to tsurugi-h3")));
        assert!(queue_store
            .pending_messages_for_target("succ2761", 20)
            .unwrap()
            .is_empty());

        let pred = state
            .session_store
            .get_session("pred2761")
            .unwrap()
            .unwrap();
        let handoff = pred.handoff.as_ref().unwrap();
        assert_eq!(handoff["state"], "failed");
        assert_eq!(handoff["successor_session_id"], "succ2761");
        assert_eq!(
            handoff["error"],
            "timed out waiting for agy to become ready"
        );
        assert!(state
            .session_store
            .pending_handoff_work()
            .unwrap()
            .is_empty());
        // Retrying handoff is blocked until retained work on succ2761 is inspected.
        assert!(matches!(
            state
                .session_store
                .resubmit_handoff("pred2761", "pred2761")
                .unwrap(),
            HandoffAcceptOutcome::Conflict(msg) if msg.contains("succ2761")
        ));
        let raw: Value =
            serde_json::from_str(&std::fs::read_to_string(&state_file).unwrap()).unwrap();
        assert_eq!(raw["session_runtime_launches"].as_array().unwrap().len(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn bounded_retry_with_backoff_supersedes_up_to_cap_and_rolls_back_on_exhaustion() {
        let root = std::env::temp_dir().join(format!(
            "sm-handoff-bounded-retry-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let state_file = root.join("sessions.json");
        std::fs::write(
            &state_file,
            json!({
                "sessions": [
                    {
                        "id": "pred2775br", "name": "worker", "provider": "agy",
                        "working_dir": root, "tmux_session": "pred2775br", "status": "idle",
                        "node": "primary", "created_at": "2026-12-07T00:00:00Z",
                        "last_activity": "2026-12-07T00:00:00Z",
                        "successor_session_id": "succ2775br",
                        "handoff": {
                            "state": "transferring",
                            "trigger": "context",
                            "asked_at": "2026-12-07T06:06:00Z",
                            "accepted_at": "2026-12-07T06:11:00Z",
                            "transfer_started_at": "2026-12-07T06:11:05Z",
                            "note": {"kind": "stored", "value": "handoff_notes:pred2775br"},
                            "successor_session_id": "succ2775br"
                        }
                    },
                    {
                        "id": "succ2775br", "name": "worker-h2", "provider": "agy",
                        "working_dir": root, "tmux_session": "succ2775br", "status": "stopped",
                        "stopped_at": "2026-12-07T06:12:00Z", "node": "primary",
                        "predecessor_session_id": "pred2775br",
                        "created_at": "2026-12-07T06:11:55Z",
                        "last_activity": "2026-12-07T06:11:55Z"
                    }
                ],
                "handoff_deferred_sessions": {"succ2775br": true},
                "session_runtime_launches": [{
                    "id": "launch-br-1",
                    "operation_kind": "create",
                    "session_id": "succ2775br",
                    "tmux_session": "succ2775br",
                    "tmux_socket_name": format!("sm-2775br-{}", std::process::id()),
                    "working_dir": root,
                    "log_file": root.join("succ2775br.log"),
                    "provider": "agy",
                    "initial_message": "[sm handoff] Taking over from worker",
                    "force_initial_prompt_stdin": true,
                    "credential_sha256": "deadbeef",
                    "status": "failed",
                    "unsubmitted_teardown_confirmed": true,
                    "created_at": "2026-12-07T06:11:55Z",
                    "updated_at": "2026-12-07T06:12:06Z",
                    "failure_reason": "transient readiness timeout"
                }]
            })
            .to_string(),
        )
        .unwrap();
        let mut config = AppConfig::default();
        config.paths.state_file = state_file.display().to_string();
        config.sm_send.db_path = root.join("queue.db").display().to_string();
        config.rust_core.fixture_writes_enabled = true;
        config.rust_core.runtime_enabled = false;
        let state = Arc::new(AppState::new(config));

        let stub_tmux = root.join("absent-tmux");
        std::fs::write(
            &stub_tmux,
            "#!/bin/sh\necho \"can't find session: x\" >&2\nexit 1\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&stub_tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let runtime = crate::runtime::TmuxRuntime::from_config(&state.config.rust_core)
            .with_tmux_binary_for_test(stub_tmux.display().to_string())
            .with_agy_app_data_dir(root.join("agy-app"));

        // Retry #1: first encounter schedules 15s backoff and keeps transferring.
        let launch1 = state
            .session_store
            .handoff_runtime_launch_record("succ2775br")
            .unwrap()
            .unwrap();
        assert!(handle_failed_deferred_handoff_launch_with_runtime(
            &state,
            "pred2775br",
            "succ2775br",
            &launch1,
            true,
            runtime.clone(),
        )
        .await
        .unwrap());
        assert!(state
            .session_store
            .pending_handoff_work()
            .unwrap()
            .is_empty());

        // Advance past next_retry_at: pending_handoff_work wakes up and
        // handler supersedes launch-br-1 + increments launch_retry_count to 1.
        let set_past_retry = || {
            let mut raw: Value =
                serde_json::from_str(&std::fs::read_to_string(&state_file).unwrap()).unwrap();
            raw["sessions"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|s| s["id"] == "pred2775br")
                .unwrap()["handoff"]["next_retry_at"] = json!("2020-01-01T00:00:00Z");
            state
                .session_store
                .write_raw_json_value_for_test(&raw)
                .unwrap();
        };
        set_past_retry();
        assert!(state
            .session_store
            .pending_handoff_work()
            .unwrap()
            .contains(&HandoffWork::Resume {
                predecessor_id: "pred2775br".into(),
                successor_id: "succ2775br".into(),
            }));
        assert!(!handle_failed_deferred_handoff_launch_with_runtime(
            &state,
            "pred2775br",
            "succ2775br",
            &launch1,
            true,
            runtime.clone(),
        )
        .await
        .unwrap());
        let raw: Value =
            serde_json::from_str(&std::fs::read_to_string(&state_file).unwrap()).unwrap();
        assert_eq!(raw["session_runtime_launches"][0]["status"], "superseded");
        assert_eq!(raw["sessions"][0]["handoff"]["launch_retry_count"], 1);
        assert!(raw["sessions"][0]["handoff"].get("next_retry_at").is_none());

        // Simulate attempt #2 failing -> schedules 45s backoff -> elapsed -> supersedes (count=2).
        let push_failed_launch = |id: &str| {
            let mut raw: Value =
                serde_json::from_str(&std::fs::read_to_string(&state_file).unwrap()).unwrap();
            let mut next = raw["session_runtime_launches"][0].clone();
            next["id"] = json!(id);
            next["status"] = json!("failed");
            raw["session_runtime_launches"]
                .as_array_mut()
                .unwrap()
                .push(next);
            state
                .session_store
                .write_raw_json_value_for_test(&raw)
                .unwrap();
        };
        push_failed_launch("launch-br-2");
        let launch2 = state
            .session_store
            .handoff_runtime_launch_record("succ2775br")
            .unwrap()
            .unwrap();
        assert!(handle_failed_deferred_handoff_launch_with_runtime(
            &state,
            "pred2775br",
            "succ2775br",
            &launch2,
            false,
            runtime.clone(),
        )
        .await
        .unwrap());
        set_past_retry();
        assert!(!handle_failed_deferred_handoff_launch_with_runtime(
            &state,
            "pred2775br",
            "succ2775br",
            &launch2,
            true,
            runtime.clone(),
        )
        .await
        .unwrap());
        let raw: Value =
            serde_json::from_str(&std::fs::read_to_string(&state_file).unwrap()).unwrap();
        assert_eq!(raw["session_runtime_launches"][1]["status"], "superseded");
        assert_eq!(raw["sessions"][0]["handoff"]["launch_retry_count"], 2);

        // Attempt #3 fails -> cap exhausted -> rolls back to `failed` with
        // `successor_session_id: None`, retires dead successor, queues D.6.
        push_failed_launch("launch-br-3");
        let launch3 = state
            .session_store
            .handoff_runtime_launch_record("succ2775br")
            .unwrap()
            .unwrap();
        assert!(handle_failed_deferred_handoff_launch_with_runtime(
            &state,
            "pred2775br",
            "succ2775br",
            &launch3,
            false,
            runtime,
        )
        .await
        .unwrap());
        let pred = state
            .session_store
            .get_session("pred2775br")
            .unwrap()
            .unwrap();
        assert_eq!(pred.handoff.as_ref().unwrap()["state"], "failed");
        assert!(pred.successor_session_id.is_none());
        let succ = state
            .session_store
            .get_session("succ2775br")
            .unwrap()
            .unwrap();
        assert_eq!(succ.completion_status.as_deref(), Some("retired"));
        let queue_store = RetainedQueueStore::new(expand_home(&state.config.sm_send.db_path));
        assert!(queue_store
            .pending_messages_for_target("pred2775br", 20)
            .unwrap()
            .iter()
            .any(|msg| msg.text.contains("sm could not start your successor:")));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn stale_note_after_predecessor_resumed_work_rolls_back_and_reasks_fresh() {
        let root = std::env::temp_dir().join(format!(
            "sm-handoff-stale-reask-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let state_file = root.join("sessions.json");
        std::fs::write(
            &state_file,
            json!({
                "sessions": [
                    {
                        "id": "pred2775st", "name": "worker", "provider": "agy",
                        "working_dir": root, "tmux_session": "pred2775st", "status": "idle",
                        "node": "primary", "context_used_percentage": 42.0,
                        "created_at": "2026-12-07T00:00:00Z",
                        "last_activity": "2026-12-07T06:15:00Z",
                        "activity_turn_start_hook_at": "2026-12-07T06:14:50Z",
                        "successor_session_id": "succ2775st",
                        "handoff": {
                            "state": "transferring",
                            "trigger": "context",
                            "asked_at": "2026-12-07T06:06:00Z",
                            "accepted_at": "2026-12-07T06:11:00Z",
                            "transfer_started_at": "2026-12-07T06:11:05Z",
                            "next_retry_at": "2099-01-01T00:00:00Z",
                            "note": {"kind": "stored", "value": "handoff_notes:pred2775st"},
                            "successor_session_id": "succ2775st"
                        }
                    },
                    {
                        "id": "succ2775st", "name": "worker-h2", "provider": "agy",
                        "working_dir": root, "tmux_session": "succ2775st", "status": "stopped",
                        "stopped_at": "2026-12-07T06:12:00Z", "node": "primary",
                        "predecessor_session_id": "pred2775st",
                        "created_at": "2026-12-07T06:11:55Z",
                        "last_activity": "2026-12-07T06:11:55Z"
                    }
                ],
                "handoff_deferred_sessions": {"succ2775st": true},
                "session_runtime_launches": [{
                    "id": "launch-st-1",
                    "operation_kind": "create",
                    "session_id": "succ2775st",
                    "tmux_session": "succ2775st",
                    "tmux_socket_name": format!("sm-2775st-{}", std::process::id()),
                    "working_dir": root,
                    "log_file": root.join("succ2775st.log"),
                    "provider": "agy",
                    "initial_message": "[sm handoff] Stale brief",
                    "force_initial_prompt_stdin": true,
                    "credential_sha256": "deadbeef",
                    "status": "failed",
                    "unsubmitted_teardown_confirmed": true,
                    "created_at": "2026-12-07T06:11:55Z",
                    "updated_at": "2026-12-07T06:12:06Z",
                    "failure_reason": "timed out waiting for agy"
                }]
            })
            .to_string(),
        )
        .unwrap();
        let mut config = AppConfig::default();
        config.paths.state_file = state_file.display().to_string();
        config.sm_send.db_path = root.join("queue.db").display().to_string();
        config.rust_core.fixture_writes_enabled = true;
        config.rust_core.runtime_enabled = false;
        let state = Arc::new(AppState::new(config));

        // Even though `next_retry_at` is in 2099, the predecessor took a new
        // turn after `transfer_started_at`, so pending_handoff_work emits Resume
        // immediately to un-fence and re-ask instead of waiting or relaunching.
        assert!(state
            .session_store
            .pending_handoff_work()
            .unwrap()
            .contains(&HandoffWork::Resume {
                predecessor_id: "pred2775st".into(),
                successor_id: "succ2775st".into(),
            }));

        let stub_tmux = root.join("absent-tmux");
        std::fs::write(
            &stub_tmux,
            "#!/bin/sh\necho \"can't find session: x\" >&2\nexit 1\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&stub_tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let runtime = crate::runtime::TmuxRuntime::from_config(&state.config.rust_core)
            .with_tmux_binary_for_test(stub_tmux.display().to_string())
            .with_agy_app_data_dir(root.join("agy-app"));
        let launch = state
            .session_store
            .handoff_runtime_launch_record("succ2775st")
            .unwrap()
            .unwrap();
        assert!(handle_failed_deferred_handoff_launch_with_runtime(
            &state,
            "pred2775st",
            "succ2775st",
            &launch,
            true,
            runtime,
        )
        .await
        .unwrap());

        // Must NOT supersede/relaunch the stale note: launch remains failed,
        // successor is retired, predecessor is freshly in `asked` with D.1 queued.
        let raw: Value =
            serde_json::from_str(&std::fs::read_to_string(&state_file).unwrap()).unwrap();
        assert_eq!(raw["session_runtime_launches"][0]["status"], "failed");
        let pred = state
            .session_store
            .get_session("pred2775st")
            .unwrap()
            .unwrap();
        assert!(pred.successor_session_id.is_none());
        assert_eq!(pred.handoff.as_ref().unwrap()["state"], "asked");
        let succ = state
            .session_store
            .get_session("succ2775st")
            .unwrap()
            .unwrap();
        assert_eq!(succ.completion_status.as_deref(), Some("retired"));
        let queue_store = RetainedQueueStore::new(expand_home(&state.config.sm_send.db_path));
        assert!(queue_store
            .pending_messages_for_target("pred2775st", 20)
            .unwrap()
            .iter()
            .any(|msg| msg.text.contains("Your context is at 42%")));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn stranded_failed_agy_handoff_auto_recovers_reclaims_docs_and_reasks() {
        let root = std::env::temp_dir().join(format!(
            "sm-handoff-stranded-agy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let state_file = root.join("sessions.json");
        let agy_app = root.join("agy-app");
        std::fs::create_dir_all(agy_app.join("brain")).unwrap();
        let brief = "[sm handoff] You are taking over from tsurugi-h2 (a2f9d4c1), which stopped at 40% context.";
        std::fs::write(
            &state_file,
            json!({
                "sessions": [
                    {
                        "id": "a2f9d4c1", "name": "tsurugi-h2", "friendly_name": "tsurugi-h2",
                        "provider": "agy", "working_dir": root, "tmux_session": "pred-a2f9",
                        "status": "idle", "node": "primary", "context_used_percentage": 44.3,
                        "created_at": "2026-12-06T23:54:44Z",
                        "last_activity": "2026-12-07T18:39:48Z",
                        "activity_turn_start_hook_at": "2026-12-07T18:39:40Z",
                        "successor_session_id": "c8a66606",
                        "handoff": {
                            "state": "failed",
                            "trigger": "context",
                            "asked_at": "2026-12-07T06:06:59Z",
                            "accepted_at": "2026-12-07T06:11:48Z",
                            "failed_at": "2026-12-07T18:34:52Z",
                            "note": {"kind": "stored", "value": "handoff_notes:a2f9d4c1"},
                            "successor_session_id": "c8a66606",
                            "error": "timed out waiting for agy to become ready for the initial spawn brief"
                        }
                    },
                    {
                        "id": "c8a66606", "name": "tsurugi-h3", "friendly_name": "tsurugi-h3",
                        "provider": "agy", "working_dir": root, "tmux_session": "succ-c8a6",
                        "status": "stopped", "stopped_at": "2026-12-07T06:12:06Z",
                        "node": "primary", "predecessor_session_id": "a2f9d4c1",
                        "created_at": "2026-12-07T06:11:55Z",
                        "last_activity": "2026-12-07T06:11:55Z"
                    }
                ],
                "handoff_deferred_sessions": {"c8a66606": true},
                "session_runtime_launches": [{
                    "id": "36e7b17c",
                    "operation_kind": "create",
                    "session_id": "c8a66606",
                    "tmux_session": "succ-c8a6",
                    "tmux_socket_name": format!("sm-2775st-{}", std::process::id()),
                    "working_dir": root,
                    "log_file": root.join("c8a66606.log"),
                    "provider": "agy",
                    "provider_resume_id": null,
                    "initial_message": brief,
                    "force_initial_prompt_stdin": true,
                    "credential_sha256": "deadbeef",
                    "status": "failed",
                    "created_at": "2026-12-07T06:11:55Z",
                    "updated_at": "2026-12-07T06:12:06Z",
                    "failure_reason": "timed out waiting for agy to become ready for the initial spawn brief"
                }]
            })
            .to_string(),
        )
        .unwrap();
        let mut config = AppConfig::default();
        config.paths.state_file = state_file.display().to_string();
        config.sm_send.db_path = root.join("queue.db").display().to_string();
        config.rust_core.fixture_writes_enabled = true;
        config.rust_core.runtime_enabled = false;
        let state = Arc::new(AppState::new(config));

        // Seed obligations matching the live incident:
        // 1) An owner doc still attributed to dead `c8a66606`.
        let doc_store = docs::owner_doc_store(&state);
        let published = doc_store
            .publish(
                crate::owner_docs::PublishOwnerDoc {
                    repo: "rajeshgoli/fractal-algo-rust".into(),
                    path: "docs/working/2950.html".into(),
                    commit_sha: "abc1234".into(),
                    blob_sha: "def5678".into(),
                    title: "Lineage review".into(),
                    note: None,
                    pr_number: Some(2964),
                    session_id: "c8a66606".into(),
                    session_name: Some("tsurugi-h3".into()),
                    review_requested: false,
                    checkout_root: None,
                },
                |_| false,
            )
            .unwrap();
        // 2) Duplicate active claim collision: BOTH c8a66606 and a2f9d4c1 hold
        //    an active claim on PR #2964, plus a unique ticket claim on c8a66606.
        let claims = claims::work_claim_store(&state);
        claims.ensure_schema().unwrap();
        {
            let conn =
                rusqlite::Connection::open(expand_home(&state.config.sm_send.db_path)).unwrap();
            for (id, number, kind, sid, name) in [
                ("claim-pr-succ", 2964, "pr", "c8a66606", "tsurugi-h3"),
                ("claim-pr-pred", 2964, "pr", "a2f9d4c1", "tsurugi-h2"),
                ("claim-tk-succ", 2950, "ticket", "c8a66606", "tsurugi-h3"),
            ] {
                conn.execute(
                    "INSERT INTO work_claims (id, repo, number, kind, session_id, session_name, source, claimed_at)
                     VALUES (?1, 'rajeshgoli/fractal-algo-rust', ?2, ?3, ?4, ?5, 'explicit', '2026-12-07T06:00:00Z')",
                    rusqlite::params![id, number, kind, sid, name],
                )
                .unwrap();
            }
        }
        // 3) Queue messages on dead c8a66606: one self-supersession work_claim
        //    notice (must be dropped) + one real peer `sm send` (must move back).
        let queue_store = RetainedQueueStore::new(expand_home(&state.config.sm_send.db_path));
        queue_store
            .enqueue_message_with_metadata(
                "c8a66606",
                "[sm claim] While you were stopped, tsurugi-h2 (a2f9d4c1) claimed PR #2964. Your claim on it ended.",
                "important",
                crate::queue::QueueMessageMetadata {
                    message_category: Some("work_claim".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        queue_store
            .enqueue_message_with_metadata(
                "c8a66606",
                "[Input from: far-2950-h4 (c948b25b) via sm send]\nAre you reachable?",
                "sequential",
                crate::queue::QueueMessageMetadata::default(),
            )
            .unwrap();

        // First verify fail-closed when tmux is inconclusive: marks launch
        // checked and stops sweeping without rolling back.
        let inconclusive_tmux = root.join("inconclusive-tmux");
        std::fs::write(
            &inconclusive_tmux,
            "#!/bin/sh\necho 'error connecting to socket (No such file or directory)' >&2\nexit 1\n",
        )
        .unwrap();
        let absent_tmux = root.join("absent-tmux");
        std::fs::write(
            &absent_tmux,
            "#!/bin/sh\necho \"can't find session: x\" >&2\nexit 1\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&inconclusive_tmux, std::fs::Permissions::from_mode(0o755))
                .unwrap();
            std::fs::set_permissions(&absent_tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let inconclusive_runtime =
            crate::runtime::TmuxRuntime::from_config(&state.config.rust_core)
                .with_tmux_binary_for_test(inconclusive_tmux.display().to_string())
                .with_agy_app_data_dir(agy_app.clone());
        let absent_runtime = crate::runtime::TmuxRuntime::from_config(&state.config.rust_core)
            .with_tmux_binary_for_test(absent_tmux.display().to_string())
            .with_agy_app_data_dir(agy_app.clone());

        assert!(state
            .session_store
            .pending_handoff_work()
            .unwrap()
            .contains(&HandoffWork::RecoverFailed {
                predecessor_id: "a2f9d4c1".into(),
                successor_id: "c8a66606".into(),
            }));
        recover_failed_deferred_handoff_with_runtime(
            &state,
            "a2f9d4c1",
            "c8a66606",
            inconclusive_runtime,
        )
        .await
        .unwrap();
        // Marked checked -> no longer re-probed on subsequent sweeps, and doc stays on c8a66606.
        assert!(state
            .session_store
            .pending_handoff_work()
            .unwrap()
            .is_empty());
        assert_eq!(
            doc_store
                .get(&published.doc.id)
                .unwrap()
                .unwrap()
                .author_session_id,
            "c8a66606"
        );

        // Clear recovery_checked_launch_id and run with authoritative Absent
        // tmux + unwritten agy brain -> full auto-recovery + fresh re-ask!
        {
            let mut raw: Value =
                serde_json::from_str(&std::fs::read_to_string(&state_file).unwrap()).unwrap();
            raw["sessions"][0]["handoff"]
                .as_object_mut()
                .unwrap()
                .remove("recovery_checked_launch_id");
            state
                .session_store
                .write_raw_json_value_for_test(&raw)
                .unwrap();
        }
        assert!(state
            .session_store
            .pending_handoff_work()
            .unwrap()
            .contains(&HandoffWork::RecoverFailed {
                predecessor_id: "a2f9d4c1".into(),
                successor_id: "c8a66606".into(),
            }));
        recover_failed_deferred_handoff_with_runtime(
            &state,
            "a2f9d4c1",
            "c8a66606",
            absent_runtime,
        )
        .await
        .unwrap();

        // Owner doc returned to a2f9d4c1 even with review_requested=false.
        assert_eq!(
            doc_store
                .get(&published.doc.id)
                .unwrap()
                .unwrap()
                .author_session_id,
            "a2f9d4c1"
        );
        // Claims: PR #2964 collision resolved cleanly, ticket #2950 moved back.
        let pred_claims = claims.claims_for_session("a2f9d4c1", true).unwrap();
        assert_eq!(pred_claims.len(), 2);
        assert!(claims
            .claims_for_session("c8a66606", true)
            .unwrap()
            .is_empty());
        // Messages: peer sm send returned, self-supersession work_claim dropped, D.1 queued.
        let pred_msgs = queue_store
            .pending_messages_for_target("a2f9d4c1", 20)
            .unwrap();
        assert!(pred_msgs
            .iter()
            .any(|msg| msg.text.contains("Are you reachable?")));
        assert!(!pred_msgs
            .iter()
            .any(|msg| msg.text.contains("While you were stopped, tsurugi-h2")));
        assert!(pred_msgs
            .iter()
            .any(|msg| msg.text.contains("Your context is at 44%")));
        assert!(queue_store
            .pending_messages_for_target("c8a66606", 20)
            .unwrap()
            .is_empty());
        // Predecessor cleared successor_session_id and transitioned to fresh `asked`.
        let pred = state
            .session_store
            .get_session("a2f9d4c1")
            .unwrap()
            .unwrap();
        assert!(pred.successor_session_id.is_none());
        assert_eq!(pred.handoff.as_ref().unwrap()["state"], "asked");
        let succ = state
            .session_store
            .get_session("c8a66606")
            .unwrap()
            .unwrap();
        assert_eq!(succ.completion_status.as_deref(), Some("retired"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn handoff_launch_prompt_keeps_note_and_owner_messages_verbatim() {
        let view = json!({
            "notes": [{"session":{"name":"worker","id":"pred"},
                "created_at":"2026-10-18T00:00:00Z", "text":"  Next: `$(literal)`\nHandoff note: keep this line\n"}],
            "owner_name":"Rajesh", "owner_messages":[{"at":"2026-10-18T00:01:00Z",
                "source":"inbox reply", "session":{"name":"worker"}, "text":"Do #2342\nexactly."}],
            "line_note_count":2
        });
        let ordinary = "[sm handoff] Taking over\nHandoff note: handoff_notes:pred\nYou now hold: ticket #2342\nRead the handoff note first, then continue the work.";
        assert_eq!(launch_prompt(ordinary, &view), "[sm handoff] Taking over\nYou now hold: ticket #2342\n\n=== Handoff note from worker (pred), 2026-10-18T00:00:00Z ===\n  Next: `$(literal)`\nHandoff note: keep this line\n\n\n=== Rajesh's messages to this line, verbatim (oldest first) ===\n[2026-10-18T00:01:00Z · inbox reply · worker] Do #2342\nexactly.\n\n=== End of handoff ===\nEarlier notes in this line: sm handoff show --line\nStart from the note's next steps.");
        let mut link = view;
        link["notes"][0]["url"] = json!("https://example.com/note");
        link["owner_messages"] = json!([]);
        link["line_note_count"] = json!(1);
        let prompt = launch_prompt(ordinary, &link);
        assert!(prompt.contains("Read it first: https://example.com/note"));
        assert!(!prompt.contains("verbatim"));
        assert!(!prompt.contains("Earlier notes"));
    }

    #[test]
    fn handoff_launch_prompt_is_limited_to_local_prompt_providers() {
        for provider in ["claude", "codex-fork", "agy"] {
            assert!(supports_handoff_launch_prompt("primary", provider));
            assert!(!supports_handoff_launch_prompt("remote", provider));
        }
        for provider in ["codex", "opencode", "shell", "codex-app"] {
            assert!(!supports_handoff_launch_prompt("primary", provider));
        }
    }

    #[test]
    fn origin_must_match_host() {
        assert!(origin_matches_host(
            "https://sm.rajeshgo.li",
            Some("sm.rajeshgo.li")
        ));
        assert!(origin_matches_host(
            "http://localhost:8420",
            Some("localhost:8420")
        ));
        assert!(!origin_matches_host(
            "https://evil.example",
            Some("sm.rajeshgo.li")
        ));
        assert!(!origin_matches_host("null", Some("sm.rajeshgo.li")));
        assert!(!origin_matches_host("https://sm.rajeshgo.li", None));
    }
}

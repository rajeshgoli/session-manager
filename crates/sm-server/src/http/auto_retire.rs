//! Auto-retire and restore on message (sm#1839; spec
//! `docs/working/1821_fit_and_finish_2.html`, appendix E).
//!
//! Every minute the sweep retires agents sm started that have been finished
//! and idle for the owner's delay (60 minutes by default) with nothing
//! waiting on them. Anything addressed to such an agent afterwards restores
//! it: the restore rebuilds its worktree at the same path and reopens the
//! claims its retire ended.
//!
//! An agent another agent spawned (sm#2625) retires sooner and without
//! `sm task-complete`: idle for `CHILD_IDLE_MINUTES` with nothing waiting on
//! it. Its parent's plain `sm send` to it is refused with a pointer to a
//! fresh agent or `sm send --restore`; anyone else's message restores it.

use super::claims::work_claim_store;
use super::*;
use crate::work_claims::worktrees::{
    cleanup_lock, rebuild_worktree, rebuild_worktree_locked, WorktreeRebuild,
};

const SWEEP_EVERY: Duration = Duration::from_secs(60);
/// Providers History can restore; others are never auto-retired.
const RESTORABLE_PROVIDERS: [&str; 5] = ["claude", "codex", "codex-fork", "opencode", "agy"];
/// How long an agent another agent spawned stays idle before it retires.
pub(crate) const CHILD_IDLE_MINUTES: u64 = 10;

/// The sweep, on the server that runs the runtime.
pub(super) fn spawn_auto_retire_sweeper(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(SWEEP_EVERY);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The first tick is immediate; let startup recovery settle first.
        ticker.tick().await;
        loop {
            ticker.tick().await;
            if let Err(error) = sweep_auto_retire(state.clone(), OffsetDateTime::now_utc()).await {
                eprintln!("auto-retire sweep failed: {error:#}");
            }
        }
    });
}

/// One sweep as of `now`. Returns the sessions it retired.
pub async fn sweep_auto_retire(
    state: Arc<AppState>,
    now: OffsetDateTime,
) -> anyhow::Result<Vec<String>> {
    let work = state.clone();
    let due = tokio::task::spawn_blocking(move || due_sessions(&work, now))
        .await
        .map_err(|error| anyhow::anyhow!(error))??;
    let mut retired = Vec::new();
    for (session_id, authority) in due {
        let work = state.clone();
        let id = session_id.clone();
        let outcome = tokio::task::spawn_blocking(move || retire(&work, &id, authority))
            .await
            .map_err(|error| anyhow::anyhow!(error))?;
        match outcome {
            Ok(CoreRetireOutcome::Retired(_)) => {
                if let Err(error) = teardown_btw_requests_for_session(&state, &session_id) {
                    eprintln!("auto-retired {session_id} but BTW teardown failed: {error:#}");
                }
                worktrees::cleanup_after_retire(&state, &session_id).await;
                retired.push(session_id);
            }
            // It worked, or something else changed it, since the check.
            Ok(_) => {}
            Err(error) => eprintln!("auto-retiring {session_id} failed: {error:#}"),
        }
    }
    if !retired.is_empty() {
        board::request_recompute(&state);
    }
    restore_queued_autopm_messages(&state).await?;
    Ok(retired)
}

/// A reminder, review result, queue completion, or claim check can already be
/// in the durable queue when an Auto PM seat is retired. Those producers do
/// not all pass through an HTTP send route, so restore the retired role holder
/// before the delivery loop can attempt its queued message.
async fn restore_queued_autopm_messages(state: &Arc<AppState>) -> anyhow::Result<()> {
    let queue = RetainedQueueStore::new(expand_home(&state.config.sm_send.db_path));
    for id in queue.undelivered_targets()? {
        let Some(session) = state.session_store.get_session(&id)? else {
            continue;
        };
        if !messages::restores(&session)
            || state
                .session_store
                .lookup_agent_registration(crate::autopm::ROLE)?
                .is_none_or(|holder| holder.session_id != id)
        {
            continue;
        }
        if let Some(restored) = ready_for_message_async(state, session).await {
            if state.config.rust_core.runtime_enabled {
                let runtime = TmuxRuntime::from_app_config(&state.config);
                state
                    .session_store
                    .drain_runtime_pending_messages_for_session(&restored.id, &runtime)?;
            }
        }
    }
    Ok(())
}

/// Retire, re-checking finished and idle under the store's lock.
fn retire(
    state: &AppState,
    session_id: &str,
    authority: RetireAuthority,
) -> anyhow::Result<CoreRetireOutcome> {
    let busy = |session: &SessionRecord| {
        live_activity_state(state, session).is_some_and(|activity| activity != "idle")
    };
    if state.config.rust_core.runtime_enabled {
        let runtime = TmuxRuntime::from_app_config(&state.config);
        state
            .session_store
            .retire_core_session_with_runtime_authorized_if_finished_idle(
                session_id, authority, None, &runtime, true, &busy,
            )
    } else {
        state
            .session_store
            .retire_core_session_authorized_if_finished_idle(
                session_id, authority, None, true, &busy,
            )
    }
}

/// What the eligibility check reads besides the session itself.
struct Context {
    spawned: BTreeSet<String>,
    roles: BTreeSet<String>,
    followed: BTreeSet<String>,
    parents_of_live: BTreeSet<String>,
    /// Sessions with a scheduled reminder still to fire.
    reminded: BTreeSet<String>,
    /// `sm watch` items by session id: `state` and `facts`.
    watch: BTreeMap<String, Value>,
}

/// Sessions to retire now, each with the authority (and delay) that applied.
fn due_sessions(
    state: &AppState,
    now: OffsetDateTime,
) -> anyhow::Result<Vec<(String, RetireAuthority)>> {
    let settings = state.session_store.owner_settings()?;
    let Some(minutes) = crate::owner_settings::auto_retire_minutes(&settings) else {
        return Ok(Vec::new());
    };
    let sessions = state.session_store.list_sessions(false)?;
    let watch = watch::watch_state(state, &watch::WatchParams::default())
        .map_err(|error| anyhow::anyhow!("watch state: {error:?}"))?;
    let context = Context {
        spawned: state.session_store.spawn_intent_session_ids()?,
        // A retired Auto PM seat keeps its `autopm` registration so the next
        // role-addressed message can find and restore it. Every other role
        // remains an auto-retire exemption.
        roles: state
            .session_store
            .list_agent_registrations()?
            .into_iter()
            .filter(|registration| registration.role != crate::autopm::ROLE)
            .map(|registration| registration.session_id)
            .collect(),
        followed: crate::owner_push::OwnerPushStore::new(crate::owner_push::push_db_path(
            &state.config,
        ))
        .active()
        .unwrap_or_default()
        .into_iter()
        .filter(|follow| follow.target_kind == crate::owner_push::TARGET_SESSION)
        .map(|follow| follow.session_id)
        .collect(),
        reminded: RetainedQueueStore::new(expand_home(&state.config.sm_send.db_path))
            .scheduled_reminder_targets()?,
        parents_of_live: sessions
            .iter()
            .filter(|session| !session.is_stopped())
            .filter_map(|session| session.parent_session_id.clone())
            .collect(),
        watch: watch["sessions"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|item| {
                (
                    item["id"].as_str().unwrap_or_default().to_owned(),
                    item.clone(),
                )
            })
            .collect(),
    };
    Ok(sessions
        .iter()
        .filter(|session| why_not(session, &context, now, minutes).is_none())
        .map(|session| {
            let authority = if !is_child(session) {
                RetireAuthority::auto_retire(minutes)
            } else if session.agent_task_completed_at.is_some() {
                RetireAuthority::auto_retire(CHILD_IDLE_MINUTES)
            } else {
                RetireAuthority::auto_retire_idle_child(
                    CHILD_IDLE_MINUTES,
                    session.last_activity.clone(),
                )
            };
            (session.id.clone(), authority)
        })
        .collect())
}

/// An agent another agent spawned retires on the child rule (sm#2625):
/// after `CHILD_IDLE_MINUTES`, finished or not.
fn is_child(session: &SessionRecord) -> bool {
    session.parent_session_id.is_some()
}

/// Why `session` does not auto-retire now, or `None` when it does
/// (spec 1821 E1; children per sm#2625).
fn why_not(
    session: &SessionRecord,
    context: &Context,
    now: OffsetDateTime,
    minutes: u64,
) -> Option<&'static str> {
    let started_by_sm = session.started_by_sm
        || session.predecessor_session_id.is_some()
        || context.spawned.contains(&session.id);
    if !started_by_sm {
        return Some("not started by sm");
    }
    if context.roles.contains(&session.id) {
        return Some("registered in a role");
    }
    if !is_primary_node(&session.node) {
        return Some("on another machine");
    }
    if !RESTORABLE_PROVIDERS.contains(&session.provider.as_str()) {
        return Some("provider cannot be restored");
    }
    if session.is_stopped() {
        return Some("stopped");
    }
    let completed_at = session.agent_task_completed_at.as_deref();
    if completed_at.is_none() && !is_child(session) {
        return Some("not finished");
    }
    let Some(item) = context.watch.get(&session.id) else {
        return Some("not listed");
    };
    if item["state"] != "idle" {
        return Some("not idle");
    }
    let since = [completed_at, Some(session.last_activity.as_str())]
        .into_iter()
        .flatten()
        .filter_map(|at| OffsetDateTime::parse(at, &Rfc3339).ok())
        .max();
    let minutes = if is_child(session) {
        CHILD_IDLE_MINUTES
    } else {
        minutes
    };
    let delay = time::Duration::minutes(i64::try_from(minutes).unwrap_or(i64::MAX));
    if since.is_none_or(|since| now - since < delay) {
        return Some("not idle long enough");
    }
    let facts = &item["facts"];
    match facts["you"]["kind"].as_str() {
        Some("blocked") => return Some("is blocked on you"),
        Some("message") => return Some("asked you a question"),
        Some("doc_review") => return Some("waits on your doc review"),
        Some(_) => return Some("waits on you"),
        None => {}
    }
    let jobs = &facts["jobs"];
    if jobs["running"].as_u64().unwrap_or(0) > 0 || jobs["waiting"].as_u64().unwrap_or(0) > 0 {
        return Some("has queue jobs");
    }
    if !jobs["review"].is_null() {
        return Some("waits on a review");
    }
    // An idle child may be waiting on an `sm await` or a queue completion
    // rather than finished (sm#2625).
    let waits_on = |kind: &str| {
        item["waiting_on"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["kind"] == kind))
    };
    if waits_on("agent_wait") {
        return Some("waits on another agent");
    }
    if waits_on("queue_delivery") {
        return Some("waits on a queue delivery");
    }
    // A reminder to a retired agent is dropped, not delivered, so a child
    // that scheduled one is not done yet.
    if is_child(session) && context.reminded.contains(&session.id) {
        return Some("has a scheduled reminder");
    }
    if context.parents_of_live.contains(&session.id) {
        return Some("has live child agents");
    }
    if context.followed.contains(&session.id) {
        return Some("followed");
    }
    None
}

/// Checkouts a rebuild may find a repository in: the owner's workspaces and
/// every session's working directory that exists.
fn repo_dirs(state: &AppState) -> Vec<String> {
    let mut dirs = Vec::new();
    if let Ok(settings) = state.session_store.owner_settings() {
        dirs.extend(
            settings["new_agent"]["workspaces"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned),
        );
    }
    if let Ok(sessions) = state.session_store.list_sessions(true) {
        dirs.extend(
            sessions
                .into_iter()
                .map(|session| expand_home(&session.working_dir).display().to_string()),
        );
    }
    let mut seen = BTreeSet::new();
    dirs.retain(|dir| std::path::Path::new(dir).is_dir() && seen.insert(dir.clone()));
    dirs
}

/// Prepare a retired seat's checkout for either a restore or a successor
/// handoff. Auto-retire cleanup may already have removed its worktree.
pub(super) fn rebuild_retired_worktree(
    state: &AppState,
    session: &SessionRecord,
) -> anyhow::Result<Option<(String, String)>> {
    let working_dir = expand_home(&session.working_dir).display().to_string();
    match rebuild_worktree(
        &work_claim_store(state),
        &session.id,
        &working_dir,
        &repo_dirs(state),
    ) {
        Ok(WorktreeRebuild::Detached { branch, base }) => Ok(Some((branch, base))),
        Ok(WorktreeRebuild::Present | WorktreeRebuild::Rebuilt { .. }) => Ok(None),
        Err(reason) if state.config.rust_core.runtime_enabled => anyhow::bail!(reason),
        Err(_) => Ok(None),
    }
}

/// Restore a stopped or retired session (sm#1839, spec 1821 E3): rebuild its
/// worktree when it is gone, relaunch it, reopen the claims its retire ended,
/// and tell it when its branch was gone. History's Restore, the retire
/// toast's Undo and a message to an auto-retired agent all come here.
pub(super) fn restore_session_with_work(
    state: &AppState,
    session_id: &str,
) -> Result<SessionRecord, ApiError> {
    let cleanup_guard = cleanup_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(before) = state.session_store.get_session(session_id)? else {
        return Err(ApiError::NotFound("Session not found"));
    };
    let runtime_enabled = state.config.rust_core.runtime_enabled;
    let mut note = None;
    if before.is_stopped() && is_primary_node(&before.node) {
        let working_dir = expand_home(&before.working_dir).display().to_string();
        match rebuild_worktree_locked(
            &work_claim_store(state),
            &before.id,
            &working_dir,
            &repo_dirs(state),
        ) {
            Ok(WorktreeRebuild::Detached { branch, base }) => {
                note = Some(format!(
                    "[sm] Restored. Branch {branch} is gone (merged and deleted), so your \
                     worktree {working_dir} was rebuilt detached at {base}."
                ));
            }
            Ok(WorktreeRebuild::Present | WorktreeRebuild::Rebuilt { .. }) => {}
            // Only a relaunch needs the folder; the fixture store does not.
            Err(reason) if runtime_enabled => {
                return Err(ApiError::Status {
                    status: StatusCode::CONFLICT,
                    detail: reason,
                })
            }
            Err(_) => {}
        }
    }
    let outcome = if runtime_enabled {
        ensure_core_runtime_session_node_supported(state, session_id)?;
        let runtime = TmuxRuntime::from_app_config(&state.config);
        state
            .session_store
            .restore_core_session_with_runtime(session_id, &runtime)?
    } else {
        state.session_store.restore_core_session(session_id)?
    };
    let session = match outcome {
        None => return Err(ApiError::NotFound("Session not found")),
        Some(CoreRestoreOutcome::Restored(session)) => *session,
        Some(CoreRestoreOutcome::NotStopped) => {
            return Err(ApiError::Status {
                status: StatusCode::CONFLICT,
                detail: "Session is not stopped".to_owned(),
            })
        }
        Some(CoreRestoreOutcome::UnsupportedNode(node)) => {
            return Err(ApiError::Status {
                status: StatusCode::BAD_REQUEST,
                detail: format!("Rust runtime does not support remote node {node}"),
            })
        }
        Some(CoreRestoreOutcome::UnsupportedProvider(provider)) => {
            return Err(ApiError::Status {
                status: StatusCode::BAD_REQUEST,
                detail: format!("Rust runtime does not support provider {provider}"),
            })
        }
        Some(CoreRestoreOutcome::MissingProviderResumeId(provider)) => {
            return Err(ApiError::Status {
                status: StatusCode::CONFLICT,
                detail: format!("Cannot restore {provider} session without provider_resume_id"),
            })
        }
        Some(CoreRestoreOutcome::ConversationGone(detail)) => {
            return Err(ApiError::Status {
                status: StatusCode::CONFLICT,
                detail,
            })
        }
    };
    if let Some(retired_at) = before
        .completed_at
        .as_deref()
        .filter(|_| before.is_retired())
    {
        match work_claim_store(state).reopen_retired_claims(session_id, retired_at) {
            Ok(reopened) if !reopened.is_empty() => board::request_recompute(state),
            Ok(_) => {}
            Err(error) => eprintln!("reopening the claims of {session_id} failed: {error:#}"),
        }
    }
    drop(cleanup_guard);
    if runtime_enabled {
        wait_for_restored_input(state, &session);
    }
    if let Some(note) = note {
        if let Err(error) = RetainedQueueStore::new(expand_home(&state.config.sm_send.db_path))
            .enqueue_message(session_id, &note, "sequential", Some("restore"))
        {
            eprintln!("telling {session_id} its worktree is detached failed: {error:#}");
        }
    }
    super::host_restart::after_restore(state, session_id);
    Ok(session)
}

/// Block until a just-restored agent's composer takes input. Restore marks
/// the session live as soon as tmux starts the provider, and an ordinary
/// send trusts that; typed while Claude was still loading its resumed
/// conversation, an `sm send --restore` message sat unsent in the composer
/// (sm#2658). A freshly started Auto PM cycle seat waits here too before its
/// queued brief is typed (sm#2752). A timeout is logged, not fatal.
pub(super) fn wait_for_restored_input(state: &AppState, session: &SessionRecord) {
    if !is_primary_node(&session.node) {
        return;
    }
    let runtime = TmuxRuntime::from_app_config(&state.config)
        .for_socket_name(session.tmux_socket_name.as_deref());
    if let Err(error) = runtime.wait_for_restore_readiness(&session.tmux_session, &session.provider)
    {
        eprintln!(
            "restored {} never showed a ready composer: {error:#}",
            session.id
        );
    }
}

/// A message is about to be addressed to `recipient`: when that is an
/// auto-retired agent, restore it first. `None` when the restore failed,
/// and the caller falls back to the old route (successor, then parent).
pub(super) fn ready_for_message(
    state: &AppState,
    recipient: SessionRecord,
) -> Option<SessionRecord> {
    if !messages::restores(&recipient) {
        return Some(recipient);
    }
    match restore_session_with_work(state, &recipient.id) {
        Ok(session) => Some(session),
        Err(error) => {
            eprintln!(
                "restoring auto-retired {} for a message failed: {error:?}",
                recipient.id
            );
            None
        }
    }
}

/// Async message readiness adds the Auto PM context handoff decision. Ordinary
/// auto-retired seats keep the existing synchronous restore path; only the
/// standing Auto PM role may turn its next message into a successor handoff.
pub(super) async fn ready_for_message_async(
    state: &Arc<AppState>,
    recipient: SessionRecord,
) -> Option<SessionRecord> {
    if retired_autopm_needs_successor(state, &recipient) {
        match super::handoff::start_retired_autopm_successor(state, &recipient).await {
            Ok(Some(successor)) => return Some(successor),
            // Another wake won the durable start claim. Its transfer will
            // publish the successor id; wait for that instead of forwarding
            // this wake to the retired seat's parent.
            Ok(None) => {
                for _ in 0..60 {
                    if let Some(successor) = state
                        .session_store
                        .get_session(&recipient.id)
                        .ok()
                        .flatten()
                        .and_then(|predecessor| predecessor.successor_session_id)
                        .and_then(|_| messages::live_recipient(state, &recipient.id))
                    {
                        return Some(successor);
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                return None;
            }
            Err(error) => {
                eprintln!(
                    "starting a successor for retired Auto PM {} failed: {error:#}",
                    recipient.id
                );
                return None;
            }
        }
    }
    let work = state.clone();
    tokio::task::spawn_blocking(move || ready_for_message(&work, recipient))
        .await
        .ok()
        .flatten()
}

pub(super) fn retired_autopm_needs_successor(state: &AppState, session: &SessionRecord) -> bool {
    if !messages::restores(session)
        || state
            .session_store
            .lookup_agent_registration(crate::autopm::ROLE)
            .ok()
            .flatten()
            .is_none_or(|holder| holder.session_id != session.id)
    {
        return false;
    }
    let Some(used) = session.context_used_percentage else {
        return false;
    };
    let handoff = session.handoff_view.as_ref().unwrap_or(&Value::Null);
    handoff["enabled"].as_bool() == Some(true)
        && handoff["threshold_percent"]
            .as_f64()
            .is_some_and(|threshold| used >= threshold)
}

/// The parent's plain `sm send` to its auto-retired child is refused, so a
/// parent picks a fresh agent for new work and restores an old one only on
/// purpose with `sm send --restore` (sm#2625). Returns the refusal, if any.
/// Anyone else's message, and every queued delivery, still restores it.
pub(super) fn parent_must_restore(
    state: &AppState,
    identifier: &str,
    payload: &SendCoreInputRequest,
) -> Result<Option<SessionRecord>, ApiError> {
    if !payload.from_sm_send || payload.restore {
        return Ok(None);
    }
    let Some(named) = state.session_store.get_session(identifier)? else {
        return Ok(None);
    };
    // A child that handed off: the send goes to its successor, so judge that.
    let session = forward_handed_off(state, named.clone())?;
    let sender = payload.sender_session_id.as_deref();
    let from_parent = sender.is_some()
        && [&named, &session]
            .iter()
            .any(|record| record.parent_session_id.as_deref() == sender);
    Ok((from_parent && messages::restores(&session)).then_some(session))
}

/// What the parent reads when `parent_must_restore` refuses its send.
pub(super) fn parent_must_restore_detail(session: &SessionRecord) -> String {
    let name = session_target_name(session).unwrap_or_else(|| session.id.clone());
    format!(
        "Not sent: {name} ({}) was retired after it went idle. Spawn a fresh agent for new \
         work, or bring this one back with its context: sm send --restore {} <message>",
        session.id, session.id
    )
}

/// `sm send` to an auto-retired agent restores it before the send, which
/// then queues as for any live agent. When the restore fails, the send goes
/// where a reply would: its successor, else its parent (spec 1821 E3).
/// Returns the session to send to instead, if any.
pub(super) async fn restore_send_target(
    state: &Arc<AppState>,
    identifier: &str,
) -> Result<Option<String>, ApiError> {
    let Some(session) = state.session_store.get_session(identifier)? else {
        return Ok(None);
    };
    let session = forward_handed_off(state, session)?;
    if !messages::restores(&session) {
        return Ok(None);
    }
    let id = session.id.clone();
    let restored = ready_for_message_async(state, session).await;
    Ok(match restored {
        Some(_) => None,
        None => messages::live_recipient(state, &id).map(|fallback| fallback.id),
    })
}

#[cfg(test)]
mod tests;

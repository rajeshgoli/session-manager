//! The session-store half of a handoff (spec Appendices E-H): accepting
//! `sm handoff`, the state transitions, and moving what the JSON store
//! addresses to the predecessor. A child module of `sessions`, so it shares
//! the store's write guard and raw-state helpers. `http/handoff.rs` drives
//! the steps in order and moves the SQLite rows.

use super::*;
use crate::handoff::execute::{self, HandoffNote, RESTARTED_ERROR};
use crate::handoff::policy::{self, HandoffPhase, HandoffRecord, HandoffTrigger};

/// What `POST /sessions/{id}/handoff` did (Appendix E).
#[derive(Debug, PartialEq)]
pub enum HandoffAcceptOutcome {
    /// `ready` means the agent is already idle, so the successor starts now.
    Accepted {
        ready: bool,
    },
    Forbidden,
    NotFound,
    Conflict(String),
    Incomplete(Vec<String>),
}

/// What a successor is created with (Appendix F.2, F.3).
#[derive(Debug, Clone, PartialEq)]
pub struct SuccessorPlan {
    pub predecessor_id: String,
    pub predecessor_name: String,
    pub successor_name: String,
    pub provider: String,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub working_dir: String,
    pub node: String,
    pub parent_session_id: Option<String>,
}

/// A handoff the driver should act on.
#[derive(Debug, Clone, PartialEq)]
pub enum HandoffWork {
    /// Accepted and the agent's turn has ended: start the successor.
    Start(String),
    /// Interrupted after the successor existed: resume the transfer.
    Resume {
        predecessor_id: String,
        successor_id: String,
    },
    /// Already-`failed` deferred handoff with a retained dead successor whose
    /// failed launch has not yet been checked for provably-unsubmitted recovery.
    RecoverFailed {
        predecessor_id: String,
        successor_id: String,
    },
}

/// How to finalize a predecessor's `handoff` record after rolling back a
/// provably-unsubmitted failed deferred launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollbackHandoffMode {
    /// Bounded retries exhausted while the predecessor stayed idle: transition
    /// to `failed` with `successor_session_id: None` and queue D.6 so the
    /// predecessor can retry with its saved note.
    FailAndNotify,
    /// Predecessor took new turns (or an already-`failed` deferred handoff is
    /// being auto-recovered): reset `handoff` to `None` and re-evaluate policy
    /// so it is freshly asked for an up-to-date note.
    ResetAndReask,
}

/// Snapshot of a predecessor's state needed when deciding how to handle a
/// failed deferred launch (retry with backoff vs rollback vs fresh re-ask).
#[derive(Debug, Clone)]
pub(crate) struct HandoffPredecessorRecoveryState {
    pub record: HandoffRecord,
    pub stopped: bool,
    pub auto_retired: bool,
    pub took_new_turn: bool,
    pub superseded_count: usize,
}

/// The JSON-store facts the successor's brief needs.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HandoffFacts {
    pub predecessor_name: String,
    pub percent: Option<f64>,
    pub note: String,
    pub working_dir: String,
    pub roles: Vec<String>,
    pub children: Vec<String>,
    pub original_brief: Option<String>,
}

pub(super) fn raw_handoff_record(session: &Map<String, Value>) -> Option<HandoffRecord> {
    HandoffRecord::from_session(session).and_then(Result::ok)
}

pub(super) fn write_handoff_record(session: &mut Map<String, Value>, record: &HandoffRecord) {
    session.insert(policy::STATE_KEY.to_owned(), record.to_json());
}

/// Accepted, spawning and transferring hold every message for the successor:
/// a message typed into the predecessor now would start a turn in a session
/// about to retire.
pub(super) fn handoff_fences_delivery_raw(session: &Map<String, Value>) -> bool {
    raw_handoff_record(session).is_some_and(|record| {
        matches!(
            record.state,
            HandoffPhase::Accepted | HandoffPhase::Spawning | HandoffPhase::Transferring
        )
    })
}

fn raw_session_is_idle(session: &Map<String, Value>) -> bool {
    !raw_session_is_stopped(session) && effective_raw_session_status(session) == "idle"
}

pub(crate) fn raw_session_is_auto_retired(session: &Map<String, Value>) -> bool {
    completion_status_is_retired(json_text(session.get("completion_status")).as_deref())
        && session
            .get("terminal_provenance")
            .and_then(|provenance| provenance.get("source"))
            .and_then(Value::as_str)
            == Some(AUTO_RETIRE_SOURCE)
}

/// True when a live predecessor has resumed work since the handoff began
/// spawning/transferring (making the previously accepted handoff note stale).
pub(crate) fn predecessor_took_new_turn(
    predecessor: &Map<String, Value>,
    record: &HandoffRecord,
    earliest_launch_created_at: Option<&str>,
) -> bool {
    if raw_session_is_stopped(predecessor) {
        return false;
    }
    if !raw_session_is_idle(predecessor) {
        return true;
    }
    let Some(baseline) = record
        .transfer_started_at
        .as_deref()
        .or(earliest_launch_created_at)
        .or(record.accepted_at.as_deref())
    else {
        return false;
    };
    [
        "activity_turn_start_hook_at",
        "last_activity",
        "last_tool_call",
    ]
    .iter()
    .any(|field| {
        json_text(predecessor.get(*field))
            .as_deref()
            .is_some_and(|ts| timestamp_is_after(ts, baseline))
    })
}

fn replace_text_field(object: &mut Map<String, Value>, key: &str, from: &str, to: &str) -> bool {
    if json_text(object.get(key)).as_deref() == Some(from) {
        object.insert(key.to_owned(), Value::String(to.to_owned()));
        true
    } else {
        false
    }
}

pub(super) fn strip_legacy_handoff_record(record: &mut Value) -> bool {
    let Some(record) = record.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    for key in [
        "pending_handoff_path",
        "pending_handoff_recorded_at",
        "claude_handoff_in_progress_at",
        "pending_handoff_event_offset",
    ] {
        changed |= record.remove(key).is_some();
    }
    changed
}

const REPOINTED_SESSION_FIELDS: [&str; 2] = ["parent_session_id", "context_monitor_notify"];

fn names_predecessor(record: &Value, predecessor: &str) -> bool {
    REPOINTED_SESSION_FIELDS
        .iter()
        .any(|field| record[*field].as_str() == Some(predecessor))
}

/// Re-point `keys` of every entry of a top-level array.
fn repoint_array_entries(state: &mut Value, array: &str, keys: &[&str], from: &str, to: &str) {
    let Some(entries) = state.get_mut(array).and_then(Value::as_array_mut) else {
        return;
    };
    for entry in entries.iter_mut().filter_map(Value::as_object_mut) {
        for key in keys {
            replace_text_field(entry, key, from, to);
        }
    }
}

impl SessionStore {
    /// Retry a failed launch with its existing stored row and provenance intact.
    pub fn resubmit_handoff(&self, id: &str, requester: &str) -> Result<HandoffAcceptOutcome> {
        if requester != id {
            return Ok(HandoffAcceptOutcome::Forbidden);
        }
        let _submission = self.lock_opencode_submission(id)?;
        let _guard = self.write_guard()?;
        self.thaw_lineage_locked(&_guard, &[id])?;
        let mut state = self.load_raw_json_value()?;
        let Some(session) = session_object_mut(ensure_sessions_array_mut(&mut state)?, id) else {
            return Ok(HandoffAcceptOutcome::NotFound);
        };
        let Some(mut record) = raw_handoff_record(session) else {
            return Ok(HandoffAcceptOutcome::Conflict(
                "no failed handoff to resubmit".into(),
            ));
        };
        if record.state != HandoffPhase::Failed
            || !record.note.as_ref().is_some_and(|n| n["kind"] == "stored")
        {
            return Ok(HandoffAcceptOutcome::Conflict(
                "no failed stored note to resubmit".into(),
            ));
        }
        if raw_session_is_stopped(session)
            || opencode_lifecycle_pending(session)
            || record.successor_session_id.is_some()
        {
            if let Some(successor_id) = record
                .successor_session_id
                .as_deref()
                .filter(|_| json_text(session.get("provider")).as_deref() != Some("opencode"))
            {
                return Ok(HandoffAcceptOutcome::Conflict(format!(
                    "previous handoff failed after transferring work to {successor_id}; inspect retained diagnostics before starting another handoff"
                )));
            }
            return Ok(HandoffAcceptOutcome::Conflict(
                "handoff retry is not ready".into(),
            ));
        }
        record.state = HandoffPhase::Accepted;
        record.accepted_at = Some(now_rfc3339());
        record.error = None;
        record.failed_at = None;
        record.completeness_warned_at = None;
        record.transfer_started_at = None;
        record.launch_retry_count = 0;
        record.next_retry_at = None;
        record.recovery_checked_launch_id = None;
        write_handoff_record(session, &record);
        let ready = raw_session_is_idle(session);
        // Verify custody before committing acceptance. A missing row must not launch.
        self.handoff_note_view(id, false, false)?;
        self.write_raw_json_value(&state)?;
        Ok(HandoffAcceptOutcome::Accepted { ready })
    }

    /// `sm handoff --link|--path` (Appendix E).
    pub fn accept_handoff(
        &self,
        session_id: &str,
        requester_session_id: &str,
        note: &HandoffNote,
    ) -> Result<HandoffAcceptOutcome> {
        if requester_session_id.trim() != session_id {
            return Ok(HandoffAcceptOutcome::Forbidden);
        }
        let _submission = self.lock_opencode_submission(session_id)?;
        let _guard = self.write_guard()?;
        self.thaw_lineage_locked(&_guard, &[session_id])?;
        let mut state = self.load_raw_json_value()?;
        if raw_session_object(&state, session_id).is_some_and(|session| {
            json_text(session.get("provider")).as_deref() == Some("opencode")
                && json_text(session.get("successor_session_id")).is_none()
                && raw_handoff_record(session).is_some_and(|record| {
                    record.state == HandoffPhase::Failed && record.successor_session_id.is_some()
                })
        }) {
            return Ok(HandoffAcceptOutcome::Conflict(
                "failed Opencode handoff successor cleanup is still completing".into(),
            ));
        }
        let requirements = if note.kind == crate::handoff::execute::NoteKind::Text {
            self.handoff_items(&state, session_id)?
        } else {
            Vec::new()
        };
        let sessions = ensure_sessions_array_mut(&mut state)?;
        let Some(session) = session_object_mut(sessions, session_id) else {
            return Ok(HandoffAcceptOutcome::NotFound);
        };
        if raw_session_is_stopped(session) {
            return Ok(HandoffAcceptOutcome::Conflict(
                "session is not running".to_owned(),
            ));
        }
        if opencode_lifecycle_pending(session) {
            return Ok(HandoffAcceptOutcome::Conflict(
                "Opencode lifecycle change is still completing".into(),
            ));
        }
        let now = now_rfc3339();
        if raw_handoff_record(session).is_none_or(|r| r.state == HandoffPhase::Failed) {
            session.remove("opencode_handoff_delivery_blocked_at");
            session.remove("opencode_handoff_delivery_last_attempt_at");
        }
        let record = match raw_handoff_record(session) {
            Some(record)
                if matches!(
                    record.state,
                    HandoffPhase::Spawning | HandoffPhase::Transferring | HandoffPhase::Done
                ) =>
            {
                return Ok(HandoffAcceptOutcome::Conflict(
                    "handoff already in progress".to_owned(),
                ));
            }
            Some(record)
                if record.state == HandoffPhase::Failed
                    && record.successor_session_id.is_some() =>
            {
                let successor_id = record.successor_session_id.as_deref().unwrap_or_default();
                return Ok(HandoffAcceptOutcome::Conflict(format!(
                    "previous handoff failed after transferring work to {successor_id}; inspect retained diagnostics before starting another handoff"
                )));
            }
            Some(mut record) => {
                record.state = HandoffPhase::Accepted;
                record.error = None;
                record.failed_at = None;
                record
            }
            None => HandoffRecord {
                asked_at: None,
                asked_percent: None,
                ..HandoffRecord::asked(HandoffTrigger::Voluntary, &now, None)
            },
        };
        if note.kind == crate::handoff::execute::NoteKind::Text {
            crate::sessions::handoff_notes::note_text(note.value.as_bytes(), false)?;
            if !matches!(note.source.as_deref(), Some("draft" | "file")) {
                anyhow::bail!("note.source must be draft or file");
            }
            if record.completeness_warned_at.is_none()
                && session.get("handoff_completeness_warned_at").is_none()
            {
                let missing =
                    crate::sessions::handoff_notes::missing_items(&requirements, &note.value);
                if !missing.is_empty() {
                    session.insert("handoff_completeness_warned_at".into(), json!(now));
                    if session.contains_key("handoff") {
                        let mut warned = record;
                        warned.completeness_warned_at = Some(now);
                        write_handoff_record(session, &warned);
                    }
                    self.write_raw_json_value(&state)?;
                    return Ok(HandoffAcceptOutcome::Incomplete(missing));
                }
            }
        }
        let stored_note = if note.kind == crate::handoff::execute::NoteKind::Text {
            json!({"kind":"stored", "value":format!("handoff_notes:{session_id}")})
        } else {
            note.to_json()
        };
        let record = HandoffRecord {
            state: HandoffPhase::Accepted,
            note: Some(stored_note),
            accepted_at: Some(now),
            completeness_warned_at: None,
            transfer_started_at: None,
            launch_retry_count: 0,
            next_retry_at: None,
            recovery_checked_launch_id: None,
            ..record
        };
        session.remove("handoff_completeness_warned_at");
        write_handoff_record(session, &record);
        let ready = raw_session_is_idle(session);
        if note.kind == crate::handoff::execute::NoteKind::Text {
            self.save_handoff_note(&state, session_id, note)?;
        }
        self.write_raw_json_value(&state)?;
        Ok(HandoffAcceptOutcome::Accepted { ready })
    }

    /// Move an accepted handoff whose agent is idle to `spawning` and return
    /// what to create. Only one caller wins; the rest get `None` (F.1).
    pub fn claim_handoff_start(&self, session_id: &str) -> Result<Option<SuccessorPlan>> {
        let _submission = self.lock_opencode_submission(session_id)?;
        let _guard = self.write_guard()?;
        self.thaw_lineage_locked(&_guard, &[session_id])?;
        let mut state = self.load_raw_json_value()?;
        let sessions = ensure_sessions_array_mut(&mut state)?;
        let Some(session) = session_object_mut(sessions, session_id) else {
            return Ok(None);
        };
        let Some(mut record) = raw_handoff_record(session) else {
            return Ok(None);
        };
        if record.state != HandoffPhase::Accepted
            || !raw_session_is_idle(session)
            || opencode_lifecycle_pending(session)
        {
            return Ok(None);
        }
        record.state = HandoffPhase::Spawning;
        record.transfer_started_at = Some(now_rfc3339());
        record.launch_retry_count = 0;
        record.next_retry_at = None;
        record.recovery_checked_launch_id = None;
        write_handoff_record(session, &record);
        let predecessor_name = raw_session_display_name(session, session_id);
        let text = |key: &str| json_text(session.get(key)).filter(|value| !value.is_empty());
        let plan = SuccessorPlan {
            predecessor_id: session_id.to_owned(),
            successor_name: execute::successor_name(&predecessor_name),
            predecessor_name,
            provider: text("provider").unwrap_or_else(default_provider),
            model: text("model"),
            reasoning_effort: text("reasoning_effort"),
            working_dir: text("working_dir").unwrap_or_default(),
            node: text("node").unwrap_or_else(default_node),
            parent_session_id: text("parent_session_id"),
        };
        self.write_raw_json_value(&state)?;
        Ok(Some(plan))
    }

    /// Starts the transfer of an auto-retired seat without restoring its
    /// process. This is the context-limit counterpart of `claim_handoff_start`:
    /// it creates the same successor plan and leaves the predecessor retired.
    pub fn claim_retired_handoff_start(
        &self,
        session_id: &str,
        note: &HandoffNote,
    ) -> Result<Option<SuccessorPlan>> {
        let _submission = self.lock_opencode_submission(session_id)?;
        let _guard = self.write_guard()?;
        self.thaw_lineage_locked(&_guard, &[session_id])?;
        let mut state = self.load_raw_json_value()?;
        let snapshot = snapshot_from_raw_value(&state)?;
        let Some(existing) = snapshot
            .sessions
            .iter()
            .find(|session| session.id == session_id)
        else {
            return Ok(None);
        };
        if !existing.auto_retired() || existing.successor_session_id.is_some() {
            return Ok(None);
        }
        let sessions = ensure_sessions_array_mut(&mut state)?;
        let Some(session) = session_object_mut(sessions, session_id) else {
            return Ok(None);
        };
        if raw_handoff_record(session).is_some_and(|record| {
            !matches!(record.state, HandoffPhase::Asked | HandoffPhase::Failed)
        }) {
            return Ok(None);
        }
        let now = now_rfc3339();
        let mut record = HandoffRecord::asked(
            HandoffTrigger::Context,
            &now,
            session
                .get("context_used_percentage")
                .and_then(Value::as_f64),
        );
        record.state = HandoffPhase::Spawning;
        record.note = Some(note.to_json());
        record.accepted_at = Some(now.clone());
        record.transfer_started_at = Some(now);
        record.launch_retry_count = 0;
        record.next_retry_at = None;
        record.recovery_checked_launch_id = None;
        write_handoff_record(session, &record);
        let predecessor_name = raw_session_display_name(session, session_id);
        let text = |key: &str| json_text(session.get(key)).filter(|value| !value.is_empty());
        let plan = SuccessorPlan {
            predecessor_id: session_id.to_owned(),
            successor_name: execute::successor_name(&predecessor_name),
            predecessor_name,
            provider: text("provider").unwrap_or_else(default_provider),
            model: text("model"),
            reasoning_effort: text("reasoning_effort"),
            working_dir: text("working_dir").unwrap_or_default(),
            node: text("node").unwrap_or_else(default_node),
            parent_session_id: text("parent_session_id"),
        };
        self.write_raw_json_value(&state)?;
        Ok(Some(plan))
    }

    /// The successor exists but no work has moved yet. Persist recovery before
    /// any wait or delivery-resolution gate can defer the driver.
    pub(crate) fn record_opencode_handoff_successor(
        &self,
        predecessor_id: &str,
        successor_id: &str,
    ) -> Result<()> {
        let _submission = self.lock_opencode_submission(predecessor_id)?;
        let _guard = self.write_guard()?;
        self.thaw_lineage_locked(&_guard, &[predecessor_id, successor_id])?;
        let mut state = self.load_raw_json_value()?;
        let successor =
            raw_session_object(&state, successor_id).context("handoff successor disappeared")?;
        if json_text(successor.get("provider")).as_deref() != Some("opencode")
            || raw_session_is_stopped(successor)
        {
            anyhow::bail!("Opencode handoff successor is not running")
        }
        let predecessor =
            session_object_mut(ensure_sessions_array_mut(&mut state)?, predecessor_id)
                .context("handoff predecessor disappeared")?;
        let mut record = raw_handoff_record(predecessor).context("handoff disappeared")?;
        if !matches!(
            record.state,
            HandoffPhase::Spawning | HandoffPhase::Transferring
        ) || record
            .successor_session_id
            .as_deref()
            .is_some_and(|existing| existing != successor_id)
        {
            anyhow::bail!("handoff changed before its successor could be recorded")
        }
        record.state = HandoffPhase::Transferring;
        record.successor_session_id = Some(successor_id.into());
        write_handoff_record(predecessor, &record);
        self.write_raw_json_value(&state)
    }

    /// F.5: the successor could not be created. Nothing moved; the agent is
    /// told and keeps its work.
    pub fn fail_handoff(&self, session_id: &str, error: &str) -> Result<()> {
        let _guard = self.write_guard()?;
        self.thaw_lineage_locked(&_guard, &[session_id])?;
        let mut state = self.load_raw_json_value()?;
        let sessions = ensure_sessions_array_mut(&mut state)?;
        let Some(session) = session_object_mut(sessions, session_id) else {
            return Ok(());
        };
        let Some(mut record) = raw_handoff_record(session) else {
            return Ok(());
        };
        if record.state != HandoffPhase::Spawning {
            return Ok(());
        }
        record.state = HandoffPhase::Failed;
        record.error = Some(error.to_owned());
        record.failed_at = Some(now_rfc3339());
        write_handoff_record(session, &record);
        let runtime = self.delivery_runtime.clone();
        let mut text = execute::failed_text(error);
        if record.note.as_ref().is_some_and(|n| n["kind"] == "stored") {
            text.push_str(" Your note is saved; run `sm handoff` to retry with it.");
        }
        self.queue_parent_message(
            &mut state,
            session_id,
            session_id,
            &text,
            policy::DELIVERY_MODE,
            policy::MESSAGE_CATEGORY,
            runtime.as_ref(),
        )?;
        self.write_raw_json_value(&state)
    }

    /// Reverse `transfer_handoff_json` when a deferred successor launch failed
    /// before any byte of the initial brief was accepted and its runtime is
    /// confirmed absent. Returns every JSON-store obligation to the
    /// predecessor, retires the dead successor, clears `successor_session_id`,
    /// un-fences delivery, and either marks `failed` with D.6 or resets and
    /// re-evaluates policy for a fresh handoff ask.
    pub fn rollback_handoff_json(
        &self,
        predecessor_id: &str,
        successor_id: &str,
        error: &str,
    ) -> Result<()> {
        self.rollback_handoff_json_with_mode(
            predecessor_id,
            successor_id,
            error,
            RollbackHandoffMode::FailAndNotify,
            "the owner",
        )
    }

    pub fn rollback_handoff_json_with_mode(
        &self,
        predecessor_id: &str,
        successor_id: &str,
        error: &str,
        mode: RollbackHandoffMode,
        owner_name: &str,
    ) -> Result<()> {
        let _guard = self.write_guard()?;
        let affected = self.cold_reference_ids(&REPOINTED_SESSION_FIELDS, successor_id)?;
        self.thaw_locked(&_guard, |record| {
            (record["id"]
                .as_str()
                .is_some_and(|id| affected.contains(id))
                && names_predecessor(record, successor_id))
                || [predecessor_id, successor_id]
                    .contains(&record["id"].as_str().unwrap_or_default())
        })?;
        let mut state = self.load_raw_json_value()?;
        let now = now_rfc3339();
        let (predecessor_live, has_stored_note, previous_trigger) = {
            let sessions = ensure_sessions_array_mut(&mut state)?;
            let predecessor_matches = session_object(sessions, predecessor_id)
                .and_then(raw_handoff_record)
                .is_some_and(|record| {
                    matches!(
                        record.state,
                        HandoffPhase::Spawning | HandoffPhase::Transferring
                    ) || (record.state == HandoffPhase::Failed
                        && record.successor_session_id.as_deref() == Some(successor_id))
                });
            if !predecessor_matches {
                return Ok(());
            }
            for session in sessions.iter_mut().filter_map(Value::as_object_mut) {
                if json_text(session.get("id")).as_deref() == Some(successor_id) {
                    continue;
                }
                for field in REPOINTED_SESSION_FIELDS {
                    replace_text_field(session, field, successor_id, predecessor_id);
                }
            }
            if let Some(successor) = session_object_mut(sessions, successor_id) {
                if json_text(successor.get("predecessor_session_id")).as_deref()
                    == Some(predecessor_id)
                {
                    successor.remove("predecessor_session_id");
                }
                for key in [
                    "autopm_authorized",
                    "is_em",
                    "role",
                    "context_monitor_enabled",
                    "context_monitor_notify",
                    "context_monitor_notify_source",
                    "context_monitor_threshold_percentages",
                    "context_monitor_warning_percentage",
                    "context_monitor_critical_percentage",
                ] {
                    successor.remove(key);
                }
                successor.insert("status".to_owned(), Value::String("stopped".to_owned()));
                if successor.get("stopped_at").is_none_or(Value::is_null) {
                    successor.insert("stopped_at".to_owned(), Value::String(now.clone()));
                }
                successor.insert(
                    "completion_status".to_owned(),
                    Value::String("retired".to_owned()),
                );
                successor.insert("completed_at".to_owned(), Value::String(now.clone()));
                successor.insert(
                    "completion_message".to_owned(),
                    Value::String("handoff launch failed".to_owned()),
                );
            }
            let Some(predecessor) = session_object_mut(sessions, predecessor_id) else {
                return Ok(());
            };
            if json_text(predecessor.get("successor_session_id")).as_deref() == Some(successor_id) {
                predecessor.remove("successor_session_id");
            }
            let Some(mut record) = raw_handoff_record(predecessor) else {
                return Ok(());
            };
            let has_stored_note = record.note.as_ref().is_some_and(|n| n["kind"] == "stored");
            let previous_trigger = record.trigger;
            match mode {
                RollbackHandoffMode::FailAndNotify => {
                    record.state = HandoffPhase::Failed;
                    record.error = Some(error.to_owned());
                    record.failed_at = Some(now.clone());
                    record.successor_session_id = None;
                    record.next_retry_at = None;
                    record.recovery_checked_launch_id = None;
                    write_handoff_record(predecessor, &record);
                }
                RollbackHandoffMode::ResetAndReask => {
                    predecessor.remove(policy::STATE_KEY);
                }
            }
            (
                !raw_session_is_stopped(predecessor),
                has_stored_note,
                previous_trigger,
            )
        };
        repoint_array_entries(
            &mut state,
            "agent_registrations",
            &["session_id"],
            successor_id,
            predecessor_id,
        );
        if let Some(registrations) = state
            .get_mut("agent_registrations")
            .and_then(Value::as_array_mut)
        {
            let mut seen = BTreeSet::new();
            registrations.retain(|entry| {
                let Some(role) = json_text(entry.get("role")) else {
                    return true;
                };
                let Some(session_id) = json_text(entry.get("session_id")) else {
                    return true;
                };
                seen.insert((role, session_id))
            });
        }
        if let Some(object) = state.as_object_mut() {
            replace_text_field(
                object,
                "maintainer_session_id",
                successor_id,
                predecessor_id,
            );
            if let Some(last) = object
                .get_mut("agent_role_last_session_ids")
                .and_then(Value::as_object_mut)
            {
                let roles = last.keys().cloned().collect::<Vec<_>>();
                for role in roles {
                    replace_text_field(last, &role, successor_id, predecessor_id);
                }
            }
            if let Some(deferred) = object
                .get_mut("handoff_deferred_sessions")
                .and_then(Value::as_object_mut)
            {
                deferred.remove(successor_id);
            }
        }
        repoint_array_entries(
            &mut state,
            "retained_parent_wake_registrations",
            &["parent_session_id", "child_session_id"],
            successor_id,
            predecessor_id,
        );
        repoint_array_entries(
            &mut state,
            "retained_remind_registrations",
            &[
                "session_id",
                "target_session_id",
                "cancel_on_reply_session_id",
            ],
            successor_id,
            predecessor_id,
        );
        repoint_array_entries(
            &mut state,
            "retained_stop_notify_states",
            &["session_id", "sender_session_id"],
            successor_id,
            predecessor_id,
        );
        if mode == RollbackHandoffMode::ResetAndReask {
            if let Some(queue) = &self.queue_store {
                queue.cancel_pending_messages_from_sender_category(
                    predecessor_id,
                    policy::MESSAGE_CATEGORY,
                )?;
            }
            self.cleanup_handoff_draft(&state, predecessor_id, true);
        }
        if predecessor_live {
            let runtime = self.delivery_runtime.clone();
            match mode {
                RollbackHandoffMode::FailAndNotify => {
                    let mut text = execute::failed_text(error);
                    if has_stored_note {
                        text.push_str(" Your note is saved; run `sm handoff` to retry with it.");
                    }
                    self.queue_parent_message(
                        &mut state,
                        predecessor_id,
                        predecessor_id,
                        &text,
                        policy::DELIVERY_MODE,
                        policy::MESSAGE_CATEGORY,
                        runtime.as_ref(),
                    )?;
                }
                RollbackHandoffMode::ResetAndReask => {
                    let asked = self.recheck_handoff_policy(
                        &mut state,
                        predecessor_id,
                        false,
                        runtime.as_ref(),
                    )?;
                    if !asked {
                        if previous_trigger == HandoffTrigger::Owner {
                            self.ask_handoff(
                                &mut state,
                                predecessor_id,
                                &policy::AskReason::Owner { owner_name },
                                runtime.as_ref(),
                            )?;
                        } else {
                            let text = format!(
                                "[sm context management] sm could not start your successor: {error}. Your work was returned to you; run `sm handoff` whenever you are ready to hand off with a fresh note."
                            );
                            self.queue_parent_message(
                                &mut state,
                                predecessor_id,
                                predecessor_id,
                                &text,
                                policy::DELIVERY_MODE,
                                policy::MESSAGE_CATEGORY,
                                runtime.as_ref(),
                            )?;
                        }
                    }
                }
            }
        }
        self.write_raw_json_value(&state)
    }

    /// Schedule the next durable backoff retry for a provably-unsubmitted failed
    /// deferred launch while the predecessor remains idle with no new turns
    /// (or auto-retired) and under `MAX_DEFERRED_LAUNCH_RETRIES`.
    pub fn schedule_deferred_handoff_retry(
        &self,
        predecessor_id: &str,
        successor_id: &str,
        error: &str,
    ) -> Result<Option<String>> {
        let _guard = self.write_guard()?;
        self.thaw_lineage_locked(&_guard, &[predecessor_id, successor_id])?;
        let mut state = self.load_raw_json_value()?;
        let launches = session_runtime_launch_records(&state)?;
        let earliest_launch_created_at = launches
            .iter()
            .filter(|record| record.session_id == successor_id && record.operation_kind == "create")
            .map(|record| record.created_at.as_str())
            .min()
            .map(str::to_owned);
        let superseded_count = launches
            .iter()
            .filter(|record| {
                record.session_id == successor_id
                    && record.operation_kind == "create"
                    && record.status == SUPERSEDED_LAUNCH_STATUS
            })
            .count();
        if superseded_count >= policy::MAX_DEFERRED_LAUNCH_RETRIES as usize {
            return Ok(None);
        }
        let scheduled = {
            let sessions = ensure_sessions_array_mut(&mut state)?;
            let Some(predecessor) = session_object_mut(sessions, predecessor_id) else {
                return Ok(None);
            };
            let Some(mut record) = raw_handoff_record(predecessor) else {
                return Ok(None);
            };
            if record.state != HandoffPhase::Transferring
                || record.successor_session_id.as_deref() != Some(successor_id)
            {
                return Ok(None);
            }
            let auto_retired = raw_session_is_auto_retired(predecessor);
            if !auto_retired
                && (raw_session_is_stopped(predecessor)
                    || predecessor_took_new_turn(
                        predecessor,
                        &record,
                        earliest_launch_created_at.as_deref(),
                    ))
            {
                return Ok(None);
            }
            let Some(backoff_secs) =
                policy::deferred_launch_retry_backoff_secs(record.launch_retry_count)
            else {
                return Ok(None);
            };
            let next_retry_at = (OffsetDateTime::now_utc() + time::Duration::seconds(backoff_secs))
                .format(&Rfc3339)?;
            record.next_retry_at = Some(next_retry_at.clone());
            record.error = Some(error.to_owned());
            write_handoff_record(predecessor, &record);
            next_retry_at
        };
        self.write_raw_json_value(&state)?;
        Ok(Some(scheduled))
    }

    /// Record that a `failed` deferred handoff's failed launch was checked and
    /// could not be proven unsubmitted, so the sweeper does not re-probe it.
    pub fn mark_failed_handoff_recovery_checked(
        &self,
        predecessor_id: &str,
        successor_id: &str,
        launch_id: &str,
    ) -> Result<()> {
        let _guard = self.write_guard()?;
        self.thaw_lineage_locked(&_guard, &[predecessor_id, successor_id])?;
        let mut state = self.load_raw_json_value()?;
        let changed = {
            let sessions = ensure_sessions_array_mut(&mut state)?;
            let Some(predecessor) = session_object_mut(sessions, predecessor_id) else {
                return Ok(());
            };
            let Some(mut record) = raw_handoff_record(predecessor) else {
                return Ok(());
            };
            if record.state != HandoffPhase::Failed
                || record.successor_session_id.as_deref() != Some(successor_id)
            {
                return Ok(());
            }
            record.recovery_checked_launch_id = Some(launch_id.to_owned());
            write_handoff_record(predecessor, &record);
            true
        };
        if changed {
            self.write_raw_json_value(&state)?;
        }
        Ok(())
    }

    /// Snapshot of a predecessor's state needed by the deferred handoff failure
    /// recovery driver.
    pub(crate) fn handoff_predecessor_recovery_state(
        &self,
        predecessor_id: &str,
        successor_id: &str,
    ) -> Result<Option<HandoffPredecessorRecoveryState>> {
        let parsed = self.load_parsed_state()?;
        let Some(predecessor) = raw_session_object(&parsed.raw, predecessor_id) else {
            return Ok(None);
        };
        let Some(record) = raw_handoff_record(predecessor) else {
            return Ok(None);
        };
        let launches = session_runtime_launch_records(&parsed.raw)?;
        let earliest_launch_created_at = launches
            .iter()
            .filter(|launch| launch.session_id == successor_id && launch.operation_kind == "create")
            .map(|launch| launch.created_at.as_str())
            .min();
        let superseded_count = launches
            .iter()
            .filter(|launch| {
                launch.session_id == successor_id
                    && launch.operation_kind == "create"
                    && launch.status == SUPERSEDED_LAUNCH_STATUS
            })
            .count();
        let stopped = raw_session_is_stopped(predecessor);
        let auto_retired = raw_session_is_auto_retired(predecessor);
        let took_new_turn =
            !stopped && predecessor_took_new_turn(predecessor, &record, earliest_launch_created_at);
        Ok(Some(HandoffPredecessorRecoveryState {
            record,
            stopped,
            auto_retired,
            took_new_turn,
            superseded_count,
        }))
    }

    /// Finalize a deferred handoff whose successor launch failed after brief
    /// submission became uncertain or teardown was inconclusive. Keeps the
    /// transferred work retained on the successor, transitions the predecessor
    /// out of `transferring` to `failed` (un-fencing delivery and stopping the
    /// retry sweep), and notifies a live predecessor.
    pub fn fail_handoff_after_launch_failure(
        &self,
        predecessor_id: &str,
        successor_id: &str,
        error: &str,
        launch_id: Option<&str>,
    ) -> Result<()> {
        let _guard = self.write_guard()?;
        self.thaw_lineage_locked(&_guard, &[predecessor_id, successor_id])?;
        let mut state = self.load_raw_json_value()?;
        let successor_name = raw_session_object(&state, successor_id)
            .map(|session| raw_session_display_name(session, successor_id))
            .unwrap_or_else(|| successor_id.to_owned());
        let predecessor_live = {
            let sessions = ensure_sessions_array_mut(&mut state)?;
            let Some(predecessor) = session_object_mut(sessions, predecessor_id) else {
                return Ok(());
            };
            let Some(mut record) = raw_handoff_record(predecessor) else {
                return Ok(());
            };
            if record.state != HandoffPhase::Transferring {
                return Ok(());
            }
            record.state = HandoffPhase::Failed;
            record.error = Some(error.to_owned());
            record.failed_at = Some(now_rfc3339());
            record.successor_session_id = Some(successor_id.to_owned());
            record.next_retry_at = None;
            record.recovery_checked_launch_id = launch_id.map(ToOwned::to_owned);
            write_handoff_record(predecessor, &record);
            !raw_session_is_stopped(predecessor)
        };
        if predecessor_live {
            let runtime = self.delivery_runtime.clone();
            let text = format!(
                "[sm context management] sm could not finish starting your successor {successor_name} ({successor_id}): {error}. Your work was already moved to {successor_name} ({successor_id}); inspect retained diagnostics before starting another handoff."
            );
            self.queue_parent_message(
                &mut state,
                predecessor_id,
                predecessor_id,
                &text,
                policy::DELIVERY_MODE,
                policy::MESSAGE_CATEGORY,
                runtime.as_ref(),
            )?;
        }
        self.write_raw_json_value(&state)
    }

    /// A child of the parent's provider starts with the parent's context
    /// management (sm#2625): its context monitor, with alerts the parent
    /// sent itself going to the child, and its per-agent handoff policy.
    /// The child or the owner changes either afterwards as for any agent.
    pub fn inherit_context_management(&self, parent_id: &str, child_id: &str) -> Result<()> {
        let _guard = self.write_guard()?;
        self.thaw_ids_locked(&_guard, &[parent_id, child_id])?;
        let mut state = self.load_raw_json_value()?;
        let sessions = ensure_sessions_array_mut(&mut state)?;
        let Some(parent) = session_object(sessions, parent_id) else {
            return Ok(());
        };
        let provider = json_text(parent.get("provider"));
        let monitored = parent.get("context_monitor_enabled") == Some(&Value::Bool(true));
        let inherited = [
            policy::OVERRIDE_KEY,
            "context_monitor_enabled",
            "context_monitor_notify",
            "context_monitor_notify_source",
            "context_monitor_threshold_percentages",
            "context_monitor_warning_percentage",
            "context_monitor_critical_percentage",
        ]
        .iter()
        .filter(|key| monitored || **key == policy::OVERRIDE_KEY)
        .filter_map(|key| {
            parent
                .get(*key)
                .filter(|value| !value.is_null())
                .map(|value| (*key, value.clone()))
        })
        .collect::<Vec<_>>();
        if inherited.is_empty() {
            return Ok(());
        }
        let Some(child) = session_object_mut(sessions, child_id) else {
            return Ok(());
        };
        if json_text(child.get("provider")) != provider {
            return Ok(());
        }
        for (key, value) in inherited {
            if key == policy::OVERRIDE_KEY && child.get(key).is_some_and(|v| !v.is_null()) {
                continue;
            }
            child.insert(key.to_owned(), value);
        }
        replace_text_field(child, "context_monitor_notify", parent_id, child_id);
        reset_context_oneshot_flags(child);
        self.write_raw_json_value(&state)
    }

    /// G step 1, then every JSON-store row of the transfer table. Safe to
    /// repeat: each change is `where <field> = predecessor`.
    pub fn transfer_handoff_json(&self, predecessor_id: &str, successor_id: &str) -> Result<()> {
        let _guard = self.write_guard()?;
        let affected = self.cold_reference_ids(&REPOINTED_SESSION_FIELDS, predecessor_id)?;
        self.thaw_locked(&_guard, |record| {
            (record["id"]
                .as_str()
                .is_some_and(|id| affected.contains(id))
                && names_predecessor(record, predecessor_id))
                || [predecessor_id, successor_id]
                    .contains(&record["id"].as_str().unwrap_or_default())
        })?;
        let mut state = self.load_raw_json_value()?;
        let sessions = ensure_sessions_array_mut(&mut state)?;
        let Some(predecessor) = session_object_mut(sessions, predecessor_id) else {
            anyhow::bail!("predecessor {predecessor_id} disappeared during handoff");
        };
        // Step 1: lineage and `transferring`.
        predecessor.insert(
            "successor_session_id".to_owned(),
            Value::String(successor_id.to_owned()),
        );
        if let Some(mut record) = raw_handoff_record(predecessor) {
            if record.state == HandoffPhase::Spawning {
                record.state = HandoffPhase::Transferring;
            }
            record.successor_session_id = Some(successor_id.to_owned());
            write_handoff_record(predecessor, &record);
        }
        let inherited = [
            policy::OVERRIDE_KEY,
            "autopm_authorized",
            "is_em",
            "role",
            "context_monitor_enabled",
            "context_monitor_notify",
            "context_monitor_notify_source",
            "context_monitor_threshold_percentages",
            "context_monitor_warning_percentage",
            "context_monitor_critical_percentage",
        ]
        .iter()
        .filter_map(|key| {
            predecessor
                .get(*key)
                .filter(|value| !value.is_null())
                .map(|value| (*key, value.clone()))
        })
        .collect::<Vec<_>>();
        let Some(successor) = session_object_mut(sessions, successor_id) else {
            anyhow::bail!("successor {successor_id} disappeared during handoff");
        };
        successor.insert(
            "predecessor_session_id".to_owned(),
            Value::String(predecessor_id.to_owned()),
        );
        for (key, value) in inherited {
            if key == policy::OVERRIDE_KEY && successor.contains_key(key) {
                continue;
            }
            successor.insert(key.to_owned(), value);
        }
        replace_text_field(
            successor,
            "context_monitor_notify",
            predecessor_id,
            successor_id,
        );
        reset_context_oneshot_flags(successor);
        // Children, and sessions whose context alerts go to the predecessor.
        for session in sessions.iter_mut().filter_map(Value::as_object_mut) {
            if json_text(session.get("id")).as_deref() == Some(successor_id) {
                continue;
            }
            for field in REPOINTED_SESSION_FIELDS {
                replace_text_field(session, field, predecessor_id, successor_id);
            }
        }
        // Registered roles.
        repoint_array_entries(
            &mut state,
            "agent_registrations",
            &["session_id"],
            predecessor_id,
            successor_id,
        );
        if let Some(object) = state.as_object_mut() {
            replace_text_field(
                object,
                "maintainer_session_id",
                predecessor_id,
                successor_id,
            );
            if let Some(last) = object
                .get_mut("agent_role_last_session_ids")
                .and_then(Value::as_object_mut)
            {
                let roles = last.keys().cloned().collect::<Vec<_>>();
                for role in roles {
                    replace_text_field(last, &role, predecessor_id, successor_id);
                }
            }
        }
        // The JSON mirrors of the queue tables `hand_off_rows` moves.
        repoint_array_entries(
            &mut state,
            "retained_parent_wake_registrations",
            &["parent_session_id", "child_session_id"],
            predecessor_id,
            successor_id,
        );
        repoint_array_entries(
            &mut state,
            "retained_remind_registrations",
            &[
                "session_id",
                "target_session_id",
                "cancel_on_reply_session_id",
            ],
            predecessor_id,
            successor_id,
        );
        repoint_array_entries(
            &mut state,
            "retained_stop_notify_states",
            &["session_id", "sender_session_id"],
            predecessor_id,
            successor_id,
        );
        self.write_raw_json_value(&state)
    }

    /// What the brief says (F.4), read after the transfer so it describes
    /// what the successor now holds.
    pub fn handoff_facts(&self, predecessor_id: &str, successor_id: &str) -> Result<HandoffFacts> {
        let parsed_state = self.load_parsed_state()?;
        let state = &parsed_state.raw;
        let predecessor = raw_session_object(state, predecessor_id)
            .with_context(|| format!("predecessor {predecessor_id} not found"))?;
        raw_session_object(state, successor_id)
            .with_context(|| format!("successor {successor_id} not found"))?;
        let record = raw_handoff_record(predecessor);
        let roles = state
            .get("agent_registrations")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|entry| json_text(entry.get("session_id")).as_deref() == Some(successor_id))
            .filter_map(|entry| json_text(entry.get("role")))
            .collect();
        let children = state
            .get("sessions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .filter(|session| {
                json_text(session.get("parent_session_id")).as_deref() == Some(successor_id)
                    && !raw_session_is_stopped(session)
            })
            .filter_map(|session| {
                let id = json_text(session.get("id"))?;
                Some(format!("{} ({id})", raw_session_display_name(session, &id)))
            })
            .collect();
        Ok(HandoffFacts {
            predecessor_name: raw_session_display_name(predecessor, predecessor_id),
            percent: predecessor
                .get("context_used_percentage")
                .and_then(Value::as_f64),
            note: execute::note_value(record.as_ref().and_then(|record| record.note.as_ref())),
            working_dir: json_text(predecessor.get("working_dir")).unwrap_or_default(),
            roles,
            children,
            original_brief: original_brief_path(state, predecessor_id),
        })
    }

    /// Queue the brief to the successor (G step 3) under the stable queue id
    /// `id`, so a resumed transfer never sends it twice. It sorts ahead of
    /// every undelivered message for `ahead_of`. It comes from the
    /// predecessor.
    pub fn queue_handoff_notice(
        &self,
        predecessor_id: &str,
        target_session_id: &str,
        text: &str,
        id: &str,
        ahead_of: &[&str],
    ) -> Result<()> {
        let Some(queue) = &self.queue_store else {
            return Ok(());
        };
        let _guard = self.write_guard()?;
        self.thaw_lineage_locked(&_guard, &[predecessor_id, target_session_id])?;
        let mut state = self.load_raw_json_value()?;
        if raw_session_object(&state, target_session_id).is_none() {
            return Ok(());
        }
        let inserted = queue.enqueue_handoff_notice(
            id,
            target_session_id,
            text,
            policy::DELIVERY_MODE,
            QueueMessageMetadata {
                sender_session_id: Some(predecessor_id.to_owned()),
                message_category: Some(execute::NOTICE_CATEGORY.to_owned()),
                ..QueueMessageMetadata::default()
            },
            ahead_of,
        )?;
        // A resumed transfer still delivers a notice queued before the crash.
        self.drain_after_handoff_raw(&mut state, target_session_id, Some(id))?;
        if !inserted {
            return self.write_raw_json_value(&state);
        }
        push_retained_message_raw(
            &mut state,
            target_session_id,
            text,
            policy::DELIVERY_MODE,
            Some(execute::NOTICE_CATEGORY),
        )?;
        self.write_raw_json_value(&state)
    }

    /// Move messages still waiting for the predecessor to the successor and
    /// deliver what it can. Returns how many moved.
    pub fn hand_off_pending_messages(
        &self,
        predecessor_id: &str,
        successor_id: &str,
    ) -> Result<usize> {
        let Some(queue) = &self.queue_store else {
            return Ok(0);
        };
        let moved = queue.hand_off_messages(predecessor_id, successor_id)?;
        if moved > 0 {
            let _guard = self.write_guard()?;
            self.thaw_lineage_locked(&_guard, &[predecessor_id, successor_id])?;
            let mut state = self.load_raw_json_value()?;
            self.drain_after_handoff_raw(&mut state, successor_id, None)?;
            self.write_raw_json_value(&state)?;
        }
        Ok(moved)
    }

    /// Messages that reached a predecessor after its handoff finished, as
    /// (predecessor, successor) pairs for the sweep to move.
    pub fn stranded_handoff_messages(&self) -> Result<Vec<(String, String)>> {
        // The sweep never creates the queue database.
        let Some(queue) = self
            .queue_store
            .as_ref()
            .filter(|queue| queue.db_path().exists())
        else {
            return Ok(Vec::new());
        };
        let targets = queue.undelivered_targets()?;
        if targets.is_empty() {
            return Ok(Vec::new());
        }
        let parsed_state = self.load_parsed_state()?;
        Ok(targets
            .into_iter()
            .filter_map(|target| {
                let session = raw_session_object(&parsed_state.raw, &target)?;
                let record = raw_handoff_record(session)?;
                if record.state != HandoffPhase::Done {
                    return None;
                }
                let successor = record
                    .successor_session_id
                    .or_else(|| json_text(session.get("successor_session_id")))?;
                Some((target, successor))
            })
            .collect())
    }

    fn drain_after_handoff_raw(
        &self,
        state: &mut Value,
        target_session_id: &str,
        stop_after_message_id: Option<&str>,
    ) -> Result<()> {
        let (Some(queue), Some(runtime)) = (&self.queue_store, self.delivery_runtime.clone())
        else {
            return Ok(());
        };
        let node = raw_session_object(state, target_session_id)
            .and_then(|session| json_text(session.get("node")))
            .unwrap_or_else(default_node);
        if is_primary_node(&node) {
            drain_pending_runtime_messages_raw(
                self,
                state,
                target_session_id,
                &runtime,
                queue,
                None,
                None,
                stop_after_message_id,
                false,
            )?;
        }
        Ok(())
    }

    /// G step 6. Leftover asks and reminders from the predecessor go first.
    pub fn finish_handoff(&self, predecessor_id: &str) -> Result<()> {
        if let Some(queue) = &self.queue_store {
            queue.cancel_pending_messages_from_sender_category(
                predecessor_id,
                policy::MESSAGE_CATEGORY,
            )?;
        }
        let _guard = self.write_guard()?;
        self.thaw_lineage_locked(&_guard, &[predecessor_id])?;
        let mut state = self.load_raw_json_value()?;
        let sessions = ensure_sessions_array_mut(&mut state)?;
        if let Some(session) = session_object_mut(sessions, predecessor_id) {
            if let Some(mut record) = raw_handoff_record(session) {
                record.state = HandoffPhase::Done;
                record.error = None;
                record.next_retry_at = None;
                record.recovery_checked_launch_id = None;
                write_handoff_record(session, &record);
            }
        }
        self.write_raw_json_value(&state)
    }

    /// Handoffs the driver should act on now: accepted ones whose turn has
    /// ended, transfers a restart interrupted or whose retry backoff elapsed,
    /// and unchecked `failed` deferred handoffs with retained dead successors.
    pub fn pending_handoff_work(&self) -> Result<Vec<HandoffWork>> {
        let parsed_state = self.load_parsed_state()?;
        let launches = session_runtime_launch_records(&parsed_state.raw)?;
        let now = OffsetDateTime::now_utc();
        let mut work = Vec::new();
        for session in parsed_state
            .raw
            .get("sessions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
        {
            let (Some(id), Some(record)) =
                (json_text(session.get("id")), raw_handoff_record(session))
            else {
                continue;
            };
            match record.state {
                HandoffPhase::Accepted if raw_session_is_idle(session) => {
                    work.push(HandoffWork::Start(id));
                }
                HandoffPhase::Transferring => {
                    if let Some(successor_id) = record
                        .successor_session_id
                        .clone()
                        .or_else(|| json_text(session.get("successor_session_id")))
                    {
                        if let Some(retry_at) = record.next_retry_at.as_deref() {
                            let earliest_launch = launches
                                .iter()
                                .filter(|launch| {
                                    launch.session_id == successor_id
                                        && launch.operation_kind == "create"
                                })
                                .map(|launch| launch.created_at.as_str())
                                .min();
                            let took_new_turn = !raw_session_is_auto_retired(session)
                                && !raw_session_is_stopped(session)
                                && predecessor_took_new_turn(session, &record, earliest_launch);
                            if !took_new_turn
                                && OffsetDateTime::parse(retry_at.trim(), &Rfc3339)
                                    .is_ok_and(|at| now < at)
                            {
                                continue;
                            }
                        }
                        work.push(HandoffWork::Resume {
                            predecessor_id: id,
                            successor_id,
                        });
                    }
                }
                HandoffPhase::Failed
                    if json_text(session.get("provider")).as_deref() == Some("opencode")
                        && json_text(session.get("successor_session_id")).is_none() =>
                {
                    if let Some(successor_id) = record.successor_session_id {
                        work.push(HandoffWork::Resume {
                            predecessor_id: id,
                            successor_id,
                        });
                    }
                }
                HandoffPhase::Failed
                    if !raw_session_is_stopped(session) || raw_session_is_auto_retired(session) =>
                {
                    if let Some(successor_id) = record
                        .successor_session_id
                        .or_else(|| json_text(session.get("successor_session_id")))
                    {
                        if parsed_state.raw["handoff_deferred_sessions"][&successor_id] == true {
                            if let Some(launch) = launches
                                .iter()
                                .find(|launch| is_current_create_launch(launch, &successor_id))
                                .filter(|launch| launch.status == "failed")
                            {
                                if record.recovery_checked_launch_id.as_deref()
                                    != Some(launch.id.as_str())
                                {
                                    work.push(HandoffWork::RecoverFailed {
                                        predecessor_id: id,
                                        successor_id,
                                    });
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(work)
    }

    /// Startup (Appendix G, "Recovery"): a successor that was being created
    /// when the server stopped may or may not exist, so the handoff fails and
    /// the agent is told. Returns how many failed.
    pub fn recover_interrupted_handoff_starts(&self) -> Result<usize> {
        let spawning = {
            let parsed_state = self.load_parsed_state()?;
            parsed_state
                .raw
                .get("sessions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_object)
                .filter(|session| {
                    raw_handoff_record(session)
                        .is_some_and(|record| record.state == HandoffPhase::Spawning)
                })
                .filter_map(|session| json_text(session.get("id")))
                .collect::<Vec<_>>()
        };
        for session_id in &spawning {
            self.fail_handoff(session_id, RESTARTED_ERROR)?;
        }
        Ok(spawning.len())
    }

    /// Appendix J: drop the old `/clear` handoff's fields from every record,
    /// logging each session that had one pending. `last_handoff_path` stays.
    pub fn strip_legacy_handoff_fields(&self) -> Result<usize> {
        const LEGACY: [&str; 4] = [
            "pending_handoff_path",
            "pending_handoff_recorded_at",
            "claude_handoff_in_progress_at",
            "pending_handoff_event_offset",
        ];
        let _guard = self.write_guard()?;
        let mut state = self.load_raw_json_value()?;
        let mut stripped = 0;
        for session in ensure_sessions_array_mut(&mut state)?
            .iter_mut()
            .filter_map(Value::as_object_mut)
        {
            if !LEGACY.iter().any(|key| session.contains_key(*key)) {
                continue;
            }
            if let Some(path) = json_text(session.get("pending_handoff_path")) {
                eprintln!(
                    "dropping the pending /clear handoff of {} ({path}); sm handoff now starts a successor",
                    json_text(session.get("id")).unwrap_or_default()
                );
            }
            for key in LEGACY {
                session.remove(key);
            }
            stripped += 1;
        }
        if stripped > 0 {
            self.write_raw_json_value(&state)?;
        }
        Ok(stripped)
    }

    /// H.2: the live end of an ended session's successor chain, if any. A
    /// live session resolves to itself.
    pub fn forwarded_session(&self, session_id: &str) -> Result<Option<SessionRecord>> {
        let mut current = match self.get_session(session_id)? {
            Some(session) => session,
            None => return Ok(None),
        };
        for _ in 0..execute::MAX_FORWARD_HOPS {
            if !current.is_stopped() {
                return Ok(Some(current));
            }
            let Some(next) = current.successor_session_id.clone() else {
                return Ok(None);
            };
            current = match self.get_session(&next)? {
                Some(session) => session,
                None => return Ok(None),
            };
        }
        Ok(None)
    }
}

fn opencode_lifecycle_pending(session: &Map<String, Value>) -> bool {
    json_text(session.get("provider")).as_deref() == Some("opencode")
        && [
            "opencode_pending_clear",
            "opencode_clear_view_paused",
            "opencode_pending_retire",
            "retirement_intent",
        ]
        .iter()
        .any(|key| {
            session
                .get(*key)
                .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
        })
}

/// F.4 "Original brief": the spawn-brief artifact of the first session in the
/// predecessor chain that has one.
fn original_brief_path(state: &Value, session_id: &str) -> Option<String> {
    let intents = state.get("spawn_launch_intents").and_then(Value::as_array);
    let mut current = Some(session_id.to_owned());
    for _ in 0..execute::MAX_FORWARD_HOPS {
        let id = current?;
        let path = intents
            .into_iter()
            .flatten()
            .find(|intent| json_text(intent.get("session_id")).as_deref() == Some(id.as_str()))
            .and_then(|intent| json_text(intent.get("artifact")?.get("path")));
        // Deferred successors bind their generated handoff prompt as a spawn
        // artifact. It is transport history, not the original task brief.
        if path.is_some() && state["handoff_deferred_sessions"][&id] != true {
            return path;
        }
        current = raw_session_object(state, &id)
            .and_then(|session| json_text(session.get("predecessor_session_id")));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handoff::execute::NoteKind;

    fn temp_path(label: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        env::temp_dir().join(format!(
            "sm-handoff-transfer-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ))
    }

    fn session(id: &str, status: &str, extra: Value) -> Value {
        let mut session = json!({
            "id": id,
            "name": format!("claude-{id}"),
            "friendly_name": format!("{id}-agent"),
            "working_dir": "/repo",
            "tmux_session": format!("claude-{id}"),
            "provider": "claude",
            "model": "opus",
            "reasoning_effort": "high",
            "status": status,
            "created_at": "2026-09-29T00:00:00Z",
            "last_activity": "2026-09-29T00:01:00Z"
        });
        session
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        session
    }

    /// lead0001 → pred0001 → child001; other001 alerts go to pred0001.
    fn store(label: &str, pred_status: &str) -> SessionStore {
        let state_file = temp_path(&format!("{label}.json"));
        fs::write(
            &state_file,
            json!({
                "sessions": [
                    session("lead0001", "idle", json!({})),
                    session("pred0001", pred_status, json!({
                        "parent_session_id": "lead0001",
                        "context_used_percentage": 36.4,
                        "is_em": true,
                        "context_monitor_enabled": true,
                        "context_monitor_notify": "pred0001",
                        "context_monitor_notify_source": "explicit",
                        "context_reported_thresholds": [30],
                        policy::OVERRIDE_KEY: {"enabled": null, "threshold_percent": 45},
                    })),
                    session("child001", "running", json!({"parent_session_id": "pred0001"})),
                    session("other001", "running", json!({
                        "context_monitor_enabled": true,
                        "context_monitor_notify": "pred0001",
                    })),
                    session("succ0001", "running", json!({"parent_session_id": "lead0001"})),
                ],
                "agent_registrations": [
                    {"role": "maintainer", "session_id": "pred0001", "created_at": "2026-09-29T00:00:00Z"}
                ],
                "agent_role_last_session_ids": {"maintainer": "pred0001"},
                "retained_stop_notify_states": [
                    {"session_id": "pred0001", "sender_session_id": "lead0001", "delay_seconds": 0}
                ],
                "spawn_launch_intents": [
                    {"session_id": "pred0001", "artifact": {"path": "/briefs/pred.md"}}
                ],
            })
            .to_string(),
        )
        .unwrap();
        SessionStore::new_with_queue(state_file, temp_path(&format!("{label}-queue.db")))
    }

    fn note() -> HandoffNote {
        HandoffNote {
            source: None,
            source_path: None,
            kind: NoteKind::Link,
            value: "https://github.com/acme/widgets/pull/9#issuecomment-1".to_owned(),
        }
    }

    fn record(store: &SessionStore, session_id: &str) -> Option<HandoffRecord> {
        let state = store.load_raw_json_value().unwrap();
        raw_handoff_record(raw_session_object(&state, session_id).unwrap())
    }

    fn set_record(store: &SessionStore, session_id: &str, state_name: &str) {
        let mut state = store.load_raw_json_value().unwrap();
        let sessions = ensure_sessions_array_mut(&mut state).unwrap();
        session_object_mut(sessions, session_id).unwrap().insert(
            policy::STATE_KEY.to_owned(),
            json!({"state": state_name, "trigger": "context", "asked_percent": 36.4}),
        );
        store.write_raw_json_value(&state).unwrap();
    }

    fn set_status(store: &SessionStore, session_id: &str, status: &str) {
        let mut state = store.load_raw_json_value().unwrap();
        let sessions = ensure_sessions_array_mut(&mut state).unwrap();
        session_object_mut(sessions, session_id)
            .unwrap()
            .insert("status".to_owned(), json!(status));
        store.write_raw_json_value(&state).unwrap();
    }

    fn set_auto_retired(store: &SessionStore, session_id: &str) {
        let mut state = store.load_raw_json_value().unwrap();
        let sessions = ensure_sessions_array_mut(&mut state).unwrap();
        let session = session_object_mut(sessions, session_id).unwrap();
        session.insert("status".to_owned(), json!("stopped"));
        session.insert("completion_status".to_owned(), json!("retired"));
        session.insert(
            "terminal_provenance".to_owned(),
            json!({
                "cause": "explicit_retire",
                "observed_at": "2026-09-29T00:02:00Z",
                "authority": "server_lifecycle",
                "source": "auto_retire",
            }),
        );
        store.write_raw_json_value(&state).unwrap();
    }

    fn queued(store: &SessionStore, session_id: &str) -> Vec<String> {
        store
            .queue_store
            .as_ref()
            .unwrap()
            .pending_messages_for_target(session_id, 20)
            .unwrap()
            .into_iter()
            .map(|message| message.text)
            .collect()
    }

    #[test]
    fn accept_follows_the_outcome_table_of_appendix_e() {
        let store = store("accept", "running");
        assert_eq!(
            store
                .accept_handoff("pred0001", "lead0001", &note())
                .unwrap(),
            HandoffAcceptOutcome::Forbidden
        );
        assert_eq!(
            store
                .accept_handoff("nope0001", "nope0001", &note())
                .unwrap(),
            HandoffAcceptOutcome::NotFound
        );
        // Absent: a voluntary handoff, not ready mid-turn.
        assert_eq!(
            store
                .accept_handoff("pred0001", "pred0001", &note())
                .unwrap(),
            HandoffAcceptOutcome::Accepted { ready: false }
        );
        let accepted = record(&store, "pred0001").unwrap();
        assert_eq!(accepted.state, HandoffPhase::Accepted);
        assert_eq!(accepted.trigger, HandoffTrigger::Voluntary);
        assert_eq!(accepted.note, Some(note().to_json()));
        assert!(handoff_fences_delivery_raw(
            raw_session_object(&store.load_raw_json_value().unwrap(), "pred0001").unwrap()
        ));
        // Accepted again: the note is replaced.
        let corrected = HandoffNote {
            source: None,
            source_path: None,
            kind: NoteKind::Path,
            value: "/repo/HANDOFF.md".to_owned(),
        };
        store
            .accept_handoff("pred0001", "pred0001", &corrected)
            .unwrap();
        assert_eq!(
            record(&store, "pred0001").unwrap().note,
            Some(corrected.to_json())
        );
        // Asked keeps its trigger; an idle agent is ready at once.
        set_record(&store, "child001", "asked");
        set_status(&store, "child001", "idle");
        assert_eq!(
            store
                .accept_handoff("child001", "child001", &note())
                .unwrap(),
            HandoffAcceptOutcome::Accepted { ready: true }
        );
        assert_eq!(
            record(&store, "child001").unwrap().trigger,
            HandoffTrigger::Context
        );
        for busy in ["spawning", "transferring", "done"] {
            set_record(&store, "other001", busy);
            assert_eq!(
                store
                    .accept_handoff("other001", "other001", &note())
                    .unwrap(),
                HandoffAcceptOutcome::Conflict("handoff already in progress".to_owned())
            );
        }
        set_status(&store, "lead0001", "stopped");
        assert_eq!(
            store
                .accept_handoff("lead0001", "lead0001", &note())
                .unwrap(),
            HandoffAcceptOutcome::Conflict("session is not running".to_owned())
        );
    }

    #[test]
    fn deferred_handoff_record_recovers_before_launch_and_failed_launch_keeps_work() {
        use std::os::unix::fs::PermissionsExt;
        let store = store("deferred-launch", "idle");
        let mut raw = store.load_raw_json_value().unwrap();
        raw["sessions"][1]["autopm_authorized"] = json!(true);
        store.write_raw_json_value(&raw).unwrap();
        let note = HandoffNote {
            kind: NoteKind::Link,
            value: "https://example.com/note".into(),
            source: None,
            source_path: None,
        };
        store.accept_handoff("pred0001", "pred0001", &note).unwrap();
        let plan = store.claim_handoff_start("pred0001").unwrap().unwrap();
        let root = temp_path("deferred-root");
        fs::create_dir_all(&root).unwrap();
        let successor = store
            .create_handoff_session_record(
                CreateCoreSessionRequest {
                    provider: Some(plan.provider),
                    name: Some(plan.successor_name),
                    working_dir: Some(root.display().to_string()),
                    parent_session_id: plan.parent_session_id,
                    started_by_sm: true,
                    ..Default::default()
                },
                Some(root.clone()),
                "pred0001",
                None,
            )
            .unwrap();
        assert!(successor.is_stopped());
        assert!(store
            .handoff_runtime_launch_status(&successor.id)
            .unwrap()
            .is_none());
        // Creation and the recovery link commit together. No work has moved.
        assert_eq!(
            store
                .get_session("child001")
                .unwrap()
                .unwrap()
                .parent_session_id
                .as_deref(),
            Some("pred0001")
        );
        let mut recovered = SessionStore::new(store.state_file.clone());
        recovered.queue_store = store.queue_store.clone();
        assert_eq!(recovered.recover_interrupted_handoff_starts().unwrap(), 0);
        assert!(recovered
            .pending_handoff_work()
            .unwrap()
            .contains(&HandoffWork::Resume {
                predecessor_id: "pred0001".into(),
                successor_id: successor.id.clone()
            }));
        for _ in 0..2 {
            recovered
                .transfer_handoff_json("pred0001", &successor.id)
                .unwrap();
        }
        assert_eq!(
            recovered
                .get_session("child001")
                .unwrap()
                .unwrap()
                .parent_session_id
                .as_deref(),
            Some(successor.id.as_str())
        );
        // A rejected launch retains the stopped successor, inherited roles and
        // children, and its durable launch ledger. Retrying never starts again.
        let tmux = root.join("tmux");
        fs::write(
            &tmux,
            "#!/bin/sh\ncase \"$1\" in has-session) exit 1;; *) echo rejected >&2; exit 1;; esac\n",
        )
        .unwrap();
        fs::set_permissions(&tmux, fs::Permissions::from_mode(0o755)).unwrap();
        let runtime = TmuxRuntime::from_config(&crate::config::RustCoreConfig::default())
            .with_tmux_binary_for_test(tmux.display().to_string());
        let request = CreateCoreSessionRequest {
            provider: Some("claude".into()),
            working_dir: Some(root.display().to_string()),
            initial_message: Some("Accepted brief".into()),
            ..Default::default()
        };
        assert!(recovered
            .start_handoff_session_runtime(&successor.id, request.clone(), &runtime)
            .is_err());
        assert!(recovered
            .get_session(&successor.id)
            .unwrap()
            .unwrap()
            .is_stopped());
        assert_eq!(
            recovered
                .handoff_runtime_launch_status(&successor.id)
                .unwrap()
                .as_deref(),
            Some("failed")
        );
        assert!(recovered
            .start_handoff_session_runtime(&successor.id, request, &runtime)
            .is_err());
        // #2409: with the terminal gone and no provider session written,
        // Claude provably never received the brief, so the attempt is
        // superseded and the handoff may launch again. A transcript or a
        // live terminal keeps the failure for an explicit decision.
        let before = recovered.load_raw_json_value().unwrap();
        let mut failed = before.clone();
        failed["session_runtime_launches"][0]["provider_resume_id"] = json!("provider-2409");
        let project_dir = recovered.claude_transcript_roots()[0].join(
            root.canonicalize()
                .unwrap()
                .display()
                .to_string()
                .replace('/', "-"),
        );
        fs::create_dir_all(&project_dir).unwrap();
        let transcript = project_dir.join("provider-2409.jsonl");
        let live_tmux = root.join("live-tmux");
        fs::write(&live_tmux, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&live_tmux, fs::Permissions::from_mode(0o755)).unwrap();
        let live_runtime = TmuxRuntime::from_config(&crate::config::RustCoreConfig::default())
            .with_tmux_binary_for_test(live_tmux.display().to_string());
        let nested = project_dir.join("nested").join("other-name.jsonl");
        fs::create_dir_all(nested.parent().unwrap()).unwrap();
        // Another agent's transcript in the same project never blocks.
        fs::write(
            project_dir.join("other.jsonl"),
            "{\"sessionId\":\"other\"}\n",
        )
        .unwrap();
        let stub_runtime = |name: &str, body: &str| {
            let path = root.join(name);
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            TmuxRuntime::from_config(&crate::config::RustCoreConfig::default())
                .with_tmux_binary_for_test(path.display().to_string())
        };
        let absent = stub_runtime("absent-tmux", "echo \"can't find session: x\" >&2; exit 1");
        // A missing socket can hide a live server, so it proves nothing.
        let no_socket = stub_runtime(
            "no-socket-tmux",
            "echo 'error connecting to socket (No such file or directory)' >&2; exit 1",
        );
        // A folder that cannot be listed could hold the transcript.
        let locked = project_dir.join("locked");
        fs::create_dir_all(&locked).unwrap();
        for (written, terminal, unlisted, relaunch) in [
            (Some(&transcript), &absent, false, false),
            (Some(&nested), &absent, false, false),
            (None, &live_runtime, false, false),
            (None, &no_socket, false, false),
            (None, &absent, true, false),
            (None, &absent, false, true),
        ] {
            let mode = if unlisted { 0o000 } else { 0o755 };
            fs::set_permissions(&locked, fs::Permissions::from_mode(mode)).unwrap();
            recovered.write_raw_json_value(&failed).unwrap();
            let _ = fs::remove_file(&transcript);
            let _ = fs::remove_file(&nested);
            if let Some(path) = written {
                fs::write(path, "{\"sessionId\":\"provider-2409\"}\n").unwrap();
            }
            assert_eq!(
                recovered
                    .retire_unsubmitted_handoff_launch(&successor.id, terminal)
                    .unwrap(),
                relaunch
            );
        }
        assert_eq!(
            recovered.load_raw_json_value().unwrap()["session_runtime_launches"][0]["status"],
            "superseded"
        );
        assert!(recovered
            .handoff_runtime_launch_status(&successor.id)
            .unwrap()
            .is_none());
        recovered.write_raw_json_value(&before).unwrap();
        let state = recovered.load_raw_json_value().unwrap();
        assert_eq!(
            state["session_runtime_launches"].as_array().unwrap().len(),
            1
        );
        assert_eq!(state["agent_registrations"][0]["session_id"], successor.id);
        assert_eq!(
            raw_session_object(&state, &successor.id).unwrap()["autopm_authorized"],
            true
        );
        // Startup refusal to replay an uncertain atomic Claude brief must also
        // preserve the transferred record (ordinary provisional spawns differ).
        let mut state = state;
        state["session_runtime_launches"][0]["status"] = json!("launching");
        state["session_runtime_launches"][0]["force_initial_prompt_stdin"] = json!(true);
        let tmux_log = root.join("recovery-tmux.log");
        for provider in ["claude", "codex-fork", "agy"] {
            state["session_runtime_launches"][0]["provider"] = json!(provider);
            let sessions = ensure_sessions_array_mut(&mut state).unwrap();
            session_object_mut(sessions, &successor.id)
                .unwrap()
                .insert("provider".into(), json!(provider));
            for (response, stopped) in [
                ("exit 0", true),
                ("echo \"can't find session: successor\" >&2; exit 1", true),
                (
                    "echo 'error connecting to socket (No such file or directory)' >&2; exit 1",
                    false,
                ),
            ] {
                fs::write(
                    &tmux,
                    format!(
                        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n{response}\n",
                        tmux_log.display()
                    ),
                )
                .unwrap();
                let recovered = recovered
                    .clone()
                    .with_delivery_runtime(Some(runtime.clone()));
                recovered.write_raw_json_value(&state).unwrap();
                recovered.recover_session_runtime_launches().unwrap();
                let session = recovered.get_session(&successor.id).unwrap().unwrap();
                assert_eq!(session.is_stopped(), stopped);
                assert_eq!(session.status, if stopped { "stopped" } else { "error" });
                let after = recovered.load_raw_json_value().unwrap();
                assert_eq!(after["agent_registrations"][0]["session_id"], successor.id);
                assert_eq!(after["session_runtime_launches"][0]["status"], "failed");
                if !stopped {
                    assert!(after["sessions"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|s| s["id"] == successor.id)
                        .unwrap()["stopped_at"]
                        .is_null());
                }
            }
        }
        assert_eq!(
            fs::read_to_string(&tmux_log).unwrap(),
            format!("kill-session -t ={}\n", successor.tmux_session).repeat(9)
        );
        // Missing runtime authority also keeps the session visibly uncertain.
        recovered.write_raw_json_value(&state).unwrap();
        recovered.recover_session_runtime_launches().unwrap();
        assert_eq!(
            recovered
                .get_session(&successor.id)
                .unwrap()
                .unwrap()
                .status,
            "error"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn deferred_handoff_restore_waits_for_transfer_and_initial_brief_acknowledgement() {
        use std::os::unix::fs::PermissionsExt;
        let store = store("restore-during-launch", "idle");
        store
            .accept_handoff("pred0001", "pred0001", &note())
            .unwrap();
        let plan = store.claim_handoff_start("pred0001").unwrap().unwrap();
        let root = temp_path("restore-during-launch");
        fs::create_dir_all(&root).unwrap();
        let successor = store
            .create_handoff_session_record(
                CreateCoreSessionRequest {
                    provider: Some(plan.provider),
                    name: Some(plan.successor_name),
                    working_dir: Some(root.display().to_string()),
                    parent_session_id: plan.parent_session_id,
                    ..Default::default()
                },
                Some(root.clone()),
                "pred0001",
                None,
            )
            .unwrap();
        let tmux = root.join("tmux");
        let tmux_log = root.join("tmux.log");
        // This tmux substitute exposes a composer and records submission, but
        // provider acceptance is withheld until the test writes a transcript.
        fs::write(
            &tmux,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> '{log}'
case "$1" in
  has-session) test -f '{root}/live'; exit $? ;;
  new-session) touch '{root}/live' ;;
  kill-session) rm -f '{root}/live' ;;
  capture-pane) printf '❯ \n' ;;
  display-message) printf '1,0\n' ;;
  send-keys) case "$*" in *' -H 0d') touch '{root}/submitted';; esac ;;
esac
exit 0
"#,
                log = tmux_log.display(),
                root = root.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&tmux, fs::Permissions::from_mode(0o755)).unwrap();
        let projects = root.join("projects");
        let runtime = TmuxRuntime::from_config(&crate::config::RustCoreConfig {
            runtime_initial_brief_ready_timeout_ms: Some(2_000),
            runtime_initial_brief_ack_timeout_ms: Some(10_000),
            send_keys_settle_ms: Some(0.0),
            ..Default::default()
        })
        .with_tmux_binary_for_test(tmux.display().to_string())
        .with_claude_transcript_roots(vec![projects.clone()]);

        // Even a discoverable provider identity cannot bypass pending transfer.
        let mut state = store.load_raw_json_value().unwrap();
        session_object_mut(
            ensure_sessions_array_mut(&mut state).unwrap(),
            &successor.id,
        )
        .unwrap()
        .insert("provider_resume_id".into(), json!("existing-provider-id"));
        store.write_raw_json_value(&state).unwrap();
        assert!(matches!(
            store
                .restore_core_session_with_runtime(&successor.id, &runtime)
                .unwrap(),
            Some(CoreRestoreOutcome::NotStopped)
        ));
        assert!(matches!(
            store.restore_core_session(&successor.id).unwrap(),
            Some(CoreRestoreOutcome::NotStopped)
        ));
        assert!(!tmux_log.exists());
        assert_eq!(store.load_raw_json_value().unwrap(), state);
        store
            .transfer_handoff_json("pred0001", &successor.id)
            .unwrap();
        assert!(matches!(
            store
                .restore_core_session_with_runtime(&successor.id, &runtime)
                .unwrap(),
            Some(CoreRestoreOutcome::NotStopped)
        ));
        assert!(!tmux_log.exists());

        // Real successive handoffs can quote a previous provider paste.
        let prompt = "One immutable handoff brief\n<pasted_content id=\"f5d5\">\nEarlier brief\n</pasted_content id=\"f5d5\">";
        let intent = store
            .accept_spawn_brief(AcceptSpawnBriefRequest {
                prompt: prompt.into(),
                source: SpawnBriefSource {
                    kind: "stdin".into(),
                    path: None,
                },
                requested_provider: "claude".into(),
                requested_model: None,
                requested_reasoning_effort: None,
                requested_name: None,
                parent_session_id: None,
                requested_node: None,
                requested_working_dir: Some(root.display().to_string()),
            })
            .unwrap();
        let launch_store = store.clone();
        let launch_runtime = runtime.clone();
        let id = successor.id.clone();
        let launch = thread::spawn(move || {
            launch_store.start_handoff_session_runtime(
                &id,
                CreateCoreSessionRequest {
                    provider: Some("claude".into()),
                    initial_message: Some(prompt.into()),
                    spawn_brief: Some(SpawnBriefBinding {
                        intent_id: intent.id,
                        sha256: intent.artifact.sha256,
                    }),
                    ..Default::default()
                },
                &launch_runtime,
            )
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !root.join("submitted").exists() {
            assert!(
                !launch.is_finished(),
                "launch ended before brief submission"
            );
            assert!(
                std::time::Instant::now() < deadline,
                "brief was never submitted"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let pending = store.load_raw_json_value().unwrap();
        assert_eq!(
            pending["session_runtime_launches"][0]["status"],
            "launching"
        );
        let provider_id = pending["session_runtime_launches"][0]["provider_resume_id"]
            .as_str()
            .unwrap();
        assert!(store
            .get_session(&successor.id)
            .unwrap()
            .unwrap()
            .is_stopped());
        assert!(matches!(
            store
                .restore_core_session_with_runtime(&successor.id, &runtime)
                .unwrap(),
            Some(CoreRestoreOutcome::NotStopped)
        ));
        assert_eq!(store.load_raw_json_value().unwrap(), pending);
        assert_eq!(
            fs::read_to_string(&tmux_log)
                .unwrap()
                .matches("new-session ")
                .count(),
            1
        );
        assert!(!fs::read_to_string(&tmux_log)
            .unwrap()
            .contains("kill-session"));

        let project_dir = projects.join(
            root.canonicalize()
                .unwrap()
                .to_string_lossy()
                .replace('/', "-"),
        );
        fs::create_dir_all(&project_dir).unwrap();
        fs::write(
            project_dir.join(format!("{provider_id}.jsonl")),
            format!(
                "{}\n",
                json!({
                    "type": "user", "sessionId": provider_id, "message": {
                        "content": format!("\n\n<pasted_content id=\"96a2\">\n{}\n</pasted_content id=\"96a2\">",
                            prompt.replace("<pasted_content", "<\\pasted_content")
                                .replace("</pasted_content", "<\\/pasted_content"))
                    }
                })
            ),
        )
        .unwrap();
        let launched = launch.join().unwrap().unwrap();
        assert!(!launched.is_stopped());
        assert_eq!(
            store
                .handoff_runtime_launch_status(&successor.id)
                .unwrap()
                .as_deref(),
            Some("applied")
        );
        assert!(!store
            .get_session(&successor.id)
            .unwrap()
            .unwrap()
            .is_stopped());

        // Prepared attempts also reject Restore. Applied and failed attempts
        // permit a deliberate restore, even with a still-transferring parent.
        let completed = store.load_raw_json_value().unwrap();
        for status in ["prepared", "applied", "failed"] {
            let mut state = completed.clone();
            state["session_runtime_launches"][0]["status"] = json!(status);
            let session = session_object_mut(
                ensure_sessions_array_mut(&mut state).unwrap(),
                &successor.id,
            )
            .unwrap();
            session.insert("status".into(), json!("stopped"));
            session.insert("stopped_at".into(), json!(now_rfc3339()));
            store.write_raw_json_value(&state).unwrap();
            let result = store
                .restore_core_session_with_runtime(&successor.id, &runtime)
                .unwrap();
            if status == "prepared" {
                assert!(matches!(result, Some(CoreRestoreOutcome::NotStopped)));
                assert_eq!(store.load_raw_json_value().unwrap(), state);
            } else {
                assert!(matches!(result, Some(CoreRestoreOutcome::Restored(_))));
                let restored = store.load_raw_json_value().unwrap();
                assert_eq!(
                    restored["session_runtime_launches"][1]["operation_kind"],
                    "restore"
                );
                assert_eq!(restored["session_runtime_launches"][1]["status"], "applied");
                assert!(!store
                    .get_session(&successor.id)
                    .unwrap()
                    .unwrap()
                    .is_stopped());
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_successor_starts_once_and_only_after_the_turn_ends() {
        let store = store("start", "running");
        store
            .accept_handoff("pred0001", "pred0001", &note())
            .unwrap();
        assert_eq!(store.claim_handoff_start("pred0001").unwrap(), None);
        assert!(store.pending_handoff_work().unwrap().is_empty());
        set_status(&store, "pred0001", "idle");
        assert_eq!(
            store.pending_handoff_work().unwrap(),
            vec![HandoffWork::Start("pred0001".to_owned())]
        );
        let plan = store.claim_handoff_start("pred0001").unwrap().unwrap();
        assert_eq!(
            plan,
            SuccessorPlan {
                predecessor_id: "pred0001".to_owned(),
                predecessor_name: "pred0001-agent".to_owned(),
                successor_name: "pred0001-agent-h2".to_owned(),
                provider: "claude".to_owned(),
                model: Some("opus".to_owned()),
                reasoning_effort: Some("high".to_owned()),
                working_dir: "/repo".to_owned(),
                node: "primary".to_owned(),
                parent_session_id: Some("lead0001".to_owned()),
            }
        );
        assert_eq!(
            record(&store, "pred0001").unwrap().state,
            HandoffPhase::Spawning
        );
        assert_eq!(store.claim_handoff_start("pred0001").unwrap(), None);
    }

    #[test]
    fn retired_auto_pm_start_is_claimed_once_until_it_fails() {
        let store = store("retired-start", "stopped");
        set_auto_retired(&store, "pred0001");

        assert!(store
            .claim_retired_handoff_start("pred0001", &note())
            .unwrap()
            .is_some());
        assert_eq!(
            record(&store, "pred0001").unwrap().state,
            HandoffPhase::Spawning
        );
        assert_eq!(
            store
                .claim_retired_handoff_start("pred0001", &note())
                .unwrap(),
            None
        );

        store
            .fail_handoff("pred0001", "worktree unavailable")
            .unwrap();
        assert!(store
            .claim_retired_handoff_start("pred0001", &note())
            .unwrap()
            .is_some());

        set_record(&store, "pred0001", "asked");
        assert!(store
            .claim_retired_handoff_start("pred0001", &note())
            .unwrap()
            .is_some());
    }

    #[test]
    fn a_failed_start_tells_the_agent_and_moves_nothing() {
        let store = store("fail", "idle");
        store
            .accept_handoff("pred0001", "pred0001", &note())
            .unwrap();
        store.claim_handoff_start("pred0001").unwrap().unwrap();
        store.fail_handoff("pred0001", "tmux exploded").unwrap();
        let failed = record(&store, "pred0001").unwrap();
        assert_eq!(failed.state, HandoffPhase::Failed);
        assert_eq!(failed.error.as_deref(), Some("tmux exploded"));
        assert!(failed.failed_at.is_some());
        assert_eq!(
            queued(&store, "pred0001"),
            vec![execute::failed_text("tmux exploded")]
        );
        let state = store.load_raw_json_value().unwrap();
        assert_eq!(
            json_text(
                raw_session_object(&state, "child001")
                    .unwrap()
                    .get("parent_session_id")
            ),
            Some("pred0001".to_owned())
        );
        // A new `sm handoff` retries.
        assert_eq!(
            store
                .accept_handoff("pred0001", "pred0001", &note())
                .unwrap(),
            HandoffAcceptOutcome::Accepted { ready: true }
        );
        assert_eq!(record(&store, "pred0001").unwrap().error, None);
    }

    #[test]
    fn the_json_transfer_moves_every_row_and_is_idempotent() {
        let store = store("transfer", "idle");
        store
            .accept_handoff("pred0001", "pred0001", &note())
            .unwrap();
        store.claim_handoff_start("pred0001").unwrap().unwrap();
        for _ in 0..2 {
            store.transfer_handoff_json("pred0001", "succ0001").unwrap();
        }
        let state = store.load_raw_json_value().unwrap();
        let field = |id: &str, key: &str| raw_session_object(&state, id).unwrap().get(key).cloned();
        assert_eq!(
            field("pred0001", "successor_session_id"),
            Some(json!("succ0001"))
        );
        let moving = record(&store, "pred0001").unwrap();
        assert_eq!(moving.state, HandoffPhase::Transferring);
        assert_eq!(moving.successor_session_id.as_deref(), Some("succ0001"));
        assert_eq!(
            field("succ0001", "predecessor_session_id"),
            Some(json!("pred0001"))
        );
        assert_eq!(
            field("succ0001", policy::OVERRIDE_KEY),
            Some(json!({"enabled": null, "threshold_percent": 45}))
        );
        assert_eq!(field("succ0001", "is_em"), Some(json!(true)));
        assert_eq!(
            field("succ0001", "context_monitor_enabled"),
            Some(json!(true))
        );
        assert_eq!(
            field("succ0001", "context_monitor_notify"),
            Some(json!("succ0001"))
        );
        assert_eq!(
            field("succ0001", "context_reported_thresholds"),
            Some(json!([]))
        );
        assert_eq!(
            field("child001", "parent_session_id"),
            Some(json!("succ0001"))
        );
        assert_eq!(
            field("other001", "context_monitor_notify"),
            Some(json!("succ0001"))
        );
        assert_eq!(
            field("succ0001", "parent_session_id"),
            Some(json!("lead0001"))
        );
        assert_eq!(state["agent_registrations"][0]["session_id"], "succ0001");
        assert_eq!(
            state["agent_role_last_session_ids"]["maintainer"],
            "succ0001"
        );
        assert_eq!(
            state["retained_stop_notify_states"][0]["session_id"],
            "succ0001"
        );
        assert_eq!(
            store.pending_handoff_work().unwrap(),
            vec![HandoffWork::Resume {
                predecessor_id: "pred0001".to_owned(),
                successor_id: "succ0001".to_owned(),
            }]
        );

        let facts = store.handoff_facts("pred0001", "succ0001").unwrap();
        assert_eq!(
            facts,
            HandoffFacts {
                predecessor_name: "pred0001-agent".to_owned(),
                percent: Some(36.4),
                note: note().value,
                working_dir: "/repo".to_owned(),
                roles: vec!["maintainer".to_owned()],
                children: vec!["child001-agent (child001)".to_owned()],
                original_brief: Some("/briefs/pred.md".to_owned()),
            }
        );

        store.finish_handoff("pred0001").unwrap();
        assert_eq!(
            record(&store, "pred0001").unwrap().state,
            HandoffPhase::Done
        );
        assert!(store.pending_handoff_work().unwrap().is_empty());
    }

    #[test]
    fn successor_inherits_agent_override_unless_it_already_has_one() {
        let inherited_store = store("override-inheritance", "idle");
        let mut state = inherited_store.load_raw_json_value().unwrap();
        let sessions = ensure_sessions_array_mut(&mut state).unwrap();
        session_object_mut(sessions, "pred0001").unwrap().insert(
            policy::OVERRIDE_KEY.into(),
            json!({"enabled": true, "threshold_percent": 30}),
        );
        inherited_store.write_raw_json_value(&state).unwrap();
        inherited_store
            .transfer_handoff_json("pred0001", "succ0001")
            .unwrap();
        let state = inherited_store.load_raw_json_value().unwrap();
        assert_eq!(
            raw_session_object(&state, "succ0001").unwrap()[policy::OVERRIDE_KEY]
                ["threshold_percent"],
            30
        );

        let store = store("override-preserved", "idle");
        let mut state = store.load_raw_json_value().unwrap();
        let sessions = ensure_sessions_array_mut(&mut state).unwrap();
        session_object_mut(sessions, "succ0001").unwrap().insert(
            policy::OVERRIDE_KEY.into(),
            json!({"enabled": false, "threshold_percent": 60}),
        );
        store.write_raw_json_value(&state).unwrap();
        store.transfer_handoff_json("pred0001", "succ0001").unwrap();
        let state = store.load_raw_json_value().unwrap();
        assert_eq!(
            raw_session_object(&state, "succ0001").unwrap()[policy::OVERRIDE_KEY]
                ["threshold_percent"],
            60
        );
    }

    #[test]
    fn a_resumed_transfer_queues_the_brief_once_ahead_of_inherited_messages() {
        let store = store("notice", "idle");
        let queue = store.queue_store.as_ref().unwrap();
        queue
            .enqueue_message_with_metadata(
                "pred0001",
                "older",
                "sequential",
                QueueMessageMetadata::default(),
            )
            .unwrap();
        let brief_id = execute::brief_message_id("pred0001");
        for _ in 0..2 {
            store
                .queue_handoff_notice(
                    "pred0001",
                    "succ0001",
                    "brief",
                    &brief_id,
                    &["succ0001", "pred0001"],
                )
                .unwrap();
        }
        assert_eq!(
            store
                .hand_off_pending_messages("pred0001", "succ0001")
                .unwrap(),
            1
        );
        assert_eq!(queued(&store, "succ0001"), ["brief", "older"]);
        assert!(store.stranded_handoff_messages().unwrap().is_empty());

        // A message reaching the predecessor after `done` is found and moved.
        set_record(&store, "pred0001", "transferring");
        store.transfer_handoff_json("pred0001", "succ0001").unwrap();
        store.finish_handoff("pred0001").unwrap();
        queue
            .enqueue_message_with_metadata(
                "pred0001",
                "late",
                "sequential",
                QueueMessageMetadata::default(),
            )
            .unwrap();
        assert_eq!(
            store.stranded_handoff_messages().unwrap(),
            [("pred0001".to_owned(), "succ0001".to_owned())]
        );
        store
            .hand_off_pending_messages("pred0001", "succ0001")
            .unwrap();
        assert_eq!(queued(&store, "succ0001"), ["brief", "older", "late"]);
    }

    #[test]
    fn the_original_brief_follows_the_lineage_back() {
        let store = store("lineage", "idle");
        store.transfer_handoff_json("pred0001", "succ0001").unwrap();
        let mut state = store.load_raw_json_value().unwrap();
        state["spawn_launch_intents"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "session_id":"succ0001", "artifact":{"path":"/briefs/handoff-h2.md"}
            }));
        let mut third = state["sessions"][4].clone();
        third["id"] = json!("third001");
        third["predecessor_session_id"] = json!("succ0001");
        state["sessions"].as_array_mut().unwrap().push(third);
        state["spawn_launch_intents"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "session_id":"third001", "artifact":{"path":"/briefs/handoff-h3.md"}
            }));
        state["handoff_deferred_sessions"] = json!({"succ0001":true,"third001":true});
        for id in ["succ0001", "third001"] {
            assert_eq!(
                original_brief_path(&state, id).as_deref(),
                Some("/briefs/pred.md")
            );
        }
        assert_eq!(original_brief_path(&state, "child001"), None);
        state["spawn_launch_intents"]
            .as_array_mut()
            .unwrap()
            .remove(0);
        assert_eq!(original_brief_path(&state, "third001"), None);
    }

    #[test]
    fn a_restart_fails_an_interrupted_start() {
        let store = store("recover", "idle");
        set_record(&store, "pred0001", "spawning");
        assert_eq!(store.recover_interrupted_handoff_starts().unwrap(), 1);
        let failed = record(&store, "pred0001").unwrap();
        assert_eq!(failed.state, HandoffPhase::Failed);
        assert_eq!(failed.error.as_deref(), Some(RESTARTED_ERROR));
        assert_eq!(
            queued(&store, "pred0001"),
            vec![execute::failed_text(RESTARTED_ERROR)]
        );
        assert_eq!(store.recover_interrupted_handoff_starts().unwrap(), 0);
    }

    #[test]
    fn startup_strips_the_old_clear_handoff_fields() {
        let store = store("legacy", "idle");
        let mut state = store.load_raw_json_value().unwrap();
        let sessions = ensure_sessions_array_mut(&mut state).unwrap();
        let session = session_object_mut(sessions, "pred0001").unwrap();
        for key in [
            "pending_handoff_path",
            "pending_handoff_recorded_at",
            "claude_handoff_in_progress_at",
            "pending_handoff_event_offset",
            "last_handoff_path",
        ] {
            session.insert(key.to_owned(), json!("x"));
        }
        store.write_raw_json_value(&state).unwrap();
        assert_eq!(store.strip_legacy_handoff_fields().unwrap(), 1);
        let state = store.load_raw_json_value().unwrap();
        let session = raw_session_object(&state, "pred0001").unwrap();
        assert!(!session.contains_key("pending_handoff_path"));
        assert!(!session.contains_key("pending_handoff_event_offset"));
        assert_eq!(session.get("last_handoff_path"), Some(&json!("x")));
        assert_eq!(store.strip_legacy_handoff_fields().unwrap(), 0);
    }

    #[test]
    fn forwarding_follows_the_successor_chain_to_a_live_session() {
        let store = store("forward", "stopped");
        let mut state = store.load_raw_json_value().unwrap();
        let sessions = ensure_sessions_array_mut(&mut state).unwrap();
        for (id, successor, status) in [
            ("pred0001", "child001", "stopped"),
            ("child001", "succ0001", "stopped"),
        ] {
            let session = session_object_mut(sessions, id).unwrap();
            session.insert("successor_session_id".to_owned(), json!(successor));
            session.insert("status".to_owned(), json!(status));
        }
        store.write_raw_json_value(&state).unwrap();
        let forwarded = |id: &str| store.forwarded_session(id).unwrap().map(|s| s.id);
        assert_eq!(forwarded("pred0001").as_deref(), Some("succ0001"));
        assert_eq!(forwarded("succ0001").as_deref(), Some("succ0001"));
        set_status(&store, "succ0001", "stopped");
        assert_eq!(forwarded("pred0001"), None);
    }

    #[test]
    fn the_queue_transfer_moves_each_row_once_and_drops_old_context_alerts() {
        let store = store("queue", "idle");
        let queue = store.queue_store.as_ref().unwrap();
        queue.ensure_schema().unwrap();
        let conn = rusqlite::Connection::open(queue.db_path()).unwrap();
        conn.execute_batch(
            "INSERT INTO message_queue (id, target_session_id, text, queued_at, message_category)
               VALUES ('m1', 'pred0001', 'hello', '2026-09-29T00:00:00Z', NULL),
                      ('m2', 'pred0001', 'ask', '2026-09-29T00:00:00Z', 'context_handoff'),
                      ('m3', 'pred0001', 'gauge', '2026-09-29T00:00:00Z', 'context_monitor'),
                      ('m4', 'child001', 'wake', '2026-09-29T00:00:00Z', NULL);
             UPDATE message_queue SET parent_session_id = 'pred0001' WHERE id = 'm4';
             INSERT INTO message_queue (id, target_session_id, text, queued_at, delivered_at)
               VALUES ('m5', 'pred0001', 'old', '2026-09-29T00:00:00Z', '2026-09-29T00:00:01Z');
             INSERT INTO codex_review_request_registrations
               (id, repo, pr_number, requester_session_id, notify_session_id, requested_at,
                attempt_count, poll_interval_seconds, retry_interval_seconds, state, is_active)
               VALUES ('r1', 'acme/widgets', 1660, 'pred0001', 'pred0001',
                       '2026-09-29T14:02:00Z', 0, 30, 60, 'requested', 1),
                      ('r2', 'acme/widgets', 1600, 'pred0001', 'pred0001',
                       '2026-09-29T10:00:00Z', 0, 30, 60, 'landed', 0);
             INSERT INTO scheduled_reminders (id, target_session_id, message, fire_at)
               VALUES ('s1', 'pred0001', 'check CI', '2026-09-29T15:00:00Z');
             INSERT INTO remind_registrations (id, target_session_id, soft_threshold_seconds,
               hard_threshold_seconds, registered_at, last_reset_at, cancel_on_reply_session_id)
               VALUES ('g1', 'pred0001', 60, 120, 'x', 'x', 'lead0001'),
                      ('g2', 'child001', 60, 120, 'x', 'x', 'pred0001');
             INSERT INTO rust_stop_notify_states (session_id, sender_session_id, armed_at)
               VALUES ('pred0001', 'lead0001', 'x'), ('child001', 'pred0001', 'x');
             INSERT INTO parent_wake_registrations (id, child_session_id, parent_session_id,
               period_seconds, registered_at)
               VALUES ('w1', 'pred0001', 'lead0001', 600, 'x'),
                      ('w2', 'child001', 'pred0001', 600, 'x');",
        )
        .unwrap();
        for _ in 0..2 {
            queue.hand_off_rows("pred0001", "succ0001").unwrap();
            queue.hand_off_messages("pred0001", "succ0001").unwrap();
        }
        let rows = |sql: &str| -> Vec<String> {
            let mut statement = conn.prepare(sql).unwrap();
            statement
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        assert_eq!(
            rows(
                "SELECT id || ':' || target_session_id || ':' || COALESCE(parent_session_id, '-')
                    FROM message_queue ORDER BY id"
            ),
            ["m1:succ0001:-", "m4:child001:succ0001", "m5:pred0001:-"]
        );
        assert_eq!(
            rows(
                "SELECT id || ':' || notify_session_id || ':' || requester_session_id
                    FROM codex_review_request_registrations ORDER BY id"
            ),
            ["r1:succ0001:succ0001", "r2:pred0001:pred0001"]
        );
        assert_eq!(
            rows("SELECT target_session_id FROM scheduled_reminders"),
            ["succ0001"]
        );
        assert_eq!(
            rows(
                "SELECT id || ':' || target_session_id || ':' || cancel_on_reply_session_id
                    FROM remind_registrations ORDER BY id"
            ),
            ["g1:succ0001:lead0001", "g2:child001:succ0001"]
        );
        assert_eq!(
            rows(
                "SELECT session_id || ':' || sender_session_id
                    FROM rust_stop_notify_states ORDER BY session_id"
            ),
            ["child001:succ0001", "succ0001:lead0001"]
        );
        assert_eq!(
            rows(
                "SELECT id || ':' || child_session_id || ':' || parent_session_id
                    FROM parent_wake_registrations ORDER BY id"
            ),
            ["w1:succ0001:lead0001", "w2:child001:succ0001"]
        );
        let pending = queue.handoff_pending_items("succ0001").unwrap();
        assert_eq!(pending.len(), 2);
        assert!(pending[0].starts_with("Codex review of PR #1660, requested "));
        assert!(pending[1].starts_with("Reminder at "));
        assert!(pending[1].ends_with(": check CI"));
    }

    #[test]
    fn agy_predecessor_rotates_to_h2_preserving_provider_model_and_effort() {
        let store = store("agy-rotate", "idle");
        let mut state = store.load_raw_json_value().unwrap();
        let sessions = ensure_sessions_array_mut(&mut state).unwrap();
        let pred = session_object_mut(sessions, "pred0001").unwrap();
        pred.insert("provider".to_owned(), json!("agy"));
        pred.insert("model".to_owned(), json!("gemini-4-neon-high"));
        pred.insert("reasoning_effort".to_owned(), json!("high"));
        pred.insert("friendly_name".to_owned(), json!("ruapehu"));
        store.write_raw_json_value(&state).unwrap();

        assert_eq!(
            store
                .accept_handoff("pred0001", "pred0001", &note())
                .unwrap(),
            HandoffAcceptOutcome::Accepted { ready: true }
        );
        let plan = store.claim_handoff_start("pred0001").unwrap().unwrap();
        assert_eq!(
            plan,
            SuccessorPlan {
                predecessor_id: "pred0001".to_owned(),
                predecessor_name: "ruapehu".to_owned(),
                successor_name: "ruapehu-h2".to_owned(),
                provider: "agy".to_owned(),
                model: Some("gemini-4-neon-high".to_owned()),
                reasoning_effort: Some("high".to_owned()),
                working_dir: "/repo".to_owned(),
                node: "primary".to_owned(),
                parent_session_id: Some("lead0001".to_owned()),
            }
        );

        let mut state = store.load_raw_json_value().unwrap();
        ensure_sessions_array_mut(&mut state).unwrap().push(session(
            "succagy1",
            "idle",
            json!({
                "provider": plan.provider,
                "model": plan.model,
                "reasoning_effort": plan.reasoning_effort,
                "friendly_name": plan.successor_name,
                "parent_session_id": plan.parent_session_id,
                "predecessor_session_id": plan.predecessor_id,
            }),
        ));
        store.write_raw_json_value(&state).unwrap();

        store.transfer_handoff_json("pred0001", "succagy1").unwrap();
        store.finish_handoff("pred0001").unwrap();

        let successor = store.get_session("succagy1").unwrap().unwrap();
        assert_eq!(successor.provider, "agy");
        assert_eq!(successor.model.as_deref(), Some("gemini-4-neon-high"));
        assert_eq!(successor.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(successor.friendly_name.as_deref(), Some("ruapehu-h2"));
        assert_eq!(
            successor.predecessor_session_id.as_deref(),
            Some("pred0001")
        );
        assert_eq!(
            record(&store, "pred0001").unwrap().state,
            HandoffPhase::Done
        );
    }

    #[cfg(unix)]
    #[test]
    fn retire_unsubmitted_handoff_launch_covers_codex_fork_and_agy_with_retry_cap() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_path("retire-cf-agy");
        fs::create_dir_all(&root).unwrap();
        let agy_app = root.join("agy-app");
        fs::create_dir_all(agy_app.join("brain")).unwrap();
        let state_file = root.join("sessions.json");
        let stub_runtime = |name: &str, body: &str| {
            let path = root.join(name);
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            TmuxRuntime::from_config(&crate::config::RustCoreConfig::default())
                .with_tmux_binary_for_test(path.display().to_string())
                .with_agy_app_data_dir(agy_app.clone())
        };
        let absent = stub_runtime("absent-tmux", "echo \"can't find session: x\" >&2; exit 1");
        let live = stub_runtime("live-tmux", "exit 0");
        let no_socket = stub_runtime(
            "no-socket-tmux",
            "echo 'error connecting to socket (No such file or directory)' >&2; exit 1",
        );

        let cf_log = root.join("cfsucc1-1234.log");
        let cf_events = absent
            .codex_fork_runtime_artifacts(&TmuxSessionSpec {
                session_id: "cfsucc1".into(),
                session_credential: None,
                tmux_session: "cfsucc1".into(),
                working_dir: root.display().to_string(),
                log_file: cf_log.clone(),
                provider: "codex-fork".into(),
                initial_message: None,
                force_initial_prompt_stdin: false,
                claude_session_id: None,
                model: None,
                reasoning_effort: None,
            })
            .unwrap()
            .unwrap()
            .event_stream_path;
        let base_cf = json!({
            "sessions": [
                session("cfsucc1", "stopped", json!({"provider": "codex-fork", "log_file": cf_log}))
            ],
            "handoff_deferred_sessions": {"cfsucc1": true},
            "session_runtime_launches": [{
                "id": "launch-cf-1",
                "operation_kind": "create",
                "session_id": "cfsucc1",
                "tmux_session": "cfsucc1",
                "working_dir": root,
                "log_file": cf_log,
                "provider": "codex-fork",
                "initial_message": "[sm handoff] Continue work",
                "force_initial_prompt_stdin": true,
                "credential_sha256": "deadbeef",
                "status": "failed",
                "created_at": now_rfc3339(),
                "updated_at": now_rfc3339(),
                "failure_reason": "startup timed out"
            }]
        });
        fs::write(&state_file, base_cf.to_string()).unwrap();
        let store = SessionStore::new_with_queue(state_file.clone(), root.join("queue.db"));

        // Live or inconclusive tmux fails closed.
        assert!(!store
            .retire_unsubmitted_handoff_launch("cfsucc1", &live)
            .unwrap());
        assert!(!store
            .retire_unsubmitted_handoff_launch("cfsucc1", &no_socket)
            .unwrap());
        // Written user turn in event stream fails closed.
        fs::write(
            &cf_events,
            "{\"schema_version\":2,\"event_type\":\"item/started\",\"payload\":{\"item\":{\"type\":\"userMessage\",\"content\":\"hi\"}}}\n",
        )
        .unwrap();
        assert!(!store
            .retire_unsubmitted_handoff_launch("cfsucc1", &absent)
            .unwrap());
        // Event stream with only session/configured + absent tmux -> supersedes!
        fs::write(
            &cf_events,
            "{\"schema_version\":2,\"event_type\":\"session/configured\",\"payload\":{}}\n",
        )
        .unwrap();
        assert!(store
            .retire_unsubmitted_handoff_launch("cfsucc1", &absent)
            .unwrap());

        // Enforce MAX_DEFERRED_LAUNCH_RETRIES (2): second failed launch supersedes,
        // third failed launch does not.
        for (id, expected) in [("launch-cf-2", true), ("launch-cf-3", false)] {
            let mut state = store.load_raw_json_value().unwrap();
            let mut next = state["session_runtime_launches"][0].clone();
            next["id"] = json!(id);
            next["status"] = json!("failed");
            state["session_runtime_launches"]
                .as_array_mut()
                .unwrap()
                .push(next);
            store.write_raw_json_value(&state).unwrap();
            assert_eq!(
                store
                    .retire_unsubmitted_handoff_launch("cfsucc1", &absent)
                    .unwrap(),
                expected
            );
        }

        // Agy: bound provider_resume_id or matching brain transcript fails closed;
        // null resume id + empty brain + absent tmux supersedes.
        let brief = "[sm handoff] You are taking over from worker (pred0001).";
        let base_agy = json!({
            "sessions": [
                session("agysucc1", "stopped", json!({"provider": "agy", "provider_resume_id": null}))
            ],
            "handoff_deferred_sessions": {"agysucc1": true},
            "session_runtime_launches": [{
                "id": "launch-agy-1",
                "operation_kind": "create",
                "session_id": "agysucc1",
                "tmux_session": "agysucc1",
                "working_dir": root,
                "log_file": root.join("agysucc1.log"),
                "provider": "agy",
                "provider_resume_id": null,
                "initial_message": brief,
                "force_initial_prompt_stdin": true,
                "credential_sha256": "deadbeef",
                "status": "failed",
                "created_at": now_rfc3339(),
                "updated_at": now_rfc3339(),
                "failure_reason": "timed out waiting for agy"
            }]
        });
        store.write_raw_json_value(&base_agy).unwrap();
        let match_logs = agy_app
            .join("brain")
            .join("conv-1")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&match_logs).unwrap();
        let match_file = match_logs.join("transcript.jsonl");
        fs::write(
            &match_file,
            format!(
                "{{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>\\n{brief}\\n</USER_REQUEST>\"}}\n"
            ),
        )
        .unwrap();
        assert!(!store
            .retire_unsubmitted_handoff_launch("agysucc1", &absent)
            .unwrap());
        fs::remove_file(&match_file).unwrap();
        assert!(store
            .retire_unsubmitted_handoff_launch("agysucc1", &absent)
            .unwrap());

        fs::remove_dir_all(&root).unwrap();
    }
}

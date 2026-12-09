pub mod local_wall;
mod opencode_messages;
use opencode_messages::ensure_handoff_provider_bindings_resolved;
pub mod quiet;
pub mod shell;

#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, OnceLock, RwLock,
    },
    thread,
    time::{Duration as StdDuration, Instant},
};

use anyhow::{bail, Context, Result};
use nix::{
    errno::Errno,
    sys::signal::{kill, killpg, Signal},
    unistd::Pid,
};
use rand_core::{OsRng, RngCore};
use rusqlite::{
    params,
    types::{Value as SqlValue, ValueRef},
    Connection, OpenFlags, OptionalExtension, TransactionBehavior,
};
use serde::Serialize;
use serde_json::{Number as JsonNumber, Value as JsonValue};
use time::{
    format_description::well_known::Rfc3339, macros::format_description, Duration, OffsetDateTime,
    PrimitiveDateTime,
};

fn queue_shutdown_cell() -> &'static RwLock<crate::handover::Shutdown> {
    static SHUTDOWN: OnceLock<RwLock<crate::handover::Shutdown>> = OnceLock::new();
    SHUTDOWN.get_or_init(|| RwLock::new(crate::handover::Shutdown::default()))
}

pub fn set_live_queue_shutdown(shutdown: crate::handover::Shutdown) {
    *queue_shutdown_cell().write().unwrap() = shutdown;
}

pub(crate) fn queue_shutdown() -> crate::handover::Shutdown {
    queue_shutdown_cell().read().unwrap().clone()
}

#[derive(Debug, Clone)]
pub struct RetainedQueueStore {
    db_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledReminder {
    pub id: String,
    pub target_session_id: String,
    pub message: String,
    pub fire_at: String,
    pub recurring_interval_seconds: Option<i64>,
    pub fired: bool,
    pub is_active: bool,
}

impl ScheduledReminder {
    pub fn overdue_seconds(&self, now_utc: OffsetDateTime) -> Option<i64> {
        scheduled_reminder_elapsed_seconds(&self.fire_at, now_utc)
    }

    pub fn recurring_interval_is_valid_at(&self, now_utc: OffsetDateTime) -> bool {
        self.recurring_interval_seconds.is_none_or(|interval| {
            interval > 0
                && local_now_naive(now_utc).is_some_and(|now_local| {
                    now_local.checked_add(Duration::seconds(interval)).is_some()
                })
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledReminderDelivery {
    pub reminder: ScheduledReminder,
    pub queue_message_id: String,
}

#[derive(Debug, Clone, Default)]
pub struct CodexReviewRequestFilters {
    pub notify_session_id: Option<String>,
    pub repo: Option<String>,
    pub pr_number: Option<i64>,
    pub include_inactive: bool,
}

/// What advancing a review request's reviewer step did.
#[derive(Debug, Clone, PartialEq)]
pub enum ReviewStepAdvance {
    /// The request was inactive or had already left the expected step.
    Stale,
    /// The next reviewer in the chain is up.
    Advanced,
    /// No reviewer was left: the request ended and its wake is queued.
    Exhausted(Box<CodexReviewRequestRegistration>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexReviewRequestRegistration {
    pub id: String,
    pub repo: String,
    pub pr_number: i64,
    pub requester_session_id: Option<String>,
    pub notify_session_id: String,
    pub steer: Option<String>,
    pub requested_head_sha: Option<String>,
    pub superseded_by_request_id: Option<String>,
    pub superseded_at: Option<String>,
    pub requested_at: String,
    pub latest_request_comment_id: Option<i64>,
    pub latest_request_comment_url: Option<String>,
    pub latest_request_posted_at: Option<String>,
    pub attempt_count: i64,
    pub next_retry_at: Option<String>,
    pub poll_interval_seconds: i64,
    pub retry_interval_seconds: i64,
    pub pickup_detected_at: Option<String>,
    pub pickup_source: Option<String>,
    pub review_landed_at: Option<String>,
    pub review_source: Option<String>,
    pub review_comment_id: Option<JsonValue>,
    pub review_url: Option<String>,
    pub last_polled_at: Option<String>,
    pub last_error: Option<String>,
    pub state: String,
    pub is_active: bool,
    pub chain_json: Option<String>,
    pub policy_source: Option<String>,
    pub step_index: i64,
    pub step_state: Option<String>,
    pub step_started_at: Option<String>,
    pub step_failures: i64,
    pub steps_log_json: Option<String>,
    pub reviewer_session_id: Option<String>,
    pub checkout_snapshot: Option<String>,
    pub run_job_id: Option<String>,
    pub reviewer_label: Option<String>,
    pub round: i64,
    pub findings_json: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateCodexReviewRequest {
    pub repo: String,
    pub pr_number: i64,
    pub requester_session_id: Option<String>,
    pub notify_session_id: String,
    pub steer: Option<String>,
    pub requested_head_sha: String,
    pub latest_request_comment_id: Option<i64>,
    pub latest_request_comment_url: Option<String>,
    pub latest_request_posted_at: String,
    pub poll_interval_seconds: i64,
    pub retry_interval_seconds: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryCodexReviewRequest {
    pub latest_request_comment_id: Option<i64>,
    pub latest_request_comment_url: Option<String>,
    pub latest_request_posted_at: String,
    pub next_retry_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompleteCodexReviewRequest {
    pub review_landed_at: String,
    pub review_source: Option<String>,
    pub review_comment_id: Option<JsonValue>,
    pub review_url: Option<String>,
    pub last_polled_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewChannel {
    pub state: String,
    pub paused_at: Option<String>,
    pub refusal_url: Option<String>,
    pub next_check_at: Option<String>,
    pub check_request_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct QueueJobFilters {
    pub notify_session_id: Option<String>,
    pub job_type: Option<String>,
    pub state: Option<String>,
    pub include_terminal: bool,
    /// Active jobs plus jobs that finished at or after this time (RFC 3339);
    /// overrides `include_terminal`. The Queue page's refresh (sm#1609).
    pub finished_since: Option<String>,
    /// Newest jobs; None or zero preserves the unlimited historical API.
    pub limit: Option<usize>,
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueueJobRecord {
    #[serde(skip)]
    pub near_idle_since: Option<String>,
    pub local_agent_id: Option<String>,
    pub quiet_alerted_at: Option<String>,
    pub id: String,
    #[serde(rename = "type")]
    pub job_type: String,
    pub label: String,
    pub requester_session_id: Option<String>,
    pub notify_session_id: Option<String>,
    pub cwd: String,
    pub argv: Option<Vec<String>>,
    pub script_path: Option<String>,
    pub timeout_seconds: i64,
    pub max_wait_seconds: i64,
    pub cpu_percent: Option<u8>,
    pub gpu_percent: Option<u8>,
    pub memory_bytes: Option<i64>,
    pub state: String,
    pub holding_reason: Option<String>,
    pub queued_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub pid: Option<i64>,
    pub process_group_id: Option<i64>,
    pub exit_code: Option<i64>,
    pub log_path: Option<String>,
    /// Guard evidence recorded before a `memory_exceeded` or
    /// `process_limit_exceeded` termination.
    pub termination_detail: Option<JsonValue>,
    /// Per-job process cap in force when the job started; `None` for jobs
    /// started before the cap existed or with it disabled.
    pub process_limit: Option<i64>,
    /// Most processes seen at once in the job's process group.
    pub peak_process_count: Option<i64>,
    /// When the owner started this run with Start now, past every admission
    /// rule (sm#1627); cleared if host memory pressure puts it back in line.
    pub owner_forced_at: Option<String>,
    /// The tickets that place the job in a board lane (appendix H).
    #[serde(skip)]
    pub rank_tickets: Option<Vec<(String, i64)>>,
    /// Seconds between SIGTERM and SIGKILL when sm stops the job; `None`
    /// means the server's `queue_runner.cancel_grace_seconds`.
    pub stop_grace_seconds: Option<i64>,
    /// When sm sent the job SIGTERM to stop it (sm#2146).
    pub stop_requested_at: Option<String>,
    /// The last signal sm sent to stop the job: `SIGTERM` or `SIGKILL`.
    pub stop_signal: Option<String>,
}

impl QueueJobRecord {
    pub fn holds_slot(&self) -> bool {
        holds_slot(&self.state, &self.job_type, self.near_idle_since.is_some())
    }
}

fn holds_slot(state: &str, job_type: &str, near_idle: bool) -> bool {
    state == "running" && job_type != shell::SHELL_JOB_TYPE && !near_idle
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct QueueAdmissionPolicy {
    pub max_running_jobs: i64,
    pub perf_cooldown_seconds: i64,
    pub tests_max_concurrent: usize,
    pub perf_max_concurrent: usize,
    pub background_max_concurrent: usize,
    pub service_max_concurrent: usize,
    pub review_max_concurrent: usize,
    pub memory_min_free_bytes: i64,
    pub resource_retry_interval_seconds: u64,
    /// Process slots below the user's ceiling that queue jobs may not take (#1516).
    pub process_reserve: i64,
    /// Processes one job's process group may hold before it is stopped; 0 disables.
    pub job_process_limit: i64,
}

impl Default for QueueAdmissionPolicy {
    fn default() -> Self {
        Self {
            max_running_jobs: DEFAULT_MAX_RUNNING_QUEUE_JOBS,
            perf_cooldown_seconds: DEFAULT_PERF_COOLDOWN_SECONDS,
            tests_max_concurrent: 2,
            perf_max_concurrent: 1,
            background_max_concurrent: 2,
            service_max_concurrent: 0,
            review_max_concurrent: 4,
            memory_min_free_bytes: 8 * 1024 * 1024 * 1024,
            resource_retry_interval_seconds: 10,
            process_reserve: 1024,
            job_process_limit: 2048,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueueRecoverySummary {
    pub recovered_running: usize,
    pub retried_completion_notifications: usize,
    pub started_pending: usize,
    pub requeued_pending: usize,
    pub held_pending: usize,
    pub polling_running: usize,
    pub finished_succeeded: usize,
    pub finished_failed: usize,
    pub finished_timed_out: usize,
    pub finished_cancelled: usize,
    pub finished_displaced: usize,
    pub finished_host_restart: usize,
    pub revived_failed: usize,
}

#[derive(Debug, Clone)]
struct QueueJobRuntimeRecord {
    near_idle_since: Option<i64>,
    local_agent_id: Option<String>,
    local_binding_json: Option<String>,
    owner: Option<String>,
    id: String,
    label: String,
    job_type: String,
    state: String,
    notify_session_id: Option<String>,
    queued_at: String,
    started_at: Option<String>,
    finished_at: Option<String>,
    holding_reason: Option<String>,
    wrapper_path: Option<String>,
    log_path: Option<String>,
    exit_code_path: Option<String>,
    timeout_seconds: i64,
    max_wait_seconds: i64,
    cpu_percent: Option<u8>,
    gpu_percent: Option<u8>,
    memory_bytes: Option<i64>,
    pid: Option<i64>,
    process_group_id: Option<i64>,
    exit_code: Option<i64>,
    completion_notified_at: Option<String>,
    termination_detail_json: Option<String>,
    revived_at: Option<String>,
    process_limit: Option<i64>,
    peak_process_count: Option<i64>,
    owner_forced_at: Option<String>,
    rank_tickets: Option<Vec<(String, i64)>>,
    stop_grace_seconds: Option<i64>,
    stop_requested_at: Option<String>,
    stop_signal: Option<String>,
    /// Descendants that had left the job's group when sm sent SIGTERM; they
    /// cannot be traced to the job once their parents exit.
    stop_escaped_pids: Vec<i64>,
    /// The job's lane rank for this admission pass; `i64::MAX` without one.
    lane_rank: i64,
    /// The submitted argv as stored; a shell job's exact command (sm#2412).
    argv_json: Option<String>,
}

impl QueueJobRuntimeRecord {
    fn holds_slot(&self) -> bool {
        holds_slot(&self.state, &self.job_type, self.near_idle_since.is_some())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecoveredQueueJobAction {
    Polling,
    Finished(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CreateQueueJob {
    #[serde(skip)]
    pub local_submitter: Option<crate::local_egress::gateway::VerifiedLocalAgent>,
    pub job_type: String,
    pub label: String,
    pub requester_session_id: Option<String>,
    pub notify_session_id: String,
    pub cwd: String,
    pub argv: Option<Vec<String>>,
    pub script: Option<String>,
    pub env: BTreeMap<String, String>,
    pub timeout_seconds: i64,
    pub cpu_percent: Option<u8>,
    pub gpu_percent: Option<u8>,
    pub memory_bytes: Option<i64>,
    /// The tickets the job's claimant held at submit (sm board, appendix
    /// H1); `None` when no claimant was found.
    pub rank_tickets: Option<Vec<(String, i64)>>,
}

/// How many parents the submit-time lane lookup climbs (appendix H1).
pub const QUEUE_RANK_ANCESTOR_HOPS: usize = 8;

/// The tickets that place a new job in a board lane (sm board, appendix
/// H1): the active claims of the first claimant found. The claimant is the
/// requester when it holds a claim, else its nearest claiming ancestor
/// within eight hops, else the holder of the claim whose worktree contains
/// `cwd` (the longest such worktree). PR claims count as the tickets
/// `pr_tickets` maps them to. `None` when no claimant is found.
pub fn queue_rank_tickets(
    requester: Option<&str>,
    cwd: &Path,
    active_claims: &[crate::work_claims::WorkClaim],
    parent_of: &dyn Fn(&str) -> Option<String>,
    pr_tickets: &dyn Fn(&str, i64) -> Vec<i64>,
) -> Option<Vec<(String, i64)>> {
    let holds = |session: &str| {
        active_claims
            .iter()
            .any(|claim| claim.session_id == session)
    };
    let mut claimant = None;
    let mut current = requester.map(ToOwned::to_owned);
    for _ in 0..=QUEUE_RANK_ANCESTOR_HOPS {
        let Some(session) = current.take() else { break };
        if holds(&session) {
            claimant = Some(session);
            break;
        }
        current = parent_of(&session);
    }
    let claimant = claimant.or_else(|| {
        active_claims
            .iter()
            .filter_map(|claim| {
                let worktree = Path::new(claim.worktree_path.as_deref()?);
                let worktree = worktree
                    .canonicalize()
                    .unwrap_or_else(|_| worktree.to_path_buf());
                cwd.starts_with(&worktree)
                    .then(|| (worktree.components().count(), claim.session_id.clone()))
            })
            .max_by_key(|(depth, _)| *depth)
            .map(|(_, session)| session)
    })?;
    let mut tickets = BTreeSet::new();
    for claim in active_claims
        .iter()
        .filter(|claim| claim.session_id == claimant)
    {
        let repo = crate::work_claims::canonical_repo(&claim.repo);
        match claim.kind() {
            crate::work_claims::WorkKind::Ticket => {
                tickets.insert((repo, claim.number));
            }
            crate::work_claims::WorkKind::Pr => {
                for ticket in pr_tickets(&repo, claim.number) {
                    tickets.insert((repo.clone(), ticket));
                }
            }
        }
    }
    Some(tickets.into_iter().collect())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingMessage {
    pub id: String,
    pub target_session_id: String,
    pub text: String,
    pub delivery_mode: String,
    pub has_delivery_side_effects: bool,
    pub sender_session_id: Option<String>,
    pub sender_name: Option<String>,
    pub from_sm_send: bool,
    pub notify_on_delivery: bool,
    pub notify_after_seconds: Option<u64>,
    pub notify_on_stop: bool,
    pub remind_soft_threshold: Option<u64>,
    pub remind_hard_threshold: Option<u64>,
    pub remind_cancel_on_reply_session_id: Option<String>,
    pub parent_session_id: Option<String>,
    pub message_category: Option<String>,
    pub response_relay_source: Option<String>,
    /// When the row entered the queue; `None` for a message built for
    /// immediate delivery that never waited there.
    pub queued_at: Option<String>,
}

/// A queued `sm send` message delivered at least this long after it was
/// sent carries its send instant, so the recipient reads whatever the
/// sender said about itself as of that instant rather than as current.
pub const QUEUED_SEND_STAMP_MIN_DELAY_SECONDS: i64 = 60;

impl PendingMessage {
    /// The text to type into the recipient. An `sm send` message that
    /// waited in the queue for `QUEUED_SEND_STAMP_MIN_DELAY_SECONDS` or
    /// longer has its `[Input from: ...]` header extended with the send
    /// time and the delay (#1224); every other message goes out as stored.
    pub fn delivery_text(&self, now_utc: OffsetDateTime) -> String {
        let Some(stamp) = self.queued_send_stamp(now_utc) else {
            return self.text.clone();
        };
        let (first_line, rest) = match self.text.split_once('\n') {
            Some((first_line, rest)) => (first_line, Some(rest)),
            None => (self.text.as_str(), None),
        };
        let header = first_line
            .strip_suffix(" via sm send]")
            .filter(|_| first_line.starts_with("[Input from: "));
        match (header, rest) {
            (Some(header), Some(rest)) => format!("{header} via sm send \u{b7} {stamp}]\n{rest}"),
            (Some(header), None) => format!("{header} via sm send \u{b7} {stamp}]"),
            (None, _) => format!("[sm send \u{b7} {stamp}]\n{}", self.text),
        }
    }

    fn queued_send_stamp(&self, now_utc: OffsetDateTime) -> Option<String> {
        if !self.from_sm_send {
            return None;
        }
        // Rows this server writes carry an offset; a legacy naive local
        // timestamp cannot give a trustworthy delay, so it gets no stamp.
        let sent_at = OffsetDateTime::parse(self.queued_at.as_deref()?.trim(), &Rfc3339).ok()?;
        let delay_seconds = (now_utc - sent_at).whole_seconds();
        if delay_seconds < QUEUED_SEND_STAMP_MIN_DELAY_SECONDS {
            return None;
        }
        let sent_at = sent_at
            .to_offset(time::UtcOffset::UTC)
            .format(format_description!("[hour]:[minute]:[second]"))
            .ok()?;
        Some(format!(
            "sent {sent_at} UTC, delivered {} later; sender state may have changed since",
            queued_delay_text(delay_seconds)
        ))
    }
}

fn queued_delay_text(seconds: i64) -> String {
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{minutes}m");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("{hours}h {}m", minutes % 60);
    }
    format!("{}d {}h", hours / 24, hours % 24)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopNotifyState {
    pub session_id: String,
    pub sender_session_id: String,
    pub sender_name: String,
    pub delay_seconds: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ParentRoutingWakeRow {
    pub id: String,
    pub child_session_id: String,
    pub parent_session_id: String,
    pub period_seconds: i64,
    pub is_active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ParentRoutingMessageRow {
    pub id: String,
    pub child_session_id: String,
    pub parent_session_id: String,
    pub creates_parent_wake: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ParentRoutingSnapshot {
    pub wake_rows: Vec<ParentRoutingWakeRow>,
    pub message_rows: Vec<ParentRoutingMessageRow>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParentRoutingRetargetResult {
    pub delivered_message_rows: Vec<ParentRoutingMessageRow>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueueMessageMetadata {
    pub sender_session_id: Option<String>,
    pub sender_name: Option<String>,
    pub from_sm_send: bool,
    pub timeout_seconds: Option<u64>,
    pub notify_on_delivery: bool,
    pub notify_after_seconds: Option<u64>,
    pub notify_on_stop: bool,
    pub remind_soft_threshold: Option<u64>,
    pub remind_hard_threshold: Option<u64>,
    pub remind_cancel_on_reply_session_id: Option<String>,
    pub parent_session_id: Option<String>,
    pub message_category: Option<String>,
    pub response_relay_source: Option<String>,
}

impl QueueMessageMetadata {
    pub fn has_delivery_side_effects(&self) -> bool {
        self.notify_on_delivery
            || self.notify_after_seconds.is_some()
            || self.notify_on_stop
            || self.remind_soft_threshold.is_some()
            || self.remind_hard_threshold.is_some()
            || self
                .remind_cancel_on_reply_session_id
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty())
            || self
                .parent_session_id
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty())
    }
}

impl RetainedQueueStore {
    pub fn new(db_path: PathBuf) -> Self {
        Self { db_path }
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Whether a submitted prompt repeats text the server recently injected.
    pub fn recently_delivered_prompt(&self, session_id: &str, prompt: &str) -> Result<bool> {
        self.with_connection(|conn| {
            let since = (time::OffsetDateTime::now_utc() - time::Duration::seconds(120))
                .format(&time::format_description::well_known::Rfc3339)?;
            let mut statement = conn.prepare(
                "SELECT text, message_category FROM message_queue \
                 WHERE target_session_id = ?1 AND delivered_at >= ?2",
            )?;
            let rows = statement.query_map(params![session_id, since], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })?;
            for row in rows {
                let (text, category) = row?;
                if text.trim() == prompt.trim()
                    || (category.as_deref() == Some("native_rename")
                        && prompt.trim().starts_with("/rename "))
                {
                    return Ok(true);
                }
            }
            Ok(false)
        })
    }

    pub fn github_review_channel_from_path(db_path: &Path) -> Result<ReviewChannel> {
        let conn = Connection::open(db_path)?;
        init_codex_review_requests_schema(&conn)?;
        let channel = conn.query_row(
            "SELECT state, paused_at, refusal_url, next_check_at, check_request_id FROM review_channels WHERE name = 'github_codex'",
            [],
            |row| Ok(ReviewChannel { state: row.get(0)?, paused_at: row.get(1)?, refusal_url: row.get(2)?, next_check_at: row.get(3)?, check_request_id: row.get(4)? }),
        ).optional()?;
        Ok(channel.unwrap_or(ReviewChannel {
            state: "available".to_owned(),
            paused_at: None,
            refusal_url: None,
            next_check_at: None,
            check_request_id: None,
        }))
    }

    /// Reserve the one probe after a quota pause. Other requests skip GitHub Codex.
    pub fn reserve_github_review_check_in_path(
        db_path: &Path,
        request_id: &str,
        now: &str,
    ) -> Result<bool> {
        let mut conn = Connection::open(db_path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        init_codex_review_requests_schema(&tx)?;
        let channel = tx.query_row(
            "SELECT state, next_check_at, check_request_id FROM review_channels WHERE name = 'github_codex'",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?, row.get::<_, Option<String>>(2)?)),
        ).optional()?;
        let allowed = match channel {
            None => true,
            Some((state, _, _)) if state == "available" => true,
            Some((_, next_check, check_id)) => {
                check_id.is_none() && next_check.as_deref().is_some_and(|due| due <= now)
            }
        };
        if allowed {
            tx.execute("UPDATE review_channels SET check_request_id = ?1, updated_at = ?2 WHERE name = 'github_codex' AND state = 'paused'", params![request_id, now])?;
        }
        tx.commit()?;
        Ok(allowed)
    }

    /// Returns true only for the first refusal of this pause.
    pub fn pause_github_review_channel_in_path(
        db_path: &Path,
        refusal_url: Option<&str>,
        now: &str,
        next_check_at: &str,
    ) -> Result<bool> {
        let mut conn = Connection::open(db_path)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        init_codex_review_requests_schema(&tx)?;
        let previous = tx
            .query_row(
                "SELECT state, paused_at FROM review_channels WHERE name = 'github_codex'",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .optional()?;
        let first = previous.as_ref().is_none_or(|(state, _)| state != "paused");
        let paused_at = previous
            .and_then(|(_, at)| at)
            .filter(|_| !first)
            .unwrap_or_else(|| now.to_owned());
        tx.execute("INSERT INTO review_channels (name, state, paused_at, refusal_url, next_check_at, check_request_id, updated_at) VALUES ('github_codex', 'paused', ?1, ?2, ?3, NULL, ?4) ON CONFLICT(name) DO UPDATE SET state = 'paused', paused_at = excluded.paused_at, refusal_url = excluded.refusal_url, next_check_at = excluded.next_check_at, check_request_id = NULL, updated_at = excluded.updated_at", params![paused_at, refusal_url, next_check_at, now])?;
        tx.commit()?;
        Ok(first)
    }

    pub fn mark_github_review_available_in_path(
        db_path: &Path,
        request_id: &str,
        now: &str,
    ) -> Result<()> {
        let conn = Connection::open(db_path)?;
        conn.execute("UPDATE review_channels SET state = 'available', paused_at = NULL, refusal_url = NULL, next_check_at = NULL, check_request_id = NULL, updated_at = ?2 WHERE name = 'github_codex' AND check_request_id = ?1", params![request_id, now])?;
        Ok(())
    }

    pub fn defer_github_review_check_in_path(
        db_path: &Path,
        request_id: &str,
        next_check_at: &str,
        now: &str,
    ) -> Result<()> {
        let conn = Connection::open(db_path)?;
        conn.execute("UPDATE review_channels SET next_check_at = ?2, check_request_id = NULL, updated_at = ?3 WHERE name = 'github_codex' AND check_request_id = ?1", params![request_id, next_check_at, now])?;
        Ok(())
    }

    pub fn request_github_review_check_in_path(db_path: &Path, now: &str) -> Result<()> {
        let conn = Connection::open(db_path)?;
        conn.execute("UPDATE review_channels SET next_check_at = ?1, updated_at = ?1 WHERE name = 'github_codex' AND state = 'paused'", [now])?;
        Ok(())
    }

    /// Records the reviewer's request comment, only while the request is still
    /// on `step`: a post that finishes after an owner skip leaves the next
    /// reviewer's step alone (#2586).
    pub fn mark_github_review_posted_in_path(
        db_path: &Path,
        request_id: &str,
        step: i64,
        comment_id: Option<i64>,
        comment_url: Option<&str>,
        posted_at: &str,
    ) -> Result<Option<CodexReviewRequestRegistration>> {
        let conn = Connection::open(db_path)?;
        conn.execute("UPDATE codex_review_request_registrations SET latest_request_comment_id = ?2, latest_request_comment_url = ?3, latest_request_posted_at = ?4, step_state = 'posted', step_started_at = ?4, attempt_count = attempt_count + 1 WHERE id = ?1 AND is_active = 1 AND step_index = ?5", params![request_id, comment_id, comment_url, posted_at, step])?;
        get_codex_review_request_conn(&conn, request_id)
    }

    pub fn reconcile_initial_review_head_in_path(
        db_path: &Path,
        request_id: &str,
        head: &str,
    ) -> Result<()> {
        let conn = Connection::open(db_path)?;
        conn.execute("UPDATE codex_review_request_registrations SET requested_head_sha = ?2 WHERE id = ?1 AND is_active = 1 AND step_state = 'posted' AND attempt_count = 1", params![request_id, head])?;
        Ok(())
    }

    pub fn initialize_review_chain(
        db_path: &Path,
        id: &str,
        chain: &[JsonValue],
        source: &str,
    ) -> Result<()> {
        let conn = Connection::open(db_path)?;
        conn.execute("UPDATE codex_review_request_registrations SET chain_json=?2, step_state='ready', reviewer_label=?3, policy_source=?4 WHERE id=?1 AND is_active=1",params![id,serde_json::to_string(chain)?,crate::review::label(&chain[0]),source])?;
        Ok(())
    }

    pub fn attach_review_job(
        db_path: &Path,
        id: &str,
        index: i64,
        job: &QueueJobRecord,
    ) -> Result<()> {
        let conn = Connection::open(db_path)?;
        conn.execute("UPDATE codex_review_request_registrations SET run_job_id=?3,step_state=?4 WHERE id=?1 AND step_index=?2 AND is_active=1",params![id,index,job.id,match job.state.as_str() {"running" => "running", "pending" => "queued", _ => "finished"}])?;
        Ok(())
    }

    /// A paired step has its reviewer; the round waits until it is idle.
    pub fn attach_paired_reviewer(
        db_path: &Path,
        id: &str,
        index: i64,
        session_id: &str,
        label: &str,
    ) -> Result<bool> {
        let conn = Connection::open(db_path)?;
        let attached = conn.execute("UPDATE codex_review_request_registrations SET reviewer_session_id=?3, reviewer_label=?4, step_state='waiting_reviewer' WHERE id=?1 AND step_index=?2 AND is_active=1",params![id,index,session_id,label])?;
        Ok(attached == 1)
    }

    /// The round goes to the reviewer with its snapshot, in one transaction:
    /// its timers start now. False when the step moved on meanwhile.
    pub fn send_paired_round_in_path(
        db_path: &Path,
        id: &str,
        index: i64,
        snapshot: &str,
        now: &str,
        reviewer: &str,
        text: &str,
    ) -> Result<bool> {
        let conn = Connection::open(db_path)?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        init_schema(&conn)?;
        with_immediate_transaction(&conn, |conn| {
            let changed = conn.execute("UPDATE codex_review_request_registrations SET checkout_snapshot=?3, step_state='reviewing', step_started_at=?4 WHERE id=?1 AND step_index=?2 AND is_active=1 AND step_state='waiting_reviewer' AND reviewer_session_id=?5",params![id,index,snapshot,now,reviewer])?;
            if changed == 1 {
                enqueue_message_with_metadata_conn(
                    conn,
                    reviewer,
                    text,
                    "sequential",
                    QueueMessageMetadata::default(),
                )?;
            }
            Ok(changed == 1)
        })
    }

    pub fn record_review_findings(db_path: &Path, id: &str, findings: &JsonValue) -> Result<()> {
        let conn = Connection::open(db_path)?;
        conn.execute(
            "UPDATE codex_review_request_registrations SET findings_json=?2 WHERE id=?1",
            params![id, findings.to_string()],
        )?;
        Ok(())
    }

    /// Sets the state of the request's current step, only while it is still `step`.
    pub fn mark_github_review_step_in_path(
        db_path: &Path,
        request_id: &str,
        step: i64,
        step_state: &str,
        failures: i64,
        now: &str,
    ) -> Result<Option<CodexReviewRequestRegistration>> {
        let conn = Connection::open(db_path)?;
        conn.execute("UPDATE codex_review_request_registrations SET step_state = ?2, step_failures = ?3, last_polled_at = ?4 WHERE id = ?1 AND is_active = 1 AND step_index = ?5", params![request_id, step_state, failures, now, step])?;
        get_codex_review_request_conn(&conn, request_id)
    }

    pub fn assign_review_to_owner_in_path(
        db_path: &Path,
        request_id: &str,
        owner: &str,
        now: &str,
        wake: &str,
    ) -> Result<Option<CodexReviewRequestRegistration>> {
        let conn = Connection::open(db_path)?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        init_schema(&conn)?;
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| {
            let changed = conn.execute("UPDATE codex_review_request_registrations SET state = 'owner', is_active = 1, step_state = 'owner', step_started_at = ?2, reviewer_label = ?3 WHERE id = ?1 AND state = 'no_reviewer' AND is_active = 0", params![request_id, now, owner])?;
            if changed == 0 {
                return Ok(None);
            }
            let registration = get_codex_review_request_conn(&conn, request_id)?
                .ok_or_else(|| anyhow::anyhow!("owner review request disappeared"))?;
            enqueue_message_with_metadata_conn(
                &conn,
                &registration.notify_session_id,
                wake,
                "sequential",
                QueueMessageMetadata::default(),
            )?;
            Ok(Some(registration))
        })();
        match result {
            Ok(registration) => {
                conn.execute_batch("COMMIT")?;
                Ok(registration)
            }
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    pub fn finish_github_review_step_in_path(
        db_path: &Path,
        request_id: &str,
        reason: &str,
        now: &str,
        wake: &str,
    ) -> Result<Option<CodexReviewRequestRegistration>> {
        Ok(
            match Self::advance_review_step_in_path(
                db_path, request_id, None, "failed", reason, now, wake,
            )? {
                ReviewStepAdvance::Exhausted(finished) => Some(*finished),
                ReviewStepAdvance::Stale | ReviewStepAdvance::Advanced => None,
            },
        )
    }

    /// Ends the request's current reviewer step and moves to the next one, or
    /// ends the request with a wake when the chain is exhausted. With
    /// `expected_step`, a request that has already left that step is left alone,
    /// so a timeout and an owner skip of the same step advance it once (#2586).
    #[allow(clippy::too_many_arguments)] // one transaction's inputs; a struct would only rename them
    pub fn advance_review_step_in_path(
        db_path: &Path,
        request_id: &str,
        expected_step: Option<i64>,
        outcome: &str,
        reason: &str,
        now: &str,
        wake: &str,
    ) -> Result<ReviewStepAdvance> {
        let conn = Connection::open(db_path)?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        init_schema(&conn)?;
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| {
            let Some(registration) = get_codex_review_request_conn(&conn, request_id)? else {
                return Ok(ReviewStepAdvance::Stale);
            };
            if !registration.is_active
                || expected_step.is_some_and(|step| step != registration.step_index)
            {
                return Ok(ReviewStepAdvance::Stale);
            }
            let started_at = registration
                .step_started_at
                .as_deref()
                .unwrap_or(&registration.requested_at);
            let mut log: Vec<JsonValue> =
                serde_json::from_str(registration.steps_log_json.as_deref().unwrap_or("[]"))?;
            log.push(serde_json::json!({"index":registration.step_index,"label":registration.reviewer_label,"started_at":started_at,"ended_at":now,"outcome":outcome,"reason":reason}));
            let log = serde_json::json!(log);
            let chain: Vec<JsonValue> =
                serde_json::from_str(registration.chain_json.as_deref().unwrap_or("[]"))?;
            if let Some(step) = chain.get((registration.step_index + 1) as usize) {
                conn.execute("UPDATE codex_review_request_registrations SET steps_log_json=?2, step_index=step_index+1, step_state='ready', step_started_at=?3, step_failures=0, run_job_id=NULL, reviewer_label=?4, last_error=?5 WHERE id=?1 AND is_active=1",params![request_id,log.to_string(),now,crate::review::label(step),reason])?;
                return Ok(ReviewStepAdvance::Advanced);
            }
            conn.execute("UPDATE codex_review_request_registrations SET steps_log_json = ?2, step_state = 'finished', state = 'no_reviewer', is_active = 0, last_polled_at = ?3, last_error = ?4, next_retry_at = NULL WHERE id = ?1 AND is_active = 1", params![request_id, log.to_string(), now, reason])?;
            let finished = get_codex_review_request_conn(&conn, request_id)?
                .ok_or_else(|| anyhow::anyhow!("finished review request disappeared"))?;
            enqueue_message_with_metadata_conn(
                &conn,
                &finished.notify_session_id,
                wake,
                "sequential",
                QueueMessageMetadata::default(),
            )?;
            Ok(ReviewStepAdvance::Exhausted(Box::new(finished)))
        })();
        match result {
            Ok(advance) => {
                conn.execute_batch("COMMIT")?;
                Ok(advance)
            }
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    pub fn list_codex_review_requests_from_path(
        db_path: &Path,
        filters: CodexReviewRequestFilters,
    ) -> Result<Vec<CodexReviewRequestRegistration>> {
        if !db_path.exists() {
            return Ok(Vec::new());
        }
        let conn = match Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
            Ok(conn) => conn,
            Err(_) => return Ok(Vec::new()),
        };
        list_codex_review_requests_conn(&conn, filters)
    }

    /// Active requests from before review chains shipped keep their original
    /// comment and head, but follow the current one-step GitHub Codex rules.
    pub fn upgrade_legacy_review_request_in_path(db_path: &Path, request_id: &str) -> Result<()> {
        let conn = Connection::open(db_path)?;
        conn.execute(
            "UPDATE codex_review_request_registrations SET \
             chain_json = '[{\"kind\":\"github_codex\"}]', policy_source = 'default', \
             step_index = 0, step_state = CASE WHEN pickup_detected_at IS NULL THEN 'posted' ELSE 'picked_up' END, \
             step_started_at = COALESCE(latest_request_posted_at, requested_at), \
             step_failures = 0, reviewer_label = 'GitHub Codex', round = COALESCE(round, 1) \
             WHERE id = ?1 AND is_active = 1 AND chain_json IS NULL AND requested_head_sha IS NOT NULL",
            [request_id],
        )?;
        Ok(())
    }

    pub fn ensure_codex_review_requests_schema_from_path(db_path: &Path) -> Result<()> {
        if !db_path.exists() {
            return Ok(());
        }
        let conn = Connection::open(db_path)?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        init_codex_review_requests_schema(&conn)
    }

    pub fn list_active_codex_review_requests_from_path(
        db_path: &Path,
    ) -> Result<Vec<CodexReviewRequestRegistration>> {
        Self::list_codex_review_requests_from_path(
            db_path,
            CodexReviewRequestFilters {
                include_inactive: false,
                ..CodexReviewRequestFilters::default()
            },
        )
    }

    pub fn get_codex_review_request_from_path(
        db_path: &Path,
        request_id: &str,
    ) -> Result<Option<CodexReviewRequestRegistration>> {
        if !db_path.exists() {
            return Ok(None);
        }
        let conn = match Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
            Ok(conn) => conn,
            Err(_) => return Ok(None),
        };
        get_codex_review_request_conn(&conn, request_id)
    }

    pub fn cancel_codex_review_request_in_path(
        db_path: &Path,
        request_id: &str,
    ) -> Result<Option<CodexReviewRequestRegistration>> {
        Ok(
            Self::cancel_codex_review_request_with_outcome_in_path(db_path, request_id, None)?
                .map(|(registration, _)| registration),
        )
    }

    pub fn cancel_codex_review_request_with_error_in_path(
        db_path: &Path,
        request_id: &str,
        last_error: &str,
    ) -> Result<Option<CodexReviewRequestRegistration>> {
        Ok(Self::cancel_codex_review_request_with_outcome_in_path(
            db_path,
            request_id,
            Some(last_error),
        )?
        .map(|(registration, _)| registration))
    }

    pub fn cancel_codex_review_request_with_outcome_in_path(
        db_path: &Path,
        request_id: &str,
        last_error: Option<&str>,
    ) -> Result<Option<(CodexReviewRequestRegistration, bool)>> {
        if !db_path.exists() {
            return Ok(None);
        }
        let conn = Connection::open(db_path)?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        let Some(existing) = get_codex_review_request_conn(&conn, request_id)? else {
            return Ok(None);
        };
        if !existing.is_active {
            return Ok(Some((existing, false)));
        }
        let changed = conn.execute(
            r#"
            UPDATE codex_review_request_registrations
            SET is_active = 0,
                state = 'cancelled',
                last_error = COALESCE(?2, last_error)
            WHERE id = ?1 AND is_active = 1
            "#,
            params![request_id, last_error],
        )?;
        let Some(updated) = get_codex_review_request_conn(&conn, request_id)? else {
            return Ok(None);
        };
        Ok(Some((updated, changed > 0)))
    }

    pub fn terminate_codex_review_request_in_path(
        db_path: &Path,
        request_id: &str,
        state: &str,
        terminated_at: &str,
        reason: &str,
    ) -> Result<Option<CodexReviewRequestRegistration>> {
        if !matches!(
            state,
            "expired" | "failed" | "notify_inactive" | "pr_closed"
        ) {
            anyhow::bail!("invalid Codex review request terminal state {state:?}");
        }
        if !db_path.exists() {
            return Ok(None);
        }
        let conn = Connection::open(db_path)?;
        let changed = conn.execute(
            r#"
            UPDATE codex_review_request_registrations
            SET is_active = 0,
                state = ?2,
                next_retry_at = NULL,
                last_polled_at = ?3,
                last_error = ?4
            WHERE id = ?1 AND is_active = 1
            "#,
            params![request_id, state, terminated_at, reason],
        )?;
        if changed == 0 {
            return get_codex_review_request_conn(&conn, request_id);
        }
        get_codex_review_request_conn(&conn, request_id)
    }

    /// Terminates an active request and queues `wake_text` for its notify
    /// session in one transaction. Returns `None` when the request was no
    /// longer active, in which case nothing is queued.
    pub fn terminate_codex_review_request_and_enqueue_in_path(
        db_path: &Path,
        request_id: &str,
        state: &str,
        terminated_at: &str,
        reason: &str,
        wake_text: &str,
    ) -> Result<Option<CodexReviewRequestRegistration>> {
        if !matches!(state, "expired" | "failed" | "no_reviewer") {
            anyhow::bail!("invalid notifying Codex review request terminal state {state:?}");
        }
        if !db_path.exists() {
            return Ok(None);
        }
        let conn = Connection::open(db_path)?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        init_schema(&conn)?;
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| {
            let changed = conn.execute(
                r#"
                UPDATE codex_review_request_registrations
                SET is_active = 0,
                    state = ?2,
                    next_retry_at = NULL,
                    last_polled_at = ?3,
                    last_error = ?4
                WHERE id = ?1 AND is_active = 1
                "#,
                params![request_id, state, terminated_at, reason],
            )?;
            if changed == 0 {
                return Ok(None);
            }
            let registration = get_codex_review_request_conn(&conn, request_id)?
                .ok_or_else(|| anyhow::anyhow!("terminated Codex review request disappeared"))?;
            enqueue_message_with_metadata_conn(
                &conn,
                &registration.notify_session_id,
                wake_text,
                "sequential",
                QueueMessageMetadata::default(),
            )?;
            Ok(Some(registration))
        })();
        match result {
            Ok(registration) => {
                conn.execute_batch("COMMIT")?;
                Ok(registration)
            }
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    pub fn create_codex_review_request_in_path(
        db_path: &Path,
        request: CreateCodexReviewRequest,
    ) -> Result<CodexReviewRequestRegistration> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "failed to create message queue db directory {}",
                    parent.display()
                )
            })?;
        }
        let conn = Connection::open(db_path)
            .with_context(|| format!("failed to open message queue db {}", db_path.display()))?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        init_codex_review_requests_schema(&conn)?;
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = create_codex_review_request_conn(&conn, request);
        match result {
            Ok(registration) => {
                conn.execute_batch("COMMIT")?;
                Ok(registration)
            }
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    pub fn active_codex_review_request_exists_from_path(
        db_path: &Path,
        repo: &str,
        pr_number: i64,
        notify_session_id: &str,
    ) -> Result<bool> {
        if !db_path.exists() {
            return Ok(false);
        }
        let conn = match Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
            Ok(conn) => conn,
            Err(_) => return Ok(false),
        };
        active_codex_review_request_exists_conn(&conn, repo, pr_number, notify_session_id)
    }

    pub fn active_codex_review_requests_for_pr_from_path(
        db_path: &Path,
        repo: &str,
        pr_number: i64,
    ) -> Result<Vec<CodexReviewRequestRegistration>> {
        Self::list_codex_review_requests_from_path(
            db_path,
            CodexReviewRequestFilters {
                repo: Some(repo.to_owned()),
                pr_number: Some(pr_number),
                include_inactive: false,
                ..CodexReviewRequestFilters::default()
            },
        )
    }

    pub fn mark_codex_review_request_pickup_in_path(
        db_path: &Path,
        request_id: &str,
        last_polled_at: &str,
    ) -> Result<Option<CodexReviewRequestRegistration>> {
        if !db_path.exists() {
            return Ok(None);
        }
        let conn = Connection::open(db_path)?;
        let changed = conn.execute(
            r#"
            UPDATE codex_review_request_registrations
            SET pickup_detected_at = COALESCE(pickup_detected_at, ?2),
                pickup_source = COALESCE(pickup_source, 'reaction'),
                next_retry_at = NULL,
                last_polled_at = ?2,
                last_error = NULL
            WHERE id = ?1 AND is_active = 1
            "#,
            params![request_id, last_polled_at],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        get_codex_review_request_conn(&conn, request_id)
    }

    pub fn mark_codex_review_request_poll_error_in_path(
        db_path: &Path,
        request_id: &str,
        last_polled_at: &str,
        last_error: &str,
        next_retry_at: Option<&str>,
    ) -> Result<Option<CodexReviewRequestRegistration>> {
        if !db_path.exists() {
            return Ok(None);
        }
        let conn = Connection::open(db_path)?;
        let changed = conn.execute(
            r#"
            UPDATE codex_review_request_registrations
            SET last_polled_at = ?2,
                last_error = ?3,
                next_retry_at = COALESCE(?4, next_retry_at)
            WHERE id = ?1 AND is_active = 1
            "#,
            params![request_id, last_polled_at, last_error, next_retry_at],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        get_codex_review_request_conn(&conn, request_id)
    }

    pub fn mark_codex_review_request_polled_in_path(
        db_path: &Path,
        request_id: &str,
        last_polled_at: &str,
    ) -> Result<Option<CodexReviewRequestRegistration>> {
        if !db_path.exists() {
            return Ok(None);
        }
        let conn = Connection::open(db_path)?;
        let changed = conn.execute(
            r#"
            UPDATE codex_review_request_registrations
            SET last_polled_at = ?2,
                last_error = NULL
            WHERE id = ?1 AND is_active = 1
            "#,
            params![request_id, last_polled_at],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        get_codex_review_request_conn(&conn, request_id)
    }

    pub fn backfill_codex_review_request_head_in_path(
        db_path: &Path,
        request_id: &str,
        requested_head_sha: &str,
        last_polled_at: &str,
    ) -> Result<Option<CodexReviewRequestRegistration>> {
        if !db_path.exists() {
            return Ok(None);
        }
        let conn = Connection::open(db_path)?;
        let changed = conn.execute(
            r#"
            UPDATE codex_review_request_registrations
            SET requested_head_sha = ?2,
                last_polled_at = ?3,
                last_error = NULL
            WHERE id = ?1
                AND is_active = 1
                AND requested_head_sha IS NULL
            "#,
            params![request_id, requested_head_sha, last_polled_at],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        get_codex_review_request_conn(&conn, request_id)
    }

    pub fn retry_codex_review_request_in_path(
        db_path: &Path,
        request_id: &str,
        retry: RetryCodexReviewRequest,
        last_polled_at: &str,
    ) -> Result<Option<CodexReviewRequestRegistration>> {
        if !db_path.exists() {
            return Ok(None);
        }
        let conn = Connection::open(db_path)?;
        let changed = conn.execute(
            r#"
            UPDATE codex_review_request_registrations
            SET attempt_count = attempt_count + 1,
                latest_request_comment_id = ?2,
                latest_request_comment_url = ?3,
                latest_request_posted_at = ?4,
                pickup_detected_at = NULL,
                pickup_source = NULL,
                next_retry_at = ?5,
                last_polled_at = ?6,
                last_error = NULL
            WHERE id = ?1 AND is_active = 1
            "#,
            params![
                request_id,
                retry.latest_request_comment_id,
                retry.latest_request_comment_url,
                retry.latest_request_posted_at,
                retry.next_retry_at,
                last_polled_at,
            ],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        get_codex_review_request_conn(&conn, request_id)
    }

    pub fn complete_codex_review_request_in_path(
        db_path: &Path,
        request_id: &str,
        completion: CompleteCodexReviewRequest,
    ) -> Result<Option<CodexReviewRequestRegistration>> {
        if !db_path.exists() {
            return Ok(None);
        }
        let conn = Connection::open(db_path)?;
        let review_comment_id = completion.review_comment_id.map(json_scalar_to_sql_value);
        let changed = conn.execute(
            r#"
            UPDATE codex_review_request_registrations
            SET review_landed_at = ?2,
                review_source = ?3,
                review_comment_id = ?4,
                review_url = ?5,
                state = 'completed',
                is_active = 0,
                last_polled_at = ?6,
                last_error = NULL
            WHERE id = ?1 AND is_active = 1
            "#,
            params![
                request_id,
                completion.review_landed_at,
                completion.review_source,
                review_comment_id,
                completion.review_url,
                completion.last_polled_at,
            ],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        get_codex_review_request_conn(&conn, request_id)
    }

    pub fn complete_codex_review_request_and_enqueue_in_path(
        db_path: &Path,
        request_id: &str,
        completion: CompleteCodexReviewRequest,
        wake_text: &str,
    ) -> Result<Option<CodexReviewRequestRegistration>> {
        if !db_path.exists() {
            return Ok(None);
        }
        let conn = Connection::open(db_path)?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        init_schema(&conn)?;
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| {
            let review_comment_id = completion.review_comment_id.map(json_scalar_to_sql_value);
            let changed = conn.execute(
                r#"
                UPDATE codex_review_request_registrations
                SET review_landed_at = ?2,
                    review_source = ?3,
                    review_comment_id = ?4,
                    review_url = ?5,
                    state = 'completed',
                    is_active = 0,
                    last_polled_at = ?6,
                    last_error = NULL
                WHERE id = ?1 AND is_active = 1
                "#,
                params![
                    request_id,
                    completion.review_landed_at,
                    completion.review_source,
                    review_comment_id,
                    completion.review_url,
                    completion.last_polled_at,
                ],
            )?;
            if changed == 0 {
                return Ok(None);
            }
            let registration = get_codex_review_request_conn(&conn, request_id)?
                .ok_or_else(|| anyhow::anyhow!("completed Codex review request disappeared"))?;
            enqueue_message_with_metadata_conn(
                &conn,
                &registration.notify_session_id,
                wake_text,
                "sequential",
                QueueMessageMetadata::default(),
            )?;
            Ok(Some(registration))
        })();
        match result {
            Ok(registration) => {
                conn.execute_batch("COMMIT")?;
                Ok(registration)
            }
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    pub fn supersede_codex_review_request_and_enqueue_in_path(
        db_path: &Path,
        request_id: &str,
        superseded_at: &str,
        reason: &str,
        wake_text: &str,
    ) -> Result<Option<CodexReviewRequestRegistration>> {
        if !db_path.exists() {
            return Ok(None);
        }
        let conn = Connection::open(db_path)?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        init_schema(&conn)?;
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| {
            let changed = conn.execute(
                r#"
                UPDATE codex_review_request_registrations
                SET state = 'superseded',
                    is_active = 0,
                    superseded_at = ?2,
                    next_retry_at = NULL,
                    last_polled_at = ?2,
                    last_error = ?3
                WHERE id = ?1 AND is_active = 1
                "#,
                params![request_id, superseded_at, reason],
            )?;
            if changed == 0 {
                return Ok(None);
            }
            let registration = get_codex_review_request_conn(&conn, request_id)?
                .ok_or_else(|| anyhow::anyhow!("superseded Codex review request disappeared"))?;
            enqueue_message_with_metadata_conn(
                &conn,
                &registration.notify_session_id,
                wake_text,
                "sequential",
                QueueMessageMetadata::default(),
            )?;
            Ok(Some(registration))
        })();
        match result {
            Ok(registration) => {
                conn.execute_batch("COMMIT")?;
                Ok(registration)
            }
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    pub fn list_queue_jobs_from_path(
        db_path: &Path,
        filters: QueueJobFilters,
    ) -> Result<Vec<QueueJobRecord>> {
        if !db_path.exists() {
            return Ok(Vec::new());
        }
        let conn = match Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
            Ok(conn) => conn,
            Err(_) => return Ok(Vec::new()),
        };
        list_queue_jobs_conn(&conn, filters)
    }

    pub fn get_queue_job_from_path(db_path: &Path, job_id: &str) -> Result<Option<QueueJobRecord>> {
        match Self::get_queue_job_strict_from_path(db_path, job_id) {
            Ok(job) => Ok(job),
            Err(_) => Ok(None),
        }
    }

    pub fn get_queue_job_strict_from_path(
        db_path: &Path,
        job_id: &str,
    ) -> Result<Option<QueueJobRecord>> {
        if !db_path.exists() {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("failed to open queue runner db {}", db_path.display()))?;
        get_queue_job_conn(&conn, job_id)
    }

    /// Resolve an exact durable ID first, then a unique exact friendly label.
    pub fn resolve_queue_job_from_path(
        db_path: &Path,
        identifier: &str,
    ) -> Result<Option<QueueJobRecord>> {
        if let Some(job) = Self::get_queue_job_strict_from_path(db_path, identifier)? {
            return Ok(Some(job));
        }
        let matches = Self::list_queue_jobs_from_path(
            db_path,
            QueueJobFilters {
                include_terminal: true,
                label: Some(identifier.to_owned()),
                ..Default::default()
            },
        )?;
        match matches.len() {
            0 => Ok(None),
            1 => Ok(matches.into_iter().next()),
            _ => bail!(
                "CONFLICT: queue label '{}' is ambiguous; use an ID: {}",
                identifier,
                matches
                    .iter()
                    .map(|j| j.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    /// Creates an application-owned job atomically. Owner callbacks replace
    /// agent wakes; the owner reconciles persisted terminal jobs after restart.
    pub fn create_owned_queue_job(
        state_dir: &Path,
        request: CreateQueueJob,
        owner: &str,
    ) -> Result<QueueJobRecord> {
        std::fs::create_dir_all(state_dir)?;
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db"))?;
        init_queue_jobs_schema(&conn)?;
        let mut request = request;
        request.notify_session_id.clear();
        create_queue_job_conn_with_artifacts(&conn, state_dir, request, 0, None, None, Some(owner))
    }

    pub fn owned_queue_job(state_dir: &Path, owner: &str) -> Result<Option<QueueJobRecord>> {
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db"))?;
        init_queue_jobs_schema(&conn)?;
        let id: Option<String> = conn
            .query_row(
                "SELECT id FROM queue_jobs WHERE owner=?1 ORDER BY queued_at DESC LIMIT 1",
                [owner],
                |r| r.get(0),
            )
            .optional()?;
        id.map(|id| get_queue_job_conn(&conn, &id))
            .transpose()
            .map(Option::flatten)
    }

    /// The owner tag a job was created with (`create_owned_queue_job`).
    pub fn queue_job_owner_from_path(db_path: &Path, job_id: &str) -> Result<Option<String>> {
        let conn = open_queue_jobs_connection(db_path)?;
        init_queue_jobs_schema(&conn)?;
        Ok(conn
            .query_row("SELECT owner FROM queue_jobs WHERE id=?1", [job_id], |r| {
                r.get(0)
            })
            .optional()?
            .flatten())
    }

    pub fn create_queue_job_in_state_dir(
        state_dir: &Path,
        request: CreateQueueJob,
    ) -> Result<QueueJobRecord> {
        Self::create_queue_job_in_state_dir_with_max_wait(
            state_dir,
            request,
            DEFAULT_QUEUE_MAX_WAIT_SECONDS,
        )
    }

    pub fn create_queue_job_in_state_dir_with_max_wait(
        state_dir: &Path,
        request: CreateQueueJob,
        max_wait_seconds: i64,
    ) -> Result<QueueJobRecord> {
        Self::create_queue_job_in_state_dir_with_options(state_dir, request, max_wait_seconds, None)
    }

    /// `stop_grace_seconds` is the job's own SIGTERM-to-SIGKILL wait when sm
    /// stops it; `None` uses `queue_runner.cancel_grace_seconds` (sm#2146).
    pub fn create_queue_job_in_state_dir_with_options(
        state_dir: &Path,
        request: CreateQueueJob,
        max_wait_seconds: i64,
        stop_grace_seconds: Option<i64>,
    ) -> Result<QueueJobRecord> {
        Self::create_queue_job_with_artifacts(
            state_dir,
            request,
            max_wait_seconds,
            stop_grace_seconds,
            None,
        )
    }

    pub fn create_queue_job_with_artifacts(
        state_dir: &Path,
        request: CreateQueueJob,
        max_wait_seconds: i64,
        stop_grace_seconds: Option<i64>,
        artifacts: Option<(
            &crate::managed_artifacts::ManagedArtifacts,
            &crate::managed_artifacts::submission::PreparedSubmission,
        )>,
    ) -> Result<QueueJobRecord> {
        std::fs::create_dir_all(state_dir).with_context(|| {
            format!(
                "failed to create queue runner state dir {}",
                state_dir.display()
            )
        })?;
        std::fs::create_dir_all(state_dir.join("logs")).with_context(|| {
            format!(
                "failed to create queue runner log dir {}",
                state_dir.join("logs").display()
            )
        })?;
        let db_path = state_dir.join("queue_runner.db");
        let conn = Connection::open(&db_path)
            .with_context(|| format!("failed to open queue runner db {}", db_path.display()))?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        init_queue_jobs_schema(&conn)?;
        create_queue_job_conn_with_artifacts(
            &conn,
            state_dir,
            request,
            max_wait_seconds,
            stop_grace_seconds,
            artifacts,
            None,
        )
    }

    pub fn start_queue_job_in_state_dir(
        state_dir: &Path,
        message_queue_db_path: &Path,
        job_id: &str,
        cancel_grace_seconds: u64,
    ) -> Result<Option<QueueJobRecord>> {
        let _admission_guard = admission_guard();
        Self::start_queue_job_in_state_dir_with_policy(
            state_dir,
            message_queue_db_path,
            job_id,
            cancel_grace_seconds,
            QueueAdmissionPolicy::default(),
        )
    }

    fn start_queue_job_in_state_dir_with_policy(
        state_dir: &Path,
        message_queue_db_path: &Path,
        job_id: &str,
        cancel_grace_seconds: u64,
        admission_policy: QueueAdmissionPolicy,
    ) -> Result<Option<QueueJobRecord>> {
        let db_path = state_dir.join("queue_runner.db");
        let conn = open_queue_jobs_connection(&db_path)?;
        init_queue_jobs_schema(&conn)?;
        let Some(job) = get_queue_job_runtime_conn(&conn, job_id)? else {
            return Ok(None);
        };
        if job.state != "pending" {
            return get_queue_job_conn(&conn, job_id);
        }
        if local_wall_waits_for_restoration(&job, state_dir) {
            mark_pending_queue_jobs_holding_conn(&conn, Some(job_id), "local_wall")?;
            schedule_queue_admission_retry(
                state_dir.to_path_buf(),
                message_queue_db_path.to_path_buf(),
                cancel_grace_seconds,
                admission_policy,
                5,
            );
            return get_queue_job_conn(&conn, job_id);
        }
        // Includes owner-forced starts: a perf run never shares the model.
        if job.job_type == "perf" && crate::local_model::hold_perf(state_dir, &job.label)? {
            mark_pending_queue_jobs_holding_conn(&conn, Some(job_id), "local_model")?;
            schedule_queue_admission_retry(
                state_dir.to_path_buf(),
                message_queue_db_path.to_path_buf(),
                cancel_grace_seconds,
                admission_policy,
                admission_policy.resource_retry_interval_seconds,
            );
            return get_queue_job_conn(&conn, job_id);
        }
        // An artifact store that cannot be read or written holds this job
        // with that reason rather than failing the whole pass (sm#2378).
        let artifact_hold = match crate::managed_artifacts::queue::admit(&conn, job_id) {
            Ok(reason) => reason,
            Err(error) => {
                eprintln!("artifact admission deferred for {job_id}: {error:#}");
                let ids = BTreeSet::from([job_id.to_owned()]);
                hold_for_scheduler_error_conn(&conn, &ids, ARTIFACT_STORE_HOLD, &error)?;
                Some(ARTIFACT_STORE_HOLD.to_owned())
            }
        };
        if let Some(reason) = artifact_hold {
            mark_pending_queue_jobs_holding_conn(&conn, Some(job_id), &reason)?;
            schedule_queue_admission_retry(
                state_dir.to_path_buf(),
                message_queue_db_path.to_path_buf(),
                cancel_grace_seconds,
                admission_policy,
                ARTIFACT_STORE_RETRY_SECONDS,
            );
            return get_queue_job_conn(&conn, job_id);
        }
        let process_ceiling = queue_job_process_ceiling(admission_policy.process_reserve);
        let child = match spawn_queue_job_process(&job, process_ceiling, state_dir) {
            Ok(child) => child,
            Err(error) => {
                finish_queue_job_conn(&conn, &job, "failed", None, Some(message_queue_db_path))?;
                return Err(error);
            }
        };
        let pid = i64::from(child.id());
        let process_limit =
            (admission_policy.job_process_limit > 0).then_some(admission_policy.job_process_limit);
        conn.execute(
            r#"
            UPDATE queue_jobs
            SET state = 'running',
                holding_reason = NULL,
                termination_detail_json = CASE
                    WHEN json_extract(termination_detail_json, '$.cause') IN (?5, ?6) THEN NULL
                    ELSE termination_detail_json
                END,
                started_at = ?2,
                pid = ?3,
                process_group_id = ?3,
                process_limit = ?4
            WHERE id = ?1 AND state = 'pending'
            "#,
            params![
                job_id,
                now_rfc3339(),
                pid,
                process_limit,
                ARTIFACT_STORE_HOLD,
                SCHEDULER_ERROR_HOLD
            ],
        )?;
        // Read the record before the monitor starts: a job that exits at
        // once could otherwise be finished by the monitor first, and the
        // caller would count a started job as not started (sm#1597).
        let started = get_queue_job_conn(&conn, job_id);
        let monitor_state_dir = state_dir.to_path_buf();
        let monitor_message_queue_db_path = message_queue_db_path.to_path_buf();
        let monitor_job_id = job_id.to_owned();
        let timeout_seconds = job.timeout_seconds;
        let memory_bytes = job.memory_bytes;
        let monitor_shutdown = queue_shutdown();
        thread::spawn(move || {
            monitor_queue_job_completion(
                monitor_state_dir,
                monitor_message_queue_db_path,
                monitor_job_id,
                child,
                timeout_seconds,
                memory_bytes,
                process_limit,
                cancel_grace_seconds,
                admission_policy,
                monitor_shutdown,
            );
        });
        started
    }

    /// Starts a pending job now, past every admission rule, for the owner's
    /// Start now (sm#1627). The run is marked owner-forced: host memory
    /// pressure stops it first and puts it back in line. Returns the job and
    /// whether this call started it; a job that is no longer pending is
    /// returned as it stands with `false`.
    pub fn force_start_queue_job_in_state_dir(
        state_dir: &Path,
        message_queue_db_path: &Path,
        job_id: &str,
        cancel_grace_seconds: u64,
        admission_policy: QueueAdmissionPolicy,
    ) -> Result<Option<(QueueJobRecord, bool)>> {
        // Admission starts jobs under this lock; holding it keeps one run.
        let _admission_guard = QUEUE_ADMISSION_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db"))?;
        init_queue_jobs_schema(&conn)?;
        let marked = conn.execute(
            "UPDATE queue_jobs SET owner_forced_at = ?2, holding_reason = NULL WHERE id = ?1 AND state = 'pending'",
            params![job_id, now_rfc3339()],
        )?;
        if marked == 0 {
            return Ok(get_queue_job_conn(&conn, job_id)?.map(|job| (job, false)));
        }
        Ok(Self::start_queue_job_in_state_dir_with_policy(
            state_dir,
            message_queue_db_path,
            job_id,
            cancel_grace_seconds,
            admission_policy,
        )?
        .map(|job| {
            let started = job.state == "running";
            (job, started)
        }))
    }

    pub fn admit_queue_jobs_in_state_dir(
        state_dir: &Path,
        message_queue_db_path: &Path,
        cancel_grace_seconds: u64,
    ) -> Result<()> {
        Self::admit_queue_jobs_in_state_dir_with_policy(
            state_dir,
            message_queue_db_path,
            cancel_grace_seconds,
            QueueAdmissionPolicy::default(),
            false,
        )
    }

    pub fn admit_queue_jobs_in_state_dir_continuing_after_failed_start(
        state_dir: &Path,
        message_queue_db_path: &Path,
        cancel_grace_seconds: u64,
    ) -> Result<()> {
        Self::admit_queue_jobs_in_state_dir_continuing_after_failed_start_with_policy(
            state_dir,
            message_queue_db_path,
            cancel_grace_seconds,
            QueueAdmissionPolicy::default(),
        )
    }

    pub fn admit_queue_jobs_in_state_dir_continuing_after_failed_start_with_policy(
        state_dir: &Path,
        message_queue_db_path: &Path,
        cancel_grace_seconds: u64,
        admission_policy: QueueAdmissionPolicy,
    ) -> Result<()> {
        Self::admit_queue_jobs_in_state_dir_with_policy(
            state_dir,
            message_queue_db_path,
            cancel_grace_seconds,
            admission_policy,
            true,
        )
    }

    fn admit_queue_jobs_in_state_dir_with_policy(
        state_dir: &Path,
        message_queue_db_path: &Path,
        cancel_grace_seconds: u64,
        admission_policy: QueueAdmissionPolicy,
        continue_after_failed_start: bool,
    ) -> Result<()> {
        let result = (|| -> Result<()> {
            let db_path = state_dir.join("queue_runner.db");
            let conn = open_queue_jobs_connection(&db_path)?;
            init_queue_jobs_schema(&conn)?;
            admit_pending_queue_jobs_conn(
                &conn,
                state_dir,
                message_queue_db_path,
                cancel_grace_seconds,
                admission_policy,
                continue_after_failed_start,
            )?;
            Ok(())
        })();
        if let Err(error) = &result {
            hold_unexplained_pending_jobs_for_scheduler_error(state_dir, error);
            schedule_queue_admission_retry(
                state_dir.to_path_buf(),
                message_queue_db_path.to_path_buf(),
                cancel_grace_seconds,
                admission_policy,
                30,
            );
        }
        result
    }

    pub fn cancel_queue_job_in_state_dir(
        state_dir: &Path,
        message_queue_db_path: &Path,
        job_id: &str,
        cancel_grace_seconds: u64,
        admission_policy: QueueAdmissionPolicy,
        admit_after_cancel: bool,
    ) -> Result<Option<QueueJobRecord>> {
        Self::cancel_queue_job_with_detail_in_state_dir(
            state_dir,
            message_queue_db_path,
            job_id,
            cancel_grace_seconds,
            admission_policy,
            admit_after_cancel,
            None,
        )
    }

    /// Cancel, first recording who cancelled and why so the completion
    /// notice can say so (sm#1609). `detail` is
    /// `{"kind": "cancel", "cancelled_by"?, "note"?}`.
    pub fn cancel_queue_job_with_detail_in_state_dir(
        state_dir: &Path,
        message_queue_db_path: &Path,
        job_id: &str,
        cancel_grace_seconds: u64,
        admission_policy: QueueAdmissionPolicy,
        admit_after_cancel: bool,
        detail: Option<&JsonValue>,
    ) -> Result<Option<QueueJobRecord>> {
        Self::cancel_queue_job_waiting_in_state_dir(
            state_dir,
            message_queue_db_path,
            job_id,
            cancel_grace_seconds,
            admission_policy,
            admit_after_cancel,
            detail,
            None,
        )
    }

    /// Cancel, waiting at most `wait_limit` for a running job to end. A job
    /// still inside its stop grace then comes back `running` with
    /// `holding_reason = "cancelling"`; its watcher sends SIGKILL at the
    /// deadline and the completion notice follows (sm#2146).
    #[allow(clippy::too_many_arguments)] // the cancel inputs plus the caller's wait limit
    pub fn cancel_queue_job_waiting_in_state_dir(
        state_dir: &Path,
        message_queue_db_path: &Path,
        job_id: &str,
        cancel_grace_seconds: u64,
        admission_policy: QueueAdmissionPolicy,
        admit_after_cancel: bool,
        detail: Option<&JsonValue>,
        wait_limit: Option<StdDuration>,
    ) -> Result<Option<QueueJobRecord>> {
        let db_path = state_dir.join("queue_runner.db");
        let conn = open_queue_jobs_connection(&db_path)?;
        init_queue_jobs_schema(&conn)?;
        let raw_detail = detail.map(JsonValue::to_string);
        // Under the admission lock, so admission cannot start a pending job
        // between reading its state and cancelling it (which would leave its
        // process running unmanaged). The lock is released before re-admitting
        // (admission takes it again) and before any grace wait.
        let running_job = {
            let _admission_guard = QUEUE_ADMISSION_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(mut job) = get_queue_job_runtime_conn(&conn, job_id)? else {
                return Ok(None);
            };
            if is_terminal_queue_state(&job.state) {
                return get_queue_job_conn(&conn, job_id);
            }
            if raw_detail.is_some() {
                job.termination_detail_json = raw_detail.clone();
            }
            if job.state == "running" {
                // Detail and the cancelling mark in one statement.
                let changed = conn.execute(
                    "UPDATE queue_jobs
                     SET termination_detail_json = COALESCE(?2, termination_detail_json),
                         holding_reason = 'cancelling'
                     WHERE id = ?1 AND state = 'running'",
                    params![job_id, raw_detail],
                )?;
                (changed > 0).then_some(job)
            } else {
                // Detail and the cancelled state commit together.
                let tx = conn.unchecked_transaction()?;
                tx.execute(
                    "UPDATE queue_jobs
                     SET termination_detail_json = COALESCE(?2, termination_detail_json)
                     WHERE id = ?1 AND state = ?3",
                    params![job_id, raw_detail, job.state],
                )?;
                let exit_code = read_exit_code(job.exit_code_path.as_deref());
                finish_queue_job_conn(
                    &tx,
                    &job,
                    "cancelled",
                    exit_code,
                    Some(message_queue_db_path),
                )?;
                tx.commit()?;
                let cancelled = get_queue_job_runtime_conn(&conn, job_id)?
                    .context("cancelled queue job disappeared")?;
                let notify_result = record_queue_job_completion_notification_conn(
                    &conn,
                    &cancelled,
                    &cancelled.state,
                    cancelled.exit_code,
                    cancelled
                        .finished_at
                        .as_deref()
                        .context("cancelled job finish time")?,
                    Some(message_queue_db_path),
                    None,
                );
                notify_queue_job_terminal();
                notify_result?;
                None
            }
        };
        if let Some(running_job) = running_job {
            if !stop_queue_job_and_wait_conn(
                &conn,
                &running_job,
                cancel_grace_seconds,
                None,
                wait_limit,
            )? {
                return get_queue_job_conn(&conn, job_id);
            }
            // Re-read: the notice names the signal that ended the job.
            let running_job = get_queue_job_runtime_conn(&conn, job_id)?.unwrap_or(running_job);
            let exit_code = read_exit_code(running_job.exit_code_path.as_deref());
            finish_queue_job_conn(
                &conn,
                &running_job,
                "cancelled",
                exit_code,
                Some(message_queue_db_path),
            )?;
        }
        Self::after_cancel(
            &conn,
            state_dir,
            message_queue_db_path,
            job_id,
            cancel_grace_seconds,
            admission_policy,
            admit_after_cancel,
        )
    }

    fn after_cancel(
        conn: &Connection,
        state_dir: &Path,
        message_queue_db_path: &Path,
        job_id: &str,
        cancel_grace_seconds: u64,
        admission_policy: QueueAdmissionPolicy,
        admit_after_cancel: bool,
    ) -> Result<Option<QueueJobRecord>> {
        if admit_after_cancel {
            let _ = admit_pending_queue_jobs_conn(
                conn,
                state_dir,
                message_queue_db_path,
                cancel_grace_seconds,
                admission_policy,
                true,
            );
        }
        get_queue_job_conn(conn, job_id)
    }

    pub fn recover_queue_jobs_in_state_dir(
        state_dir: &Path,
        message_queue_db_path: &Path,
        cancel_grace_seconds: u64,
    ) -> Result<QueueRecoverySummary> {
        Self::recover_queue_jobs_in_state_dir_with_policy(
            state_dir,
            message_queue_db_path,
            cancel_grace_seconds,
            QueueAdmissionPolicy::default(),
        )
    }

    pub fn recover_queue_jobs_in_state_dir_with_policy(
        state_dir: &Path,
        message_queue_db_path: &Path,
        cancel_grace_seconds: u64,
        admission_policy: QueueAdmissionPolicy,
    ) -> Result<QueueRecoverySummary> {
        Self::recover_queue_jobs_in_state_dir_after_boot(
            state_dir,
            message_queue_db_path,
            cancel_grace_seconds,
            admission_policy,
            None,
        )
    }

    /// Startup recovery. A job running since before `boot_time` died with the
    /// host, so it finishes as `host_restart` without a liveness probe: its
    /// pid may already belong to an unrelated process (sm#2054).
    pub fn recover_queue_jobs_in_state_dir_after_boot(
        state_dir: &Path,
        message_queue_db_path: &Path,
        cancel_grace_seconds: u64,
        admission_policy: QueueAdmissionPolicy,
        boot_time: Option<OffsetDateTime>,
    ) -> Result<QueueRecoverySummary> {
        let db_path = state_dir.join("queue_runner.db");
        if !db_path.exists() {
            return Ok(QueueRecoverySummary::default());
        }
        let conn = open_queue_jobs_connection(&db_path)?;
        init_queue_jobs_schema(&conn)?;
        let mut summary = QueueRecoverySummary {
            revived_failed: revive_live_unreceipted_failed_queue_jobs_conn(
                &conn,
                message_queue_db_path,
            )?,
            ..QueueRecoverySummary::default()
        };
        let mut statement = conn.prepare(
            r#"
            SELECT id
            FROM queue_jobs
            WHERE state = 'running'
            ORDER BY queued_at, id
            "#,
        )?;
        let job_ids = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(statement);

        for job_id in job_ids {
            let Some(job) = get_queue_job_runtime_conn(&conn, &job_id)? else {
                continue;
            };
            if job.state.as_str() == "running" && job.job_type == shell::SHELL_JOB_TYPE {
                // No wrapper or exit receipt: the agent memory guard tracks
                // it by process group from its first pass (sm#2412).
                let started_before_boot = boot_time
                    .zip(job.started_at.as_deref().and_then(parse_queue_datetime))
                    .is_some_and(|(boot, started)| started < boot);
                shell::recover_conn(
                    &conn,
                    &job,
                    message_queue_db_path,
                    started_before_boot,
                    cancel_grace_seconds,
                )?;
                continue;
            }
            if job.state.as_str() == "running" {
                summary.recovered_running += 1;
                match recover_running_queue_job_conn(
                    &conn,
                    state_dir,
                    message_queue_db_path,
                    &job,
                    cancel_grace_seconds,
                    admission_policy,
                    boot_time,
                )? {
                    RecoveredQueueJobAction::Polling => summary.polling_running += 1,
                    RecoveredQueueJobAction::Finished("host_restart") => {
                        summary.finished_host_restart += 1
                    }
                    RecoveredQueueJobAction::Finished("succeeded") => {
                        summary.finished_succeeded += 1
                    }
                    RecoveredQueueJobAction::Finished("failed") => summary.finished_failed += 1,
                    RecoveredQueueJobAction::Finished("timed_out") => {
                        summary.finished_timed_out += 1
                    }
                    RecoveredQueueJobAction::Finished("cancelled") => {
                        summary.finished_cancelled += 1
                    }
                    RecoveredQueueJobAction::Finished("displaced") => {
                        summary.finished_displaced += 1
                    }
                    RecoveredQueueJobAction::Finished(_) => {}
                }
            }
        }
        let admission = admit_pending_queue_jobs_conn(
            &conn,
            state_dir,
            message_queue_db_path,
            cancel_grace_seconds,
            admission_policy,
            true,
        )?;
        summary.started_pending += admission.started;
        summary.requeued_pending += admission.requeued;
        summary.held_pending += admission.held;
        summary.finished_failed += admission.failed_start;
        summary.retried_completion_notifications += retry_unnotified_queue_job_completions_conn(
            &conn,
            message_queue_db_path,
            Some(admission_policy),
        )?;
        Ok(summary)
    }

    pub fn retry_unnotified_queue_job_completions_in_state_dir(
        state_dir: &Path,
        message_queue_db_path: &Path,
    ) -> Result<usize> {
        Self::retry_unnotified_queue_job_completions_in_state_dir_with_policy(
            state_dir,
            message_queue_db_path,
            QueueAdmissionPolicy::default(),
        )
    }

    pub fn retry_unnotified_queue_job_completions_in_state_dir_with_policy(
        state_dir: &Path,
        message_queue_db_path: &Path,
        admission_policy: QueueAdmissionPolicy,
    ) -> Result<usize> {
        let db_path = state_dir.join("queue_runner.db");
        if !db_path.exists() {
            return Ok(0);
        }
        let conn = open_queue_jobs_connection(&db_path)?;
        init_queue_jobs_schema(&conn)?;
        retry_deferred_artifact_completions_conn(&conn, message_queue_db_path);
        retry_unnotified_queue_job_completions_conn(
            &conn,
            message_queue_db_path,
            Some(admission_policy),
        )
    }

    pub fn ensure_schema(&self) -> Result<()> {
        self.with_connection(|_| Ok(()))
    }

    pub fn schedule_reminder(
        &self,
        target_session_id: &str,
        delay_seconds: u64,
        message: &str,
        recurring_interval_seconds: Option<u64>,
    ) -> Result<ScheduledReminder> {
        let target_session_id = target_session_id.trim();
        if target_session_id.is_empty() {
            anyhow::bail!("target_session_id must not be empty");
        }
        if delay_seconds == 0 {
            anyhow::bail!("delay_seconds must be greater than zero");
        }
        if recurring_interval_seconds == Some(0) {
            anyhow::bail!("recurring_interval_seconds must be greater than zero");
        }
        let message = if message.trim().is_empty() {
            "Reminder"
        } else {
            message.trim()
        };
        let delay_seconds = u64_to_i64(delay_seconds)?;
        let recurring_interval_seconds = recurring_interval_seconds.map(u64_to_i64).transpose()?;
        let now_utc = OffsetDateTime::now_utc();
        let fire_at_local = local_now_naive(now_utc)
            .context("could not determine the local UTC offset for reminder persistence")?
            .checked_add(Duration::seconds(delay_seconds))
            .context("reminder delay is outside the supported timestamp range")?;
        if let Some(interval) = recurring_interval_seconds {
            fire_at_local
                .checked_add(Duration::seconds(interval))
                .context("recurring reminder interval is outside the supported timestamp range")?;
        }
        let fire_at = python_compatible_reminder_timestamp(fire_at_local)?;
        let id = generate_scheduled_reminder_id();
        self.with_connection(|conn| {
            conn.execute(
                r#"
                INSERT INTO scheduled_reminders
                    (id, target_session_id, message, fire_at, task_type, fired,
                     recurring_interval_seconds, is_active)
                VALUES (?1, ?2, ?3, ?4, 'reminder', 0, ?5, 1)
                "#,
                params![
                    id,
                    target_session_id,
                    message,
                    fire_at,
                    recurring_interval_seconds
                ],
            )?;
            scheduled_reminder_conn(conn, &id)?
                .ok_or_else(|| anyhow::anyhow!("scheduled reminder {id} was not persisted"))
        })
    }

    pub fn get_scheduled_reminder(&self, reminder_id: &str) -> Result<Option<ScheduledReminder>> {
        self.with_connection(|conn| scheduled_reminder_conn(conn, reminder_id))
    }

    pub fn cancel_scheduled_reminder(
        &self,
        reminder_id: &str,
    ) -> Result<Option<ScheduledReminder>> {
        self.with_connection(|conn| {
            let Some(reminder) = scheduled_reminder_conn(conn, reminder_id)? else {
                return Ok(None);
            };
            conn.execute(
                "UPDATE scheduled_reminders SET is_active = 0 WHERE id = ?1",
                params![reminder_id],
            )?;
            Ok(Some(reminder))
        })
    }

    pub fn due_scheduled_reminders(
        &self,
        now_utc: OffsetDateTime,
    ) -> Result<Vec<ScheduledReminder>> {
        if !self.db_path.exists() {
            return Ok(Vec::new());
        }
        let conn = Connection::open_with_flags(&self.db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        let mut statement = conn.prepare(
            r#"
            SELECT id, target_session_id, message, fire_at,
                   recurring_interval_seconds, fired, is_active
            FROM scheduled_reminders
            WHERE is_active = 1
              AND (fired = 0 OR recurring_interval_seconds IS NOT NULL)
            ORDER BY fire_at, id
            "#,
        )?;
        let reminders = statement
            .query_map([], scheduled_reminder_from_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(reminders
            .into_iter()
            .filter(|reminder| scheduled_reminder_is_due(&reminder.fire_at, now_utc))
            .collect())
    }

    /// Sessions with a scheduled reminder still to fire (sm#2625).
    pub fn scheduled_reminder_targets(&self) -> Result<BTreeSet<String>> {
        if !self.db_path.exists() {
            return Ok(Default::default());
        }
        let conn = Connection::open_with_flags(&self.db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        let mut statement = conn.prepare(
            "SELECT DISTINCT target_session_id FROM scheduled_reminders
             WHERE is_active = 1 AND (fired = 0 OR recurring_interval_seconds IS NOT NULL)",
        )?;
        let targets = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(targets)
    }

    pub fn deactivate_scheduled_reminder(&self, reminder_id: &str) -> Result<bool> {
        self.with_connection(|conn| {
            Ok(conn.execute(
                "UPDATE scheduled_reminders SET is_active = 0 WHERE id = ?1 AND is_active = 1",
                params![reminder_id],
            )? > 0)
        })
    }

    pub fn claim_due_scheduled_reminder(
        &self,
        reminder_id: &str,
        now_utc: OffsetDateTime,
    ) -> Result<Option<ScheduledReminderDelivery>> {
        self.with_connection(|conn| {
            conn.execute_batch("BEGIN IMMEDIATE")?;
            let result = (|| -> Result<Option<ScheduledReminderDelivery>> {
                let Some(reminder) = scheduled_reminder_conn(conn, reminder_id)? else {
                    return Ok(None);
                };
                if !reminder.is_active
                    || reminder.fired && reminder.recurring_interval_seconds.is_none()
                    || !scheduled_reminder_is_due(&reminder.fire_at, now_utc)
                {
                    return Ok(None);
                }

                let text = scheduled_reminder_message(&reminder);
                let queue_message_id = enqueue_message_with_metadata_conn(
                    conn,
                    &reminder.target_session_id,
                    &text,
                    "urgent",
                    QueueMessageMetadata {
                        message_category: Some("scheduled_reminder".to_owned()),
                        ..QueueMessageMetadata::default()
                    },
                )?;
                let changed = if let Some(interval) = reminder.recurring_interval_seconds {
                    let next_fire_at_local = local_now_naive(now_utc)
                        .context(
                            "could not determine the local UTC offset for reminder persistence",
                        )?
                        .checked_add(Duration::seconds(interval))
                        .context("recurring reminder interval exceeds the timestamp range")?;
                    let next_fire_at = python_compatible_reminder_timestamp(next_fire_at_local)?;
                    conn.execute(
                        r#"
                        UPDATE scheduled_reminders
                        SET fire_at = ?2, fired = 0, is_active = 1
                        WHERE id = ?1 AND is_active = 1
                        "#,
                        params![reminder.id, next_fire_at],
                    )?
                } else {
                    conn.execute(
                        r#"
                        UPDATE scheduled_reminders
                        SET fired = 1, is_active = 0
                        WHERE id = ?1 AND is_active = 1
                        "#,
                        params![reminder.id],
                    )?
                };
                if changed != 1 {
                    anyhow::bail!(
                        "scheduled reminder {} changed while being claimed",
                        reminder.id
                    );
                }
                Ok(Some(ScheduledReminderDelivery {
                    reminder,
                    queue_message_id,
                }))
            })();
            match result {
                Ok(value) => {
                    conn.execute_batch("COMMIT")?;
                    Ok(value)
                }
                Err(error) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    Err(error)
                }
            }
        })
    }

    pub fn enqueue_message(
        &self,
        target_session_id: &str,
        text: &str,
        delivery_mode: &str,
        message_category: Option<&str>,
    ) -> Result<String> {
        self.enqueue_message_with_metadata(
            target_session_id,
            text,
            delivery_mode,
            QueueMessageMetadata {
                message_category: message_category.map(ToOwned::to_owned),
                ..QueueMessageMetadata::default()
            },
        )
    }

    pub fn enqueue_message_with_metadata(
        &self,
        target_session_id: &str,
        text: &str,
        delivery_mode: &str,
        metadata: QueueMessageMetadata,
    ) -> Result<String> {
        self.with_connection(|conn| {
            enqueue_message_with_metadata_conn(
                conn,
                target_session_id,
                text,
                delivery_mode,
                metadata,
            )
        })
    }

    pub fn enqueue_message_once_with_metadata(
        &self,
        id: &str,
        target_session_id: &str,
        text: &str,
        delivery_mode: &str,
        metadata: QueueMessageMetadata,
    ) -> Result<()> {
        self.with_connection(|conn| {
            let message_category = metadata.message_category.clone();
            let inserted = enqueue_message_with_id_and_metadata_conn(
                conn,
                id,
                target_session_id,
                text,
                delivery_mode,
                metadata,
            )?;
            if inserted {
                return Ok(());
            }
            let existing_matches = conn.query_row(
                r#"
                SELECT COUNT(*)
                FROM message_queue
                WHERE id = ?1
                  AND target_session_id = ?2
                  AND text = ?3
                  AND delivery_mode = ?4
                  AND message_category IS ?5
                "#,
                params![id, target_session_id, text, delivery_mode, message_category,],
                |row| row.get::<_, i64>(0),
            )? > 0;
            if !existing_matches {
                anyhow::bail!("queue message id {id} already exists with different content");
            }
            Ok(())
        })
    }

    pub fn active_parent_wake_parent(&self, child_session_id: &str) -> Result<Option<String>> {
        self.with_connection(|conn| {
            conn.query_row(
                r#"
                SELECT parent_session_id
                FROM parent_wake_registrations
                WHERE child_session_id = ?1 AND is_active = 1
                LIMIT 1
                "#,
                params![child_session_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
        })
    }

    pub fn snapshot_parent_routing(
        &self,
        child_session_id: &str,
        expected_parent_session_id: &str,
    ) -> Result<ParentRoutingSnapshot> {
        self.with_connection(|conn| {
            snapshot_parent_routing_conn(conn, child_session_id, expected_parent_session_id)
        })
    }

    pub fn quiesce_parent_routing(&self, snapshot: &ParentRoutingSnapshot) -> Result<()> {
        self.with_connection(|conn| {
            with_immediate_transaction(conn, |conn| {
                for wake in &snapshot.wake_rows {
                    let current = parent_routing_wake_row_conn(conn, &wake.id)?
                        .with_context(|| format!("parent wake {} disappeared", wake.id))?;
                    if current.child_session_id != wake.child_session_id
                        || current.parent_session_id != wake.parent_session_id
                        || current.period_seconds != wake.period_seconds
                        || (current.is_active != wake.is_active && current.is_active)
                    {
                        anyhow::bail!("parent wake {} changed after planning", wake.id);
                    }
                    conn.execute(
                        "UPDATE parent_wake_registrations SET is_active = 0 WHERE id = ?1",
                        params![wake.id],
                    )?;
                }
                for message in &snapshot.message_rows {
                    let (current_child, current_parent, delivered) =
                        parent_routing_message_state_conn(conn, &message.id)?.with_context(|| {
                            format!("queue message {} disappeared", message.id)
                        })?;
                    if current_child != message.child_session_id
                        || (current_parent.as_deref()
                            != Some(message.parent_session_id.as_str())
                            && current_parent.is_some())
                    {
                        anyhow::bail!("queue message {} changed after planning", message.id);
                    }
                    if delivered {
                        anyhow::bail!("queue message {} delivered before quiesce", message.id);
                    }
                    conn.execute(
                        "UPDATE message_queue SET parent_session_id = NULL WHERE id = ?1 AND delivered_at IS NULL",
                        params![message.id],
                    )?;
                }
                Ok(())
            })
        })
    }

    pub fn retarget_parent_routing(
        &self,
        snapshot: &ParentRoutingSnapshot,
        new_parent_session_id: Option<&str>,
    ) -> Result<ParentRoutingRetargetResult> {
        self.with_connection(|conn| {
            with_immediate_transaction(conn, |conn| {
                let mut result = ParentRoutingRetargetResult::default();
                for wake in &snapshot.wake_rows {
                    let current = parent_routing_wake_row_conn(conn, &wake.id)?
                        .with_context(|| format!("parent wake {} disappeared", wake.id))?;
                    let valid = current.child_session_id == wake.child_session_id
                        && current.period_seconds == wake.period_seconds
                        && ((current.parent_session_id == wake.parent_session_id
                            && (current.is_active == wake.is_active || !current.is_active))
                            || new_parent_session_id.is_some_and(|new_parent| {
                                current.parent_session_id == new_parent
                                    && current.is_active == wake.is_active
                            }));
                    if !valid {
                        anyhow::bail!("parent wake {} changed after planning", wake.id);
                    }
                    if let Some(new_parent) = new_parent_session_id {
                        conn.execute(
                            "UPDATE parent_wake_registrations SET parent_session_id = ?2, is_active = ?3 WHERE id = ?1",
                            params![wake.id, new_parent, i64::from(wake.is_active)],
                        )?;
                    } else {
                        conn.execute(
                            "UPDATE parent_wake_registrations SET is_active = 0 WHERE id = ?1",
                            params![wake.id],
                        )?;
                    }
                }
                for message in &snapshot.message_rows {
                    let (current_child, current_parent, delivered) =
                        parent_routing_message_state_conn(conn, &message.id)?.with_context(|| {
                            format!("queue message {} disappeared", message.id)
                        })?;
                    if current_child != message.child_session_id
                        || (current_parent.as_deref()
                            != Some(message.parent_session_id.as_str())
                        && current_parent.is_some()
                        && current_parent.as_deref() != new_parent_session_id)
                    {
                        anyhow::bail!("queue message {} changed after planning", message.id);
                    }
                    if delivered {
                        result.delivered_message_rows.push(message.clone());
                        continue;
                    }
                    conn.execute(
                        "UPDATE message_queue SET parent_session_id = ?2 WHERE id = ?1 AND delivered_at IS NULL",
                        params![message.id, new_parent_session_id],
                    )?;
                }
                Ok(result)
            })
        })
    }

    pub fn pending_messages_for_target(
        &self,
        target_session_id: &str,
        limit: usize,
    ) -> Result<Vec<PendingMessage>> {
        self.with_connection(|conn| {
            expire_pending_messages_for_target(conn, target_session_id)?;
            let mut statement = conn.prepare(
                r#"
                SELECT id, target_session_id, text, delivery_mode,
                    CASE WHEN
                        notify_on_delivery != 0
                        OR notify_after_seconds IS NOT NULL
                        OR notify_on_stop != 0
                        OR remind_soft_threshold IS NOT NULL
                        OR remind_hard_threshold IS NOT NULL
                        OR (
                            remind_cancel_on_reply_session_id IS NOT NULL
                            AND trim(remind_cancel_on_reply_session_id) != ''
                        )
                        OR (
                            parent_session_id IS NOT NULL
                            AND trim(parent_session_id) != ''
                        )
                    THEN 1 ELSE 0 END AS has_delivery_side_effects,
                    sender_session_id, sender_name, from_sm_send, notify_on_delivery,
                    notify_after_seconds, notify_on_stop, remind_soft_threshold,
                    remind_hard_threshold, remind_cancel_on_reply_session_id,
                    parent_session_id, message_category, response_relay_source,
                    queued_at
                FROM message_queue
                WHERE target_session_id = ?1 AND delivered_at IS NULL
                ORDER BY queued_at ASC, id ASC
                LIMIT ?2
                "#,
            )?;
            let rows = statement
                .query_map(params![target_session_id, limit.max(1) as i64], |row| {
                    Ok(PendingMessage {
                        id: row.get(0)?,
                        target_session_id: row.get(1)?,
                        text: row.get(2)?,
                        delivery_mode: row.get(3)?,
                        has_delivery_side_effects: row.get::<_, i64>(4)? != 0,
                        sender_session_id: row.get(5)?,
                        sender_name: row.get(6)?,
                        from_sm_send: row.get::<_, Option<i64>>(7)?.unwrap_or(0) != 0,
                        notify_on_delivery: row.get::<_, Option<i64>>(8)?.unwrap_or(0) != 0,
                        notify_after_seconds: row.get::<_, Option<i64>>(9)?.map(i64_to_u64),
                        notify_on_stop: row.get::<_, Option<i64>>(10)?.unwrap_or(0) != 0,
                        remind_soft_threshold: row.get::<_, Option<i64>>(11)?.map(i64_to_u64),
                        remind_hard_threshold: row.get::<_, Option<i64>>(12)?.map(i64_to_u64),
                        remind_cancel_on_reply_session_id: row.get(13)?,
                        parent_session_id: row.get(14)?,
                        message_category: row.get(15)?,
                        response_relay_source: row.get(16)?,
                        queued_at: row.get(17)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    pub fn pending_target_session_ids(&self) -> Result<Vec<String>> {
        self.pending_target_session_ids_filtered(None)
    }

    /// Completion message identities and their current recipients, without
    /// loading message bodies or changing delivery state on a read surface.
    /// Missing storage reads as empty; never initialize it or change journal
    /// mode here, which can race a startup writer even with a busy timeout.
    pub fn pending_queue_completion_recipients(&self) -> Result<Vec<(String, String)>> {
        if !self.db_path.exists() {
            return Ok(Vec::new());
        }
        let conn = Connection::open_with_flags(&self.db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let mut statement = match conn.prepare(
            "SELECT id, target_session_id FROM message_queue
             WHERE delivered_at IS NULL AND message_category = 'queue-completion'
             ORDER BY queued_at, id",
        ) {
            Ok(statement) => statement,
            Err(rusqlite::Error::SqliteFailure(_, Some(message)))
                if message.contains("no such table") =>
            {
                return Ok(Vec::new());
            }
            Err(error) => return Err(error.into()),
        };
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn pending_target_session_ids_by_category(
        &self,
        message_category: &str,
    ) -> Result<Vec<String>> {
        self.pending_target_session_ids_filtered(Some(message_category))
    }

    fn pending_target_session_ids_filtered(
        &self,
        message_category: Option<&str>,
    ) -> Result<Vec<String>> {
        self.with_connection(|conn| {
            let mut statement = conn.prepare(
                r#"
                SELECT target_session_id
                FROM message_queue
                WHERE delivered_at IS NULL
                    AND (?1 IS NULL OR message_category = ?1)
                    AND trim(target_session_id) != ''
                GROUP BY target_session_id
                ORDER BY MIN(queued_at), target_session_id
                "#,
            )?;
            let targets = statement
                .query_map(params![message_category], |row| row.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(targets)
        })
    }

    pub fn pending_messages_for_target_by_mode(
        &self,
        target_session_id: &str,
        delivery_mode: &str,
        limit: usize,
    ) -> Result<Vec<PendingMessage>> {
        self.with_connection(|conn| {
            expire_pending_messages_for_target(conn, target_session_id)?;
            let mut statement = conn.prepare(
                r#"
                SELECT id, target_session_id, text, delivery_mode,
                    CASE WHEN
                        notify_on_delivery != 0
                        OR notify_after_seconds IS NOT NULL
                        OR notify_on_stop != 0
                        OR remind_soft_threshold IS NOT NULL
                        OR remind_hard_threshold IS NOT NULL
                        OR (
                            remind_cancel_on_reply_session_id IS NOT NULL
                            AND trim(remind_cancel_on_reply_session_id) != ''
                        )
                        OR (
                            parent_session_id IS NOT NULL
                            AND trim(parent_session_id) != ''
                        )
                    THEN 1 ELSE 0 END AS has_delivery_side_effects,
                    sender_session_id, sender_name, from_sm_send, notify_on_delivery,
                    notify_after_seconds, notify_on_stop, remind_soft_threshold,
                    remind_hard_threshold, remind_cancel_on_reply_session_id,
                    parent_session_id, message_category, response_relay_source,
                    queued_at
                FROM message_queue
                WHERE target_session_id = ?1
                    AND delivery_mode = ?2
                    AND delivered_at IS NULL
                ORDER BY queued_at ASC, id ASC
                LIMIT ?3
                "#,
            )?;
            let rows = statement
                .query_map(
                    params![target_session_id, delivery_mode, limit.max(1) as i64],
                    |row| {
                        Ok(PendingMessage {
                            id: row.get(0)?,
                            target_session_id: row.get(1)?,
                            text: row.get(2)?,
                            delivery_mode: row.get(3)?,
                            has_delivery_side_effects: row.get::<_, i64>(4)? != 0,
                            sender_session_id: row.get(5)?,
                            sender_name: row.get(6)?,
                            from_sm_send: row.get::<_, Option<i64>>(7)?.unwrap_or(0) != 0,
                            notify_on_delivery: row.get::<_, Option<i64>>(8)?.unwrap_or(0) != 0,
                            notify_after_seconds: row.get::<_, Option<i64>>(9)?.map(i64_to_u64),
                            notify_on_stop: row.get::<_, Option<i64>>(10)?.unwrap_or(0) != 0,
                            remind_soft_threshold: row.get::<_, Option<i64>>(11)?.map(i64_to_u64),
                            remind_hard_threshold: row.get::<_, Option<i64>>(12)?.map(i64_to_u64),
                            remind_cancel_on_reply_session_id: row.get(13)?,
                            parent_session_id: row.get(14)?,
                            message_category: row.get(15)?,
                            response_relay_source: row.get(16)?,
                            queued_at: row.get(17)?,
                        })
                    },
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    pub fn pending_messages_for_target_by_category(
        &self,
        target_session_id: &str,
        message_category: &str,
        limit: usize,
    ) -> Result<Vec<PendingMessage>> {
        self.with_connection(|conn| {
            expire_pending_messages_for_target(conn, target_session_id)?;
            let mut statement = conn.prepare(
                r#"
                SELECT id, target_session_id, text, delivery_mode,
                    CASE WHEN
                        notify_on_delivery != 0
                        OR notify_after_seconds IS NOT NULL
                        OR notify_on_stop != 0
                        OR remind_soft_threshold IS NOT NULL
                        OR remind_hard_threshold IS NOT NULL
                        OR (
                            remind_cancel_on_reply_session_id IS NOT NULL
                            AND trim(remind_cancel_on_reply_session_id) != ''
                        )
                        OR (
                            parent_session_id IS NOT NULL
                            AND trim(parent_session_id) != ''
                        )
                    THEN 1 ELSE 0 END AS has_delivery_side_effects,
                    sender_session_id, sender_name, from_sm_send, notify_on_delivery,
                    notify_after_seconds, notify_on_stop, remind_soft_threshold,
                    remind_hard_threshold, remind_cancel_on_reply_session_id,
                    parent_session_id, message_category, response_relay_source,
                    queued_at
                FROM message_queue
                WHERE target_session_id = ?1
                    AND message_category = ?2
                    AND delivered_at IS NULL
                ORDER BY queued_at ASC, id ASC
                LIMIT ?3
                "#,
            )?;
            let rows = statement
                .query_map(
                    params![target_session_id, message_category, limit.max(1) as i64],
                    |row| {
                        Ok(PendingMessage {
                            id: row.get(0)?,
                            target_session_id: row.get(1)?,
                            text: row.get(2)?,
                            delivery_mode: row.get(3)?,
                            has_delivery_side_effects: row.get::<_, i64>(4)? != 0,
                            sender_session_id: row.get(5)?,
                            sender_name: row.get(6)?,
                            from_sm_send: row.get::<_, Option<i64>>(7)?.unwrap_or(0) != 0,
                            notify_on_delivery: row.get::<_, Option<i64>>(8)?.unwrap_or(0) != 0,
                            notify_after_seconds: row.get::<_, Option<i64>>(9)?.map(i64_to_u64),
                            notify_on_stop: row.get::<_, Option<i64>>(10)?.unwrap_or(0) != 0,
                            remind_soft_threshold: row.get::<_, Option<i64>>(11)?.map(i64_to_u64),
                            remind_hard_threshold: row.get::<_, Option<i64>>(12)?.map(i64_to_u64),
                            remind_cancel_on_reply_session_id: row.get(13)?,
                            parent_session_id: row.get(14)?,
                            message_category: row.get(15)?,
                            response_relay_source: row.get(16)?,
                            queued_at: row.get(17)?,
                        })
                    },
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    pub fn mark_delivered(&self, message_id: &str) -> Result<()> {
        self.with_connection(|conn| {
            let _ = mark_delivered_conn(conn, message_id)?;
            Ok(())
        })
    }

    pub fn mark_delivered_and_apply_side_effects(&self, message: &PendingMessage) -> Result<()> {
        self.with_connection(|conn| {
            conn.execute_batch("BEGIN IMMEDIATE")?;
            let result = (|| -> Result<()> {
                if !mark_delivered_conn(conn, &message.id)? {
                    return Ok(());
                }
                if message.notify_on_delivery {
                    if let Some(sender_session_id) = message.sender_session_id.as_deref() {
                        enqueue_message_with_metadata_conn(
                            conn,
                            sender_session_id,
                            &delivery_notification_text(message),
                            "sequential",
                            QueueMessageMetadata::default(),
                        )?;
                    }
                }
                if message.notify_on_stop {
                    if let Some(sender_session_id) = message.sender_session_id.as_deref() {
                        upsert_stop_notify_conn(
                            conn,
                            &message.target_session_id,
                            sender_session_id,
                            message.sender_name.as_deref().unwrap_or(""),
                            0,
                        )?;
                    }
                }
                if let Some(soft_threshold) = message.remind_soft_threshold {
                    let hard_threshold = message
                        .remind_hard_threshold
                        .unwrap_or_else(|| soft_threshold.saturating_add(120));
                    register_remind_conn(
                        conn,
                        &message.target_session_id,
                        soft_threshold,
                        hard_threshold,
                        message.remind_cancel_on_reply_session_id.as_deref(),
                    )?;
                }
                if message.remind_soft_threshold.is_some() {
                    if let Some(parent_session_id) = message.parent_session_id.as_deref() {
                        register_parent_wake_conn(
                            conn,
                            &message.target_session_id,
                            parent_session_id,
                            600,
                        )?;
                    }
                }
                Ok(())
            })();
            match result {
                Ok(()) => {
                    conn.execute_batch("COMMIT")?;
                    Ok(())
                }
                Err(error) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    Err(error)
                }
            }
        })
    }

    pub fn message_delivered(&self, message_id: &str) -> Result<bool> {
        self.with_connection(|conn| {
            conn.query_row(
                r#"
                SELECT delivered_at IS NOT NULL
                FROM message_queue
                WHERE id = ?1
                "#,
                params![message_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map(|value| value.unwrap_or(0) != 0)
            .map_err(Into::into)
        })
    }

    pub fn register_parent_wake(
        &self,
        child_session_id: &str,
        parent_session_id: &str,
        period_seconds: i64,
    ) -> Result<String> {
        self.with_connection(|conn| {
            register_parent_wake_conn(conn, child_session_id, parent_session_id, period_seconds)
        })
    }

    pub fn register_remind(
        &self,
        target_session_id: &str,
        soft_threshold_seconds: u64,
        hard_threshold_seconds: u64,
        cancel_on_reply_session_id: Option<&str>,
    ) -> Result<String> {
        self.with_connection(|conn| {
            register_remind_conn(
                conn,
                target_session_id,
                soft_threshold_seconds,
                hard_threshold_seconds,
                cancel_on_reply_session_id,
            )
        })
    }

    pub fn cancel_parent_wake(&self, child_session_id: &str) -> Result<()> {
        self.with_connection(|conn| cancel_parent_wake_conn(conn, child_session_id))
    }

    pub fn cancel_remind(&self, target_session_id: &str) -> Result<()> {
        self.with_connection(|conn| {
            conn.execute(
                r#"
                UPDATE remind_registrations
                SET is_active = 0
                WHERE target_session_id = ?1
                "#,
                params![target_session_id],
            )?;
            Ok(())
        })
    }

    pub fn cancel_pending_messages_for_target_category(
        &self,
        target_session_id: &str,
        message_category: &str,
    ) -> Result<usize> {
        self.with_connection(|conn| {
            let changed = conn.execute(
                r#"
                DELETE FROM message_queue
                WHERE target_session_id = ?1
                  AND message_category = ?2
                  AND delivered_at IS NULL
                "#,
                params![target_session_id, message_category],
            )?;
            Ok(changed)
        })
    }

    /// Drops undelivered messages a session raised about *itself*. A context
    /// reset invalidates the alerts that describe the discarded context, and
    /// those are addressed to the monitor rather than the session, so they
    /// cannot be found by target.
    pub fn cancel_pending_messages_from_sender_category(
        &self,
        sender_session_id: &str,
        message_category: &str,
    ) -> Result<usize> {
        self.with_connection(|conn| {
            let changed = conn.execute(
                r#"
                DELETE FROM message_queue
                WHERE sender_session_id = ?1
                  AND message_category = ?2
                  AND delivered_at IS NULL
                "#,
                params![sender_session_id, message_category],
            )?;
            Ok(changed)
        })
    }

    pub fn upsert_stop_notify(
        &self,
        session_id: &str,
        sender_session_id: &str,
        sender_name: &str,
        delay_seconds: i64,
    ) -> Result<()> {
        self.with_connection(|conn| {
            upsert_stop_notify_conn(
                conn,
                session_id,
                sender_session_id,
                sender_name,
                delay_seconds,
            )?;
            Ok(())
        })
    }

    pub fn stop_notify_state(&self, session_id: &str) -> Result<Option<StopNotifyState>> {
        self.with_connection(|conn| {
            conn.query_row(
                r#"
                SELECT session_id, sender_session_id, COALESCE(sender_name, ''), delay_seconds
                FROM rust_stop_notify_states
                WHERE session_id = ?1
                "#,
                params![session_id],
                |row| {
                    Ok(StopNotifyState {
                        session_id: row.get(0)?,
                        sender_session_id: row.get(1)?,
                        sender_name: row.get(2)?,
                        delay_seconds: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
        })
    }

    pub fn clear_stop_notify(&self, session_id: &str) -> Result<()> {
        self.with_connection(|conn| {
            conn.execute(
                "DELETE FROM rust_stop_notify_states WHERE session_id = ?1",
                params![session_id],
            )?;
            Ok(())
        })
    }

    /// Context handoff (sm#1651, Appendix G): re-point every wake this
    /// database addresses to the predecessor onto the successor. Undelivered
    /// context alerts and handoff asks are dropped: they describe the old
    /// context. Messages waiting for the predecessor move later, with
    /// [`Self::hand_off_messages`], so the brief goes first. Every statement
    /// is `WHERE <column> = predecessor`, so a rerun after a crash is harmless.
    pub fn hand_off_rows(&self, predecessor_id: &str, successor_id: &str) -> Result<()> {
        self.with_connection(|conn| {
            with_immediate_transaction(conn, |conn| {
                ensure_handoff_provider_bindings_resolved(conn, predecessor_id)?;
                let ids = params![predecessor_id, successor_id];
                conn.execute(
                    "DELETE FROM message_queue WHERE target_session_id = ?1
                       AND delivered_at IS NULL
                       AND message_category IN ('context_handoff', 'context_monitor')",
                    params![predecessor_id],
                )?;
                for statement in [
                    "UPDATE message_queue SET remind_cancel_on_reply_session_id = ?2
                      WHERE remind_cancel_on_reply_session_id = ?1 AND delivered_at IS NULL",
                    "UPDATE message_queue SET parent_session_id = ?2
                      WHERE parent_session_id = ?1 AND delivered_at IS NULL",
                    "UPDATE codex_review_request_registrations SET notify_session_id = ?2
                      WHERE notify_session_id = ?1 AND is_active = 1",
                    "UPDATE codex_review_request_registrations SET requester_session_id = ?2
                      WHERE requester_session_id = ?1 AND is_active = 1",
                    "UPDATE codex_review_request_registrations SET reviewer_session_id = ?2
                      WHERE reviewer_session_id = ?1 AND is_active = 1",
                    "UPDATE OR IGNORE paired_reviewers SET session_id = ?2
                      WHERE session_id = ?1",
                    "UPDATE paired_reviewers SET author_session_id = ?2
                      WHERE author_session_id = ?1",
                    "UPDATE OR IGNORE agent_review_policies SET session_id = ?2
                      WHERE session_id = ?1",
                    "UPDATE scheduled_reminders SET target_session_id = ?2
                      WHERE target_session_id = ?1 AND is_active = 1",
                    "UPDATE OR IGNORE remind_registrations SET target_session_id = ?2
                      WHERE target_session_id = ?1 AND is_active = 1",
                    "UPDATE remind_registrations SET cancel_on_reply_session_id = ?2
                      WHERE cancel_on_reply_session_id = ?1 AND is_active = 1",
                    "UPDATE OR IGNORE rust_stop_notify_states SET session_id = ?2
                      WHERE session_id = ?1",
                    "UPDATE rust_stop_notify_states SET sender_session_id = ?2
                      WHERE sender_session_id = ?1",
                    "UPDATE parent_wake_registrations SET parent_session_id = ?2
                      WHERE parent_session_id = ?1 AND is_active = 1",
                    "UPDATE OR IGNORE parent_wake_registrations SET child_session_id = ?2
                      WHERE child_session_id = ?1 AND is_active = 1",
                ] {
                    conn.execute(statement, ids)?;
                }
                // The successor already had a watcher; the predecessor's
                // would otherwise fire when it retires.
                conn.execute(
                    "DELETE FROM rust_stop_notify_states WHERE session_id = ?1",
                    params![predecessor_id],
                )?;
                Ok(())
            })
        })
    }

    /// Messages still waiting for the predecessor go to the successor, minus
    /// its old context alerts and asks. Run after the brief is queued and
    /// again after the predecessor retires, so a message sent mid-handoff is
    /// never stranded. Returns how many moved.
    pub fn hand_off_messages(&self, predecessor_id: &str, successor_id: &str) -> Result<usize> {
        self.with_connection(|conn| {
            with_immediate_transaction(conn, |conn| {
                ensure_handoff_provider_bindings_resolved(conn, predecessor_id)?;
                conn.execute(
                    "DELETE FROM message_queue WHERE target_session_id = ?1
                       AND delivered_at IS NULL
                       AND message_category IN ('context_handoff', 'context_monitor')",
                    params![predecessor_id],
                )?;
                Ok(conn.execute(
                    "UPDATE message_queue SET target_session_id = ?2
                      WHERE target_session_id = ?1 AND delivered_at IS NULL",
                    params![predecessor_id, successor_id],
                )?)
            })
        })
    }

    /// Return undelivered messages from an unsubmitted failed successor back
    /// to its predecessor. Drops stale context/handoff alerts and self-claim
    /// notices generated when the live predecessor re-claimed an item from the
    /// stopped successor.
    pub fn rollback_handoff_messages(
        &self,
        successor_id: &str,
        predecessor_id: &str,
    ) -> Result<usize> {
        self.with_connection(|conn| {
            with_immediate_transaction(conn, |conn| {
                ensure_handoff_provider_bindings_resolved(conn, successor_id)?;
                conn.execute(
                    "DELETE FROM message_queue WHERE target_session_id = ?1
                       AND delivered_at IS NULL
                       AND message_category IN ('context_handoff', 'context_monitor')",
                    params![successor_id],
                )?;
                let self_claim_pattern = format!("%({predecessor_id})%");
                conn.execute(
                    "DELETE FROM message_queue WHERE target_session_id = ?1
                       AND delivered_at IS NULL
                       AND message_category = 'work_claim'
                       AND text LIKE ?2",
                    params![successor_id, self_claim_pattern],
                )?;
                Ok(conn.execute(
                    "UPDATE message_queue SET target_session_id = ?2
                      WHERE target_session_id = ?1 AND delivered_at IS NULL",
                    params![successor_id, predecessor_id],
                )?)
            })
        })
    }

    /// Sessions with undelivered messages: the sweep's candidates for
    /// messages that reached a predecessor after its handoff.
    pub fn undelivered_targets(&self) -> Result<BTreeSet<String>> {
        self.with_connection(|conn| {
            let mut statement = conn.prepare(
                "SELECT DISTINCT target_session_id FROM message_queue WHERE delivered_at IS NULL",
            )?;
            let targets = statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<std::result::Result<BTreeSet<_>, _>>()?;
            Ok(targets)
        })
    }

    /// Queue a handoff notice under a stable `id`, once: false when a row
    /// with that id already exists. Its `queued_at` sorts ahead of every
    /// undelivered message for `ahead_of`, so the successor reads its brief
    /// before anything it inherited.
    pub fn enqueue_handoff_notice(
        &self,
        id: &str,
        target_session_id: &str,
        text: &str,
        delivery_mode: &str,
        metadata: QueueMessageMetadata,
        ahead_of: &[&str],
    ) -> Result<bool> {
        self.with_connection(|conn| {
            with_immediate_transaction(conn, |conn| {
                let exists = conn
                    .query_row(
                        "SELECT 1 FROM message_queue WHERE id = ?1",
                        params![id],
                        |_| Ok(()),
                    )
                    .optional()?
                    .is_some();
                if exists {
                    return Ok(false);
                }
                enqueue_message_with_id_and_metadata_conn(
                    conn,
                    id,
                    target_session_id,
                    text,
                    delivery_mode,
                    metadata,
                )?;
                let mut earliest: Option<OffsetDateTime> = None;
                for target in ahead_of {
                    let queued: Option<String> = conn.query_row(
                        "SELECT MIN(queued_at) FROM message_queue
                          WHERE target_session_id = ?1 AND delivered_at IS NULL AND id != ?2",
                        params![target, id],
                        |row| row.get(0),
                    )?;
                    if let Some(at) =
                        queued.and_then(|at| OffsetDateTime::parse(&at, &Rfc3339).ok())
                    {
                        earliest = Some(earliest.map_or(at, |current| current.min(at)));
                    }
                }
                if let Some(earliest) = earliest {
                    let ahead = (earliest - Duration::milliseconds(1)).format(&Rfc3339)?;
                    conn.execute(
                        "UPDATE message_queue SET queued_at = ?2 WHERE id = ?1 AND queued_at > ?2",
                        params![id, ahead],
                    )?;
                }
                Ok(true)
            })
        })
    }

    /// The Codex review wakes and reminders `session_id` holds, one line each
    /// for a successor's brief (Appendix F.4).
    pub fn handoff_pending_items(&self, session_id: &str) -> Result<Vec<String>> {
        self.with_connection(|conn| {
            let mut items = Vec::new();
            let mut reviews = conn.prepare(
                "SELECT pr_number, requested_at FROM codex_review_request_registrations
                  WHERE notify_session_id = ?1 AND is_active = 1 ORDER BY requested_at, id",
            )?;
            for row in reviews.query_map(params![session_id], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })? {
                let (pr_number, requested_at) = row?;
                items.push(format!(
                    "Codex review of PR #{pr_number}, requested {}",
                    handoff_local_time(&requested_at)
                ));
            }
            let mut reminders = conn.prepare(
                "SELECT message, fire_at FROM scheduled_reminders
                  WHERE target_session_id = ?1 AND is_active = 1 AND fired = 0
                  ORDER BY fire_at, id",
            )?;
            for row in reminders.query_map(params![session_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })? {
                let (message, fire_at) = row?;
                let message = message.split_whitespace().collect::<Vec<_>>().join(" ");
                let message = match message.char_indices().nth(80) {
                    Some((end, _)) => format!("{}…", &message[..end]),
                    None => message,
                };
                items.push(format!(
                    "Reminder at {}: {message}",
                    handoff_local_time(&fire_at)
                ));
            }
            Ok(items)
        })
    }

    /// Queue jobs live in the queue runner's own database. Same contract as
    /// [`Self::hand_off_rows`]: unfinished jobs, or finished ones whose
    /// completion wake is still owed, notify the successor.
    pub fn hand_off_queue_jobs(
        state_dir: &Path,
        predecessor_id: &str,
        successor_id: &str,
    ) -> Result<()> {
        let db_path = state_dir.join("queue_runner.db");
        if !db_path.exists() {
            return Ok(());
        }
        let conn = open_queue_jobs_connection(&db_path)?;
        init_queue_jobs_schema(&conn)?;
        with_immediate_transaction(&conn, |conn| {
            for column in ["notify_session_id", "requester_session_id"] {
                conn.execute(
                    &format!(
                        "UPDATE queue_jobs SET {column} = ?2 WHERE {column} = ?1
                           AND (finished_at IS NULL
                                OR (completion_notification_required = 1
                                    AND completion_notified_at IS NULL))"
                    ),
                    params![predecessor_id, successor_id],
                )?;
            }
            Ok(())
        })
    }

    /// The queue jobs whose completion wakes `session_id`, for its brief.
    pub fn handoff_queue_job_items(state_dir: &Path, session_id: &str) -> Result<Vec<String>> {
        let db_path = state_dir.join("queue_runner.db");
        if !db_path.exists() {
            return Ok(Vec::new());
        }
        let conn = open_queue_jobs_connection(&db_path)?;
        init_queue_jobs_schema(&conn)?;
        let mut statement = conn.prepare(
            "SELECT id, label, state FROM queue_jobs WHERE notify_session_id = ?1
               AND (finished_at IS NULL
                    OR (completion_notification_required = 1 AND completion_notified_at IS NULL))
             ORDER BY queued_at, id",
        )?;
        let items = statement
            .query_map(params![session_id], |row| {
                Ok(format!(
                    "Queue job {} ({}), {}",
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(2)?
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(items)
    }

    fn with_connection<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        if let Some(parent) = self.db_path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("failed to create queue db directory {}", parent.display())
            })?;
        }
        let conn = Connection::open(&self.db_path)
            .with_context(|| format!("failed to open queue db {}", self.db_path.display()))?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        init_schema(&conn)?;
        f(&conn)
    }
}

/// Queues `text` for `target_session_id` under a fixed message `id` on the
/// caller's connection, so it commits or rolls back with the caller's
/// transaction. A repeated id is a no-op. Returns whether it was inserted.
pub(crate) fn enqueue_message_once_in_conn(
    conn: &Connection,
    id: &str,
    target_session_id: &str,
    text: &str,
) -> Result<bool> {
    init_schema(conn)?;
    enqueue_message_with_id_and_metadata_conn(
        conn,
        id,
        target_session_id,
        text,
        "sequential",
        QueueMessageMetadata::default(),
    )
}

/// Queues an `important` message on the caller's connection, so it commits or
/// rolls back with the caller's transaction. Returns the message id.
pub(crate) fn enqueue_important_in_conn(
    conn: &Connection,
    target_session_id: &str,
    text: &str,
    message_category: &str,
) -> Result<String> {
    init_schema(conn)?;
    enqueue_message_with_metadata_conn(
        conn,
        target_session_id,
        text,
        "important",
        QueueMessageMetadata {
            message_category: Some(message_category.to_owned()),
            ..QueueMessageMetadata::default()
        },
    )
}

fn enqueue_message_with_metadata_conn(
    conn: &Connection,
    target_session_id: &str,
    text: &str,
    delivery_mode: &str,
    metadata: QueueMessageMetadata,
) -> Result<String> {
    let id = generate_record_id("msg");
    let inserted = enqueue_message_with_id_and_metadata_conn(
        conn,
        &id,
        target_session_id,
        text,
        delivery_mode,
        metadata,
    )?;
    if !inserted {
        anyhow::bail!("generated duplicate queue message id {id}");
    }
    Ok(id)
}

fn enqueue_message_with_id_and_metadata_conn(
    conn: &Connection,
    id: &str,
    target_session_id: &str,
    text: &str,
    delivery_mode: &str,
    metadata: QueueMessageMetadata,
) -> Result<bool> {
    let timeout_at = timeout_at_rfc3339(metadata.timeout_seconds)?;
    let response_relay_source = metadata
        .response_relay_source
        .or_else(|| metadata.from_sm_send.then(|| "sm-send".to_owned()));
    let inserted = conn.execute(
        r#"
        INSERT OR IGNORE INTO message_queue
            (id, target_session_id, sender_session_id, sender_name, text,
             delivery_mode, from_sm_send, queued_at, timeout_at, notify_on_delivery,
             notify_after_seconds, notify_on_stop, remind_soft_threshold,
             remind_hard_threshold, remind_cancel_on_reply_session_id, parent_session_id,
             message_category, response_relay_source)
        VALUES
            (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
        "#,
        params![
            id,
            target_session_id,
            metadata.sender_session_id,
            metadata.sender_name,
            text,
            delivery_mode,
            metadata.from_sm_send,
            now_rfc3339(),
            timeout_at,
            metadata.notify_on_delivery,
            metadata.notify_after_seconds.map(u64_to_i64).transpose()?,
            metadata.notify_on_stop,
            metadata.remind_soft_threshold.map(u64_to_i64).transpose()?,
            metadata.remind_hard_threshold.map(u64_to_i64).transpose()?,
            metadata.remind_cancel_on_reply_session_id,
            metadata.parent_session_id,
            metadata.message_category,
            response_relay_source,
        ],
    )?;
    Ok(inserted > 0)
}

fn mark_delivered_conn(conn: &Connection, message_id: &str) -> Result<bool> {
    let changed = conn.execute(
        r#"
        UPDATE message_queue
        SET delivered_at = ?2
        WHERE id = ?1 AND delivered_at IS NULL
        "#,
        params![message_id, now_rfc3339()],
    )?;
    Ok(changed > 0)
}

fn register_remind_conn(
    conn: &Connection,
    target_session_id: &str,
    soft_threshold_seconds: u64,
    hard_threshold_seconds: u64,
    cancel_on_reply_session_id: Option<&str>,
) -> Result<String> {
    let id = generate_record_id("remind");
    let now = now_rfc3339();
    conn.execute(
        "UPDATE remind_registrations SET is_active = 0 WHERE target_session_id = ?1",
        params![target_session_id],
    )?;
    conn.execute(
        r#"
        INSERT OR REPLACE INTO remind_registrations
            (id, target_session_id, soft_threshold_seconds, hard_threshold_seconds,
             registered_at, last_reset_at, cancel_on_reply_session_id, persistent_tracking,
             tracked_status_nudge_fired, soft_fired, is_active)
        VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, 0, 0, 0, 1)
        "#,
        params![
            id,
            target_session_id,
            u64_to_i64(soft_threshold_seconds)?,
            u64_to_i64(hard_threshold_seconds)?,
            now,
            cancel_on_reply_session_id,
        ],
    )?;
    Ok(id)
}

fn register_parent_wake_conn(
    conn: &Connection,
    child_session_id: &str,
    parent_session_id: &str,
    period_seconds: i64,
) -> Result<String> {
    cancel_parent_wake_conn(conn, child_session_id)?;
    let id = generate_record_id("wake");
    conn.execute(
        r#"
        INSERT OR REPLACE INTO parent_wake_registrations
            (id, child_session_id, parent_session_id, period_seconds, registered_at,
             last_wake_at, last_status_at_prev_wake, escalated, is_active)
        VALUES
            (?1, ?2, ?3, ?4, ?5, NULL, NULL, 0, 1)
        "#,
        params![
            id,
            child_session_id,
            parent_session_id,
            period_seconds,
            now_rfc3339()
        ],
    )?;
    Ok(id)
}

fn snapshot_parent_routing_conn(
    conn: &Connection,
    child_session_id: &str,
    expected_parent_session_id: &str,
) -> Result<ParentRoutingSnapshot> {
    let mut wake_statement = conn.prepare(
        r#"
        SELECT id, child_session_id, parent_session_id, period_seconds, is_active
        FROM parent_wake_registrations
        WHERE child_session_id = ?1
          AND parent_session_id = ?2
          AND is_active = 1
        ORDER BY id
        "#,
    )?;
    let wake_rows = wake_statement
        .query_map(
            params![child_session_id, expected_parent_session_id],
            |row| {
                Ok(ParentRoutingWakeRow {
                    id: row.get(0)?,
                    child_session_id: row.get(1)?,
                    parent_session_id: row.get(2)?,
                    period_seconds: row.get(3)?,
                    is_active: row.get::<_, i64>(4)? != 0,
                })
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let mut message_statement = conn.prepare(
        r#"
        SELECT id, target_session_id, parent_session_id,
               remind_soft_threshold IS NOT NULL
        FROM message_queue
        WHERE target_session_id = ?1
          AND parent_session_id = ?2
          AND delivered_at IS NULL
        ORDER BY id
        "#,
    )?;
    let message_rows = message_statement
        .query_map(
            params![child_session_id, expected_parent_session_id],
            |row| {
                Ok(ParentRoutingMessageRow {
                    id: row.get(0)?,
                    child_session_id: row.get(1)?,
                    parent_session_id: row.get(2)?,
                    creates_parent_wake: row.get::<_, i64>(3)? != 0,
                })
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(ParentRoutingSnapshot {
        wake_rows,
        message_rows,
    })
}

fn parent_routing_wake_row_conn(
    conn: &Connection,
    record_id: &str,
) -> Result<Option<ParentRoutingWakeRow>> {
    conn.query_row(
        r#"
        SELECT id, child_session_id, parent_session_id, period_seconds, is_active
        FROM parent_wake_registrations
        WHERE id = ?1
        "#,
        params![record_id],
        |row| {
            Ok(ParentRoutingWakeRow {
                id: row.get(0)?,
                child_session_id: row.get(1)?,
                parent_session_id: row.get(2)?,
                period_seconds: row.get(3)?,
                is_active: row.get::<_, i64>(4)? != 0,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

fn parent_routing_message_state_conn(
    conn: &Connection,
    record_id: &str,
) -> Result<Option<(String, Option<String>, bool)>> {
    conn.query_row(
        r#"
        SELECT target_session_id, parent_session_id, delivered_at IS NOT NULL
        FROM message_queue
        WHERE id = ?1
        "#,
        params![record_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get::<_, i64>(2)? != 0)),
    )
    .optional()
    .map_err(Into::into)
}

/// `HH:MM` local time of an RFC3339 or SQLite timestamp, else the raw text.
fn handoff_local_time(timestamp: &str) -> String {
    let trimmed = timestamp.trim();
    OffsetDateTime::parse(trimmed, &Rfc3339)
        .ok()
        .and_then(local_now_naive)
        .map(|local| format!("{:02}:{:02}", local.hour(), local.minute()))
        .unwrap_or_else(|| trimmed.to_owned())
}

fn with_immediate_transaction<T>(
    conn: &Connection,
    action: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    match action(conn) {
        Ok(value) => {
            conn.execute_batch("COMMIT")?;
            Ok(value)
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

fn cancel_parent_wake_conn(conn: &Connection, child_session_id: &str) -> Result<()> {
    conn.execute(
        r#"
        UPDATE parent_wake_registrations
        SET is_active = 0
        WHERE child_session_id = ?1
            "#,
        params![child_session_id],
    )?;
    Ok(())
}

fn upsert_stop_notify_conn(
    conn: &Connection,
    session_id: &str,
    sender_session_id: &str,
    sender_name: &str,
    delay_seconds: i64,
) -> Result<()> {
    conn.execute(
        r#"
        INSERT INTO rust_stop_notify_states
            (session_id, sender_session_id, sender_name, delay_seconds, armed_at)
        VALUES
            (?1, ?2, ?3, ?4, ?5)
        ON CONFLICT(session_id) DO UPDATE SET
            sender_session_id = excluded.sender_session_id,
            sender_name = excluded.sender_name,
            delay_seconds = excluded.delay_seconds,
            armed_at = excluded.armed_at
        "#,
        params![
            session_id,
            sender_session_id,
            sender_name,
            delay_seconds,
            now_rfc3339()
        ],
    )?;
    Ok(())
}

fn delivery_notification_text(message: &PendingMessage) -> String {
    let truncated = truncate_chars(&message.text, 100);
    format!(
        "[sm] Message delivered to {}\nOriginal: \"{}\"",
        message.target_session_id, truncated
    )
}

pub fn followup_notification_text(message: &PendingMessage) -> Option<String> {
    let seconds = message.notify_after_seconds?;
    let truncated = truncate_chars(&message.text, 100);
    Some(format!(
        "[sm] Reminder: {seconds}s since your message to {} was delivered\n\
Original: \"{}\"\n\
You can check status with: sm output {}",
        message.target_session_id, truncated, message.target_session_id
    ))
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let truncated = chars.by_ref().take(max_chars).collect::<String>();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS message_queue (
            id TEXT PRIMARY KEY,
            target_session_id TEXT NOT NULL,
            sender_session_id TEXT,
            sender_name TEXT,
            text TEXT NOT NULL,
            delivery_mode TEXT DEFAULT 'sequential',
            from_sm_send INTEGER DEFAULT 0,
            queued_at TIMESTAMP NOT NULL,
            timeout_at TIMESTAMP,
            notify_on_delivery INTEGER DEFAULT 0,
            notify_after_seconds INTEGER,
            notify_on_stop INTEGER DEFAULT 0,
            delivered_at TIMESTAMP,
            remind_soft_threshold INTEGER,
            remind_hard_threshold INTEGER,
            remind_cancel_on_reply_session_id TEXT,
            parent_session_id TEXT,
            message_category TEXT DEFAULT NULL,
            response_relay_source TEXT DEFAULT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_pending
            ON message_queue(target_session_id, delivered_at)
            WHERE delivered_at IS NULL;
        CREATE TABLE IF NOT EXISTS scheduled_reminders (
            id TEXT PRIMARY KEY,
            target_session_id TEXT NOT NULL,
            message TEXT NOT NULL,
            fire_at TIMESTAMP NOT NULL,
            task_type TEXT DEFAULT 'reminder',
            fired INTEGER DEFAULT 0,
            recurring_interval_seconds INTEGER,
            is_active INTEGER DEFAULT 1
        );
        CREATE TABLE IF NOT EXISTS remind_registrations (
            id TEXT PRIMARY KEY,
            target_session_id TEXT NOT NULL UNIQUE,
            soft_threshold_seconds INTEGER NOT NULL,
            hard_threshold_seconds INTEGER NOT NULL,
            registered_at TIMESTAMP NOT NULL,
            last_reset_at TIMESTAMP NOT NULL,
            cancel_on_reply_session_id TEXT,
            soft_fired INTEGER DEFAULT 0,
            is_active INTEGER DEFAULT 1,
            tracked_status_nudge_fired INTEGER DEFAULT 0,
            persistent_tracking INTEGER DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS parent_wake_registrations (
            id TEXT PRIMARY KEY,
            child_session_id TEXT NOT NULL UNIQUE,
            parent_session_id TEXT NOT NULL,
            period_seconds INTEGER NOT NULL,
            registered_at TIMESTAMP NOT NULL,
            last_wake_at TIMESTAMP,
            last_status_at_prev_wake TIMESTAMP,
            escalated INTEGER DEFAULT 0,
            is_active INTEGER DEFAULT 1
        );
        CREATE TABLE IF NOT EXISTS rust_stop_notify_states (
            session_id TEXT PRIMARY KEY,
            sender_session_id TEXT NOT NULL,
            sender_name TEXT,
            delay_seconds INTEGER NOT NULL DEFAULT 0,
            armed_at TIMESTAMP NOT NULL
        );
                "#,
    )?;
    ensure_column(conn, "message_queue", "notify_on_stop", "INTEGER DEFAULT 0")?;
    ensure_column(conn, "message_queue", "from_sm_send", "INTEGER DEFAULT 0")?;
    for column in [
        "provider_message_id",
        "provider_part_id",
        "provider_conversation_id",
    ] {
        ensure_column(conn, "message_queue", column, "TEXT")?;
    }
    ensure_column(conn, "message_queue", "remind_soft_threshold", "INTEGER")?;
    ensure_column(conn, "message_queue", "remind_hard_threshold", "INTEGER")?;
    ensure_column(
        conn,
        "message_queue",
        "remind_cancel_on_reply_session_id",
        "TEXT",
    )?;
    ensure_column(conn, "message_queue", "parent_session_id", "TEXT")?;
    ensure_column(
        conn,
        "message_queue",
        "message_category",
        "TEXT DEFAULT NULL",
    )?;
    ensure_column(
        conn,
        "message_queue",
        "response_relay_source",
        "TEXT DEFAULT NULL",
    )?;
    ensure_column(
        conn,
        "scheduled_reminders",
        "recurring_interval_seconds",
        "INTEGER",
    )?;
    ensure_column(
        conn,
        "scheduled_reminders",
        "is_active",
        "INTEGER DEFAULT 1",
    )?;
    conn.execute(
        r#"
        UPDATE scheduled_reminders
        SET is_active = 1
        WHERE is_active IS NULL
        "#,
        [],
    )?;
    conn.execute(
        r#"
        UPDATE scheduled_reminders
        SET is_active = 0
        WHERE fired = 1
          AND recurring_interval_seconds IS NULL
          AND is_active = 1
        "#,
        [],
    )?;
    conn.execute(
        r#"
        CREATE INDEX IF NOT EXISTS idx_scheduled_reminders_active_fire
        ON scheduled_reminders(is_active, fire_at)
        "#,
        [],
    )?;
    ensure_column(
        conn,
        "remind_registrations",
        "cancel_on_reply_session_id",
        "TEXT",
    )?;
    ensure_column(
        conn,
        "remind_registrations",
        "tracked_status_nudge_fired",
        "INTEGER DEFAULT 0",
    )?;
    ensure_column(
        conn,
        "remind_registrations",
        "persistent_tracking",
        "INTEGER DEFAULT 0",
    )?;
    init_codex_review_requests_schema(conn)?;
    crate::owner_docs::init_owner_docs_schema(conn)?;
    crate::work_claims::init_work_claims_schema(conn)?;
    Ok(())
}

fn init_queue_jobs_schema(conn: &Connection) -> Result<()> {
    crate::managed_artifacts::queue::init(conn)?;
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS queue_jobs (
            id TEXT PRIMARY KEY,
            type TEXT NOT NULL,
            label TEXT NOT NULL,
            requester_session_id TEXT,
            notify_session_id TEXT NOT NULL,
            cwd TEXT NOT NULL,
            argv_json TEXT,
            script_path TEXT,
            env_json TEXT NOT NULL,
            timeout_seconds INTEGER NOT NULL,
            max_wait_seconds INTEGER NOT NULL DEFAULT 300,
            cpu_percent INTEGER,
            gpu_percent INTEGER,
            memory_bytes INTEGER,
            state TEXT NOT NULL,
            holding_reason TEXT,
            queued_at TEXT NOT NULL,
            started_at TEXT,
            finished_at TEXT,
            pid INTEGER,
            process_group_id INTEGER,
            exit_code INTEGER,
            log_path TEXT,
            exit_code_path TEXT,
            wrapper_path TEXT,
            queued_notified_at TEXT,
            started_notified_at TEXT,
            completion_notification_required INTEGER NOT NULL DEFAULT 0,
            completion_notified_at TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_queue_jobs_state_type_queued
            ON queue_jobs(state, type, queued_at);
        CREATE INDEX IF NOT EXISTS idx_queue_jobs_notify_state
            ON queue_jobs(notify_session_id, state);
        CREATE INDEX IF NOT EXISTS idx_queue_jobs_state_queued ON queue_jobs(state, queued_at, id);
        CREATE INDEX IF NOT EXISTS idx_queue_jobs_label ON queue_jobs(label);
        CREATE INDEX IF NOT EXISTS idx_queue_jobs_queued ON queue_jobs(queued_at, id);
        CREATE INDEX IF NOT EXISTS idx_queue_jobs_finished
            ON queue_jobs(finished_at);
        CREATE TABLE IF NOT EXISTS queue_resource_samples (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            sampled_at TEXT NOT NULL,
            pending_by_type_json TEXT NOT NULL,
            running_by_type_json TEXT NOT NULL,
            total_running INTEGER NOT NULL,
            memory_json TEXT NOT NULL,
            cpu_json TEXT NOT NULL,
            gpu_json TEXT
        );
        "#,
    )?;
    ensure_column(conn, "queue_jobs", "local_agent_id", "TEXT")?;
    ensure_column(conn, "queue_jobs", "local_binding_json", "TEXT")?;
    ensure_column(conn, "queue_jobs", "quiet_alerted_at", "TEXT")?;
    ensure_column(
        conn,
        "queue_jobs",
        "quiet_log_bytes",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column(conn, "queue_jobs", "queued_notified_at", "TEXT")?;
    ensure_column(conn, "queue_jobs", "started_notified_at", "TEXT")?;
    ensure_column(
        conn,
        "queue_jobs",
        "completion_notification_required",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column(conn, "queue_jobs", "completion_notified_at", "TEXT")?;
    ensure_column(conn, "queue_jobs", "owner", "TEXT")?;
    ensure_column(conn, "queue_jobs", "cpu_percent", "INTEGER")?;
    ensure_column(conn, "queue_jobs", "gpu_percent", "INTEGER")?;
    ensure_column(conn, "queue_jobs", "memory_bytes", "INTEGER")?;
    ensure_column(conn, "queue_jobs", "termination_detail_json", "TEXT")?;
    ensure_column(conn, "queue_jobs", "revived_at", "TEXT")?;
    ensure_column(conn, "queue_jobs", "process_limit", "INTEGER")?;
    ensure_column(conn, "queue_jobs", "peak_process_count", "INTEGER")?;
    ensure_column(conn, "queue_jobs", "owner_forced_at", "TEXT")?;
    ensure_column(conn, "queue_jobs", "rank_tickets", "TEXT")?;
    ensure_column(
        conn,
        "queue_jobs",
        "max_wait_seconds",
        "INTEGER NOT NULL DEFAULT 300",
    )?;
    ensure_column(conn, "queue_jobs", "stop_grace_seconds", "INTEGER")?;
    ensure_column(conn, "queue_jobs", "stop_requested_at", "TEXT")?;
    ensure_column(conn, "queue_jobs", "stop_signal", "TEXT")?;
    ensure_column(conn, "queue_jobs", "stop_escaped_pids", "TEXT")?;
    ensure_column(conn, "queue_jobs", "shell_adoption_json", "TEXT")?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS queue_job_pins (
            job_id TEXT PRIMARY KEY,
            pinned_at TEXT NOT NULL
        );",
    )?;
    Ok(())
}

/// Jobs the owner pinned (sm#2475), by id, with when. The host memory guard
/// stops a pinned job only at critical kernel pressure with nothing else
/// left to stop, and perf never displaces one. A database from before pins
/// has none.
pub(crate) fn pinned_queue_jobs_conn(conn: &Connection) -> Result<HashMap<String, String>> {
    let mut statement = match conn.prepare("SELECT job_id, pinned_at FROM queue_job_pins") {
        Ok(statement) => statement,
        Err(error) if error.to_string().contains("no such table") => return Ok(HashMap::new()),
        Err(error) => return Err(error.into()),
    };
    let pins = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(pins)
}

/// Pins or unpins a pending or running job for the owner. Returns when it is
/// pinned (`None` once unpinned), or `Ok(None)` for a job that is not found;
/// a job that already ended is refused.
pub fn set_queue_job_pinned_in_state_dir(
    state_dir: &Path,
    job_id: &str,
    pinned: bool,
) -> Result<Option<Option<String>>> {
    let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db"))?;
    init_queue_jobs_schema(&conn)?;
    let Some(job) = get_queue_job_runtime_conn(&conn, job_id)? else {
        return Ok(None);
    };
    if !pinned {
        conn.execute("DELETE FROM queue_job_pins WHERE job_id = ?1", [job_id])?;
        return Ok(Some(None));
    }
    if !matches!(job.state.as_str(), "pending" | "running") {
        bail!(
            "{job_id} already ended ({}); only a waiting or running job can be pinned",
            job.state
        );
    }
    conn.execute(
        "INSERT OR IGNORE INTO queue_job_pins (job_id, pinned_at) VALUES (?1, ?2)",
        params![job_id, now_rfc3339()],
    )?;
    Ok(Some(pinned_queue_jobs_conn(&conn)?.remove(job_id)))
}

fn init_codex_review_requests_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS codex_review_request_registrations (
            id TEXT PRIMARY KEY,
            repo TEXT NOT NULL,
            pr_number INTEGER NOT NULL,
            requester_session_id TEXT,
            notify_session_id TEXT NOT NULL,
            steer TEXT,
            requested_head_sha TEXT,
            superseded_by_request_id TEXT,
            superseded_at TIMESTAMP,
            requested_at TIMESTAMP NOT NULL,
            latest_request_comment_id INTEGER,
            latest_request_comment_url TEXT,
            latest_request_posted_at TIMESTAMP,
            attempt_count INTEGER NOT NULL,
            next_retry_at TIMESTAMP,
            poll_interval_seconds INTEGER NOT NULL,
            retry_interval_seconds INTEGER NOT NULL,
            pickup_detected_at TIMESTAMP,
            pickup_source TEXT,
            review_landed_at TIMESTAMP,
            review_source TEXT,
            review_comment_id INTEGER,
            review_url TEXT,
            last_polled_at TIMESTAMP,
            last_error TEXT,
            state TEXT NOT NULL,
            is_active INTEGER DEFAULT 1,
            chain_json TEXT,
            policy_source TEXT,
            step_index INTEGER DEFAULT 0,
            step_state TEXT,
            step_started_at TEXT,
            step_failures INTEGER DEFAULT 0,
            steps_log_json TEXT,
            reviewer_session_id TEXT,
            checkout_snapshot TEXT,
            run_job_id TEXT,
            reviewer_label TEXT,
            round INTEGER DEFAULT 1,
            findings_json TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_codex_review_active
            ON codex_review_request_registrations(is_active, requested_at);
        CREATE INDEX IF NOT EXISTS idx_codex_review_pr
            ON codex_review_request_registrations(repo, pr_number, is_active);
        CREATE INDEX IF NOT EXISTS idx_codex_review_notify_active
            ON codex_review_request_registrations(notify_session_id, is_active);
        CREATE TABLE IF NOT EXISTS review_channels (
            name TEXT PRIMARY KEY,
            state TEXT NOT NULL,
            paused_at TEXT,
            refusal_url TEXT,
            next_check_at TEXT,
            check_request_id TEXT,
            updated_at TEXT NOT NULL
        );
        "#,
    )?;
    ensure_column(
        conn,
        "codex_review_request_registrations",
        "requested_head_sha",
        "TEXT",
    )?;
    ensure_column(
        conn,
        "codex_review_request_registrations",
        "superseded_by_request_id",
        "TEXT",
    )?;
    ensure_column(
        conn,
        "codex_review_request_registrations",
        "superseded_at",
        "TIMESTAMP",
    )?;
    crate::review::paired::ensure_schema(conn)?;
    // Created here as well, so a handoff can move an agent's policy (#2672).
    conn.execute_batch(crate::review::policy::AGENT_SCHEMA)?;
    for (name, kind) in [
        ("chain_json", "TEXT"),
        ("policy_source", "TEXT"),
        ("step_index", "INTEGER DEFAULT 0"),
        ("step_state", "TEXT"),
        ("step_started_at", "TEXT"),
        ("step_failures", "INTEGER DEFAULT 0"),
        ("steps_log_json", "TEXT"),
        ("reviewer_session_id", "TEXT"),
        ("checkout_snapshot", "TEXT"),
        ("run_job_id", "TEXT"),
        ("reviewer_label", "TEXT"),
        ("round", "INTEGER DEFAULT 1"),
        ("findings_json", "TEXT"),
    ] {
        ensure_column(conn, "codex_review_request_registrations", name, kind)?;
    }
    conn.execute_batch(
        r#"
        CREATE TRIGGER IF NOT EXISTS release_finished_github_review_check
        AFTER UPDATE OF is_active ON codex_review_request_registrations
        WHEN OLD.is_active = 1 AND NEW.is_active = 0
        BEGIN
            UPDATE review_channels
            SET check_request_id = NULL, updated_at = COALESCE(NEW.last_polled_at, updated_at)
            WHERE check_request_id = NEW.id;
        END;
        UPDATE review_channels
        SET check_request_id = NULL
        WHERE check_request_id IS NOT NULL
          AND NOT EXISTS (
              SELECT 1 FROM codex_review_request_registrations
              WHERE id = review_channels.check_request_id AND is_active = 1
          );
        "#,
    )?;
    Ok(())
}

/// How long a submission keeps retrying SQLite contention before failing.
const QUEUE_SUBMIT_BUSY_DEADLINE: StdDuration = StdDuration::from_secs(30);

fn sqlite_busy(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(code, _))
                if matches!(
                    code.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                )
        )
    })
}

/// Reruns `attempt`, which must roll back on failure, while it fails on
/// SQLite contention and `deadline` has not passed.
fn retry_on_sqlite_busy<T>(
    deadline: StdDuration,
    mut attempt: impl FnMut() -> Result<T>,
) -> Result<T> {
    let started = Instant::now();
    let mut delay = StdDuration::from_millis(50);
    loop {
        match attempt() {
            Err(error) if sqlite_busy(&error) && started.elapsed() + delay < deadline => {
                thread::sleep(delay);
                delay = (delay * 2).min(StdDuration::from_secs(1));
            }
            result => return result,
        }
    }
}

/// `owner` tags an application-owned job (`create_owned_queue_job`) in the
/// same transaction as its row.
fn create_queue_job_conn_with_artifacts(
    conn: &Connection,
    state_dir: &Path,
    mut request: CreateQueueJob,
    max_wait_seconds: i64,
    stop_grace_seconds: Option<i64>,
    artifacts: Option<(
        &crate::managed_artifacts::ManagedArtifacts,
        &crate::managed_artifacts::submission::PreparedSubmission,
    )>,
    owner: Option<&str>,
) -> Result<QueueJobRecord> {
    if let Some((manager, _)) = artifacts {
        crate::managed_artifacts::submission::attach_store(conn, &manager.store)?;
    }
    let id = generate_queue_job_id();
    let local_binding = local_wall::prepare(state_dir, &id, &mut request)?;
    let local_binding_json = local_binding
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let local_agent_id = request.local_submitter.as_ref().map(|a| a.agent_id());
    let job_dir = state_dir.join(&id);
    std::fs::create_dir_all(&job_dir)
        .with_context(|| format!("failed to create queue job dir {}", job_dir.display()))?;
    let logs_dir = state_dir.join("logs");
    std::fs::create_dir_all(&logs_dir)
        .with_context(|| format!("failed to create queue log dir {}", logs_dir.display()))?;
    let script_path = if let Some(script) = request.script.as_deref() {
        let path = job_dir.join("submitted.zsh");
        std::fs::write(&path, script)
            .with_context(|| format!("failed to write queue job script {}", path.display()))?;
        Some(path.display().to_string())
    } else {
        None
    };
    let exit_code_path = job_dir.join("exit.code");
    let wrapper_path = local_binding
        .as_ref()
        .map(|b| b.command().to_path_buf())
        .unwrap_or_else(|| job_dir.join("run.zsh"));
    let log_path = logs_dir.join(format!("{id}.log"));
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&log_path)?;
    let readable_log = logs_dir.join(queue_log_filename(&request.label, &id));
    std::fs::hard_link(&log_path, &readable_log)
        .with_context(|| format!("failed to create readable log {}", readable_log.display()))?;
    if local_binding.is_none() {
        write_queue_job_wrapper(
            &wrapper_path,
            &request.cwd,
            request.argv.as_deref(),
            script_path.as_deref(),
            &request.env,
            &exit_code_path,
        )?;
    }
    let queued_at = now_rfc3339();
    let argv_json = request
        .argv
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let env_json = serde_json::to_string(&request.env)?;
    let insert = |tx: &rusqlite::Transaction<'_>| -> Result<QueueJobRecord> {
        if let Some((manager, _)) = artifacts {
            tx.execute("INSERT INTO queue_artifact_context(id,config_json) VALUES(1,?1) ON CONFLICT(id) DO UPDATE SET config_json=excluded.config_json",[serde_json::to_string(&manager.config)?])?;
        }
        tx.execute(
            r#"
        INSERT INTO queue_jobs
            (id, type, label, requester_session_id, notify_session_id, cwd,
             argv_json, script_path, env_json, timeout_seconds, max_wait_seconds, cpu_percent,
             gpu_percent, memory_bytes, state,
             holding_reason, queued_at, started_at, finished_at, pid,
             process_group_id, exit_code, log_path, exit_code_path, wrapper_path,
             queued_notified_at, started_notified_at, completion_notified_at, rank_tickets,
             local_agent_id, local_binding_json, stop_grace_seconds)
        VALUES
            (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, 'pending',
             NULL, ?15, NULL, NULL, NULL, NULL, NULL, ?16, ?17, ?18,
             NULL, NULL, NULL, ?19, ?20, ?21, ?22)
        "#,
            params![
                id,
                request.job_type,
                request.label,
                request.requester_session_id,
                request.notify_session_id,
                request.cwd,
                argv_json,
                script_path,
                env_json,
                request.timeout_seconds,
                max_wait_seconds,
                request.cpu_percent,
                request.gpu_percent,
                request.memory_bytes,
                queued_at,
                log_path.display().to_string(),
                exit_code_path.display().to_string(),
                wrapper_path.display().to_string(),
                request.rank_tickets.as_deref().map(rank_tickets_json),
                local_agent_id,
                local_binding_json,
                stop_grace_seconds,
            ],
        )?;
        if let Some(owner) = owner {
            tx.execute(
                "UPDATE queue_jobs SET owner=?2 WHERE id=?1",
                params![id, owner],
            )?;
        }
        if let Some((manager, prepared)) = artifacts {
            crate::managed_artifacts::queue::save(tx, manager, prepared, &id)?;
        }
        get_queue_job_conn(tx, &id)?.context("created queue job was not persisted")
    };
    // IMMEDIATE takes the queue and attached artifacts write locks up front,
    // honouring busy_timeout. A deferred transaction upgrading from a read
    // fails at once with "database is locked" when any other artifacts
    // writer committed in between (sm#2259).
    retry_on_sqlite_busy(QUEUE_SUBMIT_BUSY_DEADLINE, || {
        let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let job = insert(&tx)?;
        tx.commit()?;
        Ok(job)
    })
}

fn write_queue_job_wrapper(
    path: &Path,
    cwd: &str,
    argv: Option<&[String]>,
    script_path: Option<&str>,
    env: &BTreeMap<String, String>,
    exit_code_path: &Path,
) -> Result<()> {
    let mut lines = vec![
        "#!/bin/zsh".to_owned(),
        "set +e".to_owned(),
        // A stop signals the whole group. Without a trap the wrapper dies at
        // once and never records the command's exit code; a handler (unlike
        // an ignore) is not inherited, so the command still gets SIGTERM.
        "trap ':' TERM".to_owned(),
        format!("cd {} || exit 127", shell_quote(cwd)),
    ];
    for (key, value) in env {
        lines.push(format!(
            "export {}={}",
            shell_quote(key),
            shell_quote(value)
        ));
    }
    if let Some(argv) = argv {
        lines.push(
            argv.iter()
                .map(|part| shell_quote(part))
                .collect::<Vec<_>>()
                .join(" "),
        );
    } else if let Some(script_path) = script_path {
        lines.push(format!("/bin/zsh {}", shell_quote(script_path)));
    }
    lines.extend([
        "code=$?".to_owned(),
        "if [ \"$code\" -eq 127 ]; then".to_owned(),
        "  print -u2 -- \"[sm queue] effective PATH: $PATH\"".to_owned(),
        "fi".to_owned(),
        format!(
            "printf '%s\\n' \"$code\" > {}",
            shell_quote(&exit_code_path.display().to_string())
        ),
        "exit \"$code\"".to_owned(),
    ]);
    std::fs::write(path, format!("{}\n", lines.join("\n")))
        .with_context(|| format!("failed to write queue job wrapper {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(path)?.permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(path, permissions)?;
    }
    Ok(())
}

pub(crate) fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_owned();
    }
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

pub(crate) fn open_queue_jobs_connection(db_path: &Path) -> Result<Connection> {
    if let Some(parent) = db_path.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create queue runner db directory {}",
                parent.display()
            )
        })?;
    }
    let conn = Connection::open(db_path)
        .with_context(|| format!("failed to open queue runner db {}", db_path.display()))?;
    conn.pragma_update(None, "busy_timeout", 5000)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    Ok(conn)
}

fn get_queue_job_runtime_conn(
    conn: &Connection,
    job_id: &str,
) -> Result<Option<QueueJobRuntimeRecord>> {
    let mut statement = match conn.prepare(
        r#"
        SELECT id, type, state, notify_session_id, queued_at, started_at, finished_at,
               holding_reason, wrapper_path, log_path, exit_code_path, timeout_seconds,
               max_wait_seconds,
               cpu_percent, gpu_percent, memory_bytes, pid, process_group_id,
               exit_code, completion_notified_at, label, termination_detail_json,
               revived_at, process_limit, peak_process_count, owner_forced_at,
               rank_tickets, owner, local_agent_id, local_binding_json,
               stop_grace_seconds, stop_requested_at, stop_signal, stop_escaped_pids,
               argv_json
        FROM queue_jobs
        WHERE id = ?1
        LIMIT 1
        "#,
    ) {
        Ok(statement) => statement,
        Err(rusqlite::Error::SqliteFailure(_, Some(message)))
            if message.contains("no such table") =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    statement
        .query_row(params![job_id], |row| {
            Ok(QueueJobRuntimeRecord {
                near_idle_since: crate::utilization::near_idle::since(
                    Path::new(conn.path().unwrap_or("")),
                    &row.get::<_, String>(0)?,
                    &row.get::<_, String>(2)?,
                    &row.get::<_, String>(1)?,
                    &row.get(5)?,
                ),
                local_agent_id: row.get(28)?,
                local_binding_json: row.get(29)?,
                owner: row.get(27)?,
                id: row.get(0)?,
                job_type: row.get(1)?,
                state: row.get(2)?,
                notify_session_id: row.get(3)?,
                queued_at: row.get(4)?,
                started_at: row.get(5)?,
                finished_at: row.get(6)?,
                holding_reason: row.get(7)?,
                wrapper_path: row.get(8)?,
                log_path: row.get(9)?,
                exit_code_path: row.get(10)?,
                timeout_seconds: row.get(11)?,
                max_wait_seconds: row.get(12)?,
                cpu_percent: row.get(13)?,
                gpu_percent: row.get(14)?,
                memory_bytes: row.get(15)?,
                pid: row.get(16)?,
                process_group_id: row.get(17)?,
                exit_code: row.get(18)?,
                completion_notified_at: row.get(19)?,
                label: row.get(20)?,
                termination_detail_json: row.get(21)?,
                revived_at: row.get(22)?,
                process_limit: row.get(23)?,
                peak_process_count: row.get(24)?,
                owner_forced_at: row.get(25)?,
                rank_tickets: parse_rank_tickets(row.get(26)?),
                stop_grace_seconds: row.get(30)?,
                stop_requested_at: row.get(31)?,
                stop_signal: row.get(32)?,
                stop_escaped_pids: row
                    .get::<_, Option<String>>(33)?
                    .and_then(|raw| serde_json::from_str(&raw).ok())
                    .unwrap_or_default(),
                lane_rank: i64::MAX,
                argv_json: row.get(34)?,
            })
        })
        .optional()
        .map_err(Into::into)
}

#[cfg(test)]
fn list_queue_job_runtime_records_conn(conn: &Connection) -> Result<Vec<QueueJobRuntimeRecord>> {
    list_queue_job_runtime_records_where_conn(conn, None)
}

fn list_queue_job_runtime_records_recent_conn(
    conn: &Connection,
    finished_since: &str,
) -> Result<Vec<QueueJobRuntimeRecord>> {
    list_queue_job_runtime_records_where_conn(conn, Some(finished_since))
}

fn runtime_finished_since(policy: QueueAdmissionPolicy) -> String {
    (OffsetDateTime::now_utc()
        - time::Duration::seconds(policy.perf_cooldown_seconds.max(0).saturating_add(60)))
    .format(time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second]"
    ))
    .expect("UTC timestamp")
}

// Admission also needs the last tests/perf finish, however old: it ensures
// waiting tests run between consecutive perf jobs. Fetch one indexed row.
fn admission_runtime_records_conn(
    conn: &Connection,
    policy: QueueAdmissionPolicy,
) -> Result<Vec<QueueJobRuntimeRecord>> {
    let mut jobs =
        list_queue_job_runtime_records_recent_conn(conn, &runtime_finished_since(policy))?;
    let latest: Option<String> = conn.query_row(
        "SELECT id FROM queue_jobs WHERE type IN ('tests','perf') AND finished_at IS NOT NULL AND finished_at <= ?1 ORDER BY finished_at DESC, queued_at, id LIMIT 1",
        [now_rfc3339()], |row| row.get(0)).optional()?;
    if let Some(id) = latest {
        if !jobs.iter().any(|job| job.id == id) {
            if let Some(job) = get_queue_job_runtime_conn(conn, &id)? {
                jobs.push(job);
                jobs.sort_by(|a, b| (&a.queued_at, &a.id).cmp(&(&b.queued_at, &b.id)));
            }
        }
    }
    Ok(jobs)
}

fn list_queue_job_runtime_records_where_conn(
    conn: &Connection,
    finished_since: Option<&str>,
) -> Result<Vec<QueueJobRuntimeRecord>> {
    let predicate = if finished_since.is_some() {
        "WHERE state IN ('pending','running') OR finished_at >= ?1"
    } else {
        ""
    };
    let mut statement = conn.prepare(&format!(
        r#"
        SELECT id, type, state, notify_session_id, queued_at, started_at, finished_at,
               holding_reason, wrapper_path, log_path, exit_code_path, timeout_seconds,
               max_wait_seconds,
               cpu_percent, gpu_percent, memory_bytes, pid, process_group_id,
               exit_code, completion_notified_at, label, termination_detail_json,
               revived_at, process_limit, peak_process_count, owner_forced_at,
               rank_tickets, owner, local_agent_id, local_binding_json,
               stop_grace_seconds, stop_requested_at, stop_signal, stop_escaped_pids,
               argv_json
        FROM queue_jobs
        {predicate}
        ORDER BY queued_at, id
        "#,
    ))?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(finished_since), |row| {
            Ok(QueueJobRuntimeRecord {
                near_idle_since: crate::utilization::near_idle::since(
                    Path::new(conn.path().unwrap_or("")),
                    &row.get::<_, String>(0)?,
                    &row.get::<_, String>(2)?,
                    &row.get::<_, String>(1)?,
                    &row.get(5)?,
                ),
                local_agent_id: row.get(28)?,
                local_binding_json: row.get(29)?,
                owner: row.get(27)?,
                id: row.get(0)?,
                job_type: row.get(1)?,
                state: row.get(2)?,
                notify_session_id: row.get(3)?,
                queued_at: row.get(4)?,
                started_at: row.get(5)?,
                finished_at: row.get(6)?,
                holding_reason: row.get(7)?,
                wrapper_path: row.get(8)?,
                log_path: row.get(9)?,
                exit_code_path: row.get(10)?,
                timeout_seconds: row.get(11)?,
                max_wait_seconds: row.get(12)?,
                cpu_percent: row.get(13)?,
                gpu_percent: row.get(14)?,
                memory_bytes: row.get(15)?,
                pid: row.get(16)?,
                process_group_id: row.get(17)?,
                exit_code: row.get(18)?,
                completion_notified_at: row.get(19)?,
                label: row.get(20)?,
                termination_detail_json: row.get(21)?,
                revived_at: row.get(22)?,
                process_limit: row.get(23)?,
                peak_process_count: row.get(24)?,
                owner_forced_at: row.get(25)?,
                rank_tickets: parse_rank_tickets(row.get(26)?),
                stop_grace_seconds: row.get(30)?,
                stop_requested_at: row.get(31)?,
                stop_signal: row.get(32)?,
                stop_escaped_pids: row
                    .get::<_, Option<String>>(33)?
                    .and_then(|raw| serde_json::from_str(&raw).ok())
                    .unwrap_or_default(),
                lane_rank: i64::MAX,
                argv_json: row.get(34)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

#[derive(Debug, Default)]
struct QueueAdmissionSummary {
    started: usize,
    requeued: usize,
    held: usize,
    failed_start: usize,
    retry_after_seconds: Option<u64>,
    /// The non-perf job the latest evaluation held for memory that is
    /// closest to fitting: its label and the bytes it lacks.
    memory_shortfall: Option<(String, i64)>,
}

pub(crate) fn with_model_load_admission<T>(
    state_dir: &Path,
    captured: QueueAdmissionPolicy,
    load: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let _lock = QUEUE_ADMISSION_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let path = state_dir.join("queue_runner.db");
    if path.exists() {
        let conn = open_queue_jobs_connection(&path)?;
        init_queue_jobs_schema(&conn)?;
        let jobs = list_queue_job_runtime_records_recent_conn(
            &conn,
            &runtime_finished_since(live_admission_policy(state_dir, captured)),
        )?;
        if running_queue_job_count(&jobs, Some("perf")) > 0
            || perf_cooldown_active(&jobs, live_admission_policy(state_dir, captured))
        {
            bail!("local model load is blocked by a performance run or its cooldown");
        }
    }
    load()
}

fn admit_pending_queue_jobs_conn(
    conn: &Connection,
    state_dir: &Path,
    message_queue_db_path: &Path,
    cancel_grace_seconds: u64,
    admission_policy: QueueAdmissionPolicy,
    continue_after_failed_start: bool,
) -> Result<QueueAdmissionSummary> {
    let _admission_guard = QUEUE_ADMISSION_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let admission_policy = live_admission_policy(state_dir, admission_policy);
    // Deadlines first: a job gives up on time, and its requester hears why,
    // whatever a later step of this pass fails on (sm#2378).
    let pending_jobs = list_queue_job_runtime_records_recent_conn(
        conn,
        &runtime_finished_since(admission_policy),
    )?;
    expire_pending_queue_jobs_conn(conn, &pending_jobs, message_queue_db_path, admission_policy)?;
    // Artifact repair guards only jobs that declare artifacts. While the
    // artifact store is unavailable those jobs wait under their own reason;
    // every other job is admitted as usual.
    let artifact_store_error =
        crate::managed_artifacts::queue::repair(conn, Some(message_queue_db_path)).err();
    if let Some(error) = &artifact_store_error {
        eprintln!("queue artifact repair deferred: {error:#}");
    }
    let requeued = conn.execute(
        "UPDATE queue_jobs SET holding_reason = NULL WHERE state = 'pending' AND holding_reason IS NOT NULL AND holding_reason NOT IN ('disk_space','thawing')",
        [],
    )?;
    let mut summary = QueueAdmissionSummary {
        requeued,
        ..QueueAdmissionSummary::default()
    };
    let artifact_blocked = match &artifact_store_error {
        Some(error) => {
            let ids = pending_artifact_queue_job_ids_conn(conn)?;
            summary.held += hold_for_scheduler_error_conn(conn, &ids, ARTIFACT_STORE_HOLD, error)?;
            if !ids.is_empty() {
                summary.retry_after_seconds = Some(ARTIFACT_STORE_RETRY_SECONDS);
            }
            ids
        }
        None => BTreeSet::new(),
    };
    // Every pass must make progress. A candidate that was already tried in this
    // pass and is still eligible did not start (for example, its record vanished
    // from the connection `start` opens); retrying it would spin while holding
    // the process-wide admission lock until the job's wait expired (sm#1432).
    let mut attempted_candidates = BTreeSet::new();
    // Read once per pass: reordering lanes applies at the next pass.
    let ticket_ranks = queue_ticket_ranks(message_queue_db_path);
    loop {
        let mut jobs =
            ranked_queue_job_runtime_records_conn(conn, &ticket_ranks, admission_policy)?;
        if expire_pending_queue_jobs_conn(conn, &jobs, message_queue_db_path, admission_policy)? > 0
        {
            continue;
        }
        for job in &jobs {
            if job.state == "pending" && local_wall_waits_for_restoration(job, state_dir) {
                summary.held +=
                    mark_pending_queue_jobs_holding_conn(conn, Some(&job.id), "local_wall")?;
                summary.retry_after_seconds = Some(
                    summary
                        .retry_after_seconds
                        .map_or(5, |current| current.min(5)),
                );
            }
        }
        // An unavailable local wall must not block unrelated hosted jobs.
        jobs.retain(|job| {
            job.state != "pending"
                || (!local_wall_waits_for_restoration(job, state_dir)
                    && !attempted_candidates.contains(&job.id)
                    && !artifact_blocked.contains(&job.id))
        });
        if !jobs.iter().any(|job| job.state == "pending") {
            break;
        }
        if running_queue_job_count(&jobs, Some("perf")) > 0 {
            summary.held +=
                mark_pending_queue_jobs_behind_running_perf_conn(conn, &jobs, admission_policy)?;
            break;
        }
        // Below the reserve nothing starts: a job the host memory guard
        // stopped must not be replaced by work that eats the freed memory
        // (sm#1626). Unknown host memory does not hold non-perf work.
        if host_below_memory_reserve(admission_policy) {
            summary.held += mark_pending_queue_jobs_holding_conn(conn, None, "memory_pressure")?;
            summary.retry_after_seconds = Some(admission_policy.resource_retry_interval_seconds);
            break;
        }
        if let Some(perf) = oldest_pending_queue_job(&jobs, "perf") {
            if perf.timeout_seconds > 0
                && perf.cpu_percent.is_some_and(|v| (1..=100).contains(&v))
                && perf.gpu_percent.unwrap_or(0) <= 100
                && perf.memory_bytes.is_some_and(|v| v > 0)
                && !perf_has_finite_blockers(&jobs)
                && !perf_cooldown_active(&jobs, admission_policy)
                && !perf_blocked_by_tests_after_perf(&jobs)
                && crate::local_model::hold_perf(state_dir, &perf.label)?
            {
                summary.held += mark_pending_queue_jobs_holding_conn(conn, None, "local_model")?;
                summary.retry_after_seconds =
                    Some(admission_policy.resource_retry_interval_seconds);
                break;
            }
        }
        let ready_perf = jobs.iter().find(|job| {
            job.state == "pending"
                && job.job_type == "perf"
                && perf_resource_hold_reason(job, admission_policy).is_none()
        });
        let perf_waiting_for_quiet_window =
            ready_perf.is_some() && !perf_blocked_by_tests_after_perf(&jobs);
        if perf_waiting_for_quiet_window {
            if queue_job_displacement_in_progress(&jobs) {
                summary.held +=
                    mark_pending_queue_jobs_holding_conn(conn, None, "awaiting_displacement")?;
                break;
            }
            if perf_has_finite_blockers(&jobs) {
                summary.held += mark_pending_queue_jobs_holding_conn(conn, None, "awaiting_tests")?;
                break;
            }
            if let Some(remaining) = perf_cooldown_remaining_seconds(&jobs, admission_policy) {
                summary.held += mark_pending_queue_jobs_holding_conn(conn, None, "perf_cooldown")?;
                summary.retry_after_seconds = Some(
                    summary
                        .retry_after_seconds
                        .map_or(remaining, |current| current.min(remaining)),
                );
                break;
            }
        }
        if ready_perf.is_some()
            && displace_background_for_perf_conn(
                conn,
                &jobs,
                message_queue_db_path,
                cancel_grace_seconds,
                admission_policy,
            )?
        {
            continue;
        }
        let Some(candidate_id) =
            next_admissible_queue_job_id_conn(conn, &jobs, admission_policy, &mut summary)?
        else {
            break;
        };
        if !attempted_candidates.insert(candidate_id.clone()) {
            break;
        }
        let Some(candidate) = get_queue_job_runtime_conn(conn, &candidate_id)? else {
            continue;
        };
        if artifact_aware_wait_remaining(conn, &candidate)?.is_some_and(|seconds| seconds <= 0) {
            expire_pending_queue_jobs_conn(
                conn,
                std::slice::from_ref(&candidate),
                message_queue_db_path,
                admission_policy,
            )?;
            continue;
        }
        match RetainedQueueStore::start_queue_job_in_state_dir_with_policy(
            state_dir,
            message_queue_db_path,
            &candidate_id,
            cancel_grace_seconds,
            admission_policy,
        ) {
            Ok(Some(job)) if job.state == "running" => summary.started += 1,
            Ok(_) => {}
            Err(error) => {
                let Some(current) = get_queue_job_conn(conn, &candidate_id)? else {
                    return Err(error);
                };
                if continue_after_failed_start && current.state == "failed" {
                    summary.failed_start += 1;
                } else {
                    return Err(error);
                }
            }
        }
    }
    // A job held for memory the resident model could free asks it to yield,
    // as a perf job does (sm#2515). A failed footprint reading only skips it.
    if let Some((label, shortfall)) = summary.memory_shortfall.take() {
        if let Err(error) = crate::local_model::yield_for_queued_job(state_dir, &label, shortfall) {
            eprintln!("local model yield for queued job {label}: {error:#}");
        }
    }
    let deadline_retry = list_queue_job_runtime_records_recent_conn(
        conn,
        &runtime_finished_since(admission_policy),
    )?
    .iter()
    .filter(|job| job.state == "pending")
    .map(|job| artifact_aware_wait_remaining(conn, job))
    .collect::<Result<Vec<_>>>()?
    .into_iter()
    .flatten()
    .min()
    .map(|seconds| seconds.max(1) as u64);
    if let Some(seconds) = deadline_retry {
        summary.retry_after_seconds = Some(
            summary
                .retry_after_seconds
                .map_or(seconds, |current| current.min(seconds)),
        );
    }
    if let Some(seconds) = summary.retry_after_seconds {
        schedule_queue_admission_retry(
            state_dir.to_path_buf(),
            message_queue_db_path.to_path_buf(),
            cancel_grace_seconds,
            admission_policy,
            seconds,
        );
    }
    Ok(summary)
}

fn artifact_aware_wait_remaining(
    conn: &Connection,
    job: &QueueJobRuntimeRecord,
) -> Result<Option<i64>> {
    Ok(
        crate::managed_artifacts::queue::remaining(conn, &job.id, job.holding_reason.as_deref())?
            .or_else(|| queue_job_wait_remaining_seconds(job)),
    )
}
fn queue_job_wait_remaining_seconds(job: &QueueJobRuntimeRecord) -> Option<i64> {
    if own_budget(&job.job_type) {
        return None;
    }
    let elapsed = queue_elapsed_since(&job.queued_at, OffsetDateTime::now_utc())?;
    Some(job.max_wait_seconds.saturating_sub(elapsed))
}

fn expire_pending_queue_jobs_conn(
    conn: &Connection,
    jobs: &[QueueJobRuntimeRecord],
    message_queue_db_path: &Path,
    admission_policy: QueueAdmissionPolicy,
) -> Result<usize> {
    let mut expired = 0;
    for job in jobs.iter().filter(|job| job.state == "pending") {
        if artifact_aware_wait_remaining(conn, job)?.is_some_and(|seconds| seconds <= 0) {
            let mut job = job.clone();
            if job.job_type == "perf" {
                if let Some(reason) = perf_resource_hold_reason(&job, admission_policy) {
                    mark_pending_queue_jobs_holding_conn(conn, Some(&job.id), reason)?;
                    job.holding_reason = Some(reason.to_owned());
                }
            }
            if job.holding_reason.as_deref() == Some("concurrency_cap") {
                // Record who held the slots at the deadline; the completion
                // notice and `sm queue status` render from this snapshot.
                let detail = concurrency_cap_wait_detail(&job, jobs, admission_policy).to_string();
                conn.execute(
                    "UPDATE queue_jobs SET termination_detail_json = ?2 WHERE id = ?1 AND state = 'pending'",
                    params![job.id, detail],
                )?;
                job.termination_detail_json = Some(detail);
            }
            if job.holding_reason.as_deref() == Some("memory_pressure") {
                // Record the requirement admission held it to at the deadline,
                // running jobs' unused budgets included (sm#2514). Callers may
                // pass only the expiring job, so read the running jobs here.
                let current = list_queue_job_runtime_records_recent_conn(
                    conn,
                    &runtime_finished_since(admission_policy),
                )?;
                let detail =
                    memory_pressure_wait_detail(&job, &current, admission_policy).to_string();
                conn.execute(
                    "UPDATE queue_jobs SET termination_detail_json = ?2 WHERE id = ?1 AND state = 'pending'",
                    params![job.id, detail],
                )?;
                job.termination_detail_json = Some(detail);
            }
            let result = finish_queue_job_conn_with_policy(
                conn,
                &job,
                "wait_expired",
                None,
                Some(message_queue_db_path),
                Some(admission_policy),
            );
            if let Err(error) = result {
                let transition_is_durable = get_queue_job_runtime_conn(conn, &job.id)?
                    .is_some_and(|current| current.state == "wait_expired");
                if !transition_is_durable {
                    return Err(error);
                }
                eprintln!(
                    "queue wait expiry notification deferred for {}: {error:#}",
                    job.id
                );
            }
            expired += 1;
        }
    }
    Ok(expired)
}

/// What a job held at `memory_pressure` needed and what the host had, measured
/// now. Running jobs' unused budgets count only against a non-perf job with a
/// budget, as in admission.
fn memory_pressure_wait_detail(
    job: &QueueJobRuntimeRecord,
    jobs: &[QueueJobRuntimeRecord],
    admission_policy: QueueAdmissionPolicy,
) -> JsonValue {
    let budget = job.memory_bytes.filter(|budget| *budget > 0);
    let committed = (job.job_type != "perf" && budget.is_some())
        .then(|| running_unused_memory_commitments(jobs));
    let reserve = effective_memory_reserve_bytes(admission_policy.memory_min_free_bytes);
    let required = budget
        .unwrap_or(0)
        .saturating_add(committed.unwrap_or(0))
        .saturating_add(reserve);
    serde_json::json!({
        "cause": "memory_pressure",
        "available_bytes": host_memory_capacity().map(|(_, available)| available),
        "required_bytes": required,
        "memory_budget_bytes": budget.unwrap_or(0),
        "unused_commitments_bytes": committed,
        "safety_reserve_bytes": reserve,
        "sampled_at": now_rfc3339(),
    })
}

/// Why a job held at `concurrency_cap` never started: the limit that was full,
/// the jobs running in it, and the same-type jobs queued ahead of it.
fn concurrency_cap_wait_detail(
    job: &QueueJobRuntimeRecord,
    jobs: &[QueueJobRuntimeRecord],
    admission_policy: QueueAdmissionPolicy,
) -> JsonValue {
    let global = !own_budget(&job.job_type)
        && running_queue_job_count(jobs, None) as i64 >= admission_policy.max_running_jobs;
    let summary = |other: &QueueJobRuntimeRecord| serde_json::json!({"id": other.id, "label": other.label, "type": other.job_type});
    let running = jobs
        .iter()
        .filter(|other| {
            // Shell jobs take no slot, so they never hold another job back.
            other.holds_slot()
                && (!global || !own_budget(&other.job_type))
                && (global || other.job_type == job.job_type)
        })
        .map(summary)
        .collect::<Vec<_>>();
    let ahead = jobs
        .iter()
        .filter(|other| {
            other.state == "pending"
                && other.job_type == job.job_type
                && (&other.queued_at, &other.id) < (&job.queued_at, &job.id)
        })
        .collect::<Vec<_>>();
    serde_json::json!({
        "cause": "concurrency_cap",
        "limit_scope": if global { "global" } else { job.job_type.as_str() },
        "limit": if global {
            admission_policy.max_running_jobs
        } else {
            admission_policy.max_concurrent_jobs(&job.job_type) as i64
        },
        "running": running,
        "near_idle": jobs.iter().filter(|other| other.state == "running" && other.near_idle_since.is_some()).map(summary).collect::<Vec<_>>(),
        "queued_ahead_count": ahead.len(),
        "queued_ahead": ahead.into_iter().take(5).map(summary).collect::<Vec<_>>(),
    })
}

/// One-line rendering of [`concurrency_cap_wait_detail`] for notices and status.
pub fn concurrency_cap_wait_text(detail: &JsonValue) -> String {
    let names = |key: &str| {
        detail[key]
            .as_array()
            .into_iter()
            .flatten()
            .map(|job| {
                format!(
                    "{} ({})",
                    job["label"].as_str().unwrap_or("-"),
                    job["id"].as_str().unwrap_or("-")
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let running = names("running");
    let ahead_count = detail["queued_ahead_count"].as_u64().unwrap_or(0);
    let mut text = format!(
        "{} limit of {} running jobs was full; running: {}",
        detail["limit_scope"].as_str().unwrap_or("-"),
        detail["limit"].as_i64().unwrap_or(0),
        if running.is_empty() { "-" } else { &running }
    );
    if ahead_count > 0 {
        text.push_str(&format!(
            "; {ahead_count} queued ahead: {}",
            names("queued_ahead")
        ));
        let shown = detail["queued_ahead"].as_array().map_or(0, Vec::len) as u64;
        if ahead_count > shown {
            text.push_str(&format!(", {} more", ahead_count - shown));
        }
    }
    let near_idle = names("near_idle");
    if !near_idle.is_empty() {
        text.push_str(&format!("; Near-idle, not holding slots: {near_idle}"));
    }
    text
}

pub(crate) fn publish_near_idle_slots(
    queue_db: &Path,
    slots: HashMap<String, crate::utilization::near_idle::ReleasedSlot>,
) {
    let _guard = QUEUE_ADMISSION_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    crate::utilization::near_idle::publish(queue_db, slots);
}

pub(crate) fn request_near_idle_admission(settings: &crate::utilization::RecorderSettings) {
    let Some(state_dir) = settings.queue_db_path.parent() else {
        return;
    };
    schedule_queue_admission_retry(
        state_dir.to_path_buf(),
        settings.message_queue_db_path.clone(),
        settings.cancel_grace_seconds,
        settings.admission_policy,
        0,
    );
}

fn schedule_queue_admission_retry(
    state_dir: PathBuf,
    message_queue_db_path: PathBuf,
    cancel_grace_seconds: u64,
    admission_policy: QueueAdmissionPolicy,
    delay_seconds: u64,
) {
    let delay = queue_admission_retry_delay(delay_seconds);
    let deadline = Instant::now() + delay;
    if !claim_queue_admission_retry(&state_dir, deadline) {
        return;
    }
    let retry_key = state_dir.clone();
    let shutdown = queue_shutdown();
    thread::spawn(move || {
        thread::sleep(delay);
        if shutdown.is_stopped() {
            return;
        }
        if !release_queue_admission_retry_if_current(&retry_key, deadline) {
            return;
        }
        let _ =
            RetainedQueueStore::admit_queue_jobs_in_state_dir_continuing_after_failed_start_with_policy(
                &state_dir,
                &message_queue_db_path,
                cancel_grace_seconds,
                admission_policy,
            );
    });
}

/// An admission policy the owner can change without a restart (sm#1718).
pub type SharedQueueAdmissionPolicy = Arc<RwLock<QueueAdmissionPolicy>>;

fn live_admission_policies() -> &'static Mutex<BTreeMap<PathBuf, SharedQueueAdmissionPolicy>> {
    static POLICIES: OnceLock<Mutex<BTreeMap<PathBuf, SharedQueueAdmissionPolicy>>> =
        OnceLock::new();
    POLICIES.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Make `policy` the live policy of the queue in `state_dir`, and return the
/// shared handle. Every admission pass on that queue reads the handle's
/// current value in place of the policy its caller captured, so a writer
/// changes admission from the next pass on.
pub fn set_live_queue_admission_policy(
    state_dir: &Path,
    policy: QueueAdmissionPolicy,
) -> SharedQueueAdmissionPolicy {
    let mut policies = live_admission_policies()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let shared = policies
        .entry(state_dir.to_path_buf())
        .or_insert_with(|| Arc::new(RwLock::new(policy)))
        .clone();
    *shared
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = policy;
    shared
}

/// Why admission could not run under `policy` with the jobs now running in
/// `state_dir`, if it could not. Changing limits is refused rather than
/// stored when every pass would fail (sm#1718).
pub fn queue_admission_policy_refusal(
    state_dir: &Path,
    policy: QueueAdmissionPolicy,
) -> Result<Option<String>> {
    let service_cap = policy.service_max_concurrent;
    let global_cap = usize::try_from(policy.max_running_jobs).unwrap_or(0);
    if service_cap != 0 && service_cap >= global_cap {
        return Ok(Some(format!(
            "queue_limits.service ({service_cap}) must be below queue_limits.max_running \
             ({global_cap}), leaving a slot for other jobs"
        )));
    }
    let db_path = state_dir.join("queue_runner.db");
    if !db_path.exists() {
        return Ok(None);
    }
    let conn = open_queue_jobs_connection(&db_path)?;
    let jobs = list_queue_job_runtime_records_recent_conn(&conn, &runtime_finished_since(policy))?;
    let running_services = running_queue_job_count(&jobs, Some("service"));
    Ok((running_services > service_cap).then(|| {
        format!(
            "queue_limits.service ({service_cap}) is below the {running_services} service \
             jobs running now; stop one first"
        )
    }))
}

fn live_admission_policy(state_dir: &Path, captured: QueueAdmissionPolicy) -> QueueAdmissionPolicy {
    live_admission_policies()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(state_dir)
        .map_or(captured, |shared| {
            *shared
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        })
}

fn queue_admission_retry_delay(delay_seconds: u64) -> StdDuration {
    // Long explicit admission windows still need periodic, representable wakeups.
    // Bounding each sleep also prevents `Instant` overflow for values such as
    // i64::MAX while preserving the configured durable deadline.
    StdDuration::from_secs(delay_seconds.clamp(1, 24 * 60 * 60))
}

fn queue_admission_retries() -> &'static Mutex<BTreeMap<PathBuf, Instant>> {
    static RETRIES: OnceLock<Mutex<BTreeMap<PathBuf, Instant>>> = OnceLock::new();
    RETRIES.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn claim_queue_admission_retry(state_dir: &Path, deadline: Instant) -> bool {
    let mut retries = queue_admission_retries()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if retries
        .get(state_dir)
        .is_some_and(|current| *current <= deadline)
    {
        return false;
    }
    retries.insert(state_dir.to_path_buf(), deadline);
    true
}

fn release_queue_admission_retry_if_current(state_dir: &Path, deadline: Instant) -> bool {
    let mut retries = queue_admission_retries()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if retries.get(state_dir) != Some(&deadline) {
        return false;
    }
    retries.remove(state_dir);
    true
}

#[cfg(test)]
fn release_queue_admission_retry(state_dir: &Path) {
    queue_admission_retries()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(state_dir);
}

const DEFAULT_MAX_RUNNING_QUEUE_JOBS: i64 = 2;
const DEFAULT_PERF_COOLDOWN_SECONDS: i64 = 30;
pub const DEFAULT_QUEUE_MAX_WAIT_SECONDS: i64 = 5 * 60;
const QUEUE_JOB_TYPE_ORDER: [&str; 6] = [
    "perf",
    "review",
    "tests",
    "background",
    "service",
    PACER_JOB_TYPE,
];

/// Quota pacer launches (sm#2694). Like review runs they mostly wait on
/// agent seats, so they run on their own budget, outside the global slots.
pub const PACER_JOB_TYPE: &str = "pacer";
const PACER_MAX_CONCURRENT: usize = 16;

/// Job types that run on their own budget and never take a global slot.
fn own_budget(job_type: &str) -> bool {
    job_type == "review" || job_type == PACER_JOB_TYPE
}
static QUEUE_ADMISSION_LOCK: Mutex<()> = Mutex::new(());

/// Holds through process launch, running-row publication and monitor creation.
/// Generation shutdown takes the same lock before detaching local launchers.
pub(crate) fn admission_guard() -> std::sync::MutexGuard<'static, ()> {
    QUEUE_ADMISSION_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Pending job ids in the order admission examines them: perf, tests,
/// background, service, then by board lane rank and oldest first within a
/// type (sm#1609, sm board appendix H2).
pub fn pending_queue_job_consideration_order(
    jobs: &[QueueJobRecord],
    ticket_ranks: &BTreeMap<(String, i64), i64>,
) -> Vec<String> {
    let mut pending: Vec<&QueueJobRecord> =
        jobs.iter().filter(|job| job.state == "pending").collect();
    pending.sort_by_key(|job| {
        (
            QUEUE_JOB_TYPE_ORDER
                .iter()
                .position(|job_type| *job_type == job.job_type)
                .unwrap_or(QUEUE_JOB_TYPE_ORDER.len()),
            queue_job_lane_rank(job.rank_tickets.as_deref(), ticket_ranks),
            job.queued_at.clone(),
            job.id.clone(),
        )
    });
    pending.into_iter().map(|job| job.id.clone()).collect()
}

/// Whole-unit duration for the phone: "40s", "5m", "1h 20m" (sm#1609).
pub fn queue_short_duration(seconds: i64) -> String {
    let seconds = seconds.max(0);
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m", seconds / 60),
        _ if seconds % 3600 < 60 => format!("{}h", seconds / 3600),
        _ => format!("{}h {}m", seconds / 3600, seconds % 3600 / 60),
    }
}

pub fn parse_queue_timestamp(value: &str) -> Option<OffsetDateTime> {
    parse_queue_datetime(value)
}

/// Why the queue, not the job, ended a job, with one line for the Queue
/// page's "stopped" section; `None` for states that section leaves out.
pub fn queue_job_ended_reason(job: &QueueJobRecord) -> Option<(&'static str, String)> {
    let elapsed = || {
        let start = parse_queue_datetime(&job.queued_at)?;
        let end = parse_queue_datetime(job.finished_at.as_deref()?)?;
        Some((end - start).whole_seconds())
    };
    let detail_bytes = |key: &str| {
        job.termination_detail
            .as_ref()
            .and_then(|detail| detail.get(key))
            .and_then(JsonValue::as_i64)
    };
    Some(match job.state.as_str() {
        "displaced" => (
            "displaced",
            "Stopped to make room for a perf run; not restarted".to_owned(),
        ),
        "host_restart" => (
            "host_restart",
            "Stopped: the Mac restarted while it ran; not restarted".to_owned(),
        ),
        "wait_expired" => (
            "gave_up",
            elapsed().map_or_else(
                || "Never started; gave up".to_owned(),
                |seconds| {
                    format!(
                        "Never started; gave up after {}",
                        queue_short_duration(seconds)
                    )
                },
            ),
        ),
        "memory_exceeded" => {
            let cause = job
                .termination_detail
                .as_ref()
                .and_then(|detail| detail.get("cause"))
                .and_then(JsonValue::as_str);
            let text = match cause {
                Some(MEMORY_GUARD_HOST_PRESSURE) => {
                    (match (
                        detail_bytes("host_available_bytes"),
                        detail_bytes("effective_reserve_bytes"),
                    ) {
                        (Some(available), Some(reserve)) => format!(
                            "Stopped: the machine ran low on memory ({} free, {} reserve)",
                            memory_amount_text(available),
                            memory_amount_text(reserve)
                        ),
                        _ => "Stopped: the machine ran low on memory".to_owned(),
                    }) + &job
                        .termination_detail
                        .as_ref()
                        .and_then(outside_process_text)
                        .map_or_else(String::new, |outside| {
                            format!("; largest process outside the queue: {outside}")
                        })
                }
                Some(MEMORY_GUARD_HOST_UNAVAILABLE) => {
                    "Stopped: the machine's free memory could not be read".to_owned()
                }
                Some(MEMORY_GUARD_BUDGET_MISSING) => {
                    "Stopped: it declared no memory budget".to_owned()
                }
                Some(MEMORY_GUARD_JOB_OVER_BUDGET) | None => match (
                    detail_bytes("process_group_rss_bytes"),
                    detail_bytes("memory_limit_bytes"),
                ) {
                    (Some(rss), Some(limit)) if cause.is_some() => format!(
                        "Stopped: used {} against its {} memory limit",
                        memory_amount_text(rss),
                        memory_amount_text(limit)
                    ),
                    _ => "Stopped: over its memory limit".to_owned(),
                },
                Some(_) => "Stopped by the memory guard".to_owned(),
            };
            ("over_memory", text)
        }
        "process_limit_exceeded" => (
            "over_process_limit",
            match (job.peak_process_count, job.process_limit) {
                (Some(peak), Some(limit)) => {
                    format!("Stopped: over its process limit ({peak} of {limit})")
                }
                _ => "Stopped: over its process limit".to_owned(),
            },
        ),
        "timed_out" => (
            "timed_out",
            format!(
                "Stopped: ran past its {} limit",
                queue_short_duration(job.timeout_seconds)
            ),
        ),
        // A shell job ends only by stopping or finishing; a cancel is a stop
        // the owner or agent asked for, so it belongs in the ended feed.
        "cancelled" if job.job_type == shell::SHELL_JOB_TYPE => (
            "stopped",
            match job
                .termination_detail
                .as_ref()
                .and_then(|detail| detail.get("cancelled_by"))
                .and_then(JsonValue::as_str)
                .filter(|by| !by.trim().is_empty())
            {
                Some(by) => format!("Stopped by {by}"),
                None => "Stopped: cancelled".to_owned(),
            },
        ),
        _ => return None,
    })
}

/// A pending or running job as the utilization recorder sees it (sm#1609).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveQueueJob {
    pub started_at: Option<String>,
    pub log_path: Option<String>,
    pub log_notice_bytes: i64,
    pub id: String,
    pub job_type: String,
    pub state: String,
    pub holding_reason: Option<String>,
    pub process_group_id: Option<i64>,
}

/// Read every pending and running job while holding the admission lock, so a
/// sample never sees a pass half-way (a pass clears every hold reason first).
pub fn active_queue_jobs_for_sampling(db_path: &Path) -> Result<Vec<ActiveQueueJob>> {
    if !db_path.exists() {
        return Ok(Vec::new());
    }
    let conn = open_queue_jobs_connection(db_path)?;
    let _admission_guard = QUEUE_ADMISSION_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut statement = conn.prepare(
        r#"
        SELECT id, type, state, holding_reason, process_group_id, started_at, log_path, quiet_log_bytes
        FROM queue_jobs
        WHERE state IN ('pending', 'running')
        ORDER BY queued_at, id
        "#,
    )?;
    let rows = statement.query_map([], |row| {
        Ok(ActiveQueueJob {
            id: row.get(0)?,
            job_type: row.get(1)?,
            state: row.get(2)?,
            holding_reason: row.get(3)?,
            process_group_id: row.get(4)?,
            started_at: row.get(5)?,
            log_path: row.get(6)?,
            log_notice_bytes: row.get(7)?,
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
}
const PERF_MEMORY_SAMPLE_INTERVAL: StdDuration = StdDuration::from_millis(250);
#[cfg(target_os = "macos")]
const MACOS_MEMORY_RESERVE_BYTES: i64 = 8 * 1024 * 1024 * 1024;
#[cfg(any(target_os = "macos", test))]
/// `kern.memorystatus_vm_pressure_level` at warn; critical is 4.
const MACOS_PRESSURE_WARN: i64 = 2;
const MACOS_PRESSURE_CRITICAL: i64 = 4;
#[cfg(any(target_os = "macos", test))]
/// Under warn or critical pressure the reserve rises to this share of
/// physical memory (sm#2053). The kernel kills processes when its compressor
/// fills, which on 2026-10-07 happened with 32 GiB still outside "Memory
/// Used", and warn can linger for hours after the load is gone with over
/// 90 GiB outside it; a quarter of memory separates the two.
const MACOS_PRESSURE_RESERVE_DIVISOR: i64 = 4;

fn next_admissible_queue_job_id_conn(
    conn: &Connection,
    jobs: &[QueueJobRuntimeRecord],
    admission_policy: QueueAdmissionPolicy,
    summary: &mut QueueAdmissionSummary,
) -> Result<Option<String>> {
    // Measured at most once per pass: it lists every process.
    let mut committed: Option<i64> = None;
    summary.memory_shortfall = None;
    for job_type in QUEUE_JOB_TYPE_ORDER {
        if oldest_pending_queue_job(jobs, job_type).is_none() {
            continue;
        }
        if (!own_budget(job_type)
            && running_queue_job_count(jobs, None) as i64 >= admission_policy.max_running_jobs)
            || running_queue_job_count(jobs, Some(job_type))
                >= admission_policy.max_concurrent_jobs(job_type)
        {
            // Hold every queued job of the type, not only the oldest: an
            // unmarked job reports no reason and expires as not_admitted (sm#1600).
            for pending in jobs
                .iter()
                .filter(|job| job.state == "pending" && job.job_type == job_type)
            {
                summary.held += mark_pending_queue_jobs_holding_conn(
                    conn,
                    Some(&pending.id),
                    "concurrency_cap",
                )?;
            }
            continue;
        }
        let job = if job_type == "perf" {
            let mut ready = None;
            for pending in pending_queue_jobs_in_order(jobs, "perf") {
                if let Some(reason) = perf_resource_hold_reason(pending, admission_policy) {
                    summary.held +=
                        mark_pending_queue_jobs_holding_conn(conn, Some(&pending.id), reason)?;
                    summary.retry_after_seconds =
                        Some(admission_policy.resource_retry_interval_seconds);
                } else {
                    ready = Some(pending);
                    break;
                }
            }
            let Some(job) = ready else { continue };
            job
        } else {
            // A declared budget must fit beside what running jobs declared
            // and have not used yet, or a job growing within its budget is
            // the one the host memory guard stops later (sm#2507). A job that
            // does not fit waits under its own reason while later jobs that
            // fit start; its --max-wait bounds the wait. Unknown host memory
            // does not hold work.
            let mut ready = None;
            for pending in pending_queue_jobs_in_order(jobs, job_type) {
                let shortfall = match (
                    pending.memory_bytes.filter(|budget| *budget > 0),
                    host_memory_capacity(),
                ) {
                    (Some(budget), Some((_, available))) => {
                        let committed = *committed
                            .get_or_insert_with(|| running_unused_memory_commitments(jobs));
                        committed_memory_shortfall(
                            budget,
                            committed,
                            effective_memory_reserve_bytes(admission_policy.memory_min_free_bytes),
                            available,
                        )
                    }
                    _ => None,
                };
                let Some(shortfall) = shortfall else {
                    ready = Some(pending);
                    break;
                };
                summary.held += mark_pending_queue_jobs_holding_conn(
                    conn,
                    Some(&pending.id),
                    "memory_pressure",
                )?;
                summary.retry_after_seconds =
                    Some(admission_policy.resource_retry_interval_seconds);
                if summary
                    .memory_shortfall
                    .as_ref()
                    .is_none_or(|(_, least)| shortfall < *least)
                {
                    summary.memory_shortfall = Some((pending.label.clone(), shortfall));
                }
            }
            let Some(job) = ready else { continue };
            job
        };
        if job_type == "perf" && perf_cooldown_active(jobs, admission_policy) {
            summary.held +=
                mark_pending_queue_jobs_holding_conn(conn, Some(&job.id), "perf_cooldown")?;
            if let Some(remaining) = perf_cooldown_remaining_seconds(jobs, admission_policy) {
                summary.retry_after_seconds = Some(
                    summary
                        .retry_after_seconds
                        .map_or(remaining, |current| current.min(remaining)),
                );
            }
            continue;
        }
        if job_type == "perf" && queue_job_displacement_in_progress(jobs) {
            summary.held +=
                mark_pending_queue_jobs_holding_conn(conn, Some(&job.id), "awaiting_displacement")?;
            continue;
        }
        if job_type == "perf" && perf_blocked_by_tests_after_perf(jobs) {
            summary.held +=
                mark_pending_queue_jobs_holding_conn(conn, Some(&job.id), "awaiting_tests")?;
            continue;
        }
        return Ok(Some(job.id.clone()));
    }
    Ok(None)
}

fn perf_resource_hold_reason(
    job: &QueueJobRuntimeRecord,
    admission_policy: QueueAdmissionPolicy,
) -> Option<&'static str> {
    let valid_budget = job.timeout_seconds > 0
        && job
            .cpu_percent
            .is_some_and(|value| (1..=100).contains(&value))
        && job.gpu_percent.unwrap_or(0) <= 100
        && job.memory_bytes.is_some_and(|value| value > 0);
    if !valid_budget {
        return Some("resource_budget_missing");
    }
    let memory_budget = job.memory_bytes.expect("validated perf memory budget");
    let has_safe_headroom = host_memory_capacity().is_some_and(|capacity| {
        perf_memory_headroom_is_safe(
            memory_budget,
            admission_policy.memory_min_free_bytes,
            capacity,
        )
    });
    (!has_safe_headroom).then_some("memory_pressure")
}

#[cfg(test)]
thread_local! {
    /// Stands in for the host's (total, available) memory in this test thread.
    static TEST_HOST_MEMORY: std::cell::Cell<Option<(i64, i64)>> = const { std::cell::Cell::new(None) };
    /// Stands in for the host's (pressure level, total memory) in this test thread.
    static TEST_HOST_PRESSURE: std::cell::Cell<Option<(i64, i64)>> = const { std::cell::Cell::new(None) };
}

pub(crate) fn host_memory_capacity() -> Option<(i64, i64)> {
    #[cfg(test)]
    if let Some(capacity) = TEST_HOST_MEMORY.with(std::cell::Cell::get) {
        return Some(capacity);
    }
    // Physical memory less Activity Monitor's "Memory Used". The kernel's
    // free percentage counts inactive app pages as free, and read over a third free
    // while the kernel was killing processes on 2026-10-07 (sm#2053).
    #[cfg(target_os = "macos")]
    {
        use crate::utilization::{mac, memory_used_bytes};
        let total = mac::sysctl_i64("hw.memsize")?;
        let used = memory_used_bytes(total, &mac::vm_pages()?)?;
        return Some((total, total - used));
    }
    #[cfg(target_os = "linux")]
    {
        let text = fs::read_to_string("/proc/meminfo").ok()?;
        return parse_linux_meminfo(&text);
    }
    #[allow(unreachable_code)]
    None
}

fn host_below_memory_reserve(admission_policy: QueueAdmissionPolicy) -> bool {
    let reserve = effective_memory_reserve_bytes(admission_policy.memory_min_free_bytes);
    host_memory_capacity().is_some_and(|(_, available)| available < reserve)
}

#[cfg(test)]
thread_local! {
    /// Stands in for running jobs' measured memory by process group in this test thread.
    static TEST_JOB_MEMORY: std::cell::RefCell<Option<HashMap<i64, i64>>> = const { std::cell::RefCell::new(None) };
}

/// Measured memory of each running job's process tree, by process group.
fn running_job_memory(pgids: &[i64]) -> HashMap<i64, i64> {
    #[cfg(test)]
    if let Some(memory) = TEST_JOB_MEMORY.with(|memory| memory.borrow().clone()) {
        return memory;
    }
    process_listing().map_or_else(HashMap::new, |listing| {
        job_memory_by_process_group(&listing, pgids, job_process_footprint)
    })
}

/// Memory running jobs declared but do not use yet: each budget less the
/// job's measured footprint, never below zero. A job whose memory cannot be
/// measured counts its whole budget. Admission keeps this free so a job
/// growing within its budget is not squeezed by work started after it (sm#2507).
fn unused_memory_commitments(
    running: impl IntoIterator<Item = (Option<i64>, Option<i64>)>,
    memory_by_pgid: &HashMap<i64, i64>,
) -> i64 {
    running
        .into_iter()
        .filter_map(|(budget, pgid)| {
            let budget = budget.filter(|budget| *budget > 0)?;
            let used = pgid
                .and_then(|pgid| memory_by_pgid.get(&pgid))
                .copied()
                .unwrap_or(0);
            Some(budget.saturating_sub(used).max(0))
        })
        .fold(0i64, i64::saturating_add)
}

/// Unused budgets of the running jobs in `jobs`, measured now.
fn running_unused_memory_commitments(jobs: &[QueueJobRuntimeRecord]) -> i64 {
    let running: Vec<_> = jobs
        .iter()
        .filter(|job| job.state == "running" && job.memory_bytes.is_some_and(|b| b > 0))
        .map(|job| (job.memory_bytes, job.process_group_id.or(job.pid)))
        .collect();
    if running.is_empty() {
        return 0;
    }
    let pgids: Vec<i64> = running.iter().filter_map(|(_, pgid)| *pgid).collect();
    unused_memory_commitments(running, &running_job_memory(&pgids))
}

/// How many bytes a job declaring `budget` lacks to fit in `available` beside
/// the memory running jobs are still owed and the safety reserve; `None` when
/// it fits.
fn committed_memory_shortfall(
    budget: i64,
    committed: i64,
    reserve: i64,
    available: i64,
) -> Option<i64> {
    let required = budget.saturating_add(committed).saturating_add(reserve);
    (required > available).then(|| required.saturating_sub(available))
}

fn perf_memory_headroom_is_safe(
    memory_budget: i64,
    configured_reserve: i64,
    (_total, available): (i64, i64),
) -> bool {
    let reserve = effective_memory_reserve_bytes(configured_reserve);
    memory_budget
        .checked_add(reserve)
        .is_some_and(|required| available >= required)
}

pub(crate) fn effective_memory_reserve_bytes(configured_reserve: i64) -> i64 {
    #[cfg(target_os = "macos")]
    {
        pressure_memory_reserve_bytes(
            configured_reserve.max(MACOS_MEMORY_RESERVE_BYTES),
            host_memory_pressure(),
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        configured_reserve
    }
}

/// The kernel's (pressure level, physical memory), when it reports them.
#[cfg(any(target_os = "macos", test))]
fn host_memory_pressure() -> Option<(i64, i64)> {
    #[cfg(test)]
    {
        TEST_HOST_PRESSURE.with(std::cell::Cell::get)
    }
    #[cfg(all(target_os = "macos", not(test)))]
    {
        use crate::utilization::mac::sysctl_i64;
        Some((
            sysctl_i64("kern.memorystatus_vm_pressure_level")?,
            sysctl_i64("hw.memsize")?,
        ))
    }
}

/// Whether the kernel reports critical memory pressure, the only time the
/// host memory guard may stop a pinned job.
fn host_pressure_critical() -> bool {
    #[cfg(any(target_os = "macos", test))]
    {
        host_memory_pressure().is_some_and(|(level, _)| level >= MACOS_PRESSURE_CRITICAL)
    }
    #[cfg(not(any(target_os = "macos", test)))]
    {
        false
    }
}

/// `reserve`, raised to a share of physical memory while the kernel reports
/// warn or critical pressure.
#[cfg(any(target_os = "macos", test))]
fn pressure_memory_reserve_bytes(reserve: i64, pressure: Option<(i64, i64)>) -> i64 {
    match pressure {
        Some((level, total)) if level >= MACOS_PRESSURE_WARN => {
            reserve.max(total / MACOS_PRESSURE_RESERVE_DIVISOR)
        }
        _ => reserve,
    }
}

#[cfg(target_os = "linux")]
fn parse_linux_meminfo(text: &str) -> Option<(i64, i64)> {
    let kib = |name: &str| {
        text.lines()
            .find(|line| line.starts_with(name))?
            .split_whitespace()
            .nth(1)?
            .parse::<i64>()
            .ok()
    };
    Some((
        kib("MemTotal:")?.checked_mul(1024)?,
        kib("MemAvailable:")?.checked_mul(1024)?,
    ))
}

fn perf_has_finite_blockers(jobs: &[QueueJobRuntimeRecord]) -> bool {
    jobs.iter()
        .any(|job| job.holds_slot() && matches!(job.job_type.as_str(), "tests" | "review"))
}

/// A running job is being displaced, or is a background job sm is already
/// stopping for another reason (a cancel): perf waits for either, and the
/// cancel keeps its own terminal state.
fn queue_job_displacement_in_progress(jobs: &[QueueJobRuntimeRecord]) -> bool {
    jobs.iter().any(|job| {
        job.state == "running"
            && (job.holding_reason.as_deref() == Some("displacing")
                || (job.job_type == "background" && job.stop_requested_at.is_some()))
    })
}

fn displace_background_for_perf_conn(
    conn: &Connection,
    jobs: &[QueueJobRuntimeRecord],
    message_queue_db_path: &Path,
    cancel_grace_seconds: u64,
    admission_policy: QueueAdmissionPolicy,
) -> Result<bool> {
    if oldest_pending_queue_job(jobs, "perf").is_none() {
        return Ok(false);
    }
    if running_queue_job_count(jobs, Some("perf")) >= admission_policy.max_concurrent_jobs("perf") {
        return Ok(false);
    }
    if perf_cooldown_active(jobs, admission_policy) || perf_blocked_by_tests_after_perf(jobs) {
        return Ok(false);
    }
    if perf_has_finite_blockers(jobs) {
        return Ok(false);
    }
    // One displacement at a time; the perf job is held until it ends.
    if queue_job_displacement_in_progress(jobs) {
        return Ok(false);
    }
    let pinned = pinned_queue_jobs_conn(conn)?;
    let Some(background) = jobs
        .iter()
        // The owner started a forced run, or pinned one, on purpose; perf
        // waits instead.
        .filter(|job| {
            job.holds_slot()
                && job.job_type == "background"
                && job.owner_forced_at.is_none()
                && !pinned.contains_key(&job.id)
        })
        .min_by_key(|job| (job.started_at.as_deref().unwrap_or(&job.queued_at), &job.id))
        .cloned()
    else {
        return Ok(false);
    };
    mark_queue_job_displacing_conn(conn, &background.id)?;
    let mut background = background;
    background.holding_reason = Some("displacing".to_owned());
    // Admission waits no longer than the server's grace. A job with a longer
    // stop grace keeps stopping; its watcher finishes it as displaced and
    // admits again. Returning true makes admission re-read the queue, which
    // now shows the displacement and holds the perf job (sm#2146).
    if !stop_queue_job_and_wait_conn(
        conn,
        &background,
        cancel_grace_seconds,
        None,
        Some(StdDuration::from_secs(
            cancel_grace_seconds.saturating_add(5),
        )),
    )? {
        return Ok(true);
    }
    let background = get_queue_job_runtime_conn(conn, &background.id)?.unwrap_or(background);
    let exit_code = read_exit_code(background.exit_code_path.as_deref());
    finish_queue_job_conn(
        conn,
        &background,
        "displaced",
        exit_code,
        Some(message_queue_db_path),
    )?;
    Ok(true)
}

/// The job admission takes next within a type: the highest-ranked board
/// lane first, then the oldest (sm board, appendix H2).
fn oldest_pending_queue_job<'a>(
    jobs: &'a [QueueJobRuntimeRecord],
    job_type: &str,
) -> Option<&'a QueueJobRuntimeRecord> {
    pending_queue_jobs_in_order(jobs, job_type)
        .into_iter()
        .next()
}

fn pending_queue_jobs_in_order<'a>(
    jobs: &'a [QueueJobRuntimeRecord],
    job_type: &str,
) -> Vec<&'a QueueJobRuntimeRecord> {
    let mut pending: Vec<_> = jobs
        .iter()
        .filter(|job| job.state == "pending" && job.job_type == job_type)
        .collect();
    pending.sort_by_key(|job| (job.lane_rank, &job.queued_at, &job.id));
    pending
}

/// Each board ticket's lane rank, from the claims database. A board that
/// can't be read ranks nothing, so the queue runs in arrival order.
pub fn queue_ticket_ranks(claims_db_path: &Path) -> BTreeMap<(String, i64), i64> {
    match crate::board::BoardStore::new(claims_db_path.to_path_buf()).ticket_ranks() {
        Ok(ranks) => ranks
            .into_iter()
            .map(|(ticket, rank)| (ticket, rank.rank))
            .collect(),
        Err(error) => {
            eprintln!("queue admission: board ranks unreadable: {error:#}");
            BTreeMap::new()
        }
    }
}

/// A job's lane rank: the best rank among its tickets, `i64::MAX` without one.
pub fn queue_job_lane_rank(
    tickets: Option<&[(String, i64)]>,
    ticket_ranks: &BTreeMap<(String, i64), i64>,
) -> i64 {
    tickets
        .into_iter()
        .flatten()
        .filter_map(|ticket| ticket_ranks.get(ticket).copied())
        .min()
        .unwrap_or(i64::MAX)
}

fn ranked_queue_job_runtime_records_conn(
    conn: &Connection,
    ticket_ranks: &BTreeMap<(String, i64), i64>,
    admission_policy: QueueAdmissionPolicy,
) -> Result<Vec<QueueJobRuntimeRecord>> {
    let mut jobs = admission_runtime_records_conn(conn, admission_policy)?;
    for job in &mut jobs {
        job.lane_rank = queue_job_lane_rank(job.rank_tickets.as_deref(), ticket_ranks);
    }
    Ok(jobs)
}

fn running_queue_job_count(jobs: &[QueueJobRuntimeRecord], job_type: Option<&str>) -> usize {
    jobs.iter()
        .filter(|job| {
            job.holds_slot()
                && match job_type {
                    Some(expected) => job.job_type == expected,
                    // Review runs on its own budget; shell jobs were found
                    // already running and take no slot (sm#2412).
                    None => !own_budget(&job.job_type) && job.job_type != shell::SHELL_JOB_TYPE,
                }
        })
        .count()
}

impl QueueAdmissionPolicy {
    fn max_concurrent_jobs(self, job_type: &str) -> usize {
        match job_type {
            "tests" => self.tests_max_concurrent,
            "perf" => self.perf_max_concurrent,
            "background" => self.background_max_concurrent,
            "service" => self.service_max_concurrent,
            "review" => self.review_max_concurrent,
            PACER_JOB_TYPE => PACER_MAX_CONCURRENT,
            _ => 1,
        }
    }
}

fn mark_pending_queue_jobs_holding_conn(
    conn: &Connection,
    job_id: Option<&str>,
    reason: &str,
) -> Result<usize> {
    let updated = if let Some(job_id) = job_id {
        conn.execute(
            r#"
            UPDATE queue_jobs
            SET holding_reason = ?2
            WHERE id = ?1 AND state = 'pending' AND COALESCE(holding_reason, '') != ?2
            "#,
            params![job_id, reason],
        )?
    } else {
        conn.execute(
            r#"
            UPDATE queue_jobs
            SET holding_reason = ?1
            WHERE state = 'pending' AND COALESCE(holding_reason, '') != ?1
            "#,
            params![reason],
        )?
    };
    Ok(updated)
}

/// Hold for a job that declares artifacts while the artifact store cannot be
/// read or written (for example, a backup holds its write lock).
pub const ARTIFACT_STORE_HOLD: &str = "artifact_store_unavailable";
/// Hold for a pending job the scheduler could not evaluate because its pass
/// failed.
pub const SCHEDULER_ERROR_HOLD: &str = "scheduler_error";
const ARTIFACT_STORE_RETRY_SECONDS: u64 = 30;

fn pending_artifact_queue_job_ids_conn(conn: &Connection) -> Result<BTreeSet<String>> {
    let mut statement = conn.prepare(
        "SELECT j.id FROM queue_jobs j JOIN queue_artifact_submissions s ON s.job_id = j.id WHERE j.state = 'pending'",
    )?;
    let ids = statement
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ids)
}

/// Holds `ids` under `cause` and records the error on each job, so status and
/// the give-up wake can say what blocked it and since when. `since` survives
/// repeated passes that fail the same way.
fn hold_for_scheduler_error_conn(
    conn: &Connection,
    ids: &BTreeSet<String>,
    cause: &str,
    error: &anyhow::Error,
) -> Result<usize> {
    let text: String = format!("{error:#}").chars().take(500).collect();
    let now = now_rfc3339();
    let mut held = 0;
    for id in ids {
        held += conn.execute(
            r#"
            UPDATE queue_jobs
            SET holding_reason = ?2,
                termination_detail_json = json_object(
                    'cause', ?2,
                    'error', ?3,
                    'since', CASE
                        WHEN json_extract(termination_detail_json, '$.cause') = ?2
                        THEN COALESCE(json_extract(termination_detail_json, '$.since'), ?4)
                        ELSE ?4
                    END
                )
            WHERE id = ?1 AND state = 'pending'
            "#,
            params![id, cause, text, now],
        )?;
    }
    Ok(held)
}

/// After a failed pass, names the failure on every pending job the pass left
/// without a reason. Best effort: the queue database itself may be the
/// failure.
fn hold_unexplained_pending_jobs_for_scheduler_error(state_dir: &Path, error: &anyhow::Error) {
    let result = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).and_then(|conn| {
        let ids = {
            let mut statement = conn.prepare(
                "SELECT id FROM queue_jobs WHERE state = 'pending' AND holding_reason IS NULL",
            )?;
            let ids = statement
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<BTreeSet<String>>>()?;
            ids
        };
        hold_for_scheduler_error_conn(&conn, &ids, SCHEDULER_ERROR_HOLD, error)
    });
    if let Err(hold_error) = result {
        eprintln!("queue scheduler error not recorded on pending jobs: {hold_error:#}");
    }
}

/// One-line account of what kept a job from starting, from the detail the
/// scheduler recorded on it. `None` when nothing was recorded.
pub fn queue_wait_blocker_text(detail: &JsonValue) -> Option<String> {
    let since = detail["since"]
        .as_str()
        .map(|since| format!(" since {since}"))
        .unwrap_or_default();
    let error = detail["error"].as_str().unwrap_or("unknown error");
    match detail["cause"].as_str()? {
        "concurrency_cap" => Some(concurrency_cap_wait_text(detail)),
        ARTIFACT_STORE_HOLD => Some(format!(
            "artifact store was unavailable{since} ({error}); this job declares artifacts, so it could not start"
        )),
        SCHEDULER_ERROR_HOLD => Some(format!(
            "scheduler could not evaluate this job{since} ({error})"
        )),
        "memory_pressure" => {
            let amount = |key: &str| detail[key].as_i64().map(memory_amount_text);
            let committed = amount("unused_commitments_bytes")
                .map(|committed| {
                    format!(" + {committed} that running jobs declared and have not used yet")
                })
                .unwrap_or_default();
            Some(format!(
                "host had {} available at {} against {} required ({} job budget{committed} + {} safety reserve)",
                amount("available_bytes").unwrap_or_else(|| "unknown".to_owned()),
                detail["sampled_at"].as_str().unwrap_or("the deadline"),
                amount("required_bytes")?,
                amount("memory_budget_bytes")?,
                amount("safety_reserve_bytes")?,
            ))
        }
        _ => None,
    }
}

fn mark_pending_queue_jobs_behind_running_perf_conn(
    conn: &Connection,
    jobs: &[QueueJobRuntimeRecord],
    admission_policy: QueueAdmissionPolicy,
) -> Result<usize> {
    let mut updated = 0;
    for job in jobs.iter().filter(|job| job.state == "pending") {
        let reason = if job.job_type == "perf" {
            perf_resource_hold_reason(job, admission_policy).unwrap_or("perf_running")
        } else {
            "perf_running"
        };
        updated += mark_pending_queue_jobs_holding_conn(conn, Some(&job.id), reason)?;
    }
    Ok(updated)
}

fn perf_cooldown_active(
    jobs: &[QueueJobRuntimeRecord],
    admission_policy: QueueAdmissionPolicy,
) -> bool {
    perf_cooldown_remaining_seconds(jobs, admission_policy).is_some()
}

fn perf_cooldown_remaining_seconds(
    jobs: &[QueueJobRuntimeRecord],
    admission_policy: QueueAdmissionPolicy,
) -> Option<u64> {
    if admission_policy.perf_cooldown_seconds <= 0 {
        return None;
    }
    let now = OffsetDateTime::now_utc();
    jobs.iter()
        .filter(|job| matches!(job.job_type.as_str(), "perf" | "tests"))
        .filter_map(|job| {
            let elapsed = queue_elapsed_since(job.finished_at.as_deref()?, now)?;
            if elapsed < 0 || elapsed >= admission_policy.perf_cooldown_seconds {
                return None;
            }
            let remaining: u64 = (admission_policy.perf_cooldown_seconds - elapsed)
                .try_into()
                .ok()?;
            Some(remaining.max(1))
        })
        .max()
}

fn perf_blocked_by_tests_after_perf(jobs: &[QueueJobRuntimeRecord]) -> bool {
    let now = OffsetDateTime::now_utc();
    let latest = jobs
        .iter()
        .filter(|job| matches!(job.job_type.as_str(), "perf" | "tests"))
        .filter_map(|job| {
            let finished_at = job.finished_at.as_deref()?;
            let elapsed = queue_elapsed_since(finished_at, now)?;
            if elapsed < 0 {
                return None;
            }
            Some((elapsed, job.job_type.as_str()))
        })
        .min_by_key(|(elapsed, _)| *elapsed);
    matches!(latest, Some((_, "perf")))
        && jobs
            .iter()
            .any(|job| job.job_type == "tests" && (job.state == "pending" || job.holds_slot()))
}

enum QueueChild {
    Hosted(Child),
    #[cfg(target_os = "macos")]
    Local(crate::local_sockets::launch::RegisteredChild),
    #[cfg(target_os = "macos")]
    DurableLocal(crate::local_wall::owner::RemoteChild),
}
impl QueueChild {
    fn id(&self) -> u32 {
        match self {
            Self::Hosted(c) => c.id(),
            #[cfg(target_os = "macos")]
            Self::Local(c) => c.id(),
            #[cfg(target_os = "macos")]
            Self::DurableLocal(c) => c.id(),
        }
    }
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match self {
            Self::Hosted(c) => c.try_wait(),
            #[cfg(target_os = "macos")]
            Self::Local(c) => c.try_wait(),
            #[cfg(target_os = "macos")]
            Self::DurableLocal(c) => c.try_wait(),
        }
    }
    #[cfg(test)]
    fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        match self {
            Self::Hosted(c) => c.wait(),
            #[cfg(target_os = "macos")]
            Self::Local(c) => c.wait(),
            #[cfg(target_os = "macos")]
            Self::DurableLocal(c) => c.wait(),
        }
    }
}

fn local_wall_waits_for_restoration(job: &QueueJobRuntimeRecord, state_dir: &Path) -> bool {
    match (&job.local_agent_id, &job.local_binding_json) {
        (Some(agent), Some(binding)) => matches!(
            local_wall::admission_ready(state_dir, agent, binding),
            Ok(false)
        ),
        _ => false,
    }
}

fn spawn_queue_job_process(
    job: &QueueJobRuntimeRecord,
    process_ceiling: Option<u64>,
    state_dir: &Path,
) -> Result<QueueChild> {
    let wrapper_path = job
        .wrapper_path
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .context("queue job has no wrapper path")?;
    let log_path = job
        .log_path
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .context("queue job has no log path")?;
    if let Some(parent) = Path::new(log_path).parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create queue log dir {}", parent.display()))?;
    }
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .with_context(|| format!("failed to open queue job log {log_path}"))?;
    let stderr = log
        .try_clone()
        .with_context(|| format!("failed to clone queue job log {log_path}"))?;
    match (&job.local_agent_id, &job.local_binding_json) {
        (Some(agent), Some(binding)) => {
            return local_wall::spawn(state_dir, agent, binding, (log, stderr, process_ceiling))
        }
        (None, None) => {}
        _ => bail!("incomplete local queue binding"),
    }
    let mut command = Command::new("/bin/zsh");
    command
        .arg(wrapper_path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(stderr))
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
    #[cfg(unix)]
    {
        #[cfg(test)]
        let already_confined = std::env::var_os("SM_TEST_FD_PROBE").is_some();
        #[cfg(not(test))]
        let already_confined = false;
        if !already_confined {
            command.process_group(0);
        }
        if job.job_type != "perf" {
            // SAFETY: setpriority touches only this child before exec. Failure
            // leaves the inherited priority and must not prevent the job.
            unsafe {
                command.pre_exec(|| {
                    libc::setpriority(libc::PRIO_PROCESS, 0, 10);
                    Ok(())
                });
            }
        }
        if let Some(ceiling) = process_ceiling {
            // SAFETY: setrlimit(2) is async-signal-safe and touches no parent
            // state. Lowering a limit cannot fail for a value at or below the
            // current soft limit, so an error only leaves the job uncapped.
            let limit = libc::rlimit {
                rlim_cur: ceiling,
                rlim_max: ceiling,
            };
            unsafe {
                command.pre_exec(move || {
                    libc::setrlimit(libc::RLIMIT_NPROC, &limit);
                    Ok(())
                });
            }
        }
    }
    command
        .spawn()
        .with_context(|| format!("failed to start queue job {}", job.id))
        .map(QueueChild::Hosted)
}

#[allow(clippy::too_many_arguments)] // the monitor thread takes each owned job input separately
fn monitor_queue_job_completion(
    state_dir: PathBuf,
    message_queue_db_path: PathBuf,
    job_id: String,
    mut child: QueueChild,
    timeout_seconds: i64,
    memory_bytes: Option<i64>,
    process_limit: Option<i64>,
    cancel_grace_seconds: u64,
    admission_policy: QueueAdmissionPolicy,
    shutdown: crate::handover::Shutdown,
) {
    let started = Instant::now();
    let mut process_guard = ProcessGuard::new(process_limit);
    let timeout = (timeout_seconds > 0).then(|| StdDuration::from_secs(timeout_seconds as u64));
    let pgid = i64::from(child.id());
    let mut next_artifact_check = Instant::now();
    let mut next_memory_check = Instant::now();
    let mut failed_memory_samples = 0u8;
    loop {
        if shutdown.is_stopped() {
            return;
        }
        if Instant::now() >= next_artifact_check {
            if let Err(error) = open_queue_jobs_connection(&state_dir.join("queue_runner.db"))
                .and_then(|conn| {
                    crate::managed_artifacts::queue::check_overrun(
                        &conn,
                        &job_id,
                        &message_queue_db_path,
                    )
                })
            {
                eprintln!("artifact overrun check deferred for {job_id}: {error:#}");
            }
            next_artifact_check = Instant::now() + StdDuration::from_secs(300);
        }
        let child_status = match child.try_wait() {
            Ok(status) => status,
            Err(_) => {
                terminate_process_group_with_grace(pgid, cancel_grace_seconds);
                finish_live_queue_job_until_recorded(
                    &state_dir,
                    &message_queue_db_path,
                    &job_id,
                    "failed",
                    None,
                    process_guard.peak(),
                    cancel_grace_seconds,
                    admission_policy,
                );
                return;
            }
        };
        let watch = watch_queue_job_stop_in_state_dir(&state_dir, &job_id, cancel_grace_seconds);
        if watch == QueueJobWatch::Cancelled {
            return;
        }
        if let Some(status) = child_status {
            if !process_group_exists(pgid) && watch != QueueJobWatch::EscapedAlive {
                let exit_code = status.code().map(i64::from);
                let state = if exit_code == Some(0) {
                    "succeeded"
                } else {
                    "failed"
                };
                finish_live_queue_job_until_recorded(
                    &state_dir,
                    &message_queue_db_path,
                    &job_id,
                    state,
                    exit_code,
                    process_guard.peak(),
                    cancel_grace_seconds,
                    admission_policy,
                );
                return;
            }
        }
        if timeout.is_some_and(|timeout| started.elapsed() >= timeout) {
            stop_live_queue_job_in_state_dir(&state_dir, &job_id, &mut child, cancel_grace_seconds);
            let exit_code = read_queue_job_exit_code_from_state_dir(&state_dir, &job_id);
            finish_live_queue_job_until_recorded(
                &state_dir,
                &message_queue_db_path,
                &job_id,
                "timed_out",
                exit_code,
                process_guard.peak(),
                cancel_grace_seconds,
                admission_policy,
            );
            return;
        }
        if let Some(trip) = process_guard.sample(pgid) {
            if let Err(error) =
                mark_queue_job_process_limit_terminating_in_state_dir(&state_dir, &job_id, &trip)
            {
                eprintln!("queue process guard could not record {job_id}: {error:#}");
            }
            terminate_child_process_group_with_grace(&mut child, pgid, cancel_grace_seconds);
            let exit_code = read_queue_job_exit_code_from_state_dir(&state_dir, &job_id);
            finish_live_queue_job_until_recorded(
                &state_dir,
                &message_queue_db_path,
                &job_id,
                "process_limit_exceeded",
                exit_code,
                process_guard.peak(),
                cancel_grace_seconds,
                admission_policy,
            );
            return;
        }
        process_guard.persist_peak(|peak| {
            record_queue_job_peak_processes_in_state_dir(&state_dir, &job_id, peak)
        });
        let memory_trip = memory_bytes.and_then(|limit| {
            if Instant::now() < next_memory_check {
                return None;
            }
            next_memory_check = Instant::now() + PERF_MEMORY_SAMPLE_INTERVAL;
            let rss = process_group_rss_bytes(pgid);
            let host = host_memory_capacity();
            perf_memory_sample_trip(
                limit,
                rss,
                host,
                admission_policy.memory_min_free_bytes,
                &mut failed_memory_samples,
            )
        });
        if let Some(trip) = memory_trip {
            if let Err(error) =
                mark_queue_job_memory_terminating_in_state_dir(&state_dir, &job_id, &trip)
            {
                eprintln!("queue perf memory guard could not record {job_id}: {error:#}");
            }
            terminate_child_process_group_with_grace(&mut child, pgid, cancel_grace_seconds);
            let exit_code = read_queue_job_exit_code_from_state_dir(&state_dir, &job_id);
            finish_live_queue_job_until_recorded(
                &state_dir,
                &message_queue_db_path,
                &job_id,
                "memory_exceeded",
                exit_code,
                process_guard.peak(),
                cancel_grace_seconds,
                admission_policy,
            );
            return;
        }
        thread::sleep(StdDuration::from_millis(100));
    }
}

// The job's processes are already gone when this runs, and no other watcher will
// record the outcome, so a transient database error is retried until it succeeds.
#[allow(clippy::too_many_arguments)] // each argument is a distinct field of the job outcome
fn finish_live_queue_job_until_recorded(
    state_dir: &Path,
    message_queue_db_path: &Path,
    job_id: &str,
    state: &str,
    exit_code: Option<i64>,
    peak_process_count: Option<i64>,
    cancel_grace_seconds: u64,
    admission_policy: QueueAdmissionPolicy,
) {
    // Best effort: the completion notice reads the peak from the row, and a
    // missed write only leaves the last throttled peak there.
    if let Some(peak) = peak_process_count {
        if let Err(error) = record_queue_job_peak_processes_in_state_dir(state_dir, job_id, peak) {
            eprintln!("queue job {job_id} could not record its peak process count: {error:#}");
        }
    }
    while let Err(error) = finish_queue_job_in_state_dir_if_running(
        state_dir,
        message_queue_db_path,
        job_id,
        state,
        exit_code,
        cancel_grace_seconds,
        admission_policy,
    ) {
        eprintln!("queue job {job_id} could not record {state}; retrying: {error:#}");
        thread::sleep(StdDuration::from_secs(1));
    }
}

fn process_group_rss_bytes(pgid: i64) -> Option<i64> {
    job_memory_by_process_group(&process_listing()?, &[pgid], job_process_footprint)
        .get(&pgid)
        .copied()
        .or(Some(0))
}

/// Every process: pid, parent pid, process group, resident KiB.
fn process_listing() -> Option<String> {
    let output = Command::new("ps")
        .args(["-axo", "pid=,ppid=,pgid=,rss="])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Physical footprint of one process on macOS: Activity Monitor's Memory
/// column. It counts Metal buffers such as MLX's cache, which RSS misses,
/// and leaves out shared file mappings, which RSS counts in full (sm#2053).
fn job_process_footprint(pid: i32) -> Option<i64> {
    #[cfg(target_os = "macos")]
    {
        crate::utilization::mac::phys_footprint(pid)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        None
    }
}

/// Memory of each job in `pgids`, from one [`process_listing`]: the job's
/// process group plus descendants that left it with `setsid`. Each process
/// counts `footprint`, or its resident bytes when that is unavailable.
fn job_memory_by_process_group(
    listing: &str,
    pgids: &[i64],
    footprint: impl Fn(i32) -> Option<i64>,
) -> HashMap<i64, i64> {
    let rows = parse_process_listing(listing);
    let mut totals = HashMap::new();
    for &pgid in pgids {
        let tree = job_process_tree(&rows, pgid);
        if tree.is_empty() {
            continue;
        }
        let total = tree
            .iter()
            .map(|(pid, _, _, rss_kib)| {
                footprint(*pid).unwrap_or_else(|| rss_kib.saturating_mul(1024))
            })
            .fold(0i64, i64::saturating_add);
        totals.insert(pgid, total);
    }
    totals
}

/// (pid, parent pid, process group, resident KiB) rows of a [`process_listing`].
fn parse_process_listing(listing: &str) -> Vec<(i32, i32, i64, i64)> {
    listing
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some((
                fields.next()?.parse().ok()?,
                fields.next()?.parse().ok()?,
                fields.next()?.parse().ok()?,
                fields.next()?.parse().ok()?,
            ))
        })
        .collect()
}

/// The rows of a job's processes: its process group, plus descendants that
/// left it with `setsid`.
fn job_process_tree(rows: &[(i32, i32, i64, i64)], pgid: i64) -> Vec<(i32, i32, i64, i64)> {
    let mut members: Vec<i32> = rows
        .iter()
        .filter(|(_, _, group, _)| *group == pgid)
        .map(|(pid, ..)| *pid)
        .collect();
    let mut next = 0;
    while next < members.len() {
        let parent = members[next];
        next += 1;
        for (pid, ppid, ..) in rows {
            if *ppid == parent && !members.contains(pid) {
                members.push(*pid);
            }
        }
    }
    rows.iter()
        .filter(|(pid, ..)| members.contains(pid))
        .copied()
        .collect()
}

/// Descendants of a job that left its process group with `setsid`. Taken
/// before the first signal: once their parent dies they are reparented and
/// can no longer be traced to the job (sm#2060).
fn escaped_job_processes(pgid: i64) -> Vec<i64> {
    let Some(listing) = process_listing() else {
        return Vec::new();
    };
    job_process_tree(&parse_process_listing(&listing), pgid)
        .into_iter()
        .filter(|(_, _, group, _)| *group != pgid)
        .map(|(pid, ..)| i64::from(pid))
        .collect()
}

fn signal_processes(pids: &[i64], force: bool) {
    let signal = if force {
        Signal::SIGKILL
    } else {
        Signal::SIGTERM
    };
    for pid in pids {
        if let Ok(pid) = i32::try_from(*pid) {
            if pid > 0 {
                let _ = kill(Pid::from_raw(pid), signal);
            }
        }
    }
}

/// The sample that made the perf memory guard stop a job. It is persisted
/// before termination so the completion can name the actual cause.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PerfMemoryGuardTrip {
    cause: &'static str,
    sampled_at: String,
    process_group_rss_bytes: Option<i64>,
    memory_limit_bytes: Option<i64>,
    host_available_bytes: Option<i64>,
    effective_reserve_bytes: Option<i64>,
    failed_host_samples: u8,
    /// Host pressure only: memory every running job held at the stop.
    queue_memory_bytes: Option<i64>,
    /// Host pressure only: the largest process no job owns (sm#2793).
    largest_outside: Option<OutsideProcess>,
}

/// The largest process outside every queue job, named in a host-pressure
/// receipt so the stopped job's agent can see what holds the memory.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OutsideProcess {
    pid: i32,
    command: Option<String>,
    bytes: i64,
}

/// The job's own process-group RSS exceeded its declared memory budget.
const MEMORY_GUARD_JOB_OVER_BUDGET: &str = "memory_budget";
/// Host available memory fell below the safety reserve, whatever the job used.
const MEMORY_GUARD_HOST_PRESSURE: &str = "host_memory_pressure";
/// Two consecutive host-memory samples failed, so safety could not be verified.
const MEMORY_GUARD_HOST_UNAVAILABLE: &str = "host_memory_unavailable";
/// A recovered perf job had no declared memory budget to enforce.
const MEMORY_GUARD_BUDGET_MISSING: &str = "memory_budget_missing";
/// A `memory_exceeded` row with no recorded evidence (written before causes were kept).
const MEMORY_GUARD_CAUSE_UNRECORDED: &str = "memory_guard";

impl PerfMemoryGuardTrip {
    fn budget_missing() -> Self {
        Self {
            cause: MEMORY_GUARD_BUDGET_MISSING,
            sampled_at: now_rfc3339(),
            process_group_rss_bytes: None,
            memory_limit_bytes: None,
            host_available_bytes: None,
            effective_reserve_bytes: None,
            failed_host_samples: 0,
            queue_memory_bytes: None,
            largest_outside: None,
        }
    }

    fn to_json(&self) -> JsonValue {
        serde_json::json!({
            "cause": self.cause,
            "sampled_at": self.sampled_at,
            "process_group_rss_bytes": self.process_group_rss_bytes,
            "memory_limit_bytes": self.memory_limit_bytes,
            "host_available_bytes": self.host_available_bytes,
            "effective_reserve_bytes": self.effective_reserve_bytes,
            "failed_host_samples": self.failed_host_samples,
            "queue_memory_bytes": self.queue_memory_bytes,
            "largest_outside_pid": self.largest_outside.as_ref().map(|p| p.pid),
            "largest_outside_command": self.largest_outside.as_ref().and_then(|p| p.command.clone()),
            "largest_outside_bytes": self.largest_outside.as_ref().map(|p| p.bytes),
        })
    }
}

/// Returns the trip when this sample requires termination: the job's own
/// overrun wins over missing telemetry, and the recorded measurements show
/// the other. Host pressure is not a per-job trip; the host memory guard
/// picks one job for every type (sm#1626).
fn perf_memory_sample_trip(
    memory_limit: i64,
    rss: Option<i64>,
    host: Option<(i64, i64)>,
    configured_reserve: i64,
    failed_host_samples: &mut u8,
) -> Option<PerfMemoryGuardTrip> {
    *failed_host_samples = if host.is_none() {
        failed_host_samples.saturating_add(1)
    } else {
        0
    };
    let reserve = effective_memory_reserve_bytes(configured_reserve);
    let available = host.map(|(_, available)| available);
    let cause = if rss.is_some_and(|rss| rss > memory_limit) {
        MEMORY_GUARD_JOB_OVER_BUDGET
    } else if *failed_host_samples >= 2 {
        MEMORY_GUARD_HOST_UNAVAILABLE
    } else {
        return None;
    };
    Some(PerfMemoryGuardTrip {
        cause,
        sampled_at: now_rfc3339(),
        process_group_rss_bytes: rss,
        memory_limit_bytes: Some(memory_limit),
        host_available_bytes: available,
        effective_reserve_bytes: Some(reserve),
        failed_host_samples: *failed_host_samples,
        queue_memory_bytes: None,
        largest_outside: None,
    })
}

/// Records the trip and marks the job so recovery after a restart still
/// finishes it as `memory_exceeded`. A cancel or displacement already in
/// progress keeps precedence.
fn mark_queue_job_memory_terminating_conn(
    conn: &Connection,
    job_id: &str,
    trip: &PerfMemoryGuardTrip,
) -> Result<()> {
    eprintln!("queue memory guard stopping {job_id}: {}", trip.to_json());
    conn.execute(
        r#"
        UPDATE queue_jobs
        SET holding_reason = 'memory_terminating',
            termination_detail_json = ?2
        WHERE id = ?1 AND state = 'running'
          AND COALESCE(holding_reason, 'memory_terminating') = 'memory_terminating'
        "#,
        params![job_id, trip.to_json().to_string()],
    )?;
    Ok(())
}

fn mark_queue_job_memory_terminating_in_state_dir(
    state_dir: &Path,
    job_id: &str,
    trip: &PerfMemoryGuardTrip,
) -> Result<()> {
    let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db"))?;
    init_queue_jobs_schema(&conn)?;
    mark_queue_job_memory_terminating_conn(&conn, job_id, trip)
}

/// How often the host memory guard reads available memory.
const HOST_MEMORY_GUARD_INTERVAL: StdDuration = StdDuration::from_secs(1);
/// After one stop, memory gets this long to come back before another.
const HOST_MEMORY_GUARD_STOP_SPACING: StdDuration = StdDuration::from_secs(10);
/// Jobs below this resident size are never stopped for host pressure:
/// stopping them frees nothing that matters.
const HOST_MEMORY_GUARD_MIN_VICTIM_RSS: i64 = 512 * 1024 * 1024;

/// A job whose memory rose by at least this much within
/// [`HOST_MEMORY_GUARD_GROWTH_WINDOW`] counts as growing (sm#2793).
const HOST_MEMORY_GUARD_GROWTH_BYTES: i64 = 1024 * 1024 * 1024;
/// How far back the host memory guard looks for a job's growth.
const HOST_MEMORY_GUARD_GROWTH_WINDOW: StdDuration = StdDuration::from_secs(60);
/// While the host is above its reserve, the guard samples job memory this
/// often, so growth that brings on pressure is already on record.
const HOST_MEMORY_GUARD_HEALTHY_SAMPLE: StdDuration = StdDuration::from_secs(5);

/// The running job the host memory guard stops next, with its process group
/// and resident bytes: among jobs not already being stopped, cancelled, or
/// displaced, and at least [`HOST_MEMORY_GUARD_MIN_VICTIM_RSS`], a growing job
/// first (sm#2793), then a shell job over its reservation (sm#2412), then an
/// owner-forced run, then the largest. Service jobs go only after every other
/// steady job, and pinned jobs (sm#2475) only at critical pressure, after
/// every unpinned job.
///
/// A steady job is stopped only when the jobs the guard may stop hold at
/// least `shortfall` together, or the kernel reports critical pressure. Below
/// that, most of the memory is held outside the queue, and stopping steady
/// jobs cannot restore the reserve (sm#2793).
fn host_pressure_victim<'a>(
    jobs: &'a [QueueJobRuntimeRecord],
    rss_by_pgid: &HashMap<i64, i64>,
    growth_by_pgid: &HashMap<i64, i64>,
    pinned: &HashMap<String, String>,
    critical: bool,
    shortfall: i64,
) -> Option<(&'a QueueJobRuntimeRecord, i64, i64)> {
    let unpinned = |job: &QueueJobRuntimeRecord| !pinned.contains_key(&job.id);
    let growing = |pgid: i64| {
        growth_by_pgid
            .get(&pgid)
            .is_some_and(|growth| *growth >= HOST_MEMORY_GUARD_GROWTH_BYTES)
    };
    let candidates: Vec<_> = jobs
        .iter()
        .filter(|job| job.state == "running" && job.holding_reason.is_none())
        .filter(|job| critical || unpinned(job))
        .filter_map(|job| {
            let pgid = job.process_group_id.or(job.pid)?;
            let rss = *rss_by_pgid.get(&pgid)?;
            (rss >= HOST_MEMORY_GUARD_MIN_VICTIM_RSS).then_some((job, pgid, rss))
        })
        .collect();
    let stoppable = candidates
        .iter()
        .map(|(_, _, rss)| *rss)
        .fold(0i64, i64::saturating_add);
    let queue_is_the_cause = critical || stoppable >= shortfall;
    candidates
        .into_iter()
        .filter(|(_, pgid, _)| queue_is_the_cause || growing(*pgid))
        .max_by(|(a, a_pgid, a_rss), (b, b_pgid, b_rss)| {
            // Shell jobs over their reservation go first (sm#2412), then
            // owner-forced runs (sm#1627), then the largest.
            let over = |job: &QueueJobRuntimeRecord, rss: i64| {
                job.job_type == shell::SHELL_JOB_TYPE
                    && job.memory_bytes.is_some_and(|reserved| rss > reserved)
            };
            // A growing service job is a cause, so it goes with other
            // growing jobs; a steady one waits for every steady batch job.
            let not_service =
                |job: &QueueJobRuntimeRecord, pgid: i64| job.job_type != "service" || growing(pgid);
            unpinned(a)
                .cmp(&unpinned(b))
                .then_with(|| growing(*a_pgid).cmp(&growing(*b_pgid)))
                .then_with(|| not_service(a, *a_pgid).cmp(&not_service(b, *b_pgid)))
                .then_with(|| over(a, *a_rss).cmp(&over(b, *b_rss)))
                .then_with(|| {
                    a.owner_forced_at
                        .is_some()
                        .cmp(&b.owner_forced_at.is_some())
                })
                .then_with(|| a_rss.cmp(b_rss))
                .then_with(|| b.id.cmp(&a.id))
        })
}

/// Each job's recent memory samples, keyed by process group, so the host
/// memory guard can tell a growing job from a steady one.
#[derive(Default)]
struct JobMemoryHistory {
    samples: HashMap<i64, Vec<(Instant, i64)>>,
}

impl JobMemoryHistory {
    /// Records this pass's sample and returns each job's growth: its memory
    /// now less the lowest sample within [`HOST_MEMORY_GUARD_GROWTH_WINDOW`].
    /// Jobs missing from `rss_by_pgid` are forgotten.
    fn record(&mut self, now: Instant, rss_by_pgid: &HashMap<i64, i64>) -> HashMap<i64, i64> {
        self.samples
            .retain(|pgid, _| rss_by_pgid.contains_key(pgid));
        rss_by_pgid
            .iter()
            .map(|(&pgid, &rss)| {
                let samples = self.samples.entry(pgid).or_default();
                samples.retain(|(at, _)| {
                    now.saturating_duration_since(*at) <= HOST_MEMORY_GUARD_GROWTH_WINDOW
                });
                samples.push((now, rss));
                let lowest = samples.iter().map(|(_, rss)| *rss).min().unwrap_or(rss);
                (pgid, rss.saturating_sub(lowest))
            })
            .collect()
    }
}

/// Records running jobs' memory into `history`, listing processes only when
/// a job is running.
fn sample_job_memory_history(state_dir: &Path, history: &mut JobMemoryHistory) -> Result<()> {
    let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db"))?;
    let job_pgids = running_job_process_groups(&conn)?;
    let rss_by_pgid = if job_pgids.is_empty() {
        HashMap::new()
    } else {
        let Some(listing) = process_listing() else {
            return Ok(());
        };
        job_memory_by_process_group(&listing, &job_pgids, job_process_footprint)
    };
    history.record(Instant::now(), &rss_by_pgid);
    Ok(())
}

/// The largest process outside every job in `job_pgids`, by `footprint`
/// or resident bytes when that is unavailable.
fn largest_process_outside_jobs(
    listing: &str,
    job_pgids: &[i64],
    footprint: impl Fn(i32) -> Option<i64>,
) -> Option<(i32, i64)> {
    let rows = parse_process_listing(listing);
    let inside: BTreeSet<i32> = job_pgids
        .iter()
        .flat_map(|&pgid| job_process_tree(&rows, pgid))
        .map(|(pid, ..)| pid)
        .collect();
    rows.iter()
        .filter(|(pid, ..)| *pid > 0 && !inside.contains(pid))
        .map(|(pid, _, _, rss_kib)| {
            let bytes = footprint(*pid).unwrap_or_else(|| rss_kib.saturating_mul(1024));
            (*pid, bytes)
        })
        .max_by_key(|(pid, bytes)| (*bytes, std::cmp::Reverse(*pid)))
}

/// [`largest_process_outside_jobs`] with its command line, clipped for a receipt.
fn outside_process(listing: &str, job_pgids: &[i64]) -> Option<OutsideProcess> {
    let (pid, bytes) = largest_process_outside_jobs(listing, job_pgids, job_process_footprint)?;
    let command = process_argv(i64::from(pid)).map(|argv| {
        let text = argv.join(" ");
        match text.char_indices().nth(160) {
            Some((cut, _)) => format!("{}…", &text[..cut]),
            None => text,
        }
    });
    Some(OutsideProcess {
        pid,
        command,
        bytes,
    })
}

fn running_job_process_groups(conn: &Connection) -> Result<Vec<i64>> {
    Ok(list_queue_job_runtime_records_recent_conn(
        conn,
        &runtime_finished_since(QueueAdmissionPolicy::default()),
    )?
    .iter()
    .filter(|job| job.state == "running")
    .filter_map(|job| job.process_group_id.or(job.pid))
    .collect())
}

/// One host memory guard check with no growth history and no outside process
/// named; see [`host_memory_guard_pass_sampled`].
#[cfg(test)]
pub(crate) fn host_memory_guard_pass(
    conn: &Connection,
    host: Option<(i64, i64)>,
    configured_reserve: i64,
    rss_by_pgid: &HashMap<i64, i64>,
) -> Result<Option<(String, i64)>> {
    host_memory_guard_pass_sampled(
        conn,
        host,
        configured_reserve,
        rss_by_pgid,
        &HashMap::new(),
        || None,
    )
}

/// One host memory guard check. When available memory is below the reserve,
/// records the chosen job as `memory_terminating` with cause
/// `host_memory_pressure` and returns it with its process group to stop.
/// The job's own watcher then finishes it as `memory_exceeded`.
/// `growth_by_pgid` is each job's recent growth; `outside` names the largest
/// process outside the queue, read only when a job is stopped.
fn host_memory_guard_pass_sampled(
    conn: &Connection,
    host: Option<(i64, i64)>,
    configured_reserve: i64,
    rss_by_pgid: &HashMap<i64, i64>,
    growth_by_pgid: &HashMap<i64, i64>,
    outside: impl FnOnce() -> Option<OutsideProcess>,
) -> Result<Option<(String, i64)>> {
    let reserve = effective_memory_reserve_bytes(configured_reserve);
    if let Some(dir) = conn.path().and_then(|p| Path::new(p).parent()) {
        if crate::local_model::guard_model(dir, host, reserve)? {
            return Ok(None);
        }
    }
    let Some(available) = host
        .map(|(_, available)| available)
        .filter(|available| *available < reserve)
    else {
        return Ok(None);
    };
    let jobs = list_queue_job_runtime_records_recent_conn(
        conn,
        &runtime_finished_since(QueueAdmissionPolicy::default()),
    )?;
    let pinned = pinned_queue_jobs_conn(conn)?;
    let Some((job, pgid, rss)) = host_pressure_victim(
        &jobs,
        rss_by_pgid,
        growth_by_pgid,
        &pinned,
        host_pressure_critical(),
        reserve - available,
    ) else {
        return Ok(None);
    };
    let trip = PerfMemoryGuardTrip {
        cause: MEMORY_GUARD_HOST_PRESSURE,
        sampled_at: now_rfc3339(),
        process_group_rss_bytes: Some(rss),
        memory_limit_bytes: job.memory_bytes,
        host_available_bytes: Some(available),
        effective_reserve_bytes: Some(reserve),
        failed_host_samples: 0,
        queue_memory_bytes: Some(
            rss_by_pgid
                .values()
                .copied()
                .fold(0i64, i64::saturating_add),
        ),
        largest_outside: outside(),
    };
    mark_queue_job_memory_terminating_conn(conn, &job.id, &trip)?;
    // A cancel or displacement that won the race keeps the job.
    let marked = get_queue_job_runtime_conn(conn, &job.id)?
        .is_some_and(|job| job.holding_reason.as_deref() == Some("memory_terminating"));
    Ok(marked.then(|| (job.id.clone(), pgid)))
}

/// Stops sm jobs of every type, one at a time, while the host is below its
/// memory reserve, so agents' jobs never run the machine out of memory.
pub fn spawn_host_memory_guard(
    state_dir: PathBuf,
    cancel_grace_seconds: u64,
    admission_policy: QueueAdmissionPolicy,
) {
    let shutdown = queue_shutdown();
    thread::spawn(move || {
        let mut last_stop: Option<Instant> = None;
        let mut history = JobMemoryHistory::default();
        let mut last_healthy_sample: Option<Instant> = None;
        loop {
            thread::sleep(HOST_MEMORY_GUARD_INTERVAL);
            if shutdown.is_stopped() {
                break;
            }
            if last_stop.is_some_and(|stopped| stopped.elapsed() < HOST_MEMORY_GUARD_STOP_SPACING) {
                continue;
            }
            let host = host_memory_capacity();
            // Read each pass: the reserve rises with kernel pressure (sm#2053).
            let reserve = effective_memory_reserve_bytes(admission_policy.memory_min_free_bytes);
            // The model yields above the job-kill reserve. Failed unloads keep
            // this guard from selecting a queue victim until the model is gone.
            match crate::local_model::guard_model(&state_dir, host, reserve) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => {
                    eprintln!("local model memory guard: {error:#}");
                    continue;
                }
            }
            if host.is_none_or(|(_, available)| available >= reserve) {
                // Keep a baseline while healthy, so the job whose growth
                // brings on the pressure reads as growing on the first
                // low-memory pass.
                if last_healthy_sample
                    .is_none_or(|sampled| sampled.elapsed() >= HOST_MEMORY_GUARD_HEALTHY_SAMPLE)
                {
                    last_healthy_sample = Some(Instant::now());
                    if let Err(error) = sample_job_memory_history(&state_dir, &mut history) {
                        eprintln!("queue host memory guard sample failed: {error:#}");
                    }
                }
                continue;
            }
            let Some(listing) = process_listing() else {
                continue;
            };
            let outcome =
                open_queue_jobs_connection(&state_dir.join("queue_runner.db")).and_then(|conn| {
                    let job_pgids = running_job_process_groups(&conn)?;
                    let rss_by_pgid =
                        job_memory_by_process_group(&listing, &job_pgids, job_process_footprint);
                    let growth_by_pgid = history.record(Instant::now(), &rss_by_pgid);
                    host_memory_guard_pass_sampled(
                        &conn,
                        host,
                        admission_policy.memory_min_free_bytes,
                        &rss_by_pgid,
                        &growth_by_pgid,
                        || outside_process(&listing, &job_pgids),
                    )
                });
            match outcome {
                Ok(Some((job_id, pgid))) => {
                    last_stop = Some(Instant::now());
                    eprintln!("queue host memory guard stopping {job_id} (process group {pgid})");
                    terminate_process_group_with_grace(pgid, cancel_grace_seconds);
                }
                Ok(None) => {}
                Err(error) => eprintln!("queue host memory guard check failed: {error:#}"),
            }
        }
    });
}

/// Caller-facing termination reason. For `memory_exceeded` it names the
/// guard condition that fired, so host pressure or missing telemetry is never
/// reported as the job overrunning its budget.
pub fn queue_job_termination_reason(
    state: &str,
    termination_detail: Option<&JsonValue>,
) -> Option<String> {
    let reason = match state {
        "timed_out" => "timeout",
        "wait_expired" => "queue_wait_timeout",
        "cancelled" => "cancelled",
        "displaced" => "perf_displacement",
        "memory_exceeded" => termination_detail
            .and_then(|detail| detail.get("cause"))
            .and_then(JsonValue::as_str)
            .unwrap_or(MEMORY_GUARD_CAUSE_UNRECORDED),
        "process_limit_exceeded" => PROCESS_GUARD_CAUSE,
        "host_restart" => "host_restart",
        _ => return None,
    };
    Some(reason.to_owned())
}

fn memory_guard_detail_text(detail: &JsonValue) -> String {
    let bytes = |key: &str| {
        detail.get(key).and_then(JsonValue::as_i64).map_or_else(
            || "unknown".to_owned(),
            // Exact bytes so small budgets stay comparable; GiB for scale.
            |value| format!("{value}B({})", memory_amount_text(value).replace(' ', "")),
        )
    };
    let mut text = format!(
        " memory_guard: rss={} limit={} host_available={} reserve={} failed_host_samples={} sampled_at={}",
        bytes("process_group_rss_bytes"),
        bytes("memory_limit_bytes"),
        bytes("host_available_bytes"),
        bytes("effective_reserve_bytes"),
        detail
            .get("failed_host_samples")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0),
        detail
            .get("sampled_at")
            .and_then(JsonValue::as_str)
            .unwrap_or("unknown"),
    );
    // Host-pressure stops name what else held the memory (sm#2793).
    if let Some(queue) = detail.get("queue_memory_bytes").and_then(JsonValue::as_i64) {
        text.push_str(&format!(
            " queue_total={}",
            memory_amount_text(queue).replace(' ', "")
        ));
    }
    if let Some(outside) = outside_process_text(detail) {
        text.push_str(&format!(" largest_outside_queue={outside}"));
    }
    text
}

/// "pid 4974 (python main.py, 37.0 GiB)" from a host-pressure receipt's
/// largest process outside the queue, or `None` when it was not recorded.
fn outside_process_text(detail: &JsonValue) -> Option<String> {
    let pid = detail
        .get("largest_outside_pid")
        .and_then(JsonValue::as_i64)?;
    let bytes = detail
        .get("largest_outside_bytes")
        .and_then(JsonValue::as_i64)?;
    let command = detail
        .get("largest_outside_command")
        .and_then(JsonValue::as_str)
        .map_or_else(String::new, |command| format!("{command}, "));
    Some(format!(
        "pid {pid} ({command}{})",
        memory_amount_text(bytes)
    ))
}

/// A `failed` row with no exit code and no exit receipt whose wrapper is still
/// running was terminalized by a failed liveness sample, not by an exit (#1506).
/// Startup recovery returns it to `running` so the running-job recovery below
/// polls it again, and tells its owner the earlier failure notice was false.
/// The wrapper's command line must still name this job's wrapper script, so a
/// recycled pid is never adopted.
fn revive_live_unreceipted_failed_queue_jobs_conn(
    conn: &Connection,
    message_queue_db_path: &Path,
) -> Result<usize> {
    let mut statement = conn.prepare(
        r#"
        SELECT id
        FROM queue_jobs
        WHERE state = 'failed' AND exit_code IS NULL AND pid IS NOT NULL
        ORDER BY queued_at, id
        "#,
    )?;
    let job_ids = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(statement);

    let mut revived = 0;
    for job_id in job_ids {
        let Some(job) = get_queue_job_runtime_conn(conn, &job_id)? else {
            continue;
        };
        let (Some(pid), Some(wrapper_path)) = (job.pid, job.wrapper_path.as_deref()) else {
            continue;
        };
        if queue_job_exit_code_path_exists(&job)
            || !process_group_exists(job.process_group_id.unwrap_or(pid))
            || !process_command_mentions(pid, wrapper_path)
        {
            continue;
        }
        let revived_at = now_rfc3339();
        let changed = conn.execute(
            r#"
            UPDATE queue_jobs
            SET state = 'running',
                finished_at = NULL,
                completion_notification_required = 0,
                completion_notified_at = NULL,
                revived_at = ?2
            WHERE id = ?1 AND state = 'failed' AND exit_code IS NULL
            "#,
            params![job.id, revived_at],
        )?;
        if changed == 0 {
            continue;
        }
        revived += 1;
        eprintln!(
            "queue job {} revived: marked failed while its wrapper pid {pid} is still running",
            job.id
        );
        let Some(target_session_id) = job
            .notify_session_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        let label = if job.label.trim().is_empty() {
            &job.id
        } else {
            &job.label
        };
        let text = format!(
            "[sm queue] {label} is still running. The earlier failed exit=unknown notice was a false liveness reading; the queue tracks the job again and will send its real completion. Log: {}. ID: {}",
            job.log_path.as_deref().unwrap_or("-"),
            job.id
        );
        // The row is running again, so recovery must go on to poll it even if
        // this notice cannot be queued; the real completion also names the
        // earlier notice as false.
        if let Err(error) = RetainedQueueStore::new(message_queue_db_path.to_path_buf())
            .enqueue_message_once_with_metadata(
                &format!("queue-revived-{}-{revived_at}", job.id),
                target_session_id,
                &text,
                "sequential",
                QueueMessageMetadata {
                    message_category: Some("queue-completion".to_owned()),
                    ..QueueMessageMetadata::default()
                },
            )
        {
            eprintln!(
                "queue job {} revival notice could not be queued: {error:#}",
                job.id
            );
        }
    }
    Ok(revived)
}

/// Reads the argument vector without spawning a process, because revival matters
/// most after process-slot exhaustion, when a spawned `ps` would fail too.
fn process_command_mentions(pid: i64, needle: &str) -> bool {
    process_arguments(pid).is_some_and(|args| {
        args.split(|byte| *byte == 0)
            .any(|arg| arg == needle.as_bytes())
    })
}

#[cfg(target_os = "macos")]
fn process_arguments(pid: i64) -> Option<Vec<u8>> {
    let pid = libc::c_int::try_from(pid).ok().filter(|pid| *pid > 0)?;
    let mut arg_max: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    // SAFETY: mib names a c_int value and size is that value's size.
    let status = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&mut arg_max as *mut libc::c_int).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 || arg_max <= 0 {
        return None;
    }
    let mut buffer = vec![0u8; usize::try_from(arg_max).ok()?];
    let mut size = buffer.len();
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    // SAFETY: buffer is writable for size bytes; the kernel writes at most that.
    let status = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return None;
    }
    buffer.truncate(size);
    // KERN_PROCARGS2 leads with argc, then the executable path and the arguments,
    // all NUL-separated.
    Some(buffer.split_off(std::mem::size_of::<libc::c_int>().min(buffer.len())))
}

#[cfg(target_os = "linux")]
fn process_arguments(pid: i64) -> Option<Vec<u8>> {
    fs::read(format!("/proc/{pid}/cmdline")).ok()
}

/// A process's argument vector with its boundaries intact, which `ps`
/// flattens into one display string (sm#2412).
pub(crate) fn process_argv(pid: i64) -> Option<Vec<String>> {
    let raw = process_arguments(pid)?;
    #[cfg(target_os = "macos")]
    {
        // process_arguments drops KERN_PROCARGS2's leading argc, which leaves
        // the executable path, NUL padding, then argc arguments and the
        // environment. Read argc again to stop before the environment.
        let argc = process_argument_count(pid)?;
        let mut fields = raw
            .split(|byte| *byte == 0)
            .skip(1)
            .skip_while(|field| field.is_empty());
        let argv: Vec<String> = fields
            .by_ref()
            .take(argc)
            .map(|field| String::from_utf8_lossy(field).into_owned())
            .collect();
        (argv.len() == argc && argc > 0).then_some(argv)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut argv: Vec<String> = raw
            .split(|byte| *byte == 0)
            .map(|field| String::from_utf8_lossy(field).into_owned())
            .collect();
        while argv.last().is_some_and(String::is_empty) {
            argv.pop();
        }
        (!argv.is_empty()).then_some(argv)
    }
}

/// KERN_PROCARGS2's argc for `pid`.
#[cfg(target_os = "macos")]
fn process_argument_count(pid: i64) -> Option<usize> {
    let pid = libc::c_int::try_from(pid).ok().filter(|pid| *pid > 0)?;
    let mut buffer = vec![0u8; 1 << 20];
    let mut size = buffer.len();
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    // SAFETY: buffer is writable for size bytes; the kernel writes at most that.
    let status = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    let width = std::mem::size_of::<libc::c_int>();
    if status != 0 || size < width {
        return None;
    }
    let argc = libc::c_int::from_ne_bytes(buffer[..width].try_into().ok()?);
    usize::try_from(argc).ok()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn process_arguments(_pid: i64) -> Option<Vec<u8>> {
    None
}

/// Termination cause recorded when a job's process group outgrows its cap.
const PROCESS_GUARD_CAUSE: &str = "process_limit";
/// Peak writes are throttled; the final peak is written as the job finishes.
const PEAK_PROCESS_WRITE_INTERVAL: StdDuration = StdDuration::from_secs(1);

/// Per-job process accounting (#1516). Every process a job forks counts toward
/// the user's one process ceiling, so a runaway job once starved every agent on
/// the host. The watcher counts the job's process group on each tick, remembers
/// the peak, and stops the job when the count exceeds its cap.
struct ProcessGuard {
    limit: Option<i64>,
    peak: Option<i64>,
    persisted_peak: Option<i64>,
    next_write: Instant,
}

/// The sample that made the process guard stop a job.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProcessGuardTrip {
    sampled_at: String,
    process_count: i64,
    process_limit: i64,
}

impl ProcessGuardTrip {
    fn to_json(&self) -> JsonValue {
        serde_json::json!({
            "cause": PROCESS_GUARD_CAUSE,
            "sampled_at": self.sampled_at,
            "process_count": self.process_count,
            "process_limit": self.process_limit,
        })
    }
}

impl ProcessGuard {
    fn new(limit: Option<i64>) -> Self {
        Self {
            limit,
            peak: None,
            persisted_peak: None,
            next_write: Instant::now(),
        }
    }

    fn peak(&self) -> Option<i64> {
        self.peak
    }

    /// Counts the group once. A failed count never trips the guard.
    fn sample(&mut self, pgid: i64) -> Option<ProcessGuardTrip> {
        self.observe(process_group_process_count(pgid)?)
    }

    fn observe(&mut self, count: i64) -> Option<ProcessGuardTrip> {
        self.peak = self.peak.max(Some(count));
        let limit = self.limit.filter(|limit| *limit > 0)?;
        (count > limit).then(|| ProcessGuardTrip {
            sampled_at: now_rfc3339(),
            process_count: count,
            process_limit: limit,
        })
    }

    /// Writes the peak when it grew, at most once per interval.
    fn persist_peak(&mut self, write: impl FnOnce(i64) -> Result<()>) {
        let Some(peak) = self.peak else {
            return;
        };
        if self.persisted_peak >= Some(peak) || Instant::now() < self.next_write {
            return;
        }
        self.next_write = Instant::now() + PEAK_PROCESS_WRITE_INTERVAL;
        if write(peak).is_ok() {
            self.persisted_peak = Some(peak);
        }
    }
}

/// Live and zombie processes in a process group, counted with proc_listpids(2)
/// rather than a spawned `ps`, which fails exactly when slots are exhausted.
#[cfg(target_os = "macos")]
fn process_group_process_count(pgid: i64) -> Option<i64> {
    // <sys/proc_info.h>; the libc crate does not export it.
    const PROC_PGRP_ONLY: u32 = 2;
    let pgid = u32::try_from(pgid).ok().filter(|pgid| *pgid > 0)?;
    let pid_size = std::mem::size_of::<libc::c_int>();
    // SAFETY: a null buffer only asks for the size of every process's pid.
    let needed = unsafe { libc::proc_listpids(PROC_PGRP_ONLY, pgid, std::ptr::null_mut(), 0) };
    let capacity = usize::try_from(needed).ok().filter(|needed| *needed > 0)? / pid_size;
    let mut pids = vec![0 as libc::c_int; capacity];
    let buffer_size = libc::c_int::try_from(pids.len() * pid_size).ok()?;
    // SAFETY: pids is writable for buffer_size bytes; the kernel writes at most that.
    let filled =
        unsafe { libc::proc_listpids(PROC_PGRP_ONLY, pgid, pids.as_mut_ptr().cast(), buffer_size) };
    let filled = usize::try_from(filled).ok()? / pid_size;
    i64::try_from(pids.iter().take(filled).filter(|pid| **pid > 0).count()).ok()
}

#[cfg(target_os = "linux")]
fn process_group_process_count(pgid: i64) -> Option<i64> {
    let mut count = 0i64;
    for entry in fs::read_dir("/proc").ok()?.flatten() {
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // Fields after the parenthesized command name: state, ppid, pgrp.
        let pgrp = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().nth(2))
            .and_then(|field| field.parse::<i64>().ok());
        if pgrp == Some(pgid) {
            count += 1;
        }
    }
    Some(count)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn process_group_process_count(_pgid: i64) -> Option<i64> {
    None
}

/// The RLIMIT_NPROC a queue job starts under: the user's process ceiling less
/// the reserve. The kernel compares this limit with the user's *total* process
/// count, not the job's, so it cannot give a job its own quota; what it does is
/// keep the last `reserve` slots for agents and sm-server when a job runs away.
/// None when the reserve is disabled or the ceiling is unknown or unlimited.
fn queue_job_process_ceiling(reserve: i64) -> Option<u64> {
    let reserve = u64::try_from(reserve).ok().filter(|reserve| *reserve > 0)?;
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: limit is a valid rlimit for the kernel to fill.
    if unsafe { libc::getrlimit(libc::RLIMIT_NPROC, &mut limit) } != 0 {
        return None;
    }
    let soft = limit.rlim_cur;
    #[cfg(target_os = "macos")]
    let soft = soft.min(macos_max_processes_per_uid().unwrap_or(soft));
    if soft == libc::RLIM_INFINITY {
        return None;
    }
    soft.checked_sub(reserve).filter(|ceiling| *ceiling > 0)
}

#[cfg(target_os = "macos")]
fn macos_max_processes_per_uid() -> Option<u64> {
    let mut value: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    // SAFETY: the name is NUL-terminated and value is a c_int of the given size.
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.maxprocperuid".as_ptr(),
            (&mut value as *mut libc::c_int).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (status == 0).then(|| u64::try_from(value).ok()).flatten()
}

fn record_queue_job_peak_processes_conn(conn: &Connection, job_id: &str, peak: i64) -> Result<()> {
    conn.execute(
        r#"
        UPDATE queue_jobs
        SET peak_process_count = MAX(COALESCE(peak_process_count, 0), ?2)
        WHERE id = ?1
        "#,
        params![job_id, peak],
    )?;
    Ok(())
}

fn record_queue_job_peak_processes_in_state_dir(
    state_dir: &Path,
    job_id: &str,
    peak: i64,
) -> Result<()> {
    let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db"))?;
    init_queue_jobs_schema(&conn)?;
    record_queue_job_peak_processes_conn(&conn, job_id, peak)
}

/// Records the trip and marks the job so recovery after a restart still
/// finishes it as `process_limit_exceeded`. A cancel, displacement, or memory
/// stop already in progress keeps precedence.
fn mark_queue_job_process_limit_terminating_conn(
    conn: &Connection,
    job_id: &str,
    trip: &ProcessGuardTrip,
) -> Result<()> {
    eprintln!("queue process guard stopping {job_id}: {}", trip.to_json());
    conn.execute(
        r#"
        UPDATE queue_jobs
        SET holding_reason = 'process_limit_terminating',
            termination_detail_json = ?2,
            peak_process_count = MAX(COALESCE(peak_process_count, 0), ?3)
        WHERE id = ?1 AND state = 'running'
          AND COALESCE(holding_reason, 'process_limit_terminating') = 'process_limit_terminating'
        "#,
        params![job_id, trip.to_json().to_string(), trip.process_count],
    )?;
    Ok(())
}

fn mark_queue_job_process_limit_terminating_in_state_dir(
    state_dir: &Path,
    job_id: &str,
    trip: &ProcessGuardTrip,
) -> Result<()> {
    let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db"))?;
    init_queue_jobs_schema(&conn)?;
    mark_queue_job_process_limit_terminating_conn(&conn, job_id, trip)
}

fn process_guard_detail_text(detail: &JsonValue) -> String {
    let number = |key: &str| {
        detail
            .get(key)
            .and_then(JsonValue::as_i64)
            .map_or_else(|| "unknown".to_owned(), |value| value.to_string())
    };
    format!(
        " process_guard: processes={} limit={} sampled_at={}",
        number("process_count"),
        number("process_limit"),
        detail
            .get("sampled_at")
            .and_then(JsonValue::as_str)
            .unwrap_or("unknown"),
    )
}

fn recover_running_queue_job_conn(
    conn: &Connection,
    state_dir: &Path,
    message_queue_db_path: &Path,
    job: &QueueJobRuntimeRecord,
    cancel_grace_seconds: u64,
    admission_policy: QueueAdmissionPolicy,
    boot_time: Option<OffsetDateTime>,
) -> Result<RecoveredQueueJobAction> {
    // A job running since before the boot died with the host. Decide that
    // before any branch probes or signals its stored process group, whose id
    // may now belong to an unrelated process. An exit receipt written before
    // the restart still says how it ended.
    let started_before_boot = boot_time
        .zip(job.started_at.as_deref().and_then(parse_queue_datetime))
        .is_some_and(|(boot, started)| started < boot);
    if started_before_boot {
        let exit_code = queue_job_exit_code_path_exists(job)
            .then(|| read_exit_code(job.exit_code_path.as_deref()))
            .flatten();
        let state = match exit_code {
            Some(0) => "succeeded",
            Some(_) => "failed",
            None => "host_restart",
        };
        finish_queue_job_conn(conn, job, state, exit_code, Some(message_queue_db_path))?;
        return Ok(RecoveredQueueJobAction::Finished(state));
    }
    let group_alive = job
        .process_group_id
        .or(job.pid)
        .is_some_and(process_group_exists);
    // A cancel, displacement or timeout of a live job may need minutes of
    // grace: start it (or keep the one already running) and let the poller
    // wait it out, so startup is not held for it (sm#2146).
    // A stop under way is not over while a recorded escaped descendant
    // lives, even once the job's own group has exited.
    let deliberate_stop = (group_alive
        && (matches!(
            job.holding_reason.as_deref(),
            Some("cancelling" | "displacing")
        ) || queue_job_timed_out(job)))
        || (job.stop_requested_at.is_some() && queue_job_stop_escaped_alive(job));
    if deliberate_stop {
        if let Some(pgid) = job.process_group_id.or(job.pid) {
            begin_queue_job_stop_conn(
                conn,
                job,
                cancel_grace_seconds,
                &escaped_job_processes(pgid),
            )?;
            return Ok(spawn_recovered_queue_job_poller(
                state_dir,
                message_queue_db_path,
                &job.id,
                job.pid.unwrap_or(pgid),
                cancel_grace_seconds,
                admission_policy,
            ));
        }
    }
    if let Some(final_state) =
        forced_terminal_state_for_holding_reason(job.holding_reason.as_deref())
    {
        if let Some(pgid) = job.process_group_id.or(job.pid) {
            terminate_process_group_with_grace(pgid, cancel_grace_seconds);
        }
        let exit_code = read_exit_code(job.exit_code_path.as_deref());
        finish_queue_job_conn(
            conn,
            job,
            final_state,
            exit_code,
            Some(message_queue_db_path),
        )?;
        return Ok(RecoveredQueueJobAction::Finished(final_state));
    }
    if !group_alive && queue_job_exit_code_path_exists(job) {
        let exit_code = read_exit_code(job.exit_code_path.as_deref());
        let state = if exit_code == Some(0) {
            "succeeded"
        } else {
            "failed"
        };
        finish_queue_job_conn(conn, job, state, exit_code, Some(message_queue_db_path))?;
        return Ok(RecoveredQueueJobAction::Finished(state));
    }
    if queue_job_timed_out(job) {
        let exit_code = read_exit_code(job.exit_code_path.as_deref());
        finish_queue_job_conn(
            conn,
            job,
            "timed_out",
            exit_code,
            Some(message_queue_db_path),
        )?;
        return Ok(RecoveredQueueJobAction::Finished("timed_out"));
    }
    if job.job_type == "perf" && job.memory_bytes.is_none() {
        mark_queue_job_memory_terminating_conn(
            conn,
            &job.id,
            &PerfMemoryGuardTrip::budget_missing(),
        )?;
        if let Some(pgid) = job.process_group_id.or(job.pid) {
            terminate_process_group_with_grace(pgid, cancel_grace_seconds);
        }
        let exit_code = read_exit_code(job.exit_code_path.as_deref());
        let job = get_queue_job_runtime_conn(conn, &job.id)?.unwrap_or_else(|| job.clone());
        finish_queue_job_conn(
            conn,
            &job,
            "memory_exceeded",
            exit_code,
            Some(message_queue_db_path),
        )?;
        return Ok(RecoveredQueueJobAction::Finished("memory_exceeded"));
    }
    let Some(pid) = job.pid else {
        finish_queue_job_conn(conn, job, "failed", None, Some(message_queue_db_path))?;
        return Ok(RecoveredQueueJobAction::Finished("failed"));
    };
    if !group_alive && !process_exists(pid) {
        finish_queue_job_conn(conn, job, "failed", None, Some(message_queue_db_path))?;
        return Ok(RecoveredQueueJobAction::Finished("failed"));
    }

    Ok(spawn_recovered_queue_job_poller(
        state_dir,
        message_queue_db_path,
        &job.id,
        pid,
        cancel_grace_seconds,
        admission_policy,
    ))
}

fn spawn_recovered_queue_job_poller(
    state_dir: &Path,
    message_queue_db_path: &Path,
    job_id: &str,
    pid: i64,
    cancel_grace_seconds: u64,
    admission_policy: QueueAdmissionPolicy,
) -> RecoveredQueueJobAction {
    let state_dir = state_dir.to_path_buf();
    let message_queue_db_path = message_queue_db_path.to_path_buf();
    let job_id = job_id.to_owned();
    let recovered_shutdown = queue_shutdown();
    thread::spawn(move || {
        poll_recovered_queue_job(
            state_dir,
            message_queue_db_path,
            job_id,
            pid,
            cancel_grace_seconds,
            admission_policy,
            recovered_shutdown,
        );
    });
    RecoveredQueueJobAction::Polling
}

// A recovered job has no child handle, so this poller is the only thing that will
// ever record its terminal state. Transient database errors (a lock held past the
// busy timeout) must therefore be retried on the next tick, never end the poller.
fn poll_recovered_queue_job(
    state_dir: PathBuf,
    message_queue_db_path: PathBuf,
    job_id: String,
    pid: i64,
    cancel_grace_seconds: u64,
    admission_policy: QueueAdmissionPolicy,
    shutdown: crate::handover::Shutdown,
) {
    let mut next_memory_check = Instant::now();
    let mut failed_memory_samples = 0u8;
    // The cap is the one recorded when the job started; a job started before
    // the cap existed has none and is only measured.
    let mut process_guard = ProcessGuard::new(None);
    let db_path = state_dir.join("queue_runner.db");
    let finish = |conn: &Connection,
                  job: &QueueJobRuntimeRecord,
                  state: &str,
                  exit_code,
                  peak: Option<i64>| {
        let mut job = job.clone();
        if let Some(peak) = peak {
            // Best effort, like a live job: the notice below reads this peak.
            let _ = record_queue_job_peak_processes_conn(conn, &job.id, peak);
            job.peak_process_count = job.peak_process_count.max(Some(peak));
        }
        let job = &job;
        if let Err(error) =
            finish_queue_job_conn(conn, job, state, exit_code, Some(&message_queue_db_path))
        {
            eprintln!(
                "queue recovered job {} could not record {state}; retrying: {error:#}",
                job.id
            );
            return false;
        }
        let _ = admit_pending_queue_jobs_conn(
            conn,
            &state_dir,
            &message_queue_db_path,
            cancel_grace_seconds,
            admission_policy,
            true,
        );
        true
    };
    loop {
        if shutdown.is_stopped() {
            return;
        }
        thread::sleep(StdDuration::from_millis(100));
        let conn = match open_queue_jobs_connection(&db_path) {
            Ok(conn) => conn,
            Err(error) => {
                eprintln!(
                    "queue recovered job {job_id} could not open queue db; retrying: {error:#}"
                );
                continue;
            }
        };
        let _ = init_queue_jobs_schema(&conn);
        let job = match get_queue_job_runtime_conn(&conn, &job_id) {
            Ok(Some(job)) => job,
            Ok(None) => return,
            Err(error) => {
                eprintln!("queue recovered job {job_id} could not be read; retrying: {error:#}");
                continue;
            }
        };
        if job.state != "running" {
            return;
        }
        let pgid = job.process_group_id.unwrap_or(pid);
        process_guard.limit = job.process_limit;
        if let Some(final_state) =
            forced_terminal_state_for_holding_reason(job.holding_reason.as_deref())
        {
            let job = match stop_recovered_queue_job_conn(&conn, &job, pgid, cancel_grace_seconds) {
                Ok(job) => job,
                Err(error) => {
                    eprintln!(
                        "queue recovered job {job_id} could not be stopped; retrying: {error:#}"
                    );
                    continue;
                }
            };
            let exit_code = read_exit_code(job.exit_code_path.as_deref());
            if finish(&conn, &job, final_state, exit_code, process_guard.peak()) {
                return;
            }
            continue;
        }
        // A stop under way ends only once its escaped descendants are gone too.
        if job.stop_requested_at.is_some() && queue_job_stop_escaped_alive(&job) {
            if let Err(error) =
                stop_recovered_queue_job_conn(&conn, &job, pgid, cancel_grace_seconds)
            {
                eprintln!("queue recovered job {job_id} could not be stopped; retrying: {error:#}");
            }
            continue;
        }
        // Like a live job, a recovered job is terminal only once its whole process
        // group is gone (specs/1244_queue_process_group_accounting.md).
        let group_alive = process_group_exists(pgid);
        if !group_alive && queue_job_exit_code_path_exists(&job) {
            let exit_code = read_exit_code(job.exit_code_path.as_deref());
            let state = if exit_code == Some(0) {
                "succeeded"
            } else {
                "failed"
            };
            if finish(&conn, &job, state, exit_code, process_guard.peak()) {
                return;
            }
            continue;
        }
        if queue_job_timed_out(&job) {
            let job = match stop_recovered_queue_job_conn(&conn, &job, pgid, cancel_grace_seconds) {
                Ok(job) => job,
                Err(error) => {
                    eprintln!(
                        "queue recovered job {job_id} could not be stopped; retrying: {error:#}"
                    );
                    continue;
                }
            };
            let exit_code = read_exit_code(job.exit_code_path.as_deref());
            if finish(&conn, &job, "timed_out", exit_code, process_guard.peak()) {
                return;
            }
            continue;
        }
        if let Some(trip) = process_guard.sample(pgid) {
            if let Err(error) = mark_queue_job_process_limit_terminating_conn(&conn, &job.id, &trip)
            {
                eprintln!("queue process guard could not record {}: {error:#}", job.id);
            }
            terminate_process_group_with_grace(pgid, cancel_grace_seconds);
            let exit_code = read_exit_code(job.exit_code_path.as_deref());
            let job = get_queue_job_runtime_conn(&conn, &job.id)
                .ok()
                .flatten()
                .unwrap_or(job);
            let final_state =
                forced_terminal_state_for_holding_reason(job.holding_reason.as_deref())
                    .unwrap_or("process_limit_exceeded");
            if finish(&conn, &job, final_state, exit_code, process_guard.peak()) {
                return;
            }
            continue;
        }
        process_guard
            .persist_peak(|peak| record_queue_job_peak_processes_conn(&conn, &job.id, peak));
        let memory_trip = job.memory_bytes.and_then(|limit| {
            if Instant::now() < next_memory_check {
                return None;
            }
            next_memory_check = Instant::now() + PERF_MEMORY_SAMPLE_INTERVAL;
            let rss = process_group_rss_bytes(pgid);
            let host = host_memory_capacity();
            perf_memory_sample_trip(
                limit,
                rss,
                host,
                admission_policy.memory_min_free_bytes,
                &mut failed_memory_samples,
            )
        });
        if let Some(trip) = memory_trip {
            if let Err(error) = mark_queue_job_memory_terminating_conn(&conn, &job.id, &trip) {
                eprintln!(
                    "queue perf memory guard could not record {}: {error:#}",
                    job.id
                );
            }
            terminate_process_group_with_grace(pgid, cancel_grace_seconds);
            let exit_code = read_exit_code(job.exit_code_path.as_deref());
            let job = get_queue_job_runtime_conn(&conn, &job.id)
                .ok()
                .flatten()
                .unwrap_or(job);
            let final_state =
                forced_terminal_state_for_holding_reason(job.holding_reason.as_deref())
                    .unwrap_or("memory_exceeded");
            if finish(&conn, &job, final_state, exit_code, process_guard.peak()) {
                return;
            }
            continue;
        }
        if !group_alive
            && !process_exists(pid)
            && finish(&conn, &job, "failed", None, process_guard.peak())
        {
            return;
        }
    }
}

/// A recovered job's stop, on its poller thread: cancels and displacements
/// keep the job's own grace and any deadline set before the restart; the
/// runaway guards use the server's grace as before. Returns the re-read row.
fn stop_recovered_queue_job_conn(
    conn: &Connection,
    job: &QueueJobRuntimeRecord,
    pgid: i64,
    default_grace_seconds: u64,
) -> Result<QueueJobRuntimeRecord> {
    if matches!(
        job.holding_reason.as_deref(),
        Some("memory_terminating" | "process_limit_terminating")
    ) {
        terminate_process_group_with_grace(pgid, default_grace_seconds);
    } else {
        let mut job = job.clone();
        job.process_group_id = Some(pgid);
        stop_queue_job_and_wait_conn(conn, &job, default_grace_seconds, None, None)?;
    }
    Ok(get_queue_job_runtime_conn(conn, &job.id)?.unwrap_or_else(|| job.clone()))
}

fn queue_job_timed_out(job: &QueueJobRuntimeRecord) -> bool {
    queue_job_timed_out_at(job, OffsetDateTime::now_utc())
}

fn queue_job_timed_out_at(job: &QueueJobRuntimeRecord, now_utc: OffsetDateTime) -> bool {
    if job.timeout_seconds <= 0 {
        return false;
    }
    let Some(started_at) = job.started_at.as_deref() else {
        return false;
    };
    let Some(elapsed_seconds) = queue_elapsed_since(started_at, now_utc) else {
        return false;
    };
    elapsed_seconds >= job.timeout_seconds
}

fn queue_elapsed_since(value: &str, now_utc: OffsetDateTime) -> Option<i64> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(parsed) = OffsetDateTime::parse(value, &Rfc3339) {
        return Some((now_utc - parsed).whole_seconds());
    }
    let parsed = parse_python_naive_datetime(value)?;
    Some((local_now_naive(now_utc)? - parsed).whole_seconds())
}

#[cfg(test)]
fn mark_queue_job_cancelling_conn(conn: &Connection, job_id: &str) -> Result<()> {
    conn.execute(
        r#"
        UPDATE queue_jobs
        SET holding_reason = 'cancelling'
        WHERE id = ?1 AND state = 'running'
        "#,
        params![job_id],
    )?;
    Ok(())
}

fn mark_queue_job_displacing_conn(conn: &Connection, job_id: &str) -> Result<()> {
    conn.execute(
        r#"
        UPDATE queue_jobs
        SET holding_reason = 'displacing'
        WHERE id = ?1 AND state = 'running'
        "#,
        params![job_id],
    )?;
    Ok(())
}

fn forced_terminal_state_for_holding_reason(holding_reason: Option<&str>) -> Option<&'static str> {
    match holding_reason {
        Some("cancelling") => Some("cancelled"),
        Some("displacing") => Some("displaced"),
        Some("memory_terminating") => Some("memory_exceeded"),
        Some("process_limit_terminating") => Some("process_limit_exceeded"),
        _ => None,
    }
}

fn finish_queue_job_in_state_dir_if_running(
    state_dir: &Path,
    message_queue_db_path: &Path,
    job_id: &str,
    state: &str,
    exit_code: Option<i64>,
    cancel_grace_seconds: u64,
    admission_policy: QueueAdmissionPolicy,
) -> Result<()> {
    let db_path = state_dir.join("queue_runner.db");
    let conn = open_queue_jobs_connection(&db_path)?;
    init_queue_jobs_schema(&conn)?;
    let Some(job) = get_queue_job_runtime_conn(&conn, job_id)? else {
        return Ok(());
    };
    if job.state != "running" {
        return Ok(());
    }
    let final_state =
        forced_terminal_state_for_holding_reason(job.holding_reason.as_deref()).unwrap_or(state);
    finish_queue_job_conn(
        &conn,
        &job,
        final_state,
        exit_code,
        Some(message_queue_db_path),
    )?;
    let _ = admit_pending_queue_jobs_conn(
        &conn,
        state_dir,
        message_queue_db_path,
        cancel_grace_seconds,
        admission_policy,
        true,
    );
    Ok(())
}

fn finish_queue_job_conn(
    conn: &Connection,
    job: &QueueJobRuntimeRecord,
    state: &str,
    exit_code: Option<i64>,
    message_queue_db_path: Option<&Path>,
) -> Result<()> {
    finish_queue_job_conn_with_policy(conn, job, state, exit_code, message_queue_db_path, None)
}

/// An owner-forced run stopped for host memory pressure goes back to
/// `pending` at its original place in line, with its wait clock restarted and
/// the forced mark cleared, so from then on it is an ordinary queued job
/// (sm#1627). Its agent is told the next run starts from scratch. Returns
/// false for any other job or stop, which finishes as usual.
fn requeue_owner_forced_job_after_host_pressure_conn(
    conn: &Connection,
    job_id: &str,
    message_queue_db_path: Option<&Path>,
) -> Result<bool> {
    let Some(job) = get_queue_job_runtime_conn(conn, job_id)? else {
        return Ok(false);
    };
    let detail = job
        .termination_detail_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<JsonValue>(raw).ok());
    let host_pressure = detail
        .as_ref()
        .and_then(|detail| detail.get("cause"))
        .and_then(JsonValue::as_str)
        == Some(MEMORY_GUARD_HOST_PRESSURE);
    if job.state != "running" || job.owner_forced_at.is_none() || !host_pressure {
        return Ok(false);
    }
    // A stopped writer may have left partial data. Finish it normally instead
    // of silently replaying a command that may append or skip existing files.
    if crate::managed_artifacts::queue::has_outputs(conn, job_id)? {
        return Ok(false);
    }
    // Keeping queued_at keeps the job's place; stretching the wait limit by
    // the time already spent gives it the full wait again.
    let waited = queue_elapsed_since(&job.queued_at, OffsetDateTime::now_utc())
        .unwrap_or(0)
        .max(0);
    let changed = conn.execute(
        r#"
        UPDATE queue_jobs
        SET state = 'pending',
            holding_reason = NULL,
            termination_detail_json = NULL,
            owner_forced_at = NULL,
            started_at = NULL,
            pid = NULL,
            process_group_id = NULL,
            exit_code = NULL,
            process_limit = NULL,
            peak_process_count = NULL,
            max_wait_seconds = max_wait_seconds + ?2
        WHERE id = ?1 AND state = 'running'
        "#,
        params![job.id, waited],
    )?;
    if changed == 0 {
        return Ok(false);
    }
    // A stale exit receipt would make recovery finish the next run at once.
    if let Some(path) = job.exit_code_path.as_deref() {
        let _ = fs::remove_file(path);
    }
    let detail_bytes = |key: &str| {
        detail
            .as_ref()
            .and_then(|detail| detail.get(key))
            .and_then(JsonValue::as_i64)
    };
    let memory_text = match (
        detail_bytes("host_available_bytes"),
        detail_bytes("effective_reserve_bytes"),
    ) {
        (Some(available), Some(reserve)) => format!(
            " ({} free, {} reserve)",
            memory_amount_text(available),
            memory_amount_text(reserve)
        ),
        _ => String::new(),
    };
    if let Some(log_path) = job.log_path.as_deref() {
        if let Ok(mut log) = OpenOptions::new().append(true).open(log_path) {
            use std::io::Write as _;
            let _ = writeln!(
                log,
                "\n[sm queue] Stopped: the Mac ran low on memory{memory_text}. This run was started early by the owner, so the job is back in the queue; the next run starts from scratch."
            );
        }
    }
    let label = if job.label.trim().is_empty() {
        &job.id
    } else {
        &job.label
    };
    eprintln!(
        "queue job {} requeued after host memory pressure stopped its owner-forced run",
        job.id
    );
    let target = job
        .notify_session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let (Some(target), Some(message_queue_db_path)) = (target, message_queue_db_path) {
        let text = format!(
            "[sm queue] {label} was started early by the owner, and sm stopped it because the Mac ran low on memory{memory_text}. It is back in the queue at its original place and will run again from scratch; you will get its completion as usual. Log: {}. ID: {}",
            job.log_path.as_deref().unwrap_or("-"),
            job.id
        );
        if let Err(error) = RetainedQueueStore::new(message_queue_db_path.to_path_buf())
            .enqueue_message_once_with_metadata(
                &format!(
                    "queue-requeued-{}-{}",
                    job.id,
                    job.owner_forced_at.as_deref().unwrap_or("")
                ),
                target,
                &text,
                "sequential",
                QueueMessageMetadata {
                    message_category: Some("queue-completion".to_owned()),
                    ..QueueMessageMetadata::default()
                },
            )
        {
            eprintln!(
                "queue job {} requeue notice could not be queued: {error:#}",
                job.id
            );
        }
    }
    Ok(true)
}

fn finish_queue_job_conn_with_policy(
    conn: &Connection,
    job: &QueueJobRuntimeRecord,
    state: &str,
    exit_code: Option<i64>,
    message_queue_db_path: Option<&Path>,
    admission_policy: Option<QueueAdmissionPolicy>,
) -> Result<()> {
    if state == "memory_exceeded"
        && requeue_owner_forced_job_after_host_pressure_conn(conn, &job.id, message_queue_db_path)?
    {
        return Ok(());
    }
    let finished_at = now_rfc3339();
    let changed = conn.execute(
        r#"
        UPDATE queue_jobs
        SET state = ?2,
            holding_reason = CASE WHEN ?2 = 'wait_expired' THEN holding_reason ELSE NULL END,
            termination_detail_json = CASE
                WHEN ?2 IN ('memory_exceeded', 'process_limit_exceeded', 'wait_expired', 'cancelled') THEN termination_detail_json
                ELSE NULL
            END,
            finished_at = ?3,
            exit_code = ?4,
            completion_notification_required = 1
        WHERE id = ?1 AND state NOT IN ('succeeded', 'failed', 'timed_out', 'wait_expired', 'cancelled', 'displaced', 'memory_exceeded', 'process_limit_exceeded', 'host_restart', 'ended')
        "#,
        params![job.id, state, finished_at, exit_code],
    )?;
    if changed == 0 {
        return Ok(());
    }
    let notify_result = record_queue_job_completion_notification_conn(
        conn,
        job,
        state,
        exit_code,
        &finished_at,
        message_queue_db_path,
        admission_policy,
    );
    if conn.is_autocommit() {
        notify_queue_job_terminal();
    }
    notify_result?;
    Ok(())
}

fn retry_unnotified_queue_job_completions_conn(
    conn: &Connection,
    message_queue_db_path: &Path,
    admission_policy: Option<QueueAdmissionPolicy>,
) -> Result<usize> {
    let mut statement = conn.prepare(
        r#"
        SELECT id
        FROM queue_jobs
        WHERE state IN ('succeeded', 'failed', 'timed_out', 'wait_expired', 'cancelled', 'displaced', 'memory_exceeded', 'process_limit_exceeded', 'host_restart', 'ended')
          AND completion_notification_required = 1
          AND completion_notified_at IS NULL
        ORDER BY finished_at, id
        "#,
    )?;
    let job_ids = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(statement);

    let mut notified = 0;
    for job_id in job_ids {
        let Some(job) = get_queue_job_runtime_conn(conn, &job_id)? else {
            continue;
        };
        let finished_at = job.finished_at.as_deref().unwrap_or(&job.queued_at);
        if record_queue_job_completion_notification_conn(
            conn,
            &job,
            &job.state,
            job.exit_code,
            finished_at,
            Some(message_queue_db_path),
            admission_policy,
        )? {
            notified += 1;
        }
    }
    Ok(notified)
}

/// Finishes artifact bookkeeping that a job's completion deferred because the
/// artifact store was unavailable. At most every 30 seconds: each attempt
/// waits out the store's busy timeout while a long writer holds it.
fn retry_deferred_artifact_completions_conn(conn: &Connection, message_queue_db_path: &Path) {
    static LAST_ATTEMPT: Mutex<Option<Instant>> = Mutex::new(None);
    {
        let mut last = LAST_ATTEMPT.lock().unwrap_or_else(|e| e.into_inner());
        if last
            .is_some_and(|at| at.elapsed() < StdDuration::from_secs(ARTIFACT_STORE_RETRY_SECONDS))
        {
            return;
        }
        *last = Some(Instant::now());
    }
    let ids = conn
        .prepare(
            "SELECT s.job_id FROM queue_artifact_submissions s JOIN queue_jobs j ON j.id = s.job_id
             WHERE s.completed = 0 AND j.state NOT IN ('pending', 'running')",
        )
        .and_then(|mut statement| {
            statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        });
    let ids = match ids {
        Ok(ids) => ids,
        Err(error) => {
            eprintln!("deferred artifact completions not listed: {error:#}");
            return;
        }
    };
    for id in ids {
        if let Err(error) =
            crate::managed_artifacts::queue::complete(conn, &id, Some(message_queue_db_path))
        {
            // One bad record must not starve the rest.
            eprintln!("artifact completion deferred for {id}: {error:#}");
        }
    }
}

fn record_queue_job_completion_notification_conn(
    conn: &Connection,
    job: &QueueJobRuntimeRecord,
    state: &str,
    exit_code: Option<i64>,
    finished_at: &str,
    message_queue_db_path: Option<&Path>,
    admission_policy: Option<QueueAdmissionPolicy>,
) -> Result<bool> {
    // Commit the terminal queue state before artifact bookkeeping or external
    // notifications. The durable notification-required flag retries a crash
    // between that commit and completion.
    if !conn.is_autocommit() {
        return Ok(false);
    }
    // The wake does not wait for artifact bookkeeping: a long artifact-store
    // writer would otherwise silence it for hours. The completion retry loop
    // finishes the bookkeeping once the store is writable (sm#2378).
    if let Err(error) =
        crate::managed_artifacts::queue::complete(conn, &job.id, message_queue_db_path)
    {
        eprintln!("artifact completion deferred for {}: {error:#}", job.id);
    }
    let Some(completion_notified_at) = queue_job_completion_notified_at(
        job,
        state,
        exit_code,
        finished_at,
        message_queue_db_path,
        admission_policy,
    )?
    else {
        return Ok(false);
    };
    let changed = conn.execute(
        r#"
        UPDATE queue_jobs
        SET completion_notified_at = COALESCE(completion_notified_at, ?2)
        WHERE id = ?1
        "#,
        params![job.id, completion_notified_at],
    )?;
    Ok(changed == 1)
}

/// Application owners re-read their durable jobs when notified. The durable
/// terminal row is the recovery mechanism if no listener is present.
pub fn owned_job_terminal_notify() -> &'static tokio::sync::Notify {
    static NOTIFY: OnceLock<tokio::sync::Notify> = OnceLock::new();
    NOTIFY.get_or_init(tokio::sync::Notify::new)
}

static QUEUE_JOB_TERMINAL_SEQ: AtomicU64 = AtomicU64::new(0);

/// Generation counter incremented whenever a queue job commits a terminal state.
/// Paired with [`queue_job_terminal_notify`] so listeners cannot miss a wake
/// while running a pass (sm#2787).
pub fn queue_job_terminal_seq() -> u64 {
    QUEUE_JOB_TERMINAL_SEQ.load(Ordering::Acquire)
}

/// Signalled whenever any queue job commits a terminal state so `sm await`
/// waiters on that job end promptly instead of waiting for the 5-minute claim
/// sync pass (sm#2787).
pub fn queue_job_terminal_notify() -> &'static tokio::sync::Notify {
    static NOTIFY: OnceLock<tokio::sync::Notify> = OnceLock::new();
    NOTIFY.get_or_init(tokio::sync::Notify::new)
}

pub(crate) fn notify_queue_job_terminal() {
    QUEUE_JOB_TERMINAL_SEQ.fetch_add(1, Ordering::Release);
    queue_job_terminal_notify().notify_waiters();
}

fn queue_job_completion_notified_at(
    job: &QueueJobRuntimeRecord,
    state: &str,
    exit_code: Option<i64>,
    finished_at: &str,
    message_queue_db_path: Option<&Path>,
    admission_policy: Option<QueueAdmissionPolicy>,
) -> Result<Option<String>> {
    if job.completion_notified_at.is_some() {
        return Ok(None);
    }
    if job.owner.is_some() {
        owned_job_terminal_notify().notify_waiters();
        return Ok(Some(now_rfc3339()));
    }
    let Some(target_session_id) = job
        .notify_session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(Some(now_rfc3339()));
    };
    let Some(message_queue_db_path) = message_queue_db_path else {
        return Ok(None);
    };
    let text = if job.job_type == shell::SHELL_JOB_TYPE {
        // The agent's own shell reports an ended command; only a stop is news.
        match shell::completion_text(job, state, finished_at) {
            Some(text) => text,
            None => return Ok(Some(now_rfc3339())),
        }
    } else {
        queue_job_completion_text_with_policy(job, state, exit_code, finished_at, admission_policy)
    };
    let queue = RetainedQueueStore::new(message_queue_db_path.to_path_buf());
    // A revived job already sent a false completion under the plain id; its real
    // completion needs its own id or the once-only enqueue rejects it.
    let message_id = match job.revived_at.as_deref() {
        Some(revived_at) => format!("queue-completion-{}-revived-{revived_at}", job.id),
        None => format!("queue-completion-{}", job.id),
    };
    queue.enqueue_message_once_with_metadata(
        &message_id,
        target_session_id,
        &text,
        "sequential",
        QueueMessageMetadata {
            message_category: Some("queue-completion".to_owned()),
            ..QueueMessageMetadata::default()
        },
    )?;
    Ok(Some(now_rfc3339()))
}

/// What Start now shows before the owner overrides the queue (sm#1627):
/// every rule that would keep the job waiting, as warnings, with the memory
/// picture the owner weighs them against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueueStartCheck {
    pub job_id: String,
    pub state: String,
    pub warnings: Vec<String>,
    pub memory_available_bytes: Option<i64>,
    pub memory_reserve_bytes: i64,
    /// Declared budget, else the most memory past runs with the same label
    /// and type used.
    pub memory_estimate_bytes: Option<i64>,
    /// `declared` or `past_runs`.
    pub memory_estimate_source: Option<String>,
    pub past_runs: usize,
    /// One sentence when starting now endangers the Mac's memory; `None`
    /// otherwise. Start now asks before taking this risk and nothing else:
    /// skipping the line and slot limits is what the owner asked for.
    pub risk: Option<String>,
}

impl RetainedQueueStore {
    /// Builds the Start now check. `past_peak` maps earlier runs' job ids to
    /// their peak memory and sampled-run count.
    pub fn start_check_in_state_dir(
        state_dir: &Path,
        job_id: &str,
        policy: QueueAdmissionPolicy,
        past_peak: impl FnOnce(&[String]) -> Option<(i64, usize)>,
    ) -> Result<Option<QueueStartCheck>> {
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db"))?;
        init_queue_jobs_schema(&conn)?;
        let Some(job) = get_queue_job_runtime_conn(&conn, job_id)? else {
            return Ok(None);
        };
        let jobs = admission_runtime_records_conn(&conn, policy)?;
        let earlier: Vec<String> = {
            let mut statement = conn.prepare(
                r#"
                SELECT id FROM queue_jobs
                WHERE label = ?1 AND type = ?2 AND id != ?3 AND started_at IS NOT NULL
                ORDER BY queued_at DESC
                LIMIT 20
                "#,
            )?;
            let ids = statement
                .query_map(params![job.label, job.job_type, job.id], |row| row.get(0))?
                .collect::<std::result::Result<_, _>>()?;
            ids
        };
        let past = if earlier.is_empty() {
            None
        } else {
            past_peak(&earlier)
        };
        Ok(Some(queue_start_check(
            &job,
            &jobs,
            policy,
            host_memory_capacity().map(|(_, available)| available),
            past,
        )))
    }
}

fn queue_start_check(
    job: &QueueJobRuntimeRecord,
    jobs: &[QueueJobRuntimeRecord],
    policy: QueueAdmissionPolicy,
    available: Option<i64>,
    past: Option<(i64, usize)>,
) -> QueueStartCheck {
    let reserve = effective_memory_reserve_bytes(policy.memory_min_free_bytes);
    let (estimate, source) = match (job.memory_bytes, past) {
        (Some(declared), _) => (Some(declared), Some("declared")),
        (None, Some((peak, _))) => (Some(peak), Some("past_runs")),
        (None, None) => (None, None),
    };
    let mut warnings = Vec::new();
    if job.state == "pending" {
        let running = running_queue_job_count(jobs, None);
        if !own_budget(&job.job_type) && running as i64 >= policy.max_running_jobs {
            warnings.push(format!(
                "All {} job slots are in use ({running} running).",
                policy.max_running_jobs
            ));
        }
        let type_max = policy.max_concurrent_jobs(&job.job_type);
        if running_queue_job_count(jobs, Some(&job.job_type)) >= type_max {
            warnings.push(format!("All {type_max} {} slots are in use.", job.job_type));
        }
        for perf in jobs
            .iter()
            .filter(|other| other.holds_slot() && other.job_type == "perf")
        {
            warnings.push(format!(
                "A perf job is running ({}). Starting now shares the machine with its measurement.",
                perf.label
            ));
        }
        if job.job_type == "perf" {
            if running_queue_job_count(jobs, Some("tests"))
                + running_queue_job_count(jobs, Some("review"))
                > 0
            {
                warnings.push(
                    "Tests are running; perf jobs normally wait for a quiet machine.".to_owned(),
                );
            }
            if perf_cooldown_active(jobs, policy) {
                warnings.push("The machine is cooling down after the last perf job.".to_owned());
            }
            if perf_blocked_by_tests_after_perf(jobs) {
                warnings
                    .push("Tests queued after the last perf job normally run first.".to_owned());
            }
        }
        match available {
            None => warnings.push("Free memory is unknown right now.".to_owned()),
            Some(available) if available < reserve => warnings.push(format!(
                "The Mac is already below its memory safety reserve ({} free, {} reserve).",
                memory_amount_text(available),
                memory_amount_text(reserve)
            )),
            Some(available) => match estimate {
                Some(estimate) if estimate.saturating_add(reserve) > available => {
                    warnings.push(format!(
                        "Needs about {} ({}); {} is free and {} is kept in reserve.",
                        memory_amount_text(estimate),
                        if source == Some("declared") {
                            "its declared budget"
                        } else {
                            "the most past runs used"
                        },
                        memory_amount_text(available),
                        memory_amount_text(reserve)
                    ))
                }
                Some(_) => {}
                None => warnings.push(
                    "Its memory use is unknown: no declared budget and no past runs.".to_owned(),
                ),
            },
        }
        let ahead = jobs
            .iter()
            .filter(|other| {
                other.state == "pending"
                    && other.job_type == job.job_type
                    && (&other.queued_at, &other.id) < (&job.queued_at, &job.id)
            })
            .count();
        if ahead > 0 {
            warnings.push(format!(
                "{ahead} queued {} job{} ahead of this one.",
                job.job_type,
                if ahead == 1 { " is" } else { "s are" }
            ));
        }
    }
    QueueStartCheck {
        job_id: job.id.clone(),
        state: job.state.clone(),
        warnings,
        memory_available_bytes: available,
        memory_reserve_bytes: reserve,
        memory_estimate_bytes: estimate,
        memory_estimate_source: source.map(str::to_owned),
        past_runs: past.map_or(0, |(_, runs)| runs),
        risk: (job.state == "pending")
            .then(|| queue_start_memory_risk(available, reserve, estimate))
            .flatten(),
    }
}

/// Unknown free memory or an unknown estimate is not a risk to name: admission
/// does not hold for them either.
fn queue_start_memory_risk(
    available: Option<i64>,
    reserve: i64,
    estimate: Option<i64>,
) -> Option<String> {
    let available = available?;
    if available < reserve {
        return Some(format!(
            "The Mac is already low on memory: {} free, below the {} it keeps in reserve.",
            memory_amount_text(available),
            memory_amount_text(reserve)
        ));
    }
    let estimate = estimate?;
    (estimate.saturating_add(reserve) > available).then(|| {
        format!(
            "It needs about {}, and the Mac has {} free beyond its {} reserve.",
            memory_amount_text(estimate),
            memory_amount_text(available - reserve),
            memory_amount_text(reserve)
        )
    })
}

/// Human-readable scheduler context, shared by enqueue/status responses.
/// The reason is persisted scheduler state; blockers come from the current
/// queue snapshot and may have advanced since that scheduler pass.
pub fn queue_hold_explanation(
    job: &QueueJobRecord,
    jobs: &[QueueJobRecord],
    policy: QueueAdmissionPolicy,
) -> Option<JsonValue> {
    if job.state != "pending" {
        return None;
    }
    let reason = job.holding_reason.as_deref().unwrap_or("");
    // Shell jobs take no slot, so they never hold another job back.
    let running: Vec<_> = jobs
        .iter()
        .filter(|j| j.holds_slot() && j.id != job.id)
        .collect();
    let perf = jobs
        .iter()
        .filter(|j| j.state == "pending" && j.job_type == "perf")
        .min_by_key(|j| (&j.queued_at, &j.id));
    let names = |items: &[&QueueJobRecord]| {
        let mut names = items
            .iter()
            .take(5)
            .map(|j| format!("{} ({})", j.label, j.id))
            .collect::<Vec<_>>();
        if items.len() > 5 {
            names.push(format!("{} more jobs", items.len() - 5));
        }
        names.join(", ")
    };
    let mut blockers: Vec<&QueueJobRecord> = Vec::new();
    let mut queued_ahead = 0;
    let (summary, detail) = match reason {
        "artifact_writer" => ("waiting for an artifact writer".into(),"Another running job writes one of these outputs. This job retries after that writer finishes; it retains its existing admission deadline.".into()),
        "disk_space" => ("waiting for disk space".into(),"The declared output and outstanding writes must fit above the filesystem's free-space floor. Retries automatically within the artifact disk wait window.".into()),
        "thawing" => ("waiting for artifact inputs to thaw".into(),"Frozen inputs must be restored before this job starts. Retries automatically within the artifact disk wait window.".into()),
        "local_wall" => (
            "waiting for local agent restoration".into(),
            "The server is restoring this agent's sandbox and host services. The command remains pending and retries automatically; other eligible jobs can run.".into(),
        ),
        "awaiting_tests" => {
            blockers = running.iter().copied().filter(|j| j.job_type == "tests").collect();
            let detail = if !blockers.is_empty() {
                let mut text = format!("Waiting for running test jobs: {}.", names(&blockers));
                if let Some(perf) = perf {
                    if job.job_type != "perf" || jobs.iter().any(|j| j.state == "pending" && j.job_type != "perf" && j.holding_reason.as_deref() == Some("awaiting_tests")) {
                        text.push_str(&format!(" New jobs are paused so performance job {} ({}) can get a quiet window; this also holds newly submitted test and background jobs.", perf.label, perf.id));
                    } else {
                        text.push_str(&format!(" Performance job {} ({}) needs a test-free window.", perf.label, perf.id));
                    }
                }
                text
            } else {
                blockers = jobs.iter().filter(|j| j.state == "pending" && j.job_type == "tests" && j.id != job.id).collect();
                if job.job_type == "perf" && !blockers.is_empty() {
                    format!("Test jobs must get a turn before another performance run: {}.", names(&blockers))
                } else {
                    "The scheduler reports a test-job hold, but no blocking test job is present in the latest snapshot. The reason is refreshed on the next scheduler pass.".into()
                }
            };
            ("waiting for test jobs".to_owned(), detail)
        }
        "perf_running" => {
            blockers = running.iter().copied().filter(|j| j.job_type == "perf").collect();
            let detail = if blockers.is_empty() {
                "The scheduler reports an active performance run; it is no longer in the latest running snapshot. Awaiting the next scheduler pass.".into()
            } else {
                format!("Performance job {} has an exclusive quiet window. New jobs are paused while it runs; after it finishes the scheduler reevaluates queued work.", names(&blockers))
            };
            ("waiting for the performance run to finish".into(), detail)
        }
        "local_model" => (
            "waiting for the local model to unload".into(),
            "Performance runs wait until the local model has stopped. A failed unload keeps admission blocked.".into(),
        ),
        "perf_cooldown" => (
            "waiting for performance cooldown".into(),
            format!("The scheduler is enforcing the {}-second performance cooldown between runs. Admission retries automatically when the cooldown ends.", policy.perf_cooldown_seconds),
        ),
        "concurrency_cap" => {
            let global = !own_budget(&job.job_type) && running.iter().filter(|j| !own_budget(&j.job_type)).count() as i64 >= policy.max_running_jobs;
            blockers = running.iter().copied().filter(|j| if global { !own_budget(&j.job_type) } else { j.job_type == job.job_type }).collect();
            let limit = if global { format!("global limit of {} running jobs", policy.max_running_jobs) }
                else { format!("{} limit of {} running jobs", job.job_type, policy.max_concurrent_jobs(&job.job_type)) };
            let mut detail = if blockers.is_empty() {
                format!("The scheduler reports the {limit}, but no matching running jobs are present in the latest snapshot. Awaiting the next scheduler pass.")
            } else {
                format!("Waiting for an available slot ({limit}; {} held). Holding slots: {}.", blockers.len(), names(&blockers))
            };
            let near_idle: Vec<_> = jobs.iter().filter(|j| j.state == "running" && j.near_idle_since.is_some()).collect();
            if !near_idle.is_empty() {
                detail.push_str(&format!(" Near-idle, not holding slots: {}.", names(&near_idle)));
            }
            let ahead: Vec<&QueueJobRecord> = jobs
                .iter()
                .filter(|j| j.state == "pending" && j.job_type == job.job_type && (&j.queued_at, &j.id) < (&job.queued_at, &job.id))
                .collect();
            queued_ahead = ahead.len();
            if ahead.is_empty() {
                detail.push_str(&format!(" No queued {} jobs are ahead of this one.", job.job_type));
            } else {
                detail.push_str(&format!(" Queued {} jobs ahead of this one ({}): {}.", job.job_type, ahead.len(), names(&ahead)));
            }
            ("waiting for an available job slot".into(), detail)
        }
        "memory_pressure" if job.memory_bytes.is_none() => (
            "waiting for safe memory headroom".into(),
            {
                let reserve = effective_memory_reserve_bytes(policy.memory_min_free_bytes);
                let available = host_memory_capacity().map(|(_, available)| available);
                format!(
                    "The Mac is below its memory safety reserve (available: {}, reserve: {}), so no job starts until memory recovers. Admission retries every {} seconds and gives up after {} seconds.",
                    available.map_or_else(|| "unknown".to_owned(), memory_amount_text),
                    memory_amount_text(reserve),
                    policy.resource_retry_interval_seconds,
                    job.max_wait_seconds
                )
            },
        ),
        "memory_pressure" => (
            "waiting for safe memory headroom".into(),
            {
                let reserve = effective_memory_reserve_bytes(policy.memory_min_free_bytes);
                let owed: Vec<_> = jobs
                    .iter()
                    .filter(|j| j.state == "running" && j.memory_bytes.is_some_and(|b| b > 0))
                    .map(|j| (j.memory_bytes, j.process_group_id.or(j.pid)))
                    .collect();
                let committed = if owed.is_empty() {
                    0
                } else {
                    let pgids: Vec<i64> = owed.iter().filter_map(|(_, pgid)| *pgid).collect();
                    unused_memory_commitments(owed, &running_job_memory(&pgids))
                };
                let required = job
                    .memory_bytes
                    .unwrap_or(0)
                    .saturating_add(committed)
                    .saturating_add(reserve);
                let available = host_memory_capacity().map(|(_, available)| available);
                format!(
                    "Available memory: {}. Required: {} ({} job budget + {} that running jobs declared and have not used yet + {} safety reserve). Admission retries every {} seconds and gives up after {} seconds.",
                    available.map_or_else(|| "unknown".to_owned(), memory_amount_text),
                    memory_amount_text(required),
                    memory_amount_text(job.memory_bytes.unwrap_or(0)),
                    memory_amount_text(committed),
                    memory_amount_text(reserve),
                    policy.resource_retry_interval_seconds,
                    job.max_wait_seconds
                )
            },
        ),
        "awaiting_displacement" => {
            blockers = running.iter().copied().filter(|j| j.holding_reason.as_deref() == Some("displacing") || (j.job_type == "background" && j.stop_requested_at.is_some())).collect();
            (
                "waiting for a stopping job to end".into(),
                format!("A performance job is waiting for {} to finish stopping within its stop grace. New jobs are paused until it has.", names(&blockers)),
            )
        }
        "resource_budget_missing" => (
            "waiting for resource budget metadata".into(),
            "This legacy performance job has no complete recorded resource budget and cannot be started safely; resubmit it with explicit CPU, memory, and time budgets.".into(),
        ),
        ARTIFACT_STORE_HOLD | SCHEDULER_ERROR_HOLD => {
            let detail = job.termination_detail.as_ref().filter(|detail| detail["cause"].as_str() == Some(reason));
            let error = detail.and_then(|d| d["error"].as_str()).unwrap_or("no error recorded");
            let since = detail.and_then(|d| d["since"].as_str()).map(|s| format!(" since {s}")).unwrap_or_default();
            if reason == ARTIFACT_STORE_HOLD {
                ("waiting for the artifact store".into(), format!(
                    "This job declares managed artifacts, and the artifact store has been unavailable{since} ({error}). Jobs without artifacts are not affected. Admission retries every {ARTIFACT_STORE_RETRY_SECONDS} seconds; the job gives up at its queue deadline."
                ))
            } else {
                ("waiting for the scheduler to recover".into(), format!(
                    "The scheduler's pass failed{since} ({error}), so it could not evaluate this job. It retries every 30 seconds; the job gives up at its queue deadline. If this persists, report it as an sm bug."
                ))
            }
        }
        "" if queue_elapsed_since(&job.queued_at, OffsetDateTime::now_utc())
            .is_some_and(|elapsed| elapsed > job.max_wait_seconds) => (
            "scheduler stalled".into(),
            "The scheduler has not evaluated this job, and its queue deadline has passed, so the scheduler is stalled. Report it as an sm bug with this job id.".into(),
        ),
        "" => ("not yet evaluated".into(), "The job is queued; the scheduler evaluates it on its next pass.".into()),
        other => (format!("waiting for {}", other.replace('_', " ")), format!("Scheduler hold: {}.", other.replace('_', " "))),
    };
    let blocker_seconds = blockers
        .iter()
        .filter_map(|blocker| queue_job_remaining_seconds(blocker))
        .max();
    let estimated_wait_seconds = match reason {
        "perf_running" => blocker_seconds
            .map(|seconds| seconds.saturating_add(policy.perf_cooldown_seconds.max(0))),
        "awaiting_tests" => {
            let perf_seconds = (job.job_type != "perf")
                .then(|| perf.map(|queued_perf| queued_perf.timeout_seconds.max(0)))
                .flatten()
                .unwrap_or(0);
            blocker_seconds.map(|seconds| {
                seconds
                    .saturating_add(perf_seconds)
                    .saturating_add(policy.perf_cooldown_seconds.max(0))
            })
        }
        "perf_cooldown" => Some(policy.perf_cooldown_seconds.max(0)),
        // Running blockers alone understate the wait for a job behind others.
        "concurrency_cap" if queued_ahead > 0 => None,
        _ => blocker_seconds,
    };
    let wait_remaining_seconds = queue_elapsed_since(&job.queued_at, OffsetDateTime::now_utc())
        .map(|elapsed| job.max_wait_seconds.saturating_sub(elapsed).max(0));
    Some(serde_json::json!({
        "summary": summary, "detail": detail,
        "estimated_wait_seconds": estimated_wait_seconds,
        "max_wait_seconds": job.max_wait_seconds,
        "wait_remaining_seconds": wait_remaining_seconds,
        "near_idle": jobs.iter().filter(|j| j.state == "running" && j.near_idle_since.is_some()).map(|j| serde_json::json!({"id":j.id,"label":j.label,"type":j.job_type})).collect::<Vec<_>>(),
        "blocking_jobs": blockers.iter().map(|j| serde_json::json!({"id":j.id,"label":j.label,"type":j.job_type,"state":j.state})).collect::<Vec<_>>()
    }))
}

fn queue_job_remaining_seconds(job: &QueueJobRecord) -> Option<i64> {
    if job.timeout_seconds <= 0 {
        return None;
    }
    let elapsed = queue_elapsed_since(job.started_at.as_deref()?, OffsetDateTime::now_utc())?;
    Some(job.timeout_seconds.saturating_sub(elapsed).max(0))
}

pub(crate) fn memory_amount_text(bytes: i64) -> String {
    const GIB: f64 = (1024_u64 * 1024 * 1024) as f64;
    format!("{:.1} GiB", bytes as f64 / GIB)
}

/// A bounded, path-safe readable alias; the durable ID prevents collisions.
pub fn queue_log_filename(label: &str, id: &str) -> String {
    let slug: String = label
        .chars()
        .take(100)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug.trim_matches('-');
    format!("{}--{id}.log", if slug.is_empty() { "job" } else { slug })
}

/// How sm's stop ended the job, for the completion notice (sm#2146).
fn queue_job_stop_text(job: &QueueJobRuntimeRecord, finished_at: &str) -> Option<String> {
    let requested_at = job.stop_requested_at.as_deref()?;
    let grace = job.stop_grace_seconds.unwrap_or(0);
    Some(if job.stop_signal.as_deref() == Some("SIGKILL") {
        format!(" stop=SIGKILL (still running {grace}s after SIGTERM)")
    } else {
        let after = parse_queue_datetime(finished_at)
            .and_then(|finished| queue_elapsed_since(requested_at, finished))
            .map_or_else(|| "?".to_owned(), |seconds| seconds.max(0).to_string());
        format!(" stop=SIGTERM (exited {after}s after it; grace {grace}s)")
    })
}

fn queue_job_completion_text_with_policy(
    job: &QueueJobRuntimeRecord,
    state: &str,
    exit_code: Option<i64>,
    finished_at: &str,
    admission_policy: Option<QueueAdmissionPolicy>,
) -> String {
    let runtime = queue_duration_text(job.started_at.as_deref(), Some(finished_at));
    let queue_end = job.started_at.as_deref().unwrap_or(finished_at);
    let queued = queue_duration_text(Some(&job.queued_at), Some(queue_end));
    let termination_detail = matches!(state, "memory_exceeded" | "process_limit_exceeded")
        .then(|| job.termination_detail_json.as_deref())
        .flatten()
        .and_then(|raw| serde_json::from_str::<JsonValue>(raw).ok());
    let mut termination_text = queue_job_termination_reason(state, termination_detail.as_ref())
        .map_or_else(String::new, |reason| format!(" termination={reason}"));
    if let Some(detail) = &termination_detail {
        termination_text.push_str(&if state == "process_limit_exceeded" {
            process_guard_detail_text(detail)
        } else {
            memory_guard_detail_text(detail)
        });
    }
    if let Some(stop) = queue_job_stop_text(job, finished_at) {
        termination_text.push_str(&stop);
    }
    let mut exit_text = exit_code.map_or_else(
        || " exit=unknown (no exit receipt; output is partial/non-evidence)".to_owned(),
        |code| format!(" exit={code}"),
    );
    if let Some(peak) = job.peak_process_count {
        exit_text.push_str(&format!(" peak_processes={peak}"));
    }
    let budget_text = if job.job_type == "perf" {
        format!(
            " budget=cpu:{}% gpu:{}% memory:{}B time:{}s",
            job.cpu_percent.unwrap_or(0),
            job.gpu_percent.unwrap_or(0),
            job.memory_bytes.unwrap_or(0),
            job.timeout_seconds
        )
    } else {
        String::new()
    };
    let mut wait_note = String::new();
    let wait_text = if state == "wait_expired" {
        let reason = job.holding_reason.as_deref().unwrap_or("not_admitted");
        if reason == "memory_pressure" {
            // Jobs that expired before sm#2514 recorded no reading; measure now.
            let detail = job
                .termination_detail_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<JsonValue>(raw).ok())
                .filter(|detail| detail["cause"].as_str() == Some(reason))
                .unwrap_or_else(|| {
                    let reserve = effective_memory_reserve_bytes(
                        admission_policy.unwrap_or_default().memory_min_free_bytes,
                    );
                    serde_json::json!({
                        "available_bytes": host_memory_capacity().map(|(_, available)| available),
                        "required_bytes": job.memory_bytes.unwrap_or(0).saturating_add(reserve),
                        "memory_budget_bytes": job.memory_bytes.unwrap_or(0),
                        "safety_reserve_bytes": reserve,
                    })
                });
            let amount = |key: &str| detail[key].as_i64().map(memory_amount_text);
            format!(
                " wait_reason=memory_pressure available={} required={} memory_budget={}{} safety_reserve={} max_wait={}s",
                amount("available_bytes").unwrap_or_else(|| "unknown".to_owned()),
                amount("required_bytes").unwrap_or_default(),
                amount("memory_budget_bytes").unwrap_or_default(),
                amount("unused_commitments_bytes")
                    .map(|committed| format!(" unused_commitments={committed}"))
                    .unwrap_or_default(),
                amount("safety_reserve_bytes").unwrap_or_default(),
                job.max_wait_seconds
            )
        } else {
            if let Some(blocker) = job
                .termination_detail_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<JsonValue>(raw).ok())
                .filter(|detail| detail["cause"].as_str() == Some(reason))
                .and_then(|detail| queue_wait_blocker_text(&detail))
            {
                let advice = match reason {
                    ARTIFACT_STORE_HOLD => "Resubmit once the artifact store is free, or with a longer --max-wait to keep waiting",
                    SCHEDULER_ERROR_HOLD => "This is an sm fault, not your job's. Resubmit; if it happens again, report it as an sm bug with this job id",
                    _ => "Resubmit with a longer --max-wait to keep waiting",
                };
                wait_note = format!(". Never started: the {blocker}. {advice}.");
            }
            format!(" wait_reason={reason} max_wait={}s", job.max_wait_seconds)
        }
    } else {
        String::new()
    };
    let revived_text = if job.revived_at.is_some() {
        " This supersedes the earlier failed exit=unknown notice, which was a false liveness reading."
    } else {
        ""
    };
    let cancel_text = if state == "cancelled" {
        job.termination_detail_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<JsonValue>(raw).ok())
            .map(|detail| queue_cancel_text(&detail))
            .unwrap_or_default()
    } else if state == "host_restart" {
        format!(
            " The Mac restarted{} while this job ran and killed it; sm does not resubmit it. \
             If it used a lot of memory it may have caused the restart: give it a memory budget before resubmitting.",
            crate::host_restart::system_boot_time()
                .map(|boot| format!(" at {}", crate::host_restart::clock_text(boot)))
                .unwrap_or_default()
        )
    } else {
        String::new()
    };
    format!(
        "[sm queue] {} completed: {}{}{}{}{} runtime={} queue={}.{cancel_text} Log: {}. ID: {}{}{}",
        if job.label.trim().is_empty() {
            &job.id
        } else {
            &job.label
        },
        state,
        termination_text,
        exit_text,
        budget_text,
        wait_text,
        runtime,
        queued,
        job.log_path.as_deref().unwrap_or("-"),
        job.id,
        wait_note,
        revived_text
    )
}

/// " Cancelled by X. Note: Y." from a cancel detail; empty for any other kind.
fn queue_cancel_text(detail: &JsonValue) -> String {
    if detail.get("kind").and_then(JsonValue::as_str) != Some("cancel") {
        return String::new();
    }
    let mut text = String::new();
    if let Some(by) = detail.get("cancelled_by").and_then(JsonValue::as_str) {
        text.push_str(&format!(" Cancelled by {by}."));
    }
    if let Some(note) = detail.get("note").and_then(JsonValue::as_str) {
        let note = note.split_whitespace().collect::<Vec<_>>().join(" ");
        let stop = if note.ends_with(['.', '!', '?']) {
            ""
        } else {
            "."
        };
        text.push_str(&format!(" Note: {note}{stop}"));
    }
    text
}

fn queue_duration_text(start: Option<&str>, end: Option<&str>) -> String {
    let Some(start) = start.and_then(parse_queue_datetime) else {
        return "-".to_owned();
    };
    let Some(end) = end.and_then(parse_queue_datetime) else {
        return "-".to_owned();
    };
    format!("{}s", (end - start).whole_seconds().max(0))
}

fn parse_queue_datetime(value: &str) -> Option<OffsetDateTime> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    OffsetDateTime::parse(value, &Rfc3339)
        .ok()
        .or_else(|| parse_python_naive_datetime(value).map(PrimitiveDateTime::assume_utc))
}

fn read_queue_job_exit_code_from_state_dir(state_dir: &Path, job_id: &str) -> Option<i64> {
    let db_path = state_dir.join("queue_runner.db");
    let conn = open_queue_jobs_connection(&db_path).ok()?;
    init_queue_jobs_schema(&conn).ok()?;
    let exit_code_path = get_queue_job_runtime_conn(&conn, job_id)
        .ok()
        .flatten()
        .and_then(|job| job.exit_code_path)?;
    read_exit_code(Some(&exit_code_path))
}

fn queue_job_exit_code_path_exists(job: &QueueJobRuntimeRecord) -> bool {
    job.exit_code_path
        .as_deref()
        .is_some_and(|path| Path::new(path).exists())
}

fn read_exit_code(path: Option<&str>) -> Option<i64> {
    let path = path?;
    fs::read_to_string(path).ok()?.trim().parse::<i64>().ok()
}

// Signals go straight through kill(2): spawning /bin/kill can fail when the host
// is out of process slots, and a lost signal must not pass for a delivered one.
fn terminate_process_group(pgid: i64, force: bool) {
    let Ok(pgid) = i32::try_from(pgid) else {
        return;
    };
    if pgid <= 0 {
        return;
    }
    let signal = if force {
        Signal::SIGKILL
    } else {
        Signal::SIGTERM
    };
    let _ = killpg(Pid::from_raw(pgid), signal);
}

/// The longest stop grace a job may ask for (`sm queue run --stop-grace`).
pub const MAX_QUEUE_STOP_GRACE_SECONDS: i64 = 3600;

/// How long sm waits between SIGTERM and SIGKILL when it stops this job:
/// its own `--stop-grace`, else the server's `cancel_grace_seconds`. The
/// runaway guards (memory, process cap) protect the host and always use the
/// server's (sm#2146).
fn queue_job_stop_grace_seconds(job: &QueueJobRuntimeRecord, default_grace_seconds: u64) -> u64 {
    if matches!(
        job.holding_reason.as_deref(),
        Some("memory_terminating" | "process_limit_terminating")
    ) {
        return default_grace_seconds;
    }
    job.stop_grace_seconds
        .and_then(|seconds| u64::try_from(seconds).ok())
        .unwrap_or(default_grace_seconds)
}

/// When sm SIGKILLs a job it is stopping, while it is still running; for
/// `sm queue status` and the cancel reply.
pub fn queue_job_stop_deadline_at(
    job: &QueueJobRecord,
    default_grace_seconds: u64,
) -> Option<String> {
    if job.state != "running" || job.stop_signal.as_deref() == Some("SIGKILL") {
        return None;
    }
    let requested = parse_queue_datetime(job.stop_requested_at.as_deref()?)?;
    let grace = job
        .stop_grace_seconds
        .unwrap_or(i64::try_from(default_grace_seconds).unwrap_or(i64::MAX));
    (requested + time::Duration::seconds(grace))
        .format(&Rfc3339)
        .ok()
}

/// Seconds until a job sm is stopping gets SIGKILL; `None` when sm has not
/// sent it SIGTERM.
fn queue_job_stop_remaining_seconds(
    job: &QueueJobRuntimeRecord,
    default_grace_seconds: u64,
    now_utc: OffsetDateTime,
) -> Option<i64> {
    let requested = job.stop_requested_at.as_deref()?;
    let grace =
        i64::try_from(queue_job_stop_grace_seconds(job, default_grace_seconds)).unwrap_or(i64::MAX);
    // An unreadable stamp must not keep a stop waiting forever.
    Some(queue_elapsed_since(requested, now_utc).map_or(0, |elapsed| grace.saturating_sub(elapsed)))
}

/// Starts a stop: SIGTERM to the job's group and its escaped processes, at
/// most once per job. The time and grace are recorded first, so another
/// caller, or the next server after a restart, waits out the same deadline
/// instead of interrupting a cleanup handler with a second SIGTERM.
fn begin_queue_job_stop_conn(
    conn: &Connection,
    job: &QueueJobRuntimeRecord,
    default_grace_seconds: u64,
    escaped: &[i64],
) -> Result<QueueJobRuntimeRecord> {
    let mut job = job.clone();
    if job.stop_requested_at.is_some() {
        return Ok(job);
    }
    let grace = queue_job_stop_grace_seconds(&job, default_grace_seconds);
    let requested_at = now_rfc3339();
    let claimed = conn.execute(
        "UPDATE queue_jobs
         SET stop_requested_at = ?2, stop_signal = 'SIGTERM', stop_grace_seconds = ?3,
             stop_escaped_pids = ?4
         WHERE id = ?1 AND stop_requested_at IS NULL",
        params![
            job.id,
            requested_at,
            i64::try_from(grace).unwrap_or(i64::MAX),
            serde_json::to_string(escaped)?
        ],
    )?;
    if claimed == 0 {
        return Ok(get_queue_job_runtime_conn(conn, &job.id)?.unwrap_or(job));
    }
    if let Some(pgid) = job.process_group_id.or(job.pid) {
        terminate_process_group(pgid, false);
        signal_processes(escaped, false);
    }
    job.stop_requested_at = Some(requested_at);
    job.stop_signal = Some("SIGTERM".to_owned());
    job.stop_grace_seconds = Some(i64::try_from(grace).unwrap_or(i64::MAX));
    job.stop_escaped_pids = escaped.to_vec();
    Ok(job)
}

/// A stopping job's recorded escaped descendants that are still alive.
fn queue_job_stop_escaped_alive(job: &QueueJobRuntimeRecord) -> bool {
    job.stop_escaped_pids.iter().any(|pid| process_exists(*pid))
}

/// SIGKILL for a job whose stop grace has run out, recorded once. `escaped`
/// is the list taken before SIGTERM when the caller has one.
fn kill_overdue_queue_job_conn(
    conn: &Connection,
    job: &mut QueueJobRuntimeRecord,
    default_grace_seconds: u64,
    escaped: Option<&[i64]>,
) -> Result<()> {
    if job.stop_signal.as_deref() == Some("SIGKILL")
        || queue_job_stop_remaining_seconds(job, default_grace_seconds, OffsetDateTime::now_utc())
            .is_none_or(|remaining| remaining > 0)
    {
        return Ok(());
    }
    if let Some(pgid) = job.process_group_id.or(job.pid) {
        terminate_process_group(pgid, true);
        match escaped {
            Some(escaped) => signal_processes(escaped, true),
            None => signal_processes(&escaped_job_processes(pgid), true),
        }
    }
    signal_processes(&job.stop_escaped_pids, true);
    job.stop_signal = Some("SIGKILL".to_owned());
    conn.execute(
        "UPDATE queue_jobs SET stop_signal = 'SIGKILL' WHERE id = ?1",
        params![job.id],
    )?;
    Ok(())
}

/// Stops a job and waits for its processes to end: SIGTERM once, then
/// SIGKILL when its grace runs out. Returns false if `wait_limit` passes
/// first; the job's watcher then carries the stop on to the deadline.
fn stop_queue_job_and_wait_conn(
    conn: &Connection,
    job: &QueueJobRuntimeRecord,
    default_grace_seconds: u64,
    mut child: Option<&mut QueueChild>,
    wait_limit: Option<StdDuration>,
) -> Result<bool> {
    let Some(pgid) = job.process_group_id.or(job.pid) else {
        return Ok(true);
    };
    // A stop already under way (e.g. before a restart) recorded its escaped
    // descendants; their parents may be gone, so tracing would miss them.
    let mut escaped = escaped_job_processes(pgid);
    for pid in &job.stop_escaped_pids {
        if !escaped.contains(pid) {
            escaped.push(*pid);
        }
    }
    let mut job = begin_queue_job_stop_conn(conn, job, default_grace_seconds, &escaped)?;
    let started = Instant::now();
    loop {
        // A local child's exit receipt can trail the kernel's view; see
        // terminate_child_process_group_with_grace.
        let awaiting_receipt = child
            .as_mut()
            .is_some_and(|child| matches!(child.try_wait(), Ok(None)));
        if !awaiting_receipt
            && !process_group_exists(pgid)
            && !escaped.iter().any(|pid| process_exists(*pid))
        {
            return Ok(true);
        }
        kill_overdue_queue_job_conn(conn, &mut job, default_grace_seconds, Some(&escaped))?;
        if wait_limit.is_some_and(|limit| started.elapsed() >= limit) {
            return Ok(false);
        }
        thread::sleep(StdDuration::from_millis(100));
    }
}

/// Stops a live job with its own grace and waits for it to end. Without a
/// readable row it falls back to the server's grace.
fn stop_live_queue_job_in_state_dir(
    state_dir: &Path,
    job_id: &str,
    child: &mut QueueChild,
    default_grace_seconds: u64,
) {
    let pgid = i64::from(child.id());
    let stopped = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).and_then(|conn| {
        let Some(job) = get_queue_job_runtime_conn(&conn, job_id)? else {
            return Ok(false);
        };
        stop_queue_job_and_wait_conn(&conn, &job, default_grace_seconds, Some(child), None)
    });
    match stopped {
        Ok(true) => {}
        Ok(false) => terminate_child_process_group_with_grace(child, pgid, default_grace_seconds),
        Err(error) => {
            eprintln!("queue job {job_id} stop could not use its own grace: {error:#}");
            terminate_child_process_group_with_grace(child, pgid, default_grace_seconds);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueJobWatch {
    Running,
    /// sm is stopping the job and a descendant that left its group is alive:
    /// the job is not over even if its group is gone.
    EscapedAlive,
    Cancelled,
}

/// One watcher tick for a live job. If sm is stopping it, SIGKILL once its
/// grace has run out, its escaped descendants included (sm#2146).
fn watch_queue_job_stop_in_state_dir(
    state_dir: &Path,
    job_id: &str,
    default_grace_seconds: u64,
) -> QueueJobWatch {
    let Ok(conn) = open_queue_jobs_connection(&state_dir.join("queue_runner.db")) else {
        return QueueJobWatch::Running;
    };
    let Ok(Some(mut job)) = get_queue_job_runtime_conn(&conn, job_id) else {
        return QueueJobWatch::Running;
    };
    if job.state == "cancelled" {
        return QueueJobWatch::Cancelled;
    }
    if job.state != "running" || job.stop_requested_at.is_none() {
        return QueueJobWatch::Running;
    }
    if let Err(error) = kill_overdue_queue_job_conn(&conn, &mut job, default_grace_seconds, None) {
        eprintln!("queue job {job_id} could not be stopped at its deadline: {error:#}");
    }
    if queue_job_stop_escaped_alive(&job) {
        QueueJobWatch::EscapedAlive
    } else {
        QueueJobWatch::Running
    }
}

fn terminate_process_group_with_grace(pgid: i64, grace_seconds: u64) {
    let escaped = escaped_job_processes(pgid);
    let alive = |escaped: &[i64]| {
        process_group_exists(pgid) || escaped.iter().any(|pid| process_exists(*pid))
    };
    terminate_process_group(pgid, false);
    signal_processes(&escaped, false);
    let deadline = Instant::now() + StdDuration::from_secs(grace_seconds);
    while alive(&escaped) {
        if Instant::now() >= deadline {
            terminate_process_group(pgid, true);
            signal_processes(&escaped, true);
            break;
        }
        thread::sleep(StdDuration::from_millis(100));
    }
    while alive(&escaped) {
        thread::sleep(StdDuration::from_millis(100));
    }
}

fn terminate_child_process_group_with_grace(child: &mut QueueChild, pgid: i64, grace_seconds: u64) {
    let escaped = escaped_job_processes(pgid);
    terminate_process_group(pgid, false);
    signal_processes(&escaped, false);
    let deadline = Instant::now() + StdDuration::from_secs(grace_seconds);
    let mut force_sent = false;
    loop {
        // Local children publish an exit receipt through their supervisor.
        // Kernel absence alone can precede that receipt and root revocation.
        // A status transport failure retains the existing kernel-only cleanup
        // path and unknown exit code; do not wait forever for a dead owner.
        let awaiting_receipt = matches!(child.try_wait(), Ok(None));
        if !awaiting_receipt
            && !process_group_exists(pgid)
            && !escaped.iter().any(|pid| process_exists(*pid))
        {
            return;
        }
        if !force_sent && Instant::now() >= deadline {
            terminate_process_group(pgid, true);
            signal_processes(&escaped, true);
            force_sent = true;
        }
        thread::sleep(StdDuration::from_millis(100));
    }
}

/// False only when the kernel answers that the group has no live member. The probe
/// is a direct kill(2) call because spawning /bin/kill fails with EAGAIN when the
/// host is out of process slots, and reading that failure as an exit once
/// terminalized a live training job (#1506).
fn process_group_exists(pgid: i64) -> bool {
    match i32::try_from(pgid) {
        Ok(pgid) if pgid > 0 => signal_probe_finds_target(killpg(Pid::from_raw(pgid), None)),
        _ => false,
    }
}

fn process_exists(pid: i64) -> bool {
    match i32::try_from(pid) {
        Ok(pid) if pid > 0 => signal_probe_finds_target(kill(Pid::from_raw(pid), None)),
        _ => false,
    }
}

/// ESRCH means no such process. Queue jobs run as the server's own user, so EPERM
/// cannot mean a live target owned by someone else; macOS returns it from
/// killpg(2) when only unreaped zombies remain in the group. Any other error is a
/// failed sample, not evidence of exit.
fn signal_probe_finds_target(result: nix::Result<()>) -> bool {
    !matches!(result, Err(Errno::ESRCH | Errno::EPERM))
}

pub(crate) fn is_terminal_queue_state(state: &str) -> bool {
    matches!(
        state,
        "succeeded"
            | "failed"
            | "timed_out"
            | "wait_expired"
            | "cancelled"
            | "displaced"
            | "memory_exceeded"
            | "process_limit_exceeded"
            | "host_restart"
            | "ended"
    )
}

fn list_codex_review_requests_conn(
    conn: &Connection,
    filters: CodexReviewRequestFilters,
) -> Result<Vec<CodexReviewRequestRegistration>> {
    let mut where_clauses = Vec::new();
    let mut values = Vec::<SqlValue>::new();
    if let Some(value) = filters.notify_session_id {
        where_clauses.push("notify_session_id = ?");
        values.push(value.into());
    }
    if let Some(value) = filters.repo {
        where_clauses.push("repo = ?");
        values.push(value.into());
    }
    if let Some(value) = filters.pr_number {
        where_clauses.push("pr_number = ?");
        values.push(value.into());
    }
    if !filters.include_inactive {
        where_clauses.push("is_active = 1");
    }

    let mut query = r#"
        SELECT id, repo, pr_number, requester_session_id, notify_session_id, steer,
               requested_head_sha, superseded_by_request_id, superseded_at,
               requested_at, latest_request_comment_id, latest_request_comment_url,
               latest_request_posted_at, attempt_count, next_retry_at,
               poll_interval_seconds, retry_interval_seconds, pickup_detected_at,
               pickup_source, review_landed_at, review_source, review_comment_id,
               review_url, last_polled_at, last_error, state, is_active,
               chain_json, policy_source, step_index, step_state, step_started_at,
               step_failures, steps_log_json, reviewer_session_id, checkout_snapshot,
               run_job_id, reviewer_label, round, findings_json
        FROM codex_review_request_registrations
    "#
    .to_owned();
    if !where_clauses.is_empty() {
        query.push_str(" WHERE ");
        query.push_str(&where_clauses.join(" AND "));
    }
    query.push_str(" ORDER BY requested_at");

    let mut statement = match conn.prepare(&query) {
        Ok(statement) => statement,
        Err(rusqlite::Error::SqliteFailure(_, Some(message)))
            if message.contains("no such table") =>
        {
            return Ok(Vec::new());
        }
        Err(error) => return Err(error.into()),
    };
    let rows = statement.query_map(
        rusqlite::params_from_iter(values),
        codex_review_request_registration_from_row,
    )?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

fn active_codex_review_request_exists_conn(
    conn: &Connection,
    repo: &str,
    pr_number: i64,
    notify_session_id: &str,
) -> Result<bool> {
    let count = match conn.query_row(
        r#"
        SELECT COUNT(*)
        FROM codex_review_request_registrations
        WHERE repo = ?1
            AND pr_number = ?2
            AND notify_session_id = ?3
            AND is_active = 1
        "#,
        params![repo, pr_number, notify_session_id],
        |row| row.get::<_, i64>(0),
    ) {
        Ok(count) => count,
        Err(rusqlite::Error::SqliteFailure(_, Some(message)))
            if message.contains("no such table") =>
        {
            0
        }
        Err(error) => return Err(error.into()),
    };
    Ok(count > 0)
}

fn create_codex_review_request_conn(
    conn: &Connection,
    request: CreateCodexReviewRequest,
) -> Result<CodexReviewRequestRegistration> {
    if request.poll_interval_seconds <= 0 {
        anyhow::bail!("poll_interval_seconds must be > 0");
    }
    if request.retry_interval_seconds <= 0 {
        anyhow::bail!("retry_interval_seconds must be > 0");
    }
    let owner = request
        .requester_session_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(&request.notify_session_id)
        .to_owned();
    let active = list_codex_review_requests_conn(
        conn,
        CodexReviewRequestFilters {
            repo: Some(request.repo.clone()),
            pr_number: Some(request.pr_number),
            include_inactive: false,
            ..CodexReviewRequestFilters::default()
        },
    )?;
    for existing in &active {
        let existing_owner = existing
            .requester_session_id
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(&existing.notify_session_id);
        if existing_owner != owner {
            anyhow::bail!(
                "CONFLICT: active Codex review request {} for {} PR #{} is owned by {}; cancel it or wait for completion",
                existing.id,
                request.repo,
                request.pr_number,
                existing_owner
            );
        }
        if existing.requested_head_sha.as_deref() == Some(request.requested_head_sha.as_str()) {
            return Ok(existing.clone());
        }
    }

    let latest_posted_at = request.latest_request_posted_at;
    let next_retry_at = None;
    let completed_rounds: i64 = conn.query_row(
        "SELECT COUNT(*) FROM codex_review_request_registrations WHERE repo = ?1 AND pr_number = ?2 AND state = 'completed'",
        params![request.repo, request.pr_number],
        |row| row.get(0),
    )?;
    let registration = CodexReviewRequestRegistration {
        id: generate_codex_review_request_id(),
        repo: request.repo,
        pr_number: request.pr_number,
        requester_session_id: request.requester_session_id,
        notify_session_id: request.notify_session_id,
        steer: request.steer,
        requested_head_sha: Some(request.requested_head_sha),
        superseded_by_request_id: None,
        superseded_at: None,
        requested_at: latest_posted_at.clone(),
        latest_request_comment_id: request.latest_request_comment_id,
        latest_request_comment_url: request.latest_request_comment_url,
        latest_request_posted_at: None,
        attempt_count: 0,
        next_retry_at,
        poll_interval_seconds: request.poll_interval_seconds,
        retry_interval_seconds: request.retry_interval_seconds,
        pickup_detected_at: None,
        pickup_source: None,
        review_landed_at: None,
        review_source: None,
        review_comment_id: None,
        review_url: None,
        last_polled_at: None,
        last_error: None,
        state: "active".to_owned(),
        is_active: true,
        chain_json: Some("[{\"kind\":\"github_codex\"}]".to_owned()),
        policy_source: Some("default".to_owned()),
        step_index: 0,
        step_state: Some("queued".to_owned()),
        step_started_at: Some(latest_posted_at),
        step_failures: 0,
        steps_log_json: Some("[]".to_owned()),
        reviewer_session_id: None,
        checkout_snapshot: None,
        run_job_id: None,
        reviewer_label: Some("GitHub Codex".to_owned()),
        round: completed_rounds + 1,
        findings_json: None,
    };
    conn.execute(
        r#"
        UPDATE codex_review_request_registrations
        SET is_active = 0,
            state = 'superseded',
            superseded_by_request_id = ?1,
            superseded_at = ?2,
            last_error = 'Superseded by a newer requested PR head'
        WHERE repo = ?3
            AND pr_number = ?4
            AND is_active = 1
            AND COALESCE(NULLIF(requester_session_id, ''), notify_session_id) = ?5
        "#,
        params![
            registration.id,
            registration.requested_at,
            registration.repo,
            registration.pr_number,
            owner,
        ],
    )?;
    conn.execute(
        r#"
        INSERT INTO codex_review_request_registrations
            (id, repo, pr_number, requester_session_id, notify_session_id, steer,
             requested_head_sha, superseded_by_request_id, superseded_at,
             requested_at, latest_request_comment_id, latest_request_comment_url,
             latest_request_posted_at, attempt_count, next_retry_at,
             poll_interval_seconds, retry_interval_seconds, pickup_detected_at,
             pickup_source, review_landed_at, review_source, review_comment_id,
             review_url, last_polled_at, last_error, state, is_active,
             chain_json, policy_source, step_index, step_state, step_started_at,
             step_failures, steps_log_json, reviewer_label, round)
        VALUES
            (?1, ?2, ?3, ?4, ?5, ?6,
             ?7, NULL, NULL,
             ?8, ?9, ?10,
             ?11, ?12, ?13,
             ?14, ?15, NULL,
             NULL, NULL, NULL, NULL,
             NULL, NULL, NULL, ?16, 1,
             ?17, ?18, ?19, ?20, ?21,
             ?22, ?23, ?24, ?25)
        "#,
        params![
            registration.id,
            registration.repo,
            registration.pr_number,
            registration.requester_session_id,
            registration.notify_session_id,
            registration.steer,
            registration.requested_head_sha,
            registration.requested_at,
            registration.latest_request_comment_id,
            registration.latest_request_comment_url,
            registration.latest_request_posted_at,
            registration.attempt_count,
            registration.next_retry_at,
            registration.poll_interval_seconds,
            registration.retry_interval_seconds,
            registration.state,
            registration.chain_json,
            registration.policy_source,
            registration.step_index,
            registration.step_state,
            registration.step_started_at,
            registration.step_failures,
            registration.steps_log_json,
            registration.reviewer_label,
            registration.round,
        ],
    )?;
    Ok(registration)
}

pub(crate) fn get_codex_review_request_conn(
    conn: &Connection,
    request_id: &str,
) -> Result<Option<CodexReviewRequestRegistration>> {
    let mut statement = match conn.prepare(
        r#"
        SELECT id, repo, pr_number, requester_session_id, notify_session_id, steer,
               requested_head_sha, superseded_by_request_id, superseded_at,
               requested_at, latest_request_comment_id, latest_request_comment_url,
               latest_request_posted_at, attempt_count, next_retry_at,
               poll_interval_seconds, retry_interval_seconds, pickup_detected_at,
               pickup_source, review_landed_at, review_source, review_comment_id,
               review_url, last_polled_at, last_error, state, is_active,
               chain_json, policy_source, step_index, step_state, step_started_at,
               step_failures, steps_log_json, reviewer_session_id, checkout_snapshot,
               run_job_id, reviewer_label, round, findings_json
        FROM codex_review_request_registrations
        WHERE id = ?1
        LIMIT 1
        "#,
    ) {
        Ok(statement) => statement,
        Err(rusqlite::Error::SqliteFailure(_, Some(message)))
            if message.contains("no such table") =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    statement
        .query_row(
            params![request_id],
            codex_review_request_registration_from_row,
        )
        .optional()
        .map_err(Into::into)
}

fn codex_review_request_registration_from_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<CodexReviewRequestRegistration> {
    Ok(CodexReviewRequestRegistration {
        id: row.get(0)?,
        repo: row.get(1)?,
        pr_number: row.get(2)?,
        requester_session_id: row.get(3)?,
        notify_session_id: row.get(4)?,
        steer: row.get(5)?,
        requested_head_sha: row.get(6)?,
        superseded_by_request_id: row.get(7)?,
        superseded_at: row.get(8)?,
        requested_at: row.get(9)?,
        latest_request_comment_id: row.get(10)?,
        latest_request_comment_url: row.get(11)?,
        latest_request_posted_at: row.get(12)?,
        attempt_count: row.get(13)?,
        next_retry_at: row.get(14)?,
        poll_interval_seconds: row.get(15)?,
        retry_interval_seconds: row.get(16)?,
        pickup_detected_at: row.get(17)?,
        pickup_source: row.get(18)?,
        review_landed_at: row.get(19)?,
        review_source: row.get(20)?,
        review_comment_id: optional_sqlite_json_scalar(row.get_ref(21)?),
        review_url: row.get(22)?,
        last_polled_at: row.get(23)?,
        last_error: row.get(24)?,
        state: row.get(25)?,
        is_active: row.get::<_, Option<i64>>(26)?.unwrap_or(1) != 0,
        chain_json: row.get(27)?,
        policy_source: row.get(28)?,
        step_index: row.get::<_, Option<i64>>(29)?.unwrap_or(0),
        step_state: row.get(30)?,
        step_started_at: row.get(31)?,
        step_failures: row.get::<_, Option<i64>>(32)?.unwrap_or(0),
        steps_log_json: row.get(33)?,
        reviewer_session_id: row.get(34)?,
        checkout_snapshot: row.get(35)?,
        run_job_id: row.get(36)?,
        reviewer_label: row.get(37)?,
        round: row.get::<_, Option<i64>>(38)?.unwrap_or(1),
        findings_json: row.get(39)?,
    })
}

fn queue_jobs_predicate(filters: &QueueJobFilters) -> (Vec<&'static str>, Vec<SqlValue>) {
    let mut where_clauses = Vec::new();
    let mut values = Vec::<SqlValue>::new();
    if let Some(label) = filters.label.clone() {
        where_clauses.push("label = ?");
        values.push(label.into());
    }
    if let Some(value) = filters.notify_session_id.clone() {
        where_clauses.push("notify_session_id = ?");
        values.push(value.into());
    }
    if let Some(value) = filters.job_type.clone() {
        where_clauses.push("type = ?");
        values.push(value.into());
    }
    if let Some(value) = filters.state.clone() {
        if value == "done" {
            where_clauses
                .push("state IN ('succeeded', 'failed', 'timed_out', 'wait_expired', 'cancelled', 'displaced', 'memory_exceeded', 'process_limit_exceeded', 'host_restart', 'ended')");
        } else if value == "active" {
            where_clauses.push("state IN ('pending', 'running')");
        } else {
            where_clauses.push("state = ?");
            values.push(value.into());
        }
    } else if let Some(since) = filters.finished_since.clone() {
        where_clauses.push("(state IN ('pending', 'running') OR finished_at >= ?)");
        values.push(since.into());
    } else if !filters.include_terminal {
        where_clauses.push("state IN ('pending', 'running')");
    }

    (where_clauses, values)
}

pub(crate) fn count_queue_jobs_conn(conn: &Connection, filters: &QueueJobFilters) -> Result<u64> {
    let (clauses, values) = queue_jobs_predicate(filters);
    let mut sql = "SELECT count(*) FROM queue_jobs".to_owned();
    if !clauses.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&clauses.join(" AND "));
    }
    Ok(conn.query_row(&sql, rusqlite::params_from_iter(values), |row| row.get(0))?)
}

pub(crate) fn list_queue_jobs_conn(
    conn: &Connection,
    filters: QueueJobFilters,
) -> Result<Vec<QueueJobRecord>> {
    let (where_clauses, mut values) = queue_jobs_predicate(&filters);
    let resource_columns = queue_job_resource_projection(conn)?;
    let detail_column = queue_job_detail_projection(conn)?;
    let forced_column = queue_job_forced_projection(conn)?;
    let rank_column = queue_job_rank_projection(conn)?;
    let local_column = if queue_job_columns(conn)?.contains("local_agent_id") {
        "local_agent_id"
    } else {
        "NULL AS local_agent_id"
    };
    let quiet_column = if queue_job_columns(conn)?.contains("quiet_alerted_at") {
        "quiet_alerted_at"
    } else {
        "NULL AS quiet_alerted_at"
    };
    let stop_columns = queue_job_stop_projection(conn)?;
    let mut query = format!(
        r#"
        SELECT id, type, label, requester_session_id, notify_session_id, cwd,
               argv_json, script_path, timeout_seconds, {resource_columns}, state, holding_reason,
               queued_at, started_at, finished_at, pid, process_group_id,
               exit_code, log_path, {detail_column}, {forced_column}, {rank_column}, {quiet_column}, {local_column}, {stop_columns}
        FROM queue_jobs
    "#
    );
    if !where_clauses.is_empty() {
        query.push_str(" WHERE ");
        query.push_str(&where_clauses.join(" AND "));
    }
    if let Some(limit) = filters.limit.filter(|limit| *limit > 0) {
        query.push_str(" ORDER BY queued_at DESC, id DESC LIMIT ?");
        values.push(i64::try_from(limit).unwrap_or(i64::MAX).into());
    } else {
        query.push_str(" ORDER BY queued_at");
    }

    let mut statement = match conn.prepare(&query) {
        Ok(statement) => statement,
        Err(rusqlite::Error::SqliteFailure(_, Some(message)))
            if message.contains("no such table") =>
        {
            return Ok(Vec::new());
        }
        Err(error) => return Err(error.into()),
    };
    let rows = statement.query_map(rusqlite::params_from_iter(values), |row| {
        queue_job_record_from_row(row, conn)
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

fn get_queue_job_conn(conn: &Connection, job_id: &str) -> Result<Option<QueueJobRecord>> {
    let resource_columns = queue_job_resource_projection(conn)?;
    let detail_column = queue_job_detail_projection(conn)?;
    let forced_column = queue_job_forced_projection(conn)?;
    let rank_column = queue_job_rank_projection(conn)?;
    let local_column = if queue_job_columns(conn)?.contains("local_agent_id") {
        "local_agent_id"
    } else {
        "NULL AS local_agent_id"
    };
    let quiet_column = if queue_job_columns(conn)?.contains("quiet_alerted_at") {
        "quiet_alerted_at"
    } else {
        "NULL AS quiet_alerted_at"
    };
    let stop_columns = queue_job_stop_projection(conn)?;
    let query = format!(
        r#"
        SELECT id, type, label, requester_session_id, notify_session_id, cwd,
               argv_json, script_path, timeout_seconds, {resource_columns}, state, holding_reason,
               queued_at, started_at, finished_at, pid, process_group_id,
               exit_code, log_path, {detail_column}, {forced_column}, {rank_column}, {quiet_column}, {local_column}, {stop_columns}
        FROM queue_jobs
        WHERE id = ?1
        LIMIT 1
        "#
    );
    let mut statement = match conn.prepare(&query) {
        Ok(statement) => statement,
        Err(rusqlite::Error::SqliteFailure(_, Some(message)))
            if message.contains("no such table") =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    statement
        .query_row(params![job_id], |row| queue_job_record_from_row(row, conn))
        .optional()
        .map_err(Into::into)
}

fn queue_job_columns(conn: &Connection) -> Result<BTreeSet<String>> {
    let mut statement = conn.prepare("PRAGMA table_info(queue_jobs)")?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<BTreeSet<_>, _>>()?;
    Ok(columns)
}

fn queue_job_detail_projection(conn: &Connection) -> Result<&'static str> {
    let columns = queue_job_columns(conn)?;
    let detail = columns.contains("termination_detail_json");
    let processes = columns.contains("process_limit") && columns.contains("peak_process_count");
    Ok(match (detail, processes) {
        (true, true) => "termination_detail_json, process_limit, peak_process_count",
        (true, false) => {
            "termination_detail_json, NULL AS process_limit, NULL AS peak_process_count"
        }
        (false, true) => "NULL AS termination_detail_json, process_limit, peak_process_count",
        (false, false) => {
            "NULL AS termination_detail_json, NULL AS process_limit, NULL AS peak_process_count"
        }
    })
}

fn queue_job_forced_projection(conn: &Connection) -> Result<&'static str> {
    Ok(if queue_job_columns(conn)?.contains("owner_forced_at") {
        "owner_forced_at"
    } else {
        "NULL AS owner_forced_at"
    })
}

fn queue_job_rank_projection(conn: &Connection) -> Result<&'static str> {
    Ok(if queue_job_columns(conn)?.contains("rank_tickets") {
        "rank_tickets"
    } else {
        "NULL AS rank_tickets"
    })
}

/// `rank_tickets` as stored: a JSON array of `{repo, number}`.
fn parse_rank_tickets(raw: Option<String>) -> Option<Vec<(String, i64)>> {
    let value: JsonValue = serde_json::from_str(&raw?).ok()?;
    Some(
        value
            .as_array()?
            .iter()
            .filter_map(|ticket| {
                Some((
                    ticket.get("repo")?.as_str()?.to_owned(),
                    ticket.get("number")?.as_i64()?,
                ))
            })
            .collect(),
    )
}

fn rank_tickets_json(tickets: &[(String, i64)]) -> String {
    JsonValue::Array(
        tickets
            .iter()
            .map(|(repo, number)| serde_json::json!({ "repo": repo, "number": number }))
            .collect(),
    )
    .to_string()
}

fn queue_job_resource_projection(conn: &Connection) -> Result<&'static str> {
    let columns = queue_job_columns(conn)?;
    let has_budgets = columns.contains("cpu_percent")
        && columns.contains("gpu_percent")
        && columns.contains("memory_bytes");
    let has_max_wait = columns.contains("max_wait_seconds");
    Ok(match (has_max_wait, has_budgets) {
        (true, true) => "max_wait_seconds, cpu_percent, gpu_percent, memory_bytes",
        (true, false) => {
            "max_wait_seconds, NULL AS cpu_percent, NULL AS gpu_percent, NULL AS memory_bytes"
        }
        (false, true) => {
            "300 AS max_wait_seconds, cpu_percent, gpu_percent, memory_bytes"
        }
        (false, false) => {
            "300 AS max_wait_seconds, NULL AS cpu_percent, NULL AS gpu_percent, NULL AS memory_bytes"
        }
    })
}

fn queue_job_stop_projection(conn: &Connection) -> Result<&'static str> {
    Ok(if queue_job_columns(conn)?.contains("stop_signal") {
        "stop_grace_seconds, stop_requested_at, stop_signal"
    } else {
        "NULL AS stop_grace_seconds, NULL AS stop_requested_at, NULL AS stop_signal"
    })
}

fn queue_job_record_from_row(
    row: &rusqlite::Row<'_>,
    conn: &Connection,
) -> rusqlite::Result<QueueJobRecord> {
    let argv_json: Option<String> = row.get(6)?;
    let argv = match argv_json
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(raw) => Some(serde_json::from_str::<Vec<String>>(raw).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                6,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?),
        None => None,
    };
    Ok(QueueJobRecord {
        near_idle_since: crate::utilization::near_idle::since(
            Path::new(conn.path().unwrap_or("")),
            &row.get::<_, String>(0)?,
            &row.get::<_, String>(13)?,
            &row.get::<_, String>(1)?,
            &row.get(16)?,
        )
        .map(crate::utilization::quiet::timestamp),
        local_agent_id: row.get(28)?,
        id: row.get(0)?,
        job_type: row.get(1)?,
        label: row.get(2)?,
        requester_session_id: row.get(3)?,
        notify_session_id: row
            .get::<_, Option<String>>(4)?
            .filter(|value| !value.is_empty()),
        cwd: row.get(5)?,
        argv,
        script_path: row.get(7)?,
        timeout_seconds: row.get(8)?,
        max_wait_seconds: row.get(9)?,
        cpu_percent: row.get(10)?,
        gpu_percent: row.get(11)?,
        memory_bytes: row.get(12)?,
        state: row.get(13)?,
        holding_reason: row.get(14)?,
        queued_at: row.get(15)?,
        started_at: row.get(16)?,
        finished_at: row.get(17)?,
        pid: row.get(18)?,
        process_group_id: row.get(19)?,
        exit_code: row.get(20)?,
        log_path: row.get(21)?,
        termination_detail: row
            .get::<_, Option<String>>(22)?
            .and_then(|raw| serde_json::from_str(&raw).ok()),
        process_limit: row.get(23)?,
        peak_process_count: row.get(24)?,
        owner_forced_at: row.get(25)?,
        rank_tickets: parse_rank_tickets(row.get(26)?),
        quiet_alerted_at: row.get(27)?,
        stop_grace_seconds: row.get(29)?,
        stop_requested_at: row.get(30)?,
        stop_signal: row.get(31)?,
    })
}

fn optional_sqlite_json_scalar(value: ValueRef<'_>) -> Option<JsonValue> {
    match value {
        ValueRef::Null => None,
        ValueRef::Integer(value) => Some(JsonValue::Number(value.into())),
        ValueRef::Real(value) => JsonNumber::from_f64(value).map(JsonValue::Number),
        ValueRef::Text(value) => Some(JsonValue::String(
            String::from_utf8_lossy(value).into_owned(),
        )),
        ValueRef::Blob(value) => Some(JsonValue::String(
            String::from_utf8_lossy(value).into_owned(),
        )),
    }
}

fn json_scalar_to_sql_value(value: JsonValue) -> SqlValue {
    match value {
        JsonValue::Null => SqlValue::Null,
        JsonValue::Bool(value) => SqlValue::Integer(i64::from(value)),
        JsonValue::Number(value) => {
            if let Some(value) = value.as_i64() {
                SqlValue::Integer(value)
            } else if let Some(value) = value.as_u64().and_then(|value| i64::try_from(value).ok()) {
                SqlValue::Integer(value)
            } else if let Some(value) = value.as_f64() {
                SqlValue::Real(value)
            } else {
                SqlValue::Text(value.to_string())
            }
        }
        JsonValue::String(value) => SqlValue::Text(value),
        JsonValue::Array(_) | JsonValue::Object(_) => SqlValue::Text(value.to_string()),
    }
}

fn expire_pending_messages_for_target(conn: &Connection, target_session_id: &str) -> Result<()> {
    let mut statement = conn.prepare(
        r#"
        SELECT id, timeout_at
        FROM message_queue
        WHERE target_session_id = ?1
            AND delivered_at IS NULL
            AND timeout_at IS NOT NULL
        "#,
    )?;
    let rows = statement
        .query_map(params![target_session_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let now_utc = OffsetDateTime::now_utc();
    let now_local = local_now_naive(now_utc);
    for (id, timeout_at) in rows {
        if timeout_is_expired(&timeout_at, now_utc, now_local) {
            conn.execute(
                "DELETE FROM message_queue WHERE id = ?1 AND delivered_at IS NULL",
                params![id],
            )?;
        }
    }
    Ok(())
}

fn timeout_is_expired(
    timeout_at: &str,
    now_utc: OffsetDateTime,
    now_local: Option<PrimitiveDateTime>,
) -> bool {
    let timeout_at = timeout_at.trim();
    if timeout_at.is_empty() {
        return false;
    }
    if let Ok(parsed) = OffsetDateTime::parse(timeout_at, &Rfc3339) {
        return parsed <= now_utc;
    }
    if let Some(parsed) = parse_python_naive_datetime(timeout_at) {
        return now_local.is_some_and(|now_local| parsed <= now_local);
    }
    false
}

fn parse_python_naive_datetime(value: &str) -> Option<PrimitiveDateTime> {
    PrimitiveDateTime::parse(
        value,
        format_description!("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond]"),
    )
    .or_else(|_| {
        PrimitiveDateTime::parse(
            value,
            format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]"),
        )
    })
    .ok()
}

pub(crate) fn local_now_naive(now_utc: OffsetDateTime) -> Option<PrimitiveDateTime> {
    #[cfg(unix)]
    {
        let timestamp = nix::libc::time_t::try_from(now_utc.unix_timestamp()).ok()?;
        let mut local = std::mem::MaybeUninit::<nix::libc::tm>::uninit();
        // localtime_r writes only to caller-owned storage and is safe across server threads.
        let result = unsafe { nix::libc::localtime_r(&timestamp, local.as_mut_ptr()) };
        if result.is_null() {
            return None;
        }
        let local = unsafe { local.assume_init() };
        let year = local.tm_year.checked_add(1900)?;
        let ordinal = u16::try_from(local.tm_yday.checked_add(1)?).ok()?;
        let date = time::Date::from_ordinal_date(year, ordinal).ok()?;
        let hour = u8::try_from(local.tm_hour).ok()?;
        let minute = u8::try_from(local.tm_min).ok()?;
        let second = u8::try_from(local.tm_sec.min(59)).ok()?;
        let time = time::Time::from_hms_nano(hour, minute, second, now_utc.nanosecond()).ok()?;
        Some(PrimitiveDateTime::new(date, time))
    }
    #[cfg(not(unix))]
    {
        let offset = time::UtcOffset::local_offset_at(now_utc).ok()?;
        let local = now_utc.to_offset(offset);
        Some(PrimitiveDateTime::new(local.date(), local.time()))
    }
}

fn python_compatible_reminder_timestamp(value: PrimitiveDateTime) -> Result<String> {
    Ok(value.format(format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:6]"
    ))?)
}

fn ensure_column(conn: &Connection, table: &str, column: &str, column_type: &str) -> Result<()> {
    let mut statement = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if !columns.iter().any(|name| name == column) {
        match conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {column_type}"),
            [],
        ) {
            Ok(_) => {}
            // Another connection added it between our read and our ALTER.
            Err(rusqlite::Error::SqliteFailure(_, Some(message)))
                if message.starts_with("duplicate column name") => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn generate_record_id(prefix: &str) -> String {
    let nanos = OffsetDateTime::now_utc().unix_timestamp_nanos();
    format!("{prefix}{:x}{:x}", std::process::id(), nanos as u128)
}

pub(crate) fn generate_queue_job_id() -> String {
    let mut bytes = [0u8; 6];
    OsRng.fill_bytes(&mut bytes);
    let suffix = bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("job_{suffix}")
}

fn generate_codex_review_request_id() -> String {
    let mut bytes = [0u8; 6];
    OsRng.fill_bytes(&mut bytes);
    bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
}

fn generate_scheduled_reminder_id() -> String {
    let mut bytes = [0u8; 6];
    OsRng.fill_bytes(&mut bytes);
    bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
}

fn scheduled_reminder_conn(
    conn: &Connection,
    reminder_id: &str,
) -> Result<Option<ScheduledReminder>> {
    conn.query_row(
        r#"
        SELECT id, target_session_id, message, fire_at,
               recurring_interval_seconds, fired, is_active
        FROM scheduled_reminders
        WHERE id = ?1
        "#,
        params![reminder_id],
        scheduled_reminder_from_row,
    )
    .optional()
    .map_err(Into::into)
}

fn scheduled_reminder_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ScheduledReminder> {
    Ok(ScheduledReminder {
        id: row.get(0)?,
        target_session_id: row.get(1)?,
        message: row.get(2)?,
        fire_at: row.get(3)?,
        recurring_interval_seconds: row.get(4)?,
        fired: row.get::<_, Option<i64>>(5)?.unwrap_or(0) != 0,
        is_active: row.get::<_, Option<i64>>(6)?.unwrap_or(1) != 0,
    })
}

fn scheduled_reminder_is_due(fire_at: &str, now_utc: OffsetDateTime) -> bool {
    scheduled_reminder_elapsed_seconds(fire_at, now_utc).is_some_and(|elapsed| elapsed >= 0)
}

fn scheduled_reminder_elapsed_seconds(fire_at: &str, now_utc: OffsetDateTime) -> Option<i64> {
    if let Ok(parsed) = OffsetDateTime::parse(fire_at.trim(), &Rfc3339) {
        return Some((now_utc - parsed).whole_seconds());
    }
    parse_python_naive_datetime(fire_at.trim())
        .and_then(|parsed| local_now_naive(now_utc).map(|now| (now - parsed).whole_seconds()))
}

fn scheduled_reminder_message(reminder: &ScheduledReminder) -> String {
    if reminder.recurring_interval_seconds.is_some() {
        format!(
            "[sm] Recurring reminder: ({})\n{}\n[sm] Cancel: sm remind cancel {}",
            reminder.id, reminder.message, reminder.id
        )
    } else {
        format!(
            "[sm] Scheduled reminder: ({})\n{}",
            reminder.id, reminder.message
        )
    }
}

fn now_rfc3339() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned())
}

fn timeout_at_rfc3339(timeout_seconds: Option<u64>) -> Result<Option<String>> {
    let Some(timeout_seconds) = timeout_seconds.filter(|seconds| *seconds > 0) else {
        return Ok(None);
    };
    let timeout_at = OffsetDateTime::now_utc() + Duration::seconds(u64_to_i64(timeout_seconds)?);
    Ok(Some(timeout_at.format(&Rfc3339)?))
}

fn u64_to_i64(value: u64) -> Result<i64> {
    i64::try_from(value).context("queue metadata seconds value is too large")
}

fn i64_to_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

#[cfg(test)]
pub(crate) fn seed_terminal_job_history(conn: &Connection, template_id: &str, count: usize) {
    let columns = queue_job_columns(conn).unwrap();
    let names = columns.iter().cloned().collect::<Vec<_>>().join(",");
    let projection = columns
        .iter()
        .map(|name| match name.as_str() {
            "id" => "printf('history_%05d', n)".to_owned(),
            "state" => "'succeeded'".to_owned(),
            "queued_at" | "finished_at" => "'2020-01-01T00:00:00Z'".to_owned(),
            "label" => "'old-history'".to_owned(),
            _ => format!("q.{name}"),
        })
        .collect::<Vec<_>>()
        .join(",");
    conn.execute(&format!("WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n < ?1) INSERT INTO queue_jobs ({names}) SELECT {projection} FROM seq CROSS JOIN queue_jobs q WHERE q.id=?2"), params![count, template_id]).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use std::{
        env,
        sync::atomic::{AtomicU64, Ordering},
    };
    use time::Duration;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn failed_admission_schedules_another_pass() {
        let state_dir = env::temp_dir().join(format!(
            "sm-admission-retry-error-{}-{}",
            std::process::id(),
            TEST_COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&state_dir).unwrap();
        let job = RetainedQueueStore::create_queue_job_in_state_dir_with_max_wait(
            &state_dir,
            plain_request("waits"),
            300,
        )
        .unwrap();
        // An admission failure is retried and explained without needing an
        // invalid policy (service occupancy no longer aborts admission).
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        conn.execute("UPDATE queue_jobs SET holding_reason='concurrency_cap'", [])
            .unwrap();
        conn.execute_batch("CREATE TRIGGER fail_clear AFTER UPDATE OF holding_reason ON queue_jobs WHEN NEW.holding_reason IS NULL BEGIN SELECT RAISE(FAIL, 'injected admission failure'); END;").unwrap();
        assert!(RetainedQueueStore::admit_queue_jobs_in_state_dir_continuing_after_failed_start_with_policy(&state_dir,&state_dir.join("messages.db"),0,QueueAdmissionPolicy::default()).is_err());
        assert!(queue_admission_retries()
            .lock()
            .unwrap()
            .contains_key(&state_dir));
        release_queue_admission_retry(&state_dir);
        // sm#2378: the job says why it waits instead of "no reason yet".
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        let held = get_queue_job_conn(&conn, &job.id).unwrap().unwrap();
        assert_eq!(held.holding_reason.as_deref(), Some(SCHEDULER_ERROR_HOLD));
        let detail = held.termination_detail.clone().unwrap();
        assert!(detail["error"]
            .as_str()
            .unwrap()
            .contains("injected admission failure"));
        let explanation =
            queue_hold_explanation(&held, &[], QueueAdmissionPolicy::default()).unwrap();
        assert_eq!(
            explanation["summary"],
            "waiting for the scheduler to recover"
        );
        assert!(explanation["detail"]
            .as_str()
            .unwrap()
            .contains("injected admission failure"));
        drop(conn);
        std::fs::remove_dir_all(state_dir).unwrap();
    }

    fn plain_request(label: &str) -> CreateQueueJob {
        CreateQueueJob {
            local_submitter: None,
            job_type: "tests".into(),
            label: label.into(),
            requester_session_id: Some("requester".into()),
            notify_session_id: "notify".into(),
            cwd: "/tmp".into(),
            argv: Some(vec!["/usr/bin/true".into()]),
            script: None,
            env: BTreeMap::new(),
            timeout_seconds: 60,
            cpu_percent: None,
            gpu_percent: None,
            memory_bytes: None,
            rank_tickets: None,
        }
    }

    #[test]
    fn unavailable_artifact_store_holds_only_artifact_jobs_and_deadlines_still_fire() {
        // sm#2378: a backup held the artifact store's write lock for hours and
        // every queue job sat pending past its deadline with no wake.
        let state_dir = unique_temp_path("queue-artifact-store-down");
        let messages = state_dir.join("messages.db");
        let create = |label: &str| {
            RetainedQueueStore::create_queue_job_in_state_dir_with_max_wait(
                &state_dir,
                plain_request(label),
                300,
            )
            .unwrap()
        };
        let plain = create("plain");
        let artifact = create("artifact");
        let overdue = create("overdue");
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        // Repair cannot build its artifact manager from this context.
        conn.execute(
            "INSERT INTO queue_artifact_context(id,config_json) VALUES(1,'invalid config')",
            [],
        )
        .unwrap();
        // Its own config keeps completion off the default (live) artifact
        // store; the unparseable submission makes that bookkeeping fail.
        let artifact_config =
            serde_json::json!({"db_path": state_dir.join("artifacts.db")}).to_string();
        conn.execute(
            "INSERT INTO queue_artifact_submissions(job_id,config_json,prepared_json) VALUES(?1,?2,'{}')",
            params![artifact.id, artifact_config],
        )
        .unwrap();
        conn.execute(
            "UPDATE queue_jobs SET queued_at = '2020-01-01T00:00:00Z' WHERE id = ?1",
            params![overdue.id],
        )
        .unwrap();

        RetainedQueueStore::admit_queue_jobs_in_state_dir_continuing_after_failed_start_with_policy(
            &state_dir,
            &messages,
            0,
            QueueAdmissionPolicy::default(),
        )
        .unwrap();
        release_queue_admission_retry(&state_dir);

        let job = |id: &str| get_queue_job_conn(&conn, id).unwrap().unwrap();
        assert_ne!(job(&plain.id).state, "pending");
        assert_eq!(job(&overdue.id).state, "wait_expired");
        assert!(get_queue_job_runtime_conn(&conn, &overdue.id)
            .unwrap()
            .unwrap()
            .completion_notified_at
            .is_some());
        let held = job(&artifact.id);
        assert_eq!(held.state, "pending");
        assert_eq!(held.holding_reason.as_deref(), Some(ARTIFACT_STORE_HOLD));
        let detail = held.termination_detail.clone().unwrap();
        assert_eq!(detail["cause"], ARTIFACT_STORE_HOLD);
        let since = detail["since"].as_str().unwrap().to_owned();
        let explanation =
            queue_hold_explanation(&held, &[], QueueAdmissionPolicy::default()).unwrap();
        assert_eq!(explanation["summary"], "waiting for the artifact store");
        assert!(explanation["detail"]
            .as_str()
            .unwrap()
            .contains("Jobs without artifacts are not affected"));

        // A later failing pass keeps the first failure time.
        RetainedQueueStore::admit_queue_jobs_in_state_dir_continuing_after_failed_start_with_policy(
            &state_dir,
            &messages,
            0,
            QueueAdmissionPolicy::default(),
        )
        .unwrap();
        release_queue_admission_retry(&state_dir);
        assert_eq!(
            job(&artifact.id).termination_detail.unwrap()["since"],
            since.as_str()
        );

        // At its deadline it gives up and the wake names the blocker.
        conn.execute(
            "UPDATE queue_jobs SET queued_at = '2020-01-01T00:00:00Z' WHERE id = ?1",
            params![artifact.id],
        )
        .unwrap();
        RetainedQueueStore::admit_queue_jobs_in_state_dir_continuing_after_failed_start_with_policy(
            &state_dir,
            &messages,
            0,
            QueueAdmissionPolicy::default(),
        )
        .unwrap();
        release_queue_admission_retry(&state_dir);
        let expired = job(&artifact.id);
        assert_eq!(expired.state, "wait_expired");
        assert_eq!(expired.holding_reason.as_deref(), Some(ARTIFACT_STORE_HOLD));
        let blocker =
            queue_wait_blocker_text(expired.termination_detail.as_ref().unwrap()).unwrap();
        assert!(blocker.starts_with("artifact store was unavailable since "));
        drop(conn);
        let _ = fs::remove_dir_all(state_dir);
    }

    #[test]
    fn a_job_that_starts_drops_its_scheduler_hold_detail() {
        let state_dir = unique_temp_path("queue-hold-detail-cleared");
        let job = RetainedQueueStore::create_queue_job_in_state_dir_with_max_wait(
            &state_dir,
            plain_request("recovers"),
            300,
        )
        .unwrap();
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        let ids = BTreeSet::from([job.id.clone()]);
        hold_for_scheduler_error_conn(&conn, &ids, SCHEDULER_ERROR_HOLD, &anyhow::anyhow!("boom"))
            .unwrap();
        RetainedQueueStore::admit_queue_jobs_in_state_dir_continuing_after_failed_start_with_policy(
            &state_dir,
            &state_dir.join("messages.db"),
            0,
            QueueAdmissionPolicy::default(),
        )
        .unwrap();
        let started = get_queue_job_conn(&conn, &job.id).unwrap().unwrap();
        assert_ne!(started.state, "pending");
        assert!(started.termination_detail.is_none());
        drop(conn);
        let _ = fs::remove_dir_all(state_dir);
    }

    #[test]
    fn disk_and_thaw_waits_survive_the_normal_admission_window() {
        let conn = Connection::open_in_memory().unwrap();
        init_queue_jobs_schema(&conn).unwrap();
        let old = (OffsetDateTime::now_utc() - Duration::hours(23))
            .format(&Rfc3339)
            .unwrap();
        let config = serde_json::to_string(
            &crate::managed_artifacts::config::ManagedArtifactsConfig::default(),
        )
        .unwrap();
        for reason in ["disk_space", "thawing"] {
            conn.execute("INSERT INTO queue_jobs(id,type,label,cwd,env_json,timeout_seconds,state,queued_at,max_wait_seconds,holding_reason,notify_session_id) VALUES(?1,'background',?1,'/','{}',60,'pending',?2,300,?1,'maker')",params![reason,old]).unwrap();
            conn.execute("INSERT INTO queue_artifact_submissions(job_id,config_json,prepared_json,first_hold_at) VALUES(?1,?2,'{}',?3)",params![reason,config,old]).unwrap();
        }
        let jobs = list_queue_job_runtime_records_conn(&conn).unwrap();
        for job in &jobs {
            assert!(queue_job_wait_remaining_seconds(job).unwrap() < 0);
            assert!(artifact_aware_wait_remaining(&conn, job).unwrap().unwrap() > 3500);
        }
        assert_eq!(
            expire_pending_queue_jobs_conn(
                &conn,
                &jobs,
                Path::new("/unused/messages.db"),
                QueueAdmissionPolicy::default()
            )
            .unwrap(),
            0
        );
        conn.execute("UPDATE queue_jobs SET holding_reason='concurrency_cap'", [])
            .unwrap();
        for job in list_queue_job_runtime_records_conn(&conn).unwrap() {
            assert!(artifact_aware_wait_remaining(&conn, &job).unwrap().unwrap() > 3500);
        }
    }

    #[test]
    fn handoff_moves_queue_job_wakes_still_owed() {
        let dir = env::temp_dir().join(format!(
            "sm-queue-handoff-{}-{}",
            std::process::id(),
            TEST_COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let conn = open_queue_jobs_connection(&dir.join("queue_runner.db")).unwrap();
        init_queue_jobs_schema(&conn).unwrap();
        for (id, finished_at, required, notified_at) in [
            ("running", None, 0, None),
            ("owed", Some("x"), 1, None),
            ("notified", Some("x"), 1, Some("x")),
        ] {
            conn.execute(
                "INSERT INTO queue_jobs (id, type, label, requester_session_id,
                   notify_session_id, cwd, env_json, timeout_seconds, state, queued_at,
                   finished_at, completion_notification_required, completion_notified_at)
                 VALUES (?1, 'tests', ?1, 'pred', 'pred', '/', '{}', 60, 'running',
                   '2026-09-29T00:00:00Z', ?2, ?3, ?4)",
                params![id, finished_at, required, notified_at],
            )
            .unwrap();
        }
        for _ in 0..2 {
            RetainedQueueStore::hand_off_queue_jobs(&dir, "pred", "succ").unwrap();
        }
        let mut statement = conn
            .prepare(
                "SELECT id || ':' || notify_session_id || ':' || requester_session_id
                   FROM queue_jobs ORDER BY id",
            )
            .unwrap();
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            rows,
            ["notified:pred:pred", "owed:succ:succ", "running:succ:succ"]
        );
        assert_eq!(
            RetainedQueueStore::handoff_queue_job_items(&dir, "succ").unwrap(),
            [
                "Queue job owed (owed), running",
                "Queue job running (running), running"
            ]
        );
    }

    #[test]
    fn host_memory_reads_below_reserve_at_both_jetsam_kills_and_not_when_healthy() {
        // The Mac Studio's Jetsam reports of 2026-10-07 (sm#2053), with the
        // pressure level utilization.db recorded beside each.
        const GIB: i64 = 1024 * 1024 * 1024;
        const TOTAL: i64 = 274_877_906_944;
        let below = |pages: crate::utilization::VmPages, level: i64| {
            let used = crate::utilization::memory_used_bytes(TOTAL, &pages).unwrap();
            let reserve = pressure_memory_reserve_bytes(8 * GIB, Some((level, TOTAL)));
            (TOTAL - used < reserve, (TOTAL - used) / GIB)
        };
        let jetsam = |anonymous, wired, compressor| crate::utilization::VmPages {
            page_size: 16384,
            internal: anonymous,
            wired,
            compressed: compressor,
            ..Default::default()
        };
        // 11:18:38, compressor space shortage: 32 GiB outside "Memory Used",
        // more than the 8 GiB reserve, but the kernel was at warn.
        assert_eq!(
            below(jetsam(4_344_582, 1_158_369, 9_176_238), 2),
            (true, 32)
        );
        // 11:39:11, compressor space shortage, kernel at critical.
        assert_eq!(
            below(jetsam(3_846_978, 1_840_304, 8_850_227), 4),
            (true, 34)
        );
        // Idle on 2026-10-07 after the restore.
        let idle = crate::utilization::VmPages {
            purgeable: 31_446,
            ..jetsam(3_246_333, 438_121, 13_113)
        };
        assert_eq!(below(idle, 1), (false, 200));
        // Warn lingering after the load ended (2026-10-02 20:21): 97 GiB
        // outside "Memory Used" keeps every job.
        assert!(
            TOTAL - 170_046_717_952 >= pressure_memory_reserve_bytes(8 * GIB, Some((2, TOTAL)))
        );
        // At normal pressure only the reserve itself counts.
        assert_eq!(
            pressure_memory_reserve_bytes(8 * GIB, Some((1, TOTAL))),
            8 * GIB
        );
        assert_eq!(pressure_memory_reserve_bytes(8 * GIB, None), 8 * GIB);
        #[cfg(target_os = "macos")]
        assert_eq!(
            effective_memory_reserve_bytes(2 * 1024 * 1024 * 1024),
            8 * 1024 * 1024 * 1024
        );
        assert!(perf_memory_headroom_is_safe(
            32 * 1024 * 1024 * 1024,
            2 * 1024 * 1024 * 1024,
            (256 * 1024 * 1024 * 1024, 80 * 1024 * 1024 * 1024),
        ));
        assert!(!perf_memory_headroom_is_safe(
            73 * 1024 * 1024 * 1024,
            2 * 1024 * 1024 * 1024,
            (256 * 1024 * 1024 * 1024, 80 * 1024 * 1024 * 1024),
        ));
    }

    #[test]
    fn oversized_perf_does_not_block_smaller_perf_or_other_work() {
        let state_dir = unique_temp_path("perf-memory-hold");
        let perf_job = RetainedQueueStore::create_queue_job_in_state_dir(
            &state_dir,
            CreateQueueJob {
                local_submitter: None,
                job_type: "perf".into(),
                label: "oversized perf".into(),
                requester_session_id: Some("requester".into()),
                notify_session_id: "notify".into(),
                cwd: "/tmp".into(),
                argv: Some(vec!["true".into()]),
                script: None,
                env: BTreeMap::new(),
                timeout_seconds: 60,
                cpu_percent: Some(100),
                gpu_percent: Some(0),
                memory_bytes: Some(i64::MAX),
                rank_tickets: None,
            },
        )
        .unwrap();
        let smaller_perf = RetainedQueueStore::create_queue_job_in_state_dir(
            &state_dir,
            CreateQueueJob {
                local_submitter: None,
                job_type: "perf".into(),
                label: "smaller perf".into(),
                requester_session_id: Some("requester".into()),
                notify_session_id: "notify".into(),
                cwd: "/tmp".into(),
                argv: Some(vec!["true".into()]),
                script: None,
                env: BTreeMap::new(),
                timeout_seconds: 60,
                cpu_percent: Some(100),
                gpu_percent: Some(0),
                memory_bytes: Some(1),
                rank_tickets: None,
            },
        )
        .unwrap();
        let _tests_job = RetainedQueueStore::create_queue_job_in_state_dir(
            &state_dir,
            CreateQueueJob {
                local_submitter: None,
                job_type: "tests".into(),
                label: "eligible tests".into(),
                requester_session_id: Some("requester".into()),
                notify_session_id: "notify".into(),
                cwd: "/tmp".into(),
                argv: Some(vec!["true".into()]),
                script: None,
                env: BTreeMap::new(),
                timeout_seconds: 60,
                cpu_percent: None,
                gpu_percent: None,
                memory_bytes: None,
                rank_tickets: None,
            },
        )
        .unwrap();
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        let jobs = list_queue_job_runtime_records_conn(&conn).unwrap();
        let mut summary = QueueAdmissionSummary::default();
        assert_eq!(
            next_admissible_queue_job_id_conn(
                &conn,
                &jobs,
                QueueAdmissionPolicy::default(),
                &mut summary,
            )
            .unwrap(),
            Some(smaller_perf.id.clone())
        );
        let held = get_queue_job_conn(&conn, &perf_job.id).unwrap().unwrap();
        assert_eq!(held.state, "pending");
        assert_eq!(held.holding_reason.as_deref(), Some("memory_pressure"));
        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn pending_job_expires_after_max_wait_and_notifies_requester() {
        let state_dir = unique_temp_path("queue-max-wait");
        let message_queue_db = state_dir.join("messages.db");
        let job = RetainedQueueStore::create_queue_job_in_state_dir_with_max_wait(
            &state_dir,
            CreateQueueJob {
                local_submitter: None,
                job_type: "perf".into(),
                label: "blocked perf".into(),
                requester_session_id: Some("requester".into()),
                notify_session_id: "notify".into(),
                cwd: "/tmp".into(),
                argv: Some(vec!["true".into()]),
                script: None,
                env: BTreeMap::new(),
                timeout_seconds: 60,
                cpu_percent: Some(100),
                gpu_percent: Some(0),
                memory_bytes: Some(i64::MAX),
                rank_tickets: None,
            },
            1,
        )
        .unwrap();
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        conn.execute(
            "UPDATE queue_jobs SET queued_at = '2020-01-01T00:00:00Z', holding_reason = 'perf_running' WHERE id = ?1",
            params![job.id],
        )
        .unwrap();
        let jobs = list_queue_job_runtime_records_conn(&conn).unwrap();

        assert_eq!(
            expire_pending_queue_jobs_conn(
                &conn,
                &jobs,
                &message_queue_db,
                QueueAdmissionPolicy {
                    memory_min_free_bytes: 12 * 1024 * 1024 * 1024,
                    ..QueueAdmissionPolicy::default()
                },
            )
            .unwrap(),
            1
        );
        let expired = get_queue_job_conn(&conn, &job.id).unwrap().unwrap();
        assert_eq!(expired.state, "wait_expired");
        assert_eq!(expired.holding_reason.as_deref(), Some("memory_pressure"));
        assert!(expired.started_at.is_none());
        let notifications = RetainedQueueStore::new(message_queue_db)
            .pending_messages_for_target_by_category("notify", "queue-completion", 10)
            .unwrap();
        assert_eq!(notifications.len(), 1);
        assert!(notifications[0]
            .text
            .contains("termination=queue_wait_timeout"));
        assert!(notifications[0]
            .text
            .contains("wait_reason=memory_pressure"));
        assert!(notifications[0].text.contains("safety_reserve=12.0 GiB"));
        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
    }

    fn create_test_job(state_dir: &Path, job_type: &str, label: &str) -> QueueJobRecord {
        RetainedQueueStore::create_queue_job_in_state_dir(
            state_dir,
            CreateQueueJob {
                local_submitter: None,
                job_type: job_type.into(),
                label: label.into(),
                requester_session_id: Some("requester".into()),
                notify_session_id: "notify".into(),
                cwd: "/tmp".into(),
                argv: Some(vec!["true".into()]),
                script: None,
                env: BTreeMap::new(),
                timeout_seconds: 900,
                cpu_percent: Some(100),
                gpu_percent: Some(0),
                memory_bytes: Some(i64::MAX),
                rank_tickets: None,
            },
        )
        .unwrap()
    }

    #[test]
    fn local_wall_restaging_cancels_only_its_pending_jobs_and_preserves_notifications() {
        let state_dir = unique_temp_path("queue-local-restaging");
        let waiting = create_test_job(&state_dir, "tests", "waiting");
        let running = create_test_job(&state_dir, "tests", "running");
        let other = create_test_job(&state_dir, "tests", "other-agent");
        let host = create_test_job(&state_dir, "tests", "host");
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        for (job, agent, state) in [
            (&waiting, "local1", "pending"),
            (&running, "local1", "running"),
            (&other, "local2", "pending"),
        ] {
            conn.execute(
                "UPDATE queue_jobs SET local_agent_id = ?2, state = ?3 WHERE id = ?1",
                params![job.id, agent, state],
            )
            .unwrap();
        }
        for _ in 0..2 {
            local_wall::cancel_pending_jobs_for_restaging(&state_dir, "local1").unwrap();
        }
        let cancelled = get_queue_job_runtime_conn(&conn, &waiting.id)
            .unwrap()
            .unwrap();
        assert_eq!(cancelled.state, "cancelled");
        assert!(cancelled.finished_at.is_some());
        assert!(cancelled.completion_notified_at.is_none());
        let required: i64 = conn
            .query_row(
                "SELECT completion_notification_required FROM queue_jobs WHERE id = ?1",
                [&waiting.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(required, 1);
        for (job, expected) in [
            (&running, "running"),
            (&other, "pending"),
            (&host, "pending"),
        ] {
            assert_eq!(
                get_queue_job_runtime_conn(&conn, &job.id)
                    .unwrap()
                    .unwrap()
                    .state,
                expected
            );
        }
        assert!(local_wall::retire_registration(&state_dir, "local1").is_err());
        conn.execute(
            "UPDATE queue_jobs SET state = 'cancelled' WHERE id = ?1",
            [&running.id],
        )
        .unwrap();
        local_wall::retire_registration(&state_dir, "local1").unwrap();
        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn cancel_note_reaches_the_agent_with_who_cancelled() {
        let state_dir = unique_temp_path("queue-cancel-note");
        let message_queue_db = state_dir.join("messages.db");
        let noted = create_test_job(&state_dir, "perf", "bench-ledger");
        let plain = create_test_job(&state_dir, "perf", "plain");
        let detail = serde_json::json!({
            "kind": "cancel",
            "cancelled_by": "Rajesh from the sm app",
            "note": "machine needed\n  for a demo, rerun after 3pm",
        });
        let cancelled = RetainedQueueStore::cancel_queue_job_with_detail_in_state_dir(
            &state_dir,
            &message_queue_db,
            &noted.id,
            0,
            QueueAdmissionPolicy::default(),
            false,
            Some(&detail),
        )
        .unwrap()
        .unwrap();
        assert_eq!(cancelled.state, "cancelled");
        assert_eq!(cancelled.termination_detail, Some(detail));
        RetainedQueueStore::cancel_queue_job_in_state_dir(
            &state_dir,
            &message_queue_db,
            &plain.id,
            0,
            QueueAdmissionPolicy::default(),
            false,
        )
        .unwrap();
        let notifications = RetainedQueueStore::new(message_queue_db)
            .pending_messages_for_target_by_category("notify", "queue-completion", 10)
            .unwrap();
        assert_eq!(notifications.len(), 2);
        let noted_text = &notifications
            .iter()
            .find(|message| message.text.contains("bench-ledger"))
            .unwrap()
            .text;
        assert!(
            noted_text.contains(
                ". Cancelled by Rajesh from the sm app. Note: machine needed for a demo, rerun after 3pm. Log: "
            ),
            "{noted_text}"
        );
        let plain_text = &notifications
            .iter()
            .find(|message| message.text.contains("plain"))
            .unwrap()
            .text;
        assert!(!plain_text.contains("Cancelled by"), "{plain_text}");
        assert!(!plain_text.contains("Note:"), "{plain_text}");
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn cancelling_a_pending_job_readmits_without_deadlocking() {
        // Re-admission after a cancel takes the admission lock; the cancel
        // must have released it by then or the request never returns.
        let state_dir = unique_temp_path("queue-cancel-readmit");
        let message_queue_db = state_dir.join("messages.db");
        let job = create_test_job(&state_dir, "perf", "blocked");
        let (sender, receiver) = std::sync::mpsc::channel();
        let dir = state_dir.clone();
        std::thread::spawn(move || {
            let result = RetainedQueueStore::cancel_queue_job_with_detail_in_state_dir(
                &dir,
                &message_queue_db,
                &job.id,
                0,
                QueueAdmissionPolicy::default(),
                true,
                Some(&serde_json::json!({"kind": "cancel", "note": "x"})),
            )
            .map(|job| job.map(|job| job.state));
            let _ = sender.send(result);
        });
        let state = receiver
            .recv_timeout(StdDuration::from_secs(30))
            .expect("cancel with re-admission deadlocked")
            .unwrap();
        assert_eq!(state.as_deref(), Some("cancelled"));
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn cancel_text_ignores_other_details_and_adds_a_full_stop() {
        assert_eq!(
            queue_cancel_text(&serde_json::json!({"kind": "cancel", "note": "done!"})),
            " Note: done!"
        );
        assert_eq!(
            queue_cancel_text(
                &serde_json::json!({"kind": "cancel", "cancelled_by": "sm-1400-scout"})
            ),
            " Cancelled by sm-1400-scout."
        );
        assert_eq!(
            queue_cancel_text(&serde_json::json!({"process_group_rss_bytes": 1})),
            ""
        );
    }

    #[test]
    fn pending_jobs_are_ordered_as_admission_examines_them() {
        let state_dir = unique_temp_path("queue-consideration-order");
        let old_test = create_test_job(&state_dir, "tests", "old test");
        let background = create_test_job(&state_dir, "background", "bg");
        let perf = create_test_job(&state_dir, "perf", "perf");
        let new_test = create_test_job(&state_dir, "tests", "new test");
        let running = create_test_job(&state_dir, "perf", "running");
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        for (id, queued_at) in [
            (&old_test.id, "2026-01-01T00:00:01Z"),
            (&background.id, "2026-01-01T00:00:00Z"),
            (&perf.id, "2026-01-01T00:00:09Z"),
            (&new_test.id, "2026-01-01T00:00:05Z"),
        ] {
            conn.execute(
                "UPDATE queue_jobs SET queued_at = ?2 WHERE id = ?1",
                params![id, queued_at],
            )
            .unwrap();
        }
        conn.execute(
            "UPDATE queue_jobs SET state = 'running' WHERE id = ?1",
            params![running.id],
        )
        .unwrap();
        let jobs = list_queue_jobs_conn(&conn, QueueJobFilters::default()).unwrap();
        assert_eq!(
            pending_queue_job_consideration_order(&jobs, &BTreeMap::new()),
            vec![
                perf.id.clone(),
                old_test.id.clone(),
                new_test.id.clone(),
                background.id.clone()
            ]
        );
        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn finished_since_lists_active_jobs_and_recent_finishes_only() {
        let state_dir = unique_temp_path("queue-finished-since");
        let active = create_test_job(&state_dir, "tests", "active");
        let recent = create_test_job(&state_dir, "tests", "recent");
        let old = create_test_job(&state_dir, "tests", "old");
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        for (id, finished_at) in [
            (&recent.id, "2026-09-28T10:00:00.5Z"),
            (&old.id, "2026-09-26T10:00:00"),
        ] {
            conn.execute(
                "UPDATE queue_jobs SET state = 'displaced', finished_at = ?2 WHERE id = ?1",
                params![id, finished_at],
            )
            .unwrap();
        }
        let listed: Vec<String> = list_queue_jobs_conn(
            &conn,
            QueueJobFilters {
                finished_since: Some("2026-09-27T10:00:00".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .into_iter()
        .map(|job| job.id)
        .collect();
        assert_eq!(listed.len(), 2);
        assert!(listed.contains(&active.id) && listed.contains(&recent.id));
        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn ended_reasons_explain_what_the_queue_stopped() {
        let state_dir = unique_temp_path("queue-ended-reasons");
        let base = create_test_job(&state_dir, "background", "job");
        let with = |state: &str| QueueJobRecord {
            near_idle_since: None,
            local_agent_id: None,
            state: state.into(),
            queued_at: "2026-09-28T10:00:00Z".into(),
            finished_at: Some("2026-09-28T10:05:30Z".into()),
            ..base.clone()
        };
        assert_eq!(
            queue_job_ended_reason(&with("displaced")),
            Some((
                "displaced",
                "Stopped to make room for a perf run; not restarted".into()
            ))
        );
        assert_eq!(
            queue_job_ended_reason(&with("wait_expired")),
            Some(("gave_up", "Never started; gave up after 5m".into()))
        );
        let mut memory = with("memory_exceeded");
        assert_eq!(
            queue_job_ended_reason(&memory).unwrap().1,
            "Stopped: over its memory limit"
        );
        const GIB: i64 = 1024 * 1024 * 1024;
        memory.termination_detail = Some(serde_json::json!({
            "cause": "memory_budget",
            "process_group_rss_bytes": 241 * GIB,
            "memory_limit_bytes": 200 * GIB,
        }));
        assert_eq!(
            queue_job_ended_reason(&memory).unwrap().1,
            "Stopped: used 241.0 GiB against its 200.0 GiB memory limit"
        );
        // Host pressure: the job was within its budget; say what happened.
        memory.termination_detail = Some(serde_json::json!({
            "cause": "host_memory_pressure",
            "process_group_rss_bytes": 20 * GIB,
            "memory_limit_bytes": 240 * GIB,
            "host_available_bytes": 6 * GIB,
            "effective_reserve_bytes": 8 * GIB,
        }));
        assert_eq!(
            queue_job_ended_reason(&memory).unwrap().1,
            "Stopped: the machine ran low on memory (6.0 GiB free, 8.0 GiB reserve)"
        );
        // It names what else held the memory when the receipt recorded it.
        let detail = memory.termination_detail.as_mut().unwrap();
        detail["largest_outside_pid"] = 4974.into();
        detail["largest_outside_bytes"] = (37 * GIB).into();
        assert_eq!(
            queue_job_ended_reason(&memory).unwrap().1,
            "Stopped: the machine ran low on memory (6.0 GiB free, 8.0 GiB reserve); \
             largest process outside the queue: pid 4974 (37.0 GiB)"
        );
        memory.termination_detail = Some(serde_json::json!({
            "cause": "host_memory_unavailable",
            "process_group_rss_bytes": 20 * GIB,
            "memory_limit_bytes": 240 * GIB,
        }));
        assert_eq!(
            queue_job_ended_reason(&memory).unwrap().1,
            "Stopped: the machine's free memory could not be read"
        );
        // Rows from before causes were recorded name no cause at all.
        memory.termination_detail = Some(serde_json::json!({
            "process_group_rss_bytes": 20 * GIB,
            "memory_limit_bytes": 240 * GIB,
        }));
        assert_eq!(
            queue_job_ended_reason(&memory).unwrap().1,
            "Stopped: over its memory limit"
        );
        let mut processes = with("process_limit_exceeded");
        assert_eq!(
            queue_job_ended_reason(&processes).unwrap().1,
            "Stopped: over its process limit"
        );
        processes.peak_process_count = Some(2049);
        processes.process_limit = Some(2048);
        assert_eq!(
            queue_job_ended_reason(&processes).unwrap().1,
            "Stopped: over its process limit (2049 of 2048)"
        );
        assert_eq!(
            queue_job_ended_reason(&with("timed_out")),
            Some(("timed_out", "Stopped: ran past its 15m limit".into()))
        );
        for state in ["succeeded", "failed", "cancelled", "pending", "running"] {
            assert_eq!(queue_job_ended_reason(&with(state)), None, "{state}");
        }
        let mut stopped_shell = with("cancelled");
        stopped_shell.job_type = shell::SHELL_JOB_TYPE.to_owned();
        stopped_shell.termination_detail =
            Some(serde_json::json!({"cancelled_by": "Rajesh from the sm app"}));
        assert_eq!(
            queue_job_ended_reason(&stopped_shell),
            Some(("stopped", "Stopped by Rajesh from the sm app".into()))
        );
        assert_eq!(queue_short_duration(40), "40s");
        assert_eq!(queue_short_duration(300), "5m");
        assert_eq!(queue_short_duration(3600), "1h");
        assert_eq!(queue_short_duration(4800), "1h 20m");
        assert_eq!(queue_short_duration(-5), "0s");
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn expiry_notification_failure_does_not_block_later_admission() {
        let state_dir = unique_temp_path("queue-expiry-notification-failure");
        let message_queue_db = state_dir.join("unopenable-message-db");
        let create_job = |label: &str, notify_session_id: &str, max_wait_seconds: i64| {
            RetainedQueueStore::create_queue_job_in_state_dir_with_max_wait(
                &state_dir,
                CreateQueueJob {
                    local_submitter: None,
                    job_type: "background".into(),
                    label: label.into(),
                    requester_session_id: Some("requester".into()),
                    notify_session_id: notify_session_id.into(),
                    cwd: "/tmp".into(),
                    argv: Some(vec!["true".into()]),
                    script: None,
                    env: BTreeMap::new(),
                    timeout_seconds: 60,
                    cpu_percent: None,
                    gpu_percent: None,
                    memory_bytes: None,
                    rank_tickets: None,
                },
                max_wait_seconds,
            )
            .unwrap()
        };
        let expired = create_job("expired", "notify", 1);
        let eligible = create_job("eligible", "", 300);
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        conn.execute(
            "UPDATE queue_jobs SET queued_at = '2020-01-01T00:00:00Z' WHERE id = ?1",
            params![expired.id],
        )
        .unwrap();
        fs::create_dir_all(&message_queue_db).unwrap();

        let summary = admit_pending_queue_jobs_conn(
            &conn,
            &state_dir,
            &message_queue_db,
            0,
            QueueAdmissionPolicy::default(),
            true,
        )
        .unwrap();

        assert_eq!(
            get_queue_job_conn(&conn, &expired.id)
                .unwrap()
                .unwrap()
                .state,
            "wait_expired"
        );
        assert_eq!(summary.started, 1);
        assert_ne!(
            get_queue_job_conn(&conn, &eligible.id)
                .unwrap()
                .unwrap()
                .state,
            "pending"
        );
        // The admitted job's monitor writes into state_dir until it records the
        // job as finished; removing the directory before then races it.
        let deadline = Instant::now() + StdDuration::from_secs(10);
        while get_queue_job_conn(&conn, &eligible.id)
            .unwrap()
            .unwrap()
            .state
            == "running"
            && Instant::now() < deadline
        {
            thread::sleep(StdDuration::from_millis(20));
        }
        release_queue_admission_retry(&state_dir);
        drop(conn);
        // The admitted job's monitor thread may still be writing its log and
        // final state here, so cleanup is best-effort (sm#1432).
        let _ = fs::remove_dir_all(state_dir);
    }

    #[test]
    fn admission_stops_when_a_candidate_cannot_start_instead_of_spinning() {
        // `start` reopens the database under `state_dir`. When that copy no
        // longer holds the candidate (here: a different, empty state dir), the
        // pass must end rather than retry the same job until its wait expires
        // while holding the process-wide admission lock (sm#1432).
        let listing_dir = unique_temp_path("queue-admission-listing");
        let starting_dir = unique_temp_path("queue-admission-starting");
        fs::create_dir_all(&starting_dir).unwrap();
        let pending = RetainedQueueStore::create_queue_job_in_state_dir_with_max_wait(
            &listing_dir,
            CreateQueueJob {
                local_submitter: None,
                job_type: "background".into(),
                label: "diverged".into(),
                requester_session_id: Some("requester".into()),
                notify_session_id: String::new(),
                cwd: "/tmp".into(),
                argv: Some(vec!["true".into()]),
                script: None,
                env: BTreeMap::new(),
                timeout_seconds: 60,
                cpu_percent: None,
                gpu_percent: None,
                memory_bytes: None,
                rank_tickets: None,
            },
            300,
        )
        .unwrap();

        let (sender, receiver) = std::sync::mpsc::channel();
        let admission_listing_dir = listing_dir.clone();
        let admission_starting_dir = starting_dir.clone();
        thread::spawn(move || {
            let conn =
                open_queue_jobs_connection(&admission_listing_dir.join("queue_runner.db")).unwrap();
            let summary = admit_pending_queue_jobs_conn(
                &conn,
                &admission_starting_dir,
                &admission_starting_dir.join("message-queue.db"),
                0,
                QueueAdmissionPolicy::default(),
                true,
            )
            .map(|summary| summary.started);
            let _ = sender.send(summary);
        });
        let started = receiver
            .recv_timeout(StdDuration::from_secs(10))
            .expect("admission kept retrying a candidate that could not start")
            .unwrap();

        assert_eq!(started, 0);
        let conn = open_queue_jobs_connection(&listing_dir.join("queue_runner.db")).unwrap();
        assert_eq!(
            get_queue_job_conn(&conn, &pending.id)
                .unwrap()
                .unwrap()
                .state,
            "pending"
        );
        release_queue_admission_retry(&listing_dir);
        release_queue_admission_retry(&starting_dir);
        drop(conn);
        let _ = fs::remove_dir_all(listing_dir);
        let _ = fs::remove_dir_all(starting_dir);
    }

    #[test]
    fn perf_memory_guard_names_the_condition_that_fired_with_its_sample() {
        const GIB: i64 = 1024 * 1024 * 1024;
        let reserve = effective_memory_reserve_bytes(8 * GIB);
        let healthy_host = Some((512 * GIB, 400 * GIB));
        let pressured_host = Some((512 * GIB, reserve - 1));
        let mut failed = 0;

        let over = perf_memory_sample_trip(
            240 * GIB,
            Some(241 * GIB),
            healthy_host,
            8 * GIB,
            &mut failed,
        )
        .unwrap();
        assert_eq!(over.cause, "memory_budget");
        assert_eq!(over.process_group_rss_bytes, Some(241 * GIB));
        assert_eq!(over.memory_limit_bytes, Some(240 * GIB));
        assert_eq!(over.host_available_bytes, Some(400 * GIB));
        assert_eq!(over.effective_reserve_bytes, Some(reserve));
        assert_eq!(over.failed_host_samples, 0);

        // The job's own overrun is the cause even when the host is also short.
        let both = perf_memory_sample_trip(
            240 * GIB,
            Some(241 * GIB),
            pressured_host,
            8 * GIB,
            &mut failed,
        )
        .unwrap();
        assert_eq!(both.cause, "memory_budget");
        assert_eq!(both.host_available_bytes, Some(reserve - 1));

        // Host pressure alone is the host memory guard's call, not this job's.
        assert!(perf_memory_sample_trip(
            240 * GIB,
            Some(20 * GIB),
            pressured_host,
            8 * GIB,
            &mut failed
        )
        .is_none());
        assert!(
            perf_memory_sample_trip(240 * GIB, None, pressured_host, 8 * GIB, &mut failed)
                .is_none()
        );

        assert!(perf_memory_sample_trip(
            240 * GIB,
            Some(20 * GIB),
            healthy_host,
            8 * GIB,
            &mut failed
        )
        .is_none());
        assert!(
            perf_memory_sample_trip(240 * GIB, Some(20 * GIB), None, 8 * GIB, &mut failed)
                .is_none()
        );
        let blind =
            perf_memory_sample_trip(240 * GIB, Some(20 * GIB), None, 8 * GIB, &mut failed).unwrap();
        assert_eq!(blind.cause, "host_memory_unavailable");
        assert_eq!(blind.failed_host_samples, 2);
        assert_eq!(blind.host_available_bytes, None);
        assert_eq!(blind.process_group_rss_bytes, Some(20 * GIB));
    }

    fn running_perf_job_for_memory_guard(state_dir: &Path) -> (Connection, QueueJobRecord) {
        let job = RetainedQueueStore::create_queue_job_in_state_dir(
            state_dir,
            CreateQueueJob {
                local_submitter: None,
                job_type: "perf".into(),
                label: "guarded perf".into(),
                requester_session_id: Some("requester".into()),
                notify_session_id: "notify".into(),
                cwd: "/tmp".into(),
                argv: Some(vec!["true".into()]),
                script: None,
                env: BTreeMap::new(),
                timeout_seconds: 600,
                cpu_percent: Some(100),
                gpu_percent: Some(0),
                memory_bytes: Some(240 * 1024 * 1024 * 1024),
                rank_tickets: None,
            },
        )
        .unwrap();
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        conn.execute(
            "UPDATE queue_jobs SET state = 'running', started_at = ?2 WHERE id = ?1",
            params![job.id, now_rfc3339()],
        )
        .unwrap();
        (conn, job)
    }

    #[test]
    fn host_pressure_termination_is_persisted_before_kill_and_reported_as_host_pressure() {
        const GIB: i64 = 1024 * 1024 * 1024;
        let state_dir = unique_temp_path("memory-guard-host-pressure");
        let message_queue_db = state_dir.join("messages.db");
        let (conn, job) = running_perf_job_for_memory_guard(&state_dir);
        let trip = PerfMemoryGuardTrip {
            cause: MEMORY_GUARD_HOST_PRESSURE,
            sampled_at: "2026-09-12T09:45:52Z".into(),
            process_group_rss_bytes: Some(20 * GIB),
            memory_limit_bytes: Some(240 * GIB),
            host_available_bytes: Some(5 * GIB),
            effective_reserve_bytes: Some(8 * GIB),
            failed_host_samples: 0,
            queue_memory_bytes: None,
            largest_outside: None,
        };
        mark_queue_job_memory_terminating_conn(&conn, &job.id, &trip).unwrap();

        // The evidence is durable while the job is still being stopped.
        let stopping = get_queue_job_conn(&conn, &job.id).unwrap().unwrap();
        assert_eq!(stopping.state, "running");
        assert_eq!(
            stopping.holding_reason.as_deref(),
            Some("memory_terminating")
        );
        assert_eq!(stopping.termination_detail, Some(trip.to_json()));

        // A restart mid-termination still finishes the job as memory_exceeded.
        let runtime = get_queue_job_runtime_conn(&conn, &job.id).unwrap().unwrap();
        assert_eq!(
            recover_running_queue_job_conn(
                &conn,
                &state_dir,
                &message_queue_db,
                &runtime,
                0,
                QueueAdmissionPolicy::default(),
                None,
            )
            .unwrap(),
            RecoveredQueueJobAction::Finished("memory_exceeded")
        );
        let finished = get_queue_job_conn(&conn, &job.id).unwrap().unwrap();
        assert_eq!(finished.state, "memory_exceeded");
        assert_eq!(finished.holding_reason, None);
        assert_eq!(
            queue_job_termination_reason(&finished.state, finished.termination_detail.as_ref())
                .as_deref(),
            Some("host_memory_pressure")
        );
        let notifications = RetainedQueueStore::new(message_queue_db)
            .pending_messages_for_target_by_category("notify", "queue-completion", 10)
            .unwrap();
        assert_eq!(notifications.len(), 1);
        let text = &notifications[0].text;
        assert!(text.contains("completed: memory_exceeded termination=host_memory_pressure memory_guard: rss=21474836480B(20.0GiB) limit=257698037760B(240.0GiB) host_available=5368709120B(5.0GiB) reserve=8589934592B(8.0GiB) failed_host_samples=0 sampled_at=2026-09-12T09:45:52Z"), "{text}");
        assert!(!text.contains("termination=memory_budget"), "{text}");
        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
    }

    /// A job submitted with `--stop-grace`, running for real under a monitor.
    fn started_job_with_stop_grace(
        state_dir: &Path,
        label: &str,
        python: &str,
        stop_grace_seconds: i64,
        default_grace_seconds: u64,
    ) -> QueueJobRecord {
        // The script's last top-level sleep follows its signal setup; mark
        // that point so no signal lands before the handler is in place.
        fs::create_dir_all(state_dir).unwrap();
        let ready = state_dir.join(format!("{}.ready", label.replace(' ', "-")));
        let (setup, rest) = python
            .rsplit_once("time.sleep(60)")
            .expect("test job script ends in time.sleep(60)");
        let python = format!(
            "{setup}open({:?}, 'w').close()\ntime.sleep(60){rest}",
            ready.display().to_string()
        );
        let python = python.as_str();
        let job = RetainedQueueStore::create_queue_job_in_state_dir_with_options(
            state_dir,
            CreateQueueJob {
                local_submitter: None,
                job_type: "background".into(),
                label: label.into(),
                requester_session_id: Some("requester".into()),
                notify_session_id: "notify".into(),
                cwd: "/tmp".into(),
                argv: Some(vec!["python3".into(), "-c".into(), python.into()]),
                script: None,
                env: BTreeMap::new(),
                timeout_seconds: 0,
                cpu_percent: None,
                gpu_percent: None,
                memory_bytes: None,
                rank_tickets: None,
            },
            DEFAULT_QUEUE_MAX_WAIT_SECONDS,
            Some(stop_grace_seconds),
        )
        .unwrap();
        // Initialize before the monitor and completion reader can open this
        // database concurrently; this test exercises stopping, not migrations.
        RetainedQueueStore::new(state_dir.join("messages.db"))
            .ensure_schema()
            .unwrap();
        let started = RetainedQueueStore::start_queue_job_in_state_dir(
            state_dir,
            &state_dir.join("messages.db"),
            &job.id,
            default_grace_seconds,
        )
        .unwrap()
        .unwrap();
        assert_eq!(started.state, "running");
        let deadline = Instant::now() + StdDuration::from_secs(30);
        while !ready.exists() {
            assert!(Instant::now() < deadline, "test job never became ready");
            thread::sleep(StdDuration::from_millis(50));
        }
        started
    }

    fn completion_text(state_dir: &Path) -> String {
        // Terminal job state and the completion message are separate writes.
        // Wait for publication too, including a successfully read empty queue.
        let deadline = Instant::now() + StdDuration::from_secs(10);
        loop {
            match RetainedQueueStore::new(state_dir.join("messages.db"))
                .pending_messages_for_target_by_category("notify", "queue-completion", 10)
            {
                Ok(mut messages) => {
                    if let Some(message) = messages.pop() {
                        return message.text;
                    }
                    assert!(Instant::now() < deadline, "completion notice not published");
                }
                Err(error) => {
                    assert!(
                        Instant::now() < deadline,
                        "completion notice unreadable: {error:#}"
                    );
                }
            }
            thread::sleep(StdDuration::from_millis(100));
        }
    }

    #[test]
    fn completion_reader_waits_when_the_message_database_is_ready_but_empty() {
        let state_dir = unique_temp_path("queue-delayed-completion");
        let store = RetainedQueueStore::new(state_dir.join("messages.db"));
        store.ensure_schema().unwrap();
        assert!(store
            .pending_messages_for_target_by_category("notify", "queue-completion", 10)
            .unwrap()
            .is_empty());
        let publisher = thread::spawn(move || {
            thread::sleep(StdDuration::from_millis(200));
            store
                .enqueue_message_with_metadata(
                    "notify",
                    "delayed completion",
                    "sequential",
                    QueueMessageMetadata {
                        message_category: Some("queue-completion".into()),
                        ..QueueMessageMetadata::default()
                    },
                )
                .unwrap();
        });
        assert_eq!(completion_text(&state_dir), "delayed completion");
        publisher.join().unwrap();
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn cancel_waits_out_the_jobs_stop_grace_and_records_its_exit() {
        let state_dir = unique_temp_path("queue-stop-grace-cleanup");
        // Cleanup takes 2s, past the 1s server grace but inside the job's 30s.
        let job = started_job_with_stop_grace(
            &state_dir,
            "pod wave",
            "import signal, sys, time\n\
             def stop(*_):\n    time.sleep(2)\n    sys.exit(7)\n\
             signal.signal(signal.SIGTERM, stop)\ntime.sleep(60)",
            30,
            1,
        );
        let started = Instant::now();
        let cancelled = RetainedQueueStore::cancel_queue_job_in_state_dir(
            &state_dir,
            &state_dir.join("messages.db"),
            &job.id,
            1,
            QueueAdmissionPolicy::default(),
            false,
        )
        .unwrap()
        .unwrap();
        assert!(started.elapsed() >= StdDuration::from_secs(2));
        assert_eq!(cancelled.state, "cancelled");
        assert_eq!(cancelled.stop_signal.as_deref(), Some("SIGTERM"));
        assert_eq!(cancelled.stop_grace_seconds, Some(30));
        // The wrapper outlives SIGTERM and records the handler's exit code.
        assert_eq!(cancelled.exit_code, Some(7));
        let text = completion_text(&state_dir);
        assert!(
            text.contains("completed: cancelled termination=cancelled stop=SIGTERM (exited "),
            "{text}"
        );
        assert!(text.contains("s after it; grace 30s) exit=7"), "{text}");
        let _ = fs::remove_dir_all(state_dir);
    }

    #[test]
    fn cancel_answers_inside_the_grace_and_the_watcher_kills_at_the_deadline() {
        let state_dir = unique_temp_path("queue-stop-grace-deadline");
        let job = started_job_with_stop_grace(
            &state_dir,
            "stubborn",
            "import signal, time\nsignal.signal(signal.SIGTERM, signal.SIG_IGN)\ntime.sleep(60)",
            2,
            1,
        );
        let answered = RetainedQueueStore::cancel_queue_job_waiting_in_state_dir(
            &state_dir,
            &state_dir.join("messages.db"),
            &job.id,
            1,
            QueueAdmissionPolicy::default(),
            false,
            None,
            Some(StdDuration::from_millis(200)),
        )
        .unwrap()
        .unwrap();
        assert_eq!(answered.state, "running");
        assert_eq!(answered.holding_reason.as_deref(), Some("cancelling"));
        assert_eq!(answered.stop_signal.as_deref(), Some("SIGTERM"));
        assert!(queue_job_stop_deadline_at(&answered, 1).is_some());
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        let deadline = Instant::now() + StdDuration::from_secs(20);
        let finished = loop {
            let row = get_queue_job_conn(&conn, &job.id).unwrap().unwrap();
            if row.state != "running" {
                break row;
            }
            assert!(Instant::now() < deadline, "the watcher never ended the job");
            thread::sleep(StdDuration::from_millis(100));
        };
        assert_eq!(finished.state, "cancelled");
        assert_eq!(finished.stop_signal.as_deref(), Some("SIGKILL"));
        let text = completion_text(&state_dir);
        assert!(
            text.contains("stop=SIGKILL (still running 2s after SIGTERM)"),
            "{text}"
        );
        drop(conn);
        let _ = fs::remove_dir_all(state_dir);
    }

    #[test]
    fn a_deferred_stop_waits_for_and_kills_an_escaped_descendant() {
        let state_dir = unique_temp_path("queue-stop-grace-escaped");
        fs::create_dir_all(&state_dir).unwrap();
        let pid_file = state_dir.join("escaped.pid");
        // The job starts a setsid'd child that ignores SIGTERM, then exits
        // on SIGTERM itself, leaving its group empty.
        let child_script = state_dir.join("escaped.py");
        fs::write(
            &child_script,
            format!(
                "import os, signal, time\n\
                 signal.signal(signal.SIGTERM, signal.SIG_IGN)\n\
                 open({:?}, 'w').write(str(os.getpid()))\n\
                 time.sleep(60)\n",
                pid_file.display().to_string()
            ),
        )
        .unwrap();
        let python = format!(
            "import subprocess, sys, time\n\
             subprocess.Popen([sys.executable, {:?}], start_new_session=True)\n\
             time.sleep(60)",
            child_script.display().to_string()
        );
        let job = started_job_with_stop_grace(&state_dir, "escaper", &python, 2, 1);
        let deadline = Instant::now() + StdDuration::from_secs(10);
        while !pid_file.exists() || fs::read_to_string(&pid_file).unwrap().is_empty() {
            assert!(Instant::now() < deadline, "descendant never started");
            thread::sleep(StdDuration::from_millis(50));
        }
        let escaped: i64 = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let answered = RetainedQueueStore::cancel_queue_job_waiting_in_state_dir(
            &state_dir,
            &state_dir.join("messages.db"),
            &job.id,
            1,
            QueueAdmissionPolicy::default(),
            false,
            None,
            Some(StdDuration::from_millis(500)),
        )
        .unwrap()
        .unwrap();
        // The group is gone by now, but the escaped descendant is not.
        assert_eq!(answered.state, "running");
        assert!(process_exists(escaped));
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        let deadline = Instant::now() + StdDuration::from_secs(20);
        let finished = loop {
            let row = get_queue_job_conn(&conn, &job.id).unwrap().unwrap();
            if row.state != "running" {
                break row;
            }
            assert!(Instant::now() < deadline, "the watcher never ended the job");
            thread::sleep(StdDuration::from_millis(100));
        };
        assert_eq!(finished.state, "cancelled");
        assert_eq!(finished.stop_signal.as_deref(), Some("SIGKILL"));
        assert!(
            !process_exists(escaped),
            "escaped descendant survived the stop"
        );
        drop(conn);
        let _ = fs::remove_dir_all(state_dir);
    }

    #[test]
    fn restart_recovery_kills_an_escaped_descendant_after_the_group_exits() {
        let state_dir = unique_temp_path("queue-stop-grace-restart-escaped");
        fs::create_dir_all(&state_dir).unwrap();
        // Stands in for a setsid'd descendant: its own session, deaf to
        // SIGTERM, and not our child, so launchd reaps it once killed.
        let launched = Command::new("python3")
            .args([
                "-c",
                "import subprocess, sys\n\
                 p = subprocess.Popen([sys.executable, '-c', 'import signal, time; \
                 signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(60)'], \
                 start_new_session=True, stdin=subprocess.DEVNULL, \
                 stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)\nprint(p.pid)",
            ])
            .output()
            .unwrap();
        let escaped_pid: i64 = String::from_utf8_lossy(&launched.stdout)
            .trim()
            .parse()
            .unwrap();
        let mut gone = Command::new("/usr/bin/true")
            .process_group(0)
            .spawn()
            .unwrap();
        let gone_pgid = i64::from(gone.id());
        gone.wait().unwrap();
        thread::sleep(StdDuration::from_millis(500));
        assert!(process_exists(escaped_pid));
        let job = running_job_with_pgid(&state_dir, "background", "pod wave", gone_pgid);
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        conn.execute(
            "UPDATE queue_jobs SET holding_reason = 'cancelling', stop_requested_at = ?2,
                 stop_signal = 'SIGTERM', stop_grace_seconds = 1, stop_escaped_pids = ?3
             WHERE id = ?1",
            params![job.id, now_rfc3339(), format!("[{escaped_pid}]")],
        )
        .unwrap();
        let summary = RetainedQueueStore::recover_queue_jobs_in_state_dir(
            &state_dir,
            &state_dir.join("messages.db"),
            1,
        )
        .unwrap();
        assert_eq!(summary.polling_running, 1);
        let deadline = Instant::now() + StdDuration::from_secs(20);
        let finished = loop {
            let row = get_queue_job_conn(&conn, &job.id).unwrap().unwrap();
            if row.state != "running" {
                break row;
            }
            assert!(
                Instant::now() < deadline,
                "the poller never finished the job"
            );
            thread::sleep(StdDuration::from_millis(100));
        };
        assert_eq!(finished.state, "cancelled");
        assert_eq!(finished.stop_signal.as_deref(), Some("SIGKILL"));
        assert!(
            !process_exists(escaped_pid),
            "escaped descendant survived recovery"
        );
        drop(conn);
        let _ = fs::remove_dir_all(state_dir);
    }

    #[test]
    fn perf_waits_while_a_displaced_job_uses_its_stop_grace() {
        const GIB: i64 = 1024 * 1024 * 1024;
        TEST_HOST_MEMORY.with(|host| host.set(Some((256 * GIB, 200 * GIB))));
        let state_dir = unique_temp_path("queue-stop-grace-displacement");
        let background = started_job_with_stop_grace(
            &state_dir,
            "pod wave",
            "import signal, time\nsignal.signal(signal.SIGTERM, signal.SIG_IGN)\ntime.sleep(60)",
            30,
            0,
        );
        let perf = RetainedQueueStore::create_queue_job_in_state_dir(
            &state_dir,
            CreateQueueJob {
                local_submitter: None,
                job_type: "perf".into(),
                label: "bench".into(),
                requester_session_id: Some("requester".into()),
                notify_session_id: "notify".into(),
                cwd: "/tmp".into(),
                argv: Some(vec!["true".into()]),
                script: None,
                env: BTreeMap::new(),
                timeout_seconds: 60,
                cpu_percent: Some(100),
                gpu_percent: Some(0),
                memory_bytes: Some(GIB),
                rank_tickets: None,
            },
        )
        .unwrap();
        let started = Instant::now();
        RetainedQueueStore::admit_queue_jobs_in_state_dir(
            &state_dir,
            &state_dir.join("messages.db"),
            0,
        )
        .unwrap();
        // Admission waited the server grace (0s) plus 5s, not the job's 30s.
        assert!(started.elapsed() < StdDuration::from_secs(15));
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        let displaced = get_queue_job_conn(&conn, &background.id).unwrap().unwrap();
        assert_eq!(displaced.state, "running");
        assert_eq!(displaced.holding_reason.as_deref(), Some("displacing"));
        let held = get_queue_job_conn(&conn, &perf.id).unwrap().unwrap();
        assert_eq!(held.state, "pending");
        assert_eq!(
            held.holding_reason.as_deref(),
            Some("awaiting_displacement")
        );
        TEST_HOST_MEMORY.with(|host| host.set(None));
        terminate_process_group(background.process_group_id.unwrap(), true);
        let deadline = Instant::now() + StdDuration::from_secs(20);
        while get_queue_job_conn(&conn, &background.id)
            .unwrap()
            .unwrap()
            .state
            == "running"
        {
            assert!(
                Instant::now() < deadline,
                "the watcher never finished the job"
            );
            thread::sleep(StdDuration::from_millis(100));
        }
        drop(conn);
        let _ = fs::remove_dir_all(state_dir);
    }

    #[test]
    fn restart_recovery_waits_out_a_stop_without_a_second_sigterm() {
        let state_dir = unique_temp_path("queue-stop-grace-restart");
        fs::create_dir_all(&state_dir).unwrap();
        let count = state_dir.join("sigterms");
        let ready = state_dir.join("ready");
        let python = format!(
            "import signal, sys, time\n\
             def stop(*_):\n    open({count:?}, 'a').write('x')\n\
             signal.signal(signal.SIGTERM, stop)\nopen({ready:?}, 'w').close()\n\
             end = time.time() + 3\n\
             while time.time() < end: time.sleep(0.05)\nsys.exit(0)",
            count = count.display().to_string(),
            ready = ready.display().to_string()
        );
        let mut child = Command::new("python3")
            .args(["-c", &python])
            .process_group(0)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + StdDuration::from_secs(30);
        while !ready.exists() {
            assert!(Instant::now() < deadline, "test process never became ready");
            thread::sleep(StdDuration::from_millis(50));
        }
        let pgid = i64::from(child.id());
        let job = running_job_with_pgid(&state_dir, "background", "pod wave", pgid);
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        // The previous server cancelled it with a 30s grace, then restarted.
        conn.execute(
            "UPDATE queue_jobs SET holding_reason = 'cancelling', stop_requested_at = ?2,
                 stop_signal = 'SIGTERM', stop_grace_seconds = 30 WHERE id = ?1",
            params![job.id, now_rfc3339()],
        )
        .unwrap();
        terminate_process_group(pgid, false);
        let started = Instant::now();
        let summary = RetainedQueueStore::recover_queue_jobs_in_state_dir(
            &state_dir,
            &state_dir.join("messages.db"),
            1,
        )
        .unwrap();
        assert!(
            started.elapsed() < StdDuration::from_secs(10),
            "startup waited for the grace"
        );
        assert_eq!(summary.polling_running, 1);
        let _ = child.wait();
        let deadline = Instant::now() + StdDuration::from_secs(20);
        let finished = loop {
            let row = get_queue_job_conn(&conn, &job.id).unwrap().unwrap();
            if row.state != "running" {
                break row;
            }
            assert!(
                Instant::now() < deadline,
                "the poller never finished the job"
            );
            thread::sleep(StdDuration::from_millis(100));
        };
        assert_eq!(finished.state, "cancelled");
        assert_eq!(finished.stop_signal.as_deref(), Some("SIGTERM"));
        assert_eq!(fs::read_to_string(&count).unwrap(), "x");
        drop(conn);
        let _ = fs::remove_dir_all(state_dir);
    }

    fn running_job_with_pgid(
        state_dir: &Path,
        job_type: &str,
        label: &str,
        pgid: i64,
    ) -> QueueJobRecord {
        let job = RetainedQueueStore::create_queue_job_in_state_dir(
            state_dir,
            CreateQueueJob {
                local_submitter: None,
                job_type: job_type.into(),
                label: label.into(),
                requester_session_id: Some("requester".into()),
                notify_session_id: "notify".into(),
                cwd: "/tmp".into(),
                argv: Some(vec!["true".into()]),
                script: None,
                env: BTreeMap::new(),
                timeout_seconds: 600,
                cpu_percent: None,
                gpu_percent: None,
                memory_bytes: None,
                rank_tickets: None,
            },
        )
        .unwrap();
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        conn.execute(
            "UPDATE queue_jobs SET state = 'running', started_at = ?2, pid = ?3, process_group_id = ?3 WHERE id = ?1",
            params![job.id, now_rfc3339(), pgid],
        )
        .unwrap();
        job
    }

    #[test]
    fn host_memory_guard_stops_the_largest_job_of_any_type_only_under_pressure() {
        const GIB: i64 = 1024 * 1024 * 1024;
        const MIB: i64 = 1024 * 1024;
        let state_dir = unique_temp_path("host-memory-guard-victim");
        let tests = running_job_with_pgid(&state_dir, "tests", "big tests", 101);
        let background = running_job_with_pgid(&state_dir, "background", "small bg", 102);
        let service = running_job_with_pgid(&state_dir, "service", "tiny svc", 103);
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        let reserve = effective_memory_reserve_bytes(8 * GIB);
        let rss: HashMap<i64, i64> = [(101, 30 * GIB), (102, 2 * GIB), (103, 100 * MIB)]
            .into_iter()
            .collect();

        // Enough headroom: nothing is stopped.
        assert_eq!(
            host_memory_guard_pass(&conn, Some((256 * GIB, reserve)), 8 * GIB, &rss).unwrap(),
            None
        );
        // Unknown host memory: nothing is stopped either.
        assert_eq!(
            host_memory_guard_pass(&conn, None, 8 * GIB, &rss).unwrap(),
            None
        );

        // Under pressure the largest job goes first, whatever its type.
        let host = Some((256 * GIB, reserve - 1));
        assert_eq!(
            host_memory_guard_pass(&conn, host, 8 * GIB, &rss).unwrap(),
            Some((tests.id.clone(), 101))
        );
        let marked = get_queue_job_conn(&conn, &tests.id).unwrap().unwrap();
        assert_eq!(marked.holding_reason.as_deref(), Some("memory_terminating"));
        let detail = marked.termination_detail.unwrap();
        assert_eq!(detail["cause"], "host_memory_pressure");
        assert_eq!(detail["process_group_rss_bytes"], 30 * GIB);
        assert_eq!(detail["host_available_bytes"], reserve - 1);

        // A job already being stopped is not picked again; the next largest is.
        assert_eq!(
            host_memory_guard_pass(&conn, host, 8 * GIB, &rss).unwrap(),
            Some((background.id.clone(), 102))
        );
        // Jobs under 512 MiB are never stopped for host pressure.
        assert_eq!(
            host_memory_guard_pass(&conn, host, 8 * GIB, &rss).unwrap(),
            None
        );
        assert_eq!(
            get_queue_job_conn(&conn, &service.id)
                .unwrap()
                .unwrap()
                .holding_reason,
            None
        );
        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn host_memory_guard_stops_service_jobs_last_and_pinned_jobs_only_at_critical() {
        // 2026-10-22: a pinned scoring run must outlast every other job, and
        // a service watcher waiting on remote work goes after batch work.
        const GIB: i64 = 1024 * 1024 * 1024;
        let state_dir = unique_temp_path("host-memory-guard-pins");
        let pinned = running_job_with_pgid(&state_dir, "background", "iter7 score", 101);
        let service = running_job_with_pgid(&state_dir, "service", "watch8", 102);
        let tests = running_job_with_pgid(&state_dir, "tests", "gate", 103);
        let pinned_at = set_queue_job_pinned_in_state_dir(&state_dir, &pinned.id, true).unwrap();
        assert!(pinned_at.unwrap().is_some());
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        let rss: HashMap<i64, i64> = [(101, 130 * GIB), (102, 10 * GIB), (103, GIB)]
            .into_iter()
            .collect();
        let host = Some((256 * GIB, 1));
        // The smaller tests job goes before the larger service job...
        assert_eq!(
            host_memory_guard_pass(&conn, host, 8 * GIB, &rss).unwrap(),
            Some((tests.id.clone(), 103))
        );
        // ...then the service job; the pinned job never at warn.
        assert_eq!(
            host_memory_guard_pass(&conn, host, 8 * GIB, &rss).unwrap(),
            Some((service.id.clone(), 102))
        );
        TEST_HOST_PRESSURE.with(|pressure| pressure.set(Some((2, 256 * GIB))));
        assert_eq!(
            host_memory_guard_pass(&conn, host, 8 * GIB, &rss).unwrap(),
            None
        );
        // At critical pressure with nothing else left, the pinned job goes.
        TEST_HOST_PRESSURE.with(|pressure| pressure.set(Some((4, 256 * GIB))));
        let critical = host_memory_guard_pass(&conn, host, 8 * GIB, &rss).unwrap();
        TEST_HOST_PRESSURE.with(|pressure| pressure.set(None));
        assert_eq!(critical, Some((pinned.id.clone(), 101)));
        drop(conn);
        // Unpinning clears it; an ended job cannot be pinned.
        assert_eq!(
            set_queue_job_pinned_in_state_dir(&state_dir, &pinned.id, false).unwrap(),
            Some(None)
        );
        assert_eq!(
            set_queue_job_pinned_in_state_dir(&state_dir, "job_missing", true).unwrap(),
            None
        );
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn host_memory_guard_stops_a_job_under_kernel_warn_with_32_gib_free() {
        // 2026-10-07 11:18: 32 GiB outside "Memory Used" and the kernel at
        // warn, 48 s before it killed the largest process (sm#2053).
        const GIB: i64 = 1024 * 1024 * 1024;
        let state_dir = unique_temp_path("host-memory-guard-warn");
        let job = running_job_with_pgid(&state_dir, "background", "summaries", 101);
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        let rss: HashMap<i64, i64> = [(101, 140 * GIB)].into_iter().collect();
        let host = Some((256 * GIB, 32 * GIB));
        assert_eq!(
            host_memory_guard_pass(&conn, host, 8 * GIB, &rss).unwrap(),
            None
        );
        TEST_HOST_PRESSURE.with(|pressure| pressure.set(Some((2, 256 * GIB))));
        assert_eq!(effective_memory_reserve_bytes(8 * GIB), 64 * GIB);
        assert_eq!(
            host_memory_guard_pass(&conn, host, 8 * GIB, &rss).unwrap(),
            Some((job.id.clone(), 101))
        );
        TEST_HOST_PRESSURE.with(|pressure| pressure.set(None));
        let detail = get_queue_job_conn(&conn, &job.id)
            .unwrap()
            .unwrap()
            .termination_detail
            .unwrap();
        assert_eq!(detail["cause"], "host_memory_pressure");
        assert_eq!(detail["effective_reserve_bytes"], 64 * GIB);
        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn host_memory_guard_leaves_a_job_that_is_already_being_cancelled() {
        const GIB: i64 = 1024 * 1024 * 1024;
        let state_dir = unique_temp_path("host-memory-guard-cancel-race");
        let job = running_job_with_pgid(&state_dir, "background", "cancelling", 201);
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        conn.execute(
            "UPDATE queue_jobs SET holding_reason = 'cancelling' WHERE id = ?1",
            params![job.id],
        )
        .unwrap();
        let rss: HashMap<i64, i64> = [(201, 40 * GIB)].into_iter().collect();
        let host = Some((256 * GIB, 0));
        assert_eq!(
            host_memory_guard_pass(&conn, host, 8 * GIB, &rss).unwrap(),
            None
        );
        assert_eq!(
            get_queue_job_conn(&conn, &job.id)
                .unwrap()
                .unwrap()
                .holding_reason
                .as_deref(),
            Some("cancelling")
        );
        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn host_memory_guard_stop_finishes_a_tests_job_as_memory_exceeded_with_host_pressure() {
        const GIB: i64 = 1024 * 1024 * 1024;
        let state_dir = unique_temp_path("host-memory-guard-tests-job");
        let message_queue_db = state_dir.join("messages.db");
        let job = running_job_with_pgid(&state_dir, "tests", "suite", 301);
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        let rss: HashMap<i64, i64> = [(301, 12 * GIB)].into_iter().collect();
        host_memory_guard_pass(&conn, Some((256 * GIB, GIB)), 8 * GIB, &rss)
            .unwrap()
            .unwrap();
        // The job's own watcher sees its process exit and records the outcome.
        finish_queue_job_in_state_dir_if_running(
            &state_dir,
            &message_queue_db,
            &job.id,
            "failed",
            Some(143),
            0,
            QueueAdmissionPolicy::default(),
        )
        .unwrap();
        let finished = get_queue_job_conn(&conn, &job.id).unwrap().unwrap();
        assert_eq!(finished.state, "memory_exceeded");
        assert_eq!(
            queue_job_termination_reason(&finished.state, finished.termination_detail.as_ref())
                .as_deref(),
            Some("host_memory_pressure")
        );
        let notifications = RetainedQueueStore::new(message_queue_db)
            .pending_messages_for_target_by_category("notify", "queue-completion", 10)
            .unwrap();
        assert_eq!(notifications.len(), 1);
        assert!(
            notifications[0]
                .text
                .contains("termination=host_memory_pressure"),
            "{}",
            notifications[0].text
        );
        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
    }

    /// Real processes end to end: a job holding 700 MiB is found by the real
    /// `ps` listing, stopped by process group, and finished by its own
    /// monitor as host-pressure `memory_exceeded`. Needs python3; run with
    /// `--ignored host_memory_guard_stops_a_real_job`.
    #[test]
    #[ignore]
    fn host_memory_guard_stops_a_real_job() {
        const GIB: i64 = 1024 * 1024 * 1024;
        let state_dir = unique_temp_path("host-memory-guard-real");
        let message_queue_db = state_dir.join("messages.db");
        let job = RetainedQueueStore::create_queue_job_in_state_dir(
            &state_dir,
            CreateQueueJob {
                local_submitter: None,
                job_type: "tests".into(),
                label: "memory hog".into(),
                requester_session_id: Some("requester".into()),
                notify_session_id: "notify".into(),
                cwd: "/tmp".into(),
                argv: Some(vec![
                    "python3".into(),
                    "-c".into(),
                    "import time; b = b'x' * (700 * 2**20); time.sleep(120)".into(),
                ]),
                script: None,
                env: BTreeMap::new(),
                timeout_seconds: 300,
                cpu_percent: None,
                gpu_percent: None,
                memory_bytes: None,
                rank_tickets: None,
            },
        )
        .unwrap();
        let started = RetainedQueueStore::start_queue_job_in_state_dir(
            &state_dir,
            &message_queue_db,
            &job.id,
            2,
        )
        .unwrap()
        .unwrap();
        assert_eq!(started.state, "running");
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        let deadline = Instant::now() + StdDuration::from_secs(30);
        let (job_id, pgid) = loop {
            let rss = job_memory_by_process_group(
                &process_listing().unwrap(),
                &running_job_process_groups(&conn).unwrap(),
                job_process_footprint,
            );
            if let Some(victim) =
                // Just under the reserve: the job alone can restore it.
                host_memory_guard_pass(&conn, Some((256 * GIB, 8 * GIB - 1)), 8 * GIB, &rss)
                        .unwrap()
            {
                break victim;
            }
            assert!(Instant::now() < deadline, "job never reached 512 MiB");
            thread::sleep(StdDuration::from_millis(200));
        };
        assert_eq!(job_id, job.id);
        terminate_process_group_with_grace(pgid, 2);
        let deadline = Instant::now() + StdDuration::from_secs(30);
        let finished = loop {
            let row = get_queue_job_conn(&conn, &job.id).unwrap().unwrap();
            if row.state != "running" {
                break row;
            }
            assert!(Instant::now() < deadline, "monitor never finished the job");
            thread::sleep(StdDuration::from_millis(200));
        };
        assert_eq!(finished.state, "memory_exceeded");
        assert_eq!(
            queue_job_termination_reason(&finished.state, finished.termination_detail.as_ref())
                .as_deref(),
            Some("host_memory_pressure")
        );
        assert!(!process_group_exists(pgid));
        drop(conn);
        let _ = fs::remove_dir_all(state_dir);
    }

    #[test]
    fn no_job_of_any_type_starts_while_the_host_is_below_its_memory_reserve() {
        const GIB: i64 = 1024 * 1024 * 1024;
        let state_dir = unique_temp_path("admission-host-pressure");
        let message_queue_db = state_dir.join("messages.db");
        let job = RetainedQueueStore::create_queue_job_in_state_dir(
            &state_dir,
            CreateQueueJob {
                local_submitter: None,
                job_type: "tests".into(),
                label: "waits for memory".into(),
                requester_session_id: Some("requester".into()),
                notify_session_id: "notify".into(),
                cwd: "/tmp".into(),
                argv: Some(vec!["true".into()]),
                script: None,
                env: BTreeMap::new(),
                timeout_seconds: 60,
                cpu_percent: None,
                gpu_percent: None,
                memory_bytes: None,
                rank_tickets: None,
            },
        )
        .unwrap();
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        let policy = QueueAdmissionPolicy {
            max_running_jobs: 4,
            ..QueueAdmissionPolicy::default()
        };
        let reserve = effective_memory_reserve_bytes(policy.memory_min_free_bytes);

        TEST_HOST_MEMORY.with(|host| host.set(Some((256 * GIB, reserve - 1))));
        let held =
            admit_pending_queue_jobs_conn(&conn, &state_dir, &message_queue_db, 0, policy, true)
                .unwrap();
        assert_eq!(held.started, 0);
        let row = get_queue_job_conn(&conn, &job.id).unwrap().unwrap();
        assert_eq!(row.state, "pending");
        assert_eq!(row.holding_reason.as_deref(), Some("memory_pressure"));
        let context = queue_hold_explanation(&row, std::slice::from_ref(&row), policy).unwrap();
        assert!(
            context["detail"]
                .as_str()
                .unwrap()
                .contains("below its memory safety reserve"),
            "{context}"
        );

        TEST_HOST_MEMORY.with(|host| host.set(Some((256 * GIB, 200 * GIB))));
        let admitted =
            admit_pending_queue_jobs_conn(&conn, &state_dir, &message_queue_db, 0, policy, true)
                .unwrap();
        assert_eq!(admitted.started, 1);
        TEST_HOST_MEMORY.with(|host| host.set(None));
        release_queue_admission_retry(&state_dir);
        drop(conn);
        let _ = fs::remove_dir_all(state_dir);
    }

    #[test]
    fn unused_memory_commitments_count_each_budget_less_its_measured_use() {
        const GIB: i64 = 1024 * 1024 * 1024;
        let measured = HashMap::from([(10, 106 * GIB), (11, 40 * GIB)]);
        // 180 GiB scorer using 106; 32 GiB cache over its budget counts zero;
        // an unmeasured 8 GiB job counts in full; undeclared jobs count nothing.
        let owed = unused_memory_commitments(
            [
                (Some(180 * GIB), Some(10)),
                (Some(32 * GIB), Some(11)),
                (Some(8 * GIB), Some(12)),
                (None, Some(13)),
            ],
            &measured,
        );
        assert_eq!(owed, 74 * GIB + 8 * GIB);
        assert_eq!(
            committed_memory_shortfall(32 * GIB, 74 * GIB, 8 * GIB, 114 * GIB),
            None
        );
        assert_eq!(
            committed_memory_shortfall(32 * GIB, 74 * GIB, 8 * GIB, 113 * GIB),
            Some(GIB)
        );
    }

    #[test]
    fn a_declared_job_waits_while_running_jobs_are_still_owed_their_budgets() {
        const GIB: i64 = 1024 * 1024 * 1024;
        let state_dir = unique_temp_path("admission-committed-memory");
        let message_queue_db = state_dir.join("messages.db");
        let declared = |label: &str, memory: i64| {
            RetainedQueueStore::create_queue_job_in_state_dir(
                &state_dir,
                CreateQueueJob {
                    local_submitter: None,
                    job_type: "background".into(),
                    label: label.into(),
                    requester_session_id: Some("requester".into()),
                    notify_session_id: "notify".into(),
                    cwd: "/tmp".into(),
                    argv: Some(vec!["true".into()]),
                    script: None,
                    env: BTreeMap::new(),
                    timeout_seconds: 60,
                    cpu_percent: None,
                    gpu_percent: None,
                    memory_bytes: Some(memory),
                    rank_tickets: None,
                },
            )
            .unwrap()
        };
        let scorer = declared("scorer", 180 * GIB);
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        conn.execute(
            "UPDATE queue_jobs SET state = 'running', started_at = ?2, pid = 501, process_group_id = 501 WHERE id = ?1",
            params![scorer.id, now_rfc3339()],
        )
        .unwrap();
        let cache = declared("cache", 32 * GIB);
        let small = declared("small", 4 * GIB);
        let policy = QueueAdmissionPolicy {
            max_running_jobs: 4,
            background_max_concurrent: 4,
            ..QueueAdmissionPolicy::default()
        };
        let reserve = effective_memory_reserve_bytes(policy.memory_min_free_bytes);

        // The scorer uses 106 of its 180 GiB: 74 GiB is still owed to it, so
        // 32 GiB more needs 106 GiB plus the reserve free. The 4 GiB job
        // queued behind it fits and starts.
        TEST_JOB_MEMORY
            .with(|memory| *memory.borrow_mut() = Some(HashMap::from([(501, 106 * GIB)])));
        TEST_HOST_MEMORY.with(|host| host.set(Some((256 * GIB, 106 * GIB + reserve - 1))));
        let held =
            admit_pending_queue_jobs_conn(&conn, &state_dir, &message_queue_db, 0, policy, true)
                .unwrap();
        assert_eq!(held.started, 1);
        let small = get_queue_job_conn(&conn, &small.id).unwrap().unwrap();
        assert_ne!(small.state, "pending");
        let row = get_queue_job_conn(&conn, &cache.id).unwrap().unwrap();
        assert_eq!(row.state, "pending");
        assert_eq!(row.holding_reason.as_deref(), Some("memory_pressure"));
        let all = [
            get_queue_job_conn(&conn, &scorer.id).unwrap().unwrap(),
            row.clone(),
        ];
        let context = queue_hold_explanation(&row, &all, policy).unwrap();
        assert!(
            context["detail"]
                .as_str()
                .unwrap()
                .contains("74.0 GiB that running jobs declared and have not used yet"),
            "{context}"
        );

        // A still-running 4 GiB job is owed its whole unmeasured budget too.
        TEST_HOST_MEMORY.with(|host| host.set(Some((256 * GIB, 110 * GIB + reserve))));
        let admitted =
            admit_pending_queue_jobs_conn(&conn, &state_dir, &message_queue_db, 0, policy, true)
                .unwrap();
        assert_eq!(admitted.started, 1);
        TEST_HOST_MEMORY.with(|host| host.set(None));
        TEST_JOB_MEMORY.with(|memory| *memory.borrow_mut() = None);
        release_queue_admission_retry(&state_dir);
        drop(conn);
        let _ = fs::remove_dir_all(state_dir);
    }

    fn background_job_with_memory(
        state_dir: &Path,
        label: &str,
        memory: i64,
        max_wait_seconds: i64,
    ) -> QueueJobRecord {
        RetainedQueueStore::create_queue_job_in_state_dir_with_max_wait(
            state_dir,
            CreateQueueJob {
                local_submitter: None,
                job_type: "background".into(),
                label: label.into(),
                requester_session_id: Some("requester".into()),
                notify_session_id: "notify".into(),
                cwd: "/tmp".into(),
                argv: Some(vec!["true".into()]),
                script: None,
                env: BTreeMap::new(),
                timeout_seconds: 60,
                cpu_percent: None,
                gpu_percent: None,
                memory_bytes: Some(memory),
                rank_tickets: None,
            },
            max_wait_seconds,
        )
        .unwrap()
    }

    #[test]
    fn memory_wait_receipt_keeps_running_jobs_unused_budgets() {
        const GIB: i64 = 1024 * 1024 * 1024;
        let state_dir = unique_temp_path("memory-wait-receipt");
        let message_queue_db = state_dir.join("messages.db");
        let scorer = background_job_with_memory(&state_dir, "scorer", 180 * GIB, 7200);
        let gate = background_job_with_memory(&state_dir, "gate", 16 * GIB, 1);
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        conn.execute(
            "UPDATE queue_jobs SET state = 'running', started_at = ?2, pid = 501, process_group_id = 501 WHERE id = ?1",
            params![scorer.id, now_rfc3339()],
        )
        .unwrap();
        conn.execute(
            "UPDATE queue_jobs SET queued_at = '2020-01-01T00:00:00Z', holding_reason = 'memory_pressure' WHERE id = ?1",
            params![gate.id],
        )
        .unwrap();
        let policy = QueueAdmissionPolicy::default();
        let reserve = effective_memory_reserve_bytes(policy.memory_min_free_bytes);
        // The scorer uses 106 of its 180 GiB: 74 GiB is still owed to it.
        // 80 GiB free covers the gate's own 16 GiB and the reserve, not that.
        TEST_JOB_MEMORY
            .with(|memory| *memory.borrow_mut() = Some(HashMap::from([(501, 106 * GIB)])));
        TEST_HOST_MEMORY.with(|host| host.set(Some((256 * GIB, 80 * GIB))));
        let gate_only = [get_queue_job_runtime_conn(&conn, &gate.id)
            .unwrap()
            .unwrap()];
        assert_eq!(
            expire_pending_queue_jobs_conn(&conn, &gate_only, &message_queue_db, policy).unwrap(),
            1
        );
        TEST_HOST_MEMORY.with(|host| host.set(None));
        TEST_JOB_MEMORY.with(|memory| *memory.borrow_mut() = None);

        let notifications = RetainedQueueStore::new(message_queue_db)
            .pending_messages_for_target_by_category("notify", "queue-completion", 10)
            .unwrap();
        let expected = format!(
            "wait_reason=memory_pressure available=80.0 GiB required={} memory_budget=16.0 GiB unused_commitments=74.0 GiB safety_reserve={}",
            memory_amount_text(90 * GIB + reserve),
            memory_amount_text(reserve)
        );
        assert!(
            notifications[0].text.contains(&expected),
            "{}",
            notifications[0].text
        );
        let expired = get_queue_job_conn(&conn, &gate.id).unwrap().unwrap();
        let blocker =
            queue_wait_blocker_text(expired.termination_detail.as_ref().unwrap()).unwrap();
        assert!(
            blocker.contains(
                "16.0 GiB job budget + 74.0 GiB that running jobs declared and have not used yet"
            ),
            "{blocker}"
        );
        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn a_job_held_for_memory_the_local_model_holds_yields_it_and_blocks_its_reload() {
        const GIB: i64 = 1024 * 1024 * 1024;
        const GB: i64 = 1_000_000_000;
        let state_dir = unique_temp_path("memory-wait-model-yield");
        let message_queue_db = state_dir.join("messages.db");
        let read = background_job_with_memory(&state_dir, "seed read", 180 * GIB, 7200);
        // The fixture model is ready with a 150 GB footprint.
        let model = crate::local_model::register_queue_fixture(&state_dir);
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        let policy = QueueAdmissionPolicy::default();
        let reserve = effective_memory_reserve_bytes(policy.memory_min_free_bytes);
        let model_state = || model.record().unwrap().unwrap().state;

        // 160 GB short: unloading the model would not let the job start.
        TEST_HOST_MEMORY.with(|host| host.set(Some((512 * GIB, 180 * GIB + reserve - 160 * GB))));
        admit_pending_queue_jobs_conn(&conn, &state_dir, &message_queue_db, 0, policy, true)
            .unwrap();
        let row = get_queue_job_conn(&conn, &read.id).unwrap().unwrap();
        assert_eq!(row.holding_reason.as_deref(), Some("memory_pressure"));
        assert_eq!(model_state(), "ready");
        assert_eq!(
            model_reload_block_conn(&conn, policy).unwrap(),
            ModelReloadBlock::QueuedJob
        );

        // 100 GB short: the model's 150 GB covers it, so the model yields.
        TEST_HOST_MEMORY.with(|host| host.set(Some((512 * GIB, 180 * GIB + reserve - 100 * GB))));
        admit_pending_queue_jobs_conn(&conn, &state_dir, &message_queue_db, 0, policy, true)
            .unwrap();
        let deadline = Instant::now() + StdDuration::from_secs(5);
        while model_state() != "yielded" || model.yield_worker_busy_for_test() {
            assert!(Instant::now() < deadline, "model did not yield");
            std::thread::sleep(StdDuration::from_millis(20));
        }
        let record = model.record().unwrap().unwrap();
        assert_eq!(
            record.last_yield_reason.as_deref(),
            Some("queued job seed read")
        );

        // Ample memory and a long-satisfied reload hold: the waiting job still
        // keeps the model from reloading.
        TEST_HOST_MEMORY.with(|host| host.set(Some((1024 * GIB, 1000 * GIB))));
        model.set_reload_hold_for_test(3600);
        crate::local_model::retry_reload(&state_dir).unwrap();
        assert_eq!(model_state(), "yielded");
        // Once the job no longer waits, the same pass reloads it.
        conn.execute(
            "UPDATE queue_jobs SET state = 'cancelled', finished_at = ?2 WHERE id = ?1",
            params![read.id, now_rfc3339()],
        )
        .unwrap();
        model.set_reload_hold_for_test(3600);
        crate::local_model::retry_reload(&state_dir).unwrap();
        assert_eq!(model_state(), "ready");
        TEST_HOST_MEMORY.with(|host| host.set(None));
        release_queue_admission_retry(&state_dir);
        drop(conn);
        let _ = fs::remove_dir_all(state_dir);
    }

    fn pending_job(state_dir: &Path, job_type: &str, label: &str) -> QueueJobRecord {
        RetainedQueueStore::create_queue_job_in_state_dir(
            state_dir,
            CreateQueueJob {
                local_submitter: None,
                job_type: job_type.into(),
                label: label.into(),
                requester_session_id: Some("requester".into()),
                notify_session_id: "notify".into(),
                cwd: "/tmp".into(),
                argv: Some(vec!["sleep".into(), "30".into()]),
                script: None,
                env: BTreeMap::new(),
                timeout_seconds: 600,
                cpu_percent: None,
                gpu_percent: None,
                memory_bytes: None,
                rank_tickets: None,
            },
        )
        .unwrap()
    }

    #[test]
    fn a_raised_live_limit_starts_a_waiting_job_on_the_next_pass() {
        let state_dir = unique_temp_path("live-queue-limit");
        let message_queue_db = state_dir.join("messages.db");
        let jobs: Vec<_> = (0..3)
            .map(|index| pending_job(&state_dir, "background", &format!("job {index}")))
            .collect();
        let two = QueueAdmissionPolicy {
            max_running_jobs: 8,
            background_max_concurrent: 2,
            ..QueueAdmissionPolicy::default()
        };
        let running = || {
            jobs.iter()
                .filter_map(|job| {
                    RetainedQueueStore::get_queue_job_from_path(
                        &state_dir.join("queue_runner.db"),
                        &job.id,
                    )
                    .unwrap()
                })
                .filter(|job| job.state == "running")
                .collect::<Vec<_>>()
        };
        set_live_queue_admission_policy(&state_dir, two);
        RetainedQueueStore::admit_queue_jobs_in_state_dir_continuing_after_failed_start_with_policy(
            &state_dir,
            &message_queue_db,
            0,
            two,
        )
        .unwrap();
        assert_eq!(running().len(), 2);

        // The owner raises the limit. A pass whose caller captured the old
        // policy (a completion monitor, a retry) still admits under the new one.
        set_live_queue_admission_policy(
            &state_dir,
            QueueAdmissionPolicy {
                background_max_concurrent: 3,
                ..two
            },
        );
        RetainedQueueStore::admit_queue_jobs_in_state_dir_continuing_after_failed_start_with_policy(
            &state_dir,
            &message_queue_db,
            0,
            two,
        )
        .unwrap();
        let started = running();
        assert_eq!(started.len(), 3);

        // Lowering it again holds new starts but stops nothing.
        set_live_queue_admission_policy(
            &state_dir,
            QueueAdmissionPolicy {
                background_max_concurrent: 1,
                ..two
            },
        );
        RetainedQueueStore::admit_queue_jobs_in_state_dir_continuing_after_failed_start_with_policy(
            &state_dir,
            &message_queue_db,
            0,
            two,
        )
        .unwrap();
        assert_eq!(running().len(), 3);
        for job in started {
            if let Some(pgid) = job.process_group_id {
                terminate_process_group(pgid, true);
            }
        }
        let _ = fs::remove_dir_all(state_dir);
    }

    #[test]
    fn start_now_runs_a_queued_job_past_every_admission_rule() {
        const GIB: i64 = 1024 * 1024 * 1024;
        let state_dir = unique_temp_path("start-now-bypass");
        let message_queue_db = state_dir.join("messages.db");
        // A perf job running and every slot full would hold anything else.
        running_job_with_pgid(&state_dir, "perf", "measurement", 999_991);
        running_job_with_pgid(&state_dir, "tests", "suite", 999_992);
        let waiting = pending_job(&state_dir, "tests", "forced");
        let policy = QueueAdmissionPolicy {
            max_running_jobs: 2,
            tests_max_concurrent: 1,
            ..QueueAdmissionPolicy::default()
        };
        // And the host is below its memory reserve.
        TEST_HOST_MEMORY.with(|host| host.set(Some((256 * GIB, GIB))));
        let (started, by_this_call) = RetainedQueueStore::force_start_queue_job_in_state_dir(
            &state_dir,
            &message_queue_db,
            &waiting.id,
            0,
            policy,
        )
        .unwrap()
        .unwrap();
        assert!(by_this_call);
        TEST_HOST_MEMORY.with(|host| host.set(None));
        assert_eq!(started.state, "running");
        assert!(started.owner_forced_at.is_some());
        assert_eq!(started.holding_reason, None);

        // A job that is no longer pending is returned untouched.
        let (again, by_this_call) = RetainedQueueStore::force_start_queue_job_in_state_dir(
            &state_dir,
            &message_queue_db,
            &waiting.id,
            0,
            policy,
        )
        .unwrap()
        .unwrap();
        assert!(!by_this_call);
        assert_eq!(again.started_at, started.started_at);
        if let Some(pgid) = started.process_group_id {
            terminate_process_group(pgid, true);
        }
        let _ = fs::remove_dir_all(state_dir);
    }

    #[test]
    fn host_memory_guard_stops_owner_forced_runs_before_larger_jobs() {
        const GIB: i64 = 1024 * 1024 * 1024;
        let state_dir = unique_temp_path("host-memory-guard-forced-first");
        let large = running_job_with_pgid(&state_dir, "tests", "large", 401);
        let forced = running_job_with_pgid(&state_dir, "background", "forced", 402);
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        conn.execute(
            "UPDATE queue_jobs SET owner_forced_at = ?2 WHERE id = ?1",
            params![forced.id, now_rfc3339()],
        )
        .unwrap();
        let rss: HashMap<i64, i64> = [(401, 40 * GIB), (402, GIB)].into_iter().collect();
        let host = Some((256 * GIB, 0));
        assert_eq!(
            host_memory_guard_pass(&conn, host, 8 * GIB, &rss).unwrap(),
            Some((forced.id.clone(), 402))
        );
        assert_eq!(
            host_memory_guard_pass(&conn, host, 8 * GIB, &rss).unwrap(),
            Some((large.id.clone(), 401))
        );
        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn host_memory_guard_spares_steady_jobs_when_the_memory_is_held_outside_the_queue() {
        // 2026-12-08 21:40 PT: an app outside the queue took about 37 GiB and
        // left 44.7 GiB free against the 64 GiB warn reserve. The queue held
        // a 0.5 GiB background job and a 5.8 GiB service job, both steady;
        // stopping both could not restore the reserve (sm#2793).
        const GIB: i64 = 1024 * 1024 * 1024;
        const MIB: i64 = 1024 * 1024;
        let state_dir = unique_temp_path("host-memory-guard-outside");
        let background = running_job_with_pgid(&state_dir, "background", "fr-server", 101);
        let service = running_job_with_pgid(&state_dir, "service", "run-t1e", 102);
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        let rss: HashMap<i64, i64> = [(101, 520 * MIB), (102, 5_939 * MIB)].into_iter().collect();
        TEST_HOST_PRESSURE.with(|pressure| pressure.set(Some((2, 256 * GIB))));
        let outside = || {
            Some(OutsideProcess {
                pid: 4974,
                command: Some("python main.py --listen".into()),
                bytes: 37 * GIB,
            })
        };
        let pass = |available: i64, growth: &HashMap<i64, i64>| {
            host_memory_guard_pass_sampled(
                &conn,
                Some((256 * GIB, available)),
                8 * GIB,
                &rss,
                growth,
                outside,
            )
            .unwrap()
        };
        let steady = HashMap::from([(101, 0), (102, 20 * MIB)]);
        assert_eq!(pass(44 * GIB + 700 * MIB, &steady), None);
        assert_eq!(pass(22 * GIB + 300 * MIB, &steady), None);

        // A job that grows is a cause even when the rest is outside: the
        // growing service job goes before the steady background job.
        let service_grows = HashMap::from([(101, 0), (102, 2 * GIB)]);
        assert_eq!(
            pass(22 * GIB, &service_grows),
            Some((service.id.clone(), 102))
        );
        let detail = get_queue_job_conn(&conn, &service.id)
            .unwrap()
            .unwrap()
            .termination_detail
            .unwrap();
        assert_eq!(detail["queue_memory_bytes"], 6_459 * MIB);
        assert_eq!(detail["largest_outside_pid"], 4974);
        assert_eq!(detail["largest_outside_command"], "python main.py --listen");
        assert_eq!(detail["largest_outside_bytes"], 37 * GIB);
        let text = memory_guard_detail_text(&detail);
        assert!(
            text.contains(
                " queue_total=6.3GiB largest_outside_queue=pid 4974 (python main.py --listen, 37.0 GiB)"
            ),
            "{text}"
        );
        // The steady background job still stays.
        assert_eq!(pass(22 * GIB, &steady), None);
        assert_eq!(
            get_queue_job_conn(&conn, &background.id)
                .unwrap()
                .unwrap()
                .holding_reason,
            None
        );

        // At critical pressure every job may go, steady or not.
        TEST_HOST_PRESSURE.with(|pressure| pressure.set(Some((4, 256 * GIB))));
        let critical = pass(22 * GIB, &steady);
        TEST_HOST_PRESSURE.with(|pressure| pressure.set(None));
        assert_eq!(critical, Some((background.id.clone(), 101)));
        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn host_memory_guard_spares_a_steady_service_while_batch_jobs_can_cover_the_shortfall() {
        // The queue holds the memory, so steady jobs are causes, but a
        // steady service still waits for the batch jobs (sm#2793).
        const GIB: i64 = 1024 * 1024 * 1024;
        let state_dir = unique_temp_path("host-memory-guard-steady-service");
        let service = running_job_with_pgid(&state_dir, "service", "coordinator", 101);
        let batch = running_job_with_pgid(&state_dir, "background", "batch", 102);
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        let rss: HashMap<i64, i64> = [(101, 40 * GIB), (102, 20 * GIB)].into_iter().collect();
        let host = Some((256 * GIB, 4 * GIB));
        assert_eq!(
            host_memory_guard_pass(&conn, host, 8 * GIB, &rss).unwrap(),
            Some((batch.id.clone(), 102))
        );
        // With the batch job gone, the service alone covers the shortfall.
        assert_eq!(
            host_memory_guard_pass(&conn, host, 8 * GIB, &rss).unwrap(),
            Some((service.id.clone(), 101))
        );
        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn job_memory_history_reports_growth_within_the_window_only() {
        const GIB: i64 = 1024 * 1024 * 1024;
        let mut history = JobMemoryHistory::default();
        let start = Instant::now();
        let at = |seconds: u64| start + StdDuration::from_secs(seconds);
        assert_eq!(
            history.record(at(0), &HashMap::from([(1, 5 * GIB), (2, GIB)])),
            HashMap::from([(1, 0), (2, 0)])
        );
        assert_eq!(
            history.record(at(30), &HashMap::from([(1, 7 * GIB), (2, GIB)])),
            HashMap::from([(1, 2 * GIB), (2, 0)])
        );
        // The 5 GiB sample has aged out; the 7 GiB one is the lowest left.
        assert_eq!(
            history.record(at(61), &HashMap::from([(1, 7 * GIB)])),
            HashMap::from([(1, 0)])
        );
        // A job that ended is forgotten, so a reused group starts fresh.
        assert_eq!(
            history.record(at(62), &HashMap::from([(2, 9 * GIB)])),
            HashMap::from([(2, 0)])
        );
    }

    #[test]
    fn largest_process_outside_jobs_skips_every_job_tree() {
        // pid, ppid, pgid, resident KiB. 30 escaped job 10 with setsid.
        let listing = "1 0 1 100\n10 1 10 9000000\n11 10 10 100\n30 11 30 8000000\n40 1 40 5000000\n41 1 41 6000000\n";
        assert_eq!(
            largest_process_outside_jobs(listing, &[10], |_| None),
            Some((41, 6_000_000 * 1024))
        );
        // Footprint wins over resident size where the kernel reports it.
        assert_eq!(
            largest_process_outside_jobs(listing, &[10], |pid| (pid == 40)
                .then_some(37 * 1024 * 1024 * 1024)),
            Some((40, 37 * 1024 * 1024 * 1024))
        );
    }

    #[test]
    fn an_owner_forced_run_stopped_for_host_pressure_rejoins_the_queue_once() {
        const GIB: i64 = 1024 * 1024 * 1024;
        let state_dir = unique_temp_path("forced-requeue");
        let message_queue_db = state_dir.join("messages.db");
        let job = running_job_with_pgid(&state_dir, "tests", "forced suite", 501);
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        conn.execute(
            "UPDATE queue_jobs SET owner_forced_at = ?2, queued_at = ?3, max_wait_seconds = 300 WHERE id = ?1",
            params![job.id, now_rfc3339(), "2026-01-01T00:00:00Z"],
        )
        .unwrap();
        let runtime = get_queue_job_runtime_conn(&conn, &job.id).unwrap().unwrap();
        let exit_path = PathBuf::from(runtime.exit_code_path.clone().unwrap());
        fs::create_dir_all(exit_path.parent().unwrap()).unwrap();
        fs::write(&exit_path, "143").unwrap();
        let rss: HashMap<i64, i64> = [(501, 4 * GIB)].into_iter().collect();
        // 6 GiB free: stopping the 4 GiB job restores the 8 GiB reserve.
        let host = Some((256 * GIB, 6 * GIB));
        host_memory_guard_pass(&conn, host, 8 * GIB, &rss)
            .unwrap()
            .unwrap();
        finish_queue_job_in_state_dir_if_running(
            &state_dir,
            &message_queue_db,
            &job.id,
            "failed",
            Some(143),
            0,
            QueueAdmissionPolicy {
                max_running_jobs: 0,
                ..QueueAdmissionPolicy::default()
            },
        )
        .unwrap();

        let requeued = get_queue_job_runtime_conn(&conn, &job.id).unwrap().unwrap();
        assert_eq!(requeued.state, "pending");
        assert_eq!(requeued.owner_forced_at, None);
        assert_eq!(requeued.started_at, None);
        assert_eq!(requeued.pid, None);
        assert_eq!(requeued.termination_detail_json, None);
        // Same place in line, and the full wait again.
        assert_eq!(requeued.queued_at, "2026-01-01T00:00:00Z");
        let remaining = queue_job_wait_remaining_seconds(&requeued).unwrap();
        assert!((295..=300).contains(&remaining), "{remaining}");
        assert!(!exit_path.exists());
        let notices = RetainedQueueStore::new(message_queue_db.clone())
            .pending_messages_for_target_by_category("notify", "queue-completion", 10)
            .unwrap();
        assert_eq!(notices.len(), 1);
        assert!(
            notices[0]
                .text
                .contains("back in the queue at its original place"),
            "{}",
            notices[0].text
        );

        // From then on it is ordinary: the next host-pressure stop finishes it.
        conn.execute(
            "UPDATE queue_jobs SET state = 'running', holding_reason = NULL, started_at = ?2, pid = 501, process_group_id = 501 WHERE id = ?1",
            params![job.id, now_rfc3339()],
        )
        .unwrap();
        host_memory_guard_pass(&conn, host, 8 * GIB, &rss)
            .unwrap()
            .unwrap();
        finish_queue_job_in_state_dir_if_running(
            &state_dir,
            &message_queue_db,
            &job.id,
            "failed",
            Some(143),
            0,
            QueueAdmissionPolicy::default(),
        )
        .unwrap();
        let finished = get_queue_job_conn(&conn, &job.id).unwrap().unwrap();
        assert_eq!(finished.state, "memory_exceeded");
        drop(conn);
        let _ = fs::remove_dir_all(state_dir);
    }

    #[test]
    fn owner_forced_artifact_writer_is_not_requeued_after_host_pressure() {
        let state_dir = unique_temp_path("forced-artifact-stop");
        let job = running_job_with_pgid(&state_dir, "tests", "artifact writer", 501);
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        conn.execute(
            "UPDATE queue_jobs SET owner_forced_at=?2, termination_detail_json=?3 WHERE id=?1",
            params![
                job.id,
                now_rfc3339(),
                serde_json::json!({"cause":MEMORY_GUARD_HOST_PRESSURE}).to_string()
            ],
        )
        .unwrap();
        conn.execute("INSERT INTO queue_artifact_submissions(job_id, config_json, prepared_json) VALUES(?1, '{}', ?2)",
            params![job.id, r#"{"declarations":{"outputs":["out"]}}"#]).unwrap();
        assert!(!requeue_owner_forced_job_after_host_pressure_conn(&conn, &job.id, None).unwrap());
        assert_eq!(
            get_queue_job_runtime_conn(&conn, &job.id)
                .unwrap()
                .unwrap()
                .state,
            "running"
        );
        // Input-only jobs retain the existing automatic retry behavior.
        conn.execute(
            "UPDATE queue_artifact_submissions SET prepared_json=?1",
            [r#"{"declarations":{"outputs":[]}}"#],
        )
        .unwrap();
        assert!(requeue_owner_forced_job_after_host_pressure_conn(&conn, &job.id, None).unwrap());
        drop(conn);
        let _ = fs::remove_dir_all(state_dir);
    }

    #[test]
    fn an_owner_forced_run_stopped_for_its_own_budget_is_not_requeued() {
        let state_dir = unique_temp_path("forced-over-budget");
        let message_queue_db = state_dir.join("messages.db");
        let job = running_job_with_pgid(&state_dir, "tests", "forced suite", 601);
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        conn.execute(
            "UPDATE queue_jobs SET owner_forced_at = ?2 WHERE id = ?1",
            params![job.id, now_rfc3339()],
        )
        .unwrap();
        let trip = PerfMemoryGuardTrip {
            cause: MEMORY_GUARD_JOB_OVER_BUDGET,
            sampled_at: now_rfc3339(),
            process_group_rss_bytes: Some(2),
            memory_limit_bytes: Some(1),
            host_available_bytes: None,
            effective_reserve_bytes: None,
            failed_host_samples: 0,
            queue_memory_bytes: None,
            largest_outside: None,
        };
        mark_queue_job_memory_terminating_conn(&conn, &job.id, &trip).unwrap();
        finish_queue_job_in_state_dir_if_running(
            &state_dir,
            &message_queue_db,
            &job.id,
            "failed",
            None,
            0,
            QueueAdmissionPolicy::default(),
        )
        .unwrap();
        assert_eq!(
            get_queue_job_conn(&conn, &job.id).unwrap().unwrap().state,
            "memory_exceeded"
        );
        drop(conn);
        let _ = fs::remove_dir_all(state_dir);
    }

    #[test]
    fn perf_leaves_a_background_job_that_is_being_cancelled_cancelled() {
        let state_dir = unique_temp_path("cancelling-no-displace");
        let message_queue_db = state_dir.join("messages.db");
        let cancelling = running_job_with_pgid(&state_dir, "background", "pod wave", 999_992);
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        conn.execute(
            "UPDATE queue_jobs SET holding_reason = 'cancelling', stop_requested_at = ?2,
                 stop_signal = 'SIGTERM', stop_grace_seconds = 300 WHERE id = ?1",
            params![cancelling.id, now_rfc3339()],
        )
        .unwrap();
        create_test_job(&state_dir, "perf", "bench");
        let jobs = list_queue_job_runtime_records_conn(&conn).unwrap();
        assert!(queue_job_displacement_in_progress(&jobs));
        assert!(!displace_background_for_perf_conn(
            &conn,
            &jobs,
            &message_queue_db,
            0,
            QueueAdmissionPolicy::default(),
        )
        .unwrap());
        let row = get_queue_job_conn(&conn, &cancelling.id).unwrap().unwrap();
        assert_eq!(row.holding_reason.as_deref(), Some("cancelling"));
        drop(conn);
        let _ = fs::remove_dir_all(state_dir);
    }

    #[test]
    fn perf_never_displaces_an_owner_forced_background_run() {
        perf_never_displaces_an_owner_chosen_background_run(false);
    }

    #[test]
    fn perf_never_displaces_a_pinned_background_run() {
        perf_never_displaces_an_owner_chosen_background_run(true);
    }

    fn perf_never_displaces_an_owner_chosen_background_run(pin: bool) {
        let state_dir = unique_temp_path("forced-no-displace");
        let message_queue_db = state_dir.join("messages.db");
        let forced = running_job_with_pgid(&state_dir, "background", "forced", 999_993);
        if pin {
            set_queue_job_pinned_in_state_dir(&state_dir, &forced.id, true).unwrap();
        }
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        if !pin {
            conn.execute(
                "UPDATE queue_jobs SET owner_forced_at = ?2 WHERE id = ?1",
                params![forced.id, now_rfc3339()],
            )
            .unwrap();
        }
        RetainedQueueStore::create_queue_job_in_state_dir(
            &state_dir,
            CreateQueueJob {
                local_submitter: None,
                job_type: "perf".into(),
                label: "bench".into(),
                requester_session_id: Some("requester".into()),
                notify_session_id: "notify".into(),
                cwd: "/tmp".into(),
                argv: Some(vec!["true".into()]),
                script: None,
                env: BTreeMap::new(),
                timeout_seconds: 60,
                cpu_percent: Some(100),
                gpu_percent: Some(0),
                memory_bytes: Some(1024),
                rank_tickets: None,
            },
        )
        .unwrap();
        let jobs = list_queue_job_runtime_records_conn(&conn).unwrap();
        assert!(!displace_background_for_perf_conn(
            &conn,
            &jobs,
            &message_queue_db,
            0,
            QueueAdmissionPolicy::default(),
        )
        .unwrap());
        assert_eq!(
            get_queue_job_conn(&conn, &forced.id)
                .unwrap()
                .unwrap()
                .state,
            "running"
        );
        drop(conn);
        let _ = fs::remove_dir_all(state_dir);
    }

    #[test]
    fn start_check_names_what_start_now_would_override() {
        const GIB: i64 = 1024 * 1024 * 1024;
        let state_dir = unique_temp_path("start-check");
        running_job_with_pgid(&state_dir, "perf", "measurement", 999_994);
        let earlier = pending_job(&state_dir, "tests", "suite");
        let job = pending_job(&state_dir, "tests", "suite");
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        // One earlier run of the same label has started and been sampled.
        conn.execute(
            "UPDATE queue_jobs SET started_at = ?2 WHERE id = ?1",
            params![earlier.id, now_rfc3339()],
        )
        .unwrap();
        let policy = QueueAdmissionPolicy {
            max_running_jobs: 1,
            ..QueueAdmissionPolicy::default()
        };
        TEST_HOST_MEMORY.with(|host| host.set(Some((256 * GIB, 20 * GIB))));
        let mut asked = Vec::new();
        let check =
            RetainedQueueStore::start_check_in_state_dir(&state_dir, &job.id, policy, |ids| {
                asked = ids.to_vec();
                Some((30 * GIB, 1))
            })
            .unwrap()
            .unwrap();
        TEST_HOST_MEMORY.with(|host| host.set(None));
        assert_eq!(asked, vec![earlier.id.clone()]);
        assert_eq!(check.memory_estimate_bytes, Some(30 * GIB));
        assert_eq!(check.memory_estimate_source.as_deref(), Some("past_runs"));
        assert_eq!(check.past_runs, 1);
        assert_eq!(
            check.warnings,
            vec![
                "All 1 job slots are in use (1 running).".to_owned(),
                "A perf job is running (measurement). Starting now shares the machine with its measurement.".to_owned(),
                "Needs about 30.0 GiB (the most past runs used); 20.0 GiB is free and 8.0 GiB is kept in reserve.".to_owned(),
                "1 queued tests job is ahead of this one.".to_owned(),
            ]
        );
        // Only the memory warning makes Start now ask (sm#2383).
        assert_eq!(
            check.risk.as_deref(),
            Some("It needs about 30.0 GiB, and the Mac has 12.0 GiB free beyond its 8.0 GiB reserve.")
        );
        drop(conn);
        let _ = fs::remove_dir_all(state_dir);
    }

    #[test]
    fn start_now_asks_only_when_memory_is_at_risk() {
        const GIB: i64 = 1024 * 1024 * 1024;
        let reserve = 8 * GIB;
        // Fits beside the reserve, or nothing is known: no question.
        assert_eq!(
            queue_start_memory_risk(Some(40 * GIB), reserve, Some(30 * GIB)),
            None
        );
        assert_eq!(queue_start_memory_risk(None, reserve, Some(30 * GIB)), None);
        assert_eq!(queue_start_memory_risk(Some(40 * GIB), reserve, None), None);
        assert_eq!(
            queue_start_memory_risk(Some(20 * GIB), reserve, Some(30 * GIB)).as_deref(),
            Some("It needs about 30.0 GiB, and the Mac has 12.0 GiB free beyond its 8.0 GiB reserve.")
        );
        assert_eq!(
            queue_start_memory_risk(Some(4 * GIB), reserve, None).as_deref(),
            Some("The Mac is already low on memory: 4.0 GiB free, below the 8.0 GiB it keeps in reserve.")
        );
    }

    #[test]
    fn stopping_a_job_also_stops_children_that_left_its_process_group() {
        use std::os::unix::process::CommandExt;
        let dir = unique_temp_path("escaped-child");
        fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("pid");
        let script = format!(
            "python3 -c 'import os,time; os.setsid(); open(\"{}\",\"w\").write(str(os.getpid())); time.sleep(300)' & wait",
            pid_file.display()
        );
        let mut job = Command::new("/bin/sh")
            .args(["-c", &script])
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = i64::from(job.id());
        let deadline = Instant::now() + StdDuration::from_secs(10);
        let escaped = loop {
            if let Some(pid) = fs::read_to_string(&pid_file)
                .ok()
                .and_then(|text| text.parse::<i64>().ok())
            {
                break pid;
            }
            assert!(Instant::now() < deadline, "child never detached");
            thread::sleep(StdDuration::from_millis(50));
        };
        assert_eq!(escaped_job_processes(pgid), [escaped]);
        terminate_process_group_with_grace(pgid, 2);
        let _ = job.wait();
        assert!(!process_exists(escaped), "setsid child survived the stop");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn job_memory_counts_footprints_of_the_group_and_its_setsid_descendants() {
        // pgid 10: 10 and 11, plus 12, which left with setsid, and its child 13.
        // 20 is another job; 30 is not a job.
        let listing = " 10 1 10 100\n 11 10 10 50\n 12 11 12 4\n 13 12 12 2\n 20 1 20 7\n 30 1 30 9\nbad line\n";
        // An MLX process: 1 GiB footprint behind 4 KiB of RSS. 13 has exited.
        let footprint = |pid: i32| match pid {
            12 => Some(1 << 30),
            13 => None,
            pid => Some(i64::from(pid)),
        };
        let totals = job_memory_by_process_group(listing, &[10, 20, 40], footprint);
        assert_eq!(totals.get(&10), Some(&(10 + 11 + (1 << 30) + 2 * 1024)));
        assert_eq!(totals.get(&20), Some(&20));
        assert_eq!(totals.len(), 2);
    }

    #[test]
    fn a_job_running_since_before_the_boot_finishes_as_host_restart_even_if_its_pid_lives() {
        let state_dir = unique_temp_path("host-restart-recovery");
        let message_queue_db = state_dir.join("messages.db");
        let (conn, job) = running_perf_job_for_memory_guard(&state_dir);
        // After a reboot the old pid can belong to an unrelated live process,
        // here this test's own; a cancel in progress must not signal it.
        let pid = i64::from(std::process::id());
        conn.execute(
            "UPDATE queue_jobs SET pid = ?2, process_group_id = ?2, holding_reason = 'cancelling' WHERE id = ?1",
            params![job.id, pid],
        )
        .unwrap();
        let runtime = get_queue_job_runtime_conn(&conn, &job.id).unwrap().unwrap();
        let boot = OffsetDateTime::now_utc() + time::Duration::minutes(1);
        assert_eq!(
            recover_running_queue_job_conn(
                &conn,
                &state_dir,
                &message_queue_db,
                &runtime,
                0,
                QueueAdmissionPolicy::default(),
                Some(boot),
            )
            .unwrap(),
            RecoveredQueueJobAction::Finished("host_restart")
        );
        let finished = get_queue_job_conn(&conn, &job.id).unwrap().unwrap();
        assert_eq!(finished.state, "host_restart");
        assert_eq!(
            queue_job_termination_reason(&finished.state, None).as_deref(),
            Some("host_restart")
        );
        let notifications = RetainedQueueStore::new(message_queue_db)
            .pending_messages_for_target_by_category("notify", "queue-completion", 10)
            .unwrap();
        assert_eq!(notifications.len(), 1);
        let text = &notifications[0].text;
        assert!(
            text.contains("completed: host_restart termination=host_restart"),
            "{text}"
        );
        assert!(text.contains("The Mac restarted"), "{text}");
        assert!(text.contains("sm does not resubmit it"), "{text}");
        drop(conn);
        let _ = fs::remove_dir_all(state_dir);
    }

    #[test]
    fn process_limit_termination_is_persisted_before_kill_and_named_in_the_completion() {
        let state_dir = unique_temp_path("process-guard-trip");
        let message_queue_db = state_dir.join("messages.db");
        let (conn, job) = running_perf_job_for_memory_guard(&state_dir);
        record_queue_job_peak_processes_conn(&conn, &job.id, 40).unwrap();
        let trip = ProcessGuardTrip {
            sampled_at: "2026-09-25T04:33:00Z".into(),
            process_count: 2049,
            process_limit: 2048,
        };
        mark_queue_job_process_limit_terminating_conn(&conn, &job.id, &trip).unwrap();

        // The evidence and the peak are durable while the job is still being stopped.
        let stopping = get_queue_job_conn(&conn, &job.id).unwrap().unwrap();
        assert_eq!(stopping.state, "running");
        assert_eq!(
            stopping.holding_reason.as_deref(),
            Some("process_limit_terminating")
        );
        assert_eq!(stopping.termination_detail, Some(trip.to_json()));
        assert_eq!(stopping.peak_process_count, Some(2049));

        // A restart mid-termination still finishes the job as process_limit_exceeded.
        let runtime = get_queue_job_runtime_conn(&conn, &job.id).unwrap().unwrap();
        assert_eq!(
            recover_running_queue_job_conn(
                &conn,
                &state_dir,
                &message_queue_db,
                &runtime,
                0,
                QueueAdmissionPolicy::default(),
                None,
            )
            .unwrap(),
            RecoveredQueueJobAction::Finished("process_limit_exceeded")
        );
        let finished = get_queue_job_conn(&conn, &job.id).unwrap().unwrap();
        assert_eq!(finished.state, "process_limit_exceeded");
        assert_eq!(finished.termination_detail, Some(trip.to_json()));
        assert_eq!(
            queue_job_termination_reason(&finished.state, finished.termination_detail.as_ref())
                .as_deref(),
            Some("process_limit")
        );
        let notifications = RetainedQueueStore::new(message_queue_db)
            .pending_messages_for_target_by_category("notify", "queue-completion", 10)
            .unwrap();
        assert_eq!(notifications.len(), 1);
        let text = &notifications[0].text;
        assert!(text.contains("completed: process_limit_exceeded termination=process_limit process_guard: processes=2049 limit=2048 sampled_at=2026-09-25T04:33:00Z exit=unknown"), "{text}");
        assert!(text.contains(" peak_processes=2049 "), "{text}");
        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn peak_process_count_only_grows() {
        let state_dir = unique_temp_path("process-peak-monotonic");
        let (conn, job) = running_perf_job_for_memory_guard(&state_dir);
        record_queue_job_peak_processes_conn(&conn, &job.id, 12).unwrap();
        record_queue_job_peak_processes_conn(&conn, &job.id, 5).unwrap();
        let record = get_queue_job_conn(&conn, &job.id).unwrap().unwrap();
        assert_eq!(record.peak_process_count, Some(12));
        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn process_guard_tracks_the_peak_and_trips_only_above_its_cap() {
        let mut guard = ProcessGuard::new(Some(3));
        assert_eq!(guard.observe(2), None);
        assert_eq!(guard.observe(3), None);
        let trip = guard.observe(4).unwrap();
        assert_eq!((trip.process_count, trip.process_limit), (4, 3));
        guard.observe(1);
        assert_eq!(guard.peak(), Some(4));

        // No cap, or a disabled cap, only measures.
        for limit in [None, Some(0)] {
            let mut guard = ProcessGuard::new(limit);
            assert_eq!(guard.observe(10_000), None);
            assert_eq!(guard.peak(), Some(10_000));
        }
    }

    #[test]
    fn process_guard_writes_a_grown_peak_at_most_once_per_interval() {
        let mut guard = ProcessGuard::new(None);
        let mut writes = Vec::new();
        let mut persist = |guard: &mut ProcessGuard| {
            guard.persist_peak(|peak| {
                writes.push(peak);
                Ok(())
            })
        };
        persist(&mut guard);
        guard.observe(5);
        persist(&mut guard);
        guard.observe(7);
        persist(&mut guard);
        guard.next_write = Instant::now();
        persist(&mut guard);
        guard.next_write = Instant::now();
        persist(&mut guard);
        // Nothing before the first sample, 7 held back inside the interval,
        // and an unchanged peak never rewritten.
        assert_eq!(writes, [5, 7]);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn process_group_count_includes_every_member_without_spawning() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "sleep 30 & sleep 30 & wait"])
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = i64::from(child.id());
        let deadline = Instant::now() + StdDuration::from_secs(5);
        let mut count = process_group_process_count(pgid);
        while count != Some(3) && Instant::now() < deadline {
            thread::sleep(StdDuration::from_millis(20));
            count = process_group_process_count(pgid);
        }
        terminate_process_group(pgid, true);
        let _ = child.wait();
        assert_eq!(count, Some(3), "sh and its two sleeps");
        // The sleeps are zombies until init reaps them, and zombies still hold slots.
        let deadline = Instant::now() + StdDuration::from_secs(5);
        while process_group_process_count(pgid) != Some(0) && Instant::now() < deadline {
            thread::sleep(StdDuration::from_millis(20));
        }
        assert_eq!(process_group_process_count(pgid), Some(0));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn process_ceiling_leaves_the_reserve_below_the_user_ceiling() {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NPROC, &mut limit) },
            0
        );
        let user_ceiling = limit.rlim_cur.min(macos_max_processes_per_uid().unwrap());
        assert_eq!(queue_job_process_ceiling(1024), Some(user_ceiling - 1024));
        assert_eq!(queue_job_process_ceiling(0), None, "0 disables the reserve");
        assert_eq!(queue_job_process_ceiling(-1), None);
        let whole = i64::try_from(user_ceiling).unwrap();
        assert_eq!(
            queue_job_process_ceiling(whole),
            None,
            "no slots left to run in"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn queue_job_does_not_inherit_handed_over_listeners() {
        use std::os::{
            fd::AsRawFd,
            unix::net::{UnixListener, UnixStream},
        };

        let state_dir = unique_temp_path("handover-inheritance");
        let job = create_test_job(&state_dir, "tests", "handover-inheritance");
        let conn = Connection::open(state_dir.join("queue_runner.db")).unwrap();
        let job = get_queue_job_runtime_conn(&conn, &job.id).unwrap().unwrap();
        let http = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let lan = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        // macOS Unix socket paths have a small length limit.
        let socket_dir = std::env::temp_dir().join(format!("sm-1913-{}", &job.id[..8]));
        fs::create_dir_all(&socket_dir).unwrap();
        let authority_path = socket_dir.join("authority.sock");
        let handover_path = socket_dir.join("handover.sock");
        let authority = UnixListener::bind(&authority_path).unwrap();
        let handover = UnixListener::bind(&handover_path).unwrap();
        let (old, new) = UnixStream::pair().unwrap();
        let listeners = [
            http.as_raw_fd(),
            authority.as_raw_fd(),
            handover.as_raw_fd(),
            lan.as_raw_fd(),
        ];
        let markers = [
            format!("127.0.0.1:{}", http.local_addr().unwrap().port()),
            format!("127.0.0.1:{}", lan.local_addr().unwrap().port()),
            authority_path.display().to_string(),
            handover_path.display().to_string(),
        ];
        // lsof enumerates the host process list even with -p. The strict-wall
        // harness supplies a native observer restricted to self and parent.
        let inspect = std::env::var("SM_TEST_FD_PROBE")
            .map(|path| shell_quote(&path))
            .unwrap_or_else(|_| "/usr/sbin/lsof -nP -a -p $$,$PPID -Fn".into());
        for has_lan in [false, true] {
            crate::handover::send_listeners(&old, &listeners[..3 + usize::from(has_lan)], has_lan)
                .unwrap();
            let (received, received_lan) = crate::handover::receive_listeners(&new).unwrap();
            assert_eq!(received_lan, has_lan);
            write_queue_job_wrapper(
                Path::new(job.wrapper_path.as_ref().unwrap()),
                "/tmp",
                Some(&[
                    "/bin/zsh".into(),
                    "-c".into(),
                    // Inspect both the queue wrapper and its descendant command.
                    format!("{inspect} || exit 1; print stdout-ok; print -u2 stderr-ok"),
                ]),
                None,
                &BTreeMap::new(),
                Path::new(job.exit_code_path.as_ref().unwrap()),
            )
            .unwrap();
            let status = spawn_queue_job_process(&job, None, Path::new("/"))
                .unwrap()
                .wait()
                .unwrap();
            let log = fs::read_to_string(job.log_path.as_ref().unwrap()).unwrap();
            assert!(status.success(), "{log}");
            assert!(log.contains("n/dev/null"), "stdin missing: {log}");
            assert!(
                log.contains("stdout-ok") && log.contains("stderr-ok"),
                "{log}"
            );
            for marker in &markers {
                assert!(!log.contains(marker), "inherited {marker}: {log}");
            }
            // Keep the received listeners open until after the child exits.
            drop(received);
        }
        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
        fs::remove_dir_all(socket_dir).unwrap();
    }

    #[test]
    fn queue_jobs_start_at_expected_nice_and_children_inherit() {
        let dir = unique_temp_path("queue-nice");
        for (kind, expected) in [
            ("tests", "10"),
            ("background", "10"),
            ("service", "10"),
            ("review", "10"),
            (
                "perf",
                &unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) }.to_string(),
            ),
        ] {
            let record = create_test_job(&dir, kind, kind);
            let conn = open_queue_jobs_connection(&dir.join("queue_runner.db")).unwrap();
            let job = get_queue_job_runtime_conn(&conn, &record.id)
                .unwrap()
                .unwrap();
            write_queue_job_wrapper(
                Path::new(job.wrapper_path.as_ref().unwrap()),
                "/tmp",
                Some(&[
                    "/bin/zsh".into(),
                    "-c".into(),
                    "/bin/ps -o nice= -p $$; /bin/zsh -c '/bin/ps -o nice= -p $$'".into(),
                ]),
                None,
                &BTreeMap::new(),
                Path::new(job.exit_code_path.as_ref().unwrap()),
            )
            .unwrap();
            assert!(spawn_queue_job_process(&job, None, &dir)
                .unwrap()
                .wait()
                .unwrap()
                .success());
            let log = fs::read_to_string(job.log_path.unwrap()).unwrap();
            assert_eq!(
                log.split_whitespace().collect::<Vec<_>>(),
                [expected, expected],
                "{kind}: {log}"
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn queue_runtime_decisions_ignore_large_terminal_history() {
        let dir = unique_temp_path("queue-recent-history");
        let pending = create_test_job(&dir, "tests", "pending");
        let running = create_test_job(&dir, "service", "running");
        let finished = create_test_job(&dir, "perf", "recent perf");
        let conn = open_queue_jobs_connection(&dir.join("queue_runner.db")).unwrap();
        conn.execute(
            "UPDATE queue_jobs SET state='running', pid=4242, process_group_id=4242 WHERE id=?1",
            [&running.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE queue_jobs SET state='succeeded', finished_at=?2 WHERE id=?1",
            params![finished.id, now_rfc3339()],
        )
        .unwrap();
        let policy = QueueAdmissionPolicy {
            service_max_concurrent: 1,
            max_running_jobs: 3,
            tests_max_concurrent: 0,
            ..QueueAdmissionPolicy::default()
        };
        let before =
            list_queue_job_runtime_records_recent_conn(&conn, &runtime_finished_since(policy))
                .unwrap();
        seed_terminal_job_history(&conn, &pending.id, 5000);
        let after =
            list_queue_job_runtime_records_recent_conn(&conn, &runtime_finished_since(policy))
                .unwrap();
        assert_eq!(
            before.iter().map(|j| &j.id).collect::<Vec<_>>(),
            after.iter().map(|j| &j.id).collect::<Vec<_>>()
        );
        assert_eq!(after.len(), 3);
        // Load guard and model-card/retry decisions retain the recent cooldown.
        assert!(with_model_load_admission(&dir, policy, || Ok(())).is_err());
        assert_eq!(
            model_reload_block(&dir, policy).unwrap(),
            ModelReloadBlock::Cooldown
        );
        // Admission ranks and capacity checks retain the same live jobs.
        let ranked =
            ranked_queue_job_runtime_records_conn(&conn, &BTreeMap::new(), policy).unwrap();
        assert_eq!(running_queue_job_count(&ranked, Some("service")), 1);
        let refusal = QueueAdmissionPolicy {
            service_max_concurrent: 0,
            ..policy
        };
        assert!(queue_admission_policy_refusal(&dir, refusal)
            .unwrap()
            .is_some());
        assert_eq!(running_job_process_groups(&conn).unwrap(), [4242]);
        let rss = HashMap::from([(4242, HOST_MEMORY_GUARD_MIN_VICTIM_RSS * 2)]);
        let victim = host_memory_guard_pass(
            &conn,
            Some((
                32 * 1024 * 1024 * 1024,
                effective_memory_reserve_bytes(1024 * 1024 * 1024) - 1,
            )),
            1024 * 1024 * 1024,
            &rss,
        )
        .unwrap()
        .unwrap();
        assert_eq!(victim, (running.id.clone(), 4242));
        // Deadline and Start now inputs contain the original pending job only.
        let deadlines = after
            .iter()
            .filter(|j| j.state == "pending")
            .map(|j| artifact_aware_wait_remaining(&conn, j).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(deadlines.len(), 1);
        let messages = dir.join("messages.db");
        let summary =
            admit_pending_queue_jobs_conn(&conn, &dir, &messages, 0, policy, true).unwrap();
        assert_eq!(summary.started, 0);
        assert!(summary.retry_after_seconds.is_some());
        assert!(queue_admission_retries().lock().unwrap().contains_key(&dir));
        release_queue_admission_retry(&dir);
        assert!(
            RetainedQueueStore::start_check_in_state_dir(&dir, &pending.id, policy, |_| None)
                .unwrap()
                .is_some()
        );
        // An ancient last perf still yields to waiting tests between perf runs.
        conn.execute(
            "UPDATE queue_jobs SET finished_at='2021-01-01T00:00:00Z' WHERE id=?1",
            [&finished.id],
        )
        .unwrap();
        let ranked =
            ranked_queue_job_runtime_records_conn(&conn, &BTreeMap::new(), policy).unwrap();
        assert_eq!(ranked.len(), 3);
        assert!(perf_blocked_by_tests_after_perf(&ranked));
        drop(conn);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn review_registration_indexes_are_installed_idempotently() {
        let conn = Connection::open_in_memory().unwrap();
        init_codex_review_requests_schema(&conn).unwrap();
        init_codex_review_requests_schema(&conn).unwrap();
        for index in [
            "idx_codex_review_active",
            "idx_codex_review_pr",
            "idx_codex_review_notify_active",
        ] {
            assert!(conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name=?1)",
                    [index],
                    |r| r.get::<_, bool>(0)
                )
                .unwrap());
        }
    }

    #[test]
    fn queue_history_limit_is_newest_and_label_lookup_is_indexed() {
        let dir = unique_temp_path("queue-history-limit");
        let job = create_test_job(&dir, "tests", "newest");
        let conn = open_queue_jobs_connection(&dir.join("queue_runner.db")).unwrap();
        seed_terminal_job_history(&conn, &job.id, 16000);
        let filters = QueueJobFilters {
            include_terminal: true,
            limit: Some(200),
            ..Default::default()
        };
        let start = Instant::now();
        let jobs = list_queue_jobs_conn(&conn, filters.clone()).unwrap();
        assert_eq!(jobs.len(), 200);
        assert_eq!(jobs[0].id, job.id);
        assert_eq!(count_queue_jobs_conn(&conn, &filters).unwrap(), 16001);
        assert!(start.elapsed() < StdDuration::from_secs(2));
        assert_eq!(
            list_queue_jobs_conn(
                &conn,
                QueueJobFilters {
                    include_terminal: true,
                    limit: Some(0),
                    ..Default::default()
                }
            )
            .unwrap()
            .len(),
            16001
        );
        let plan: String = conn
            .query_row(
                "EXPLAIN QUERY PLAN SELECT id FROM queue_jobs WHERE label=?1",
                ["newest"],
                |r| r.get(3),
            )
            .unwrap();
        assert!(plan.contains("idx_queue_jobs_label"), "{plan}");
        assert_eq!(
            RetainedQueueStore::resolve_queue_job_from_path(&dir.join("queue_runner.db"), "newest")
                .unwrap()
                .unwrap()
                .id,
            job.id
        );
        drop(conn);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn queue_job_starts_under_the_process_ceiling() {
        let job_dir = unique_temp_path("process-ceiling-spawn");
        fs::create_dir_all(&job_dir).unwrap();
        let wrapper_path = job_dir.join("run.zsh");
        let exit_code_path = job_dir.join("exit.code");
        let log_path = job_dir.join("job.log");
        write_queue_job_wrapper(
            &wrapper_path,
            "/tmp",
            Some(&[
                "/bin/zsh".to_owned(),
                "-c".to_owned(),
                "ulimit -u; ulimit -H -u".to_owned(),
            ]),
            None,
            &BTreeMap::new(),
            &exit_code_path,
        )
        .unwrap();
        let job = QueueJobRuntimeRecord {
            near_idle_since: None,
            stop_grace_seconds: None,
            stop_requested_at: None,
            stop_signal: None,
            stop_escaped_pids: Vec::new(),
            local_agent_id: None,
            local_binding_json: None,
            owner: None,
            label: "ceiling".into(),
            id: "job-process-ceiling".to_owned(),
            job_type: "tests".to_owned(),
            state: "pending".to_owned(),
            notify_session_id: None,
            queued_at: now_rfc3339(),
            started_at: None,
            finished_at: None,
            holding_reason: None,
            wrapper_path: Some(wrapper_path.display().to_string()),
            log_path: Some(log_path.display().to_string()),
            exit_code_path: Some(exit_code_path.display().to_string()),
            timeout_seconds: 60,
            max_wait_seconds: DEFAULT_QUEUE_MAX_WAIT_SECONDS,
            cpu_percent: None,
            gpu_percent: None,
            memory_bytes: None,
            pid: None,
            process_group_id: None,
            exit_code: None,
            completion_notified_at: None,
            termination_detail_json: None,
            revived_at: None,
            process_limit: None,
            peak_process_count: None,
            owner_forced_at: None,
            lane_rank: i64::MAX,
            argv_json: None,
            rank_tickets: None,
        };
        // The limit counts every process the user runs, so it must sit above
        // the current total or the job could not fork at all.
        let Some(ceiling) = queue_job_process_ceiling(7) else {
            return;
        };
        let status = spawn_queue_job_process(&job, Some(ceiling), Path::new("/"))
            .unwrap()
            .wait()
            .unwrap();
        assert!(
            status.success(),
            "{}",
            fs::read_to_string(&log_path).unwrap()
        );
        // Soft and hard limits both, so the job cannot raise itself back.
        assert_eq!(
            fs::read_to_string(&log_path).unwrap(),
            format!("{ceiling}\n{ceiling}\n")
        );
        fs::remove_dir_all(job_dir).unwrap();
    }

    #[test]
    fn cancel_in_progress_keeps_precedence_over_memory_guard() {
        let state_dir = unique_temp_path("memory-guard-cancel");
        let message_queue_db = state_dir.join("messages.db");
        let (conn, job) = running_perf_job_for_memory_guard(&state_dir);
        mark_queue_job_cancelling_conn(&conn, &job.id).unwrap();
        let mut failed = 0;
        let trip = perf_memory_sample_trip(1, Some(2), None, 0, &mut failed).unwrap();
        mark_queue_job_memory_terminating_conn(&conn, &job.id, &trip).unwrap();
        let current = get_queue_job_conn(&conn, &job.id).unwrap().unwrap();
        assert_eq!(current.holding_reason.as_deref(), Some("cancelling"));
        assert_eq!(current.termination_detail, None);

        let runtime = get_queue_job_runtime_conn(&conn, &job.id).unwrap().unwrap();
        recover_running_queue_job_conn(
            &conn,
            &state_dir,
            &message_queue_db,
            &runtime,
            0,
            QueueAdmissionPolicy::default(),
            None,
        )
        .unwrap();
        let finished = get_queue_job_conn(&conn, &job.id).unwrap().unwrap();
        assert_eq!(finished.state, "cancelled");
        assert_eq!(finished.termination_detail, None);
        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn recovered_perf_job_without_budget_reports_missing_budget_not_overrun() {
        let state_dir = unique_temp_path("memory-guard-budget-missing");
        let message_queue_db = state_dir.join("messages.db");
        let (conn, job) = running_perf_job_for_memory_guard(&state_dir);
        conn.execute(
            "UPDATE queue_jobs SET memory_bytes = NULL WHERE id = ?1",
            params![job.id],
        )
        .unwrap();
        let runtime = get_queue_job_runtime_conn(&conn, &job.id).unwrap().unwrap();
        assert_eq!(
            recover_running_queue_job_conn(
                &conn,
                &state_dir,
                &message_queue_db,
                &runtime,
                0,
                QueueAdmissionPolicy::default(),
                None,
            )
            .unwrap(),
            RecoveredQueueJobAction::Finished("memory_exceeded")
        );
        let finished = get_queue_job_conn(&conn, &job.id).unwrap().unwrap();
        assert_eq!(
            queue_job_termination_reason(&finished.state, finished.termination_detail.as_ref())
                .as_deref(),
            Some("memory_budget_missing")
        );
        let notifications = RetainedQueueStore::new(message_queue_db)
            .pending_messages_for_target_by_category("notify", "queue-completion", 10)
            .unwrap();
        assert!(notifications[0]
            .text
            .contains("termination=memory_budget_missing memory_guard: rss=unknown limit=unknown"));
        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn memory_exceeded_row_without_evidence_does_not_claim_a_budget_overrun() {
        assert_eq!(
            queue_job_termination_reason("memory_exceeded", None).as_deref(),
            Some("memory_guard")
        );
        assert_eq!(
            queue_job_termination_reason("timed_out", None).as_deref(),
            Some("timeout")
        );
        assert_eq!(queue_job_termination_reason("failed", None), None);
    }

    #[test]
    fn queue_hold_context_names_other_jobs_and_explains_global_and_type_gates() {
        let record = |id: &str, kind: &str, state: &str, reason: Option<&str>| QueueJobRecord {
            near_idle_since: None,
            stop_grace_seconds: None,
            stop_requested_at: None,
            stop_signal: None,
            local_agent_id: None,
            quiet_alerted_at: None,
            id: id.into(),
            label: format!("friendly-{id}"),
            job_type: kind.into(),
            state: state.into(),
            holding_reason: reason.map(str::to_owned),
            requester_session_id: Some("owner".into()),
            notify_session_id: Some("owner".into()),
            cwd: "/tmp".into(),
            argv: None,
            script_path: None,
            timeout_seconds: 60,
            max_wait_seconds: DEFAULT_QUEUE_MAX_WAIT_SECONDS,
            cpu_percent: None,
            gpu_percent: None,
            memory_bytes: None,
            queued_at: "2026-09-11T05:00:00Z".into(),
            started_at: None,
            finished_at: None,
            pid: None,
            process_group_id: None,
            exit_code: None,
            log_path: None,
            termination_detail: None,
            process_limit: None,
            peak_process_count: None,
            owner_forced_at: None,
            rank_tickets: None,
        };
        let pending = record("new-tests", "tests", "pending", Some("awaiting_tests"));
        let running = record("running-tests", "tests", "running", None);
        let perf = record("perf", "perf", "pending", Some("awaiting_tests"));
        let jobs = vec![pending.clone(), running.clone(), perf];
        let policy = QueueAdmissionPolicy::default();
        let context = queue_hold_explanation(&pending, &jobs, policy).unwrap();
        let detail = context["detail"].as_str().unwrap();
        assert!(detail.contains("friendly-running-tests (running-tests)"));
        assert!(detail.contains("friendly-perf (perf)"));
        assert!(detail.contains("newly submitted test and background jobs"));
        assert_eq!(context["blocking_jobs"][0]["id"], "running-tests");
        assert!(!detail.contains("friendly-new-tests"));
        assert!(queue_hold_explanation(&running, &jobs, policy).is_none());
        let mut active_perf = record("active-perf", "perf", "running", None);
        active_perf.started_at = Some(now_rfc3339());
        active_perf.timeout_seconds = 600;
        let waiting = record("waiting", "tests", "pending", Some("perf_running"));
        let estimate = queue_hold_explanation(&waiting, &[waiting.clone(), active_perf], policy)
            .unwrap()["estimated_wait_seconds"]
            .as_i64()
            .unwrap();
        assert!((629..=630).contains(&estimate));
        let stale =
            queue_hold_explanation(&pending, std::slice::from_ref(&pending), policy).unwrap();
        assert!(stale["detail"]
            .as_str()
            .unwrap()
            .contains("no blocking test job"));
        let mut limited = pending.clone();
        limited.holding_reason = Some("concurrency_cap".into());
        let typed = queue_hold_explanation(&limited, &jobs, policy).unwrap();
        assert!(typed["detail"].as_str().unwrap().contains("tests limit"));
        assert!(typed["detail"]
            .as_str()
            .unwrap()
            .contains("No queued tests jobs are ahead of this one."));
        // A running shell job takes no slot: it neither fills the global
        // limit nor shows as a blocker.
        let shell_job = record("shell", shell::SHELL_JOB_TYPE, "running", None);
        let tight = QueueAdmissionPolicy {
            max_running_jobs: 2,
            ..policy
        };
        let with_shell = [jobs.clone(), vec![shell_job]].concat();
        let detail = queue_hold_explanation(&limited, &with_shell, tight).unwrap()["detail"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(detail.contains("tests limit"), "{detail}");
        assert!(!detail.contains("friendly-shell"), "{detail}");
        let earlier = record("earlier-tests", "tests", "pending", Some("concurrency_cap"));
        let in_line = queue_hold_explanation(
            &limited,
            &[earlier, limited.clone(), running.clone()],
            policy,
        )
        .unwrap();
        assert!(in_line["estimated_wait_seconds"].is_null());
        assert!(in_line["detail"].as_str().unwrap().contains(
            "Queued tests jobs ahead of this one (1): friendly-earlier-tests (earlier-tests)."
        ));
        let global = queue_hold_explanation(
            &limited,
            &jobs,
            QueueAdmissionPolicy {
                max_running_jobs: 1,
                ..policy
            },
        )
        .unwrap();
        assert!(global["detail"].as_str().unwrap().contains("global limit"));
        limited.holding_reason = Some("perf_cooldown".into());
        assert!(
            queue_hold_explanation(&limited, &[], policy).unwrap()["detail"]
                .as_str()
                .unwrap()
                .contains("30-second")
        );
    }

    #[test]
    fn queue_labels_resolve_uniquely_and_readable_logs_share_output() {
        let root = unique_temp_path("queue-friendly-labels");
        let request = CreateQueueJob {
            local_submitter: None,
            job_type: "tests".into(),
            label: "1374-demo-api-8974".into(),
            requester_session_id: Some("a".into()),
            notify_session_id: "a".into(),
            cwd: "/tmp".into(),
            argv: Some(vec!["true".into()]),
            script: None,
            env: BTreeMap::new(),
            timeout_seconds: 60,
            cpu_percent: None,
            gpu_percent: None,
            memory_bytes: None,
            rank_tickets: None,
        };
        let first =
            RetainedQueueStore::create_queue_job_in_state_dir(&root, request.clone()).unwrap();
        let db = root.join("queue_runner.db");
        assert_eq!(
            RetainedQueueStore::resolve_queue_job_from_path(&db, &request.label)
                .unwrap()
                .unwrap()
                .id,
            first.id
        );
        let alias = root
            .join("logs")
            .join(queue_log_filename(&request.label, &first.id));
        fs::write(first.log_path.as_ref().unwrap(), "live output").unwrap();
        assert_eq!(fs::read_to_string(alias).unwrap(), "live output");
        let second = RetainedQueueStore::create_queue_job_in_state_dir(&root, request).unwrap();
        let error = RetainedQueueStore::resolve_queue_job_from_path(&db, &first.label)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("ambiguous") && error.contains(&first.id) && error.contains(&second.id)
        );
        assert_eq!(
            RetainedQueueStore::resolve_queue_job_from_path(&db, &first.id)
                .unwrap()
                .unwrap()
                .id,
            first.id
        );
        assert!(!queue_log_filename("../../bad/name", "job_1").contains('/'));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn liveness_probe_treats_only_no_such_process_as_exit() {
        assert!(signal_probe_finds_target(Ok(())));
        assert!(!signal_probe_finds_target(Err(Errno::ESRCH)));
        // macOS answers killpg(2) on a zombie-only group with EPERM.
        assert!(!signal_probe_finds_target(Err(Errno::EPERM)));
        // A failed sample is not evidence of exit (#1506).
        assert!(signal_probe_finds_target(Err(Errno::EAGAIN)));
        assert!(signal_probe_finds_target(Err(Errno::EINVAL)));

        let own_pid = i64::from(std::process::id());
        assert!(process_exists(own_pid));
        let mut child = Command::new("/usr/bin/true")
            .process_group(0)
            .spawn()
            .unwrap();
        let child_pid = i64::from(child.id());
        thread::sleep(StdDuration::from_millis(200));
        // Exited but unreaped: the group reads as gone, as /bin/kill reported it.
        assert!(!process_group_exists(child_pid));
        child.wait().unwrap();
        assert!(!process_exists(child_pid));
        assert!(!process_group_exists(child_pid));
        assert!(!process_exists(0));
        assert!(!process_group_exists(-1));
    }

    #[test]
    fn wrapper_match_reads_arguments_without_spawning() {
        let mut child = Command::new("/bin/sleep").arg("30.5").spawn().unwrap();
        let pid = i64::from(child.id());
        assert!(process_command_mentions(pid, "30.5"));
        assert!(!process_command_mentions(pid, "30"));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!process_command_mentions(pid, "30.5"));
    }

    #[test]
    fn queue_completion_without_exit_receipt_is_explicitly_non_evidence() {
        let job = QueueJobRuntimeRecord {
            near_idle_since: None,
            stop_grace_seconds: None,
            stop_requested_at: None,
            stop_signal: None,
            stop_escaped_pids: Vec::new(),
            local_agent_id: None,
            local_binding_json: None,
            owner: None,
            label: "friendly-job".into(),
            id: "job_missing_exit".to_owned(),
            job_type: "tests".to_owned(),
            state: "running".to_owned(),
            notify_session_id: Some("run12345".to_owned()),
            queued_at: "2026-08-16T20:00:00Z".to_owned(),
            started_at: Some("2026-08-16T20:00:01Z".to_owned()),
            finished_at: None,
            holding_reason: None,
            wrapper_path: None,
            log_path: Some("/tmp/job_missing_exit.log".to_owned()),
            exit_code_path: None,
            timeout_seconds: 900,
            max_wait_seconds: DEFAULT_QUEUE_MAX_WAIT_SECONDS,
            cpu_percent: None,
            gpu_percent: None,
            memory_bytes: None,
            pid: None,
            process_group_id: None,
            exit_code: None,
            completion_notified_at: None,
            termination_detail_json: None,
            revived_at: None,
            process_limit: None,
            peak_process_count: None,
            owner_forced_at: None,
            lane_rank: i64::MAX,
            argv_json: None,
            rank_tickets: None,
        };

        let failed = queue_job_completion_text_with_policy(
            &job,
            "failed",
            None,
            "2026-08-16T20:04:24Z",
            None,
        );
        assert!(failed.starts_with("[sm queue] friendly-job completed:"));
        assert!(failed.contains("completed: failed exit=unknown"));
        assert!(failed.contains("output is partial/non-evidence"));

        let displaced = queue_job_completion_text_with_policy(
            &job,
            "displaced",
            None,
            "2026-08-16T20:04:24Z",
            None,
        );
        assert!(displaced.contains("termination=perf_displacement"));
        assert!(displaced.contains("exit=unknown"));
    }

    #[test]
    fn queue_completion_references_log_without_embedding_output() {
        let log_path = unique_temp_path("completion-log");
        fs::write(&log_path, "long test output that belongs only in the log\n").unwrap();
        let job = QueueJobRuntimeRecord {
            near_idle_since: None,
            stop_grace_seconds: None,
            stop_requested_at: None,
            stop_signal: None,
            stop_escaped_pids: Vec::new(),
            local_agent_id: None,
            local_binding_json: None,
            owner: None,
            label: "friendly-job".into(),
            id: "job_completion_log".to_owned(),
            job_type: "tests".to_owned(),
            state: "running".to_owned(),
            notify_session_id: Some("run12345".to_owned()),
            queued_at: "2026-08-16T20:00:00Z".to_owned(),
            started_at: Some("2026-08-16T20:00:01Z".to_owned()),
            finished_at: None,
            holding_reason: None,
            wrapper_path: None,
            log_path: Some(log_path.display().to_string()),
            exit_code_path: None,
            timeout_seconds: 900,
            max_wait_seconds: DEFAULT_QUEUE_MAX_WAIT_SECONDS,
            cpu_percent: None,
            gpu_percent: None,
            memory_bytes: None,
            pid: None,
            process_group_id: None,
            exit_code: None,
            completion_notified_at: None,
            termination_detail_json: None,
            revived_at: None,
            process_limit: None,
            peak_process_count: None,
            owner_forced_at: None,
            lane_rank: i64::MAX,
            argv_json: None,
            rank_tickets: None,
        };

        let completion = queue_job_completion_text_with_policy(
            &job,
            "failed",
            Some(1),
            "2026-08-16T20:04:24Z",
            None,
        );

        assert!(completion.contains(&format!("Log: {}", log_path.display())));
        assert!(!completion.contains("long test output that belongs only in the log"));
        assert!(!completion.contains("log tail:"));
        let _ = fs::remove_file(log_path);
    }

    #[test]
    fn queue_argv_wrapper_reports_effective_path_when_an_executable_is_missing() {
        let job_dir = unique_temp_path("missing-executable");
        fs::create_dir_all(&job_dir).unwrap();
        let wrapper_path = job_dir.join("run.zsh");
        let exit_code_path = job_dir.join("exit.code");
        let log_path = job_dir.join("job.log");
        let path = "/queue-test/bin";

        write_queue_job_wrapper(
            &wrapper_path,
            "/tmp",
            Some(&["sm-command-that-does-not-exist".to_owned()]),
            None,
            &BTreeMap::from([("PATH".to_owned(), path.to_owned())]),
            &exit_code_path,
        )
        .unwrap();
        let job = QueueJobRuntimeRecord {
            near_idle_since: None,
            stop_grace_seconds: None,
            stop_requested_at: None,
            stop_signal: None,
            stop_escaped_pids: Vec::new(),
            local_agent_id: None,
            local_binding_json: None,
            owner: None,
            label: "friendly-job".into(),
            id: "job-missing-executable".to_owned(),
            job_type: "tests".to_owned(),
            state: "pending".to_owned(),
            notify_session_id: None,
            queued_at: now_rfc3339(),
            started_at: None,
            finished_at: None,
            holding_reason: None,
            wrapper_path: Some(wrapper_path.display().to_string()),
            log_path: Some(log_path.display().to_string()),
            exit_code_path: Some(exit_code_path.display().to_string()),
            timeout_seconds: 60,
            max_wait_seconds: DEFAULT_QUEUE_MAX_WAIT_SECONDS,
            cpu_percent: None,
            gpu_percent: None,
            memory_bytes: None,
            pid: None,
            process_group_id: None,
            exit_code: None,
            completion_notified_at: None,
            termination_detail_json: None,
            revived_at: None,
            process_limit: None,
            peak_process_count: None,
            owner_forced_at: None,
            lane_rank: i64::MAX,
            argv_json: None,
            rank_tickets: None,
        };

        let status = spawn_queue_job_process(&job, None, Path::new("/"))
            .unwrap()
            .wait()
            .unwrap();
        let log = fs::read_to_string(&log_path).unwrap();
        assert_eq!(status.code(), Some(127));
        assert!(log.contains("command not found: sm-command-that-does-not-exist"));
        assert!(log.contains("[sm queue] effective PATH: /queue-test/bin"));
        assert_eq!(fs::read_to_string(exit_code_path).unwrap().trim(), "127");

        fs::remove_dir_all(job_dir).unwrap();
    }

    #[test]
    fn queue_script_wrapper_reports_effective_path_when_an_executable_is_missing() {
        let job_dir = unique_temp_path("missing-script-executable");
        fs::create_dir_all(&job_dir).unwrap();
        let script_path = job_dir.join("submitted.zsh");
        fs::write(&script_path, "sm-script-command-that-does-not-exist\n").unwrap();
        let wrapper_path = job_dir.join("run.zsh");
        let exit_code_path = job_dir.join("exit.code");
        let log_path = job_dir.join("job.log");
        let path = "/queue-test/script-bin";

        write_queue_job_wrapper(
            &wrapper_path,
            "/tmp",
            None,
            Some(script_path.to_str().unwrap()),
            &BTreeMap::from([("PATH".to_owned(), path.to_owned())]),
            &exit_code_path,
        )
        .unwrap();
        let wrapper = fs::read_to_string(&wrapper_path).unwrap();
        assert!(wrapper.contains(&format!(
            "/bin/zsh {}",
            shell_quote(script_path.to_str().unwrap())
        )));
        assert!(!wrapper.contains("source \"$1\""));
        let job = QueueJobRuntimeRecord {
            near_idle_since: None,
            stop_grace_seconds: None,
            stop_requested_at: None,
            stop_signal: None,
            stop_escaped_pids: Vec::new(),
            local_agent_id: None,
            local_binding_json: None,
            owner: None,
            label: "friendly-job".into(),
            id: "job-missing-script-executable".to_owned(),
            job_type: "tests".to_owned(),
            state: "pending".to_owned(),
            notify_session_id: None,
            queued_at: now_rfc3339(),
            started_at: None,
            finished_at: None,
            holding_reason: None,
            wrapper_path: Some(wrapper_path.display().to_string()),
            log_path: Some(log_path.display().to_string()),
            exit_code_path: Some(exit_code_path.display().to_string()),
            timeout_seconds: 60,
            max_wait_seconds: DEFAULT_QUEUE_MAX_WAIT_SECONDS,
            cpu_percent: None,
            gpu_percent: None,
            memory_bytes: None,
            pid: None,
            process_group_id: None,
            exit_code: None,
            completion_notified_at: None,
            termination_detail_json: None,
            revived_at: None,
            process_limit: None,
            peak_process_count: None,
            owner_forced_at: None,
            lane_rank: i64::MAX,
            argv_json: None,
            rank_tickets: None,
        };

        let status = spawn_queue_job_process(&job, None, Path::new("/"))
            .unwrap()
            .wait()
            .unwrap();
        let log = fs::read_to_string(&log_path).unwrap();
        assert_eq!(status.code(), Some(127));
        assert!(log.contains("command not found: sm-script-command-that-does-not-exist"));
        assert!(log.contains("[sm queue] effective PATH: /queue-test/script-bin"));
        assert_eq!(fs::read_to_string(exit_code_path).unwrap().trim(), "127");

        fs::remove_dir_all(job_dir).unwrap();
    }

    #[test]
    fn zero_timeout_never_expires() {
        let mut job = QueueJobRuntimeRecord {
            near_idle_since: None,
            stop_grace_seconds: None,
            stop_requested_at: None,
            stop_signal: None,
            stop_escaped_pids: Vec::new(),
            local_agent_id: None,
            local_binding_json: None,
            owner: None,
            label: "friendly-job".into(),
            id: "job_unbounded".to_owned(),
            job_type: "background".to_owned(),
            state: "running".to_owned(),
            notify_session_id: None,
            queued_at: "2026-08-16T20:00:00Z".to_owned(),
            started_at: Some("2026-08-16T20:00:01Z".to_owned()),
            finished_at: None,
            holding_reason: None,
            wrapper_path: None,
            log_path: None,
            exit_code_path: None,
            timeout_seconds: 0,
            max_wait_seconds: DEFAULT_QUEUE_MAX_WAIT_SECONDS,
            cpu_percent: None,
            gpu_percent: None,
            memory_bytes: None,
            pid: None,
            process_group_id: None,
            exit_code: None,
            completion_notified_at: None,
            termination_detail_json: None,
            revived_at: None,
            process_limit: None,
            peak_process_count: None,
            owner_forced_at: None,
            lane_rank: i64::MAX,
            argv_json: None,
            rank_tickets: None,
        };
        let much_later = OffsetDateTime::parse("2026-08-17T20:00:01Z", &Rfc3339).unwrap();
        assert!(!queue_job_timed_out_at(&job, much_later));

        job.timeout_seconds = 10;
        assert!(queue_job_timed_out_at(&job, much_later));
    }

    #[test]
    fn service_capacity_does_not_block_finite_background_admission() {
        let state_dir = unique_temp_path("service-capacity");
        let create_job = |job_type: &str, label: &str| {
            RetainedQueueStore::create_queue_job_in_state_dir(
                &state_dir,
                CreateQueueJob {
                    local_submitter: None,
                    job_type: job_type.to_owned(),
                    label: label.to_owned(),
                    requester_session_id: Some("requester".to_owned()),
                    notify_session_id: "notify".to_owned(),
                    cwd: "/tmp".to_owned(),
                    argv: Some(vec!["true".to_owned()]),
                    script: None,
                    env: BTreeMap::new(),
                    timeout_seconds: 60,
                    cpu_percent: None,
                    gpu_percent: None,
                    memory_bytes: None,
                    rank_tickets: None,
                },
            )
            .unwrap()
        };
        let first_service = create_job("service", "first service");
        let second_service = create_job("service", "second service");
        let background = create_job("background", "finite background");
        let third_service = create_job("service", "third service");
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        for job_id in [&first_service.id, &second_service.id] {
            conn.execute(
                "UPDATE queue_jobs SET state = 'running', started_at = ?2 WHERE id = ?1",
                params![job_id, now_rfc3339()],
            )
            .unwrap();
        }
        let policy = QueueAdmissionPolicy {
            max_running_jobs: 4,
            service_max_concurrent: 2,
            ..QueueAdmissionPolicy::default()
        };

        let jobs = list_queue_job_runtime_records_conn(&conn).unwrap();
        let mut summary = QueueAdmissionSummary::default();
        assert_eq!(
            next_admissible_queue_job_id_conn(&conn, &jobs, policy, &mut summary).unwrap(),
            Some(background.id.clone())
        );

        conn.execute(
            "UPDATE queue_jobs SET state = 'running', started_at = ?2 WHERE id = ?1",
            params![background.id, now_rfc3339()],
        )
        .unwrap();
        let jobs = list_queue_job_runtime_records_conn(&conn).unwrap();
        let mut summary = QueueAdmissionSummary::default();
        assert_eq!(
            next_admissible_queue_job_id_conn(&conn, &jobs, policy, &mut summary).unwrap(),
            None
        );
        let holding_reason: Option<String> = conn
            .query_row(
                "SELECT holding_reason FROM queue_jobs WHERE id = ?1",
                params![third_service.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(holding_reason.as_deref(), Some("concurrency_cap"));

        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn every_job_behind_a_full_type_is_held_and_expiry_names_the_blockers() {
        let state_dir = unique_temp_path("type-cap-queue-line");
        let message_queue_db = state_dir.join("messages.db");
        let create_job = |label: &str| {
            RetainedQueueStore::create_queue_job_in_state_dir_with_max_wait(
                &state_dir,
                CreateQueueJob {
                    local_submitter: None,
                    job_type: "background".to_owned(),
                    label: label.to_owned(),
                    requester_session_id: Some("requester".to_owned()),
                    notify_session_id: "notify".to_owned(),
                    cwd: "/tmp".to_owned(),
                    argv: Some(vec!["true".to_owned()]),
                    script: None,
                    env: BTreeMap::new(),
                    timeout_seconds: 60,
                    cpu_percent: None,
                    gpu_percent: None,
                    memory_bytes: None,
                    rank_tickets: None,
                },
                300,
            )
            .unwrap()
        };
        let running = [create_job("probes"), create_job("real-data")];
        let queued = [
            create_job("warm"),
            create_job("trace"),
            create_job("traces"),
        ];
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        for job in &running {
            conn.execute(
                "UPDATE queue_jobs SET state = 'running', started_at = ?2 WHERE id = ?1",
                params![job.id, now_rfc3339()],
            )
            .unwrap();
        }
        for (second, job) in queued.iter().enumerate() {
            conn.execute(
                "UPDATE queue_jobs SET queued_at = ?2 WHERE id = ?1",
                params![job.id, format!("2020-01-01T00:00:0{second}Z")],
            )
            .unwrap();
        }
        let policy = QueueAdmissionPolicy {
            max_running_jobs: 8,
            ..QueueAdmissionPolicy::default()
        };

        let jobs = list_queue_job_runtime_records_conn(&conn).unwrap();
        let mut summary = QueueAdmissionSummary::default();
        assert_eq!(
            next_admissible_queue_job_id_conn(&conn, &jobs, policy, &mut summary).unwrap(),
            None
        );
        for job in &queued {
            let held = get_queue_job_conn(&conn, &job.id).unwrap().unwrap();
            assert_eq!(
                held.holding_reason.as_deref(),
                Some("concurrency_cap"),
                "{}",
                job.label
            );
        }

        let jobs = list_queue_job_runtime_records_conn(&conn).unwrap();
        assert_eq!(
            expire_pending_queue_jobs_conn(&conn, &jobs, &message_queue_db, policy).unwrap(),
            3
        );
        let expired = get_queue_job_conn(&conn, &queued[1].id).unwrap().unwrap();
        assert_eq!(expired.state, "wait_expired");
        let detail = expired.termination_detail.unwrap();
        assert_eq!(detail["limit_scope"], "background");
        assert_eq!(detail["running"].as_array().unwrap().len(), 2);
        assert_eq!(detail["queued_ahead_count"], 1);
        assert_eq!(detail["queued_ahead"][0]["id"], queued[0].id.as_str());
        // At the global limit a running shell job is still not a blocker.
        let mut with_shell = jobs.clone();
        let mut shell_job = jobs.iter().find(|j| j.state == "running").unwrap().clone();
        shell_job.id = "shell-job".into();
        shell_job.job_type = shell::SHELL_JOB_TYPE.into();
        with_shell.push(shell_job);
        let held = jobs.iter().find(|j| j.id == queued[1].id).unwrap();
        let tight = QueueAdmissionPolicy {
            max_running_jobs: 2,
            ..policy
        };
        let snapshot = concurrency_cap_wait_detail(held, &with_shell, tight);
        assert_eq!(snapshot["limit_scope"], "global");
        assert!(snapshot["running"]
            .as_array()
            .unwrap()
            .iter()
            .all(|job| job["id"] != "shell-job"));
        let notifications = RetainedQueueStore::new(message_queue_db)
            .pending_messages_for_target_by_category("notify", "queue-completion", 10)
            .unwrap();
        let notice = notifications
            .iter()
            .find(|message| message.text.contains(&format!("ID: {}", queued[1].id)))
            .unwrap();
        assert!(notice.text.contains("wait_reason=concurrency_cap"));
        assert!(notice
            .text
            .contains("background limit of 2 running jobs was full"));
        assert!(notice.text.contains(&format!("probes ({})", running[0].id)));
        assert!(notice
            .text
            .contains(&format!("real-data ({})", running[1].id)));
        assert!(notice
            .text
            .contains(&format!("1 queued ahead: warm ({})", queued[0].id)));

        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn service_overcapacity_blocks_only_new_services() {
        let state_dir = PathBuf::from(
            env::var_os(crate::config::TEST_ISOLATION_ROOT_ENV)
                .expect("run through scripts/test-rust-isolated.sh"),
        )
        .join("service-overcapacity-deadline");
        let create_job = |job_type: &str, label: &str| {
            RetainedQueueStore::create_queue_job_in_state_dir_with_max_wait(
                &state_dir,
                CreateQueueJob {
                    local_submitter: None,
                    job_type: job_type.into(),
                    label: label.into(),
                    requester_session_id: Some("requester".into()),
                    notify_session_id: "".into(),
                    cwd: "/tmp".into(),
                    argv: Some(vec!["true".into()]),
                    script: None,
                    env: BTreeMap::new(),
                    timeout_seconds: 60,
                    cpu_percent: None,
                    gpu_percent: None,
                    memory_bytes: None,
                    rank_tickets: None,
                },
                300,
            )
            .unwrap()
        };
        let first_service = create_job("service", "first service");
        let second_service = create_job("service", "second service");
        let third_service = create_job("service", "third service");
        let fourth_service = create_job("service", "fourth service");
        let pending = create_job("background", "pending finite job");
        let pending_service = create_job("service", "pending service");
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        for id in [
            &first_service.id,
            &second_service.id,
            &third_service.id,
            &fourth_service.id,
        ] {
            conn.execute(
                "UPDATE queue_jobs SET state = 'running', started_at = ?2 WHERE id = ?1",
                params![id, now_rfc3339()],
            )
            .unwrap();
        }

        let result = admit_pending_queue_jobs_conn(
            &conn,
            &state_dir,
            &state_dir.join("messages.db"),
            0,
            QueueAdmissionPolicy {
                max_running_jobs: 8,
                service_max_concurrent: 2,
                ..QueueAdmissionPolicy::default()
            },
            true,
        );

        assert_eq!(result.unwrap().started, 1);
        assert!(get_queue_job_conn(&conn, &pending.id)
            .unwrap()
            .unwrap()
            .started_at
            .is_some());
        // `true` can finish immediately and trigger another admission pass,
        // which clears hold reasons before recomputing them. Sample under the
        // admission lock, as the utilization recorder does, to see a full pass.
        let active = active_queue_jobs_for_sampling(&state_dir.join("queue_runner.db")).unwrap();
        assert_eq!(
            active
                .iter()
                .find(|job| job.id == pending_service.id)
                .unwrap()
                .holding_reason
                .as_deref(),
            Some("concurrency_cap")
        );
        assert!(queue_admission_retries()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(&state_dir));
        release_queue_admission_retry(&state_dir);
        drop(conn);
        // The completion monitor may still write here. The isolated test
        // launcher's outer temporary directory owns final cleanup.
        let _ = fs::remove_dir_all(state_dir);
    }

    #[test]
    fn resource_blocked_perf_does_not_displace_running_background_work() {
        let state_dir = unique_temp_path("blocked-perf-no-displacement");
        let create_job = |job_type: &str, label: &str, memory_bytes: Option<i64>| {
            RetainedQueueStore::create_queue_job_in_state_dir(
                &state_dir,
                CreateQueueJob {
                    local_submitter: None,
                    job_type: job_type.to_owned(),
                    label: label.to_owned(),
                    requester_session_id: Some("requester".to_owned()),
                    notify_session_id: "notify".to_owned(),
                    cwd: "/tmp".to_owned(),
                    argv: Some(vec!["true".to_owned()]),
                    script: None,
                    env: BTreeMap::new(),
                    timeout_seconds: 60,
                    cpu_percent: (job_type == "perf").then_some(100),
                    gpu_percent: (job_type == "perf").then_some(0),
                    memory_bytes,
                    rank_tickets: None,
                },
            )
            .unwrap()
        };
        let background = create_job("background", "running background", None);
        let perf = create_job("perf", "oversized perf", Some(i64::MAX));
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        conn.execute(
            "UPDATE queue_jobs SET state = 'running', started_at = ?2 WHERE id = ?1",
            params![background.id, now_rfc3339()],
        )
        .unwrap();

        let summary = admit_pending_queue_jobs_conn(
            &conn,
            &state_dir,
            &state_dir.join("message_queue.db"),
            0,
            QueueAdmissionPolicy {
                resource_retry_interval_seconds: 600,
                ..QueueAdmissionPolicy::default()
            },
            true,
        )
        .unwrap();
        assert_eq!(summary.started, 0);
        assert_eq!(
            get_queue_job_conn(&conn, &background.id)
                .unwrap()
                .unwrap()
                .state,
            "running"
        );
        let perf = get_queue_job_conn(&conn, &perf.id).unwrap().unwrap();
        assert_eq!(perf.state, "pending");
        assert_eq!(perf.holding_reason.as_deref(), Some("memory_pressure"));

        release_queue_admission_retry(&state_dir);
        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn near_idle_slots_admit_background_and_wake_overshoot_starts_nothing() {
        let dir = unique_temp_path("near-idle-admission");
        let mut running = Vec::new();
        for n in 0..9 {
            let kind = if n < 6 { "background" } else { "tests" };
            let job = pending_job(&dir, kind, &format!("watcher-{n}"));
            if n < 8 {
                running.push(job);
            }
        }
        let pending = pending_job(&dir, "background", "finite-compute");
        let conn = open_queue_jobs_connection(&dir.join("queue_runner.db")).unwrap();
        for job in &running {
            conn.execute(
                "UPDATE queue_jobs SET state='running',started_at=?2 WHERE id=?1",
                params![job.id, now_rfc3339()],
            )
            .unwrap();
        }
        let policy = QueueAdmissionPolicy {
            max_running_jobs: 8,
            ..QueueAdmissionPolicy::default()
        };
        let jobs = list_queue_job_runtime_records_conn(&conn).unwrap();
        assert_eq!(
            next_admissible_queue_job_id_conn(
                &conn,
                &jobs,
                policy,
                &mut QueueAdmissionSummary::default()
            )
            .unwrap(),
            None
        );
        let slots = jobs
            .iter()
            .filter(|j| j.state == "running" && j.job_type == "background")
            .map(|j| {
                (
                    j.id.clone(),
                    crate::utilization::near_idle::ReleasedSlot {
                        since: 0,
                        started_at: j.started_at.clone(),
                    },
                )
            })
            .collect();
        publish_near_idle_slots(&dir.join("queue_runner.db"), slots);
        let jobs = list_queue_job_runtime_records_conn(&conn).unwrap();
        assert_eq!(running_queue_job_count(&jobs, None), 2);
        assert_eq!(running_queue_job_count(&jobs, Some("background")), 0);
        assert_eq!(
            next_admissible_queue_job_id_conn(
                &conn,
                &jobs,
                policy,
                &mut QueueAdmissionSummary::default()
            )
            .unwrap(),
            Some(pending.id.clone())
        );
        let public = list_queue_jobs_conn(&conn, QueueJobFilters::default()).unwrap();
        let mut held = public.iter().find(|j| j.id == pending.id).unwrap().clone();
        held.holding_reason = Some("concurrency_cap".into());
        // Force a tight cap to inspect blocker text without starting work.
        let explanation = queue_hold_explanation(
            &held,
            &public,
            QueueAdmissionPolicy {
                max_running_jobs: 2,
                ..policy
            },
        )
        .unwrap();
        assert_eq!(explanation["blocking_jobs"].as_array().unwrap().len(), 2);
        assert_eq!(explanation["near_idle"].as_array().unwrap().len(), 6);
        assert!(explanation["detail"]
            .as_str()
            .unwrap()
            .contains("2 held). Holding slots:"));
        assert!(explanation["detail"]
            .as_str()
            .unwrap()
            .contains("Near-idle, not holding slots:"));
        let snapshot = concurrency_cap_wait_detail(
            jobs.iter().find(|j| j.id == pending.id).unwrap(),
            &jobs,
            QueueAdmissionPolicy {
                max_running_jobs: 2,
                ..policy
            },
        );
        assert_eq!(snapshot["running"].as_array().unwrap().len(), 2);
        assert!(concurrency_cap_wait_text(&snapshot).contains("Near-idle, not holding slots:"));
        // All six wake, and another job is already running: no eviction.
        publish_near_idle_slots(&dir.join("queue_runner.db"), HashMap::new());
        conn.execute("UPDATE queue_jobs SET state='running',started_at=?1 WHERE state='pending' AND type='tests'", [now_rfc3339()]).unwrap();
        let jobs = list_queue_job_runtime_records_conn(&conn).unwrap();
        assert_eq!(running_queue_job_count(&jobs, None), 9);
        let summary =
            admit_pending_queue_jobs_conn(&conn, &dir, &dir.join("messages.db"), 0, policy, true)
                .unwrap();
        assert_eq!(summary.started, 0);
        assert_eq!(
            running_queue_job_count(&list_queue_job_runtime_records_conn(&conn).unwrap(), None),
            9
        );
        release_queue_admission_retry(&dir);
        drop(conn);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn near_idle_perf_lifts_pause_and_wake_restores_it_without_stopping_work() {
        let dir = unique_temp_path("near-idle-perf-wake");
        let perf = pending_job(&dir, "perf", "idle-perf");
        let first = pending_job(&dir, "background", "first-compute");
        let conn = open_queue_jobs_connection(&dir.join("queue_runner.db")).unwrap();
        conn.execute(
            "UPDATE queue_jobs SET state='running',started_at=?2 WHERE id=?1",
            params![perf.id, now_rfc3339()],
        )
        .unwrap();
        let perf = get_queue_job_conn(&conn, &perf.id).unwrap().unwrap();
        publish_near_idle_slots(
            &dir.join("queue_runner.db"),
            HashMap::from([(
                perf.id.clone(),
                crate::utilization::near_idle::ReleasedSlot {
                    since: 0,
                    started_at: perf.started_at.clone(),
                },
            )]),
        );
        let policy = QueueAdmissionPolicy::default();
        let summary =
            admit_pending_queue_jobs_conn(&conn, &dir, &dir.join("messages.db"), 0, policy, true)
                .unwrap();
        assert_eq!(summary.started, 1);
        assert!(get_queue_job_conn(&conn, &first.id)
            .unwrap()
            .unwrap()
            .started_at
            .is_some());
        publish_near_idle_slots(&dir.join("queue_runner.db"), HashMap::new());
        let second = pending_job(&dir, "background", "second-compute");
        let summary =
            admit_pending_queue_jobs_conn(&conn, &dir, &dir.join("messages.db"), 0, policy, true)
                .unwrap();
        assert_eq!(summary.started, 0);
        assert_eq!(
            get_queue_job_conn(&conn, &second.id)
                .unwrap()
                .unwrap()
                .holding_reason
                .as_deref(),
            Some("perf_running")
        );
        assert_eq!(
            get_queue_job_conn(&conn, &first.id).unwrap().unwrap().state,
            "running"
        );
        RetainedQueueStore::cancel_queue_job_in_state_dir(
            &dir,
            &dir.join("messages.db"),
            &first.id,
            0,
            policy,
            false,
        )
        .unwrap();
        release_queue_admission_retry(&dir);
        drop(conn);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn near_idle_finite_jobs_do_not_block_perf_or_get_displaced() {
        let dir = unique_temp_path("near-idle-perf-blockers");
        let mut finite = Vec::new();
        for kind in ["tests", "review", "background"] {
            finite.push(pending_job(&dir, kind, kind));
        }
        let perf = pending_job(&dir, "perf", "pending-perf");
        let conn = open_queue_jobs_connection(&dir.join("queue_runner.db")).unwrap();
        for job in &finite {
            conn.execute(
                "UPDATE queue_jobs SET state='running',started_at=?2 WHERE id=?1",
                params![job.id, now_rfc3339()],
            )
            .unwrap();
        }
        let jobs = list_queue_job_runtime_records_conn(&conn).unwrap();
        assert!(perf_has_finite_blockers(&jobs));
        publish_near_idle_slots(
            &dir.join("queue_runner.db"),
            jobs.iter()
                .filter(|j| j.state == "running")
                .map(|j| {
                    (
                        j.id.clone(),
                        crate::utilization::near_idle::ReleasedSlot {
                            since: 0,
                            started_at: j.started_at.clone(),
                        },
                    )
                })
                .collect(),
        );
        let mut jobs = list_queue_job_runtime_records_conn(&conn).unwrap();
        assert!(!perf_has_finite_blockers(&jobs));
        assert!(!displace_background_for_perf_conn(
            &conn,
            &jobs,
            &dir.join("messages.db"),
            0,
            QueueAdmissionPolicy::default()
        )
        .unwrap());
        // A finished perf makes pending tests get a turn; near-idle running tests do not.
        let mut previous = jobs.iter().find(|j| j.id == perf.id).unwrap().clone();
        previous.id = "previous-perf".into();
        previous.state = "succeeded".into();
        previous.finished_at = Some(now_rfc3339());
        jobs.push(previous);
        assert!(!perf_blocked_by_tests_after_perf(&jobs));
        let test = jobs.iter_mut().find(|j| j.job_type == "tests").unwrap();
        test.state = "pending".into();
        assert!(perf_blocked_by_tests_after_perf(&jobs));
        publish_near_idle_slots(&dir.join("queue_runner.db"), HashMap::new());
        drop(conn);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn newly_near_idle_recorder_requests_an_admission_retry() {
        let dir = unique_temp_path("near-idle-retry");
        let settings = crate::utilization::RecorderSettings {
            near_idle: Default::default(),
            admission_policy: Default::default(),
            cancel_grace_seconds: 0,
            db_path: dir.join("utilization.db"),
            queue_db_path: dir.join("queue_runner.db"),
            interval: StdDuration::from_secs(5),
            retention_days: 1,
            quiet_minutes: 10,
            quiet_alert_repeat_minutes: 120,
            message_queue_db_path: dir.join("messages.db"),
        };
        request_near_idle_admission(&settings);
        assert!(queue_admission_retries().lock().unwrap().contains_key(&dir));
        release_queue_admission_retry(&dir);
    }

    #[test]
    fn queue_admission_retry_is_deduplicated_per_state_directory() {
        let first = unique_temp_path("retry-dedup-first");
        let second = unique_temp_path("retry-dedup-second");
        let now = Instant::now();
        let later = now + StdDuration::from_secs(60);
        let earlier = now + StdDuration::from_secs(10);
        assert!(claim_queue_admission_retry(&first, later));
        assert!(!claim_queue_admission_retry(&first, later));
        assert!(claim_queue_admission_retry(&first, earlier));
        assert!(!release_queue_admission_retry_if_current(&first, later));
        assert!(claim_queue_admission_retry(&second, later));
        release_queue_admission_retry(&first);
        assert!(claim_queue_admission_retry(&first, later));
        release_queue_admission_retry(&first);
        release_queue_admission_retry(&second);
    }

    #[test]
    fn queue_admission_retry_delay_bounds_extreme_explicit_waits() {
        assert_eq!(queue_admission_retry_delay(0).as_secs(), 1);
        assert_eq!(queue_admission_retry_delay(300).as_secs(), 300);
        assert_eq!(
            queue_admission_retry_delay(i64::MAX as u64).as_secs(),
            24 * 60 * 60
        );
    }

    #[test]
    fn perf_displacement_never_selects_service_jobs() {
        let state_dir = unique_temp_path("service-perf-displacement");
        let create_job = |job_type: &str, label: &str| {
            RetainedQueueStore::create_queue_job_in_state_dir(
                &state_dir,
                CreateQueueJob {
                    local_submitter: None,
                    job_type: job_type.to_owned(),
                    label: label.to_owned(),
                    requester_session_id: Some("requester".to_owned()),
                    notify_session_id: "notify".to_owned(),
                    cwd: "/tmp".to_owned(),
                    argv: Some(vec!["true".to_owned()]),
                    script: None,
                    env: BTreeMap::new(),
                    timeout_seconds: 60,
                    cpu_percent: None,
                    gpu_percent: None,
                    memory_bytes: None,
                    rank_tickets: None,
                },
            )
            .unwrap()
        };
        let service = create_job("service", "long-lived service");
        let perf = create_job("perf", "pending perf");
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        conn.execute(
            "UPDATE queue_jobs SET state = 'running', started_at = ?2 WHERE id = ?1",
            params![service.id, now_rfc3339()],
        )
        .unwrap();
        let jobs = list_queue_job_runtime_records_conn(&conn).unwrap();

        assert!(!displace_background_for_perf_conn(
            &conn,
            &jobs,
            &state_dir.join("message_queue.db"),
            0,
            QueueAdmissionPolicy {
                max_running_jobs: 4,
                service_max_concurrent: 2,
                ..QueueAdmissionPolicy::default()
            },
        )
        .unwrap());
        let state: String = conn
            .query_row(
                "SELECT state FROM queue_jobs WHERE id = ?1",
                params![service.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "running");
        let perf_state: String = conn
            .query_row(
                "SELECT state FROM queue_jobs WHERE id = ?1",
                params![perf.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(perf_state, "pending");

        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn queue_store_creates_schema_and_writes_retained_rows() {
        let db_path = unique_temp_path("queue");
        let store = RetainedQueueStore::new(db_path.clone());

        store.ensure_schema().unwrap();
        let message_id = store
            .enqueue_message(
                "child001",
                "[sm task-complete] agent child001(worker) completed its task.",
                "important",
                Some("task_complete"),
            )
            .unwrap();
        let wake_id = store
            .register_parent_wake("child001", "em001", 600)
            .unwrap();
        assert!(message_id.starts_with("msg"));
        assert!(wake_id.starts_with("wake"));
        assert_eq!(
            store
                .active_parent_wake_parent("child001")
                .unwrap()
                .as_deref(),
            Some("em001")
        );
        store
            .upsert_stop_notify("child001", "em001", "em", 8)
            .unwrap();
        store
            .upsert_stop_notify("child001", "em002", "other-em", 0)
            .unwrap();
        store.cancel_parent_wake("child001").unwrap();
        store.cancel_remind("child001").unwrap();

        let conn = Connection::open(&db_path).unwrap();
        let row: (String, String, String) = conn
            .query_row(
                "SELECT target_session_id, delivery_mode, message_category FROM message_queue WHERE id = ?1",
                params![message_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            row,
            (
                "child001".to_owned(),
                "important".to_owned(),
                "task_complete".to_owned()
            )
        );
        let pending = store.pending_messages_for_target("child001", 10).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, message_id);
        store.mark_delivered(&message_id).unwrap();
        assert!(store.message_delivered(&message_id).unwrap());
        assert!(store
            .pending_messages_for_target("child001", 10)
            .unwrap()
            .is_empty());
        let active: i64 = conn
            .query_row(
                "SELECT is_active FROM parent_wake_registrations WHERE child_session_id = 'child001'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(active, 0);
        let stop_notify: (String, String, i64) = conn
            .query_row(
                "SELECT sender_session_id, sender_name, delay_seconds FROM rust_stop_notify_states WHERE session_id = 'child001'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(stop_notify, ("em002".to_owned(), "other-em".to_owned(), 0));
    }

    #[test]
    fn parent_routing_coordinator_quiesces_and_retargets_idempotently() {
        let db_path = unique_temp_path("parent-routing");
        let store = RetainedQueueStore::new(db_path.clone());
        store.ensure_schema().unwrap();
        let wake_id = store
            .register_parent_wake("child001", "parent-old", 600)
            .unwrap();
        let message_id = store
            .enqueue_message_with_metadata(
                "child001",
                "parent-derived wait",
                "important",
                QueueMessageMetadata {
                    parent_session_id: Some("parent-old".to_owned()),
                    ..QueueMessageMetadata::default()
                },
            )
            .unwrap();
        store
            .enqueue_message_with_metadata(
                "child001",
                "explicit peer route",
                "important",
                QueueMessageMetadata {
                    parent_session_id: Some("peer-explicit".to_owned()),
                    ..QueueMessageMetadata::default()
                },
            )
            .unwrap();

        let snapshot = store
            .snapshot_parent_routing("child001", "parent-old")
            .unwrap();
        assert_eq!(snapshot.wake_rows.len(), 1);
        assert_eq!(snapshot.wake_rows[0].id, wake_id);
        assert_eq!(snapshot.message_rows.len(), 1);
        assert_eq!(snapshot.message_rows[0].id, message_id);

        store.quiesce_parent_routing(&snapshot).unwrap();
        store.quiesce_parent_routing(&snapshot).unwrap();
        assert_eq!(store.active_parent_wake_parent("child001").unwrap(), None);
        let conn = Connection::open(&db_path).unwrap();
        let quiesced_parent: Option<String> = conn
            .query_row(
                "SELECT parent_session_id FROM message_queue WHERE id = ?1",
                params![message_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(quiesced_parent, None);

        store
            .retarget_parent_routing(&snapshot, Some("parent-new"))
            .unwrap();
        store
            .retarget_parent_routing(&snapshot, Some("parent-new"))
            .unwrap();
        assert_eq!(
            store.active_parent_wake_parent("child001").unwrap(),
            Some("parent-new".to_owned())
        );
        let parents = conn
            .prepare("SELECT text, parent_session_id FROM message_queue ORDER BY text")
            .unwrap()
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            parents,
            vec![
                ("explicit peer route".to_owned(), "peer-explicit".to_owned()),
                ("parent-derived wait".to_owned(), "parent-new".to_owned()),
            ]
        );
    }

    #[test]
    fn parent_routing_coordinator_clears_routes_for_a_new_root_idempotently() {
        let db_path = unique_temp_path("parent-routing-root");
        let store = RetainedQueueStore::new(db_path.clone());
        store.ensure_schema().unwrap();
        store
            .register_parent_wake("child001", "parent-old", 600)
            .unwrap();
        let message_id = store
            .enqueue_message_with_metadata(
                "child001",
                "parent-derived wait",
                "important",
                QueueMessageMetadata {
                    parent_session_id: Some("parent-old".to_owned()),
                    ..QueueMessageMetadata::default()
                },
            )
            .unwrap();
        let snapshot = store
            .snapshot_parent_routing("child001", "parent-old")
            .unwrap();

        store.quiesce_parent_routing(&snapshot).unwrap();
        store.retarget_parent_routing(&snapshot, None).unwrap();
        store.retarget_parent_routing(&snapshot, None).unwrap();

        assert_eq!(store.active_parent_wake_parent("child001").unwrap(), None);
        let conn = Connection::open(&db_path).unwrap();
        let parent: Option<String> = conn
            .query_row(
                "SELECT parent_session_id FROM message_queue WHERE id = ?1",
                params![message_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(parent, None);
    }

    #[test]
    fn parent_routing_coordinator_rolls_back_on_snapshot_mismatch() {
        let db_path = unique_temp_path("parent-routing-mismatch");
        let store = RetainedQueueStore::new(db_path.clone());
        store.ensure_schema().unwrap();
        store
            .register_parent_wake("child001", "parent-old", 600)
            .unwrap();
        let first_id = store
            .enqueue_message_with_metadata(
                "child001",
                "first",
                "important",
                QueueMessageMetadata {
                    parent_session_id: Some("parent-old".to_owned()),
                    ..QueueMessageMetadata::default()
                },
            )
            .unwrap();
        let second_id = store
            .enqueue_message_with_metadata(
                "child001",
                "second",
                "important",
                QueueMessageMetadata {
                    parent_session_id: Some("parent-old".to_owned()),
                    ..QueueMessageMetadata::default()
                },
            )
            .unwrap();
        let snapshot = store
            .snapshot_parent_routing("child001", "parent-old")
            .unwrap();
        Connection::open(&db_path)
            .unwrap()
            .execute(
                "UPDATE message_queue SET parent_session_id = 'unexpected' WHERE id = ?1",
                params![second_id],
            )
            .unwrap();

        assert!(store.quiesce_parent_routing(&snapshot).is_err());
        let conn = Connection::open(db_path).unwrap();
        let first_parent: String = conn
            .query_row(
                "SELECT parent_session_id FROM message_queue WHERE id = ?1",
                params![first_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(first_parent, "parent-old");
        assert_eq!(
            store.active_parent_wake_parent("child001").unwrap(),
            Some("parent-old".to_owned())
        );
    }

    #[test]
    fn parent_routing_retarget_preserves_messages_delivered_while_quiesced() {
        let db_path = unique_temp_path("parent-routing-delivery-race");
        let store = RetainedQueueStore::new(db_path);
        store.ensure_schema().unwrap();
        let message_id = store
            .enqueue_message_with_metadata(
                "child001",
                "delivered during reparent",
                "important",
                QueueMessageMetadata {
                    remind_soft_threshold: Some(600),
                    parent_session_id: Some("parent-old".to_owned()),
                    ..QueueMessageMetadata::default()
                },
            )
            .unwrap();
        let snapshot = store
            .snapshot_parent_routing("child001", "parent-old")
            .unwrap();
        assert!(snapshot.message_rows[0].creates_parent_wake);

        store.quiesce_parent_routing(&snapshot).unwrap();
        let message = store
            .pending_messages_for_target("child001", 10)
            .unwrap()
            .into_iter()
            .find(|message| message.id == message_id)
            .unwrap();
        assert!(message.parent_session_id.is_none());
        store
            .mark_delivered_and_apply_side_effects(&message)
            .unwrap();
        assert!(store
            .active_parent_wake_parent("child001")
            .unwrap()
            .is_none());
        let result = store
            .retarget_parent_routing(&snapshot, Some("parent-new"))
            .unwrap();

        assert_eq!(result.delivered_message_rows, snapshot.message_rows);
        assert!(store
            .pending_messages_for_target("child001", 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn explicit_queue_message_id_is_idempotent_and_rejects_conflicts() {
        let db_path = unique_temp_path("queue-once");
        let store = RetainedQueueStore::new(db_path);
        let metadata = QueueMessageMetadata {
            message_category: Some("btw_response".to_owned()),
            ..QueueMessageMetadata::default()
        };
        store
            .enqueue_message_once_with_metadata(
                "btw-response-request-1",
                "requester",
                "summary",
                "sequential",
                metadata.clone(),
            )
            .unwrap();
        store
            .enqueue_message_once_with_metadata(
                "btw-response-request-1",
                "requester",
                "summary",
                "sequential",
                metadata.clone(),
            )
            .unwrap();
        assert!(store
            .enqueue_message_once_with_metadata(
                "btw-response-request-1",
                "requester",
                "different",
                "sequential",
                metadata,
            )
            .is_err());
        assert_eq!(
            store
                .pending_messages_for_target_by_category("requester", "btw_response", 10)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn pending_queue_completion_recipients_do_not_initialize_storage() {
        let db_path = unique_temp_path("completion-recipients-uninitialized");
        let store = RetainedQueueStore::new(db_path.clone());
        assert!(store
            .pending_queue_completion_recipients()
            .unwrap()
            .is_empty());
        assert!(!db_path.exists());

        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("CREATE TABLE unrelated (id TEXT)")
            .unwrap();
        assert!(store
            .pending_queue_completion_recipients()
            .unwrap()
            .is_empty());
        let tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 1);
    }

    #[test]
    fn pending_queue_completion_recipients_read_under_rollback_reader_lock() {
        let db_path = unique_temp_path("completion-recipients-reader-lock");
        let store = RetainedQueueStore::new(db_path.clone());
        for (id, category) in [
            ("second", "queue-completion"),
            ("first", "queue-completion"),
            ("delivered", "queue-completion"),
            ("other", "other"),
        ] {
            store
                .enqueue_message_once_with_metadata(
                    id,
                    "target",
                    id,
                    "sequential",
                    QueueMessageMetadata {
                        message_category: Some(category.to_owned()),
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        let reader = Connection::open(&db_path).unwrap();
        reader
            .execute_batch(
                "UPDATE message_queue SET queued_at = '2026-11-01T00:00:00Z';
             UPDATE message_queue SET delivered_at = queued_at WHERE id = 'delivered';
             PRAGMA journal_mode = DELETE;
             BEGIN;
             SELECT * FROM message_queue;",
            )
            .unwrap();
        // Changing journal mode or initializing schemas here would require a
        // lock that this open read transaction deliberately prevents (#2627).
        assert_eq!(
            store.pending_queue_completion_recipients().unwrap(),
            vec![
                ("first".to_owned(), "target".to_owned()),
                ("second".to_owned(), "target".to_owned()),
            ]
        );
        let mode: String = reader
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
        reader.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn pending_category_targets_are_distinct_and_ordered_by_oldest_message() {
        let db_path = unique_temp_path("pending-category-targets");
        let store = RetainedQueueStore::new(db_path);
        for (id, target, category) in [
            ("completion-1", "target-b", "queue-completion"),
            ("completion-2", "target-a", "queue-completion"),
            ("completion-3", "target-b", "queue-completion"),
            ("other-1", "target-c", "other"),
        ] {
            store
                .enqueue_message_once_with_metadata(
                    id,
                    target,
                    id,
                    "sequential",
                    QueueMessageMetadata {
                        message_category: Some(category.to_owned()),
                        ..QueueMessageMetadata::default()
                    },
                )
                .unwrap();
        }

        assert_eq!(
            store
                .pending_target_session_ids_by_category("queue-completion")
                .unwrap(),
            vec!["target-b", "target-a"]
        );
        assert_eq!(
            store
                .pending_target_session_ids_by_category("other")
                .unwrap(),
            vec!["target-c"]
        );
    }

    #[test]
    fn one_shot_reminder_claim_is_atomic_and_exactly_once() {
        let db_path = unique_temp_path("scheduled-reminder-once");
        let store = RetainedQueueStore::new(db_path.clone());
        let reminder = store
            .schedule_reminder("agent-1", 60, "Check the gate", None)
            .unwrap();
        let now = OffsetDateTime::now_utc();
        Connection::open(&db_path)
            .unwrap()
            .execute(
                "UPDATE scheduled_reminders SET fire_at = ?2 WHERE id = ?1",
                params![
                    reminder.id,
                    (now - Duration::seconds(1)).format(&Rfc3339).unwrap()
                ],
            )
            .unwrap();

        assert_eq!(store.due_scheduled_reminders(now).unwrap().len(), 1);
        let delivery = store
            .claim_due_scheduled_reminder(&reminder.id, now)
            .unwrap()
            .unwrap();
        assert_eq!(delivery.reminder.id, reminder.id);
        assert!(store
            .claim_due_scheduled_reminder(&reminder.id, now)
            .unwrap()
            .is_none());

        let pending = store.pending_messages_for_target("agent-1", 10).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].delivery_mode, "urgent");
        assert_eq!(
            pending[0].message_category.as_deref(),
            Some("scheduled_reminder")
        );
        assert_eq!(
            pending[0].text,
            format!("[sm] Scheduled reminder: ({})\nCheck the gate", reminder.id)
        );
        let persisted = scheduled_reminder_conn(&Connection::open(&db_path).unwrap(), &reminder.id)
            .unwrap()
            .unwrap();
        assert!(persisted.fired);
        assert!(!persisted.is_active);
    }

    #[test]
    fn new_reminder_timestamps_remain_python_rollback_compatible() {
        let db_path = unique_temp_path("scheduled-reminder-python-time");
        let store = RetainedQueueStore::new(db_path);
        let reminder = store
            .schedule_reminder("agent-python", 60, "Rollback safely", None)
            .unwrap();

        assert!(parse_python_naive_datetime(&reminder.fire_at).is_some());
        assert!(OffsetDateTime::parse(&reminder.fire_at, &Rfc3339).is_err());
        assert!(!reminder.fire_at.ends_with('Z'));
    }

    #[test]
    fn local_naive_conversion_works_in_multiple_threads() {
        let now = OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
        let expected = local_now_naive(now).unwrap();
        let conversions = (0..8)
            .map(|_| std::thread::spawn(move || local_now_naive(now)))
            .collect::<Vec<_>>();

        for conversion in conversions {
            assert_eq!(conversion.join().unwrap(), Some(expected));
        }
    }

    #[test]
    fn recurring_reminder_advances_from_fire_time_and_can_be_cancelled() {
        let db_path = unique_temp_path("scheduled-reminder-recurring");
        let store = RetainedQueueStore::new(db_path.clone());
        let reminder = store
            .schedule_reminder("agent-2", 17, "Inspect queues", Some(17))
            .unwrap();
        let now = OffsetDateTime::now_utc();
        Connection::open(&db_path)
            .unwrap()
            .execute(
                "UPDATE scheduled_reminders SET fire_at = ?2 WHERE id = ?1",
                params![
                    reminder.id,
                    (now - Duration::seconds(1)).format(&Rfc3339).unwrap()
                ],
            )
            .unwrap();

        store
            .claim_due_scheduled_reminder(&reminder.id, now)
            .unwrap()
            .unwrap();
        let persisted = scheduled_reminder_conn(&Connection::open(&db_path).unwrap(), &reminder.id)
            .unwrap()
            .unwrap();
        assert!(persisted.is_active);
        assert!(!persisted.fired);
        assert_eq!(persisted.recurring_interval_seconds, Some(17));
        assert_eq!(
            parse_python_naive_datetime(&persisted.fire_at).unwrap(),
            local_now_naive(now + Duration::seconds(17)).unwrap()
        );
        let pending = store.pending_messages_for_target("agent-2", 10).unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending[0]
            .text
            .ends_with(&format!("[sm] Cancel: sm remind cancel {}", reminder.id)));

        let cancelled = store
            .cancel_scheduled_reminder(&reminder.id)
            .unwrap()
            .unwrap();
        assert!(cancelled.is_active);
        assert!(store
            .due_scheduled_reminders(now + Duration::minutes(1))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn reminder_intervals_outside_timestamp_range_are_rejected_without_writes() {
        let db_path = unique_temp_path("scheduled-reminder-range");
        let store = RetainedQueueStore::new(db_path.clone());
        store.ensure_schema().unwrap();

        let error = store
            .schedule_reminder("agent-range", 1, "Never persist", Some(i64::MAX as u64))
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("outside the supported timestamp range"));

        let conn = Connection::open(db_path).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM scheduled_reminders", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn invalid_persisted_recurring_interval_rolls_back_delivery() {
        let db_path = unique_temp_path("scheduled-reminder-invalid-recurring");
        let store = RetainedQueueStore::new(db_path.clone());
        let reminder = store
            .schedule_reminder("agent-invalid", 60, "Do not deliver", Some(60))
            .unwrap();
        let now = OffsetDateTime::now_utc();
        Connection::open(&db_path)
            .unwrap()
            .execute(
                r#"
                UPDATE scheduled_reminders
                SET fire_at = ?2, recurring_interval_seconds = ?3
                WHERE id = ?1
                "#,
                params![
                    reminder.id,
                    (now - Duration::seconds(1)).format(&Rfc3339).unwrap(),
                    i64::MAX
                ],
            )
            .unwrap();

        assert!(store
            .claim_due_scheduled_reminder(&reminder.id, now)
            .is_err());
        assert!(store
            .pending_messages_for_target("agent-invalid", 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn reminder_claim_rolls_back_queue_insert_when_schedule_update_fails() {
        let db_path = unique_temp_path("scheduled-reminder-rollback");
        let store = RetainedQueueStore::new(db_path.clone());
        let reminder = store
            .schedule_reminder("agent-3", 30, "Do not split state", None)
            .unwrap();
        let now = OffsetDateTime::now_utc();
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE scheduled_reminders SET fire_at = ?2 WHERE id = ?1",
            params![
                reminder.id,
                (now - Duration::seconds(1)).format(&Rfc3339).unwrap()
            ],
        )
        .unwrap();
        conn.execute_batch(
            r#"
            CREATE TRIGGER reject_scheduled_reminder_update
            BEFORE UPDATE ON scheduled_reminders
            BEGIN
                SELECT RAISE(ABORT, 'forced reminder update failure');
            END;
            "#,
        )
        .unwrap();
        drop(conn);

        assert!(store
            .claim_due_scheduled_reminder(&reminder.id, now)
            .is_err());
        assert!(store
            .pending_messages_for_target("agent-3", 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn due_reminders_accept_legacy_python_local_timestamps() {
        let db_path = unique_temp_path("scheduled-reminder-legacy-time");
        let store = RetainedQueueStore::new(db_path.clone());
        store.ensure_schema().unwrap();
        let now = OffsetDateTime::now_utc();
        let local_past = local_now_naive(now).unwrap() - Duration::seconds(1);
        let fire_at = python_naive_timestamp(local_past);
        Connection::open(&db_path)
            .unwrap()
            .execute(
                r#"
                INSERT INTO scheduled_reminders
                    (id, target_session_id, message, fire_at, fired, is_active)
                VALUES ('legacy-reminder', 'agent-4', 'legacy', ?1, 0, 1)
                "#,
                params![fire_at],
            )
            .unwrap();

        let due = store.due_scheduled_reminders(now).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, "legacy-reminder");
    }

    #[test]
    fn scheduled_reminder_schema_migrates_before_creating_active_index() {
        let db_path = unique_temp_path("scheduled-reminder-legacy-schema");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE scheduled_reminders (
                id TEXT PRIMARY KEY,
                target_session_id TEXT NOT NULL,
                message TEXT NOT NULL,
                fire_at TIMESTAMP NOT NULL,
                task_type TEXT DEFAULT 'reminder',
                fired INTEGER DEFAULT 0
            );
            INSERT INTO scheduled_reminders
                (id, target_session_id, message, fire_at, fired)
            VALUES
                ('legacy-schema', 'agent-5', 'migrate me', '2099-01-01T00:00:00', 0);
            INSERT INTO scheduled_reminders
                (id, target_session_id, message, fire_at, fired)
            VALUES
                ('legacy-fired', 'agent-5', 'already fired', '2020-01-01T00:00:00', 1);
            "#,
        )
        .unwrap();
        drop(conn);

        let store = RetainedQueueStore::new(db_path.clone());
        store.ensure_schema().unwrap();

        let conn = Connection::open(db_path).unwrap();
        let columns = conn
            .prepare("PRAGMA table_info(scheduled_reminders)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert!(columns.iter().any(|column| column == "is_active"));
        assert!(columns
            .iter()
            .any(|column| column == "recurring_interval_seconds"));
        let is_active: i64 = conn
            .query_row(
                "SELECT is_active FROM scheduled_reminders WHERE id = 'legacy-schema'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(is_active, 1);
        let fired_is_active: i64 = conn
            .query_row(
                "SELECT is_active FROM scheduled_reminders WHERE id = 'legacy-fired'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(fired_is_active, 0);
    }

    #[test]
    fn pending_messages_skip_and_delete_expired_timeouts() {
        let db_path = unique_temp_path("queue-expiry");
        let store = RetainedQueueStore::new(db_path.clone());
        store.ensure_schema().unwrap();
        let now_utc = OffsetDateTime::now_utc();
        let now_local = local_now_naive(now_utc).unwrap();
        let expired_naive = python_naive_timestamp(now_local - Duration::seconds(5));
        let future_naive = python_naive_timestamp(now_local + Duration::minutes(5));
        let expired_rfc3339 = (now_utc - Duration::seconds(5)).format(&Rfc3339).unwrap();
        let queued_at = now_rfc3339();
        let conn = Connection::open(&db_path).unwrap();
        for (id, text, timeout_at) in [
            (
                "expired-naive",
                "expired naive",
                Some(expired_naive.as_str()),
            ),
            (
                "expired-rfc3339",
                "expired rfc3339",
                Some(expired_rfc3339.as_str()),
            ),
            ("future-naive", "future naive", Some(future_naive.as_str())),
            ("no-timeout", "no timeout", None),
        ] {
            conn.execute(
                r#"
                INSERT INTO message_queue
                    (id, target_session_id, text, delivery_mode, from_sm_send, queued_at, timeout_at)
                VALUES
                    (?1, 'child001', ?2, 'sequential', 1, ?3, ?4)
                "#,
                params![id, text, queued_at, timeout_at],
            )
            .unwrap();
        }

        let pending = store.pending_messages_for_target("child001", 10).unwrap();
        let pending_texts = pending
            .iter()
            .map(|message| message.text.as_str())
            .collect::<Vec<_>>();
        assert_eq!(pending_texts, vec!["future naive", "no timeout"]);
        let expired_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM message_queue WHERE id IN ('expired-naive', 'expired-rfc3339')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(expired_count, 0);
    }

    #[test]
    fn queue_job_timeout_treats_python_naive_started_at_as_local_time() {
        let now_utc = OffsetDateTime::now_utc();
        let now_local = local_now_naive(now_utc).unwrap();
        let recent_started_at = python_naive_timestamp(now_local - Duration::seconds(30));
        let old_started_at = python_naive_timestamp(now_local - Duration::seconds(300));
        let mut job = QueueJobRuntimeRecord {
            near_idle_since: None,
            stop_grace_seconds: None,
            stop_requested_at: None,
            stop_signal: None,
            stop_escaped_pids: Vec::new(),
            local_agent_id: None,
            local_binding_json: None,
            owner: None,
            label: "friendly-job".into(),
            id: "job-naive-timeout".to_owned(),
            job_type: "tests".to_owned(),
            state: "running".to_owned(),
            notify_session_id: None,
            queued_at: recent_started_at.clone(),
            started_at: Some(recent_started_at),
            finished_at: None,
            holding_reason: None,
            wrapper_path: None,
            log_path: None,
            exit_code_path: None,
            timeout_seconds: 120,
            max_wait_seconds: DEFAULT_QUEUE_MAX_WAIT_SECONDS,
            cpu_percent: None,
            gpu_percent: None,
            memory_bytes: None,
            pid: None,
            process_group_id: None,
            exit_code: None,
            completion_notified_at: None,
            termination_detail_json: None,
            revived_at: None,
            process_limit: None,
            peak_process_count: None,
            owner_forced_at: None,
            lane_rank: i64::MAX,
            argv_json: None,
            rank_tickets: None,
        };

        assert!(!queue_job_timed_out_at(&job, now_utc));
        job.started_at = Some(old_started_at);
        assert!(queue_job_timed_out_at(&job, now_utc));
    }

    fn unique_temp_path(label: &str) -> PathBuf {
        let mut path = env::temp_dir();
        path.push(format!(
            "sm-rust-queue-{label}-{}-{}",
            std::process::id(),
            TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        path
    }

    fn python_naive_timestamp(value: PrimitiveDateTime) -> String {
        value
            .format(format_description!(
                "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:6]"
            ))
            .unwrap()
    }

    fn queued_sm_send(text: &str, queued_at: Option<&str>) -> PendingMessage {
        PendingMessage {
            id: "msg-1224".into(),
            target_session_id: "recipient".into(),
            text: text.into(),
            delivery_mode: "sequential".into(),
            has_delivery_side_effects: false,
            sender_session_id: Some("orch1234".into()),
            sender_name: Some("orchestrator".into()),
            from_sm_send: true,
            notify_on_delivery: false,
            notify_after_seconds: None,
            notify_on_stop: false,
            remind_soft_threshold: None,
            remind_hard_threshold: None,
            remind_cancel_on_reply_session_id: None,
            parent_session_id: None,
            message_category: None,
            response_relay_source: Some("sm-send".into()),
            queued_at: queued_at.map(str::to_owned),
        }
    }

    #[test]
    fn delayed_sm_send_header_carries_send_time_and_delay() {
        let now = OffsetDateTime::parse("2026-09-24T21:19:40Z", &Rfc3339).unwrap();
        let message = queued_sm_send(
            "[Input from: orchestrator (orch1234) via sm send]\nI am the seated orchestrator.\nProceed.",
            Some("2026-09-24T21:02:11Z"),
        );
        assert_eq!(
            message.delivery_text(now),
            "[Input from: orchestrator (orch1234) via sm send \u{b7} sent 21:02:11 UTC, \
             delivered 17m later; sender state may have changed since]\n\
             I am the seated orchestrator.\nProceed."
        );
    }

    #[test]
    fn delayed_sm_send_stamp_scales_and_covers_headerless_messages() {
        let now = OffsetDateTime::parse("2026-09-24T21:00:00Z", &Rfc3339).unwrap();
        let header_only = queued_sm_send(
            "[Input from: orchestrator (orch1234) via sm send]",
            Some("2026-09-24T07:55:00-07:00"),
        );
        assert_eq!(
            header_only.delivery_text(now),
            "[Input from: orchestrator (orch1234) via sm send \u{b7} sent 14:55:00 UTC, \
             delivered 6h 5m later; sender state may have changed since]"
        );
        let headerless = queued_sm_send("owner note", Some("2026-09-21T20:00:00Z"));
        assert_eq!(
            headerless.delivery_text(now),
            "[sm send \u{b7} sent 20:00:00 UTC, delivered 3d 1h later; \
             sender state may have changed since]\nowner note"
        );
    }

    #[test]
    fn prompt_non_sm_send_and_unparseable_messages_go_out_as_stored() {
        let now = OffsetDateTime::parse("2026-09-24T21:00:00Z", &Rfc3339).unwrap();
        let text = "[Input from: orchestrator (orch1234) via sm send]\nhello";
        let just_under = queued_sm_send(text, Some("2026-09-24T20:59:01Z"));
        assert_eq!(just_under.delivery_text(now), text);
        let at_threshold = queued_sm_send(text, Some("2026-09-24T20:59:00Z"));
        assert!(at_threshold
            .delivery_text(now)
            .contains("delivered 1m later"));
        let system = PendingMessage {
            from_sm_send: false,
            ..queued_sm_send(text, Some("2026-09-24T20:00:00Z"))
        };
        assert_eq!(system.delivery_text(now), text);
        assert_eq!(queued_sm_send(text, None).delivery_text(now), text);
        // Legacy naive local timestamps have no trustworthy offset.
        let legacy = queued_sm_send(text, Some("2026-09-24T13:00:00.000000"));
        assert_eq!(legacy.delivery_text(now), text);
    }

    // -----------------------------------------------------------------------
    // sm board: queue order by lane (spec appendix H, ticket #1682).

    fn claim(
        session: &str,
        repo: &str,
        number: i64,
        kind: &str,
        worktree: Option<&str>,
    ) -> crate::work_claims::WorkClaim {
        crate::work_claims::WorkClaim {
            id: format!("{session}-{number}"),
            repo: repo.into(),
            number,
            kind: kind.into(),
            session_id: session.into(),
            session_name: None,
            parent_session_id: None,
            source: "explicit".into(),
            worktree_path: worktree.map(Into::into),
            branch: None,
            claimed_at: "2026-09-29T10:00:00Z".into(),
            ended_at: None,
            end_reason: None,
            ended_by_session_id: None,
            nudged_idle_at: None,
            managed_worktree: false,
            base_sha: None,
            reserved_at: None,
            check_b_due_at: None,
        }
    }

    #[test]
    fn rank_tickets_requester_parent_cwd_none() {
        let root = unique_temp_path("rank-tickets");
        let deep = root.join("wt-1654").join("target");
        fs::create_dir_all(&deep).unwrap();
        let root = root.canonicalize().unwrap();
        let wt_outer = root.to_string_lossy().into_owned();
        let wt_inner = root.join("wt-1654").to_string_lossy().into_owned();
        let claims = vec![
            claim("eng", "acme/widgets", 1654, "ticket", None),
            claim("eng", "acme/widgets", 1700, "pr", None),
            claim("outer", "acme/widgets", 1500, "ticket", Some(&wt_outer)),
            claim("inner", "acme/widgets", 1654, "ticket", Some(&wt_inner)),
        ];
        let parents = BTreeMap::from([
            ("helper", "eng"),
            ("h1", "h2"),
            ("h2", "h3"),
            ("h3", "h4"),
            ("h4", "h5"),
            ("h5", "h6"),
            ("h6", "h7"),
            ("h7", "h8"),
            ("h8", "eng"),
            ("far", "h1"),
        ]);
        let parent_of = |id: &str| parents.get(id).map(|p| (*p).to_owned());
        let pr_tickets = |repo: &str, pr: i64| {
            if repo == "acme/widgets" && pr == 1700 {
                vec![1653]
            } else {
                Vec::new()
            }
        };
        let tickets = |requester: Option<&str>, cwd: &Path| {
            queue_rank_tickets(requester, cwd, &claims, &parent_of, &pr_tickets)
        };
        let eng = Some(vec![
            ("acme/widgets".to_owned(), 1653),
            ("acme/widgets".to_owned(), 1654),
        ]);
        let elsewhere = Path::new("/nowhere");
        // The requester's own claims, a PR claim through its closing link.
        assert_eq!(tickets(Some("eng"), elsewhere), eng);
        // A helper counts through its parent; eight hops up still counts.
        assert_eq!(tickets(Some("helper"), elsewhere), eng);
        assert_eq!(tickets(Some("h1"), elsewhere), eng);
        // Nine hops is too far, and the cwd matches nothing.
        assert_eq!(tickets(Some("far"), elsewhere), None);
        // The deepest worktree holding the cwd wins.
        assert_eq!(
            tickets(Some("stranger"), &deep.canonicalize().unwrap()),
            Some(vec![("acme/widgets".to_owned(), 1654)])
        );
        assert_eq!(
            tickets(None, &root),
            Some(vec![("acme/widgets".to_owned(), 1500)])
        );
        assert_eq!(tickets(None, elsewhere), None);
        fs::remove_dir_all(root).unwrap();
    }

    /// A claims database whose board ranks `acme/widgets#N` at `rank`.
    fn board_ranks(state_dir: &Path, ranks: &[(i64, i64)]) -> PathBuf {
        let db = state_dir.join("message_queue.db");
        let store = crate::board::BoardStore::new(db.clone());
        store.ensure_schema().unwrap();
        set_board_ranks(&db, ranks);
        db
    }

    fn set_board_ranks(db: &Path, ranks: &[(i64, i64)]) {
        let conn = Connection::open(db).unwrap();
        conn.execute_batch("DELETE FROM board_ticket_ranks; DELETE FROM board_lanes;")
            .unwrap();
        for (number, rank) in ranks {
            conn.execute(
                "INSERT INTO board_lanes (id, goal_repo, goal_number, rank, added_at, added_by, added_by_name)
                 VALUES (?1, 'acme/widgets', ?1, ?2, '2026-09-29T00:00:00Z', 'owner', 'Owner')",
                params![number, rank],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO board_ticket_ranks (repo, number, rank, lane_id)
                 VALUES ('acme/widgets', ?1, ?2, ?1)",
                params![number, rank],
            )
            .unwrap();
        }
    }

    fn ranked_job(
        state_dir: &Path,
        job_type: &str,
        label: &str,
        ticket: Option<i64>,
        queued_at: &str,
    ) -> QueueJobRecord {
        let perf = job_type == "perf";
        let job = RetainedQueueStore::create_queue_job_in_state_dir(
            state_dir,
            CreateQueueJob {
                local_submitter: None,
                job_type: job_type.into(),
                label: label.into(),
                requester_session_id: Some("requester".into()),
                notify_session_id: "notify".into(),
                cwd: "/tmp".into(),
                argv: Some(vec!["true".into()]),
                script: None,
                env: BTreeMap::new(),
                timeout_seconds: 600,
                cpu_percent: perf.then_some(50),
                gpu_percent: perf.then_some(0),
                memory_bytes: perf.then_some(1024),
                rank_tickets: ticket.map(|number| vec![("acme/widgets".to_owned(), number)]),
            },
        )
        .unwrap();
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        conn.execute(
            "UPDATE queue_jobs SET queued_at = ?2 WHERE id = ?1",
            params![job.id, queued_at],
        )
        .unwrap();
        job
    }

    fn next_job(state_dir: &Path, claims_db: &Path) -> Option<String> {
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        let ranks = queue_ticket_ranks(claims_db);
        let jobs =
            ranked_queue_job_runtime_records_conn(&conn, &ranks, QueueAdmissionPolicy::default())
                .unwrap();
        let mut summary = QueueAdmissionSummary::default();
        next_admissible_queue_job_id_conn(
            &conn,
            &jobs,
            QueueAdmissionPolicy::default(),
            &mut summary,
        )
        .unwrap()
    }

    #[test]
    fn admission_orders_by_lane_rank_within_type() {
        // The memo's example: a side experiment, a lane-2 job, a lane-1 job.
        let state_dir = unique_temp_path("queue-lane-order");
        let claims_db = board_ranks(&state_dir, &[(1775, 1), (1654, 2)]);
        let side = ranked_job(&state_dir, "tests", "side", None, "2026-09-29T09:40:00Z");
        let lane2 = ranked_job(
            &state_dir,
            "tests",
            "1654",
            Some(1654),
            "2026-09-29T09:50:00Z",
        );
        let lane1 = ranked_job(
            &state_dir,
            "tests",
            "1775",
            Some(1775),
            "2026-09-29T09:58:00Z",
        );
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        let jobs = list_queue_jobs_conn(&conn, QueueJobFilters::default()).unwrap();
        let ranks = queue_ticket_ranks(&claims_db);
        assert_eq!(
            pending_queue_job_consideration_order(&jobs, &ranks),
            vec![lane1.id.clone(), lane2.id.clone(), side.id.clone()]
        );
        assert_eq!(next_job(&state_dir, &claims_db), Some(lane1.id.clone()));
        // With no board, arrival order.
        assert_eq!(
            next_job(&state_dir, &state_dir.join("none.db")),
            Some(side.id.clone())
        );
        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn unranked_after_ranked() {
        let state_dir = unique_temp_path("queue-unranked");
        let claims_db = board_ranks(&state_dir, &[(1654, 3)]);
        let unranked = ranked_job(&state_dir, "tests", "side", None, "2026-09-29T09:00:00Z");
        // A ticket in no active lane ranks as none.
        let off_board = ranked_job(&state_dir, "tests", "off", Some(42), "2026-09-29T09:01:00Z");
        let ranked = ranked_job(
            &state_dir,
            "tests",
            "1654",
            Some(1654),
            "2026-09-29T09:59:00Z",
        );
        let conn = open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap();
        let jobs = list_queue_jobs_conn(&conn, QueueJobFilters::default()).unwrap();
        assert_eq!(
            pending_queue_job_consideration_order(&jobs, &queue_ticket_ranks(&claims_db)),
            vec![ranked.id.clone(), unranked.id.clone(), off_board.id.clone()]
        );
        drop(conn);
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn reorder_applies_to_pending() {
        let state_dir = unique_temp_path("queue-lane-reorder");
        let claims_db = board_ranks(&state_dir, &[(1775, 1), (1654, 2)]);
        let a = ranked_job(
            &state_dir,
            "tests",
            "1775",
            Some(1775),
            "2026-09-29T09:00:00Z",
        );
        let b = ranked_job(
            &state_dir,
            "tests",
            "1654",
            Some(1654),
            "2026-09-29T09:30:00Z",
        );
        assert_eq!(next_job(&state_dir, &claims_db), Some(a.id.clone()));
        set_board_ranks(&claims_db, &[(1775, 2), (1654, 1)]);
        assert_eq!(next_job(&state_dir, &claims_db), Some(b.id.clone()));
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn rank_tickets_fixed_after_claim_change() {
        // The job's tickets are stored at submit; no claim is consulted later,
        // so the stored tickets alone rank it.
        let state_dir = unique_temp_path("queue-lane-fixed");
        let claims_db = board_ranks(&state_dir, &[(1654, 1)]);
        let early = ranked_job(&state_dir, "tests", "side", None, "2026-09-29T09:00:00Z");
        let job = ranked_job(
            &state_dir,
            "tests",
            "1654",
            Some(1654),
            "2026-09-29T09:30:00Z",
        );
        let stored = get_queue_job_conn(
            &open_queue_jobs_connection(&state_dir.join("queue_runner.db")).unwrap(),
            &job.id,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            stored.rank_tickets,
            Some(vec![("acme/widgets".to_owned(), 1654)])
        );
        assert_eq!(next_job(&state_dir, &claims_db), Some(job.id.clone()));
        // The lane ends: arrival order again.
        set_board_ranks(&claims_db, &[]);
        assert_eq!(next_job(&state_dir, &claims_db), Some(early.id.clone()));
        fs::remove_dir_all(state_dir).unwrap();
    }

    #[test]
    fn perf_candidate_by_lane_rank() {
        const GIB: i64 = 1024 * 1024 * 1024;
        TEST_HOST_MEMORY.with(|host| host.set(Some((256 * GIB, 200 * GIB))));
        let state_dir = unique_temp_path("queue-lane-perf");
        let claims_db = board_ranks(&state_dir, &[(1775, 1), (1654, 2)]);
        let _old = ranked_job(
            &state_dir,
            "perf",
            "1654",
            Some(1654),
            "2026-09-29T09:00:00Z",
        );
        let top = ranked_job(
            &state_dir,
            "perf",
            "1775",
            Some(1775),
            "2026-09-29T09:30:00Z",
        );
        assert_eq!(next_job(&state_dir, &claims_db), Some(top.id.clone()));
        TEST_HOST_MEMORY.with(|host| host.set(None));
        fs::remove_dir_all(state_dir).unwrap();
    }
}

#[cfg(test)]
mod review_queue_tests {
    use super::*;

    #[test]
    fn reviews_have_independent_slots_and_perf_waits_for_them() {
        let conn = Connection::open_in_memory().unwrap();
        init_queue_jobs_schema(&conn).unwrap();
        for (id, kind, state) in [
            ("test", "tests", "running"),
            ("r1", "review", "running"),
            ("r2", "review", "pending"),
            ("r3", "review", "pending"),
        ] {
            conn.execute("INSERT INTO queue_jobs(id,type,label,cwd,env_json,timeout_seconds,state,queued_at,notify_session_id) VALUES(?1,?2,?1,'/tmp','{}',2700,?3,'2026-09-30T00:00:00Z','')",params![id,kind,state]).unwrap();
        }
        let jobs = list_queue_job_runtime_records_conn(&conn).unwrap();
        let policy = QueueAdmissionPolicy {
            max_running_jobs: 1,
            review_max_concurrent: 2,
            ..QueueAdmissionPolicy::default()
        };
        assert_eq!(running_queue_job_count(&jobs, None), 1);
        assert_eq!(
            next_admissible_queue_job_id_conn(
                &conn,
                &jobs,
                policy,
                &mut QueueAdmissionSummary::default()
            )
            .unwrap()
            .as_deref(),
            Some("r2")
        );
        assert_eq!(queue_job_wait_remaining_seconds(&jobs[2]), None);
        conn.execute("UPDATE queue_jobs SET state='running' WHERE id='r2'", [])
            .unwrap();
        let jobs = list_queue_job_runtime_records_conn(&conn).unwrap();
        assert_eq!(
            next_admissible_queue_job_id_conn(
                &conn,
                &jobs,
                policy,
                &mut QueueAdmissionSummary::default()
            )
            .unwrap(),
            None
        );
        conn.execute(
            "UPDATE queue_jobs SET state='succeeded' WHERE type='tests'",
            [],
        )
        .unwrap();
        let jobs = list_queue_job_runtime_records_conn(&conn).unwrap();
        // Perf cannot start merely because reviews are outside max_running.
        assert!(jobs
            .iter()
            .any(|j| j.job_type == "review" && j.state == "running"));
        assert_eq!(running_queue_job_count(&jobs, None), 0);
        assert!(perf_has_finite_blockers(&jobs));
    }

    #[test]
    fn owned_job_terminal_hook_never_sends_an_agent_queue_wake() {
        let conn = Connection::open_in_memory().unwrap();
        init_queue_jobs_schema(&conn).unwrap();
        conn.execute("INSERT INTO queue_jobs(id,type,label,cwd,env_json,timeout_seconds,state,queued_at,notify_session_id,owner) VALUES('r','review','r','/tmp','{}',2700,'succeeded','2026-09-30T00:00:00Z','author','review_request:request:0')",[]).unwrap();
        let job = get_queue_job_runtime_conn(&conn, "r").unwrap().unwrap();
        // No message DB was supplied; an ordinary agent wake would stay owed.
        assert!(queue_job_completion_notified_at(
            &job,
            "succeeded",
            Some(0),
            "2026-09-30T00:01:00Z",
            None,
            None
        )
        .unwrap()
        .is_some());
    }
}

/// What keeps a yielded local model from reloading on the queue's side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModelReloadBlock {
    None,
    /// A perf job is running or waiting to run: it owns the machine, so the
    /// reload hold restarts and a waiting job is not delayed by a model load.
    PerfJob,
    /// A queued job with a memory budget is held for memory: it was waiting
    /// first, so the reload hold restarts rather than take that memory (sm#2515).
    QueuedJob,
    /// A perf or tests job finished moments ago. The load waits for the
    /// cooldown to end, but the free-memory hold keeps running.
    Cooldown,
}

pub(crate) fn model_reload_block(
    state_dir: &Path,
    captured: QueueAdmissionPolicy,
) -> Result<ModelReloadBlock> {
    let path = state_dir.join("queue_runner.db");
    if !path.exists() {
        return Ok(ModelReloadBlock::None);
    }
    let conn = open_queue_jobs_connection(&path)?;
    model_reload_block_conn(&conn, live_admission_policy(state_dir, captured))
}

pub(crate) fn model_reload_block_conn(
    conn: &Connection,
    policy: QueueAdmissionPolicy,
) -> Result<ModelReloadBlock> {
    let jobs = list_queue_job_runtime_records_recent_conn(conn, &runtime_finished_since(policy))?;
    let perf_waiting = jobs
        .iter()
        .any(|job| job.job_type == "perf" && job.state == "pending");
    let memory_waiting = jobs.iter().any(|job| {
        job.state == "pending"
            && job.holding_reason.as_deref() == Some("memory_pressure")
            && job.memory_bytes.is_some_and(|budget| budget > 0)
    });
    Ok(
        if running_queue_job_count(&jobs, Some("perf")) > 0 || perf_waiting {
            ModelReloadBlock::PerfJob
        } else if memory_waiting {
            ModelReloadBlock::QueuedJob
        } else if perf_cooldown_active(&jobs, policy) {
            ModelReloadBlock::Cooldown
        } else {
            ModelReloadBlock::None
        },
    )
}

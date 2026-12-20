//! Owner docs (sm#1447): pointers to agent-written docs that live in git.
//!
//! sm stores `(repo, path, pr, commit)` pointers and derived read state; file
//! bytes always come from GitHub at a pinned commit and are cached on disk by
//! commit SHA, which never needs invalidating. See `specs/1447_owner_docs.md`.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime},
};

use anyhow::{bail, Context, Result};
use rand_core::{OsRng, RngCore};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Row};
use serde::Serialize;
use sha1::{Digest, Sha1};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

mod share_drafts;
pub use share_drafts::SentComment;
mod shares;
pub use shares::*;

/// Unused cache entries older than this are pruned.
pub const DOC_CACHE_MAX_IDLE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OwnerDoc {
    pub id: String,
    pub repo: String,
    pub path: String,
    pub pr_number: Option<i64>,
    pub author_session_id: String,
    pub author_session_name: Option<String>,
    pub title: String,
    pub note: Option<String>,
    pub retracted_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OwnerDocPublish {
    pub id: i64,
    pub doc_id: String,
    pub commit_sha: String,
    pub blob_sha: String,
    pub session_id: String,
    pub review_requested: bool,
    pub published_at: String,
    /// The repo's main checkout on the owner's machine, as the publishing
    /// CLI saw it (sm#1580): where Assign starts a new agent.
    pub checkout_root: Option<String>,
    /// Set by No review needed: the owner cleared this review request.
    pub review_dismissed_at: Option<String>,
    pub pr_number: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerDocState {
    New,
    Updated,
    ReviewRequested,
    Reviewed,
    Read,
}

impl OwnerDocState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Updated => "updated",
            Self::ReviewRequested => "review_requested",
            Self::Reviewed => "reviewed",
            Self::Read => "read",
        }
    }

    /// Unread or awaiting the owner: what the `sm watch` marker counts.
    pub fn needs_owner(self) -> bool {
        matches!(self, Self::New | Self::Updated | Self::ReviewRequested)
    }
}

/// A doc with its latest publish and derived state, as lists show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OwnerDocSummary {
    #[serde(flatten)]
    pub doc: OwnerDoc,
    pub state: OwnerDocState,
    pub latest_commit_sha: String,
    pub latest_blob_sha: String,
    pub published_at: String,
    pub publish_count: usize,
    /// Every session that published a revision, even after review ownership moves.
    #[serde(skip)]
    pub publisher_ids: BTreeSet<String>,
    /// The latest posted review reached no session (its author was retired
    /// with no parent to take it) and no revision was published after it.
    pub review_undelivered: bool,
    /// Active shares with outside reviewers (sm#2865 D4).
    pub shared_with: usize,
}

/// What the Inbox needs about a doc beyond its summary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocInboxFacts {
    pub latest_session_id: String,
    /// `approve`, `changes_requested` or `comment`.
    pub latest_verdict: Option<String>,
    pub latest_review_at: Option<String>,
    /// Posted reviews.
    pub review_count: usize,
}

/// A comment the owner is writing, anchored to a revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OwnerDocDraft {
    pub id: String,
    pub doc_id: String,
    pub commit_sha: String,
    /// Source line in the file at `commit_sha`; `None` is not placeable.
    pub line: Option<i64>,
    pub quote: String,
    pub body: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerDocVerdict {
    Approve,
    ChangesRequested,
    Comment,
}

impl OwnerDocVerdict {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "approve" => Some(Self::Approve),
            "changes_requested" => Some(Self::ChangesRequested),
            "comment" => Some(Self::Comment),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::ChangesRequested => "changes_requested",
            Self::Comment => "comment",
        }
    }

    /// The first line of the GitHub review body.
    pub fn body_header(self) -> &'static str {
        match self {
            Self::Approve => "**Verdict: Approved**",
            Self::ChangesRequested => "**Verdict: Changes requested**",
            Self::Comment => "**Verdict: Comments**",
        }
    }

    /// How the wake message names the verdict.
    pub fn wake_label(self) -> &'static str {
        match self {
            Self::Approve => "approved",
            Self::ChangesRequested => "changes requested",
            Self::Comment => "comments",
        }
    }

    /// How a shared reviewer's verdict reads (appendix G1): never
    /// "Approved", which is only the owner's word.
    pub fn reviewer_label(self) -> &'static str {
        match self {
            Self::Approve => "Looks good",
            Self::ChangesRequested => "Needs changes",
            Self::Comment => "Comments only",
        }
    }
}

/// One `POST /docs/{id}/review` submission, keyed by the client's
/// `submission_id`. `status` is `queued` (saved, not yet sent to GitHub),
/// `submitting`, `posted` or `failed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OwnerDocReview {
    pub id: String,
    pub status: String,
    pub pending_review_node_id: Option<String>,
    pub doc_id: String,
    pub commit_sha: String,
    pub blob_sha: String,
    pub verdict: String,
    pub body: Option<String>,
    pub line_comment_count: i64,
    pub file_comment_count: i64,
    pub github_review_id: Option<i64>,
    pub github_review_url: Option<String>,
    pub submitted_at: String,
    pub delivered_to_session_id: Option<String>,
    /// When GitHub accepted the review; null before that and on rows older
    /// than sm#1606.
    pub posted_at: Option<String>,
    /// The last GitHub error: the reason a `failed` row stopped, or what a
    /// row still retrying last hit (sm#2554).
    pub error: Option<String>,
    /// When the submission was last queued; null on rows older than sm#2554.
    pub queued_at: Option<String>,
    /// The share an outside reviewer sent it through; null for the owner's
    /// own review (sm#2865).
    pub share_id: Option<String>,
    #[serde(skip)]
    pub schedule: ReviewSchedule,
}

/// The background worker's bookkeeping for one submission (sm#2554).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewSchedule {
    /// The merge hold the owner asked for with the review.
    pub hold: bool,
    /// The owner unticked a standing hold: the review releases it (sm#2685).
    pub release_hold: bool,
    /// Transient failures since the row was last queued.
    pub attempts: i64,
    /// Epoch milliseconds before which the worker leaves the row alone.
    pub next_attempt_ms: Option<i64>,
    /// Epoch milliseconds when the row was last queued.
    pub queued_ms: Option<i64>,
}

/// What a review submission records once GitHub has the review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostedOwnerDocReview {
    pub github_review_id: Option<i64>,
    pub github_review_url: String,
    /// GitHub's `submittedAt`; the store records its own clock when GitHub
    /// gave none.
    pub posted_at: Option<String>,
    pub line_comment_count: i64,
    pub file_comment_count: i64,
    /// Drafts the review carried; they are deleted with the transition.
    pub draft_ids: Vec<String>,
    /// `(session id, text)` of the `[sm review]` wake, or `None` when no
    /// session can take it (recorded as undelivered).
    pub wake: Option<(String, String)>,
}

/// A `--review` publish within its doc's review round: the requests on one
/// PR since the owner's last posted review (sm#2466).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewRound {
    /// The owner was notified of an earlier request in the round: this one
    /// sends no new notification.
    pub repeats: bool,
    /// The publish is in the round the doc's latest publish belongs to.
    pub current: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishOwnerDoc {
    pub repo: String,
    pub path: String,
    pub pr_number: Option<i64>,
    pub session_id: String,
    pub session_name: Option<String>,
    pub title: String,
    pub note: Option<String>,
    pub commit_sha: String,
    pub blob_sha: String,
    pub review_requested: bool,
    pub checkout_root: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedOwnerDoc {
    pub doc: OwnerDoc,
    pub publish: OwnerDocPublish,
    /// False when this publish added an event to an existing doc.
    pub created: bool,
}

/// Inputs to the state rules for one doc, all from stored data.
#[derive(Debug, Clone, Default)]
pub struct OwnerDocStateInputs<'a> {
    /// Publishes in publish order; the last one is the latest.
    pub publishes: Vec<&'a OwnerDocPublish>,
    pub viewed_blobs: BTreeSet<&'a str>,
    /// `(blob_sha, submitted_at)` of reviews with status `posted`.
    pub posted_reviews: Vec<(&'a str, &'a str)>,
}

/// Whether `publish` is a review request in `later`'s round: on the same
/// PR, with no posted review of the doc between them (sm#2466).
fn in_same_round(
    publish: &OwnerDocPublish,
    later: &OwnerDocPublish,
    posted_reviews: &[(&str, &str)],
) -> bool {
    publish.review_requested
        && publish.pr_number == later.pr_number
        && !posted_reviews.iter().any(|(_, submitted_at)| {
            timestamp_after(submitted_at, &publish.published_at)
                && !timestamp_after(submitted_at, &later.published_at)
        })
}

/// Whether the publish at `index` asks for a review the owner was already
/// notified of in this round, dismissed or not. Such a publish is requested
/// like any other but sends no new notification: the owner hears once per
/// doc per PR, again only after posting a review (sm#2466).
pub fn repeats_review_request(
    publishes: &[&OwnerDocPublish],
    index: usize,
    posted_reviews: &[(&str, &str)],
) -> bool {
    let Some(publish) = publishes.get(index) else {
        return false;
    };
    publish.review_requested
        && publishes[..index]
            .iter()
            .any(|earlier| in_same_round(earlier, publish, posted_reviews))
}

/// Derived doc state; first match wins (spec "Storage"). A review request
/// the owner dismissed (No review needed) falls through to the next rule.
pub fn derive_owner_doc_state(inputs: &OwnerDocStateInputs<'_>) -> OwnerDocState {
    let Some(latest) = inputs.publishes.last() else {
        return OwnerDocState::New;
    };
    if latest.review_requested
        && latest.review_dismissed_at.is_none()
        && !inputs
            .posted_reviews
            .iter()
            .any(|(_, submitted_at)| timestamp_after(submitted_at, &latest.published_at))
    {
        return OwnerDocState::ReviewRequested;
    }
    if inputs
        .posted_reviews
        .iter()
        .any(|(blob, _)| *blob == latest.blob_sha)
    {
        return OwnerDocState::Reviewed;
    }
    if inputs.viewed_blobs.contains(latest.blob_sha.as_str()) {
        return OwnerDocState::Read;
    }
    if !inputs.viewed_blobs.is_empty() {
        return OwnerDocState::Updated;
    }
    OwnerDocState::New
}

/// Whether a posted review still waits for an agent: nobody was woken for
/// it, and no revision was published after it posted. A later publish means
/// some agent took the review up (sm#1606). `posted_at` falls back to the
/// submit time for rows older than the column.
pub(crate) fn review_awaits_agent(
    delivered: bool,
    posted_at: &str,
    latest_published_at: Option<&str>,
) -> bool {
    !delivered
        && !latest_published_at.is_some_and(|published_at| timestamp_after(published_at, posted_at))
}

fn timestamp_after(candidate: &str, reference: &str) -> bool {
    match (
        OffsetDateTime::parse(candidate, &Rfc3339),
        OffsetDateTime::parse(reference, &Rfc3339),
    ) {
        (Ok(candidate), Ok(reference)) => candidate > reference,
        _ => candidate > reference,
    }
}

/// Git's blob id: `sha1("blob <len>\0" + bytes)`.
pub fn git_blob_sha(bytes: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(format!("blob {}\0", bytes.len()).as_bytes());
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn is_full_commit_sha(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub fn is_owner_doc_id(value: &str) -> bool {
    value.len() == 8 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub fn validate_repo_slug(repo: &str) -> Result<()> {
    let Some((owner, name)) = repo.split_once('/') else {
        bail!("repo must be owner/name, got {repo:?}");
    };
    let valid = |part: &str| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    };
    if !valid(owner) || !valid(name) {
        bail!("repo must be owner/name, got {repo:?}");
    }
    Ok(())
}

/// Repo-relative paths only: no absolute paths, `.`/`..` or empty segments.
pub fn validate_repo_path(path: &str) -> Result<()> {
    if path.is_empty() || path.contains('\\') || path.contains('\0') {
        bail!("invalid repo-relative path {path:?}");
    }
    let normal = Path::new(path)
        .components()
        .all(|component| matches!(component, Component::Normal(_)));
    if !normal
        || path
            .split('/')
            .any(|segment| matches!(segment, "" | "." | ".."))
    {
        bail!("invalid repo-relative path {path:?}");
    }
    Ok(())
}

/// Commit SHA characters in a printed `?version=`.
pub const DOC_VERSION_LEN: usize = 12;

/// `?version=` accepts a commit SHA prefix at least as long as git's short SHA.
pub fn is_doc_version(value: &str) -> bool {
    (7..=40).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The repo name without its owner: `acme/widgets` → `widgets`.
pub fn repo_name(repo: &str) -> &str {
    repo.rsplit('/').next().unwrap_or(repo)
}

/// How people and agents name a doc: `<repo-name>/<path in repo>`.
pub fn doc_name(repo: &str, path: &str) -> String {
    format!("{}/{path}", repo_name(repo))
}

/// The readable reader path, pinned to a publish:
/// `/docs/<repo-name>/<path in repo>?version=<12-char SHA prefix>`. Each
/// segment is percent-encoded, so the path survives spaces and `#`.
pub fn doc_readable_path(repo: &str, path: &str, commit_sha: &str) -> String {
    let encoded = std::iter::once(repo_name(repo))
        .chain(path.split('/'))
        .map(percent_encode_path_segment)
        .collect::<Vec<_>>()
        .join("/");
    let version = &commit_sha[..commit_sha.len().min(DOC_VERSION_LEN)];
    format!("/docs/{encoded}?version={version}")
}

/// The directory holding a doc, as a prefix ending in `/` (empty at the repo
/// root). Files the doc references are served only from under it.
pub fn doc_dir_prefix(path: &str) -> &str {
    path.rfind('/').map_or("", |slash| &path[..=slash])
}

/// The reader path covering a doc's directory, `/docs/<repo-name>/<dir>/`,
/// encoded as `doc_readable_path` encodes it.
pub fn doc_dir_reader_prefix(repo: &str, path: &str) -> String {
    let dir = doc_dir_prefix(path).trim_end_matches('/');
    let mut prefix = format!("/docs/{}/", percent_encode_path_segment(repo_name(repo)));
    if !dir.is_empty() {
        for segment in dir.split('/') {
            prefix.push_str(&percent_encode_path_segment(segment));
            prefix.push('/');
        }
    }
    prefix
}

pub fn percent_encode_path_segment(segment: &str) -> String {
    segment
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// Why a readable name did not resolve. Every variant is a 404.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadableDocError {
    NotFound,
    VersionNotFound,
    AmbiguousVersion,
}

impl ReadableDocError {
    pub fn detail(self) -> &'static str {
        match self {
            Self::NotFound => "Doc not found",
            Self::VersionNotFound => "Version not found",
            Self::AmbiguousVersion => "Version matches more than one commit; use more characters",
        }
    }
}

pub fn init_owner_docs_schema(conn: &Connection) -> Result<()> {
    // Take the writer lock before inspecting columns: other connections may
    // initialize this schema concurrently, including on a brand-new queue DB.
    // Keep column additions and their backfills atomic as well.
    // Queue enqueue helpers can call us inside their caller's write transaction.
    let tx = if conn.is_autocommit() {
        Some(rusqlite::Transaction::new_unchecked(
            conn,
            rusqlite::TransactionBehavior::Immediate,
        )?)
    } else {
        None
    };
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS owner_docs (
            id TEXT PRIMARY KEY,
            repo TEXT NOT NULL,
            path TEXT NOT NULL,
            pr_number INTEGER,
            author_session_id TEXT NOT NULL,
            author_session_name TEXT,
            title TEXT NOT NULL,
            note TEXT,
            retracted_at TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS owner_docs_key
            ON owner_docs(repo, path, IFNULL(pr_number, -1));
        CREATE INDEX IF NOT EXISTS owner_docs_author
            ON owner_docs(author_session_id);
        CREATE TABLE IF NOT EXISTS owner_doc_publishes (
            id INTEGER PRIMARY KEY,
            doc_id TEXT NOT NULL REFERENCES owner_docs(id),
            commit_sha TEXT NOT NULL,
            blob_sha TEXT NOT NULL,
            session_id TEXT NOT NULL,
            review_requested INTEGER NOT NULL DEFAULT 0,
            published_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS owner_doc_publishes_doc
            ON owner_doc_publishes(doc_id, id);
        CREATE TABLE IF NOT EXISTS owner_doc_views (
            doc_id TEXT NOT NULL,
            blob_sha TEXT NOT NULL,
            viewed_at TEXT NOT NULL,
            PRIMARY KEY (doc_id, blob_sha)
        );
        CREATE TABLE IF NOT EXISTS owner_doc_readers (
            doc_id TEXT PRIMARY KEY REFERENCES owner_docs(id),
            session_id TEXT NOT NULL,
            worktree_path TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS owner_doc_reader_sessions (
            session_id TEXT PRIMARY KEY,
            doc_id TEXT NOT NULL REFERENCES owner_docs(id)
        );
        INSERT OR IGNORE INTO owner_doc_reader_sessions (session_id, doc_id)
            SELECT session_id, doc_id FROM owner_doc_readers;
        CREATE TABLE IF NOT EXISTS owner_doc_drafts (
            id TEXT PRIMARY KEY,
            doc_id TEXT NOT NULL,
            commit_sha TEXT NOT NULL,
            line INTEGER,
            quote TEXT NOT NULL,
            body TEXT NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS owner_doc_reviews (
            id TEXT PRIMARY KEY,
            status TEXT NOT NULL,
            pending_review_node_id TEXT,
            doc_id TEXT NOT NULL,
            commit_sha TEXT NOT NULL,
            blob_sha TEXT NOT NULL,
            verdict TEXT NOT NULL,
            body TEXT,
            line_comment_count INTEGER NOT NULL,
            file_comment_count INTEGER NOT NULL,
            github_review_id INTEGER,
            github_review_url TEXT,
            submitted_at TEXT NOT NULL,
            delivered_to_session_id TEXT,
            posted_at TEXT
        );
        "#,
    )?;
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS owner_doc_reviews_doc ON owner_doc_reviews(doc_id, submitted_at)"
    )?;
    // Columns added after the table first shipped (sm#1580).
    for column in ["checkout_root", "review_dismissed_at"] {
        let present = conn
            .prepare("SELECT 1 FROM pragma_table_info('owner_doc_publishes') WHERE name = ?1")?
            .exists(params![column])?;
        if !present {
            conn.execute_batch(&format!(
                "ALTER TABLE owner_doc_publishes ADD COLUMN {column} TEXT"
            ))?;
        }
    }
    // When GitHub accepted the review (sm#1606); older rows have none.
    let present = conn
        .prepare("SELECT 1 FROM pragma_table_info('owner_doc_reviews') WHERE name = 'posted_at'")?
        .exists([])?;
    if !present {
        conn.execute_batch("ALTER TABLE owner_doc_reviews ADD COLUMN posted_at TEXT")?;
    }
    for (table, column, kind) in [
        ("owner_doc_reviews", "reopen_target", "TEXT"),
        ("owner_doc_reviews", "assigned_session_id", "TEXT"),
        ("owner_doc_reviews", "assigned_pr_number", "INTEGER"),
        ("owner_doc_reviews", "target_base", "TEXT"),
        ("owner_doc_reviews", "target_tip", "TEXT"),
        ("owner_doc_reviews", "target_pr", "INTEGER"),
        ("owner_doc_reviews", "hold", "INTEGER NOT NULL DEFAULT 0"),
        (
            "owner_doc_reviews",
            "release_hold",
            "INTEGER NOT NULL DEFAULT 0",
        ),
        ("owner_doc_reviews", "error", "TEXT"),
        ("owner_doc_reviews", "queued_at", "TEXT"),
        ("owner_doc_reviews", "queued_ms", "INTEGER"),
        (
            "owner_doc_reviews",
            "attempts",
            "INTEGER NOT NULL DEFAULT 0",
        ),
        ("owner_doc_reviews", "next_attempt_ms", "INTEGER"),
        ("owner_doc_publishes", "pr_number", "INTEGER"),
        // NULL is the owner's; set rows belong to a reviewer's share (sm#2865).
        ("owner_doc_drafts", "share_id", "TEXT"),
        ("owner_doc_reviews", "share_id", "TEXT"),
        // A reviewer review's passage comments as sent: `[{quote, body}]`
        // (sm#2869), so "What you sent" can list them after the drafts go.
        ("owner_doc_reviews", "sent_comments", "TEXT"),
    ] {
        if !conn
            .prepare(&format!(
                "SELECT 1 FROM pragma_table_info('{table}') WHERE name = ?1"
            ))?
            .exists(params![column])?
        {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {kind}"))?;
            if table == "owner_doc_publishes" {
                conn.execute_batch("UPDATE owner_doc_publishes SET pr_number = (SELECT pr_number FROM owner_docs WHERE id = doc_id)")?;
            }
        }
    }
    // Agent replies to owner reviews (sm#2305). Reviews posted before the
    // column existed start closed, so the first pass forwards no old replies.
    if !conn
        .prepare(
            "SELECT 1 FROM pragma_table_info('owner_doc_reviews') WHERE name = 'replies_closed_at'",
        )?
        .exists([])?
    {
        conn.execute_batch(
            "ALTER TABLE owner_doc_reviews ADD COLUMN replies_closed_at TEXT;
             UPDATE owner_doc_reviews SET replies_closed_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
                 WHERE status = 'posted';",
        )?;
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS owner_doc_review_replies (
             comment_id INTEGER PRIMARY KEY,
             review_id TEXT NOT NULL,
             forwarded_at TEXT NOT NULL
         );",
    )?;
    shares::init_schema(conn)?;
    if let Some(tx) = tx {
        tx.commit()?;
    }
    Ok(())
}

/// Owner-doc rows in the retained queue DB (`sm_send.db_path`).
#[derive(Debug, Clone)]
pub struct OwnerDocStore {
    db_path: PathBuf,
}

impl OwnerDocStore {
    pub fn new(db_path: PathBuf) -> Self {
        Self { db_path }
    }

    fn open_write(&self) -> Result<Connection> {
        if let Some(parent) = self.db_path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        let conn = Connection::open(&self.db_path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        init_owner_docs_schema(&conn)?;
        Ok(conn)
    }

    /// Read connections never create the DB; a missing one reads as empty.
    fn open_read(&self) -> Result<Option<Connection>> {
        if !self.db_path.exists() {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(&self.db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        let has_tables: bool = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'owner_doc_reviews'",
                [],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        Ok(has_tables.then_some(conn))
    }

    pub fn ensure_schema(&self) -> Result<()> {
        self.open_write().map(|_| ())
    }

    /// Adds a publish event, creating the doc on first publish of its key.
    /// A republish takes over authorship when `keep_recorded_author` returns
    /// false (for example, the recorded author is stopped, retired, gone, or
    /// superseded by the live PR claimant), so owner reviews and review-wait
    /// attribution follow the agent working the doc.
    pub fn publish(
        &self,
        request: PublishOwnerDoc,
        keep_recorded_author: impl FnOnce(&str) -> bool,
    ) -> Result<PublishedOwnerDoc> {
        self.publish_moving(request, keep_recorded_author, None)
    }

    pub fn move_candidate(&self, repo: &str, path: &str, pr: i64) -> Result<Option<OwnerDoc>> {
        let Some(conn) = self.open_read()? else {
            return Ok(None);
        };
        if conn
            .prepare("SELECT 1 FROM owner_docs WHERE repo = ?1 AND path = ?2 AND pr_number = ?3")?
            .exists(params![repo, path, pr])?
        {
            return Ok(None);
        }
        Ok(conn.query_row(&format!("SELECT {DOC_COLUMNS} FROM owner_docs WHERE repo = ?1 AND path = ?2 AND pr_number IS NOT NULL ORDER BY updated_at DESC, rowid DESC LIMIT 1"),params![repo,path],doc_from_row).optional()?)
    }

    pub fn publish_moving(
        &self,
        request: PublishOwnerDoc,
        author_is_live: impl FnOnce(&str) -> bool,
        move_from: Option<&str>,
    ) -> Result<PublishedOwnerDoc> {
        validate_repo_slug(&request.repo)?;
        validate_repo_path(&request.path)?;
        let mut conn = self.open_write()?;
        // Reserve the writer before reading: a deferred transaction can acquire
        // a stale WAL snapshot and fail its write upgrade immediately, bypassing
        // busy_timeout when another connection commits in between (sm#2467).
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_rfc3339();
        let mut existing = tx
            .query_row(
                &format!(
                    "SELECT {DOC_COLUMNS} FROM owner_docs
                     WHERE repo = ?1 AND path = ?2 AND IFNULL(pr_number, -1) = IFNULL(?3, -1)"
                ),
                params![request.repo, request.path, request.pr_number],
                doc_from_row,
            )
            .optional()?;
        if existing.is_none() {
            if let Some(id) = move_from {
                if let Some(candidate) = get_doc_conn(&tx, id)? {
                    anyhow::ensure!(
                        candidate.repo == request.repo
                            && candidate.path == request.path
                            && request.pr_number.is_some(),
                        "invalid document move"
                    );
                    tx.execute(
                        "UPDATE owner_docs SET pr_number = ?2 WHERE id = ?1",
                        params![id, request.pr_number],
                    )?;
                    existing = Some(candidate);
                }
            }
        }
        let created = existing.is_none();
        let doc_id = match existing {
            Some(doc) => {
                // The latest publish carries the current title and note, and
                // republishing brings a retracted doc back.
                tx.execute(
                    "UPDATE owner_docs
                     SET title = ?2, note = ?3, retracted_at = NULL, updated_at = ?4
                     WHERE id = ?1",
                    params![doc.id, request.title, request.note, now],
                )?;
                if doc.author_session_id != request.session_id
                    && !author_is_live(&doc.author_session_id)
                {
                    tx.execute(
                        "UPDATE owner_docs
                         SET author_session_id = ?2, author_session_name = ?3
                         WHERE id = ?1",
                        params![doc.id, request.session_id, request.session_name],
                    )?;
                }
                doc.id
            }
            None => {
                let id = generate_owner_doc_id(&tx)?;
                tx.execute(
                    "INSERT INTO owner_docs
                     (id, repo, path, pr_number, author_session_id, author_session_name,
                      title, note, retracted_at, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, ?9, ?9)",
                    params![
                        id,
                        request.repo,
                        request.path,
                        request.pr_number,
                        request.session_id,
                        request.session_name,
                        request.title,
                        request.note,
                        now
                    ],
                )?;
                id
            }
        };
        tx.execute(
            "INSERT INTO owner_doc_publishes
             (doc_id, commit_sha, blob_sha, session_id, review_requested, published_at,
              checkout_root, pr_number)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                doc_id,
                request.commit_sha,
                request.blob_sha,
                request.session_id,
                request.review_requested,
                now,
                request.checkout_root,
                request.pr_number
            ],
        )?;
        let publish_id = tx.last_insert_rowid();
        let doc = get_doc_conn(&tx, &doc_id)?.context("published doc vanished")?;
        let publish = tx.query_row(
            &format!("SELECT {PUBLISH_COLUMNS} FROM owner_doc_publishes WHERE id = ?1"),
            params![publish_id],
            publish_from_row,
        )?;
        tx.commit()?;
        Ok(PublishedOwnerDoc {
            doc,
            publish,
            created,
        })
    }

    /// Context handoff (sm#1651, Appendix G): a doc with an open review
    /// request wakes the successor when the review lands, as does a review
    /// assigned to the predecessor. Other docs keep their author; forwarding
    /// reaches the successor. Safe to repeat.
    pub fn hand_off(
        &self,
        predecessor_id: &str,
        successor_id: &str,
        successor_name: &str,
    ) -> Result<()> {
        if !self.db_path.exists() {
            return Ok(());
        }
        let conn = self.open_write()?;
        conn.execute(
            "UPDATE owner_docs SET author_session_id = ?2, author_session_name = ?3
              WHERE author_session_id = ?1 AND retracted_at IS NULL AND EXISTS (
                SELECT 1 FROM owner_doc_publishes p
                 WHERE p.id = (SELECT MAX(id) FROM owner_doc_publishes
                                WHERE doc_id = owner_docs.id)
                   AND p.review_requested = 1 AND p.review_dismissed_at IS NULL
                   AND NOT EXISTS (
                     SELECT 1 FROM owner_doc_reviews r
                      WHERE r.doc_id = owner_docs.id AND r.status = 'posted'
                        AND r.share_id IS NULL
                        AND r.submitted_at > p.published_at))",
            params![predecessor_id, successor_id, successor_name],
        )?;
        conn.execute(
            "UPDATE owner_doc_reviews SET assigned_session_id = ?2
              WHERE assigned_session_id = ?1",
            params![predecessor_id, successor_id],
        )?;
        Ok(())
    }

    /// Reverses `hand_off` when a deferred handoff launch failed before the
    /// successor ran (sm#2777). Unlike forward `hand_off`, this restores every
    /// doc still attributed to `successor_id` even if its review was posted,
    /// dismissed, retracted, or republished without `--review` before rollback.
    /// Safe to repeat.
    pub fn rollback_hand_off(
        &self,
        successor_id: &str,
        predecessor_id: &str,
        predecessor_name: &str,
    ) -> Result<()> {
        if !self.db_path.exists() {
            return Ok(());
        }
        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE owner_docs SET author_session_id = ?2, author_session_name = ?3
              WHERE author_session_id = ?1",
            params![successor_id, predecessor_id, predecessor_name],
        )?;
        tx.execute(
            "UPDATE owner_doc_reviews SET assigned_session_id = ?2
              WHERE assigned_session_id = ?1",
            params![successor_id, predecessor_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// No review needed: clears the latest publish's open review request.
    /// Returns whether a request was cleared.
    pub fn dismiss_review(&self, doc_id: &str) -> Result<bool> {
        let conn = self.open_write()?;
        Ok(conn.execute(
            "UPDATE owner_doc_publishes SET review_dismissed_at = ?2
             WHERE id = (SELECT MAX(id) FROM owner_doc_publishes WHERE doc_id = ?1)
               AND review_requested = 1 AND review_dismissed_at IS NULL",
            params![doc_id, now_rfc3339()],
        )? > 0)
    }

    /// Hands an undelivered review to `session_id` (Assign, sm#1580).
    /// Returns false when another call already did.
    pub fn assign_review(&self, submission_id: &str, session_id: &str) -> Result<bool> {
        let conn = self.open_write()?;
        Ok(conn.execute(
            "UPDATE owner_doc_reviews SET delivered_to_session_id = ?2, assigned_session_id = ?2,
             assigned_pr_number = (SELECT pr_number FROM owner_docs WHERE id = doc_id)
             WHERE id = ?1 AND status = 'posted' AND delivered_to_session_id IS NULL",
            params![submission_id, session_id],
        )? > 0)
    }

    /// Explicit Assign on the current PR, never an ordinary review delivery.
    pub fn assigned_doc_session(&self, doc_id: &str) -> Result<Option<String>> {
        let Some(conn) = self.open_read()? else {
            return Ok(None);
        };
        Ok(conn.query_row("SELECT r.assigned_session_id FROM owner_doc_reviews r JOIN owner_docs d ON d.id = r.doc_id
            WHERE r.doc_id = ?1 AND r.assigned_session_id IS NOT NULL AND r.assigned_pr_number IS d.pr_number
            ORDER BY r.submitted_at DESC, r.rowid DESC LIMIT 1", params![doc_id], |r|r.get(0)).optional()?)
    }

    /// Publishes with `review_requested`, newest first, since `since`: the
    /// notice repair pass's candidates.
    pub fn review_publishes_since(&self, since: &str) -> Result<Vec<(OwnerDoc, OwnerDocPublish)>> {
        let Some(conn) = self.open_read()? else {
            return Ok(Vec::new());
        };
        let mut statement = conn.prepare(&format!(
            "SELECT {PUBLISH_COLUMNS} FROM owner_doc_publishes
             WHERE review_requested = 1 AND published_at >= ?1 ORDER BY id"
        ))?;
        let publishes = statement
            .query_map(params![since], publish_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut rows = Vec::new();
        for publish in publishes {
            if let Some(doc) = get_doc_conn(&conn, &publish.doc_id)? {
                rows.push((doc, publish));
            }
        }
        Ok(rows)
    }

    pub fn publish_by_id(&self, publish_id: i64) -> Result<Option<(OwnerDoc, OwnerDocPublish)>> {
        let Some(conn) = self.open_read()? else {
            return Ok(None);
        };
        let Some(publish) = conn
            .query_row(
                &format!("SELECT {PUBLISH_COLUMNS} FROM owner_doc_publishes WHERE id = ?1"),
                params![publish_id],
                publish_from_row,
            )
            .optional()?
        else {
            return Ok(None);
        };
        Ok(get_doc_conn(&conn, &publish.doc_id)?.map(|doc| (doc, publish)))
    }

    pub fn get(&self, doc_id: &str) -> Result<Option<OwnerDoc>> {
        let Some(conn) = self.open_read()? else {
            return Ok(None);
        };
        get_doc_conn(&conn, doc_id)
    }

    pub fn reader(&self, doc_id: &str) -> Result<Option<(String, String)>> {
        let Some(conn) = self.open_read()? else {
            return Ok(None);
        };
        Ok(conn
            .query_row(
                "SELECT session_id, worktree_path FROM owner_doc_readers WHERE doc_id = ?1",
                params![doc_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    pub fn reader_worktree_for_session(&self, session_id: &str) -> Result<Option<String>> {
        let Some(conn) = self.open_read()? else {
            return Ok(None);
        };
        Ok(conn
            .query_row(
                "SELECT worktree_path FROM owner_doc_readers WHERE session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Keep every reader's doc association after a newer reader takes over.
    pub fn reader_sessions(&self) -> Result<Vec<(String, String)>> {
        let Some(conn) = self.open_read()? else {
            return Ok(Vec::new());
        };
        let mut stmt = conn.prepare(
            "SELECT session_id, doc_id FROM owner_doc_reader_sessions
             UNION SELECT session_id, doc_id FROM owner_doc_readers",
        )?;
        let sessions = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(sessions)
    }

    pub fn set_reader(&self, doc_id: &str, session_id: &str, worktree_path: &str) -> Result<()> {
        let mut conn = self.open_write()?;
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO owner_doc_reader_sessions (session_id, doc_id) VALUES (?1, ?2)",
            params![session_id, doc_id],
        )?;
        tx.execute(
            "INSERT INTO owner_doc_readers (doc_id, session_id, worktree_path)
            VALUES (?1, ?2, ?3) ON CONFLICT(doc_id) DO UPDATE SET
            session_id = excluded.session_id, worktree_path = excluded.worktree_path",
            params![doc_id, session_id, worktree_path],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Read all requested docs in one query, preserving each doc's row order.
    pub fn publishes_for(
        &self,
        doc_ids: &[String],
    ) -> Result<BTreeMap<String, Vec<OwnerDocPublish>>> {
        let mut result = BTreeMap::<String, Vec<OwnerDocPublish>>::new();
        if doc_ids.is_empty() {
            return Ok(result);
        }
        let Some(conn) = self.open_read()? else {
            return Ok(result);
        };
        let mut statement = conn.prepare(&format!(
            "SELECT {PUBLISH_COLUMNS} FROM owner_doc_publishes
             WHERE doc_id IN (SELECT value FROM json_each(?1)) ORDER BY doc_id, id"
        ))?;
        for row in
            statement.query_map(params![serde_json::to_string(doc_ids)?], publish_from_row)?
        {
            let row = row?;
            result.entry(row.doc_id.clone()).or_default().push(row);
        }
        Ok(result)
    }

    /// Where a `--review` publish stands in its doc's review round
    /// (sm#2466); `None` when the publish is unknown.
    pub fn review_round(&self, publish_id: i64) -> Result<Option<ReviewRound>> {
        let Some((doc, publish)) = self.publish_by_id(publish_id)? else {
            return Ok(None);
        };
        let publishes = self.publishes(&doc.id)?;
        let Some(index) = publishes.iter().position(|p| p.id == publish_id) else {
            return Ok(None);
        };
        let reviews = self.posted_review_times(&doc.id)?;
        let posted: Vec<(&str, &str)> = reviews
            .iter()
            .map(|(blob, at)| (blob.as_str(), at.as_str()))
            .collect();
        let all: Vec<&OwnerDocPublish> = publishes.iter().collect();
        let latest = all.last().expect("publish found above");
        Ok(Some(ReviewRound {
            repeats: repeats_review_request(&all, index, &posted),
            current: in_same_round(&publish, latest, &posted),
        }))
    }

    /// `(blob_sha, submitted_at)` of the doc's posted reviews.
    fn posted_review_times(&self, doc_id: &str) -> Result<Vec<(String, String)>> {
        let Some(conn) = self.open_read()? else {
            return Ok(Vec::new());
        };
        let mut statement = conn.prepare(
            "SELECT blob_sha, submitted_at FROM owner_doc_reviews
             WHERE doc_id = ?1 AND status = 'posted' AND share_id IS NULL
             ORDER BY submitted_at, rowid",
        )?;
        let rows = statement
            .query_map(params![doc_id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn publishes(&self, doc_id: &str) -> Result<Vec<OwnerDocPublish>> {
        let Some(conn) = self.open_read()? else {
            return Ok(Vec::new());
        };
        let mut statement = conn.prepare(&format!(
            "SELECT {PUBLISH_COLUMNS} FROM owner_doc_publishes WHERE doc_id = ?1 ORDER BY id"
        ))?;
        let rows = statement
            .query_map(params![doc_id], publish_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Publishes made by `session_id`, newest first, with their unretracted
    /// docs. A follow's completion report is the first whose `published_at`
    /// is not before the follow (sm#1569); callers compare parsed times.
    pub fn publishes_by_session(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<(OwnerDoc, OwnerDocPublish)>> {
        let Some(conn) = self.open_read()? else {
            return Ok(Vec::new());
        };
        let prefixed = |columns: &str, alias: &str| {
            columns
                .split(", ")
                .map(|column| format!("{alias}.{column}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut statement = conn.prepare(&format!(
            "SELECT {}, {} FROM owner_doc_publishes p \
             JOIN owner_docs d ON d.id = p.doc_id \
             WHERE p.session_id = ?1 AND d.retracted_at IS NULL \
             ORDER BY p.id DESC LIMIT ?2",
            prefixed(DOC_COLUMNS, "d"),
            prefixed(PUBLISH_COLUMNS, "p"),
        ))?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = statement
            .query_map(params![session_id, limit], |row| {
                let doc = doc_from_row(row)?;
                let publish = OwnerDocPublish {
                    id: row.get(11)?,
                    doc_id: row.get(12)?,
                    commit_sha: row.get(13)?,
                    blob_sha: row.get(14)?,
                    session_id: row.get(15)?,
                    review_requested: row.get::<_, i64>(16)? != 0,
                    published_at: row.get(17)?,
                    checkout_root: row.get(18)?,
                    review_dismissed_at: row.get(19)?,
                    pr_number: row.get(20)?,
                };
                Ok((doc, publish))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Records the owner's view of a blob; `viewed_at` is the latest view.
    pub fn record_view(&self, doc_id: &str, blob_sha: &str) -> Result<()> {
        let conn = self.open_write()?;
        conn.execute(
            "INSERT INTO owner_doc_views (doc_id, blob_sha, viewed_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(doc_id, blob_sha) DO UPDATE SET viewed_at = excluded.viewed_at",
            params![doc_id, blob_sha, now_rfc3339()],
        )?;
        Ok(())
    }

    /// When the owner last viewed this blob of the doc.
    pub fn last_viewed_at(&self, doc_id: &str, blob_sha: &str) -> Result<Option<String>> {
        let Some(conn) = self.open_read()? else {
            return Ok(None);
        };
        Ok(conn
            .query_row(
                "SELECT viewed_at FROM owner_doc_views WHERE doc_id = ?1 AND blob_sha = ?2",
                params![doc_id, blob_sha],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn retract(&self, doc_id: &str) -> Result<Option<OwnerDoc>> {
        let conn = self.open_write()?;
        let now = now_rfc3339();
        conn.execute(
            "UPDATE owner_docs SET retracted_at = IFNULL(retracted_at, ?2), updated_at = ?2
             WHERE id = ?1",
            params![doc_id, now],
        )?;
        // A retracted doc's shares end and stay ended if it is republished,
        // until the owner shares again (sm#2865 appendix I).
        shares::expire_doc_shares(&conn, doc_id)?;
        get_doc_conn(&conn, doc_id)
    }

    /// Summaries with derived state. `authors` limits the result to docs
    /// written by those sessions; `None` lists every doc.
    pub fn summaries(
        &self,
        authors: Option<&BTreeSet<String>>,
        include_retracted: bool,
    ) -> Result<Vec<OwnerDocSummary>> {
        let Some(conn) = self.open_read()? else {
            return Ok(Vec::new());
        };
        let docs = {
            let mut statement = conn.prepare(&format!(
                "SELECT {DOC_COLUMNS} FROM owner_docs ORDER BY created_at, id"
            ))?;
            let rows = statement
                .query_map([], doc_from_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        let path_of = |doc: &OwnerDoc| (doc.repo.clone(), doc.path.clone());
        let live_paths: BTreeMap<String, (String, String)> = docs
            .iter()
            .filter(|doc| doc.retracted_at.is_none())
            .map(|doc| (doc.id.clone(), path_of(doc)))
            .collect();
        let docs: Vec<_> = docs
            .into_iter()
            .filter(|doc| include_retracted || doc.retracted_at.is_none())
            .filter(|doc| authors.is_none_or(|authors| authors.contains(&doc.author_session_id)))
            .collect();
        if docs.is_empty() {
            return Ok(Vec::new());
        }
        let mut publishes = BTreeMap::<String, Vec<OwnerDocPublish>>::new();
        {
            let mut statement = conn.prepare(&format!(
                "SELECT {PUBLISH_COLUMNS} FROM owner_doc_publishes ORDER BY id"
            ))?;
            for publish in statement.query_map([], publish_from_row)? {
                let publish = publish?;
                publishes
                    .entry(publish.doc_id.clone())
                    .or_default()
                    .push(publish);
            }
        }
        // One file can be two docs: its PR copy and the copy published after
        // merge. The newest publish of the file is the one to read (sm#2261).
        let mut newest_of_path = BTreeMap::<(String, String), String>::new();
        for (doc_id, path) in &live_paths {
            if let Some(latest) = publishes.get(doc_id).and_then(|p| p.last()) {
                let newest = newest_of_path.entry(path.clone()).or_default();
                if timestamp_after(&latest.published_at, newest) {
                    *newest = latest.published_at.clone();
                }
            }
        }
        let mut views = BTreeMap::<String, BTreeSet<String>>::new();
        {
            let mut statement = conn.prepare("SELECT doc_id, blob_sha FROM owner_doc_views")?;
            for row in statement.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })? {
                let (doc_id, blob) = row?;
                views.entry(doc_id).or_default().insert(blob);
            }
        }
        let mut reviews = BTreeMap::<String, Vec<(String, String)>>::new();
        // Whether each doc's latest posted review reached a session, and when
        // it posted.
        let mut latest_review = BTreeMap::<String, (bool, String)>::new();
        {
            let mut statement = conn.prepare(
                "SELECT doc_id, blob_sha, submitted_at, delivered_to_session_id,
                        COALESCE(posted_at, submitted_at)
                 FROM owner_doc_reviews WHERE status = 'posted' AND share_id IS NULL
                 ORDER BY submitted_at, rowid",
            )?;
            for row in statement.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })? {
                let (doc_id, blob, submitted_at, delivered_to, posted_at) = row?;
                latest_review.insert(doc_id.clone(), (delivered_to.is_some(), posted_at));
                reviews
                    .entry(doc_id)
                    .or_default()
                    .push((blob, submitted_at));
            }
        }
        let shared_with = shares::active_share_counts_for(&conn)?;
        let empty_views = BTreeSet::new();
        let mut summaries = Vec::new();
        for doc in docs {
            let Some(doc_publishes) = publishes.get(&doc.id).filter(|p| !p.is_empty()) else {
                continue;
            };
            let latest = doc_publishes.last().expect("non-empty publishes");
            let inputs = OwnerDocStateInputs {
                publishes: doc_publishes.iter().collect(),
                viewed_blobs: views
                    .get(&doc.id)
                    .unwrap_or(&empty_views)
                    .iter()
                    .map(String::as_str)
                    .collect(),
                posted_reviews: reviews
                    .get(&doc.id)
                    .map(|rows| {
                        rows.iter()
                            .map(|(blob, at)| (blob.as_str(), at.as_str()))
                            .collect()
                    })
                    .unwrap_or_default(),
            };
            let mut state = derive_owner_doc_state(&inputs);
            // An unread copy of a file that has a newer copy is not news.
            if matches!(state, OwnerDocState::New | OwnerDocState::Updated)
                && newest_of_path
                    .get(&path_of(&doc))
                    .is_some_and(|newest| timestamp_after(newest, &latest.published_at))
            {
                state = OwnerDocState::Read;
            }
            summaries.push(OwnerDocSummary {
                state,
                latest_commit_sha: latest.commit_sha.clone(),
                latest_blob_sha: latest.blob_sha.clone(),
                published_at: latest.published_at.clone(),
                publish_count: doc_publishes.len(),
                publisher_ids: doc_publishes.iter().map(|p| p.session_id.clone()).collect(),
                shared_with: shared_with.get(&doc.id).copied().unwrap_or(0),
                review_undelivered: latest_review.get(&doc.id).is_some_and(
                    |(delivered, posted_at)| {
                        review_awaits_agent(*delivered, posted_at, Some(&latest.published_at))
                    },
                ),
                doc,
            });
        }
        Ok(summaries)
    }

    /// Resolve `<repo-name>/<path>` plus an optional `?version=` to one doc
    /// and the commit to render. The repo name matches case-insensitively and
    /// the path exactly; retracted docs still resolve, as they do by id.
    ///
    /// One path can hold two docs (a PR doc and a commit-only doc). Without a
    /// version the newest publish across them wins; with one, the newest
    /// publish whose commit starts with the prefix wins, and a prefix that
    /// matches two different commits is refused.
    pub fn resolve_readable(
        &self,
        name: &str,
        path: &str,
        version: Option<&str>,
    ) -> Result<std::result::Result<(OwnerDoc, String), ReadableDocError>> {
        let Some(conn) = self.open_read()? else {
            return Ok(Err(ReadableDocError::NotFound));
        };
        let docs: BTreeMap<String, OwnerDoc> = {
            let mut statement = conn.prepare(&format!(
                "SELECT {DOC_COLUMNS} FROM owner_docs WHERE path = ?1"
            ))?;
            let rows = statement
                .query_map(params![path], doc_from_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows.into_iter()
                .filter(|doc| repo_name(&doc.repo).eq_ignore_ascii_case(name))
                .map(|doc| (doc.id.clone(), doc))
                .collect()
        };
        if docs.is_empty() {
            return Ok(Err(ReadableDocError::NotFound));
        }
        let mut publishes = Vec::new();
        for doc_id in docs.keys() {
            publishes.extend(self.publishes(doc_id)?);
        }
        if let Some(version) = version {
            let version = version.to_ascii_lowercase();
            if !is_doc_version(&version) {
                return Ok(Err(ReadableDocError::VersionNotFound));
            }
            publishes.retain(|publish| publish.commit_sha.starts_with(&version));
            let commits: BTreeSet<_> = publishes.iter().map(|p| &p.commit_sha).collect();
            if commits.len() > 1 {
                return Ok(Err(ReadableDocError::AmbiguousVersion));
            }
        }
        let Some(publish) = publishes.into_iter().max_by_key(|publish| publish.id) else {
            return Ok(Err(if version.is_some() {
                ReadableDocError::VersionNotFound
            } else {
                ReadableDocError::NotFound
            }));
        };
        Ok(Ok((docs[&publish.doc_id].clone(), publish.commit_sha)))
    }

    /// The docs in the repo named `name` whose directory holds `file_path`,
    /// each with its newest publish.
    pub fn file_anchors(
        &self,
        name: &str,
        file_path: &str,
    ) -> Result<Vec<(OwnerDoc, OwnerDocPublish)>> {
        let Some(conn) = self.open_read()? else {
            return Ok(Vec::new());
        };
        let docs = {
            let mut statement =
                conn.prepare(&format!("SELECT {DOC_COLUMNS} FROM owner_docs ORDER BY id"))?;
            let rows = statement
                .query_map([], doc_from_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        let mut anchors = Vec::new();
        for doc in docs {
            if !repo_name(&doc.repo).eq_ignore_ascii_case(name)
                || !file_path.starts_with(doc_dir_prefix(&doc.path))
            {
                continue;
            }
            if let Some(publish) = self.publishes(&doc.id)?.pop() {
                anchors.push((doc, publish));
            }
        }
        Ok(anchors)
    }

    pub fn summary(&self, doc_id: &str) -> Result<Option<OwnerDocSummary>> {
        Ok(self
            .summaries(None, true)?
            .into_iter()
            .find(|summary| summary.doc.id == doc_id))
    }

    /// PR docs named `<repo-name>/<path>`: the candidates whose current PR
    /// head a readable `?version=` may name when it matches no publish.
    pub fn pr_docs_named(&self, name: &str, path: &str) -> Result<Vec<OwnerDoc>> {
        let Some(conn) = self.open_read()? else {
            return Ok(Vec::new());
        };
        let mut statement = conn.prepare(&format!(
            "SELECT {DOC_COLUMNS} FROM owner_docs WHERE path = ?1 AND pr_number IS NOT NULL
             ORDER BY created_at, id"
        ))?;
        let rows = statement
            .query_map(params![path], doc_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .filter(|doc| repo_name(&doc.repo).eq_ignore_ascii_case(name))
            .collect())
    }

    /// Every draft on the doc, across revisions, oldest first.
    pub fn drafts(&self, doc_id: &str) -> Result<Vec<OwnerDocDraft>> {
        let Some(conn) = self.open_read()? else {
            return Ok(Vec::new());
        };
        drafts_conn(&conn, doc_id)
    }

    pub fn create_draft(
        &self,
        doc_id: &str,
        commit_sha: &str,
        line: Option<i64>,
        quote: &str,
        body: &str,
    ) -> Result<OwnerDocDraft> {
        let conn = self.open_write()?;
        let now = now_rfc3339();
        let id = random_hex(6);
        conn.execute(
            "INSERT INTO owner_doc_drafts
             (id, doc_id, commit_sha, line, quote, body, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
            params![id, doc_id, commit_sha, line, quote, body, now],
        )?;
        get_draft_conn(&conn, doc_id, &id)?.context("created draft vanished")
    }

    pub fn update_draft(
        &self,
        doc_id: &str,
        draft_id: &str,
        body: &str,
    ) -> Result<Option<OwnerDocDraft>> {
        let conn = self.open_write()?;
        conn.execute(
            "UPDATE owner_doc_drafts SET body = ?3, updated_at = ?4
             WHERE doc_id = ?1 AND id = ?2 AND share_id IS NULL",
            params![doc_id, draft_id, body, now_rfc3339()],
        )?;
        get_draft_conn(&conn, doc_id, draft_id)
    }

    /// Re-anchors a draft on revision `commit_sha` at `line` (sm#2652).
    pub fn move_draft(
        &self,
        doc_id: &str,
        draft_id: &str,
        commit_sha: &str,
        line: Option<i64>,
    ) -> Result<Option<OwnerDocDraft>> {
        let conn = self.open_write()?;
        conn.execute(
            "UPDATE owner_doc_drafts SET commit_sha = ?3, line = ?4, updated_at = ?5
             WHERE doc_id = ?1 AND id = ?2 AND share_id IS NULL",
            params![doc_id, draft_id, commit_sha, line, now_rfc3339()],
        )?;
        get_draft_conn(&conn, doc_id, draft_id)
    }

    pub fn draft(&self, doc_id: &str, draft_id: &str) -> Result<Option<OwnerDocDraft>> {
        let Some(conn) = self.open_read()? else {
            return Ok(None);
        };
        get_draft_conn(&conn, doc_id, draft_id)
    }

    pub fn delete_draft(&self, doc_id: &str, draft_id: &str) -> Result<bool> {
        let conn = self.open_write()?;
        Ok(conn.execute(
            "DELETE FROM owner_doc_drafts WHERE doc_id = ?1 AND id = ?2 AND share_id IS NULL",
            params![doc_id, draft_id],
        )? > 0)
    }

    pub fn review(&self, submission_id: &str) -> Result<Option<OwnerDocReview>> {
        let Some(conn) = self.open_read()? else {
            return Ok(None);
        };
        get_review_conn(&conn, submission_id)
    }

    /// Per doc: who published the latest revision, and the verdict and time
    /// of the latest posted review. The Inbox's doc rows.
    pub fn inbox_facts(&self) -> Result<BTreeMap<String, DocInboxFacts>> {
        let Some(conn) = self.open_read()? else {
            return Ok(BTreeMap::new());
        };
        let mut facts = BTreeMap::<String, DocInboxFacts>::new();
        let mut statement =
            conn.prepare("SELECT doc_id, session_id FROM owner_doc_publishes ORDER BY id")?;
        for row in statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })? {
            let (doc_id, session_id) = row?;
            facts.entry(doc_id).or_default().latest_session_id = session_id;
        }
        let mut statement = conn.prepare(
            "SELECT doc_id, verdict, COALESCE(posted_at, submitted_at) FROM owner_doc_reviews
             WHERE status = 'posted' AND share_id IS NULL ORDER BY submitted_at, rowid",
        )?;
        for row in statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })? {
            let (doc_id, verdict, posted_at) = row?;
            let entry = facts.entry(doc_id).or_default();
            entry.latest_verdict = Some(verdict);
            entry.latest_review_at = Some(posted_at);
            entry.review_count += 1;
        }
        Ok(facts)
    }

    /// Each session's newest posted doc review delivered to it (epoch ms),
    /// so ordinary messages sent before that review count as answered too.
    pub fn last_delivered_review_by_session(&self) -> Result<BTreeMap<String, i64>> {
        let Some(conn) = self.open_read()? else {
            return Ok(BTreeMap::new());
        };
        let mut statement = conn.prepare(
            "SELECT delivered_to_session_id, submitted_at, posted_at FROM owner_doc_reviews
             WHERE status = 'posted' AND delivered_to_session_id IS NOT NULL
               AND share_id IS NULL",
        )?;
        let mut latest = BTreeMap::<String, i64>::new();
        for row in statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })? {
            let (session_id, submitted_at, posted_at) = row?;
            let to_ms = |ts: &str| {
                crate::owner_push::parse_ts(ts)
                    .map(|at| (at.unix_timestamp_nanos() / 1_000_000) as i64)
            };
            let Some(at_ms) = [Some(submitted_at.as_str()), posted_at.as_deref()]
                .into_iter()
                .flatten()
                .filter_map(to_ms)
                .max()
            else {
                continue;
            };
            latest
                .entry(session_id)
                .and_modify(|existing| *existing = (*existing).max(at_ms))
                .or_insert(at_ms);
        }
        Ok(latest)
    }

    /// The doc's review submissions, oldest first.
    /// Read all requested docs in one query, preserving each doc's row order.
    pub fn reviews_for(&self, doc_ids: &[String]) -> Result<BTreeMap<String, Vec<OwnerDocReview>>> {
        let mut result = BTreeMap::<String, Vec<OwnerDocReview>>::new();
        if doc_ids.is_empty() {
            return Ok(result);
        }
        let Some(conn) = self.open_read()? else {
            return Ok(result);
        };
        let mut statement = conn.prepare(&format!(
            "SELECT {REVIEW_COLUMNS} FROM owner_doc_reviews
             WHERE doc_id IN (SELECT value FROM json_each(?1)) AND share_id IS NULL
             ORDER BY doc_id, submitted_at, rowid"
        ))?;
        for row in statement.query_map(params![serde_json::to_string(doc_ids)?], review_from_row)? {
            let row = row?;
            result.entry(row.doc_id.clone()).or_default().push(row);
        }
        Ok(result)
    }

    pub fn reviews(&self, doc_id: &str) -> Result<Vec<OwnerDocReview>> {
        let Some(conn) = self.open_read()? else {
            return Ok(Vec::new());
        };
        let mut statement = conn.prepare(&format!(
            "SELECT {REVIEW_COLUMNS} FROM owner_doc_reviews WHERE doc_id = ?1
               AND share_id IS NULL
             ORDER BY submitted_at, rowid"
        ))?;
        let rows = statement
            .query_map(params![doc_id], review_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// The doc's latest posted review while it still waits for an agent: see
    /// `review_awaits_agent`.
    pub fn review_awaiting_agent(&self, doc_id: &str) -> Result<Option<OwnerDocReview>> {
        let latest_publish = self.publishes(doc_id)?.pop();
        Ok(self
            .reviews(doc_id)?
            .into_iter()
            .rfind(|review| review.status == "posted")
            .filter(|review| {
                review_awaits_agent(
                    review.delivered_to_session_id.is_some(),
                    review.posted_at.as_deref().unwrap_or(&review.submitted_at),
                    latest_publish
                        .as_ref()
                        .map(|publish| publish.published_at.as_str()),
                )
            }))
    }

    /// As `review_awaiting_agent`, over owner and shared reviewers' reviews
    /// alike: what the Document page's Assign delivers.
    pub fn any_review_awaiting_agent(&self, doc_id: &str) -> Result<Option<OwnerDocReview>> {
        let latest_publish = self.publishes(doc_id)?.pop();
        Ok(self
            .review_history(doc_id)?
            .into_iter()
            .map(|(review, _)| review)
            .rfind(|review| review.status == "posted")
            .filter(|review| {
                review_awaits_agent(
                    review.delivered_to_session_id.is_some(),
                    review.posted_at.as_deref().unwrap_or(&review.submitted_at),
                    latest_publish
                        .as_ref()
                        .map(|publish| publish.published_at.as_str()),
                )
            }))
    }

    /// Rows the review worker still owes GitHub: `queued` or `submitting`,
    /// oldest first. A restart leaves these for the worker to finish.
    pub fn pending_reviews(&self) -> Result<Vec<OwnerDocReview>> {
        let Some(conn) = self.open_read()? else {
            return Ok(Vec::new());
        };
        let mut statement = conn.prepare(&format!(
            "SELECT {REVIEW_COLUMNS} FROM owner_doc_reviews
             WHERE status IN ('queued', 'submitting')
             ORDER BY submitted_at, rowid"
        ))?;
        let rows = statement
            .query_map([], review_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Saves a submission as `queued`, before any GitHub or git call
    /// (sm#2554): the target and blob sha stay empty until the worker
    /// starts it. Returns the stored row and whether this call inserted it.
    #[allow(clippy::too_many_arguments)] // The submission's fields, saved together.
    pub fn queue_review(
        &self,
        submission_id: &str,
        doc_id: &str,
        commit_sha: &str,
        verdict: OwnerDocVerdict,
        body: Option<&str>,
        hold: bool,
        release_hold: bool,
        now_ms: i64,
    ) -> Result<(OwnerDocReview, bool)> {
        let conn = self.open_write()?;
        let now = now_rfc3339();
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO owner_doc_reviews
             (id, status, pending_review_node_id, doc_id, commit_sha, blob_sha, verdict, body,
              line_comment_count, file_comment_count, github_review_id, github_review_url,
              submitted_at, delivered_to_session_id, hold, queued_at, queued_ms, attempts, release_hold)
             VALUES (?1, 'queued', NULL, ?2, ?3, '', ?4, ?5, 0, 0, NULL, NULL, ?6, NULL, ?7, ?6, ?8, 0, ?9)",
            params![
                submission_id,
                doc_id,
                commit_sha,
                verdict.as_str(),
                body,
                now,
                hold as i64,
                now_ms,
                release_hold as i64,
            ],
        )? > 0;
        let review = get_review_conn(&conn, submission_id)?.context("review row vanished")?;
        Ok((review, inserted))
    }

    /// `queued` → `submitting`, with the doc's blob sha and the resolved
    /// target filled in.
    pub fn start_review(
        &self,
        submission_id: &str,
        blob_sha: &str,
        target: Option<&serde_json::Value>,
    ) -> Result<OwnerDocReview> {
        let conn = self.open_write()?;
        conn.execute(
            "UPDATE owner_doc_reviews
             SET status = 'submitting', blob_sha = ?2, reopen_target = ?3,
                 target_base = ?4, target_tip = ?5, target_pr = ?6
             WHERE id = ?1 AND status = 'queued'",
            params![
                submission_id,
                blob_sha,
                target.map(serde_json::Value::to_string),
                target.and_then(|t| t["base"].as_str()),
                target.and_then(|t| t["tip_sha"].as_str()),
                target.and_then(|t| t["target_pr"].as_i64()),
            ],
        )?;
        get_review_conn(&conn, submission_id)?.context("review row vanished")
    }

    /// A transient failure: the row waits until `next_attempt_ms` and keeps
    /// `error`.
    pub fn defer_review(
        &self,
        submission_id: &str,
        error: &str,
        attempts: i64,
        next_attempt_ms: i64,
        queued_ms: i64,
    ) -> Result<()> {
        // A row left `submitting` from before sm#2554 has no queued time:
        // its retry hour starts now.
        self.open_write()?.execute(
            "UPDATE owner_doc_reviews
             SET error = ?2, attempts = ?3, next_attempt_ms = ?4,
                 queued_ms = COALESCE(queued_ms, ?5)
             WHERE id = ?1 AND status IN ('queued', 'submitting')",
            params![submission_id, error, attempts, next_attempt_ms, queued_ms],
        )?;
        Ok(())
    }

    /// Ends a submission the worker gave up on, keeping its drafts. A
    /// pending review id still recorded is one sm could not delete: Submit
    /// again resumes it, and Discard deletes it first.
    pub fn give_up_review(&self, submission_id: &str, error: &str) -> Result<()> {
        self.open_write()?.execute(
            "UPDATE owner_doc_reviews
             SET status = 'failed', error = ?2,
                 next_attempt_ms = NULL
             WHERE id = ?1 AND status IN ('queued', 'submitting')",
            params![submission_id, error],
        )?;
        Ok(())
    }

    /// Submit again on a `failed` row: queued afresh with its verdict and
    /// text. A row that never reached GitHub starts from `queued`; one that
    /// did is reconciled from `submitting`. Other states are returned
    /// unchanged, and so is a failed row once a newer submission of its doc
    /// and revision exists: that one (another device's) owns the drafts
    /// now, and reviving this row would post a second, empty review.
    pub fn requeue_review(&self, submission_id: &str, now_ms: i64) -> Result<OwnerDocReview> {
        let conn = self.open_write()?;
        conn.execute(
            "UPDATE owner_doc_reviews
             SET status = CASE blob_sha WHEN '' THEN 'queued' ELSE 'submitting' END,
                 error = NULL, attempts = 0, next_attempt_ms = NULL,
                 queued_at = ?2, queued_ms = ?3
             WHERE id = ?1 AND status = 'failed'
               AND NOT EXISTS (
                 SELECT 1 FROM owner_doc_reviews AS newer
                 WHERE newer.doc_id = owner_doc_reviews.doc_id
                   AND newer.share_id IS owner_doc_reviews.share_id
                   AND newer.commit_sha = owner_doc_reviews.commit_sha
                   AND newer.rowid > owner_doc_reviews.rowid)",
            params![submission_id, now_rfc3339(), now_ms],
        )?;
        get_review_conn(&conn, submission_id)?.context("review row vanished")
    }

    /// Discard on a failed submission: the row goes, its drafts stay.
    pub fn discard_review(&self, doc_id: &str, submission_id: &str) -> Result<bool> {
        Ok(self.open_write()?.execute(
            "DELETE FROM owner_doc_reviews WHERE id = ?1 AND doc_id = ?2 AND status = 'failed'
               AND share_id IS NULL",
            params![submission_id, doc_id],
        )? > 0)
    }

    /// Records a submission as `submitting` before any GitHub call. Returns
    /// the stored row and whether this call inserted it; an existing row
    /// (a retry of the same `submission_id`) is returned unchanged.
    pub fn begin_review(
        &self,
        submission_id: &str,
        doc_id: &str,
        commit_sha: &str,
        blob_sha: &str,
        verdict: OwnerDocVerdict,
        body: Option<&str>,
    ) -> Result<(OwnerDocReview, bool)> {
        self.begin_review_target(
            submission_id,
            doc_id,
            commit_sha,
            blob_sha,
            verdict,
            body,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)] // Persist the resolved target with the submission before GitHub mutations.
    pub fn begin_review_target(
        &self,
        submission_id: &str,
        doc_id: &str,
        commit_sha: &str,
        blob_sha: &str,
        verdict: OwnerDocVerdict,
        body: Option<&str>,
        target: Option<&serde_json::Value>,
    ) -> Result<(OwnerDocReview, bool)> {
        let conn = self.open_write()?;
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO owner_doc_reviews
             (id, status, pending_review_node_id, doc_id, commit_sha, blob_sha, verdict, body,
              line_comment_count, file_comment_count, github_review_id, github_review_url,
              submitted_at, delivered_to_session_id, reopen_target, target_base, target_tip, target_pr)
             VALUES (?1, 'submitting', NULL, ?2, ?3, ?4, ?5, ?6, 0, 0, NULL, NULL, ?7, NULL, ?8, ?9, ?10, ?11)",
            params![
                submission_id,
                doc_id,
                commit_sha,
                blob_sha,
                verdict.as_str(),
                body,
                now_rfc3339(),
                target.map(serde_json::Value::to_string),
                target.and_then(|t|t["base"].as_str()),
                target.and_then(|t|t["tip_sha"].as_str()),
                target.and_then(|t|t["target_pr"].as_i64()),
            ],
        )? > 0;
        let review = get_review_conn(&conn, submission_id)?.context("review row vanished")?;
        Ok((review, inserted))
    }

    pub fn review_target(&self, id: &str) -> Result<Option<serde_json::Value>> {
        let Some(conn) = self.open_read()? else {
            return Ok(None);
        };
        let raw: Option<String> = conn
            .query_row(
                "SELECT reopen_target FROM owner_doc_reviews WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        raw.map(|s| serde_json::from_str(&s).map_err(Into::into))
            .transpose()
    }
    pub fn set_review_target(&self, id: &str, target: &serde_json::Value) -> Result<()> {
        self.open_write()?.execute(
            "UPDATE owner_doc_reviews SET reopen_target = ?2, target_base = ?3, target_tip = ?4, target_pr = ?5 WHERE id = ?1",
            params![id, target.to_string(),target["base"].as_str(),target["tip_sha"].as_str(),target["target_pr"].as_i64()],
        )?;
        Ok(())
    }

    pub fn set_pending_review_node_id(
        &self,
        submission_id: &str,
        node_id: Option<&str>,
    ) -> Result<()> {
        let conn = self.open_write()?;
        conn.execute(
            "UPDATE owner_doc_reviews SET pending_review_node_id = ?2
             WHERE id = ?1 AND status = 'submitting'",
            params![submission_id, node_id],
        )?;
        Ok(())
    }

    /// The revision's latest unfinished (`queued` or `submitting`) submission. While it
    /// exists its drafts are frozen and new submissions resume it.
    pub fn unfinished_review(
        &self,
        doc_id: &str,
        commit_sha: &str,
    ) -> Result<Option<OwnerDocReview>> {
        let Some(conn) = self.open_read()? else {
            return Ok(None);
        };
        Ok(conn
            .query_row(
                &format!(
                    "SELECT {REVIEW_COLUMNS} FROM owner_doc_reviews
                     WHERE doc_id = ?1 AND commit_sha = ?2 AND share_id IS NULL
                       AND status IN ('queued', 'submitting')
                     ORDER BY submitted_at DESC, rowid DESC LIMIT 1"
                ),
                params![doc_id, commit_sha],
                review_from_row,
            )
            .optional()?)
    }

    /// `submitting` → `failed`; the drafts stay for a retry.
    pub fn fail_review(&self, submission_id: &str) -> Result<()> {
        let conn = self.open_write()?;
        conn.execute(
            "UPDATE owner_doc_reviews SET status = 'failed', pending_review_node_id = NULL
             WHERE id = ?1 AND status = 'submitting'",
            params![submission_id],
        )?;
        Ok(())
    }

    /// `submitting` → `posted`, in one transaction with deleting the review's
    /// drafts and queueing its wake, so the wake is queued exactly once.
    /// Returns the row and whether this call made the transition.
    pub fn finish_review(
        &self,
        submission_id: &str,
        posted: &PostedOwnerDocReview,
    ) -> Result<(OwnerDocReview, bool)> {
        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE owner_doc_reviews
             SET status = 'posted', pending_review_node_id = NULL,
                 line_comment_count = ?2, file_comment_count = ?3,
                 github_review_id = ?4, github_review_url = ?5,
                 delivered_to_session_id = ?6, posted_at = ?7, error = NULL, next_attempt_ms = NULL
             WHERE id = ?1 AND status = 'submitting'",
            params![
                submission_id,
                posted.line_comment_count,
                posted.file_comment_count,
                posted.github_review_id,
                posted.github_review_url,
                posted.wake.as_ref().map(|(session, _)| session),
                posted.posted_at.clone().unwrap_or_else(now_rfc3339)
            ],
        )? > 0;
        if changed {
            let doc_id: String = tx.query_row(
                "SELECT doc_id FROM owner_doc_reviews WHERE id = ?1",
                params![submission_id],
                |row| row.get(0),
            )?;
            for draft_id in &posted.draft_ids {
                tx.execute(
                    "DELETE FROM owner_doc_drafts WHERE doc_id = ?1 AND id = ?2",
                    params![doc_id, draft_id],
                )?;
            }
            if let Some((session_id, text)) = &posted.wake {
                crate::queue::enqueue_message_once_in_conn(
                    &tx,
                    &format!("owner-review-{submission_id}"),
                    session_id,
                    text,
                )?;
            }
        }
        let review = get_review_conn(&tx, submission_id)?.context("review row vanished")?;
        tx.commit()?;
        Ok((review, changed))
    }

    /// Posted reviews still watched for agent replies (sm#2305): posted at
    /// or after `since`, with a GitHub review id, and not yet closed.
    pub fn reviews_watching_replies(&self, since: &str) -> Result<Vec<OwnerDocReview>> {
        let Some(conn) = self.open_read()? else {
            return Ok(Vec::new());
        };
        let mut statement = conn.prepare(&format!(
            "SELECT {REVIEW_COLUMNS} FROM owner_doc_reviews
             WHERE status = 'posted' AND github_review_id IS NOT NULL
               AND posted_at IS NOT NULL AND replies_closed_at IS NULL
             ORDER BY posted_at, rowid"
        ))?;
        let rows = statement
            .query_map([], review_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .filter(|review| {
                review
                    .posted_at
                    .as_deref()
                    .is_some_and(|posted| !timestamp_after(since, posted))
            })
            .collect())
    }

    /// Whether a revision other than the reviewed one was published after
    /// the review posted: the agent answered in the doc.
    pub fn revision_after_review(&self, review: &OwnerDocReview) -> Result<bool> {
        let posted_at = review.posted_at.as_deref().unwrap_or(&review.submitted_at);
        Ok(self.publishes(&review.doc_id)?.iter().any(|publish| {
            publish.blob_sha != review.blob_sha && timestamp_after(&publish.published_at, posted_at)
        }))
    }

    /// The PR the review was posted on: its submit target, else the PR of
    /// the latest publish at or before it posted.
    pub fn review_pr(&self, review: &OwnerDocReview) -> Result<Option<i64>> {
        if let Some(conn) = self.open_read()? {
            let target: Option<i64> = conn
                .query_row(
                    "SELECT target_pr FROM owner_doc_reviews WHERE id = ?1",
                    params![review.id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            if target.is_some() {
                return Ok(target);
            }
        }
        let posted_at = review.posted_at.as_deref().unwrap_or(&review.submitted_at);
        Ok(self
            .publishes(&review.doc_id)?
            .into_iter()
            .rfind(|publish| !timestamp_after(&publish.published_at, posted_at))
            .and_then(|publish| publish.pr_number))
    }

    /// Stops watching a review for replies.
    pub fn close_reply_watch(&self, submission_id: &str) -> Result<()> {
        self.open_write()?.execute(
            "UPDATE owner_doc_reviews SET replies_closed_at = ?2
             WHERE id = ?1 AND replies_closed_at IS NULL",
            params![submission_id, now_rfc3339()],
        )?;
        Ok(())
    }

    /// GitHub comment ids of replies already forwarded to the owner.
    pub fn forwarded_reply_ids(&self, submission_id: &str) -> Result<BTreeSet<i64>> {
        let Some(conn) = self.open_read()? else {
            return Ok(BTreeSet::new());
        };
        let mut statement =
            conn.prepare("SELECT comment_id FROM owner_doc_review_replies WHERE review_id = ?1")?;
        let ids = statement
            .query_map(params![submission_id], |row| row.get(0))?
            .collect::<rusqlite::Result<BTreeSet<i64>>>()?;
        Ok(ids)
    }

    pub fn record_forwarded_replies(&self, submission_id: &str, comment_ids: &[i64]) -> Result<()> {
        let mut conn = self.open_write()?;
        let tx = conn.transaction()?;
        let now = now_rfc3339();
        for id in comment_ids {
            tx.execute(
                "INSERT OR IGNORE INTO owner_doc_review_replies (comment_id, review_id, forwarded_at)
                 VALUES (?1, ?2, ?3)",
                params![id, submission_id, now],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

const REVIEW_COLUMNS: &str = "id, status, pending_review_node_id, doc_id, commit_sha, blob_sha, \
     verdict, body, line_comment_count, file_comment_count, github_review_id, github_review_url, \
     submitted_at, delivered_to_session_id, posted_at, error, queued_at, hold, attempts, \
     next_attempt_ms, queued_ms, release_hold, share_id";
const DRAFT_COLUMNS: &str = "id, doc_id, commit_sha, line, quote, body, created_at, updated_at";

fn review_from_row(row: &Row<'_>) -> rusqlite::Result<OwnerDocReview> {
    Ok(OwnerDocReview {
        id: row.get(0)?,
        status: row.get(1)?,
        pending_review_node_id: row.get(2)?,
        doc_id: row.get(3)?,
        commit_sha: row.get(4)?,
        blob_sha: row.get(5)?,
        verdict: row.get(6)?,
        body: row.get(7)?,
        line_comment_count: row.get(8)?,
        file_comment_count: row.get(9)?,
        github_review_id: row.get(10)?,
        github_review_url: row.get(11)?,
        submitted_at: row.get(12)?,
        delivered_to_session_id: row.get(13)?,
        posted_at: row.get(14)?,
        error: row.get(15)?,
        queued_at: row.get(16)?,
        share_id: row.get(22)?,
        schedule: ReviewSchedule {
            hold: row.get::<_, i64>(17)? != 0,
            attempts: row.get(18)?,
            next_attempt_ms: row.get(19)?,
            queued_ms: row.get(20)?,
            release_hold: row.get::<_, i64>(21)? != 0,
        },
    })
}

fn draft_from_row(row: &Row<'_>) -> rusqlite::Result<OwnerDocDraft> {
    Ok(OwnerDocDraft {
        id: row.get(0)?,
        doc_id: row.get(1)?,
        commit_sha: row.get(2)?,
        line: row.get(3)?,
        quote: row.get(4)?,
        body: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

fn drafts_conn(conn: &Connection, doc_id: &str) -> Result<Vec<OwnerDocDraft>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {DRAFT_COLUMNS} FROM owner_doc_drafts WHERE doc_id = ?1 AND share_id IS NULL
         ORDER BY created_at, rowid"
    ))?;
    let rows = statement
        .query_map(params![doc_id], draft_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn get_draft_conn(
    conn: &Connection,
    doc_id: &str,
    draft_id: &str,
) -> Result<Option<OwnerDocDraft>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {DRAFT_COLUMNS} FROM owner_doc_drafts
                 WHERE doc_id = ?1 AND id = ?2 AND share_id IS NULL"
            ),
            params![doc_id, draft_id],
            draft_from_row,
        )
        .optional()?)
}

fn get_review_conn(conn: &Connection, submission_id: &str) -> Result<Option<OwnerDocReview>> {
    Ok(conn
        .query_row(
            &format!("SELECT {REVIEW_COLUMNS} FROM owner_doc_reviews WHERE id = ?1"),
            params![submission_id],
            review_from_row,
        )
        .optional()?)
}

fn random_hex(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    OsRng.fill_bytes(&mut buffer);
    buffer.iter().map(|byte| format!("{byte:02x}")).collect()
}

const DOC_COLUMNS: &str = "id, repo, path, pr_number, author_session_id, author_session_name, \
     title, note, retracted_at, created_at, updated_at";
const PUBLISH_COLUMNS: &str = "id, doc_id, commit_sha, blob_sha, session_id, review_requested, \
     published_at, checkout_root, review_dismissed_at, pr_number";

fn doc_from_row(row: &Row<'_>) -> rusqlite::Result<OwnerDoc> {
    Ok(OwnerDoc {
        id: row.get(0)?,
        repo: row.get(1)?,
        path: row.get(2)?,
        pr_number: row.get(3)?,
        author_session_id: row.get(4)?,
        author_session_name: row.get(5)?,
        title: row.get(6)?,
        note: row.get(7)?,
        retracted_at: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

fn publish_from_row(row: &Row<'_>) -> rusqlite::Result<OwnerDocPublish> {
    Ok(OwnerDocPublish {
        id: row.get(0)?,
        doc_id: row.get(1)?,
        commit_sha: row.get(2)?,
        blob_sha: row.get(3)?,
        session_id: row.get(4)?,
        review_requested: row.get::<_, i64>(5)? != 0,
        published_at: row.get(6)?,
        checkout_root: row.get(7)?,
        review_dismissed_at: row.get(8)?,
        pr_number: row.get(9)?,
    })
}

fn get_doc_conn(conn: &Connection, doc_id: &str) -> Result<Option<OwnerDoc>> {
    Ok(conn
        .query_row(
            &format!("SELECT {DOC_COLUMNS} FROM owner_docs WHERE id = ?1"),
            params![doc_id],
            doc_from_row,
        )
        .optional()?)
}

fn generate_owner_doc_id(conn: &Connection) -> Result<String> {
    for _ in 0..16 {
        let mut bytes = [0u8; 4];
        OsRng.fill_bytes(&mut bytes);
        let id: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        if get_doc_conn(conn, &id)?.is_none() {
            return Ok(id);
        }
    }
    bail!("could not allocate a unique doc id")
}

fn now_rfc3339() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned())
}

/// Content-addressed file cache: `<root>/{repo}/{commit_sha}/{path}`.
#[derive(Debug, Clone)]
pub struct DocCache {
    root: PathBuf,
}

impl DocCache {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn entry_path(&self, repo: &str, commit_sha: &str, path: &str) -> Result<PathBuf> {
        validate_repo_slug(repo)?;
        validate_repo_path(path)?;
        if !is_full_commit_sha(commit_sha) {
            bail!("invalid commit sha {commit_sha:?}");
        }
        Ok(self.root.join(repo).join(commit_sha).join(path))
    }

    pub fn get(&self, repo: &str, commit_sha: &str, path: &str) -> Option<Vec<u8>> {
        let entry = self.entry_path(repo, commit_sha, path).ok()?;
        let bytes = fs::read(&entry).ok()?;
        // mtime records the last use, which drives pruning.
        if let Ok(file) = fs::File::options().write(true).open(&entry) {
            let _ = file.set_modified(SystemTime::now());
        }
        Some(bytes)
    }

    pub fn put(&self, repo: &str, commit_sha: &str, path: &str, bytes: &[u8]) -> Result<()> {
        let entry = self.entry_path(repo, commit_sha, path)?;
        let parent = entry.parent().context("cache entry has no parent")?;
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
        let mut nonce = [0u8; 4];
        OsRng.fill_bytes(&mut nonce);
        let tmp = parent.join(format!(
            ".{}.{}.tmp",
            entry
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            nonce.iter().map(|b| format!("{b:02x}")).collect::<String>()
        ));
        fs::write(&tmp, bytes).with_context(|| format!("failed to write {}", tmp.display()))?;
        fs::rename(&tmp, &entry).with_context(|| format!("failed to move {}", entry.display()))?;
        Ok(())
    }

    /// Removes files unused for longer than `max_idle`, then empty directories.
    pub fn prune(&self, max_idle: Duration) -> Result<usize> {
        let cutoff = SystemTime::now()
            .checked_sub(max_idle)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        if !self.root.exists() {
            return Ok(0);
        }
        prune_dir(&self.root, cutoff, true)
    }
}

fn prune_dir(dir: &Path, cutoff: SystemTime, is_root: bool) -> Result<usize> {
    let mut removed = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let path = entry.path();
        if file_type.is_dir() {
            removed += prune_dir(&path, cutoff, false)?;
        } else if entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| modified < cutoff)
        {
            fs::remove_file(&path)?;
            removed += 1;
        }
    }
    if !is_root && fs::read_dir(dir)?.next().is_none() {
        let _ = fs::remove_dir(dir);
    }
    Ok(removed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocKind {
    Html,
    Markdown,
    Text,
}

pub fn doc_kind(path: &str) -> DocKind {
    let extension = path
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, extension)| extension.to_ascii_lowercase());
    match extension.as_deref() {
        Some("html" | "htm") => DocKind::Html,
        Some("md" | "markdown") => DocKind::Markdown,
        _ => DocKind::Text,
    }
}

/// The page served by the doc reader, with `injection` (the review client)
/// just before `</body>`. HTML keeps every byte of the owner's document
/// apart from the inserted `data-sm-line` attributes; markdown carries the
/// same attributes from its source offsets.
pub fn render_doc_page(path: &str, title: &str, bytes: &[u8], injection: &str) -> Vec<u8> {
    use crate::owner_doc_render::{
        annotate_html_lines, find_body_end, inject_before_body_end, render_markdown_with_lines,
    };
    let shell = |body: String| {
        let page = doc_shell(title, &body).into_bytes();
        let body_end = find_body_end(&page);
        inject_before_body_end(page, body_end, injection)
    };
    match doc_kind(path) {
        DocKind::Html => {
            let annotated = annotate_html_lines(bytes);
            inject_before_body_end(annotated.bytes, annotated.body_end, injection)
        }
        DocKind::Markdown => shell(format!(
            "<article>\n{}</article>",
            render_markdown_with_lines(&String::from_utf8_lossy(bytes))
        )),
        DocKind::Text => shell(format!(
            "<pre>{}</pre>",
            escape_html(&String::from_utf8_lossy(bytes))
        )),
    }
}

pub(crate) fn doc_shell(title: &str, body: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title}</title>
<style>
:root {{ color-scheme: light; color: #20201e; background: #fcfcfb; }}
:root[data-theme=dark] {{ color-scheme: dark; color: #e6e4de; background: #1b1b19; }}
@media screen and (prefers-color-scheme: dark) {{
  :root:not([data-theme]) {{ color-scheme: dark; color: #e6e4de; background: #1b1b19; }}
}}
@media print {{ :root, :root[data-theme=dark] {{ color-scheme: light; color: #20201e; background: white; }} }}
body {{ margin: 0 auto; max-width: 46rem; padding: 1.5rem 1rem 4rem;
  font: 16px/1.6 -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif; }}
pre, code {{ font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 0.9em; }}
pre {{ overflow-x: auto; padding: 0.75rem; border-radius: 6px;
  background: color-mix(in srgb, currentColor 7%, transparent); white-space: pre; }}
body > pre {{ white-space: pre-wrap; word-break: break-word; }}
table {{ border-collapse: collapse; display: block; overflow-x: auto; }}
th, td {{ border: 1px solid color-mix(in srgb, currentColor 25%, transparent); padding: 0.3rem 0.6rem; }}
blockquote {{ margin-left: 0; padding-left: 1rem;
  border-left: 3px solid color-mix(in srgb, currentColor 25%, transparent); }}
img {{ max-width: 100%; }}
.sm-meta {{ margin: 0 0 1rem; font-size: 0.85em; opacity: 0.7; }}
</style>
</head>
<body>
{body}
</body>
</html>
"#,
        title = escape_html(title)
    )
}

/// The owner pages' shell (`/history`, `/t/…`, and the web watch): the sm
/// Watch app's palette (`android-app/.../ui/theme/Color.kt`), cards with a
/// colored left edge, sans for human text and mono for machine text, and
/// the **Inbox · Watch · History · Guestbook** top bar. `active_tab` is
/// `"inbox"`, `"watch"`, `"history"`, `"guestbook"`, or anything else for none.
pub fn page_shell(title: &str, active_tab: &str, body: &str) -> String {
    page_shell_with_status(title, active_tab, "", body)
}

/// [`page_shell`] with `status` (HTML) at the right end of the top bar. A
/// request from the phone app gets no top bar ([`IN_APP`]).
pub fn page_shell_with_status(title: &str, active_tab: &str, status: &str, body: &str) -> String {
    let tab = |name: &str, href: &str, label: &str| {
        let class = if name == active_tab { "tab on" } else { "tab" };
        format!(r#"<a class="{class}" href="{href}">{label}</a>"#)
    };
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title}</title>
<style>
:root {{ color-scheme: dark;
  --k0: #09090D; --k1: #121219; --k2: #181820; --k3: #1E1E28; --kl: #2B2B37;
  --kt: #F5F7FA; --kt2: #ADB2C2; --kt3: #777C8B;
  --kc: #5EE7FF; --kg: #4ADE80; --ka: #FBBF24; --kr: #FB7185; --kv: #A78BFA;
  --sans: -apple-system, BlinkMacSystemFont, "Segoe UI", Helvetica, Arial, sans-serif;
  --mono: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; }}
* {{ box-sizing: border-box; }}
body {{ margin: 0; background: var(--k0); color: var(--kt); font: 14px/1.45 var(--sans);
  -webkit-text-size-adjust: 100%; }}
a {{ color: inherit; text-decoration: none; }}
.wrap {{ max-width: 60rem; margin: 0 auto; padding: 0 12px 48px; }}
.top {{ position: sticky; top: 0; z-index: 1; background: var(--k0); display: flex;
  align-items: center; flex-wrap: wrap; gap: 16px; padding: 12px 4px 10px; margin-bottom: 12px;
  border-bottom: 1px solid var(--kl); }}
.brand {{ font: 700 15px var(--mono); color: var(--kc); }}
.tab {{ color: var(--kt3); padding-bottom: 2px; }}
.tab.on {{ color: var(--kt); border-bottom: 2px solid var(--kc); }}
.sp {{ flex: 1; }}
.m {{ font: 12px var(--mono); color: var(--kt3); letter-spacing: .01em; }}
.mt {{ font: 12.5px var(--mono); color: var(--kt); }}
.lk {{ text-decoration: underline dotted var(--kt3); text-underline-offset: 3px; }}
.lk:hover {{ text-decoration-color: var(--kc); }}
.big {{ font-size: 15px; font-weight: 600; }}
.dim {{ color: var(--kt3); }}
.row {{ display: flex; align-items: baseline; gap: 8px; flex-wrap: wrap; }}
.card {{ background: var(--k1); border-radius: 10px; padding: 9px 11px 9px 12px; margin: 0 0 8px;
  border-left: 3px solid var(--kl); overflow-wrap: anywhere; }}
.card.c {{ border-left-color: var(--kc); }} .card.a {{ border-left-color: var(--ka); }}
.card.r {{ border-left-color: var(--kr); }} .card.g {{ border-left-color: var(--kg); }}
.chip {{ font: 11px var(--mono); border-radius: 999px; padding: 0 7px; border: 1px solid var(--kl);
  color: var(--kt2); white-space: nowrap; }}
.chip.c {{ color: var(--kc); border-color: #143744; background: #0f2530; }}
.chip.a {{ color: var(--ka); border-color: #4a3a12; background: #221b08; }}
.chip.r {{ color: var(--kr); border-color: #4c2029; background: #22101a; }}
.chip.g {{ color: var(--kg); border-color: #1d4a2e; background: #0d2016; }}
.chip.v {{ color: var(--kv); border-color: #33295a; }}
.dot {{ display: inline-block; width: 7px; height: 7px; border-radius: 50%; margin: 0 4px 1px 0;
  vertical-align: middle; background: var(--kt3); }}
.dot.working {{ background: var(--kg); box-shadow: 0 0 6px var(--kg); }}
.dot.stopped {{ background: none; border: 1px solid var(--kt3); }}
.dot.retired {{ background: none; border: 1px dashed var(--kt3); }}
.sec {{ margin: 8px 0 0; padding: 7px 0 0; border-top: 1px solid var(--k3); display: grid;
  grid-template-columns: 64px 1fr; gap: 4px 8px; }}
.lbl {{ font: 9.5px var(--mono); letter-spacing: .12em; color: var(--kt3); text-transform: uppercase;
  padding-top: 3px; }}
.strip {{ background: var(--k2); border-radius: 8px; padding: 8px 10px; margin: 8px 0 10px; }}
.bar {{ display: flex; align-items: center; gap: 10px; flex-wrap: wrap; margin: 0 0 12px; }}
.bar form {{ display: flex; gap: 6px; flex-wrap: wrap; }}
.bar input {{ font: 12px var(--mono); color: var(--kt); background: var(--k1); border: 1px solid var(--kl);
  border-radius: 6px; padding: 3px 7px; width: 9.5rem; }}
.bar button {{ font: 12px var(--mono); color: var(--kc); background: var(--k2); border: 1px solid var(--kl);
  border-radius: 6px; padding: 3px 9px; }}
.tl {{ display: grid; grid-template-columns: max-content 1fr; gap: 5px 12px; margin: 6px 0 0 4px;
  padding-left: 10px; border-left: 1px solid var(--kl); overflow-wrap: anywhere; }}
.pager {{ display: flex; gap: 16px; margin-top: 14px; }}
h2.lbl {{ margin: 18px 0 4px; font-weight: 400; }}
@media (max-width: 480px) {{
  .sec {{ grid-template-columns: 1fr; gap: 1px 0; }} .sec .lbl {{ padding-top: 5px; }}
  .tl {{ grid-template-columns: 1fr; gap: 0; }} .tl > .m {{ margin-top: 6px; }}
}}
</style>
</head>
<body>
<div class="wrap">
{nav}{body}
</div>
</body>
</html>
"#,
        title = escape_html(title),
        nav = if in_app() {
            String::new()
        } else {
            format!(
                "<nav class=\"top\"><a class=\"brand\" href=\"/\">sm</a>{}{}{}{}<span class=\"sp\"></span>{status}</nav>\n",
                tab("inbox", "/inbox", "Inbox"),
                tab("watch", "/", "Watch"),
                tab("history", "/history", "History"),
                tab("guestbook", "/guestbook", "Guestbook"),
            )
        },
    )
}

tokio::task_local! {
    /// True while serving a request from the phone app's Access application
    /// (set by the router's `mark_in_app` layer).
    pub static IN_APP: bool;
}

/// The phone app has its own tabs, so its pages carry no web top bar (1782 J4).
fn in_app() -> bool {
    IN_APP.try_with(|value| *value).unwrap_or(false)
}

pub fn escape_html(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// Title when `--title` is not given: the HTML `<title>`, the first markdown
/// heading, or the file name.
pub fn default_doc_title(path: &str, bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let found = match doc_kind(path) {
        DocKind::Html => html_title(&text),
        DocKind::Markdown => text.lines().find_map(|line| {
            let heading = line.trim_start().strip_prefix('#')?;
            let heading = heading.trim_start_matches('#');
            heading
                .starts_with(' ')
                .then(|| heading.trim().trim_end_matches('#').trim().to_owned())
        }),
        DocKind::Text => None,
    };
    found
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| path.rsplit('/').next().unwrap_or(path).to_owned())
}

fn html_title(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let open = lower.find("<title")?;
    let start = open + lower[open..].find('>')? + 1;
    let end = start + lower[start..].find("</title")?;
    let raw = text[start..end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    Some(decode_basic_entities(&raw))
}

fn decode_basic_entities(value: &str) -> String {
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn page_shell_drops_the_top_bar_only_in_the_app() {
        let nav = r#"<nav class="top">"#;
        assert!(page_shell("History", "history", "<p>x</p>").contains(nav));
        let in_app = IN_APP
            .scope(true, async { page_shell("History", "history", "<p>x</p>") })
            .await;
        assert!(!in_app.contains(nav));
        assert!(in_app.contains("<p>x</p>"));
        let browser = IN_APP
            .scope(false, async {
                page_shell("History", "history", "<p>x</p>")
            })
            .await;
        assert!(browser.contains(nav));
    }

    fn store() -> (OwnerDocStore, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "sm-owner-docs-{}-{}",
            std::process::id(),
            OsRng.next_u64()
        ));
        fs::create_dir_all(&dir).unwrap();
        (OwnerDocStore::new(dir.join("message_queue.db")), dir)
    }

    #[test]
    fn concurrent_schema_initialization_preserves_publish_backfill() {
        for legacy in [false, true] {
            let (store, dir) = store();
            if legacy {
                store.publish(publish(Some(7), "a", "1"), |_| true).unwrap();
                let conn = Connection::open(&store.db_path).unwrap();
                conn.execute_batch(
                    "ALTER TABLE owner_doc_publishes DROP COLUMN checkout_root;
                     ALTER TABLE owner_doc_publishes DROP COLUMN review_dismissed_at;
                     ALTER TABLE owner_doc_publishes DROP COLUMN pr_number;
                     ALTER TABLE owner_doc_reviews DROP COLUMN posted_at;
                     ALTER TABLE owner_doc_reviews DROP COLUMN reopen_target;
                     ALTER TABLE owner_doc_reviews DROP COLUMN assigned_session_id;
                     ALTER TABLE owner_doc_reviews DROP COLUMN assigned_pr_number;
                     ALTER TABLE owner_doc_reviews DROP COLUMN target_base;
                     ALTER TABLE owner_doc_reviews DROP COLUMN target_tip;
                     ALTER TABLE owner_doc_reviews DROP COLUMN target_pr;
                     ALTER TABLE owner_doc_reviews DROP COLUMN replies_closed_at;",
                )
                .unwrap();
            }
            let barrier = std::sync::Barrier::new(8);
            std::thread::scope(|scope| {
                let handles: Vec<_> = (0..8)
                    .map(|_| {
                        scope.spawn(|| {
                            let conn = Connection::open(&store.db_path).unwrap();
                            conn.busy_timeout(std::time::Duration::from_secs(5))
                                .unwrap();
                            barrier.wait();
                            init_owner_docs_schema(&conn)
                        })
                    })
                    .collect();
                for handle in handles {
                    handle.join().unwrap().unwrap();
                }
            });
            let conn = store.open_write().unwrap();
            if legacy {
                let pr: i64 = conn
                    .query_row("SELECT pr_number FROM owner_doc_publishes", [], |r| {
                        r.get(0)
                    })
                    .unwrap();
                assert_eq!(pr, 7);
            }
            drop(conn);
            fs::remove_dir_all(dir).unwrap();
        }
    }

    fn publish(pr: Option<i64>, commit: &str, blob: &str) -> PublishOwnerDoc {
        PublishOwnerDoc {
            repo: "acme/widgets".into(),
            path: "specs/memo.html".into(),
            pr_number: pr,
            session_id: "agent001".into(),
            session_name: Some("memo-writer".into()),
            title: "Memo".into(),
            note: None,
            commit_sha: commit.repeat(40),
            blob_sha: blob.repeat(40),
            review_requested: false,
            checkout_root: None,
        }
    }

    #[test]
    fn republishing_the_same_key_adds_a_publish_event_not_a_doc() {
        let (store, dir) = store();
        let first = store.publish(publish(Some(7), "a", "1"), |_| true).unwrap();
        assert!(first.created);
        let mut again = publish(Some(7), "b", "2");
        again.title = "Memo v2".into();
        again.note = Some("addressed comments".into());
        let second = store.publish(again, |_| true).unwrap();
        assert!(!second.created);
        assert_eq!(second.doc.id, first.doc.id);
        assert_eq!(second.doc.title, "Memo v2");
        assert_eq!(second.doc.note.as_deref(), Some("addressed comments"));
        assert_eq!(store.publishes(&first.doc.id).unwrap().len(), 2);

        // A different PR, or no PR, for the same path is a different doc.
        let other_pr = store.publish(publish(Some(8), "c", "3"), |_| true).unwrap();
        let no_pr = store.publish(publish(None, "d", "4"), |_| true).unwrap();
        let no_pr_again = store.publish(publish(None, "e", "4"), |_| true).unwrap();
        assert!(other_pr.created && no_pr.created && !no_pr_again.created);
        assert_ne!(other_pr.doc.id, first.doc.id);
        assert_ne!(no_pr.doc.id, other_pr.doc.id);
        assert_eq!(no_pr_again.doc.id, no_pr.doc.id);
        assert!(is_owner_doc_id(&first.doc.id));

        let summaries = store.summaries(None, false).unwrap();
        assert_eq!(summaries.len(), 3);
        let memo = summaries.iter().find(|s| s.doc.id == first.doc.id).unwrap();
        assert_eq!(memo.publish_count, 2);
        assert_eq!(memo.latest_commit_sha, "b".repeat(40));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn concurrent_publishes_preserve_one_doc_and_every_revision() {
        let (store, dir) = store();
        store.ensure_schema().unwrap();
        let barrier = std::sync::Barrier::new(8);
        let results = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        (0..20)
                            .map(|_| store.publish(publish(Some(7), "a", "1"), |_| true))
                            .collect::<Result<Vec<_>>>()
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|handle| handle.join().unwrap().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(results.iter().filter(|p| p.created).count(), 1);
        let id = &results[0].doc.id;
        assert!(results.iter().all(|p| &p.doc.id == id));
        assert_eq!(store.publishes(id).unwrap().len(), 160);
        assert_eq!(store.summaries(None, false).unwrap().len(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn republish_takes_authorship_only_from_a_gone_author() {
        let (store, dir) = store();
        let first = store.publish(publish(Some(7), "a", "1"), |_| true).unwrap();
        let by = |session: &str, name: &str, commit: &str| {
            let mut request = publish(Some(7), commit, "1");
            request.session_id = session.into();
            request.session_name = Some(name.into());
            request
        };

        // A live author keeps the doc when another agent republishes it.
        let kept = store
            .publish(by("agent002", "helper", "b"), |author| {
                assert_eq!(author, "agent001");
                true
            })
            .unwrap();
        assert_eq!(kept.doc.author_session_id, "agent001");
        assert_eq!(kept.doc.author_session_name.as_deref(), Some("memo-writer"));

        // A retired or unknown author hands it to the republishing session.
        let moved = store
            .publish(by("agent003", "memo-writer-2", "c"), |_| false)
            .unwrap();
        assert_eq!(moved.doc.id, first.doc.id);
        assert_eq!(moved.doc.author_session_id, "agent003");
        assert_eq!(
            moved.doc.author_session_name.as_deref(),
            Some("memo-writer-2")
        );
        let summaries = store
            .summaries(Some(&["agent003".to_owned()].into()), false)
            .unwrap();
        assert_eq!(summaries.len(), 1);
        assert_eq!(
            summaries[0].publisher_ids,
            ["agent001".into(), "agent002".into(), "agent003".into()].into()
        );

        // The author republishing its own doc never asks about liveness.
        store
            .publish(by("agent003", "memo-writer-2", "d"), |_| {
                panic!("liveness checked for the author's own republish")
            })
            .unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rollback_hand_off_restores_all_successor_docs_and_assigned_reviews() {
        let (store, dir) = store();
        let mut open_req = publish(Some(7), "a", "1");
        open_req.review_requested = true;
        let open_doc = store.publish(open_req, |_| true).unwrap().doc;

        let mut dismissed_req = publish(Some(8), "b", "2");
        dismissed_req.path = "specs/second.html".into();
        dismissed_req.review_requested = true;
        let dismissed_doc = store.publish(dismissed_req, |_| true).unwrap().doc;

        let mut retracted_req = publish(Some(9), "c", "3");
        retracted_req.path = "specs/third.html".into();
        retracted_req.review_requested = true;
        let retracted_doc = store.publish(retracted_req, |_| true).unwrap().doc;

        // Also seed an assigned review on open_doc that hand_off moves.
        store
            .begin_review(
                "sub-rb00001",
                &open_doc.id,
                &"a".repeat(40),
                &"1".repeat(40),
                OwnerDocVerdict::Comment,
                None,
            )
            .unwrap();
        store
            .finish_review(
                "sub-rb00001",
                &PostedOwnerDocReview {
                    github_review_id: Some(11),
                    github_review_url: "https://github.com/acme/widgets/pull/7".into(),
                    posted_at: Some("2025-01-01T00:00:00Z".into()),
                    line_comment_count: 1,
                    file_comment_count: 0,
                    draft_ids: Vec::new(),
                    wake: None,
                },
            )
            .unwrap();
        assert!(store.assign_review("sub-rb00001", "agent001").unwrap());
        // Republish open_doc with --review so it has an open review request
        // after the earlier assigned review.
        let mut open_req_v2 = publish(Some(7), "d", "4");
        open_req_v2.review_requested = true;
        store.publish(open_req_v2, |_| true).unwrap();

        // Forward hand_off moves all three open-review docs and the assigned review.
        store.hand_off("agent001", "succ0001", "succ-h2").unwrap();
        for id in [&open_doc.id, &dismissed_doc.id, &retracted_doc.id] {
            let doc = store.get(id).unwrap().unwrap();
            assert_eq!(doc.author_session_id, "succ0001");
            assert_eq!(doc.author_session_name.as_deref(), Some("succ-h2"));
        }
        assert_eq!(
            store.assigned_doc_session(&open_doc.id).unwrap().as_deref(),
            Some("succ0001")
        );

        // Before rollback runs, dismissed_doc is dismissed, retracted_doc is
        // retracted, and open_doc receives a posted review (closing its request).
        assert!(store.dismiss_review(&dismissed_doc.id).unwrap());
        assert!(store.retract(&retracted_doc.id).unwrap().is_some());
        store
            .begin_review(
                "sub-rb00002",
                &open_doc.id,
                &"d".repeat(40),
                &"4".repeat(40),
                OwnerDocVerdict::Approve,
                None,
            )
            .unwrap();
        store
            .finish_review(
                "sub-rb00002",
                &PostedOwnerDocReview {
                    github_review_id: Some(12),
                    github_review_url: "https://github.com/acme/widgets/pull/7".into(),
                    posted_at: Some("2026-12-07T00:00:00Z".into()),
                    line_comment_count: 0,
                    file_comment_count: 0,
                    draft_ids: Vec::new(),
                    wake: None,
                },
            )
            .unwrap();

        // Rollback must still restore every doc and assigned review to agent001,
        // and remain idempotent when repeated.
        for _ in 0..2 {
            store
                .rollback_hand_off("succ0001", "agent001", "memo-writer")
                .unwrap();
            for id in [&open_doc.id, &dismissed_doc.id, &retracted_doc.id] {
                let doc = store.get(id).unwrap().unwrap();
                assert_eq!(doc.author_session_id, "agent001");
                assert_eq!(doc.author_session_name.as_deref(), Some("memo-writer"));
            }
            assert_eq!(
                store.assigned_doc_session(&open_doc.id).unwrap().as_deref(),
                Some("agent001")
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn state_moves_new_read_updated_only_when_the_blob_changes() {
        let (store, dir) = store();
        let state = |id: &str| store.summary(id).unwrap().unwrap().state;
        let doc = store
            .publish(publish(Some(7), "a", "1"), |_| true)
            .unwrap()
            .doc;
        assert_eq!(state(&doc.id), OwnerDocState::New);
        store.record_view(&doc.id, &"1".repeat(40)).unwrap();
        assert_eq!(state(&doc.id), OwnerDocState::Read);
        // A push that doesn't touch the file: new commit, same blob.
        store.publish(publish(Some(7), "b", "1"), |_| true).unwrap();
        assert_eq!(state(&doc.id), OwnerDocState::Read);
        store.publish(publish(Some(7), "c", "2"), |_| true).unwrap();
        assert_eq!(state(&doc.id), OwnerDocState::Updated);
        store.record_view(&doc.id, &"2".repeat(40)).unwrap();
        assert_eq!(state(&doc.id), OwnerDocState::Read);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_newer_copy_of_the_same_file_retires_the_unread_pr_copy() {
        let (store, dir) = store();
        let state = |id: &str| store.summary(id).unwrap().unwrap().state;
        let pr_copy = store
            .publish(publish(Some(7), "a", "1"), |_| true)
            .unwrap()
            .doc;
        assert_eq!(state(&pr_copy.id), OwnerDocState::New);
        // Merged, then published again from main: a second doc, same file.
        let main_copy = store
            .publish(publish(None, "b", "2"), |_| true)
            .unwrap()
            .doc;
        assert_ne!(main_copy.id, pr_copy.id);
        assert_eq!(state(&pr_copy.id), OwnerDocState::Read);
        assert_eq!(state(&main_copy.id), OwnerDocState::New);
        // A review request on the older copy still stands.
        let mut asked = publish(Some(7), "c", "3");
        asked.review_requested = true;
        store.publish(asked, |_| true).unwrap();
        store.publish(publish(None, "d", "4"), |_| true).unwrap();
        assert_eq!(state(&pr_copy.id), OwnerDocState::ReviewRequested);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn state_rules_cover_review_requested_and_reviewed() {
        let publish = |blob: &str, at: &str, review_requested| OwnerDocPublish {
            id: 1,
            doc_id: "d".into(),
            commit_sha: "c".into(),
            blob_sha: blob.into(),
            session_id: "s".into(),
            review_requested,
            published_at: at.into(),
            checkout_root: None,
            review_dismissed_at: None,
            pr_number: None,
        };
        let first = publish("b1", "2026-09-24T10:00:00Z", true);
        let mut inputs = OwnerDocStateInputs {
            publishes: vec![&first],
            ..Default::default()
        };
        assert_eq!(
            derive_owner_doc_state(&inputs),
            OwnerDocState::ReviewRequested
        );
        inputs.posted_reviews = vec![("b1", "2026-09-24T11:00:00Z")];
        assert_eq!(derive_owner_doc_state(&inputs), OwnerDocState::Reviewed);
        // Asking again for the same blob is a new request.
        let again = publish("b1", "2026-09-24T12:00:00Z", true);
        inputs.publishes.push(&again);
        assert_eq!(
            derive_owner_doc_state(&inputs),
            OwnerDocState::ReviewRequested
        );
    }

    #[test]
    fn last_viewed_at_moves_with_each_view() {
        let (store, dir) = store();
        assert_eq!(store.last_viewed_at("doc1", "blob").unwrap(), None);
        store.record_view("doc1", "blob").unwrap();
        let first = store.last_viewed_at("doc1", "blob").unwrap().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        store.record_view("doc1", "blob").unwrap();
        let second = store.last_viewed_at("doc1", "blob").unwrap().unwrap();
        let parse = |at: &str| OffsetDateTime::parse(at, &Rfc3339).unwrap();
        assert!(parse(&second) > parse(&first), "{first} then {second}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dismissed_request_is_not_review_requested() {
        let (store, dir) = store();
        let mut request = publish(Some(7), "a", "1");
        request.review_requested = true;
        request.checkout_root = Some("/Users/owner/repo".into());
        let published = store.publish(request, |_| true).unwrap();
        let id = published.doc.id;
        assert_eq!(
            published.publish.checkout_root.as_deref(),
            Some("/Users/owner/repo")
        );
        assert_eq!(
            store.summary(&id).unwrap().unwrap().state,
            OwnerDocState::ReviewRequested
        );
        assert!(store.dismiss_review(&id).unwrap());
        assert!(!store.dismiss_review(&id).unwrap(), "only once");
        // Falls through to the next rule: nobody has viewed it, so New.
        assert_eq!(
            store.summary(&id).unwrap().unwrap().state,
            OwnerDocState::New
        );
        let latest = store.publishes(&id).unwrap().pop().unwrap();
        assert!(latest.review_dismissed_at.is_some());
        // A new --review publish asks again, without a second notification
        // (sm#2466).
        let mut again = publish(Some(7), "b", "2");
        again.review_requested = true;
        let again = store.publish(again, |_| true).unwrap().publish;
        assert_eq!(
            store.summary(&id).unwrap().unwrap().state,
            OwnerDocState::ReviewRequested
        );
        let round = store.review_round(again.id).unwrap().unwrap();
        assert!(round.repeats && round.current);
        // A request on another PR notifies.
        let mut next_pr = publish(Some(8), "c", "3");
        next_pr.review_requested = true;
        let next_pr = store.publish(next_pr, |_| true).unwrap().publish;
        let round = store.review_round(next_pr.id).unwrap().unwrap();
        assert!(!round.repeats && round.current);
        // A plain publish has nothing to dismiss.
        store.publish(publish(Some(7), "d", "4"), |_| true).unwrap();
        assert!(!store.dismiss_review(&id).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn owner_hears_once_per_round() {
        let publish = |id, at: &str, pr, review_requested| OwnerDocPublish {
            id,
            doc_id: "d".into(),
            commit_sha: "c".into(),
            blob_sha: format!("b{id}"),
            session_id: "s".into(),
            review_requested,
            published_at: at.into(),
            checkout_root: None,
            review_dismissed_at: None,
            pr_number: pr,
        };
        let plain = publish(1, "2026-10-20T20:00:00Z", Some(7), false);
        let first = publish(2, "2026-10-20T20:05:00Z", Some(7), true);
        let mut second = publish(3, "2026-10-20T20:10:00Z", Some(7), true);
        second.review_dismissed_at = Some("2026-10-20T20:12:00Z".into());
        let third = publish(4, "2026-10-20T20:15:00Z", Some(7), true);
        let after_review = publish(5, "2026-10-20T21:00:00Z", Some(7), true);
        let other_pr = publish(6, "2026-10-20T21:05:00Z", Some(8), true);
        let all = [&plain, &first, &second, &third, &after_review, &other_pr];
        let posted = [("b4", "2026-10-20T20:30:00Z")];
        assert!(!repeats_review_request(&all, 0, &posted), "plain publish");
        assert!(!repeats_review_request(&all, 1, &posted), "first notifies");
        assert!(repeats_review_request(&all, 2, &posted));
        // No review needed is not a review: the round goes on.
        assert!(repeats_review_request(&all, 3, &posted));
        // A posted review starts the next round.
        assert!(!repeats_review_request(&all, 4, &posted));
        assert!(!repeats_review_request(&all, 5, &posted), "a new PR");
    }

    #[test]
    fn old_publish_tables_gain_the_new_columns() {
        let (store, dir) = store();
        let conn = Connection::open(dir.join("message_queue.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE owner_doc_publishes (id INTEGER PRIMARY KEY, doc_id TEXT NOT NULL,
               commit_sha TEXT NOT NULL, blob_sha TEXT NOT NULL, session_id TEXT NOT NULL,
               review_requested INTEGER NOT NULL DEFAULT 0, published_at TEXT NOT NULL);",
        )
        .unwrap();
        drop(conn);
        store.ensure_schema().unwrap();
        store.ensure_schema().unwrap();
        store.publish(publish(Some(7), "a", "1"), |_| true).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn finishing_a_review_deletes_its_drafts_and_queues_one_wake() {
        let (store, dir) = store();
        let doc = store
            .publish(publish(Some(7), "a", "1"), |_| true)
            .unwrap()
            .doc;
        let (sha, other_sha) = ("a".repeat(40), "b".repeat(40));
        let draft = store
            .create_draft(&doc.id, &sha, Some(3), "the quote", "fix this")
            .unwrap();
        assert_eq!(draft.line, Some(3));
        let edited = store
            .update_draft(&doc.id, &draft.id, "fix this, please")
            .unwrap()
            .unwrap();
        assert_eq!(edited.body, "fix this, please");
        let later = store
            .create_draft(&doc.id, &other_sha, None, "", "later")
            .unwrap();
        assert!(store
            .update_draft("ffffffff", &draft.id, "x")
            .unwrap()
            .is_none());

        let (row, inserted) = store
            .begin_review(
                "sub-00000001",
                &doc.id,
                &sha,
                &"1".repeat(40),
                OwnerDocVerdict::Comment,
                None,
            )
            .unwrap();
        assert!(inserted);
        assert_eq!(row.status, "submitting");
        // A retry of the same submission gets the stored row back.
        let (_, inserted) = store
            .begin_review(
                "sub-00000001",
                &doc.id,
                &sha,
                &"1".repeat(40),
                OwnerDocVerdict::Approve,
                None,
            )
            .unwrap();
        assert!(!inserted);
        assert_eq!(store.pending_reviews().unwrap().len(), 1);

        let posted = PostedOwnerDocReview {
            github_review_id: Some(99),
            github_review_url: "https://github.com/acme/widgets/pull/7#pullrequestreview-99".into(),
            posted_at: None,
            line_comment_count: 1,
            file_comment_count: 0,
            draft_ids: vec![draft.id.clone()],
            wake: Some(("agent001".into(), "[sm review] ...".into())),
        };
        let (row, changed) = store.finish_review("sub-00000001", &posted).unwrap();
        assert!(changed);
        assert_eq!(row.status, "posted");
        assert_eq!(row.verdict, "comment");
        assert_eq!(row.delivered_to_session_id.as_deref(), Some("agent001"));
        let (_, changed) = store.finish_review("sub-00000001", &posted).unwrap();
        assert!(!changed, "a second finish is a no-op");
        assert_eq!(store.drafts(&doc.id).unwrap(), vec![later]);
        let conn = Connection::open(dir.join("message_queue.db")).unwrap();
        let wakes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM message_queue
                 WHERE id = 'owner-review-sub-00000001' AND target_session_id = 'agent001'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(wakes, 1);
        let summary = store.summary(&doc.id).unwrap().unwrap();
        assert_eq!(summary.state, OwnerDocState::Reviewed);
        assert!(!summary.review_undelivered);

        // A review nobody could take is recorded as undelivered.
        store
            .begin_review(
                "sub-00000002",
                &doc.id,
                &sha,
                &"1".repeat(40),
                OwnerDocVerdict::Comment,
                None,
            )
            .unwrap();
        let undelivered = PostedOwnerDocReview {
            wake: None,
            draft_ids: Vec::new(),
            ..posted
        };
        store.finish_review("sub-00000002", &undelivered).unwrap();
        assert!(store.summary(&doc.id).unwrap().unwrap().review_undelivered);
        assert_eq!(
            store.review_awaiting_agent(&doc.id).unwrap().unwrap().id,
            "sub-00000002"
        );
        store
            .begin_review(
                "sub-00000003",
                &doc.id,
                &sha,
                "x",
                OwnerDocVerdict::Comment,
                None,
            )
            .unwrap();
        store.fail_review("sub-00000003").unwrap();
        assert_eq!(
            store.review("sub-00000003").unwrap().unwrap().status,
            "failed"
        );
        assert!(store
            .delete_draft(&doc.id, &store.drafts(&doc.id).unwrap()[0].id)
            .unwrap());
        assert!(store.drafts(&doc.id).unwrap().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn retract_hides_until_republished() {
        let (store, dir) = store();
        let doc = store
            .publish(publish(None, "a", "1"), |_| true)
            .unwrap()
            .doc;
        let retracted = store.retract(&doc.id).unwrap().unwrap();
        assert!(retracted.retracted_at.is_some());
        assert!(store.summaries(None, false).unwrap().is_empty());
        assert_eq!(store.summaries(None, true).unwrap().len(), 1);
        store.publish(publish(None, "b", "1"), |_| true).unwrap();
        assert_eq!(store.summaries(None, false).unwrap().len(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn summaries_filter_by_author() {
        let (store, dir) = store();
        store.publish(publish(None, "a", "1"), |_| true).unwrap();
        let mut other = publish(Some(3), "b", "2");
        other.session_id = "agent002".into();
        store.publish(other, |_| true).unwrap();
        let authors = BTreeSet::from(["agent002".to_owned()]);
        let mine = store.summaries(Some(&authors), false).unwrap();
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].doc.pr_number, Some(3));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_db_reads_as_empty() {
        let store = OwnerDocStore::new(std::env::temp_dir().join("sm-owner-docs-absent/q.db"));
        assert!(store.summaries(None, true).unwrap().is_empty());
        assert!(store.get("abcd1234").unwrap().is_none());
    }

    #[test]
    fn git_blob_sha_matches_git() {
        // `printf 'hello\n' | git hash-object --stdin`
        assert_eq!(
            git_blob_sha(b"hello\n"),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
        // `git hash-object /dev/null`
        assert_eq!(
            git_blob_sha(b""),
            "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
        );
    }

    #[test]
    fn path_and_repo_validation_rejects_traversal() {
        assert!(validate_repo_path("specs/memo.html").is_ok());
        for bad in ["", "/etc/passwd", "../x", "a/../b", "a//b", "a/./b", "a\\b"] {
            assert!(validate_repo_path(bad).is_err(), "{bad}");
        }
        assert!(validate_repo_slug("rajeshgoli/session-manager").is_ok());
        for bad in ["noslash", "a/b/c", "../b", "a/..", "a b/c"] {
            assert!(validate_repo_slug(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn cache_round_trips_and_prunes_idle_entries() {
        let (_, dir) = store();
        let cache = DocCache::new(dir.join("doc_cache"));
        let sha = "a".repeat(40);
        assert!(cache.get("acme/widgets", &sha, "docs/memo.md").is_none());
        cache
            .put("acme/widgets", &sha, "docs/memo.md", b"# Memo\n")
            .unwrap();
        assert_eq!(
            cache.get("acme/widgets", &sha, "docs/memo.md").unwrap(),
            b"# Memo\n"
        );
        assert!(cache
            .put("acme/widgets", "HEAD", "docs/memo.md", b"")
            .is_err());
        assert!(cache.put("acme/widgets", &sha, "../escape", b"").is_err());
        assert_eq!(cache.prune(Duration::from_secs(3600)).unwrap(), 0);
        let entry = cache
            .root()
            .join("acme/widgets")
            .join(&sha)
            .join("docs/memo.md");
        fs::File::options()
            .write(true)
            .open(&entry)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(7200))
            .unwrap();
        assert_eq!(cache.prune(Duration::from_secs(3600)).unwrap(), 1);
        assert!(!cache.root().join("acme").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn renders_by_extension() {
        let client = "<script>client()</script>";
        let html = b"<html><body><p>as-is</p></body></html>";
        assert_eq!(
            render_doc_page("a/memo.HTML", "t", html, client),
            b"<html><body><p data-sm-line=\"1\">as-is</p><script>client()</script></body></html>"
        );
        let md = String::from_utf8(render_doc_page(
            "a.md",
            "T <1>",
            b"# Hi\n\n| a |\n|---|\n| b |\n",
            client,
        ))
        .unwrap();
        assert!(md.contains("<h1 data-sm-line=\"1\">Hi</h1>"), "{md}");
        assert!(md.contains("<table>"));
        assert!(md.contains("<title>T &lt;1&gt;</title>"));
        assert!(
            md.contains("</article>\n<script>client()</script></body>"),
            "{md}"
        );
        let text = String::from_utf8(render_doc_page(
            "notes.txt",
            "t",
            b"<script>x</script>",
            client,
        ))
        .unwrap();
        assert!(text.contains("<pre>&lt;script&gt;x&lt;/script&gt;</pre>"));
        assert!(
            text.contains("</pre>\n<script>client()</script></body>"),
            "{text}"
        );
    }

    #[test]
    fn default_titles() {
        assert_eq!(
            default_doc_title("m.html", b"<head><TITLE>\n  Decision &amp; memo </title>"),
            "Decision & memo"
        );
        assert_eq!(
            default_doc_title("m.md", b"intro\n## Readout: 1449 ##\n"),
            "Readout: 1449"
        );
        assert_eq!(default_doc_title("docs/m.md", b"#hashtag\n"), "m.md");
        assert_eq!(default_doc_title("a/b/log.txt", b"x"), "log.txt");
    }

    #[test]
    fn reply_watch_lasts_until_a_new_revision_and_skips_older_reviews() {
        let (store, dir) = store();
        let doc = store
            .publish(publish(Some(7), "a", "1"), |_| true)
            .unwrap()
            .doc;
        let post = |id: &str, posted_at: &str| {
            store
                .begin_review(
                    id,
                    &doc.id,
                    &"a".repeat(40),
                    &"1".repeat(40),
                    OwnerDocVerdict::Comment,
                    None,
                )
                .unwrap();
            store
                .finish_review(
                    id,
                    &PostedOwnerDocReview {
                        github_review_id: Some(99),
                        github_review_url: "https://github.com/acme/widgets/pull/7".into(),
                        posted_at: Some(posted_at.into()),
                        line_comment_count: 1,
                        file_comment_count: 0,
                        draft_ids: Vec::new(),
                        wake: Some(("agent001".into(), "[sm review] ...".into())),
                    },
                )
                .unwrap();
        };
        // A review from before the column existed starts closed.
        post("sub-old00001", "2025-12-01T00:00:00Z");
        let conn = Connection::open(dir.join("message_queue.db")).unwrap();
        conn.execute_batch(
            "UPDATE owner_doc_reviews SET replies_closed_at = NULL;
             UPDATE owner_doc_publishes SET published_at = '2026-01-01T00:00:00Z';
             ALTER TABLE owner_doc_reviews DROP COLUMN replies_closed_at;",
        )
        .unwrap();
        store.ensure_schema().unwrap();
        assert!(store
            .reviews_watching_replies("2025-01-01T00:00:00Z")
            .unwrap()
            .is_empty());

        post("sub-new00001", "2026-01-02T00:00:00Z");
        let watched = store
            .reviews_watching_replies("2025-12-26T00:00:00Z")
            .unwrap();
        assert_eq!(watched.len(), 1);
        assert!(store
            .reviews_watching_replies("2026-01-02T00:00:00.5Z")
            .unwrap()
            .is_empty());
        let review = &watched[0];
        assert_eq!(store.review_pr(review).unwrap(), Some(7));
        // Republishing the reviewed bytes is not a new revision.
        store.publish(publish(Some(7), "c", "1"), |_| true).unwrap();
        assert!(!store.revision_after_review(review).unwrap());
        store.publish(publish(Some(7), "d", "2"), |_| true).unwrap();
        assert!(store.revision_after_review(review).unwrap());

        assert!(store.forwarded_reply_ids(&review.id).unwrap().is_empty());
        store.record_forwarded_replies(&review.id, &[5, 6]).unwrap();
        store.record_forwarded_replies(&review.id, &[6]).unwrap();
        assert_eq!(
            store.forwarded_reply_ids(&review.id).unwrap(),
            BTreeSet::from([5, 6])
        );
        store.close_reply_watch(&review.id).unwrap();
        assert!(store
            .reviews_watching_replies("2026-01-01T00:00:00Z")
            .unwrap()
            .is_empty());
    }
}

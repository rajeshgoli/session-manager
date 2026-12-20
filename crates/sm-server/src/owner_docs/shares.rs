//! Doc shares for outside reviewers (sm#2865, appendix B): one row per
//! reviewer per doc, the revision they may read, and when the grant ends.
//!
//! A share is *active* while it is not revoked, `expires_at` is in the
//! future and its doc is not retracted. Activity (the owner's share or
//! re-share, the reviewer's visits, drafts and reviews) pushes `expires_at`
//! to 30 days after the activity. An expired share is renewed only by a
//! re-share to the same email, which updates the same row; a revoked share
//! is never revived, so sharing again creates a new row and the old link
//! stays dead.
//!
//! Timestamps are RFC 3339 UTC at whole seconds, so SQL compares them as
//! strings.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use rand_core::{OsRng, RngCore};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::Serialize;
use time::{format_description::well_known::Rfc3339, Duration, OffsetDateTime};

use super::OwnerDocStore;

/// A share lapses this long after its latest activity.
pub const SHARE_IDLE: Duration = Duration::days(30);
/// Reviewer activity writes at most this often per share.
pub const SHARE_ACTIVITY_THROTTLE: Duration = Duration::hours(1);
/// Recipients in one share call.
pub const MAX_SHARE_RECIPIENTS: usize = 20;
/// Active shares on one doc.
pub const MAX_ACTIVE_SHARES_PER_DOC: usize = 20;
pub const MAX_SHARE_NOTE_CHARS: usize = 2000;
pub const MAX_SHARE_NAME_CHARS: usize = 80;

const SHARE_COLUMNS: &str = "id, doc_id, email, name, commit_sha, note, created_at, shared_at, \
     last_activity_at, expires_at, revoked_at, seat_released_at";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OwnerDocShare {
    pub id: String,
    pub doc_id: String,
    pub email: String,
    pub name: String,
    pub commit_sha: String,
    pub note: Option<String>,
    pub created_at: String,
    pub shared_at: String,
    pub last_activity_at: String,
    pub expires_at: String,
    pub revoked_at: Option<String>,
    pub seat_released_at: Option<String>,
}

impl OwnerDocShare {
    /// Active apart from the doc's retraction, which the caller knows.
    pub fn is_live_at(&self, now: OffsetDateTime) -> bool {
        self.revoked_at.is_none() && self.expires_at.as_str() > share_timestamp(now).as_str()
    }
}

/// A recipient as the owner typed them, before validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareRecipient {
    pub name: String,
    pub email: String,
}

/// The newest review a reviewer sent through a share.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShareLastReview {
    /// The submission's id: what Retry on a failed review names.
    pub submission_id: String,
    pub submitted_at: String,
    pub verdict: String,
    pub status: String,
    /// Why a `failed` review stopped, or what a retrying one last hit.
    pub error: Option<String>,
}

/// An owner share request the store refused; the HTTP layer answers 422.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareRejected(pub String);

impl std::fmt::Display for ShareRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ShareRejected {}

fn rejected(detail: impl Into<String>) -> anyhow::Error {
    ShareRejected(detail.into()).into()
}

/// RFC 3339 UTC at whole seconds: the form every share timestamp takes.
pub fn share_timestamp(at: OffsetDateTime) -> String {
    at.to_offset(time::UtcOffset::UTC)
        .replace_nanosecond(0)
        .unwrap_or(at)
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned())
}

pub fn parse_share_timestamp(value: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(value, &Rfc3339).ok()
}

/// Trimmed and lower-cased. `None` when it is not a plausible address:
/// one `@`, a non-empty local part, a dotted domain, no spaces or controls.
pub fn normalize_share_email(email: &str) -> Option<String> {
    let email = email.trim().to_lowercase();
    if email.is_empty() || email.len() > 254 {
        return None;
    }
    if email
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | ',' | ';'))
    {
        return None;
    }
    let (local, domain) = email.split_once('@')?;
    if local.is_empty() || domain.contains('@') {
        return None;
    }
    let labels: Vec<&str> = domain.split('.').collect();
    if labels.len() < 2 || labels.iter().any(|label| label.is_empty()) {
        return None;
    }
    Some(email)
}

/// `shr_` and 26 Crockford base32 digits of 128 random bits.
pub fn generate_share_id() -> String {
    const ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    let mut value = u128::from_be_bytes(bytes);
    let mut digits = [0u8; 26];
    for digit in digits.iter_mut().rev() {
        *digit = ALPHABET[(value & 31) as usize];
        value >>= 5;
    }
    format!("shr_{}", String::from_utf8_lossy(&digits))
}

pub fn is_share_id(value: &str) -> bool {
    value.strip_prefix("shr_").is_some_and(|rest| {
        rest.len() == 26
            && rest
                .bytes()
                .all(|b| b"0123456789abcdefghjkmnpqrstvwxyz".contains(&b))
    })
}

pub(super) fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS owner_doc_shares (
             id TEXT PRIMARY KEY,
             doc_id TEXT NOT NULL REFERENCES owner_docs(id),
             email TEXT NOT NULL,
             name TEXT NOT NULL,
             commit_sha TEXT NOT NULL,
             note TEXT,
             created_at TEXT NOT NULL,
             shared_at TEXT NOT NULL,
             last_activity_at TEXT NOT NULL,
             expires_at TEXT NOT NULL,
             revoked_at TEXT,
             seat_released_at TEXT
         );
         CREATE UNIQUE INDEX IF NOT EXISTS owner_doc_shares_active
             ON owner_doc_shares(doc_id, email) WHERE revoked_at IS NULL;
         CREATE TABLE IF NOT EXISTS owner_doc_share_rounds (
             id INTEGER PRIMARY KEY,
             share_id TEXT NOT NULL REFERENCES owner_doc_shares(id),
             commit_sha TEXT NOT NULL,
             note TEXT,
             shared_at TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS owner_doc_share_rounds_share
             ON owner_doc_share_rounds(share_id, id);",
    )?;
    Ok(())
}

/// Ends every live share of a retracted doc now.
pub(super) fn expire_doc_shares(conn: &Connection, doc_id: &str) -> Result<()> {
    let now = share_timestamp(OffsetDateTime::now_utc());
    conn.execute(
        "UPDATE owner_doc_shares SET expires_at = ?2
          WHERE doc_id = ?1 AND revoked_at IS NULL AND expires_at > ?2",
        params![doc_id, now],
    )?;
    Ok(())
}

fn share_from_row(row: &Row<'_>) -> rusqlite::Result<OwnerDocShare> {
    Ok(OwnerDocShare {
        id: row.get(0)?,
        doc_id: row.get(1)?,
        email: row.get(2)?,
        name: row.get(3)?,
        commit_sha: row.get(4)?,
        note: row.get(5)?,
        created_at: row.get(6)?,
        shared_at: row.get(7)?,
        last_activity_at: row.get(8)?,
        expires_at: row.get(9)?,
        revoked_at: row.get(10)?,
        seat_released_at: row.get(11)?,
    })
}

fn get_share_conn(conn: &Connection, share_id: &str) -> Result<Option<OwnerDocShare>> {
    Ok(conn
        .query_row(
            &format!("SELECT {SHARE_COLUMNS} FROM owner_doc_shares WHERE id = ?1"),
            params![share_id],
            share_from_row,
        )
        .optional()?)
}

fn has_share_tables(conn: &Connection) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'owner_doc_shares'",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false))
}

/// Emails of active shares, across docs: what the Cloudflare policy needs
/// besides the owner's.
fn active_emails_conn(conn: &Connection, now: &str) -> Result<BTreeSet<String>> {
    let mut statement = conn.prepare(
        "SELECT DISTINCT s.email FROM owner_doc_shares s JOIN owner_docs d ON d.id = s.doc_id
          WHERE s.revoked_at IS NULL AND s.expires_at > ?1 AND d.retracted_at IS NULL",
    )?;
    let rows = statement
        .query_map(params![now], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    Ok(rows)
}

/// Validated recipients: trimmed names, lower-cased distinct emails.
pub fn validate_share_recipients(recipients: &[ShareRecipient]) -> Result<Vec<ShareRecipient>> {
    if recipients.is_empty() {
        return Err(rejected("Add at least one person to share with"));
    }
    if recipients.len() > MAX_SHARE_RECIPIENTS {
        return Err(rejected(format!(
            "Share with at most {MAX_SHARE_RECIPIENTS} people at a time"
        )));
    }
    let mut seen = BTreeSet::new();
    let mut valid = Vec::with_capacity(recipients.len());
    for recipient in recipients {
        let name = recipient.name.trim().to_owned();
        let chars = name.chars().count();
        if chars == 0 || chars > MAX_SHARE_NAME_CHARS {
            return Err(rejected(format!(
                "Each name must be 1–{MAX_SHARE_NAME_CHARS} characters"
            )));
        }
        let email = normalize_share_email(&recipient.email)
            .ok_or_else(|| rejected(format!("{:?} is not an email address", recipient.email)))?;
        if !seen.insert(email.clone()) {
            return Err(rejected(format!("{email} is listed twice")));
        }
        valid.push(ShareRecipient { name, email });
    }
    Ok(valid)
}

pub fn validate_share_note(note: Option<&str>) -> Result<Option<String>> {
    let note = note.map(str::trim).filter(|note| !note.is_empty());
    if note.is_some_and(|note| note.chars().count() > MAX_SHARE_NOTE_CHARS) {
        return Err(rejected(format!(
            "The note must be at most {MAX_SHARE_NOTE_CHARS} characters"
        )));
    }
    Ok(note.map(str::to_owned))
}

impl OwnerDocStore {
    /// The doc's non-revoked shares (active and expired), newest first.
    pub fn doc_shares(&self, doc_id: &str) -> Result<Vec<OwnerDocShare>> {
        let Some(conn) = self.open_read()? else {
            return Ok(Vec::new());
        };
        if !has_share_tables(&conn)? {
            return Ok(Vec::new());
        }
        let mut statement = conn.prepare(&format!(
            "SELECT {SHARE_COLUMNS} FROM owner_doc_shares
              WHERE doc_id = ?1 AND revoked_at IS NULL
              ORDER BY shared_at DESC, created_at DESC, id"
        ))?;
        let rows = statement
            .query_map(params![doc_id], share_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn share(&self, share_id: &str) -> Result<Option<OwnerDocShare>> {
        let Some(conn) = self.open_read()? else {
            return Ok(None);
        };
        if !has_share_tables(&conn)? {
            return Ok(None);
        }
        get_share_conn(&conn, share_id)
    }

    /// Whether the share is active now: not revoked, not expired, and its
    /// doc not retracted.
    pub fn share_is_active(&self, share: &OwnerDocShare, now: OffsetDateTime) -> Result<bool> {
        if !share.is_live_at(now) {
            return Ok(false);
        }
        Ok(self
            .get(&share.doc_id)?
            .is_some_and(|doc| doc.retracted_at.is_none()))
    }

    /// Distinct emails of every active share.
    pub fn active_share_emails(&self, now: OffsetDateTime) -> Result<BTreeSet<String>> {
        let Some(conn) = self.open_read()? else {
            return Ok(BTreeSet::new());
        };
        if !has_share_tables(&conn)? {
            return Ok(BTreeSet::new());
        }
        active_emails_conn(&conn, &share_timestamp(now))
    }

    /// Active shares per doc: the summaries' `shared_with`.
    pub fn active_share_counts(&self, now: OffsetDateTime) -> Result<BTreeMap<String, usize>> {
        let Some(conn) = self.open_read()? else {
            return Ok(BTreeMap::new());
        };
        active_share_counts_conn(&conn, &share_timestamp(now))
    }

    /// Checks a share call without writing: the doc exists and is not
    /// retracted, `commit_sha` is one of its publishes, and the doc would
    /// hold at most 20 active shares afterwards. Returns the recipient
    /// emails that are not yet in any active share (the new Cloudflare
    /// entries).
    pub fn check_share_upsert(
        &self,
        doc_id: &str,
        commit_sha: &str,
        recipients: &[ShareRecipient],
        now: OffsetDateTime,
    ) -> Result<BTreeSet<String>> {
        let conn = self.open_write()?;
        check_upsert_conn(&conn, doc_id, commit_sha, recipients, &share_timestamp(now))
    }

    /// Share or re-share the doc at `commit_sha` with every recipient, in
    /// one transaction: a recipient whose email has a non-revoked share on
    /// the doc moves that share (active or expired) to `commit_sha` with a
    /// fresh expiry and this call's note; any other gets a new share. Each
    /// share or re-share adds a round row. Returns the shares written, in
    /// recipient order.
    pub fn upsert_shares(
        &self,
        doc_id: &str,
        commit_sha: &str,
        note: Option<&str>,
        recipients: &[ShareRecipient],
        now: OffsetDateTime,
    ) -> Result<Vec<OwnerDocShare>> {
        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now_text = share_timestamp(now);
        let expires = share_timestamp(now + SHARE_IDLE);
        check_upsert_conn(&tx, doc_id, commit_sha, recipients, &now_text)?;
        let mut written = Vec::with_capacity(recipients.len());
        for recipient in recipients {
            let existing: Option<String> = tx
                .query_row(
                    "SELECT id FROM owner_doc_shares
                      WHERE doc_id = ?1 AND email = ?2 AND revoked_at IS NULL",
                    params![doc_id, recipient.email],
                    |row| row.get(0),
                )
                .optional()?;
            let id = match existing {
                Some(id) => {
                    tx.execute(
                        "UPDATE owner_doc_shares
                            SET name = ?2, commit_sha = ?3, note = ?4, shared_at = ?5,
                                last_activity_at = ?5, expires_at = ?6, seat_released_at = NULL
                          WHERE id = ?1",
                        params![id, recipient.name, commit_sha, note, now_text, expires],
                    )?;
                    id
                }
                None => {
                    let id = generate_share_id();
                    tx.execute(
                        "INSERT INTO owner_doc_shares
                         (id, doc_id, email, name, commit_sha, note, created_at, shared_at,
                          last_activity_at, expires_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?7, ?8)",
                        params![
                            id,
                            doc_id,
                            recipient.email,
                            recipient.name,
                            commit_sha,
                            note,
                            now_text,
                            expires
                        ],
                    )?;
                    id
                }
            };
            tx.execute(
                "INSERT INTO owner_doc_share_rounds (share_id, commit_sha, note, shared_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![id, commit_sha, note, now_text],
            )?;
            written.push(get_share_conn(&tx, &id)?.context("written share vanished")?);
        }
        let active = active_share_counts_conn(&tx, &now_text)?
            .get(doc_id)
            .copied()
            .unwrap_or(0);
        if active > MAX_ACTIVE_SHARES_PER_DOC {
            return Err(too_many_shares());
        }
        tx.commit()?;
        Ok(written)
    }

    /// Revokes one of the doc's shares and deletes its unsent drafts; sent
    /// reviews stay. `None` when the doc has no such share; `Some(false)`
    /// when it was already revoked.
    pub fn revoke_share(
        &self,
        doc_id: &str,
        share_id: &str,
        now: OffsetDateTime,
    ) -> Result<Option<bool>> {
        let mut conn = self.open_write()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(share) = get_share_conn(&tx, share_id)?.filter(|share| share.doc_id == doc_id)
        else {
            return Ok(None);
        };
        if share.revoked_at.is_some() {
            return Ok(Some(false));
        }
        tx.execute(
            "UPDATE owner_doc_shares SET revoked_at = ?2 WHERE id = ?1",
            params![share_id, share_timestamp(now)],
        )?;
        // Drafts a review still being sent carries stay until it posts: they
        // are sent, not unsent (sm#2869).
        tx.execute(
            "DELETE FROM owner_doc_drafts WHERE share_id = ?1
               AND commit_sha NOT IN (
                 SELECT commit_sha FROM owner_doc_reviews
                  WHERE share_id = ?1 AND status IN ('queued', 'submitting'))",
            params![share_id],
        )?;
        tx.commit()?;
        Ok(Some(true))
    }

    /// Records the reviewer's activity on a share (a page load, a draft
    /// write or a review send) by the signed-in `viewer_email`. Only the
    /// share's own email counts, so the owner's preview does not; only an
    /// active share moves, so a failed request, a revoked share and an
    /// expired one never do; and at most one write an hour. Returns whether
    /// the expiry moved.
    pub fn record_reviewer_activity(
        &self,
        share_id: &str,
        viewer_email: &str,
        now: OffsetDateTime,
    ) -> Result<bool> {
        let viewer = viewer_email.trim().to_lowercase();
        let conn = self.open_write()?;
        let now_text = share_timestamp(now);
        let changed = conn.execute(
            "UPDATE owner_doc_shares SET last_activity_at = ?3, expires_at = ?4
              WHERE id = ?1 AND email = ?2 AND revoked_at IS NULL AND expires_at > ?3
                AND last_activity_at <= ?5
                AND EXISTS (SELECT 1 FROM owner_docs d
                             WHERE d.id = owner_doc_shares.doc_id AND d.retracted_at IS NULL)",
            params![
                share_id,
                viewer,
                now_text,
                share_timestamp(now + SHARE_IDLE),
                share_timestamp(now - SHARE_ACTIVITY_THROTTLE)
            ],
        )?;
        Ok(changed > 0)
    }

    /// The earliest `expires_at` later than `after` among non-revoked
    /// shares of docs that are not retracted: when the expiry timer fires.
    pub fn next_share_expiry_after(&self, after: OffsetDateTime) -> Result<Option<OffsetDateTime>> {
        let Some(conn) = self.open_read()? else {
            return Ok(None);
        };
        if !has_share_tables(&conn)? {
            return Ok(None);
        }
        let next: Option<String> = conn.query_row(
            "SELECT MIN(s.expires_at) FROM owner_doc_shares s JOIN owner_docs d ON d.id = s.doc_id
              WHERE s.revoked_at IS NULL AND s.expires_at > ?1 AND d.retracted_at IS NULL",
            params![share_timestamp(after)],
            |row| row.get(0),
        )?;
        Ok(next.as_deref().and_then(parse_share_timestamp))
    }

    /// Emails whose seat may be released: some share with that email has
    /// no `seat_released_at`, and the email is not in `desired`.
    pub fn share_seats_to_release(&self, desired: &BTreeSet<String>) -> Result<Vec<String>> {
        let Some(conn) = self.open_read()? else {
            return Ok(Vec::new());
        };
        if !has_share_tables(&conn)? {
            return Ok(Vec::new());
        }
        let mut statement = conn.prepare(
            "SELECT DISTINCT email FROM owner_doc_shares WHERE seat_released_at IS NULL
              ORDER BY email",
        )?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .filter(|email| !desired.contains(email))
            .collect())
    }

    pub fn mark_share_seat_released(&self, email: &str, now: OffsetDateTime) -> Result<()> {
        self.open_write()?.execute(
            "UPDATE owner_doc_shares SET seat_released_at = ?2
              WHERE email = ?1 AND seat_released_at IS NULL",
            params![email, share_timestamp(now)],
        )?;
        Ok(())
    }

    /// The newest review sent through each share.
    pub fn share_last_reviews(
        &self,
        share_ids: &[String],
    ) -> Result<BTreeMap<String, ShareLastReview>> {
        let mut result = BTreeMap::new();
        if share_ids.is_empty() {
            return Ok(result);
        }
        let Some(conn) = self.open_read()? else {
            return Ok(result);
        };
        let mut statement = conn.prepare(
            "SELECT share_id, submitted_at, verdict, status, id, error FROM owner_doc_reviews
              WHERE share_id IN (SELECT value FROM json_each(?1))
              ORDER BY submitted_at, rowid",
        )?;
        for row in statement.query_map(params![serde_json::to_string(share_ids)?], |row| {
            Ok((
                row.get::<_, String>(0)?,
                ShareLastReview {
                    submission_id: row.get(4)?,
                    submitted_at: row.get(1)?,
                    verdict: row.get(2)?,
                    status: row.get(3)?,
                    error: row.get(5)?,
                },
            ))
        })? {
            let (share_id, review) = row?;
            result.insert(share_id, review);
        }
        Ok(result)
    }

    /// The revisions a share has been shared at, oldest first.
    pub fn share_round_commits(&self, share_id: &str) -> Result<Vec<String>> {
        let Some(conn) = self.open_read()? else {
            return Ok(Vec::new());
        };
        if !has_share_tables(&conn)? {
            return Ok(Vec::new());
        }
        let mut statement = conn.prepare(
            "SELECT commit_sha FROM owner_doc_share_rounds WHERE share_id = ?1 ORDER BY id",
        )?;
        let rows = statement
            .query_map(params![share_id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

/// Active shares per doc, on a connection the caller already holds.
pub(super) fn active_share_counts_for(conn: &Connection) -> Result<BTreeMap<String, usize>> {
    active_share_counts_conn(conn, &share_timestamp(OffsetDateTime::now_utc()))
}

fn too_many_shares() -> anyhow::Error {
    rejected(format!(
        "A doc can be shared with at most {MAX_ACTIVE_SHARES_PER_DOC} people at once"
    ))
}

fn active_share_counts_conn(conn: &Connection, now: &str) -> Result<BTreeMap<String, usize>> {
    if !has_share_tables(conn)? {
        return Ok(BTreeMap::new());
    }
    let mut statement = conn.prepare(
        "SELECT s.doc_id, COUNT(*) FROM owner_doc_shares s JOIN owner_docs d ON d.id = s.doc_id
          WHERE s.revoked_at IS NULL AND s.expires_at > ?1 AND d.retracted_at IS NULL
          GROUP BY s.doc_id",
    )?;
    let rows = statement
        .query_map(params![now], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as usize))
        })?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    Ok(rows)
}

fn check_upsert_conn(
    conn: &Connection,
    doc_id: &str,
    commit_sha: &str,
    recipients: &[ShareRecipient],
    now: &str,
) -> Result<BTreeSet<String>> {
    let retracted: Option<Option<String>> = conn
        .query_row(
            "SELECT retracted_at FROM owner_docs WHERE id = ?1",
            params![doc_id],
            |row| row.get(0),
        )
        .optional()?;
    match retracted {
        None => return Err(rejected("Doc not found")),
        Some(Some(_)) => return Err(rejected("This doc is retracted; it cannot be shared")),
        Some(None) => {}
    }
    let published = conn
        .prepare("SELECT 1 FROM owner_doc_publishes WHERE doc_id = ?1 AND commit_sha = ?2")?
        .exists(params![doc_id, commit_sha])?;
    if !published {
        return Err(rejected(
            "commit_sha is not a published revision of this doc",
        ));
    }
    let mut statement = conn.prepare(
        "SELECT email FROM owner_doc_shares
          WHERE doc_id = ?1 AND revoked_at IS NULL AND expires_at > ?2",
    )?;
    let mut doc_active = statement
        .query_map(params![doc_id, now], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    let all_active = active_emails_conn(conn, now)?;
    let mut new_emails = BTreeSet::new();
    for recipient in recipients {
        doc_active.insert(recipient.email.clone());
        if !all_active.contains(&recipient.email) {
            new_emails.insert(recipient.email.clone());
        }
    }
    if doc_active.len() > MAX_ACTIVE_SHARES_PER_DOC {
        return Err(too_many_shares());
    }
    Ok(new_emails)
}

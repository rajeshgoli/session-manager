//! A reviewer's drafts and sent reviews on one share (sm#2865, appendix F).
//!
//! Every row here carries `share_id`; the owner's queries filter
//! `share_id IS NULL`, so nothing a reviewer writes reaches the owner's
//! draft list or changes the doc's state.

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};

use serde::{Deserialize, Serialize};

use super::{
    draft_from_row, get_review_conn, now_rfc3339, random_hex, review_from_row, OwnerDocDraft,
    OwnerDocReview, OwnerDocStore, OwnerDocVerdict, DRAFT_COLUMNS, REVIEW_COLUMNS,
};

/// One passage comment of a reviewer review, as it was sent (sm#2869).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SentComment {
    pub quote: String,
    pub body: String,
}

impl OwnerDocStore {
    /// The share's drafts on every revision, oldest first.
    pub fn share_drafts(&self, share_id: &str) -> Result<Vec<OwnerDocDraft>> {
        let Some(conn) = self.open_read()? else {
            return Ok(Vec::new());
        };
        let mut statement = conn.prepare(&format!(
            "SELECT {DRAFT_COLUMNS} FROM owner_doc_drafts WHERE share_id = ?1
              ORDER BY created_at, rowid"
        ))?;
        let rows = statement
            .query_map(params![share_id], draft_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn share_draft(&self, share_id: &str, draft_id: &str) -> Result<Option<OwnerDocDraft>> {
        let Some(conn) = self.open_read()? else {
            return Ok(None);
        };
        get_share_draft_conn(&conn, share_id, draft_id)
    }

    pub fn create_share_draft(
        &self,
        doc_id: &str,
        share_id: &str,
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
             (id, doc_id, commit_sha, line, quote, body, created_at, updated_at, share_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8)",
            params![id, doc_id, commit_sha, line, quote, body, now, share_id],
        )?;
        get_share_draft_conn(&conn, share_id, &id)?.context("created draft vanished")
    }

    pub fn update_share_draft(
        &self,
        share_id: &str,
        draft_id: &str,
        body: &str,
    ) -> Result<Option<OwnerDocDraft>> {
        let conn = self.open_write()?;
        conn.execute(
            "UPDATE owner_doc_drafts SET body = ?3, updated_at = ?4
              WHERE share_id = ?1 AND id = ?2",
            params![share_id, draft_id, body, now_rfc3339()],
        )?;
        get_share_draft_conn(&conn, share_id, draft_id)
    }

    pub fn delete_share_draft(&self, share_id: &str, draft_id: &str) -> Result<bool> {
        let conn = self.open_write()?;
        Ok(conn.execute(
            "DELETE FROM owner_doc_drafts WHERE share_id = ?1 AND id = ?2",
            params![share_id, draft_id],
        )? > 0)
    }

    /// The reviews sent through the share, newest first.
    pub fn share_reviews(&self, share_id: &str) -> Result<Vec<OwnerDocReview>> {
        let Some(conn) = self.open_read()? else {
            return Ok(Vec::new());
        };
        let mut statement = conn.prepare(&format!(
            "SELECT {REVIEW_COLUMNS} FROM owner_doc_reviews WHERE share_id = ?1
              ORDER BY submitted_at DESC, rowid DESC"
        ))?;
        let rows = statement
            .query_map(params![share_id], review_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// The share's unfinished (`queued` or `submitting`) review of
    /// `commit_sha`. While it exists, that revision's drafts are frozen,
    /// as the owner's are.
    pub fn unfinished_share_review(
        &self,
        share_id: &str,
        commit_sha: &str,
    ) -> Result<Option<OwnerDocReview>> {
        let Some(conn) = self.open_read()? else {
            return Ok(None);
        };
        Ok(conn
            .query_row(
                &format!(
                    "SELECT {REVIEW_COLUMNS} FROM owner_doc_reviews
                      WHERE share_id = ?1 AND commit_sha = ?2
                        AND status IN ('queued', 'submitting')
                      ORDER BY submitted_at DESC, rowid DESC LIMIT 1"
                ),
                params![share_id, commit_sha],
                review_from_row,
            )
            .optional()?)
    }
}

impl OwnerDocStore {
    /// Saves a reviewer's submission as `queued` with its share, before any
    /// GitHub call (appendix G2). It never carries a merge hold. Returns the
    /// stored row and whether this call inserted it.
    #[allow(clippy::too_many_arguments)] // The submission's fields, saved together.
    pub fn queue_share_review(
        &self,
        submission_id: &str,
        doc_id: &str,
        share_id: &str,
        commit_sha: &str,
        verdict: OwnerDocVerdict,
        body: Option<&str>,
        comments: &[SentComment],
        now_ms: i64,
    ) -> Result<(OwnerDocReview, bool)> {
        let conn = self.open_write()?;
        let now = now_rfc3339();
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO owner_doc_reviews
             (id, status, pending_review_node_id, doc_id, commit_sha, blob_sha, verdict, body,
              line_comment_count, file_comment_count, github_review_id, github_review_url,
              submitted_at, delivered_to_session_id, hold, queued_at, queued_ms, attempts,
              release_hold, share_id, sent_comments)
             VALUES (?1, 'queued', NULL, ?2, ?3, '', ?4, ?5, 0, 0, NULL, NULL, ?6, NULL, 0, ?6, ?7,
                     0, 0, ?8, ?9)",
            params![
                submission_id,
                doc_id,
                commit_sha,
                verdict.as_str(),
                body,
                now,
                now_ms,
                share_id,
                serde_json::to_string(comments)?,
            ],
        )? > 0;
        let review = get_review_conn(&conn, submission_id)?.context("review row vanished")?;
        Ok((review, inserted))
    }

    /// The share's unfinished (`queued` or `submitting`) review of any
    /// revision: a share sends one review at a time.
    pub fn unfinished_share_submission(&self, share_id: &str) -> Result<Option<OwnerDocReview>> {
        let Some(conn) = self.open_read()? else {
            return Ok(None);
        };
        Ok(conn
            .query_row(
                &format!(
                    "SELECT {REVIEW_COLUMNS} FROM owner_doc_reviews
                      WHERE share_id = ?1 AND status IN ('queued', 'submitting')
                      ORDER BY submitted_at DESC, rowid DESC LIMIT 1"
                ),
                params![share_id],
                review_from_row,
            )
            .optional()?)
    }

    /// Records the passage comments a reviewer review carries, replacing
    /// any earlier snapshot.
    pub fn set_sent_comments(&self, submission_id: &str, comments: &[SentComment]) -> Result<()> {
        self.open_write()?.execute(
            "UPDATE owner_doc_reviews SET sent_comments = ?2
              WHERE id = ?1 AND share_id IS NOT NULL",
            params![submission_id, serde_json::to_string(comments)?],
        )?;
        Ok(())
    }

    /// The passage comments a reviewer review was sent with; empty when
    /// none were recorded.
    pub fn sent_comments(&self, submission_id: &str) -> Result<Vec<SentComment>> {
        let Some(conn) = self.open_read()? else {
            return Ok(Vec::new());
        };
        let raw: Option<String> = conn
            .query_row(
                "SELECT sent_comments FROM owner_doc_reviews WHERE id = ?1",
                params![submission_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        Ok(raw
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default())
    }

    /// Every review of the doc, the owner's and reviewers', oldest first,
    /// each with the reviewer's name when it came through a share: the doc
    /// JSON's `reviews`. Owner state never reads this.
    pub fn review_history(&self, doc_id: &str) -> Result<Vec<(OwnerDocReview, Option<String>)>> {
        let Some(conn) = self.open_read()? else {
            return Ok(Vec::new());
        };
        let mut reviews = Vec::new();
        {
            let mut statement = conn.prepare(&format!(
                "SELECT {REVIEW_COLUMNS} FROM owner_doc_reviews WHERE doc_id = ?1
                  ORDER BY submitted_at, rowid"
            ))?;
            for row in statement.query_map(params![doc_id], review_from_row)? {
                reviews.push(row?);
            }
        }
        let mut out = Vec::with_capacity(reviews.len());
        for review in reviews {
            let name = match review.share_id.as_deref() {
                Some(share_id) => self.share(share_id)?.map(|share| share.name),
                None => None,
            };
            out.push((review, name));
        }
        Ok(out)
    }
}

fn get_share_draft_conn(
    conn: &Connection,
    share_id: &str,
    draft_id: &str,
) -> Result<Option<OwnerDocDraft>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {DRAFT_COLUMNS} FROM owner_doc_drafts WHERE share_id = ?1 AND id = ?2"
            ),
            params![share_id, draft_id],
            draft_from_row,
        )
        .optional()?)
}

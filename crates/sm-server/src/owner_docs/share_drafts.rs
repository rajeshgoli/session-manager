//! A reviewer's drafts and sent reviews on one share (sm#2865, appendix F).
//!
//! Every row here carries `share_id`; the owner's queries filter
//! `share_id IS NULL`, so nothing a reviewer writes reaches the owner's
//! draft list or changes the doc's state.

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};

use super::{
    draft_from_row, now_rfc3339, random_hex, review_from_row, OwnerDocDraft, OwnerDocReview,
    OwnerDocStore, DRAFT_COLUMNS, REVIEW_COLUMNS,
};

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

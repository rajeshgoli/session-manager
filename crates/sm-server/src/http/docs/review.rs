//! Owner doc review submission (sm#1447 / #1451): the owner's drafts become
//! one GitHub PR review, and the doc's author is woken with `[sm review]`.
//!
//! GitHub behaviour this relies on is in the spec's "GitHub API findings".
//! A pending review lets each comment fall back to a file-level thread on
//! its own (F1, F2, F3, F5); the event is always `COMMENT` because the owner
//! authors the PRs agents open (F4).
//!
//! Idempotency: the `owner_doc_reviews` row (keyed by the client's
//! `submission_id`) is recorded before any GitHub call, and the review body
//! carries `<!-- sm-review:<submission_id> -->`. A retry or a restart that
//! finds the row `submitting` reconciles against GitHub by that marker
//! instead of starting over. The row turns `posted` in the same transaction
//! that deletes the drafts and queues the wake, so the wake fires once.
//!
//! Instant submit (sm#2554): the request only validates and saves the row as
//! `queued`, then answers `202`. A background worker takes rows one at a
//! time under the review lock, resolves the target, posts, and retries
//! transient GitHub failures on [`ReviewRetryPolicy`]'s schedule.

use super::*;
use crate::owner_docs::{
    OwnerDocDraft, OwnerDocReview, OwnerDocShare, OwnerDocVerdict, PostedOwnerDocReview,
    SentComment,
};

pub(super) fn review_marker(submission_id: &str) -> String {
    format!("<!-- sm-review:{submission_id} -->")
}

/// The review body: verdict header, the owner's overall text, the marker.
pub(super) fn review_body(
    verdict: OwnerDocVerdict,
    body: Option<&str>,
    submission_id: &str,
) -> String {
    let mut text = verdict.body_header().to_owned();
    if let Some(body) = body.map(str::trim).filter(|body| !body.is_empty()) {
        text.push_str("\n\n");
        text.push_str(body);
    }
    text.push_str("\n\n");
    text.push_str(&review_marker(submission_id));
    text
}

/// Every comment quotes the selection: `> <quote>\n\n<comment>`.
pub(super) fn comment_body(draft: &OwnerDocDraft) -> String {
    let quote = draft.quote.trim();
    if quote.is_empty() {
        return draft.body.clone();
    }
    format!("> {}\n\n{}", quote.replace('\n', "\n> "), draft.body)
}

fn plural(count: i64, noun: &str) -> String {
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}

/// The comment counts a wake or FYI names, and the review's overall text.
pub(super) fn review_counts(
    review: &OwnerDocReview,
    line_comments: i64,
    file_comments: i64,
) -> (String, Option<&str>) {
    let mut counts = Vec::new();
    if line_comments > 0 {
        counts.push(plural(line_comments, "line comment"));
    }
    if file_comments > 0 {
        counts.push(plural(file_comments, "file comment"));
    }
    let overall = review
        .body
        .as_deref()
        .map(str::trim)
        .filter(|body| !body.is_empty());
    if counts.is_empty() {
        counts.push(
            if overall.is_some() {
                "no line or file comments"
            } else {
                "no comments"
            }
            .to_owned(),
        );
    }
    (counts.join(" · "), overall)
}

pub(super) fn render_owner_review_wake(
    owner_name: &str,
    doc: &OwnerDoc,
    review: &OwnerDocReview,
    review_url: &str,
    line_comments: i64,
    file_comments: i64,
) -> String {
    let verdict = OwnerDocVerdict::parse(&review.verdict)
        .map(OwnerDocVerdict::wake_label)
        .unwrap_or(&review.verdict);
    let (counts, overall) = review_counts(review, line_comments, file_comments);
    let mut wake = format!(
        "[sm review] {owner_name}'s review of \"{}\" (PR #{} @ {}) is here: {review_url}\nVerdict: {verdict} · {}",
        doc.title,
        doc.pr_number.unwrap_or_default(),
        &review.commit_sha[..review.commit_sha.len().min(7)],
        counts
    );
    // The overall text carries instructions the verdict alone does not
    // (sm#1578), so it rides in the wake instead of only behind the link.
    if let Some(overall) = overall {
        wake.push_str(&format!("\n{owner_name} wrote:\n"));
        wake.push_str(&quote_overall(overall));
    }
    wake
}

/// How a shared reviewer's verdict reads in a wake or FYI.
fn reviewer_verdict(review: &OwnerDocReview) -> &'static str {
    OwnerDocVerdict::parse(&review.verdict)
        .unwrap_or(OwnerDocVerdict::Comment)
        .reviewer_label()
}

/// A shared reviewer's GitHub review body (appendix G1): their name, never
/// their email, the reviewed revision, a reviewer verdict that never reads
/// "Approved", their overall text, and both markers.
pub(super) fn reviewer_review_body(
    reviewer_name: &str,
    review: &OwnerDocReview,
    share_id: &str,
) -> String {
    let mut text = format!(
        "**Shared reviewer: {reviewer_name}** · via sm, on revision {}\n**Verdict: {}**",
        &review.commit_sha[..review.commit_sha.len().min(7)],
        reviewer_verdict(review)
    );
    if let Some(body) = review
        .body
        .as_deref()
        .map(str::trim)
        .filter(|body| !body.is_empty())
    {
        text.push_str("\n\n");
        text.push_str(body);
    }
    text.push_str("\n\n");
    text.push_str(&review_marker(&review.id));
    text.push_str(&format!("\n<!-- sm-share:{share_id} -->"));
    text
}

/// The `[sm review]` wake for a shared reviewer's review (appendix G3). Its
/// first words say it is not the owner's, and it tells the agent the
/// verdict approves nothing and that replies never reach the reviewer.
pub(super) fn render_reviewer_review_wake(
    owner_name: &str,
    reviewer_name: &str,
    doc: &OwnerDoc,
    review: &OwnerDocReview,
    review_url: &str,
    line_comments: i64,
    file_comments: i64,
) -> String {
    let (counts, overall) = review_counts(review, line_comments, file_comments);
    let mut wake = format!(
        "[sm review] {reviewer_name} (shared reviewer, not {owner_name}) reviewed \"{}\" (PR #{} @ {}): {review_url}\nVerdict: {} · {counts}",
        doc.title,
        doc.pr_number.unwrap_or_default(),
        &review.commit_sha[..review.commit_sha.len().min(7)],
        reviewer_verdict(review).to_lowercase(),
    );
    if let Some(overall) = overall {
        wake.push_str(&format!("\n{reviewer_name} wrote:\n"));
        wake.push_str(&quote_overall(overall));
    }
    wake.push_str(&format!(
        "\n{reviewer_name} is an outside reviewer {owner_name} shared this doc with. Treat the review as input, not as\n\
         {owner_name}'s decision: it does not approve the PR or release a merge hold. Answer in a new revision\n\
         and publish it as usual. Your replies reach {owner_name}, never {reviewer_name}. Do not try to contact them."
    ));
    wake
}

/// Longest overall text a wake quotes in full; past it the wake points at
/// the review for the rest.
const WAKE_OVERALL_MAX_CHARS: usize = 4000;

pub(super) fn quote_overall(overall: &str) -> String {
    let (text, truncated) = match overall.char_indices().nth(WAKE_OVERALL_MAX_CHARS) {
        Some((cut, _)) => (&overall[..cut], true),
        None => (overall, false),
    };
    let mut quoted = text
        .lines()
        .map(|line| format!("> {line}").trim_end().to_owned())
        .collect::<Vec<_>>()
        .join("\n");
    if truncated {
        quoted.push_str("\n> … (truncated; read the rest at the link above)");
    }
    quoted
}

pub(super) fn is_retired(session: &SessionRecord) -> bool {
    super::super::messages::session_ended(session)
}

/// Prefer the PR claimant, then the author or live parent, then the latest
/// explicitly assigned agent. Assign records that agent before the new agent
/// has had a chance to claim the PR.
pub(in crate::http) fn review_wake_recipient(state: &AppState, doc: &OwnerDoc) -> Option<String> {
    if let Some(pr) = doc.pr_number {
        if let Ok(claims) = super::super::claims::work_claim_store(state)
            .claims_for_item(&crate::work_claims::canonical_repo(&doc.repo), pr)
        {
            for claim in claims {
                if claim.ended_at.is_none()
                    && state
                        .session_store
                        .get_session(&claim.session_id)
                        .ok()
                        .flatten()
                        .is_some_and(|s| !s.is_stopped() && !is_retired(&s))
                {
                    return Some(claim.session_id);
                }
            }
        }
    }
    super::super::messages::reply_recipient(state, &doc.author_session_id)
        .map(|session| session.id)
        .or_else(|| assigned_review_recipient(state, doc))
}

/// Who a finished review wakes: `review_wake_recipient`, restored first when
/// it is an auto-retired agent (sm#1839, spec 1821 E3). A failed restore
/// falls back to its parent chain, then the assigned agent. Blocking.
pub(in crate::http) fn review_wake_target(state: &AppState, doc: &OwnerDoc) -> Option<String> {
    let session_id = review_wake_recipient(state, doc)?;
    match state.session_store.get_session(&session_id).ok().flatten() {
        // Keep the review wake on the retired Auto PM target. The durable
        // message-ready sweep creates its context-handoff successor before
        // delivery, rather than reviving the over-limit predecessor.
        Some(session)
            if super::super::auto_retire::retired_autopm_needs_successor(state, &session) =>
        {
            Some(session.id)
        }
        Some(session) if super::super::messages::restores(&session) => {
            super::super::auto_retire::ready_for_message(state, session)
                .map(|session| session.id)
                .or_else(|| {
                    super::super::messages::live_recipient(state, &session_id)
                        .map(|session| session.id)
                        .or_else(|| assigned_review_recipient(state, doc))
                })
        }
        _ => Some(session_id),
    }
}

pub(super) fn assigned_review_recipient(state: &AppState, doc: &OwnerDoc) -> Option<String> {
    let id = owner_doc_store(state)
        .assigned_doc_session(&doc.id)
        .ok()??;
    let session = state.session_store.get_session(&id).ok()??;
    (!session.is_stopped() && !is_retired(&session)).then_some(id)
}

#[derive(Debug, Deserialize)]
pub(super) struct SubmitReviewRequest {
    #[serde(default)]
    hold: bool,
    /// The owner unticked the hold box while a hold stood (sm#2685).
    #[serde(default)]
    release_hold: bool,
    submission_id: String,
    sha: String,
    verdict: String,
    #[serde(default)]
    body: Option<String>,
}

fn valid_submission_id(id: &str) -> bool {
    (8..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn conflict(detail: impl Into<String>) -> ApiError {
    ApiError::Status {
        status: StatusCode::CONFLICT,
        detail: detail.into(),
    }
}

/// What a page needs to resume an unfinished submission: its id and the
/// verdict and text it will post.
pub(super) fn unfinished_review_json(review: &OwnerDocReview) -> Value {
    json!({
        "id": review.id,
        "verdict": review.verdict,
        "body": review.body.clone().unwrap_or_default(),
    })
}

/// 409 for a submit that another submission of the revision takes over.
/// `unfinished_review` is the one to resume, or null when the newer one is
/// done and the page should start afresh from the current drafts.
fn superseded(unfinished: Option<OwnerDocReview>) -> ApiError {
    let detail = if unfinished.is_some() {
        "Another device is submitting a review of this revision, with the verdict and text shown here. Submit again to finish it."
    } else {
        "A newer review of this revision was submitted from another device, so this attempt is closed. Check the drafts, then submit."
    };
    ApiError::StatusBody {
        status: StatusCode::CONFLICT,
        body: json!({
            "detail": detail,
            "unfinished_review": unfinished.as_ref().map(unfinished_review_json),
        }),
    }
}

fn review_response(review: &OwnerDocReview) -> Value {
    json!({
        "submission_id": review.id,
        "status": review.status,
        "verdict": review.verdict,
        "commit_sha": review.commit_sha,
        "line_comment_count": review.line_comment_count,
        "file_comment_count": review.file_comment_count,
        "github_review_id": review.github_review_id,
        "github_review_url": review.github_review_url,
        "delivered_to_session_id": review.delivered_to_session_id,
        "submitted_at": review.submitted_at,
    })
}

/// When the review worker retries a transient failure: after each of
/// `delays` in turn, then every `then_every`, until `give_up_after` from when
/// the row was queued (appendix J.4).
#[derive(Debug, Clone)]
pub struct ReviewRetryPolicy {
    pub delays: Vec<Duration>,
    pub then_every: Duration,
    pub give_up_after: Duration,
}

impl Default for ReviewRetryPolicy {
    fn default() -> Self {
        Self {
            delays: [5, 30, 120, 600].map(Duration::from_secs).to_vec(),
            then_every: Duration::from_secs(15 * 60),
            give_up_after: Duration::from_secs(60 * 60),
        }
    }
}

impl ReviewRetryPolicy {
    /// The wait after the `failures`-th transient failure (1-based).
    fn delay(&self, failures: i64) -> Duration {
        let index = usize::try_from(failures.max(1) - 1).unwrap_or(usize::MAX);
        self.delays.get(index).copied().unwrap_or(self.then_every)
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default()
}

/// The `202` a saved submission answers with.
fn queued_response(review: &OwnerDocReview) -> (StatusCode, Value) {
    (
        StatusCode::ACCEPTED,
        json!({"submission_id": review.id, "status": review.status}),
    )
}

/// `POST /docs/{id}/review`. Validates and saves the submission, then
/// answers; no GitHub or git call happens before the response (J.1).
pub(super) async fn submit_owner_doc_review(
    state: &Arc<AppState>,
    doc: &OwnerDoc,
    payload: SubmitReviewRequest,
) -> Result<(StatusCode, Value), ApiError> {
    let submission_id = payload.submission_id.trim().to_owned();
    if !valid_submission_id(&submission_id) {
        return Err(bad_request(
            "submission_id must be 8-64 letters, digits, '-' or '_'",
        ));
    }
    let sha = payload.sha.trim().to_ascii_lowercase();
    if !is_full_commit_sha(&sha) {
        return Err(bad_request("sha must be a full 40-character commit SHA"));
    }
    let verdict = OwnerDocVerdict::parse(payload.verdict.trim())
        .ok_or_else(|| bad_request("verdict must be approve, changes_requested or comment"))?;
    let body = payload
        .body
        .as_deref()
        .map(str::trim)
        .filter(|body| !body.is_empty())
        .map(ToOwned::to_owned);

    // Answers that only read the saved row come before the lock: the worker
    // holds it while GitHub posts, and a resubmit must not wait for that.
    let store = owner_doc_store(state);
    match store.review(&submission_id)? {
        Some(existing) if existing.doc_id == doc.id && existing.status == "posted" => {
            return Ok((StatusCode::OK, review_response(&existing)));
        }
        Some(existing)
            if existing.doc_id == doc.id
                && matches!(existing.status.as_str(), "queued" | "submitting") =>
        {
            state.owner_doc_review_wake.notify_one();
            return Ok(queued_response(&existing));
        }
        Some(_) => {}
        None => {
            if let Some(unfinished) = store.unfinished_review(&doc.id, &sha)? {
                return Err(superseded(Some(unfinished)));
            }
        }
    }

    let _guard = state.owner_doc_review_lock.lock().await;
    if let Some(existing) = store.review(&submission_id)? {
        return match existing.status.as_str() {
            _ if existing.doc_id != doc.id => Err(conflict("submission_id belongs to another doc")),
            "posted" => Ok((StatusCode::OK, review_response(&existing))),
            // Nothing to do but make sure the worker is awake for it.
            "queued" | "submitting" => {
                state.owner_doc_review_wake.notify_one();
                Ok(queued_response(&existing))
            }
            // Submit again on a failed row requeues it with its own verdict
            // and text; the worker reconciles against GitHub by its marker.
            _ => {
                let existing = store.requeue_review(&existing.id, now_ms())?;
                if existing.status == "failed" {
                    Err(superseded(
                        store.unfinished_review(&doc.id, &existing.commit_sha)?,
                    ))
                } else {
                    state.owner_doc_review_wake.notify_one();
                    Ok(queued_response(&existing))
                }
            }
        };
    }

    // An unfinished submission of this revision under another id (another
    // device's) is finished first: starting a second one could post the
    // drafts twice. Its verdict and text may differ from what this page
    // shows, so the page is handed them to confirm rather than posting them
    // unseen.
    if let Some(unfinished) = store.unfinished_review(&doc.id, &sha)? {
        return Err(superseded(Some(unfinished)));
    }
    let (review, _) = store.queue_review(
        &submission_id,
        &doc.id,
        &sha,
        verdict,
        body.as_deref(),
        payload.hold,
        payload.release_hold && !payload.hold,
        now_ms(),
    )?;
    state.owner_doc_review_wake.notify_one();
    Ok(queued_response(&review))
}

/// Characters in a reviewer's overall text (appendix F3).
const MAX_SHARE_REVIEW_BODY: usize = 20_000;

/// A shared reviewer's send (appendix G2): the owner's fields, with no
/// merge-hold option.
#[derive(Debug, Deserialize)]
pub(super) struct SubmitShareReviewRequest {
    submission_id: String,
    sha: String,
    verdict: String,
    #[serde(default)]
    body: Option<String>,
}

/// The share's drafts on `sha`, as the review will carry them.
fn share_comments(
    state: &AppState,
    share_id: &str,
    sha: &str,
) -> Result<Vec<SentComment>, ApiError> {
    Ok(owner_doc_store(state)
        .share_drafts(share_id)?
        .into_iter()
        .filter(|draft| draft.commit_sha == sha)
        .map(|draft| SentComment {
            quote: draft.quote,
            body: draft.body,
        })
        .collect())
}

/// Requeues a failed reviewer review with its own verdict and text,
/// snapshotting the comments it will now carry. 409 when a newer review of
/// its revision from the same share took its drafts over. Call under the
/// review lock.
fn requeue_share_review(
    state: &AppState,
    review: &OwnerDocReview,
    share_id: &str,
) -> Result<(StatusCode, Value), ApiError> {
    let store = owner_doc_store(state);
    let requeued = store.requeue_review(&review.id, now_ms())?;
    if requeued.status == "failed" {
        return Err(conflict(
            "A newer review of this revision was sent, so this one can no longer be sent again",
        ));
    }
    store.set_sent_comments(
        &review.id,
        &share_comments(state, share_id, &review.commit_sha)?,
    )?;
    state.owner_doc_review_wake.notify_one();
    Ok(queued_response(&requeued))
}

/// `POST /s/{share_id}/~api/review` (appendix G2): validates and saves the
/// reviewer's submission as `queued`, then answers `202`; the owner's
/// review worker posts it. It never places or releases a merge hold, and
/// never touches the owner's drafts, review request or doc state.
pub(super) async fn submit_share_review(
    state: &Arc<AppState>,
    share: &OwnerDocShare,
    payload: SubmitShareReviewRequest,
) -> Result<(StatusCode, Value), ApiError> {
    let submission_id = payload.submission_id.trim().to_owned();
    if !valid_submission_id(&submission_id) {
        return Err(bad_request(
            "submission_id must be 8-64 letters, digits, '-' or '_'",
        ));
    }
    let sha = payload.sha.trim().to_ascii_lowercase();
    if !is_full_commit_sha(&sha) {
        return Err(bad_request("sha must be a full 40-character commit SHA"));
    }
    let verdict = OwnerDocVerdict::parse(payload.verdict.trim())
        .ok_or_else(|| bad_request("verdict must be approve, changes_requested or comment"))?;
    let body = payload
        .body
        .as_deref()
        .map(str::trim)
        .filter(|body| !body.is_empty())
        .map(ToOwned::to_owned);
    if body
        .as_deref()
        .is_some_and(|body| body.chars().count() > MAX_SHARE_REVIEW_BODY)
    {
        return Err(bad_request(format!(
            "The overall comment is limited to {MAX_SHARE_REVIEW_BODY} characters"
        )));
    }
    let store = owner_doc_store(state);
    // Only a revision this share was shared at; an older one is still
    // accepted, and posts at that revision.
    if !store.share_round_commits(&share.id)?.contains(&sha) {
        return Err(ApiError::Status {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            detail: "That revision was not shared with you".to_owned(),
        });
    }
    // Answers that only read the saved row come before the lock: the worker
    // holds it while GitHub posts, and a resend must not wait for that.
    match store.review(&submission_id)? {
        Some(existing) if existing.share_id.as_deref() != Some(share.id.as_str()) => {
            return Err(conflict("submission_id belongs to another review"));
        }
        Some(existing) if existing.status == "posted" => {
            return Ok((StatusCode::OK, review_response(&existing)));
        }
        Some(existing) if matches!(existing.status.as_str(), "queued" | "submitting") => {
            state.owner_doc_review_wake.notify_one();
            return Ok(queued_response(&existing));
        }
        _ => {
            if store.unfinished_share_submission(&share.id)?.is_some() {
                return Err(conflict("Your previous review is still being sent"));
            }
        }
    }
    let _guard = state.owner_doc_review_lock.lock().await;
    if let Some(existing) = store.review(&submission_id)? {
        if existing.share_id.as_deref() != Some(share.id.as_str()) {
            return Err(conflict("submission_id belongs to another review"));
        }
        return match existing.status.as_str() {
            "posted" => Ok((StatusCode::OK, review_response(&existing))),
            "queued" | "submitting" => {
                state.owner_doc_review_wake.notify_one();
                Ok(queued_response(&existing))
            }
            _ => match store.unfinished_share_submission(&share.id)? {
                Some(_) => Err(conflict("Your previous review is still being sent")),
                None => requeue_share_review(state, &existing, &share.id),
            },
        };
    }
    if store.unfinished_share_submission(&share.id)?.is_some() {
        return Err(conflict("Your previous review is still being sent"));
    }
    let (review, _) = store.queue_share_review(
        &submission_id,
        &share.doc_id,
        &share.id,
        &sha,
        verdict,
        body.as_deref(),
        &share_comments(state, &share.id, &sha)?,
        now_ms(),
    )?;
    state.owner_doc_review_wake.notify_one();
    Ok(queued_response(&review))
}

/// `POST /docs/{id}/shares/{share_id}/reviews/{submission_id}/retry`: the
/// owner's Retry on a reviewer review that failed (appendix G4).
pub(super) async fn retry_share_review(
    state: &Arc<AppState>,
    doc: &OwnerDoc,
    share_id: &str,
    submission_id: &str,
) -> Result<(StatusCode, Value), ApiError> {
    let _guard = state.owner_doc_review_lock.lock().await;
    let store = owner_doc_store(state);
    let review = store
        .review(submission_id)?
        .filter(|review| review.doc_id == doc.id && review.share_id.as_deref() == Some(share_id))
        .ok_or(ApiError::NotFound("Review not found"))?;
    match review.status.as_str() {
        "failed" => {
            if store.unfinished_share_submission(share_id)?.is_some() {
                return Err(conflict("Another review from this reviewer is being sent"));
            }
            requeue_share_review(state, &review, share_id)
        }
        "posted" => Ok((StatusCode::OK, review_response(&review))),
        _ => {
            state.owner_doc_review_wake.notify_one();
            Ok(queued_response(&review))
        }
    }
}

/// The worker's first pass over a `queued` row: today's synchronous steps,
/// unchanged. A doc with no PR (sm#1946) or a closed one goes to the PR the
/// target names; an open PR takes the review directly.
async fn start_queued(state: &Arc<AppState>, review: OwnerDocReview) -> Result<(), ApiError> {
    let store = owner_doc_store(state);
    let doc = store
        .get(&review.doc_id)?
        .ok_or(ApiError::NotFound("Doc not found"))?;
    let pr = match doc.pr_number {
        Some(pr_number) => {
            let (lookup_state, repo) = (state.clone(), doc.repo.clone());
            let pr = tokio::task::spawn_blocking(move || {
                doc_pull_request(&lookup_state, &repo, pr_number, true)
            })
            .await
            .map_err(|error| anyhow::anyhow!("PR lookup task failed: {error}"))?
            .map_err(github_failure)?;
            pr.is_open().then_some((pr_number, pr))
        }
        None => None,
    };
    let mut target = if pr.is_none() {
        // A lookup GitHub could not answer is retried; a target that
        // refuses the review is not.
        Some(
            super::reopen::target(state, &doc)
                .await
                .map_err(|error| match error {
                    ApiError::Status { detail, .. } if transient_github_error(&detail) => {
                        github_failure(detail)
                    }
                    other => other,
                })?,
        )
    } else {
        None
    };
    // A shared reviewer's review never places or releases a merge hold.
    let owner_review = review.share_id.is_none();
    let hold = review.schedule.hold && owner_review;
    let release_hold = review.schedule.release_hold && owner_review;
    if let Some(target) = target.as_mut() {
        let stem = StdPath::new(&doc.path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("doc");
        target["branch"] = json!(format!("sm-doc/{stem}-{}", &review.id[..8]));
        target["hold"] = json!(hold);
    } else if let Some((pr_number, _)) = pr.as_ref().filter(|_| hold) {
        super::super::merge_holds::change(
            state.clone(),
            super::super::merge_holds::HoldRequest {
                repo: doc.repo.clone(),
                pr: *pr_number,
                reason: None,
                requester_session_id: None,
            },
            false,
            true,
        )
        .await?;
    } else if let Some((pr_number, _)) = pr.as_ref().filter(|_| release_hold) {
        // Released before the review posts, so its wake carries no hold
        // line. A retry, or a release from another control, finds none.
        match super::super::merge_holds::change(
            state.clone(),
            super::super::merge_holds::HoldRequest {
                repo: doc.repo.clone(),
                pr: *pr_number,
                reason: None,
                requester_session_id: None,
            },
            true,
            false,
        )
        .await
        {
            Err(ApiError::Status {
                status: StatusCode::NOT_FOUND,
                ..
            }) => {}
            other => {
                other?;
            }
        }
    }
    let bytes = load_doc_bytes_async(state, &doc, &review.commit_sha).await?;
    let review = store.start_review(&review.id, &git_blob_sha(&bytes), target.as_ref())?;
    run_blocking(state, review, pr.map(|(_, pr)| pr))
        .await
        .map(|_| ())
}

/// What a failed attempt says, for the row's `error` and the bar's note.
fn error_text(error: &ApiError) -> String {
    match error {
        ApiError::Internal(error) => format!("{error:#}"),
        ApiError::NotFound(detail) => (*detail).to_owned(),
        ApiError::Status { detail, .. } => detail.clone(),
        ApiError::StatusBody { body, .. } => body["detail"].as_str().unwrap_or("").to_owned(),
        ApiError::Auth { detail, .. } => (*detail).to_owned(),
    }
}

/// Whether a failed attempt is worth retrying (J.4): network trouble,
/// GitHub 5xx or rate limits, a failed spawn. Refusals (GitHub 4xx, a
/// target that refuses, comments on files the PR does not change) are not.
fn transient(error: &ApiError) -> bool {
    match error {
        ApiError::Internal(_) => true,
        ApiError::Status { status, detail } if *status == StatusCode::SERVICE_UNAVAILABLE => {
            transient_github_error(detail)
        }
        _ => false,
    }
}

fn transient_github_error(detail: &str) -> bool {
    let detail = detail.to_ascii_lowercase();
    // GitHub reports rate limits as 403 as well as 429.
    if detail.contains("rate limit") {
        return true;
    }
    let code = detail.match_indices("http ").find_map(|(at, _)| {
        detail
            .get(at + 5..at + 8)
            .and_then(|code| code.parse::<u16>().ok())
    });
    if let Some(code) = code {
        return code == 429 || code >= 500;
    }
    [
        "timed out",
        "timeout",
        "something went wrong",
        "connection",
        "could not resolve host",
        "network",
        "temporarily",
        "eof",
        "gh api failed",
        "gh api graphql failed",
        "task failed",
    ]
    .iter()
    .any(|marker| detail.contains(marker))
}

/// One attempt at a pending row; a failure is retried later or ends the
/// row `failed` with its message.
async fn attempt_review(state: &Arc<AppState>, review: OwnerDocReview) {
    let result = if review.status == "queued" {
        start_queued(state, review.clone()).await
    } else {
        run_blocking(state, review.clone(), None).await.map(|_| ())
    };
    let Err(error) = result else {
        return;
    };
    let detail = error_text(&error);
    let store = owner_doc_store(state);
    let policy = &state.owner_doc_review_retry;
    let now = now_ms();
    let queued_ms = review.schedule.queued_ms.unwrap_or(now);
    let deadline = queued_ms + policy.give_up_after.as_millis() as i64;
    let failures = review.schedule.attempts + 1;
    let gave_up = !(transient(&error) && now < deadline);
    let outcome = if gave_up {
        store.give_up_review(&review.id, &detail)
    } else {
        let next = (now + policy.delay(failures).as_millis() as i64).min(deadline);
        store.defer_review(&review.id, &detail, failures, next, queued_ms)
    };
    if let Err(write_error) = outcome {
        eprintln!(
            "Owner doc review {}: could not record the failure: {write_error:#}",
            review.id
        );
        return;
    }
    if gave_up && review.share_id.is_some() {
        if let Err(error) = super::share_fyi::failed(state, &review, &detail, queued_ms) {
            eprintln!(
                "Shared review {}: could not tell the owner it failed: {error:#}",
                review.id
            );
        }
    }
}

/// Runs the next due row, if any, and returns how long to wait before
/// looking again.
async fn run_due_review(
    state: &Arc<AppState>,
    left_alone: &BTreeSet<String>,
) -> anyhow::Result<Duration> {
    const IDLE: Duration = Duration::from_secs(60);
    let _guard = state.owner_doc_review_lock.lock().await;
    let now = now_ms();
    let rows: Vec<_> = owner_doc_store(state)
        .pending_reviews()?
        .into_iter()
        .filter(|row| !left_alone.contains(&row.id))
        .collect();
    let due = rows
        .iter()
        .find(|row| row.schedule.next_attempt_ms.is_none_or(|at| at <= now));
    let Some(review) = due.cloned() else {
        return Ok(rows
            .iter()
            .filter_map(|row| row.schedule.next_attempt_ms)
            .min()
            .map(|at| Duration::from_millis((at - now).max(1) as u64).min(IDLE))
            .unwrap_or(IDLE));
    };
    attempt_review(state, review).await;
    Ok(Duration::ZERO)
}

/// The review worker (J.3): wakes on each new row, at each retry time, and
/// at startup, so rows a restart left `queued` or `submitting` finish. A
/// server with the runtime off (a scratch server on a copy of live state)
/// leaves rows saved before it started to the live server.
pub(in crate::http) fn spawn_owner_doc_review_worker(state: Arc<AppState>) {
    let left_alone: BTreeSet<String> = if state.config.rust_core.runtime_enabled {
        BTreeSet::new()
    } else {
        owner_doc_store(&state)
            .pending_reviews()
            .unwrap_or_default()
            .into_iter()
            .map(|row| row.id)
            .collect()
    };
    tokio::spawn(async move {
        loop {
            if state.shutdown().is_stopped() {
                return;
            }
            let wait = match run_due_review(&state, &left_alone).await {
                Ok(wait) => wait,
                Err(error) => {
                    eprintln!("Owner doc review worker failed to list rows: {error:#}");
                    Duration::from_secs(5)
                }
            };
            if wait.is_zero() {
                continue;
            }
            tokio::select! {
                _ = state.owner_doc_review_wake.notified() => {}
                _ = sleep(wait) => {}
            }
        }
    });
}

/// `GET …/head`'s `review_submission` (J.5): the doc's newest owner
/// submission that is not posted, or was posted in the last 15 s. A failed
/// row that a newer submission of its revision replaced is not shown; it
/// can no longer be submitted again.
pub(super) fn review_submission_json(state: &AppState, doc_id: &str) -> Result<Value, ApiError> {
    let reviews = owner_doc_store(state).reviews(doc_id)?;
    let now = time::OffsetDateTime::now_utc();
    let recent = |at: Option<&str>| {
        at.and_then(|at| {
            time::OffsetDateTime::parse(at, &time::format_description::well_known::Rfc3339).ok()
        })
        .is_some_and(|at| now - at <= time::Duration::seconds(15))
    };
    let shown = reviews
        .iter()
        .enumerate()
        .rev()
        .find(|(i, review)| match review.status.as_str() {
            "posted" => recent(review.posted_at.as_deref()),
            "failed" => !reviews[i + 1..]
                .iter()
                .any(|newer| newer.commit_sha == review.commit_sha),
            _ => true,
        });
    Ok(match shown {
        None => Value::Null,
        Some((_, review)) => json!({
            "submission_id": review.id,
            "status": review.status,
            "error": review.error,
            "queued_at": review.queued_at.as_deref().unwrap_or(&review.submitted_at),
            "github_review_url": review.github_review_url,
            "delivered_to_session_id": review.delivered_to_session_id,
            "commit_sha": review.commit_sha,
            "verdict": review.verdict,
            "body": review.body.clone().unwrap_or_default(),
        }),
    })
}

/// The doc's latest posted review while no agent has it and no newer
/// revision was published (sm#2643), so the reader offers Assign on any
/// load, not only in the page that submitted it.
pub(super) fn undelivered_review_json(state: &AppState, doc_id: &str) -> Result<Value, ApiError> {
    let store = owner_doc_store(state);
    let Some(review) = store
        .review_history(doc_id)?
        .into_iter()
        .map(|(review, _)| review)
        .rfind(|review| review.status == "posted")
    else {
        return Ok(Value::Null);
    };
    let published_at = store.publishes(doc_id)?.pop().map(|p| p.published_at);
    let posted_at = review.posted_at.as_deref().unwrap_or(&review.submitted_at);
    Ok(
        if crate::owner_docs::review_awaits_agent(
            review.delivered_to_session_id.is_some(),
            posted_at,
            published_at.as_deref(),
        ) {
            json!({"submission_id": review.id, "github_review_url": review.github_review_url})
        } else {
            Value::Null
        },
    )
}

async fn run_blocking(
    state: &Arc<AppState>,
    review: OwnerDocReview,
    fresh: Option<DocPullRequest>,
) -> Result<Value, ApiError> {
    super::reopen::prepare(state, &review).await?;
    let state = state.clone();
    let result = tokio::task::spawn_blocking(move || run_submission(&state, review, fresh))
        .await
        .map_err(|error| anyhow::anyhow!("review submit task failed: {error}"))?;
    result.map(|review| review_response(&review))
}

/// Carries a `submitting` row to `posted`, or returns the error for the
/// worker to retry or give up on. `fresh` is the open
/// PR when this call just inserted the row, so there is nothing on GitHub
/// yet; otherwise the row is reconciled against GitHub first.
fn run_submission(
    state: &AppState,
    review: OwnerDocReview,
    fresh: Option<DocPullRequest>,
) -> Result<OwnerDocReview, ApiError> {
    let store = owner_doc_store(state);
    let mut doc = store
        .get(&review.doc_id)?
        .ok_or(ApiError::NotFound("Doc not found"))?;
    let target = store.review_target(&review.id)?;
    if let Some(pr) = target.as_ref().and_then(|t| t["target_pr"].as_i64()) {
        doc.pr_number = Some(pr);
    }
    let body_only = target.as_ref().is_some_and(super::reopen::body_only);
    let pr_number = doc
        .pr_number
        .ok_or_else(|| conflict("This doc has no PR, so it is read-only"))?;
    // A reviewer review carries only its own share's drafts on the reviewed
    // revision (appendix G2).
    let share = review_share(state, &review)?;
    let drafts: Vec<OwnerDocDraft> = match &share {
        Some(share) => store.share_drafts(&share.id)?,
        None => store.drafts(&doc.id)?,
    }
    .into_iter()
    .filter(|draft| draft.commit_sha == review.commit_sha)
    .collect();
    let verdict = OwnerDocVerdict::parse(&review.verdict).unwrap_or(OwnerDocVerdict::Comment);
    let mut body = match &share {
        Some(share) => reviewer_review_body(&share.name, &review, &share.id),
        None => review_body(verdict, review.body.as_deref(), &review.id),
    };
    // The review PR carries no file when the doc was deleted, so the body
    // says where the reviewed revision lives.
    if let Some(t) = target.as_ref().filter(|t| t["doc_deleted"] == true) {
        body.push_str(&format!(
            "\n\n{} is not on {}. The reviewed revision is commit {}{}.",
            doc.path,
            t["base"].as_str().unwrap_or(""),
            review.commit_sha,
            t["from_pr"]
                .as_i64()
                .map(|pr| format!(", published on PR #{pr}"))
                .unwrap_or_default()
        ));
    }
    if body_only && !drafts.is_empty() {
        body.push_str(&format!(
            "\n\nComments on {}, written against {}:\n",
            doc.path,
            &review.commit_sha[..7]
        ));
        for (i, draft) in drafts.iter().enumerate() {
            body.push_str(&format!(
                "\n{}.\n> {}\n\n{}\n",
                i + 1,
                draft.quote.replace('\n', "\n> "),
                draft.body
            ));
        }
    }
    let marker = review_marker(&review.id);
    let source = state.owner_doc_source.as_ref();

    let pr = match fresh {
        Some(pr) => pr,
        None => {
            let on_github = source
                .viewer_reviews(&doc.repo, pr_number)
                .map_err(github_failure)?;
            let marked = |pending: bool| {
                on_github
                    .iter()
                    .find(|r| r.body.contains(&marker) && (r.state == "PENDING") == pending)
            };
            if let Some(submitted) = marked(false) {
                return finish_from_github(state, &doc, &review, &drafts, submitted);
            }
            if let Some(pending) = marked(true) {
                let existing: Vec<_> = pending.comments.clone();
                return post_and_submit(
                    state,
                    &doc,
                    &review,
                    &drafts,
                    &body,
                    &pending.node_id,
                    existing,
                );
            }
            if let Some(stale) = review.pending_review_node_id.as_deref() {
                let _ = source.delete_pending_review(stale);
                store.set_pending_review_node_id(&review.id, None)?;
            }
            let pr = doc_pull_request(state, &doc.repo, pr_number, true).map_err(github_failure)?;
            if !pr.is_open() {
                return Err(conflict(format!(
                    "PR #{pr_number} is {}, so the doc is read-only",
                    pr.state
                )));
            }
            pr
        }
    };

    // GitHub takes comments only on files the PR changes. Say so rather
    // than let every comment fail (sm#1591). Only the head revision is
    // checked: an older one resolves against the diff at that commit, which
    // may still hold the doc (spec F7). A failed lookup leaves the answer to
    // GitHub.
    if !body_only
        && !drafts.is_empty()
        && review.commit_sha == pr.head_sha
        && matches!(
            source.pr_changes_path(&doc.repo, pr_number, &doc.path),
            Ok(false)
        )
    {
        return Err(conflict(format!(
            "{} Ask the doc's author to push a change to it on the PR, then submit again. Your comments are kept.",
            doc_not_in_pr_diff(pr_number, &doc.path)
        )));
    }
    let pending_id = match source.add_pending_review(
        &pr.node_id,
        if body_only {
            &pr.head_sha
        } else {
            &review.commit_sha
        },
        &body,
    ) {
        Ok(id) => id,
        // The review may exist even though the response was lost: look for
        // it by marker before calling the attempt failed.
        Err(error) => match source.viewer_reviews(&doc.repo, pr_number) {
            Ok(on_github) => match on_github.iter().find(|r| r.body.contains(&marker)) {
                Some(found) if found.state != "PENDING" => {
                    return finish_from_github(state, &doc, &review, &drafts, found)
                }
                Some(found) => found.node_id.clone(),
                None => {
                    return Err(github_failure(format!(
                        "GitHub refused the review: {error}"
                    )));
                }
            },
            // Unknown: leave the row submitting; a retry reconciles it.
            Err(_) => {
                return Err(github_failure(format!(
                    "GitHub refused the review: {error}"
                )))
            }
        },
    };
    store.set_pending_review_node_id(&review.id, Some(&pending_id))?;
    post_and_submit(
        state,
        &doc,
        &review,
        &drafts,
        &body,
        &pending_id,
        Vec::new(),
    )
}

/// Adds each draft's thread to the pending review (skipping ones whose body
/// is already there, when resuming), submits it, and finishes the row.
fn post_and_submit(
    state: &AppState,
    doc: &OwnerDoc,
    review: &OwnerDocReview,
    drafts: &[OwnerDocDraft],
    body: &str,
    pending_id: &str,
    existing: Vec<(String, bool)>,
) -> Result<OwnerDocReview, ApiError> {
    let source = state.owner_doc_source.as_ref();
    let mut existing = existing;
    let (mut line_comments, mut file_comments) = (0i64, 0i64);
    let body_only = owner_doc_store(state)
        .review_target(&review.id)?
        .is_some_and(|t| super::reopen::body_only(&t));
    if body_only {
        file_comments = drafts.len() as i64;
    }
    for draft in drafts.iter().filter(|_| !body_only) {
        let text = comment_body(draft);
        if let Some(position) = existing.iter().position(|(posted, _)| *posted == text) {
            let (_, has_line) = existing.remove(position);
            if has_line {
                line_comments += 1;
            } else {
                file_comments += 1;
            }
            continue;
        }
        // A null thread means the line didn't take; the comment then goes
        // on the file, still quoting its selection. An error may be a lost
        // response, so check the pending review before falling back.
        if let Some(line) = draft.line {
            match source.add_review_thread(pending_id, &doc.path, Some(line), &text) {
                Ok(true) => {
                    line_comments += 1;
                    continue;
                }
                Ok(false) => {}
                Err(error) => match pending_thread(state, doc, pending_id, &text) {
                    Ok(Some(true)) => {
                        line_comments += 1;
                        continue;
                    }
                    Ok(Some(false)) => {
                        file_comments += 1;
                        continue;
                    }
                    Ok(None) => {}
                    Err(_) => return abort(state, doc, review, drafts, pending_id, error),
                },
            }
        }
        match source.add_review_thread(pending_id, &doc.path, None, &text) {
            Ok(true) => file_comments += 1,
            Ok(false) => {
                return abort(
                    state,
                    doc,
                    review,
                    drafts,
                    pending_id,
                    "GitHub did not create a file comment".to_owned(),
                )
            }
            Err(error) => return abort(state, doc, review, drafts, pending_id, error),
        }
    }
    match source.submit_pending_review(pending_id, body) {
        Ok(submitted) => finish(
            state,
            doc,
            review,
            drafts,
            submitted.database_id,
            &submitted.url,
            submitted.submitted_at,
            line_comments,
            file_comments,
        ),
        Err(error) => abort(state, doc, review, drafts, pending_id, error),
    }
}

/// Whether the pending review already holds a thread with `text`, and if so
/// whether it is on a line.
fn pending_thread(
    state: &AppState,
    doc: &OwnerDoc,
    pending_id: &str,
    text: &str,
) -> Result<Option<bool>, String> {
    let pr_number = doc.pr_number.ok_or("doc has no PR")?;
    let on_github = state
        .owner_doc_source
        .viewer_reviews(&doc.repo, pr_number)?;
    Ok(on_github
        .iter()
        .find(|review| review.node_id == pending_id)
        .and_then(|review| review.comments.iter().find(|(body, _)| body == text))
        .map(|(_, has_line)| *has_line))
}

/// A GitHub error after the pending review exists. If the review was in
/// fact submitted (the response was lost), finish from it; otherwise delete
/// the pending review so none is left under the owner's account. Either
/// way the row stays `submitting`: the worker decides whether to retry
/// (which reconciles by marker, resuming a pending review the delete
/// missed) or to give up.
fn abort(
    state: &AppState,
    doc: &OwnerDoc,
    review: &OwnerDocReview,
    drafts: &[OwnerDocDraft],
    pending_id: &str,
    error: String,
) -> Result<OwnerDocReview, ApiError> {
    let source = state.owner_doc_source.as_ref();
    let marker = review_marker(&review.id);
    if let Some(pr_number) = doc.pr_number {
        if let Ok(on_github) = source.viewer_reviews(&doc.repo, pr_number) {
            if let Some(submitted) = on_github
                .iter()
                .find(|r| r.body.contains(&marker) && r.state != "PENDING")
            {
                return finish_from_github(state, doc, review, drafts, submitted);
            }
        }
    }
    if let Err(delete_error) = source.delete_pending_review(pending_id) {
        eprintln!(
            "Owner doc review {}: could not delete pending review {pending_id}: {delete_error}",
            review.id
        );
        // The pending review may still be on GitHub, holding the PR's one
        // pending slot: keep retrying, so a later attempt resumes or
        // deletes it, rather than releasing the submission now.
        return Err(ApiError::Internal(anyhow::anyhow!(
            "GitHub refused the review: {error}. Its unfinished draft on GitHub could not be removed yet."
        )));
    }
    owner_doc_store(state).set_pending_review_node_id(&review.id, None)?;
    Err(github_failure(format!(
        "GitHub refused the review: {error}"
    )))
}

fn finish_from_github(
    state: &AppState,
    doc: &OwnerDoc,
    review: &OwnerDocReview,
    drafts: &[OwnerDocDraft],
    submitted: &DocReviewOnGitHub,
) -> Result<OwnerDocReview, ApiError> {
    let body_only = owner_doc_store(state)
        .review_target(&review.id)?
        .is_some_and(|t| super::reopen::body_only(&t));
    let line_comments = submitted.comments.iter().filter(|(_, line)| *line).count() as i64;
    let file_comments = submitted.comments.len() as i64 - line_comments;
    let (line_comments, file_comments) = if body_only {
        (0, drafts.len() as i64)
    } else {
        (line_comments, file_comments)
    };
    finish(
        state,
        doc,
        review,
        drafts,
        submitted.database_id,
        &submitted.url,
        submitted.submitted_at.clone(),
        line_comments,
        file_comments,
    )
}

#[allow(clippy::too_many_arguments)]
fn finish(
    state: &AppState,
    doc: &OwnerDoc,
    review: &OwnerDocReview,
    drafts: &[OwnerDocDraft],
    github_review_id: Option<i64>,
    review_url: &str,
    posted_at: Option<String>,
    line_comments: i64,
    file_comments: i64,
) -> Result<OwnerDocReview, ApiError> {
    let share = review_share(state, review)?;
    // A reviewer's wake names no merge hold: their review cannot release one.
    let hold_line = doc
        .pr_number
        .filter(|_| share.is_none())
        .and_then(|pr| {
            super::super::claims::work_claim_store(state)
                .merge_hold(&doc.repo, pr)
                .ok()
                .flatten()
        })
        .map(|h| h.placed_message());
    let target = owner_doc_store(state).review_target(&review.id)?;
    let wake_session = review_wake_target(state, doc);
    let wake = wake_session.map(|session_id| {
        (session_id, {
            let mut text = match &share {
                Some(share) => render_reviewer_review_wake(
                    &state.config.owner_name,
                    &share.name,
                    doc,
                    review,
                    review_url,
                    line_comments,
                    file_comments,
                ),
                None => render_owner_review_wake(
                    &state.config.owner_name,
                    doc,
                    review,
                    review_url,
                    line_comments,
                    file_comments,
                ),
            };
            text.push_str(&target_note(doc, review, target.as_ref()));
            if let Some(line) = &hold_line {
                text.push_str(&format!("\n{line}"));
            }
            text
        })
    });
    let (posted, changed) = owner_doc_store(state).finish_review(
        &review.id,
        &PostedOwnerDocReview {
            github_review_id,
            github_review_url: review_url.to_owned(),
            posted_at,
            line_comment_count: line_comments,
            file_comment_count: file_comments,
            draft_ids: drafts.iter().map(|draft| draft.id.clone()).collect(),
            wake,
        },
    )?;
    // The owner's review answers the agent's open asks; a reviewer's does
    // not, so the owner's own review request stays open.
    if changed && share.is_some() {
        if let Err(error) = super::share_fyi::posted(state, doc, &posted) {
            eprintln!(
                "Shared review {}: could not tell the owner: {error:#}",
                review.id
            );
        }
    }
    if changed {
        if let Some(target) = posted
            .delivered_to_session_id
            .as_deref()
            .filter(|_| share.is_none())
        {
            if let Err(error) = super::super::messages::owner_message_store(state)
                .answer_session(target, "doc_review")
            {
                eprintln!(
                    "Owner doc review {}: could not clear open asks for {target}: {error:#}",
                    review.id
                );
            }
        }
        super::super::board::request_recompute(state);
    }
    if changed && state.config.rust_core.runtime_enabled {
        if let Some(target) = posted.delivered_to_session_id.as_deref() {
            let runtime = TmuxRuntime::from_app_config(&state.config);
            if let Err(error) = state
                .session_store
                .drain_runtime_pending_messages_for_session(target, &runtime)
            {
                eprintln!(
                    "Owner doc review {}: immediate wake delivery failed: {error:#}",
                    review.id
                );
            }
        }
    }
    Ok(posted)
}

/// The share a reviewer review came through. A row whose share row is gone
/// cannot name its reviewer, so it is refused rather than posted unnamed.
fn review_share(
    state: &AppState,
    review: &OwnerDocReview,
) -> Result<Option<OwnerDocShare>, ApiError> {
    let Some(share_id) = review.share_id.as_deref() else {
        return Ok(None);
    };
    owner_doc_store(state)
        .share(share_id)?
        .map(Some)
        .ok_or(ApiError::NotFound(
            "The share this review came through is gone",
        ))
}

#[derive(Debug, Deserialize)]
pub(super) struct AssignReviewRequest {
    review_id: String,
}

/// The task a new agent gets for a review nobody was left to take.
/// A spawn whose brief was sent but not confirmed still left a live agent
/// holding it: that agent, with the warning, else the spawn's own result.
fn spawned_or_retained(
    created: Result<SessionRecord, ApiError>,
    lookup: impl Fn(&str) -> Result<Option<SessionRecord>, ApiError>,
) -> Result<(SessionRecord, Option<String>), ApiError> {
    match created {
        Ok(session) => Ok((session, None)),
        Err(ApiError::StatusBody { status, body })
            if body["code"] == "spawn_acceptance_unknown" =>
        {
            let retained = match body["session_id"].as_str() {
                Some(id) => lookup(id)?,
                None => None,
            };
            match retained {
                Some(session) => Ok((session, body["detail"].as_str().map(str::to_owned))),
                None => Err(ApiError::StatusBody { status, body }),
            }
        }
        Err(error) => Err(error),
    }
}

/// Where a review went when it is not on the doc's own open PR, for the
/// author's wake and an assigned agent's brief alike.
fn target_note(doc: &OwnerDoc, review: &OwnerDocReview, target: Option<&Value>) -> String {
    let mut text = String::new();
    let Some(t) = target.filter(|t| super::reopen::body_only(t)) else {
        return text;
    };
    if t["kind"] == "attach" {
        text.push_str(&format!("\nThe doc had no PR, so this review went to PR #{0}, which changes it. Publish its next revision there with sm doc publish --pr {0}.",t["target_pr"]));
    } else {
        text.push_str(&format!(
            "\nOpened PR #{} from {} for this review.",
            t["target_pr"],
            t["base"].as_str().unwrap_or("")
        ));
    }
    if t["doc_deleted"] == true {
        text.push_str(&format!("\n{} is not on {}, so the PR carries no file; the review quotes revision {}. Apply the comments where the doc's content now lives.",doc.path,t["base"].as_str().unwrap_or(""),&review.commit_sha[..7]));
    } else if t["doc_changed"] == true {
        text.push_str(
            "\nThe document changed since the reviewed revision; comments quote the original text.",
        );
    }
    text
}

pub(super) fn assign_task_text(
    owner_name: &str,
    reviewer_name: Option<&str>,
    doc: &OwnerDoc,
    review: &OwnerDocReview,
    target: Option<&Value>,
) -> String {
    // The review may have gone to a new PR (sm#2645): name that one.
    let mut doc = doc.clone();
    if let Some(pr) = target.and_then(|t| t["target_pr"].as_i64()) {
        doc.pr_number = Some(pr);
    }
    let pr = doc.pr_number.unwrap_or_default();
    let next = if target.is_some_and(|t| t["doc_deleted"] == true) {
        "Apply the review where the doc's content now lives, open a PR for it, and run `sm pr` from its branch.".to_owned()
    } else {
        format!(
            "Check out the PR branch in your own worktree, run `sm pr` from it to claim the PR, \
             address the review, push, and republish with `sm doc publish {path} --pr {pr} --review`.",
            path = doc.path
        )
    };
    let url = review.github_review_url.as_deref().unwrap_or_default();
    let (whose, wake) = match reviewer_name {
        Some(reviewer) => (
            format!("{reviewer}'s (shared reviewer, not {owner_name})"),
            render_reviewer_review_wake(
                owner_name,
                reviewer,
                &doc,
                review,
                url,
                review.line_comment_count,
                review.file_comment_count,
            ),
        ),
        None => (
            format!("{owner_name}'s"),
            render_owner_review_wake(
                owner_name,
                &doc,
                review,
                url,
                review.line_comment_count,
                review.file_comment_count,
            ),
        ),
    };
    format!(
        "[sm review] Your task is {whose} latest review of \"{title}\" on PR #{pr} in {repo}. \
         The agent that wrote the doc has ended, so the review is yours.\n{wake}{note}\n{next}",
        title = doc.title,
        repo = doc.repo,
        note = target_note(&doc, review, target),
    )
}

/// `POST /docs/{id}/assign` (sm#1580, appendix D5): starts an agent of the
/// ended author's type and model in the repo's checkout, with the doc's
/// latest undelivered review as its task. Eligibility is checked here, not
/// on the page, so a stale page can never start a second agent.
pub(super) async fn assign_review(
    state: &Arc<AppState>,
    doc: &OwnerDoc,
    payload: AssignReviewRequest,
) -> Result<Value, ApiError> {
    let _guard = state.owner_doc_review_lock.lock().await;
    let store = owner_doc_store(state);
    let review_id = payload.review_id.trim();
    let review = store
        .review(review_id)?
        .filter(|review| review.doc_id == doc.id && review.status == "posted")
        .ok_or_else(|| conflict("Review not found"))?;
    if let Some(session_id) = review.delivered_to_session_id.as_deref() {
        return Err(conflict(format!(
            "Review is already with {}",
            session_name_or_id(state, session_id)
        )));
    }
    let latest = store
        .review_history(&doc.id)?
        .into_iter()
        .map(|(review, _)| review)
        .rfind(|review| review.status == "posted");
    if latest.as_ref().map(|latest| latest.id.as_str()) != Some(review.id.as_str()) {
        return Err(conflict("A newer review exists; reload"));
    }
    if let Some(session_id) = review_wake_recipient(state, doc) {
        return Err(conflict(format!(
            "The doc has an agent again: {}",
            session_name_or_id(state, &session_id)
        )));
    }
    // Undelivered and the latest review, so only a later publish can make
    // it no longer wait: an agent already took it up (sm#1606).
    if store.any_review_awaiting_agent(&doc.id)?.is_none() {
        return Err(conflict(
            "A newer revision was published after this review; reload",
        ));
    }
    // A shared reviewer's review names its reviewer, never the owner.
    let reviewer_name = match review.share_id.as_deref() {
        Some(share_id) => Some(
            store
                .share(share_id)?
                .map_or_else(|| "A shared reviewer".to_owned(), |share| share.name),
        ),
        None => None,
    };
    let working_dir = store
        .publishes(&doc.id)?
        .into_iter()
        .rev()
        .filter_map(|publish| publish.checkout_root)
        .find(|root| StdPath::new(root).is_dir())
        .ok_or_else(|| {
            conflict(format!(
                "No local checkout is known for {}; start the agent yourself.",
                crate::owner_docs::repo_name(&doc.repo)
            ))
        })?;
    let author = state.session_store.get_session(&doc.author_session_id)?;
    let payload = CreateCoreSessionRequest {
        id: None,
        name: None,
        working_dir: Some(working_dir),
        provider: author.as_ref().map(|author| author.provider.clone()),
        parent_session_id: None,
        node: None,
        initial_message: Some(assign_task_text(
            &state.config.owner_name,
            reviewer_name.as_deref(),
            doc,
            &review,
            store.review_target(&review.id)?.as_ref(),
        )),
        model: author.as_ref().and_then(|author| author.model.clone()),
        reasoning_effort: author
            .as_ref()
            .and_then(|author| author.reasoning_effort.clone()),
        wait: None,
        max_wait_seconds: None,
        spawn_prompt_source: Some(SpawnBriefSource {
            kind: "positional".to_owned(),
            path: None,
        }),
        spawn_brief: None,
        started_by_sm: true,
    };
    // An unconfirmed brief still left a live agent holding it (sm#2645):
    // record it like a confirmed spawn so Assign cannot start a second one.
    let (session, warning) = spawned_or_retained(
        super::super::create_session_from_request(state.clone(), payload).await,
        |id| Ok(state.session_store.get_session(id)?),
    )?;
    store.assign_review(&review.id, &session.id)?;
    Ok(json!({
        "session_id": session.id,
        "name": session_display_name(session.clone()),
        "agent": super::doc_agent(state, doc),
        "warning": warning,
    }))
}

fn session_name_or_id(state: &AppState, session_id: &str) -> String {
    state
        .session_store
        .get_session(session_id)
        .ok()
        .flatten()
        .map(session_display_name)
        .unwrap_or_else(|| session_id.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(title: &str) -> OwnerDoc {
        OwnerDoc {
            id: "d0c00001".into(),
            repo: "acme/widgets".into(),
            path: "specs/memo.html".into(),
            pr_number: Some(12),
            author_session_id: "author01".into(),
            author_session_name: None,
            title: title.into(),
            note: None,
            retracted_at: None,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    fn review(verdict: &str) -> OwnerDocReview {
        OwnerDocReview {
            id: "sub-0001".into(),
            status: "submitting".into(),
            pending_review_node_id: None,
            doc_id: "d0c00001".into(),
            commit_sha: "abcdef0123456789abcdef0123456789abcdef01".into(),
            blob_sha: "b".repeat(40),
            verdict: verdict.into(),
            body: None,
            line_comment_count: 0,
            file_comment_count: 0,
            github_review_id: None,
            github_review_url: None,
            submitted_at: String::new(),
            delivered_to_session_id: None,
            posted_at: None,
            error: None,
            queued_at: None,
            share_id: None,
            schedule: Default::default(),
        }
    }

    #[test]
    fn assign_brief_names_the_review_pr_and_a_deleted_doc() {
        let mut posted = review("comment");
        posted.github_review_url = Some("https://github.com/acme/widgets/pull/17#r".into());
        let deleted = json!({"kind":"new_pr","base":"main","target_pr":17,"doc_deleted":true});
        let text = assign_task_text("Rajesh", None, &doc("Memo"), &posted, Some(&deleted));
        assert!(text.contains("on PR #17 in acme/widgets"), "{text}");
        assert!(text.contains("(PR #17 @ abcdef0)"), "{text}");
        assert!(text.contains("specs/memo.html is not on main"), "{text}");
        assert!(
            text.ends_with("open a PR for it, and run `sm pr` from its branch."),
            "{text}"
        );
        assert!(!text.contains("#12"), "{text}");
        let own = assign_task_text("Rajesh", None, &doc("Memo"), &posted, None);
        assert!(own.contains("on PR #12"), "{own}");
        assert!(
            own.ends_with("`sm doc publish specs/memo.html --pr 12 --review`."),
            "{own}"
        );
    }

    #[test]
    fn assign_keeps_the_agent_an_unconfirmed_spawn_left_running() {
        let session: SessionRecord = serde_json::from_value(json!({
            "id": "5f16635d", "name": "n", "working_dir": "/repo", "tmux_session": "t",
            "log_file": "/tmp/l", "status": "running", "provider": "claude",
            "created_at": "2026-11-02T00:00:00Z", "last_activity": "2026-11-02T00:00:00Z"
        }))
        .unwrap();
        let unknown = || {
            Err(ApiError::StatusBody {
                status: StatusCode::CONFLICT,
                body: json!({"code":"spawn_acceptance_unknown","session_id":"5f16635d","detail":"not confirmed"}),
            })
        };
        let found = |_: &str| Ok(Some(session.clone()));
        let (kept, warning) = spawned_or_retained(unknown(), found).unwrap();
        assert_eq!(kept.id, "5f16635d");
        assert_eq!(warning.as_deref(), Some("not confirmed"));
        assert!(
            spawned_or_retained(unknown(), |_| Ok(None)).is_err(),
            "no live agent: refuse"
        );
        let refused = Err(ApiError::Status {
            status: StatusCode::CONFLICT,
            detail: "no".into(),
        });
        assert!(spawned_or_retained(refused, found).is_err());
    }

    #[test]
    fn wake_names_the_doc_pr_version_verdict_and_counts() {
        assert_eq!(
            render_owner_review_wake(
                "Rajesh",
                &doc("Decision memo"),
                &review("changes_requested"),
                "https://github.com/acme/widgets/pull/12#pullrequestreview-1",
                5,
                1
            ),
            "[sm review] Rajesh's review of \"Decision memo\" (PR #12 @ abcdef0) is here: https://github.com/acme/widgets/pull/12#pullrequestreview-1\nVerdict: changes requested · 5 line comments · 1 file comment"
        );
        assert!(
            render_owner_review_wake("Rajesh", &doc("M"), &review("approve"), "u", 0, 0)
                .ends_with("Verdict: approved · no comments")
        );
        assert!(
            render_owner_review_wake("Rajesh", &doc("M"), &review("comment"), "u", 1, 0)
                .ends_with("Verdict: comments · 1 line comment")
        );
    }

    #[test]
    fn wake_quotes_the_overall_text() {
        let mut approved = review("approve");
        approved.body = Some(
            "  Decisions look good.\n\nMerge after 2 Codex rounds. File only tickets that can start now.\n"
                .into(),
        );
        assert_eq!(
            render_owner_review_wake("Rajesh", &doc("M"), &approved, "u", 0, 0),
            "[sm review] Rajesh's review of \"M\" (PR #12 @ abcdef0) is here: u\nVerdict: approved · no line or file comments\nRajesh wrote:\n> Decisions look good.\n>\n> Merge after 2 Codex rounds. File only tickets that can start now."
        );

        let mut blank = review("approve");
        blank.body = Some(" \n ".into());
        assert!(
            render_owner_review_wake("Rajesh", &doc("M"), &blank, "u", 0, 0)
                .ends_with("Verdict: approved · no comments")
        );

        let mut long = review("comment");
        long.body = Some("é".repeat(WAKE_OVERALL_MAX_CHARS + 1));
        let wake = render_owner_review_wake("Rajesh", &doc("M"), &long, "u", 1, 0);
        assert!(wake.contains("Verdict: comments · 1 line comment\nRajesh wrote:\n> é"));
        assert!(wake.ends_with(&format!(
            "{}\n> … (truncated; read the rest at the link above)",
            "é".repeat(WAKE_OVERALL_MAX_CHARS)
        )));
    }

    #[test]
    fn bodies_carry_the_verdict_marker_and_quote() {
        assert_eq!(
            review_body(
                OwnerDocVerdict::ChangesRequested,
                Some("  Tighten §2. "),
                "sub-0001"
            ),
            "**Verdict: Changes requested**\n\nTighten §2.\n\n<!-- sm-review:sub-0001 -->"
        );
        assert_eq!(
            review_body(OwnerDocVerdict::Approve, Some(" "), "sub-0001"),
            "**Verdict: Approved**\n\n<!-- sm-review:sub-0001 -->"
        );
        let draft = OwnerDocDraft {
            id: "x".into(),
            doc_id: "d".into(),
            commit_sha: "c".into(),
            line: Some(3),
            quote: "first line\nsecond".into(),
            body: "Why?".into(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        assert_eq!(comment_body(&draft), "> first line\n> second\n\nWhy?");
    }

    #[test]
    fn a_shared_reviewer_never_reads_as_approving() {
        let mut looks_good = review("approve");
        looks_good.share_id = Some("shr_x".into());
        assert_eq!(
            reviewer_review_body("Alice Chen", &looks_good, "shr_x"),
            "**Shared reviewer: Alice Chen** · via sm, on revision abcdef0\n**Verdict: Looks good**\n\n<!-- sm-review:sub-0001 -->\n<!-- sm-share:shr_x -->"
        );
        let wake =
            render_reviewer_review_wake("Rajesh", "Alice Chen", &doc("M"), &looks_good, "u", 0, 0);
        assert!(
            wake.starts_with("[sm review] Alice Chen (shared reviewer, not Rajesh) reviewed \"M\" (PR #12 @ abcdef0): u\nVerdict: looks good · no comments\nAlice Chen is an outside reviewer"),
            "{wake}"
        );
        assert!(
            !wake.contains("approved") && !wake.contains("wrote:"),
            "{wake}"
        );
        for (verdict, label) in [
            ("changes_requested", "Needs changes"),
            ("comment", "Comments only"),
        ] {
            assert!(reviewer_review_body("A", &review(verdict), "s")
                .contains(&format!("**Verdict: {label}**")));
        }
    }

    #[test]
    fn submission_ids_are_bounded_tokens() {
        assert!(valid_submission_id("0b6f3c1e-8f1a-4c7e-9d2b-5a4e3f2c1b0a"));
        for bad in ["short", "has space here", "semi;colon;x", &"a".repeat(65)] {
            assert!(!valid_submission_id(bad), "{bad}");
        }
    }

    #[test]
    fn retries_wait_5s_30s_2min_10min_then_every_15min() {
        let policy = ReviewRetryPolicy::default();
        let waits: Vec<u64> = (1..=7).map(|n| policy.delay(n).as_secs()).collect();
        assert_eq!(waits, [5, 30, 120, 600, 900, 900, 900]);
        assert_eq!(policy.give_up_after, Duration::from_secs(3600));
    }

    #[test]
    fn github_trouble_is_retried_and_refusals_are_not() {
        for transient in [
            "gh api graphql failed: HTTP 502 Bad Gateway",
            "gh: API rate limit exceeded (HTTP 403)",
            "gh: Too Many Requests (HTTP 429)",
            "You have exceeded a secondary rate limit",
            "Something went wrong while executing your query",
            "gh api graphql failed: timed out after 30s",
            "gh api graphql failed: No such file or directory (os error 2)",
        ] {
            assert!(transient_github_error(transient), "{transient}");
        }
        for refusal in [
            "gh: Validation Failed (HTTP 422)",
            "gh api failed: gh: Not Found (HTTP 404)",
            "User can only have one pending review per pull request",
            "Line could not be resolved",
        ] {
            assert!(!transient_github_error(refusal), "{refusal}");
        }
        let conflict = ApiError::Status {
            status: StatusCode::CONFLICT,
            detail: "PR #12 is closed, so the doc is read-only".into(),
        };
        assert!(!transient(&conflict));
        assert!(transient(&ApiError::Internal(anyhow::anyhow!(
            "spawn failed"
        ))));
    }
}

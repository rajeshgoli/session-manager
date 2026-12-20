//! The owner's FYI about a shared reviewer's review (sm#2865, appendix G4):
//! one owner message when the review reaches GitHub and the doc's agent,
//! and one when sm gives up on it. Neither is a review request or a "needs
//! you" item; the review itself never reaches the reviewer again.

use super::*;
use crate::owner_docs::{OwnerDocReview, OwnerDocVerdict};
use crate::owner_messages::{CreateOwnerMessage, NewOwnerMessage};

/// The sender sm's own notices carry.
const SENDER: (&str, &str) = ("sm", "Session Manager");

fn reviewer_name(state: &AppState, review: &OwnerDocReview) -> anyhow::Result<String> {
    let share_id = review
        .share_id
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("not a shared review"))?;
    Ok(owner_doc_store(state)
        .share(share_id)?
        .map(|share| share.name)
        .unwrap_or_else(|| "A shared reviewer".to_owned()))
}

/// The Document page link, when the doc still has a publish.
fn doc_link(state: &AppState, doc_id: &str) -> anyhow::Result<Option<String>> {
    Ok(owner_doc_store(state)
        .summary(doc_id)?
        .map(|summary| format!("[Open the doc]({})", doc_reader_path(&summary))))
}

fn send(state: &AppState, title: String, body: String, key: &str) -> anyhow::Result<()> {
    let result = super::super::messages::owner_message_store(state).create_once(
        NewOwnerMessage {
            human: state.config.owner_name.clone(),
            sender_session_id: SENDER.0.into(),
            sender_session_name: SENDER.1.into(),
            title,
            body_markdown: body,
            blocking: false,
            blocked: false,
        },
        Some(key),
    )?;
    match result {
        CreateOwnerMessage::Created(message) => {
            super::super::follows::notice_new_message(state, &message);
            Ok(())
        }
        CreateOwnerMessage::UnreadCapReached => anyhow::bail!("owner unread message cap reached"),
    }
}

/// The body of the FYI for a posted reviewer review.
pub(super) fn posted_body(
    reviewer: &str,
    review: &OwnerDocReview,
    agent: Option<&str>,
    doc_link: Option<&str>,
) -> String {
    let verdict = OwnerDocVerdict::parse(&review.verdict)
        .unwrap_or(OwnerDocVerdict::Comment)
        .reviewer_label();
    let (counts, overall) =
        super::review::review_counts(review, review.line_comment_count, review.file_comment_count);
    let mut body = format!("Verdict: {verdict} · {counts}. ");
    match agent {
        Some(agent) => body.push_str(&format!("Sent to {agent}.")),
        None => body.push_str("No agent is on this doc; Assign one from the Document page."),
    }
    if let Some(overall) = overall {
        body.push_str(&format!("\n\n{reviewer} wrote:\n"));
        body.push_str(&super::review::quote_overall(overall));
    }
    let mut links = Vec::new();
    if let Some(url) = review.github_review_url.as_deref() {
        links.push(format!("[Read the review on GitHub]({url})"));
    }
    links.extend(doc_link.map(str::to_owned));
    if !links.is_empty() {
        body.push_str("\n\n");
        body.push_str(&links.join(" · "));
    }
    body
}

/// FYI once a reviewer review turned `posted`.
pub(super) fn posted(
    state: &AppState,
    doc: &OwnerDoc,
    review: &OwnerDocReview,
) -> anyhow::Result<()> {
    let reviewer = reviewer_name(state, review)?;
    let agent = review.delivered_to_session_id.as_deref().map(|id| {
        state
            .session_store
            .get_session(id)
            .ok()
            .flatten()
            .map(session_display_name)
            .unwrap_or_else(|| id.to_owned())
    });
    let link = doc_link(state, &doc.id)?;
    send(
        state,
        format!("{reviewer} reviewed \"{}\"", doc.title),
        posted_body(&reviewer, review, agent.as_deref(), link.as_deref()),
        &format!("share-review-posted:{}", review.id),
    )
}

/// The body of the FYI for a reviewer review sm gave up on.
pub(super) fn failed_body(
    reviewer: &str,
    title: &str,
    error: &str,
    doc_link: Option<&str>,
) -> String {
    let mut body = format!(
        "{reviewer}'s review of \"{title}\" could not be posted to GitHub, so the doc's agent has not seen it.\n\n\
         Error: {error}\n\n\
         Press Retry on {reviewer}'s row in the doc's Share panel to send it again. {reviewer} still sees it as sent."
    );
    if let Some(link) = doc_link {
        body.push_str("\n\n");
        body.push_str(link);
    }
    body
}

/// FYI when the worker gave up on a reviewer review. One per queueing, so
/// a retry that fails again says so again.
pub(super) fn failed(
    state: &AppState,
    review: &OwnerDocReview,
    error: &str,
    queued_ms: i64,
) -> anyhow::Result<()> {
    let Some(doc) = owner_doc_store(state).get(&review.doc_id)? else {
        return Ok(());
    };
    let reviewer = reviewer_name(state, review)?;
    let link = doc_link(state, &doc.id)?;
    send(
        state,
        format!("{reviewer}'s review of \"{}\" failed", doc.title),
        failed_body(&reviewer, &doc.title, error, link.as_deref()),
        &format!("share-review-failed:{}:{queued_ms}", review.id),
    )
}

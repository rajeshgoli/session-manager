//! Owner API for doc shares (sm#2865, appendix D): list, share or re-share,
//! revoke, and Retry on a reviewer review that failed (appendix G4).
//!
//! Owner origin only: the owner's verified Cloudflare browser login, or the
//! owner's enrolled phone with its device token — the rule the phone-device
//! settings routes follow. Loopback requests, agent sessions and doc page
//! tokens are refused with 403, so no agent can share a doc. Every route
//! answers 404 while sharing is off (`cloudflare_access.share.enabled`).

use super::*;
use crate::doc_shares::{self, ShareError};
use crate::owner_docs::{OwnerDocShare, ShareRecipient};

fn forbidden(detail: &str) -> ApiError {
    ApiError::Status {
        status: StatusCode::FORBIDDEN,
        detail: detail.to_owned(),
    }
}

/// The owner's email when the request comes from the owner's browser or
/// enrolled phone; 403 (or the auth error) otherwise.
pub(super) fn share_owner_actor(
    state: &AppState,
    headers: &HeaderMap,
    peer_addr: SocketAddr,
    method: &str,
    path: &str,
) -> Result<String, ApiError> {
    if crate::local_identity::current().is_some()
        || is_local_bypass_request(headers, Some(peer_addr), &state.config)
    {
        return Err(forbidden(
            "Shares are managed only from the owner's browser or phone",
        ));
    }
    if header_text(headers, DOC_TOKEN_HEADER).is_some()
        || request_bearer_token(headers).is_some_and(|token| token.starts_with("smdt_"))
    {
        return Err(forbidden("A doc page token cannot manage shares"));
    }
    if [handoff::SESSION_HEADER, "x-sm-session-id"]
        .into_iter()
        .any(|name| header_text(headers, name).is_some())
    {
        return Err(forbidden("Agents cannot manage shares"));
    }
    if let Some(email) = owner_web_guard(state, headers, Some(peer_addr), method)? {
        return Ok(email);
    }
    let context = ensure_mobile_cloudflare_access_from_parts(state, headers, Some(peer_addr))?;
    ensure_public_edge_assertion_from_parts(state, headers, Some(peer_addr), method, path)?;
    let email = request_actor_email_from_parts(&state.config, headers, Some(peer_addr))
        .ok_or_else(|| ApiError::Status {
            status: StatusCode::UNAUTHORIZED,
            detail: "Authentication required".to_owned(),
        })?;
    ensure_mobile_cloudflare_access_context_matches_actor(state, context.as_ref(), &email)?;
    let (_, owner) = mobile_device_manager(&state.config, &email)?;
    if !owner || email == LOCAL_BYPASS_ACTOR {
        return Err(forbidden("Only the owner can manage shares"));
    }
    Ok(email)
}

/// Sharing is on and core writes are enabled; 404 otherwise.
fn ensure_sharing(state: &AppState) -> Result<(), ApiError> {
    if !doc_shares::sharing_enabled(&state.config) {
        return Err(ApiError::NotFound("Sharing is not set up"));
    }
    ensure_core_writes_enabled(state)
}

/// `https://<share host>/s/<share id>/<doc path>`: the doc path sits under
/// the share so its relative links resolve as in the owner reader.
pub(crate) fn share_link(config: &AppConfig, share: &OwnerDocShare, doc: &OwnerDoc) -> String {
    let host = config
        .cloudflare_access
        .share
        .hostname
        .as_deref()
        .map(str::trim)
        .unwrap_or_default();
    let path = doc
        .path
        .split('/')
        .map(crate::owner_docs::percent_encode_path_segment)
        .collect::<Vec<_>>()
        .join("/");
    format!("https://{host}/s/{}/{path}", share.id)
}

/// D1's body: the doc's active and expired shares, newest first.
fn shares_body(state: &AppState, doc: &OwnerDoc) -> Result<Value, ApiError> {
    let store = owner_doc_store(state);
    let shares = store.doc_shares(&doc.id)?;
    let ids: Vec<String> = shares.iter().map(|share| share.id.clone()).collect();
    let mut last_reviews = store.share_last_reviews(&ids)?;
    let now = OffsetDateTime::now_utc();
    let retracted = doc.retracted_at.is_some();
    let entries: Vec<Value> = shares
        .iter()
        .map(|share| {
            json!({
                "id": share.id,
                "name": share.name,
                "email": share.email,
                "commit_sha": share.commit_sha,
                "shared_at": share.shared_at,
                "expires_at": share.expires_at,
                "active": !retracted && share.is_live_at(now),
                "revoked_at": share.revoked_at,
                "link": share_link(&state.config, share, doc),
                "last_review": last_reviews.remove(&share.id),
            })
        })
        .collect();
    Ok(json!({"enabled": true, "shares": entries}))
}

/// `GET /docs/{id}/shares` (D1).
pub(super) async fn list(
    state: Arc<AppState>,
    doc_id: String,
    request: Request,
) -> Result<Response, ApiError> {
    let path = request.uri().path().to_owned();
    share_owner_actor(
        &state,
        request.headers(),
        request_peer_addr(&request).unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 0))),
        "GET",
        &path,
    )?;
    ensure_sharing(&state)?;
    let doc = find_doc(&state, &doc_id)?;
    Ok(Json(shares_body(&state, &doc)?).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShareRequest {
    commit_sha: String,
    #[serde(default)]
    note: Option<String>,
    recipients: Vec<ShareRecipientBody>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShareRecipientBody {
    name: String,
    email: String,
}

fn unprocessable(detail: String) -> ApiError {
    ApiError::Status {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        detail,
    }
}

/// `POST /docs/{id}/shares` (D2) and `POST /docs/{id}/shares/{share}/revoke`
/// (D3).
pub(super) async fn post(
    state: Arc<AppState>,
    doc_id: String,
    rest: &str,
    peer_addr: SocketAddr,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let path = format!("/docs/{doc_id}/{rest}");
    share_owner_actor(&state, &headers, peer_addr, "POST", &path)?;
    ensure_sharing(&state)?;
    let doc = find_doc(&state, &doc_id)?;
    if rest == "shares" {
        let request: ShareRequest =
            serde_json::from_slice(if body.is_empty() { b"{}" } else { &body })
                .map_err(|error| unprocessable(format!("invalid share request: {error}")))?;
        let recipients: Vec<ShareRecipient> = request
            .recipients
            .into_iter()
            .map(|recipient| ShareRecipient {
                name: recipient.name,
                email: recipient.email,
            })
            .collect();
        let work_state = state.clone();
        let work_doc = doc.id.clone();
        let result = tokio::task::spawn_blocking(move || {
            doc_shares::share_doc(
                &work_state.config,
                &owner_doc_store(&work_state),
                work_state.doc_share_sync.api(),
                &work_doc,
                request.commit_sha.trim(),
                request.note.as_deref(),
                &recipients,
                OffsetDateTime::now_utc(),
            )
        })
        .await
        .map_err(|error| anyhow::anyhow!("share task failed: {error}"))?;
        match result {
            Ok(_) => {}
            Err(ShareError::Rejected(detail)) => return Err(unprocessable(detail)),
            Err(ShareError::Cloudflare(detail)) => {
                return Err(ApiError::Status {
                    status: StatusCode::BAD_GATEWAY,
                    detail,
                })
            }
            Err(ShareError::Other(error)) => return Err(error.into()),
        }
        state.doc_share_sync.kick();
        return Ok(Json(shares_body(&state, &doc)?).into_response());
    }
    // `shares/{share}/reviews/{submission}/retry`: Retry on a reviewer
    // review that failed (appendix G4).
    if let Some((share_id, submission_id)) = rest
        .strip_prefix("shares/")
        .and_then(|rest| rest.strip_suffix("/retry"))
        .and_then(|rest| rest.split_once("/reviews/"))
        .filter(|(share_id, submission_id)| {
            crate::owner_docs::is_share_id(share_id)
                && !submission_id.is_empty()
                && !submission_id.contains('/')
        })
    {
        let (status, body) =
            super::review::retry_share_review(&state, &doc, share_id, submission_id).await?;
        return Ok((status, Json(body)).into_response());
    }
    let share_id = rest
        .strip_prefix("shares/")
        .and_then(|rest| rest.strip_suffix("/revoke"))
        .filter(|id| crate::owner_docs::is_share_id(id))
        .ok_or(ApiError::NotFound("Not found"))?
        .to_owned();
    let work_state = state.clone();
    let work_doc = doc.id.clone();
    let pending = tokio::task::spawn_blocking(move || -> Result<bool, ApiError> {
        let store = owner_doc_store(&work_state);
        let revoked = store
            .revoke_share(&work_doc, &share_id, OffsetDateTime::now_utc())?
            .ok_or(ApiError::NotFound("Share not found"))?;
        if !revoked {
            return Ok(work_state.doc_share_sync.cloudflare_pending());
        }
        Ok(work_state
            .doc_share_sync
            .after_revoke(&work_state.config, &store))
    })
    .await
    .map_err(|error| anyhow::anyhow!("revoke task failed: {error}"))??;
    let mut body = shares_body(&state, &doc)?;
    body["cloudflare_pending"] = json!(pending);
    Ok(Json(body).into_response())
}

/// The loop that keeps the Cloudflare share policy in step: started when
/// sharing is on and the runtime is on, so a scratch server on a copy of
/// live state never touches Cloudflare.
pub(in crate::http) fn spawn_doc_share_sync(state: Arc<AppState>) {
    if !doc_shares::sharing_enabled(&state.config) || !state.config.rust_core.runtime_enabled {
        return;
    }
    let sync = state.doc_share_sync.clone();
    let config = Arc::new(state.config.clone());
    let store = owner_doc_store(&state);
    let shutdown = state.shutdown();
    tokio::spawn(sync.run(config, store, move || shutdown.is_stopped()));
}

#[cfg(test)]
mod tests;

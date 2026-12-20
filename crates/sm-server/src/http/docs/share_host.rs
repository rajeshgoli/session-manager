//! The share host (sm#2865, appendices E and F): an outside reviewer reads
//! the one doc shared with them, at the shared revision, with the files
//! that doc references, and keeps their own drafts. Nothing else answers.
//!
//! The access middleware hands every request whose Host is the share host
//! to [`serve_share_host`] before any other handler can see it. Here a
//! request reaches only the routes in [`classify`]; anything else is an
//! empty 404. Each `/s/{share_id}/…` request then needs a verified
//! `sm-share` assertion whose email is the share's (the reviewer) or the
//! owner's (a read-only preview), on an active share.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Mutex, OnceLock};

use axum::http::Method;

use super::*;
use crate::doc_shares;
use crate::owner_docs::{doc_kind, DocKind, OwnerDocDraft, OwnerDocShare};

mod deps;
#[cfg(test)]
mod tests;

/// A reviewer's drafts on one share, across revisions.
const MAX_SHARE_DRAFTS: usize = 200;
/// Characters in one reviewer draft.
const MAX_SHARE_DRAFT_BODY: usize = 10_000;
/// The largest request body the share host reads.
const MAX_SHARE_BODY_BYTES: usize = 256 * 1024;

const NOT_SHARED_PAGE: &str =
    "This document is no longer shared with you, or you signed in with a different email";

/// The reviewer page's script: the owner reader's client started in share
/// mode with the page's config, then the reviewer's own page parts.
const REVIEWER_JS: &str = concat!(
    include_str!("../doc_client.js"),
    "(JSON.parse(document.getElementById('sm-share-config').textContent));\n",
    include_str!("../doc_share_client.js")
);
const REVIEWER_CSS: &str = concat!(
    include_str!("../doc_client.css"),
    "\n",
    include_str!("../doc_share_client.css")
);

/// `/~share-assets/{file}`: a fixed list, nothing else.
fn share_asset(name: &str) -> Option<(&'static str, &'static str)> {
    match name {
        "reviewer.js" => Some(("text/javascript; charset=utf-8", REVIEWER_JS)),
        "reviewer.css" => Some(("text/css; charset=utf-8", REVIEWER_CSS)),
        _ => None,
    }
}

/// Whether the request names the configured share host. Every such request
/// goes to [`serve_share_host`], whether or not sharing is on.
pub(crate) fn is_share_host(config: &AppConfig, headers: &HeaderMap) -> bool {
    let Some(configured) = config
        .cloudflare_access
        .share
        .hostname
        .as_deref()
        .map(|host| host.trim().to_ascii_lowercase())
        .filter(|host| !host.is_empty())
    else {
        return false;
    };
    request_hostname(headers).is_some_and(|host| host == configured)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Route {
    Asset(&'static str, &'static str),
    Share { share_id: String, target: Target },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    /// The doc (when the path is the doc's) or a file it references.
    Path(String),
    Head,
    Drafts,
    Draft(String),
    Review,
}

impl Target {
    fn is_api(&self) -> bool {
        !matches!(self, Target::Path(_))
    }
}

/// E1's allowlist. `None` is a 404 with an empty body.
fn classify(method: &Method, path: &str) -> Option<Route> {
    if let Some(name) = path.strip_prefix("/~share-assets/") {
        let (content_type, body) = share_asset(name)?;
        return (method == Method::GET).then_some(Route::Asset(content_type, body));
    }
    let (share_id, rest) = path.strip_prefix("/s/")?.split_once('/')?;
    if share_id.is_empty() || rest.is_empty() {
        return None;
    }
    let target = if let Some(api) = rest.strip_prefix("~api/") {
        match (method, api) {
            (&Method::GET, "head") => Target::Head,
            (&Method::GET | &Method::POST, "drafts") => Target::Drafts,
            (&Method::PUT | &Method::DELETE, _) if api.starts_with("drafts/") => {
                let id = &api["drafts/".len()..];
                if id.is_empty() || id.contains('/') {
                    return None;
                }
                Target::Draft(id.to_owned())
            }
            (&Method::POST, "review") => Target::Review,
            _ => return None,
        }
    } else if method == Method::GET {
        Target::Path(request_repo_path(rest)?)
    } else {
        return None;
    };
    Some(Route::Share {
        share_id: share_id.to_owned(),
        target,
    })
}

/// The repo path a request names under `/s/{share_id}/`, each segment
/// percent-decoded. Empty, `.` and `..` segments name nothing.
fn request_repo_path(rest: &str) -> Option<String> {
    let path = rest
        .split('/')
        .map(percent_decode_path_segment)
        .collect::<Option<Vec<_>>>()?;
    if path.iter().any(|segment| segment.contains('/')) {
        return None;
    }
    let path = path.join("/");
    validate_repo_path(&path).ok()?;
    Some(path)
}

fn empty_not_found() -> Response {
    (StatusCode::NOT_FOUND, Body::empty()).into_response()
}

/// Every share-host request, from the access middleware.
pub(crate) async fn serve_share_host(state: Arc<AppState>, request: Request) -> Response {
    let mut response = route_share_host(state, request).await;
    let headers = response.headers_mut();
    headers.insert(
        axum::http::header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        axum::http::header::X_FRAME_OPTIONS,
        HeaderValue::from_static("DENY"),
    );
    if !headers.contains_key(CACHE_CONTROL) {
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    }
    response
}

async fn route_share_host(state: Arc<AppState>, request: Request) -> Response {
    if !doc_shares::sharing_enabled(&state.config) {
        return empty_not_found();
    }
    let Some(route) = classify(request.method(), request.uri().path()) else {
        return empty_not_found();
    };
    let Some(assertion) = header_text(request.headers(), "cf-access-jwt-assertion") else {
        return cloudflare_access_required_application(Some(CloudflareAccessApplication::Share))
            .into_response();
    };
    let context = match classify_cloudflare_access_assertion_cached(
        &state,
        CloudflareAccessApplication::Share,
        &assertion,
    ) {
        Ok(context) => context,
        Err(error) => return cloudflare_access_error(error).into_response(),
    };
    let email = context
        .email
        .unwrap_or(context.identity)
        .trim()
        .to_lowercase();
    match route {
        Route::Asset(content_type, body) => (
            StatusCode::OK,
            [
                (CONTENT_TYPE, content_type),
                (CACHE_CONTROL, "private, no-cache"),
                (X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            body,
        )
            .into_response(),
        Route::Share { share_id, target } => {
            let api = target.is_api();
            match serve_share(&state, &share_id, target, &email, request).await {
                Ok(response) => response,
                Err(ShareFailure::NotShared) if api => {
                    (StatusCode::FORBIDDEN, Json(json!({"detail": "not shared"}))).into_response()
                }
                Err(ShareFailure::NotShared) => not_shared_page(),
                Err(ShareFailure::NotFound) => empty_not_found(),
                Err(ShareFailure::Api(error)) => error.into_response(),
            }
        }
    }
}

enum ShareFailure {
    /// E2's one answer for every failed check.
    NotShared,
    /// Not on the allowlist after all, such as a file the doc does not
    /// reference.
    NotFound,
    Api(ApiError),
}

impl From<ApiError> for ShareFailure {
    fn from(error: ApiError) -> Self {
        ShareFailure::Api(error)
    }
}

impl From<anyhow::Error> for ShareFailure {
    fn from(error: anyhow::Error) -> Self {
        ShareFailure::Api(error.into())
    }
}

impl From<serde_json::Error> for ShareFailure {
    fn from(error: serde_json::Error) -> Self {
        ShareFailure::Api(error.into())
    }
}

/// The same 403 page for every cause: no doc title, no owner name.
fn not_shared_page() -> Response {
    let body = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>Not shared</title><style>body{{margin:0 auto;max-width:34rem;padding:4rem 1.25rem;\
         font:17px/1.55 -apple-system,BlinkMacSystemFont,\"Segoe UI\",sans-serif;color:#20201e}}</style>\
         </head><body><p>{NOT_SHARED_PAGE}.</p></body></html>"
    );
    (
        StatusCode::FORBIDDEN,
        [(CONTENT_TYPE, "text/html; charset=utf-8")],
        body,
    )
        .into_response()
}

/// Who is reading: the share's own email, or the owner previewing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Viewer {
    Reviewer,
    Preview,
}

/// E2: the share exists and is active, its doc is not retracted, and the
/// signed-in email is the share's, or the owner's for a preview (E5).
fn check_share(
    state: &AppState,
    share_id: &str,
    email: &str,
) -> Result<(OwnerDocShare, OwnerDoc, Viewer), ShareFailure> {
    if !crate::owner_docs::is_share_id(share_id) {
        return Err(ShareFailure::NotShared);
    }
    let store = owner_doc_store(state);
    let share = store.share(share_id)?.ok_or(ShareFailure::NotShared)?;
    let doc = store.get(&share.doc_id)?.ok_or(ShareFailure::NotShared)?;
    if doc.retracted_at.is_some() || !share.is_live_at(OffsetDateTime::now_utc()) {
        return Err(ShareFailure::NotShared);
    }
    let viewer = if email == share.email {
        Viewer::Reviewer
    } else if doc_shares::owner_email(&state.config).as_deref() == Some(email) {
        Viewer::Preview
    } else {
        return Err(ShareFailure::NotShared);
    };
    Ok((share, doc, viewer))
}

async fn serve_share(
    state: &Arc<AppState>,
    share_id: &str,
    target: Target,
    email: &str,
    request: Request,
) -> Result<Response, ShareFailure> {
    let (share, doc, viewer) = check_share(state, share_id, email)?;
    match target {
        Target::Path(path) if path == doc.path => {
            let response = reviewer_page(state, &share, &doc, viewer).await?;
            record_activity(state, &share, email);
            Ok(response)
        }
        Target::Path(path) => {
            let listed = dependency_list(state, &doc, &share.commit_sha).await?;
            if !listed.contains(&path) {
                return Err(ShareFailure::NotFound);
            }
            let content_type = doc_file_content_type(&path).ok_or(ShareFailure::NotFound)?;
            let bytes = load_repo_file_async(state, &doc.repo, &path, &share.commit_sha).await?;
            Ok(file_bytes_response(request.headers(), content_type, bytes))
        }
        Target::Head => Ok(no_store_json(head_json(state, &share, &doc, viewer)?)),
        _ if viewer == Viewer::Preview => Err(ApiError::Status {
            status: StatusCode::FORBIDDEN,
            detail: "A preview is read-only".to_owned(),
        }
        .into()),
        Target::Review => {
            ensure_core_writes_enabled(state)?;
            let body = read_body(request).await?;
            let (status, value) =
                super::review::submit_share_review(state, &share, parse_json_body(&body)?).await?;
            record_activity(state, &share, email);
            Ok((status, no_store_json(value)).into_response())
        }
        Target::Drafts if request.method() == Method::GET => Ok(no_store_json(
            json!({"drafts": owner_doc_store(state).share_drafts(&share.id)?}),
        )),
        Target::Drafts => {
            ensure_core_writes_enabled(state)?;
            let body = read_body(request).await?;
            let draft = create_share_draft(state, &share, parse_json_body(&body)?).await?;
            record_activity(state, &share, email);
            Ok(no_store_json(serde_json::to_value(draft)?))
        }
        Target::Draft(draft_id) => {
            ensure_core_writes_enabled(state)?;
            let deleting = request.method() == Method::DELETE;
            let body = read_body(request).await?;
            let result = if deleting {
                delete_share_draft(state, &share, &draft_id).await?
            } else {
                serde_json::to_value(
                    update_share_draft(state, &share, &draft_id, parse_json_body(&body)?).await?,
                )?
            };
            record_activity(state, &share, email);
            Ok(no_store_json(result))
        }
    }
}

fn no_store_json(value: Value) -> Response {
    ([(CACHE_CONTROL, "private, no-store")], Json(value)).into_response()
}

async fn read_body(request: Request) -> Result<Bytes, ApiError> {
    axum::body::to_bytes(request.into_body(), MAX_SHARE_BODY_BYTES)
        .await
        .map_err(|_| bad_request("The request body is too large"))
}

/// The reviewer's visit, draft write or review send pushes the share's end
/// date (at most once an hour; the store ignores the owner's preview), and
/// the expiry timer re-reads it.
fn record_activity(state: &AppState, share: &OwnerDocShare, email: &str) {
    match owner_doc_store(state).record_reviewer_activity(
        &share.id,
        email,
        OffsetDateTime::now_utc(),
    ) {
        Ok(true) => state.doc_share_sync.kick(),
        Ok(false) => {}
        Err(error) => eprintln!("Share activity record failed for {}: {error:#}", share.id),
    }
}

/// F2: what the reviewer page shows. The owner's preview omits the
/// reviewer's unsent drafts.
fn head_json(
    state: &AppState,
    share: &OwnerDocShare,
    doc: &OwnerDoc,
    viewer: Viewer,
) -> Result<Value, ApiError> {
    let store = owner_doc_store(state);
    let drafts = match viewer {
        Viewer::Reviewer => store.share_drafts(&share.id)?,
        Viewer::Preview => Vec::new(),
    };
    // Each sent review's passage comments, as snapshotted when it was sent.
    let sent = store
        .share_reviews(&share.id)?
        .into_iter()
        .map(|review| {
            Ok(json!({
                "submitted_at": review.submitted_at,
                "verdict": review.verdict,
                "body": review.body,
                "status": review.status,
                "comments": store.sent_comments(&review.id)?,
            }))
        })
        .collect::<Result<Vec<Value>, ApiError>>()?;
    Ok(json!({
        "title": doc.title,
        "owner_name": state.config.owner_name,
        "reviewer_name": share.name,
        "shared_at": share.shared_at,
        "note": share.note,
        "commit_sha": share.commit_sha,
        "drafts": drafts,
        "sent": sent,
        "preview": viewer == Viewer::Preview,
    }))
}

/// F1: the doc at the shared revision, rendered as the owner reader renders
/// it, with the reviewer client. The page carries no doc token and sets no
/// file cookie (E6).
async fn reviewer_page(
    state: &Arc<AppState>,
    share: &OwnerDocShare,
    doc: &OwnerDoc,
    viewer: Viewer,
) -> Result<Response, ApiError> {
    let bytes = load_doc_bytes_async(state, doc, &share.commit_sha).await?;
    let mut config = head_json(state, share, doc, viewer)?;
    config["mode"] = json!("share");
    config["shareId"] = json!(share.id);
    config["apiBase"] = json!(format!("/s/{}/~api", share.id));
    config["sha"] = json!(share.commit_sha);
    config["canComment"] = json!(viewer == Viewer::Reviewer);
    config["rounds"] = json!(owner_doc_store(state).share_round_commits(&share.id)?.len());
    let build = web::build_id();
    let injection = format!(
        "<script type=\"application/json\" id=\"sm-share-config\">{}</script>\
         <link rel=\"stylesheet\" href=\"/~share-assets/reviewer.css?v={build}\">\
         <script defer src=\"/~share-assets/reviewer.js?v={build}\"></script>",
        crate::owner_doc_render::inline_json(&config)
    );
    Ok((
        StatusCode::OK,
        [
            (CONTENT_TYPE, "text/html; charset=utf-8"),
            (CACHE_CONTROL, "private, no-store"),
        ],
        Body::from(render_doc_page(&doc.path, &doc.title, &bytes, &injection)),
    )
        .into_response())
}

type DependencyCache = HashMap<(String, String), BTreeSet<String>>;

/// E4: the repo paths the doc at `commit_sha` references, cached per
/// `(doc, commit)` since a commit never changes. A list built while a
/// stylesheet could not be read is not cached.
async fn dependency_list(
    state: &Arc<AppState>,
    doc: &OwnerDoc,
    commit_sha: &str,
) -> Result<BTreeSet<String>, ApiError> {
    static CACHE: OnceLock<Mutex<DependencyCache>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let key = (doc.id.clone(), commit_sha.to_owned());
    if let Some(list) = cache.lock().unwrap().get(&key) {
        return Ok(list.clone());
    }
    let bytes = load_doc_bytes_async(state, doc, commit_sha).await?;
    let html = match doc_kind(&doc.path) {
        DocKind::Html => bytes,
        DocKind::Markdown => {
            crate::owner_doc_render::render_markdown_with_lines(&String::from_utf8_lossy(&bytes))
                .into_bytes()
        }
        DocKind::Text => Vec::new(),
    };
    let mut list: BTreeSet<String> = deps::html_references(&html)
        .iter()
        .filter_map(|reference| deps::resolve_reference(&doc.path, reference))
        .collect();
    let mut complete = true;
    let stylesheets: Vec<String> = list
        .iter()
        .filter(|path| deps::is_stylesheet(path))
        .cloned()
        .collect();
    for stylesheet in stylesheets {
        match load_repo_file_async(state, &doc.repo, &stylesheet, commit_sha).await {
            Ok(css) => list.extend(
                deps::stylesheet_references(&String::from_utf8_lossy(&css))
                    .iter()
                    .filter_map(|reference| deps::resolve_reference(&stylesheet, reference)),
            ),
            Err(_) => complete = false,
        }
    }
    if complete {
        let mut cache = cache.lock().unwrap();
        if cache.len() >= 512 {
            cache.clear();
        }
        cache.insert(key, list.clone());
    }
    Ok(list)
}

#[derive(Debug, Deserialize)]
struct CreateShareDraft {
    sha: String,
    #[serde(default)]
    line: Option<i64>,
    #[serde(default)]
    quote: String,
    body: String,
}

#[derive(Debug, Deserialize)]
struct UpdateShareDraft {
    body: String,
}

fn conflict(detail: &str) -> ApiError {
    ApiError::Status {
        status: StatusCode::CONFLICT,
        detail: detail.to_owned(),
    }
}

fn share_draft_body(body: &str) -> Result<String, ApiError> {
    let body = body.trim();
    if body.is_empty() {
        return Err(bad_request("A comment needs some text"));
    }
    if body.chars().count() > MAX_SHARE_DRAFT_BODY {
        return Err(bad_request(format!(
            "Comments are limited to {MAX_SHARE_DRAFT_BODY} characters"
        )));
    }
    Ok(body.to_owned())
}

/// A revision's drafts are frozen while the share's review of it is still
/// being sent, as the owner's are.
fn ensure_share_drafts_unfrozen(
    state: &AppState,
    share: &OwnerDocShare,
    sha: &str,
) -> Result<(), ApiError> {
    if owner_doc_store(state)
        .unfinished_share_review(&share.id, sha)?
        .is_some()
    {
        return Err(conflict(
            "Your review of this revision is still being sent; its comments can't change now",
        ));
    }
    Ok(())
}

/// F3: a new draft, on the revision the share shows now.
async fn create_share_draft(
    state: &AppState,
    share: &OwnerDocShare,
    payload: CreateShareDraft,
) -> Result<OwnerDocDraft, ApiError> {
    let sha = payload.sha.trim().to_ascii_lowercase();
    if !is_full_commit_sha(&sha) {
        return Err(bad_request("sha must be a full 40-character commit SHA"));
    }
    if sha != share.commit_sha {
        return Err(conflict(
            "A newer revision was shared with you; reload the page to comment on it",
        ));
    }
    if payload.line.is_some_and(|line| line < 1) {
        return Err(bad_request("line must be positive"));
    }
    let quote = payload.quote.trim();
    if quote.chars().count() > MAX_DRAFT_QUOTE {
        return Err(bad_request(format!(
            "Quotes are limited to {MAX_DRAFT_QUOTE} characters"
        )));
    }
    let body = share_draft_body(&payload.body)?;
    let _guard = state.owner_doc_review_lock.lock().await;
    ensure_share_drafts_unfrozen(state, share, &sha)?;
    let store = owner_doc_store(state);
    if store.share_drafts(&share.id)?.len() >= MAX_SHARE_DRAFTS {
        return Err(bad_request(format!(
            "You can keep at most {MAX_SHARE_DRAFTS} unsent comments"
        )));
    }
    Ok(store.create_share_draft(&share.doc_id, &share.id, &sha, payload.line, quote, &body)?)
}

/// F3: a new text for a draft on the revision shown now. Drafts left from
/// an earlier revision can only be deleted.
async fn update_share_draft(
    state: &AppState,
    share: &OwnerDocShare,
    draft_id: &str,
    payload: UpdateShareDraft,
) -> Result<OwnerDocDraft, ApiError> {
    let body = share_draft_body(&payload.body)?;
    let _guard = state.owner_doc_review_lock.lock().await;
    let store = owner_doc_store(state);
    let existing = store
        .share_draft(&share.id, draft_id)?
        .ok_or(ApiError::NotFound("Draft not found"))?;
    if existing.commit_sha != share.commit_sha {
        return Err(conflict(
            "This comment is on an earlier revision; it can only be deleted",
        ));
    }
    ensure_share_drafts_unfrozen(state, share, &existing.commit_sha)?;
    store
        .update_share_draft(&share.id, draft_id, &body)?
        .ok_or(ApiError::NotFound("Draft not found"))
}

async fn delete_share_draft(
    state: &AppState,
    share: &OwnerDocShare,
    draft_id: &str,
) -> Result<Value, ApiError> {
    let _guard = state.owner_doc_review_lock.lock().await;
    let store = owner_doc_store(state);
    let existing = store
        .share_draft(&share.id, draft_id)?
        .ok_or(ApiError::NotFound("Draft not found"))?;
    ensure_share_drafts_unfrozen(state, share, &existing.commit_sha)?;
    if !store.delete_share_draft(&share.id, draft_id)? {
        return Err(ApiError::NotFound("Draft not found"));
    }
    Ok(json!({ "deleted": true, "id": draft_id }))
}

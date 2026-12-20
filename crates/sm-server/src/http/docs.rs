//! Owner docs HTTP surface (sm#1447 / #1449): publish, list, read.

use super::*;
use crate::owner_docs::{
    default_doc_title, doc_dir_reader_prefix, doc_name, doc_readable_path, git_blob_sha,
    is_doc_version, is_full_commit_sha, is_owner_doc_id, render_doc_page, validate_repo_path,
    validate_repo_slug, DocCache, OwnerDoc, OwnerDocPublish, OwnerDocState, OwnerDocStore,
    OwnerDocSummary, PublishOwnerDoc, ReadableDocError, DOC_CACHE_MAX_IDLE,
};
use axum::http::header::{ETAG, SET_COOKIE, X_CONTENT_TYPE_OPTIONS};
use axum::http::HeaderValue;

pub(super) async fn get_handoff_doc(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    ensure_owner_page_read_allowed(&state, &request)?;
    if crate::local_identity::current().is_some()
        || ["x-sm-session", "x-sm-session-id"]
            .iter()
            .any(|h| request.headers().contains_key(*h))
    {
        return Err(ApiError::Status {
            status: StatusCode::FORBIDDEN,
            detail: "handoff pages are owner-only".into(),
        });
    }
    let browser = request_cloudflare_access_application(&state, &request)
        == Some(CloudflareAccessApplication::Browser);
    let task_state = state.clone();
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<Vec<u8>>> {
        let Some(record) = task_state.session_store.get_session(&session_id)? else {
            return Ok(None);
        };
        let view = task_state.session_store.handoff_note_page(&session_id)?;
        let notes = view["notes"].as_array().cloned().unwrap_or_default();
        let Some(note) = notes.iter().find(|n| n["session"]["id"] == record.id) else {
            return Ok(None);
        };
        let esc = crate::owner_docs::escape_html;
        let name = note["session"]["name"].as_str().unwrap_or(&record.id);
        let next = note["successor"]["name"].as_str().unwrap_or("no successor");
        let at = note["created_at"].as_str().unwrap_or("time unknown");
        let context = record
            .context_used_percentage
            .map(|p| format!(" · {p:.0}% context"))
            .unwrap_or_default();
        let mut header = format!(
            "<p class=\"sm-meta\">{} → {} · {}{} · note {} of {} in this line</p>",
            esc(name),
            esc(next),
            esc(&at.replace('T', " ").chars().take(16).collect::<String>()),
            context,
            note["sequence"],
            view["line_note_count"]
        );
        for other in &notes {
            if other["session"]["id"] == record.id {
                continue;
            }
            let id = other["session"]["id"].as_str().unwrap_or_default();
            header.push_str(&format!(
                "<a href=\"/docs/~handoff/{}\">{}</a> · ",
                esc(id),
                esc(other["session"]["name"].as_str().unwrap_or(id))
            ));
        }
        let fallback = note["url"]
            .as_str()
            .map(|u| format!("[Open handoff note]({u})"))
            .unwrap_or_else(|| "Handoff note (file no longer exists)".into());
        let text = note["text"].as_str().unwrap_or(&fallback);
        let body = crate::owner_doc_render::render_markdown_sanitized(text);
        Ok(Some(
            crate::owner_docs::doc_shell(
                "Handoff note",
                &format!(
                    "{header}<article>{body}</article>{}",
                    web::reader_injection(browser)
                ),
            )
            .into_bytes(),
        ))
    })
    .await
    .map_err(|e| anyhow::anyhow!("handoff page task failed: {e}"))??;
    let bytes = result.ok_or_else(|| ApiError::Status {
        status: StatusCode::NOT_FOUND,
        detail: "Handoff note not found".into(),
    })?;
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (axum::http::header::CACHE_CONTROL, "no-store"),
        ],
        bytes,
    )
        .into_response())
}

mod reopen;
mod review;
mod review_replies;
mod share_fyi;
mod share_host;
mod shares;
pub(super) use review::review_wake_recipient;
#[cfg(test)]
pub(super) use review::review_wake_target;
pub(super) use review::spawn_owner_doc_review_worker;
pub use review::ReviewRetryPolicy;
pub(super) use review_replies::forward_review_replies;
pub(super) use share_host::{is_share_host, serve_share_host};
pub(super) use shares::spawn_doc_share_sync;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocFetchError {
    /// The file does not exist at that commit (contents API 404).
    NotFound(String),
    Other(String),
}

impl DocFetchError {
    fn from_gh(detail: String) -> Self {
        if detail.contains("HTTP 404") || detail.contains("Not Found") {
            Self::NotFound(detail)
        } else {
            Self::Other(detail)
        }
    }
}

/// Where doc bytes come from. The live server uses `gh`; tests substitute a
/// fixture the same way `GitHubReviewPoster` is substituted.
pub trait OwnerDocSource: Send + Sync {
    fn doc_pr_info(&self, _repo: &str, _pr: i64) -> Result<Value, String> {
        Err("PR history unavailable".into())
    }
    fn doc_branch_state(&self, _repo: &str, _branch: &str) -> Result<Value, String> {
        Err("branch history unavailable".into())
    }
    /// `{default_branch, prs}`: the open PRs whose diff includes `path`.
    fn doc_open_prs(&self, _repo: &str, _path: &str) -> Result<Value, String> {
        Err("open PR lookup unavailable".into())
    }
    #[allow(clippy::too_many_arguments)] // Explicit GitHub destination and owner attribution.
    fn ensure_doc_review_pr(
        &self,
        _repo: &str,
        _path: &str,
        _title: &str,
        _base: &str,
        _tip: &str,
        _branch: &str,
        _owner: &str,
    ) -> Result<(i64, String), String> {
        Err("PR creation unavailable".into())
    }
    fn reopen_doc_pr(&self, _repo: &str, _pr: i64) -> Result<(), String> {
        Err("PR reopening unavailable".into())
    }

    /// Raw file bytes at a commit.
    fn fetch_doc(&self, repo: &str, path: &str, commit_sha: &str)
        -> Result<Vec<u8>, DocFetchError>;

    /// File bytes plus the contents API's blob `sha`, used once at publish to
    /// check the locally computed blob SHA.
    fn fetch_doc_with_blob_sha(
        &self,
        repo: &str,
        path: &str,
        commit_sha: &str,
    ) -> Result<(Vec<u8>, String), DocFetchError>;

    /// The PR's node id, state and head.
    fn pull_request(&self, _repo: &str, _pr_number: i64) -> Result<DocPullRequest, String> {
        Err("this doc source cannot read pull requests".to_owned())
    }

    /// Whether the PR's diff includes `path`. GitHub takes review comments,
    /// line or file, only on files the PR changes. A source that cannot tell
    /// answers yes and leaves GitHub to refuse.
    fn pr_changes_path(&self, _repo: &str, _pr_number: i64, _path: &str) -> Result<bool, String> {
        Ok(true)
    }

    /// GraphQL `addPullRequestReview` with no event: a pending review pinned
    /// to `commit_sha`. Returns the review's node id.
    fn add_pending_review(
        &self,
        _pr_node_id: &str,
        _commit_sha: &str,
        _body: &str,
    ) -> Result<String, String> {
        Err("this doc source cannot post reviews".to_owned())
    }

    /// GraphQL `addPullRequestReviewThread`: a `LINE` thread on the RIGHT
    /// side when `line` is set, otherwise a `FILE` thread. `Ok(false)` is
    /// GitHub returning a `null` thread without an error, which is a failure.
    fn add_review_thread(
        &self,
        _review_node_id: &str,
        _path: &str,
        _line: Option<i64>,
        _body: &str,
    ) -> Result<bool, String> {
        Err("this doc source cannot post reviews".to_owned())
    }

    /// GraphQL `submitPullRequestReview` with event `COMMENT`.
    fn submit_pending_review(
        &self,
        _review_node_id: &str,
        _body: &str,
    ) -> Result<SubmittedDocReview, String> {
        Err("this doc source cannot post reviews".to_owned())
    }

    /// GraphQL `deletePullRequestReview` (pending reviews only).
    fn delete_pending_review(&self, _review_node_id: &str) -> Result<(), String> {
        Err("this doc source cannot post reviews".to_owned())
    }

    /// The viewer's reviews on the PR, `PENDING` included.
    fn viewer_reviews(
        &self,
        _repo: &str,
        _pr_number: i64,
    ) -> Result<Vec<DocReviewOnGitHub>, String> {
        Err("this doc source cannot read reviews".to_owned())
    }

    /// Replies posted since `since` under the comments of review
    /// `review_id` (sm#2305), oldest first.
    fn review_replies(
        &self,
        _repo: &str,
        _pr_number: i64,
        _review_id: i64,
        _since: &str,
    ) -> Result<Vec<DocReviewReply>, String> {
        Err("this doc source cannot read review replies".to_owned())
    }

    /// Every review comment on the PR, replies included, oldest first: the
    /// reader's comment history (sm#2652).
    fn review_comments(
        &self,
        _repo: &str,
        _pr_number: i64,
    ) -> Result<Vec<DocReviewComment>, String> {
        Err("this doc source cannot read review comments".to_owned())
    }
}

/// One review comment on a PR, as `pulls/{n}/comments` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocReviewComment {
    pub id: i64,
    /// The review that posted it; GitHub gives each reply a review of its own.
    pub review_id: Option<i64>,
    /// The thread's first comment, on a reply.
    pub in_reply_to: Option<i64>,
    pub body: String,
    pub url: String,
}

/// A reply in the thread of one of the owner's review comments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocReviewReply {
    pub id: i64,
    /// The owner's comment the reply answers.
    pub parent_id: i64,
    pub parent_body: String,
    pub parent_url: String,
    pub body: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocPullRequest {
    pub node_id: String,
    /// `open`, `closed` or `merged`.
    pub state: String,
    pub head_sha: String,
    pub url: String,
}

impl DocPullRequest {
    pub fn is_open(&self) -> bool {
        self.state == "open"
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmittedDocReview {
    pub database_id: Option<i64>,
    pub url: String,
    /// GitHub's `submittedAt`, when it returned one.
    pub submitted_at: Option<String>,
}

/// One of the viewer's reviews, as reconciliation needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocReviewOnGitHub {
    pub node_id: String,
    pub database_id: Option<i64>,
    pub url: String,
    /// GraphQL review state: `PENDING`, `COMMENTED`, ...
    pub state: String,
    /// GitHub's `submittedAt`; null while pending.
    pub submitted_at: Option<String>,
    pub body: String,
    /// Each comment's body and whether it is anchored to a line.
    pub comments: Vec<(String, bool)>,
}

#[derive(Debug)]
pub(super) struct GhCliDocSource;

/// `gh api graphql` with the request body in a temp file, so variables keep
/// their JSON types. Mutations are not retried: a retry after a lost
/// response could post a second thread.
pub(super) fn gh_graphql(query: &str, variables: Value, retry: bool) -> Result<Value, String> {
    let mut nonce = [0u8; 8];
    OsRng.fill_bytes(&mut nonce);
    let input = std::env::temp_dir().join(format!(
        "sm-doc-graphql-{}-{}.json",
        std::process::id(),
        nonce.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ));
    fs::write(
        &input,
        serde_json::to_vec(&json!({"query": query, "variables": variables}))
            .map_err(|error| error.to_string())?,
    )
    .map_err(|error| format!("failed to write GraphQL request: {error}"))?;
    let args = vec![
        "api".to_owned(),
        "graphql".to_owned(),
        "--input".to_owned(),
        input.display().to_string(),
    ];
    let output = if retry {
        gh_command_output(&args, Duration::from_secs(30))
    } else {
        let mut command = Command::new("gh");
        command.args(&args);
        crate::child_output::output_with_timeout(command, Duration::from_secs(30))
    };
    let _ = fs::remove_file(&input);
    let output = output.map_err(|error| format!("gh api graphql failed: {error}"))?;
    let payload: Option<Value> = serde_json::from_slice(&output.stdout).ok();
    if let Some(errors) = payload
        .as_ref()
        .and_then(|payload| payload["errors"].as_array())
        .filter(|errors| !errors.is_empty())
    {
        return Err(errors
            .iter()
            .map(|error| {
                error["message"]
                    .as_str()
                    .unwrap_or("GraphQL error")
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("; "));
    }
    match payload {
        Some(payload) if output.status.success() => Ok(payload["data"].clone()),
        _ => Err(format!(
            "gh api graphql failed: {}",
            command_stderr(&output)
        )),
    }
}

const ADD_PENDING_REVIEW: &str = "mutation($pr: ID!, $commit: GitObjectID!, $body: String!) {
  addPullRequestReview(input: {pullRequestId: $pr, commitOID: $commit, body: $body}) {
    pullRequestReview { id }
  }
}";
const ADD_LINE_THREAD: &str =
    "mutation($review: ID!, $path: String!, $line: Int!, $body: String!) {
  addPullRequestReviewThread(input: {pullRequestReviewId: $review, path: $path, line: $line,
      side: RIGHT, subjectType: LINE, body: $body}) { thread { id } }
}";
const ADD_FILE_THREAD: &str = "mutation($review: ID!, $path: String!, $body: String!) {
  addPullRequestReviewThread(input: {pullRequestReviewId: $review, path: $path,
      subjectType: FILE, body: $body}) { thread { id } }
}";
const SUBMIT_REVIEW: &str = "mutation($review: ID!, $body: String!) {
  submitPullRequestReview(input: {pullRequestReviewId: $review, event: COMMENT, body: $body}) {
    pullRequestReview { databaseId url submittedAt }
  }
}";
const DELETE_REVIEW: &str = "mutation($review: ID!) {
  deletePullRequestReview(input: {pullRequestReviewId: $review}) { clientMutationId }
}";
/// `comments(first: 100)` matches `MAX_DRAFTS_PER_REVISION`: a review sm posts
/// never has more comments than one page.
const VIEWER_LOGIN: &str = "query { viewer { login } }";
const VIEWER_REVIEWS: &str =
    "query($owner: String!, $name: String!, $number: Int!, $author: String!, $after: String) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      reviews(author: $author, first: 50, after: $after) {
        pageInfo { hasNextPage endCursor }
        nodes { id databaseId url state body submittedAt
          comments(first: 100) { nodes { body line originalLine } } }
      }
    }
  }
}";
/// Enough for any PR: 50 reviews a page from one author.
const VIEWER_REVIEW_PAGES: usize = 40;

fn contents_endpoint(repo: &str, path: &str, commit_sha: &str) -> Result<String, DocFetchError> {
    let (owner, name) = split_github_repo(repo).map_err(DocFetchError::Other)?;
    let encoded_path = path
        .split('/')
        .map(percent_encode_path)
        .collect::<Vec<_>>()
        .join("/");
    Ok(format!(
        "repos/{owner}/{name}/contents/{encoded_path}?ref={commit_sha}"
    ))
}

fn gh_api_bytes(args: Vec<String>) -> Result<Vec<u8>, DocFetchError> {
    let output = gh_command_output(&args, Duration::from_secs(30))
        .map_err(|error| DocFetchError::Other(format!("gh api failed: {error}")))?;
    if !output.status.success() {
        return Err(DocFetchError::from_gh(format!(
            "gh api failed: {}",
            command_stderr(&output)
        )));
    }
    Ok(output.stdout)
}

impl OwnerDocSource for GhCliDocSource {
    fn doc_pr_info(&self, repo: &str, pr: i64) -> Result<Value, String> {
        reopen::pr_info(repo, pr)
    }
    fn doc_branch_state(&self, repo: &str, branch: &str) -> Result<Value, String> {
        reopen::branch_state(repo, branch)
    }
    fn doc_open_prs(&self, repo: &str, path: &str) -> Result<Value, String> {
        reopen::open_prs(repo, path)
    }
    #[allow(clippy::too_many_arguments)] // Explicit GitHub destination and owner attribution.
    fn ensure_doc_review_pr(
        &self,
        repo: &str,
        path: &str,
        title: &str,
        base: &str,
        tip: &str,
        branch: &str,
        owner: &str,
    ) -> Result<(i64, String), String> {
        reopen::ensure_pr(repo, path, title, base, tip, branch, owner)
    }
    fn reopen_doc_pr(&self, repo: &str, pr: i64) -> Result<(), String> {
        reopen::reopen_pr(repo, pr)
    }

    fn fetch_doc(
        &self,
        repo: &str,
        path: &str,
        commit_sha: &str,
    ) -> Result<Vec<u8>, DocFetchError> {
        gh_api_bytes(vec![
            "api".to_owned(),
            "-H".to_owned(),
            "Accept: application/vnd.github.raw".to_owned(),
            contents_endpoint(repo, path, commit_sha)?,
        ])
    }

    fn fetch_doc_with_blob_sha(
        &self,
        repo: &str,
        path: &str,
        commit_sha: &str,
    ) -> Result<(Vec<u8>, String), DocFetchError> {
        let raw = gh_api_bytes(vec![
            "api".to_owned(),
            "-H".to_owned(),
            "Accept: application/vnd.github+json".to_owned(),
            contents_endpoint(repo, path, commit_sha)?,
        ])?;
        let payload: Value = serde_json::from_slice(&raw).map_err(|error| {
            DocFetchError::Other(format!("contents API returned invalid JSON: {error}"))
        })?;
        if payload.is_array() || payload["type"].as_str().is_some_and(|kind| kind != "file") {
            return Err(DocFetchError::NotFound(format!("{path} is not a file")));
        }
        let blob_sha = payload["sha"]
            .as_str()
            .ok_or_else(|| DocFetchError::Other("contents API returned no sha".to_owned()))?
            .to_owned();
        // Files over 1 MB come back with `encoding: none` and no content.
        let bytes = match payload["encoding"].as_str() {
            Some("base64") => STANDARD
                .decode(
                    payload["content"]
                        .as_str()
                        .unwrap_or("")
                        .replace(['\n', '\r'], ""),
                )
                .map_err(|error| {
                    DocFetchError::Other(format!("contents API returned bad base64: {error}"))
                })?,
            _ => self.fetch_doc(repo, path, commit_sha)?,
        };
        Ok((bytes, blob_sha))
    }

    fn pull_request(&self, repo: &str, pr_number: i64) -> Result<DocPullRequest, String> {
        let args = vec![
            "pr".to_owned(),
            "view".to_owned(),
            pr_number.to_string(),
            "--repo".to_owned(),
            repo.to_owned(),
            "--json".to_owned(),
            "id,state,headRefOid,url".to_owned(),
        ];
        let output = gh_command_output(&args, Duration::from_secs(15))
            .map_err(|error| format!("gh pr view failed: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "PR #{pr_number} not found in {repo}: {}",
                command_stderr(&output)
            ));
        }
        let payload: Value = serde_json::from_slice(&output.stdout)
            .map_err(|error| format!("gh pr view returned invalid JSON: {error}"))?;
        let text = |key: &str| payload[key].as_str().unwrap_or_default().to_owned();
        Ok(DocPullRequest {
            node_id: text("id"),
            state: text("state").to_ascii_lowercase(),
            head_sha: text("headRefOid").to_ascii_lowercase(),
            url: text("url"),
        })
    }

    fn pr_changes_path(&self, repo: &str, pr_number: i64, path: &str) -> Result<bool, String> {
        let args = vec![
            "api".to_owned(),
            "--paginate".to_owned(),
            format!("repos/{repo}/pulls/{pr_number}/files?per_page=100"),
            "--jq".to_owned(),
            ".[].filename".to_owned(),
        ];
        let output = gh_command_output(&args, Duration::from_secs(30))
            .map_err(|error| format!("gh api pulls/files failed: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "could not list the files PR #{pr_number} changes: {}",
                command_stderr(&output)
            ));
        }
        let listed = String::from_utf8_lossy(&output.stdout);
        // GitHub lists at most 3,000 files; past that, absence proves nothing.
        Ok(listed.lines().any(|file| file == path) || listed.lines().count() >= 3000)
    }

    fn add_pending_review(
        &self,
        pr_node_id: &str,
        commit_sha: &str,
        body: &str,
    ) -> Result<String, String> {
        let data = gh_graphql(
            ADD_PENDING_REVIEW,
            json!({"pr": pr_node_id, "commit": commit_sha, "body": body}),
            false,
        )?;
        data["addPullRequestReview"]["pullRequestReview"]["id"]
            .as_str()
            .map(ToOwned::to_owned)
            .ok_or_else(|| "GitHub created no pending review".to_owned())
    }

    fn add_review_thread(
        &self,
        review_node_id: &str,
        path: &str,
        line: Option<i64>,
        body: &str,
    ) -> Result<bool, String> {
        let data = match line {
            Some(line) => gh_graphql(
                ADD_LINE_THREAD,
                json!({"review": review_node_id, "path": path, "line": line, "body": body}),
                false,
            )?,
            None => gh_graphql(
                ADD_FILE_THREAD,
                json!({"review": review_node_id, "path": path, "body": body}),
                false,
            )?,
        };
        Ok(data["addPullRequestReviewThread"]["thread"]["id"].is_string())
    }

    fn submit_pending_review(
        &self,
        review_node_id: &str,
        body: &str,
    ) -> Result<SubmittedDocReview, String> {
        let data = gh_graphql(
            SUBMIT_REVIEW,
            json!({"review": review_node_id, "body": body}),
            false,
        )?;
        let review = &data["submitPullRequestReview"]["pullRequestReview"];
        Ok(SubmittedDocReview {
            database_id: review["databaseId"].as_i64(),
            url: review["url"]
                .as_str()
                .ok_or_else(|| "GitHub returned no submitted review".to_owned())?
                .to_owned(),
            submitted_at: review["submittedAt"].as_str().map(ToOwned::to_owned),
        })
    }

    fn delete_pending_review(&self, review_node_id: &str) -> Result<(), String> {
        gh_graphql(DELETE_REVIEW, json!({"review": review_node_id}), false).map(|_| ())
    }

    fn viewer_reviews(&self, repo: &str, pr_number: i64) -> Result<Vec<DocReviewOnGitHub>, String> {
        let (owner, name) = split_github_repo(repo)?;
        let viewer = gh_graphql(VIEWER_LOGIN, json!({}), true)?["viewer"]["login"]
            .as_str()
            .filter(|login| !login.is_empty())
            .ok_or("GitHub returned no viewer login")?
            .to_owned();
        // Only the viewer's reviews, every page: a marker older than any
        // fixed window must still be found.
        let mut nodes = Vec::new();
        let mut after = Value::Null;
        for page in 0.. {
            if page == VIEWER_REVIEW_PAGES {
                return Err("too many reviews by the viewer to reconcile".to_owned());
            }
            let data = gh_graphql(
                VIEWER_REVIEWS,
                json!({"owner": owner, "name": name, "number": pr_number,
                       "author": viewer, "after": after}),
                true,
            )?;
            let reviews = &data["repository"]["pullRequest"]["reviews"];
            nodes.extend(reviews["nodes"].as_array().cloned().unwrap_or_default());
            if reviews["pageInfo"]["hasNextPage"].as_bool() != Some(true) {
                break;
            }
            after = reviews["pageInfo"]["endCursor"].clone();
        }
        Ok(nodes
            .iter()
            .map(|node| DocReviewOnGitHub {
                node_id: node["id"].as_str().unwrap_or_default().to_owned(),
                database_id: node["databaseId"].as_i64(),
                url: node["url"].as_str().unwrap_or_default().to_owned(),
                state: node["state"].as_str().unwrap_or_default().to_owned(),
                submitted_at: node["submittedAt"].as_str().map(ToOwned::to_owned),
                body: node["body"].as_str().unwrap_or_default().to_owned(),
                comments: node["comments"]["nodes"]
                    .as_array()
                    .map(|comments| {
                        comments
                            .iter()
                            .map(|comment| {
                                (
                                    comment["body"].as_str().unwrap_or_default().to_owned(),
                                    !comment["line"].is_null()
                                        || !comment["originalLine"].is_null(),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            })
            .collect())
    }

    fn review_replies(
        &self,
        repo: &str,
        pr_number: i64,
        review_id: i64,
        since: &str,
    ) -> Result<Vec<DocReviewReply>, String> {
        let parents = gh_api_json(
            repo,
            &format!("pulls/{pr_number}/reviews/{review_id}/comments?per_page=100"),
            true,
        )?;
        let comments = gh_api_json(
            repo,
            &format!("pulls/{pr_number}/comments?since={since}&per_page=100"),
            true,
        )?;
        Ok(review_replies_from(&parents, &comments))
    }

    fn review_comments(&self, repo: &str, pr_number: i64) -> Result<Vec<DocReviewComment>, String> {
        let comments = gh_api_json(
            repo,
            &format!("pulls/{pr_number}/comments?per_page=100"),
            true,
        )?;
        Ok(review_comments_from(&comments))
    }
}

pub(super) fn review_comments_from(comments: &Value) -> Vec<DocReviewComment> {
    let text = |value: &Value, key: &str| value[key].as_str().unwrap_or_default().to_owned();
    let mut list: Vec<DocReviewComment> = comments
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|comment| {
            Some(DocReviewComment {
                id: comment["id"].as_i64()?,
                review_id: comment["pull_request_review_id"].as_i64(),
                in_reply_to: comment["in_reply_to_id"].as_i64(),
                body: text(comment, "body"),
                url: text(comment, "html_url"),
            })
        })
        .collect();
    list.sort_by_key(|comment| comment.id);
    list
}

/// Comments in `comments` that answer one of `parents`, oldest first. Agents
/// post as the owner's GitHub account, so the thread, not the author, says
/// a comment is a reply to the owner's review.
pub(super) fn review_replies_from(parents: &Value, comments: &Value) -> Vec<DocReviewReply> {
    let text = |value: &Value, key: &str| value[key].as_str().unwrap_or_default().to_owned();
    let parents: BTreeMap<i64, (String, String)> = parents
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|parent| {
            Some((
                parent["id"].as_i64()?,
                (text(parent, "body"), text(parent, "html_url")),
            ))
        })
        .collect();
    let mut replies: Vec<DocReviewReply> = comments
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|comment| {
            let parent_id = comment["in_reply_to_id"].as_i64()?;
            let (parent_body, parent_url) = parents.get(&parent_id)?;
            Some(DocReviewReply {
                id: comment["id"].as_i64()?,
                parent_id,
                parent_body: parent_body.clone(),
                parent_url: parent_url.clone(),
                body: text(comment, "body"),
                url: text(comment, "html_url"),
            })
        })
        .collect();
    replies.sort_by_key(|reply| reply.id);
    replies
}

pub(super) fn owner_doc_store(state: &AppState) -> OwnerDocStore {
    OwnerDocStore::new(expand_home(&state.config.sm_send.db_path))
}

/// `<state dir>/doc_cache`, beside the retained queue DB.
fn owner_doc_cache(config: &AppConfig) -> DocCache {
    let db_path = expand_home(&config.sm_send.db_path);
    let state_dir = db_path
        .parent()
        .map(StdPath::to_path_buf)
        .unwrap_or_default();
    DocCache::new(state_dir.join("doc_cache"))
}

/// Schema setup plus a once-per-process daily cache prune.
pub(super) fn init_owner_docs(config: &AppConfig) {
    let db_path = expand_home(&config.sm_send.db_path);
    if db_path.exists() {
        if let Err(error) = OwnerDocStore::new(db_path).ensure_schema() {
            eprintln!("Owner doc schema initialization failed: {error:#}");
        }
    }
    static PRUNER: std::sync::Once = std::sync::Once::new();
    let cache = owner_doc_cache(config);
    PRUNER.call_once(move || {
        let _ = thread::Builder::new()
            .name("sm-doc-cache-prune".to_owned())
            .spawn(move || loop {
                if let Err(error) = cache.prune(DOC_CACHE_MAX_IDLE) {
                    eprintln!("Owner doc cache prune failed: {error:#}");
                }
                thread::sleep(Duration::from_secs(24 * 60 * 60));
            });
    });
}

fn load_repo_file(
    source: &dyn OwnerDocSource,
    cache: &DocCache,
    repo: &str,
    path: &str,
    commit_sha: &str,
) -> Result<Vec<u8>, DocFetchError> {
    if let Some(bytes) = cache.get(repo, commit_sha, path) {
        return Ok(bytes);
    }
    let bytes = source.fetch_doc(repo, path, commit_sha)?;
    if let Err(error) = cache.put(repo, commit_sha, path, &bytes) {
        eprintln!("Owner doc cache write failed: {error:#}");
    }
    Ok(bytes)
}

/// A GitHub call failed. 503, not 502: Cloudflare replaces an origin 502 or
/// 504 with its own error page, which would hide this detail from the owner
/// (sm#1591, sm#1593).
fn github_failure(detail: String) -> ApiError {
    ApiError::Status {
        status: StatusCode::SERVICE_UNAVAILABLE,
        detail,
    }
}

fn doc_fetch_api_error(error: DocFetchError, doc_path: &str, commit_sha: &str) -> ApiError {
    match error {
        DocFetchError::NotFound(_) => ApiError::Status {
            status: StatusCode::NOT_FOUND,
            detail: format!(
                "{doc_path} does not exist at {}",
                &commit_sha[..commit_sha.len().min(7)]
            ),
        },
        DocFetchError::Other(detail) => github_failure(detail),
    }
}

/// The readable reader path for a doc's latest publish. Every doc URL a
/// person or agent sees uses this form; `/docs/{id}` is internal API only.
pub(super) fn doc_reader_path(summary: &OwnerDocSummary) -> String {
    doc_readable_path(
        &summary.doc.repo,
        &summary.doc.path,
        &summary.latest_commit_sha,
    )
}

/// Absolute reader URL as the caller reached this server. Clients that know
/// their own API base should prefer `reader_path`.
pub(super) fn doc_reader_url(headers: &HeaderMap, path: String) -> String {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let Some(host) = header(HOST.as_str()) else {
        return path;
    };
    let scheme = header("x-forwarded-proto").unwrap_or("http");
    format!("{scheme}://{host}{path}")
}

/// `https://<browser host>` when `cloudflare_access.browser` is enabled with a
/// hostname: the base the owner opens doc links under from any browser.
pub(super) fn doc_browser_base_url(config: &AppConfig) -> Option<String> {
    let browser = &config.cloudflare_access.browser;
    if !browser.enabled {
        return None;
    }
    let host = browser
        .hostname
        .as_deref()
        .map(str::trim)
        .filter(|host| !host.is_empty())?;
    Some(format!("https://{}", host.trim_end_matches('/')))
}

fn summary_json(
    config: &AppConfig,
    summary: &OwnerDocSummary,
    headers: &HeaderMap,
) -> Result<Value, ApiError> {
    let mut value = serde_json::to_value(summary)?;
    let reader_path = doc_reader_path(summary);
    value["name"] = json!(doc_name(&summary.doc.repo, &summary.doc.path));
    value["reader_url"] = json!(doc_reader_url(headers, reader_path.clone()));
    if let Some(base) = doc_browser_base_url(config) {
        value["browser_url"] = json!(format!("{base}{reader_path}"));
    }
    value["reader_path"] = json!(reader_path);
    Ok(value)
}

pub(super) fn find_doc(state: &AppState, doc_id: &str) -> Result<OwnerDoc, ApiError> {
    if !is_owner_doc_id(doc_id) {
        return Err(ApiError::NotFound("Doc not found"));
    }
    owner_doc_store(state)
        .get(doc_id)?
        .ok_or(ApiError::NotFound("Doc not found"))
}

fn bad_request(detail: impl Into<String>) -> ApiError {
    ApiError::Status {
        status: StatusCode::BAD_REQUEST,
        detail: detail.into(),
    }
}

/// Why the owner cannot comment on a doc whose PR doesn't change it.
pub(super) fn doc_not_in_pr_diff(pr_number: i64, path: &str) -> String {
    format!(
        "PR #{pr_number} does not change {path}, and GitHub takes review comments only on files a PR changes."
    )
}

#[derive(Debug, Deserialize)]
pub(super) struct PublishOwnerDocRequest {
    repo: String,
    path: String,
    #[serde(default)]
    pr_number: Option<i64>,
    commit_sha: String,
    session_id: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    review: bool,
    /// The repo's main checkout on this machine (sm#1580), when the CLI
    /// could find it.
    #[serde(default)]
    checkout_root: Option<String>,
}

pub(super) async fn publish_owner_doc(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(payload): Json<PublishOwnerDocRequest>,
) -> Result<Json<Value>, ApiError> {
    ensure_session_allowed_from_parts(&state.config, &headers, Some(peer_addr), "/docs")?;
    ensure_core_writes_enabled(&state)?;
    let repo = payload.repo.trim().to_owned();
    let path = payload.path.trim().to_owned();
    let commit_sha = payload.commit_sha.trim().to_ascii_lowercase();
    validate_repo_slug(&repo).map_err(|error| bad_request(error.to_string()))?;
    validate_repo_path(&path).map_err(|error| bad_request(error.to_string()))?;
    if !is_full_commit_sha(&commit_sha) {
        return Err(bad_request("commit_sha must be a full 40-character SHA"));
    }
    if payload.pr_number.is_some_and(|pr| pr <= 0) {
        return Err(bad_request("pr_number must be positive"));
    }
    let session_id = payload.session_id.trim();
    let Some(author) = state.session_store.get_session(session_id)? else {
        return Err(bad_request(format!("Session {session_id} not found")));
    };
    if payload.review && payload.pr_number.is_none() {
        // A review lands as a GitHub PR review, so it needs an open PR.
        return Err(bad_request("--review needs a PR: publish with --pr <N>"));
    }
    if let Some(pr_number) = payload.pr_number {
        let (lookup_state, lookup_repo, lookup_path, lookup_sha) = (
            state.clone(),
            repo.clone(),
            path.clone(),
            commit_sha.clone(),
        );
        let lookup = tokio::task::spawn_blocking(move || {
            let pr = doc_pull_request(&lookup_state, &lookup_repo, pr_number, true)?;
            // Only a head revision is checked: GitHub resolves comments on
            // an older one against the diff at that commit (spec F7).
            let changes_doc = if pr.is_open() && pr.head_sha == lookup_sha {
                Some(lookup_state.owner_doc_source.pr_changes_path(
                    &lookup_repo,
                    pr_number,
                    &lookup_path,
                )?)
            } else {
                None
            };
            Ok::<_, String>((pr, changes_doc))
        })
        .await
        .map_err(|error| anyhow::anyhow!("PR lookup task failed: {error}"))?;
        match lookup {
            Ok((pr, _)) if payload.review && !pr.is_open() => {
                return Err(ApiError::Status {
                    status: StatusCode::CONFLICT,
                    detail: format!("--review needs an open PR; PR #{pr_number} is {}", pr.state),
                });
            }
            // An open PR that doesn't change the doc takes no comments on
            // it, so the owner's review could never post (sm#1591).
            Ok((_, Some(false))) => {
                return Err(ApiError::Status {
                    status: StatusCode::CONFLICT,
                    detail: format!(
                        "{} Push a change to {path} on the PR's branch, then publish again.",
                        doc_not_in_pr_diff(pr_number, &path)
                    ),
                });
            }
            Ok(_) => {}
            Err(error) if payload.review => return Err(github_failure(error)),
            // Without --review, a doc publishes even when GitHub can't be
            // asked about its PR.
            Err(_) => {}
        }
    }

    let source = state.owner_doc_source.clone();
    let (fetch_repo, fetch_path, fetch_sha) = (repo.clone(), path.clone(), commit_sha.clone());
    let fetched = tokio::task::spawn_blocking(move || {
        source.fetch_doc_with_blob_sha(&fetch_repo, &fetch_path, &fetch_sha)
    })
    .await
    .map_err(|error| anyhow::anyhow!("doc fetch task failed: {error}"))?;
    let (bytes, api_blob_sha) =
        fetched.map_err(|error| doc_fetch_api_error(error, &path, &commit_sha))?;
    let blob_sha = git_blob_sha(&bytes);
    if blob_sha != api_blob_sha {
        return Err(github_failure(format!(
            "Blob SHA mismatch for {path}: computed {blob_sha}, contents API {api_blob_sha}"
        )));
    }
    if let Err(error) = owner_doc_cache(&state.config).put(&repo, &commit_sha, &path, &bytes) {
        eprintln!("Owner doc cache write failed: {error:#}");
    }
    let title = payload
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| default_doc_title(&path, &bytes));
    let store = owner_doc_store(&state);
    let candidate = if let Some(pr) = payload.pr_number {
        store.move_candidate(&repo, &path, pr)?
    } else {
        None
    };
    let move_from = if let Some(candidate) = candidate {
        let source = state.owner_doc_source.clone();
        let d = candidate.clone();
        let closed = tokio::task::spawn_blocking(move || {
            source
                .pull_request(&d.repo, d.pr_number.unwrap())
                .map(|p| matches!(p.state.as_str(), "merged" | "closed"))
        })
        .await
        .map_err(|e| anyhow::anyhow!("move lookup failed: {e}"))?
        .map_err(github_failure)?;
        closed.then_some(candidate.id)
    } else {
        None
    };
    let publisher_is_live = !author.is_stopped() && !review::is_retired(&author);
    let pr_claimants: BTreeSet<String> = match payload.pr_number {
        Some(pr) => super::claims::work_claim_store(&state)
            .claims_for_item(&crate::work_claims::canonical_repo(&repo), pr)
            .unwrap_or_default()
            .into_iter()
            .filter(|claim| {
                claim.kind == "pr" && claim.ended_at.is_none() && claim.reserved_at.is_none()
            })
            .map(|claim| claim.session_id)
            .collect(),
        None => BTreeSet::new(),
    };
    let publisher_holds_pr = publisher_is_live && pr_claimants.contains(&author.id);
    let published = store.publish_moving(
        PublishOwnerDoc {
            repo,
            path,
            pr_number: payload.pr_number,
            session_id: author.id.clone(),
            session_name: author.friendly_name.clone().or(Some(author.name.clone())),
            title,
            note: payload
                .note
                .as_deref()
                .map(str::trim)
                .filter(|note| !note.is_empty())
                .map(ToOwned::to_owned),
            commit_sha,
            blob_sha,
            review_requested: payload.review,
            checkout_root: payload
                .checkout_root
                .as_deref()
                .map(str::trim)
                .filter(|root| StdPath::new(root).is_absolute())
                .map(ToOwned::to_owned),
        },
        |recorded_author_id| {
            // A live publisher holding the linked PR takes over authorship when
            // the recorded author does not hold that PR, keeping Author, review
            // wakes, and owner_review wait attribution aligned (sm#2777).
            if publisher_holds_pr && !pr_claimants.contains(recorded_author_id) {
                return false;
            }
            // An unreadable session store keeps the recorded author.
            match state.session_store.get_session(recorded_author_id) {
                Ok(Some(recorded)) => {
                    if review::is_retired(&recorded) {
                        false
                    } else if recorded.is_stopped() {
                        // A live publisher takes over from a stopped author
                        // (e.g., crashed session or failed handoff successor).
                        !publisher_is_live
                    } else {
                        true
                    }
                }
                Ok(None) => false,
                Err(_) => true,
            }
        },
        move_from.as_deref(),
    )?;
    let summary = store
        .summary(&published.doc.id)?
        .ok_or(ApiError::NotFound("Doc not found"))?;
    // Read before the board recompute starts writing (sm#2466).
    let round = if published.publish.review_requested {
        store.review_round(published.publish.id)?
    } else {
        None
    };
    if published.publish.review_requested && !round.is_some_and(|round| round.repeats) {
        super::follows::notice_review_publish(&state, &published.doc, &published.publish);
    }
    super::board::request_recompute(&state);
    let mut response = summary_json(&state.config, &summary, &headers)?;
    response["created"] = json!(published.created);
    response["publish"] = serde_json::to_value(&published.publish)?;
    response["owner_name"] = json!(state.config.owner_name);
    if let Some(round) = round {
        // How the CLI words the request (sm#2466).
        response["review_round"] = json!({ "repeats": round.repeats });
    }
    if let Some(pr_number) = published.doc.pr_number {
        // The publishing session's implicit PR claim (sm#1452).
        if let Some(warning) = super::claims::record_implicit_pr_claim(
            &state,
            &published.doc.repo,
            pr_number,
            &published.publish.session_id,
            crate::work_claims::ClaimSource::DocPublish,
        ) {
            response["claim_warning"] = json!(warning);
        }
    }
    if published.publish.review_requested {
        super::handoff::add_review_handoff_ask(
            &state,
            Some(&published.publish.session_id),
            crate::sessions::ReviewAsk::Doc {
                doc_title: &published.doc.title,
                owner_name: &state.config.owner_name,
            },
            &mut response,
        );
    }
    Ok(Json(response))
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct ListOwnerDocsQuery {
    #[serde(default)]
    session: Option<String>,
    /// Include the session's descendants.
    #[serde(default)]
    tree: bool,
    #[serde(default)]
    include_retracted: bool,
}

pub(super) async fn list_owner_docs(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ListOwnerDocsQuery>,
    request: Request,
) -> Result<Json<Value>, ApiError> {
    ensure_owner_page_read_allowed(&state, &request)?;
    let authors = match query
        .session
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(identifier) => {
            let mut authors = BTreeSet::new();
            match resolve_session_or_registry_role(&state, identifier)? {
                Some(session) => {
                    if query.tree {
                        for child in
                            state
                                .session_store
                                .list_child_records(&session.id, true, None, true)?
                        {
                            authors.insert(child.id);
                        }
                    }
                    authors.insert(session.id);
                }
                // A retired and purged author can still own docs.
                None => {
                    authors.insert(identifier.to_owned());
                }
            }
            Some(authors)
        }
        None => None,
    };
    let docs = owner_doc_store(&state)
        .summaries(authors.as_ref(), query.include_retracted)?
        .iter()
        .map(|summary| summary_json(&state.config, summary, request.headers()))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Json(json!({ "docs": docs })))
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct GetOwnerDocQuery {
    #[serde(default)]
    format: Option<String>,
}

pub(super) async fn get_owner_doc(
    State(state): State<Arc<AppState>>,
    Path(doc_id): Path<String>,
    Query(query): Query<GetOwnerDocQuery>,
    request: Request,
) -> Result<Response, ApiError> {
    ensure_owner_page_read_allowed(&state, &request)?;
    let doc = find_doc(&state, &doc_id)?;
    if query.format.as_deref() == Some("json") {
        return doc_metadata_response(&state, &doc, request.headers(), None);
    }
    // Default to the latest *published* revision, the one the agent
    // announced and the one the state chip describes. The address bar only
    // ever shows the readable form.
    let summary = owner_doc_store(&state)
        .summary(&doc.id)?
        .ok_or(ApiError::NotFound("Doc not found"))?;
    Ok((
        StatusCode::FOUND,
        [
            (LOCATION, doc_reader_path(&summary)),
            (CACHE_CONTROL, "no-cache".to_owned()),
        ],
    )
        .into_response())
}

/// `?format=json`: the summary plus every publish.
fn doc_metadata_response(
    state: &AppState,
    doc: &OwnerDoc,
    headers: &HeaderMap,
    selected_commit_sha: Option<&str>,
) -> Result<Response, ApiError> {
    let store = owner_doc_store(state);
    let summary = store
        .summary(&doc.id)?
        .ok_or(ApiError::NotFound("Doc not found"))?;
    let mut value = summary_json(&state.config, &summary, headers)?;
    value["selected_commit_sha"] = json!(selected_commit_sha.unwrap_or(&summary.latest_commit_sha));
    value["publishes"] = serde_json::to_value(store.publishes(&doc.id)?)?;
    // Reviewer reviews too, each with `share_id` and `reviewer_name`, for the
    // Document page's history (sm#2865, appendix G6); null for the owner's.
    value["reviews"] = Value::Array(
        store
            .review_history(&doc.id)?
            .into_iter()
            .map(|(review, reviewer_name)| {
                let mut entry = serde_json::to_value(review)?;
                entry["reviewer_name"] = json!(reviewer_name);
                Ok(entry)
            })
            .collect::<Result<Vec<Value>, serde_json::Error>>()?,
    );
    Ok(Json(value).into_response())
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct DocSubpathQuery {
    /// Id routes: a full commit SHA.
    #[serde(default)]
    sha: Option<String>,
    /// Readable routes: a commit SHA prefix matching one of the doc's publishes.
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    format: Option<String>,
}

/// The commit an id route renders: `?sha=`, defaulting to the latest publish.
fn id_route_commit(
    state: &AppState,
    doc: &OwnerDoc,
    sha: Option<&str>,
) -> Result<String, ApiError> {
    match sha.map(str::trim).filter(|sha| !sha.is_empty()) {
        Some(sha) => {
            let sha = sha.to_ascii_lowercase();
            if !is_full_commit_sha(&sha) {
                return Err(bad_request("sha must be a full 40-character commit SHA"));
            }
            Ok(sha)
        }
        None => owner_doc_store(state)
            .publishes(&doc.id)?
            .last()
            .map(|publish| publish.commit_sha.clone())
            .ok_or(ApiError::NotFound("Doc has no published revision")),
    }
}

async fn load_doc_bytes_async(
    state: &Arc<AppState>,
    doc: &OwnerDoc,
    commit_sha: &str,
) -> Result<Vec<u8>, ApiError> {
    load_repo_file_async(state, &doc.repo, &doc.path, commit_sha).await
}

async fn load_repo_file_async(
    state: &Arc<AppState>,
    repo: &str,
    path: &str,
    commit_sha: &str,
) -> Result<Vec<u8>, ApiError> {
    let source = state.owner_doc_source.clone();
    let cache = owner_doc_cache(&state.config);
    let (fetch_repo, fetch_path, fetch_sha) =
        (repo.to_owned(), path.to_owned(), commit_sha.to_owned());
    tokio::task::spawn_blocking(move || {
        load_repo_file(
            source.as_ref(),
            &cache,
            &fetch_repo,
            &fetch_path,
            &fetch_sha,
        )
    })
    .await
    .map_err(|error| anyhow::anyhow!("doc fetch task failed: {error}"))?
    .map_err(|error| doc_fetch_api_error(error, path, commit_sha))
}

/// PR state and head are cached for 30s; `fresh` skips the cache (submit).
const DOC_PR_CACHE_TTL: Duration = Duration::from_secs(30);

pub(super) type DocPullRequestCache = BTreeMap<(String, i64), (Instant, DocPullRequest)>;

pub(super) fn doc_pull_request(
    state: &AppState,
    repo: &str,
    pr_number: i64,
    fresh: bool,
) -> Result<DocPullRequest, String> {
    doc_pull_request_with_cache(state, repo, pr_number, fresh, false)
}

fn doc_pull_request_with_cache(
    state: &AppState,
    repo: &str,
    pr_number: i64,
    fresh: bool,
    accept_stale: bool,
) -> Result<DocPullRequest, String> {
    let key = (repo.to_owned(), pr_number);
    if !fresh {
        if let Some((at, pr)) = state
            .owner_doc_pr_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key)
        {
            if accept_stale || at.elapsed() < DOC_PR_CACHE_TTL {
                return Ok(pr.clone());
            }
        }
    }
    let pr = state.owner_doc_source.pull_request(repo, pr_number)?;
    state
        .owner_doc_pr_cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(key, (Instant::now(), pr.clone()));
    Ok(pr)
}

async fn doc_pull_request_async(
    state: &Arc<AppState>,
    doc: &OwnerDoc,
    fresh: bool,
    accept_stale: bool,
) -> Option<Result<DocPullRequest, String>> {
    let pr_number = doc.pr_number?;
    let (state, repo) = (state.clone(), doc.repo.clone());
    Some(
        tokio::task::spawn_blocking(move || {
            doc_pull_request_with_cache(&state, &repo, pr_number, fresh, accept_stale)
        })
        .await
        .unwrap_or_else(|error| Err(format!("PR lookup task failed: {error}"))),
    )
}

/// The doc token lets the reader page's own `fetch` calls reach the doc's
/// JSON endpoints where device auth headers don't accompany script
/// requests (the Android WebView). It covers one doc at every revision for
/// 24 hours, and is signed with the session-cookie secret.
const DOC_TOKEN_TTL_SECONDS: i64 = 24 * 60 * 60;
pub(super) const DOC_TOKEN_HEADER: &str = "x-sm-doc-token";

/// What a signed doc token opens. The page token is handed to the page's
/// scripts; the file token lives only in an HttpOnly cookie, so a script
/// that reads the page token cannot open the files beside the doc with it.
#[derive(Clone, Copy)]
enum DocTokenUse {
    Page,
    Files,
}

impl DocTokenUse {
    fn prefix(self) -> &'static str {
        match self {
            Self::Page => "smdt_",
            Self::Files => "smdf_",
        }
    }

    fn signed_message(self, doc_id: &str, expires_at: i64) -> String {
        match self {
            Self::Page => format!("{doc_id}|{expires_at}"),
            Self::Files => format!("files|{doc_id}|{expires_at}"),
        }
    }
}

fn doc_token_signature(
    secret: &str,
    use_: DocTokenUse,
    doc_id: &str,
    expires_at: i64,
) -> Option<String> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).ok()?;
    mac.update(use_.signed_message(doc_id, expires_at).as_bytes());
    Some(URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
}

fn issue_token_at(config: &AppConfig, use_: DocTokenUse, doc_id: &str, now: i64) -> Option<String> {
    let secret = trimmed(&config.google_auth.session_cookie_secret)?;
    let expires_at = now + DOC_TOKEN_TTL_SECONDS;
    let signature = doc_token_signature(&secret, use_, doc_id, expires_at)?;
    Some(format!(
        "{}{doc_id}.{expires_at}.{signature}",
        use_.prefix()
    ))
}

fn issue_doc_token_at(config: &AppConfig, doc_id: &str, now: i64) -> Option<String> {
    issue_token_at(config, DocTokenUse::Page, doc_id, now)
}

pub(super) fn issue_doc_token(config: &AppConfig, doc_id: &str) -> Option<String> {
    issue_doc_token_at(config, doc_id, OffsetDateTime::now_utc().unix_timestamp())
}

pub(super) fn doc_token_valid(config: &AppConfig, doc_id: &str, token: &str) -> bool {
    token_valid(config, DocTokenUse::Page, doc_id, token)
}

fn token_valid(config: &AppConfig, use_: DocTokenUse, doc_id: &str, token: &str) -> bool {
    let Some(secret) = trimmed(&config.google_auth.session_cookie_secret) else {
        return false;
    };
    let Some((token_doc, rest)) = token
        .trim()
        .strip_prefix(use_.prefix())
        .and_then(|t| t.split_once('.'))
    else {
        return false;
    };
    let Some((expires_at, signature)) = rest.split_once('.') else {
        return false;
    };
    let Ok(expires_at) = expires_at.parse::<i64>() else {
        return false;
    };
    let Ok(signature) = URL_SAFE_NO_PAD.decode(signature) else {
        return false;
    };
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(use_.signed_message(token_doc, expires_at).as_bytes());
    token_doc == doc_id
        && mac.verify_slice(&signature).is_ok()
        && expires_at > OffsetDateTime::now_utc().unix_timestamp()
}

/// The doc's JSON endpoints (`/head`, `/drafts`, `/review`) accept its doc
/// token in place of normal auth; everything else about auth is unchanged.
pub(super) fn doc_token_presented(state: &AppState, headers: &HeaderMap, doc_id: &str) -> bool {
    header_text(headers, DOC_TOKEN_HEADER)
        .is_some_and(|token| doc_token_valid(&state.config, doc_id, &token))
}

fn revision_entries(doc: &OwnerDoc, publishes: &[OwnerDocPublish]) -> Vec<Value> {
    publishes
        .iter()
        .rev()
        .map(|publish| {
            json!({
                "prNumber": publish.pr_number,
                "sha": publish.commit_sha,
                "blobSha": publish.blob_sha,
                "publishedAt": publish.published_at,
                "reviewRequested": publish.review_requested,
                "path": doc_readable_path(&doc.repo, &doc.path, &publish.commit_sha),
            })
        })
        .collect()
}

/// The review client (one `<style>`, one `<script>`) with its config inlined.
pub(super) fn review_client_injection(config: &Value) -> String {
    format!(
        "<style id=\"sm-doc-style\">{}</style><script id=\"sm-doc-client\">{}({});</script>",
        include_str!("doc_client.css"),
        include_str!("doc_client.js"),
        crate::owner_doc_render::inline_json(config)
    )
}

/// The rendered page plus the review client, recording the owner's view of
/// that blob.
async fn view_doc_response(
    state: &Arc<AppState>,
    doc: &OwnerDoc,
    commit_sha: &str,
    browser: bool,
) -> Result<Response, ApiError> {
    let accept_stale = crate::autopm::switches::is_on("autopm.doc-open-cached-pr");
    view_doc_response_with_cache_mode(state, doc, commit_sha, browser, accept_stale).await
}

async fn view_doc_response_with_cache_mode(
    state: &Arc<AppState>,
    doc: &OwnerDoc,
    commit_sha: &str,
    browser: bool,
    accept_stale: bool,
) -> Result<Response, ApiError> {
    let bytes = load_doc_bytes_async(state, doc, commit_sha).await?;
    let store = owner_doc_store(state);
    if let Err(error) = store.record_view(&doc.id, &git_blob_sha(&bytes)) {
        eprintln!("Owner doc view record failed: {error:#}");
    }
    let publishes = store.publishes(&doc.id)?;
    let latest_sha = publishes.last().map(|publish| publish.commit_sha.clone());
    let pull_request = doc_pull_request_async(state, doc, false, accept_stale).await;
    let (pr_state, pr_url, can_comment) = match &pull_request {
        // Submitting finds or opens a PR for it (sm#1946).
        None => (Value::Null, Value::Null, true),
        Some(Ok(pr)) => (
            json!(pr.state),
            json!(pr.url),
            matches!(pr.state.as_str(), "open" | "merged" | "closed"),
        ),
        Some(Err(error)) => {
            eprintln!("Owner doc PR lookup failed for {}: {error}", doc.id);
            (json!("unknown"), Value::Null, false)
        }
    };
    let pr_url = match (pr_url, doc.pr_number) {
        (Value::Null, Some(pr)) => json!(format!("https://github.com/{}/pull/{pr}", doc.repo)),
        (url, _) => url,
    };
    let summary = store.summary(&doc.id)?;
    let undelivered = store
        .any_review_awaiting_agent(&doc.id)?
        .map(|review| json!({"id": review.id, "url": review.github_review_url}));
    let config = json!({
        "docId": doc.id,
        "authorAgent": doc.author_session_name.as_deref().unwrap_or(&doc.author_session_id),
        // The web document bar's author chip opens this session (2543 C).
        "authorSessionId": doc.author_session_id,
        "agent": doc_agent(state,doc),
        "mergeHold": doc_hold(state,doc)?,
        "docState": summary.as_ref().map(|summary| summary.state),
        "undeliveredReview": undelivered,
        "title": doc.title,
        "name": doc_name(&doc.repo, &doc.path),
        "sha": commit_sha,
        "latestSha": latest_sha,
        "prNumber": doc.pr_number,
        "prState": pr_state,
        "prUrl": pr_url,
        "canComment": can_comment,
        "token": issue_doc_token(&state.config, &doc.id),
        "revisions": revision_entries(doc, &publishes),
        "drafts": store.drafts(&doc.id)?,
        // A reloaded page resumes an unfinished submission, never a new one.
        "unfinishedReview": store
            .unfinished_review(&doc.id, commit_sha)?
            .as_ref()
            .map(review::unfinished_review_json),
    });
    let mut response = (
        StatusCode::OK,
        [
            (CONTENT_TYPE, "text/html; charset=utf-8".to_owned()),
            (CACHE_CONTROL, "private, no-cache".to_owned()),
        ],
        Body::from(render_doc_page(
            &doc.path,
            &doc.title,
            &bytes,
            &format!(
                "{}{}",
                review_client_injection(&config),
                web::reader_injection(browser)
            ),
        )),
    )
        .into_response();
    if let Some(cookie) = doc_file_cookie(&state.config, doc) {
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            response.headers_mut().insert(SET_COOKIE, value);
        }
    }
    Ok(response)
}

/// The cookie that lets the page's own image and script requests read the
/// files beside it. The Android reader sends its device token on the page
/// load only, never on the requests the page makes, so without this the
/// page renders with broken images there.
fn doc_file_cookie(config: &AppConfig, doc: &OwnerDoc) -> Option<String> {
    let token = issue_token_at(
        config,
        DocTokenUse::Files,
        &doc.id,
        OffsetDateTime::now_utc().unix_timestamp(),
    )?;
    Some(format!(
        "{DOC_FILE_COOKIE_PREFIX}{}={token}; Path={}; Max-Age={DOC_TOKEN_TTL_SECONDS}; HttpOnly; Secure; SameSite=Strict",
        doc.id,
        doc_dir_reader_prefix(&doc.repo, &doc.path)
    ))
}

const DOC_FILE_COOKIE_PREFIX: &str = "sm_doc_";

/// Static files a doc may reference, by extension. Docs themselves (`.html`,
/// `.md`) are not in the list: those are read only once published.
fn doc_file_content_type(path: &str) -> Option<&'static str> {
    let extension = path.rsplit('/').next()?.rsplit_once('.')?.1;
    Some(match extension.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json",
        "csv" => "text/csv; charset=utf-8",
        "tsv" => "text/tab-separated-values; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "pdf" => "application/pdf",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        _ => return None,
    })
}

/// `GET /docs/<repo-name>/<path>` for a file that is not a published doc but
/// sits under the directory of one: an image, chart or stylesheet the doc
/// references by relative path. The file is read from git at the commit of
/// the revision being read — the Referer's `?version=` when the Referer is
/// that doc's reader page, the newest publish otherwise.
///
/// `owner` says whether the request passed owner auth; without it, only a
/// file cookie from one of the docs holding the file opens it. `None` means
/// no published doc holds the file (or none the cookie opens).
async fn doc_file_response(
    state: &Arc<AppState>,
    name: &str,
    path: &str,
    headers: &HeaderMap,
    owner: bool,
) -> Result<Option<Response>, ApiError> {
    let Some(content_type) = doc_file_content_type(path) else {
        return Ok(None);
    };
    if validate_repo_path(path).is_err() {
        return Ok(None);
    }
    let has_file_cookie = || {
        headers.get_all(COOKIE).iter().any(|value| {
            value
                .to_str()
                .is_ok_and(|value| value.contains(DOC_FILE_COOKIE_PREFIX))
        })
    };
    if !owner && !has_file_cookie() {
        return Ok(None);
    }
    let store = owner_doc_store(state);
    let mut anchors = store.file_anchors(name, path)?;
    if !owner {
        // Only the docs whose cookie was presented, so a cookie for one repo
        // never serves another repo that shares its name.
        anchors.retain(|(doc, _)| {
            cookie_value(headers, &format!("{DOC_FILE_COOKIE_PREFIX}{}", doc.id)).is_some_and(
                |token| token_valid(&state.config, DocTokenUse::Files, &doc.id, &token),
            )
        });
        if anchors.is_empty() {
            return Ok(None);
        }
    }
    let referred = match referring_doc(headers, name)
        .filter(|(doc_path, _)| anchors.iter().any(|(doc, _)| doc.path == *doc_path))
    {
        Some((doc_path, version)) => {
            match store.resolve_readable(name, &doc_path, version.as_deref())? {
                Ok((doc, sha)) => Some((doc.repo, sha)),
                Err(ReadableDocError::VersionNotFound) => {
                    readable_pr_head(state, name, &doc_path, version.as_deref())
                        .await?
                        .map(|(doc, sha)| (doc.repo, sha))
                }
                Err(_) => None,
            }
        }
        None => None,
    };
    let Some((repo, commit_sha)) = referred.or_else(|| {
        anchors
            .iter()
            .max_by_key(|(_, publish)| publish.id)
            .map(|(doc, publish)| (doc.repo.clone(), publish.commit_sha.clone()))
    }) else {
        return Ok(None);
    };
    let bytes = load_repo_file_async(state, &repo, path, &commit_sha).await?;
    Ok(Some(file_bytes_response(headers, content_type, bytes)))
}

/// A doc's file, revalidated by its blob SHA: `private, no-cache`, an
/// ETag, and `nosniff`. A matching `If-None-Match` answers 304.
fn file_bytes_response(headers: &HeaderMap, content_type: &str, bytes: Vec<u8>) -> Response {
    let etag = format!("\"{}\"", git_blob_sha(&bytes));
    let fresh = header_text(headers, "if-none-match").is_some_and(|tags| {
        tags.split(',')
            .any(|tag| tag.trim().trim_start_matches("W/") == etag)
    });
    let status = if fresh {
        StatusCode::NOT_MODIFIED
    } else {
        StatusCode::OK
    };
    let body = if fresh {
        Body::empty()
    } else {
        Body::from(bytes)
    };
    (
        status,
        [
            (CONTENT_TYPE, content_type.to_owned()),
            (CACHE_CONTROL, "private, no-cache".to_owned()),
            (ETAG, etag),
            (X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
        ],
        body,
    )
        .into_response()
}

/// The reader page a request came from, as `(doc path, ?version=)`, when the
/// Referer is a reader page in the repo named `name`.
fn referring_doc(headers: &HeaderMap, name: &str) -> Option<(String, Option<String>)> {
    let referer: Uri = header_text(headers, "referer")?.parse().ok()?;
    let (repo, path) = referer.path().strip_prefix("/docs/")?.split_once('/')?;
    if !percent_decode_path_segment(repo)?.eq_ignore_ascii_case(name) {
        return None;
    }
    let path = path
        .split('/')
        .map(percent_decode_path_segment)
        .collect::<Option<Vec<_>>>()?
        .join("/");
    let version = referer.query().and_then(|query| {
        query
            .split('&')
            .find_map(|pair| pair.strip_prefix("version="))
            .map(str::to_owned)
    });
    Some((path, version))
}

/// Percent-decodes one path segment; unlike a query component, `+` stays.
fn percent_decode_path_segment(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = hex_value(*bytes.get(index + 1)?)?;
            let low = hex_value(*bytes.get(index + 2)?)?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

fn doc_agent(state: &AppState, doc: &OwnerDoc) -> Option<Value> {
    let id = review_wake_recipient(state, doc)?;
    let session = state.session_store.get_session(&id).ok().flatten()?;
    let via = if doc.pr_number.is_some_and(|pr| {
        super::claims::work_claim_store(state)
            .claims_for_item(&crate::work_claims::canonical_repo(&doc.repo), pr)
            .is_ok_and(|claims| {
                claims
                    .iter()
                    .any(|c| c.ended_at.is_none() && c.session_id == id)
            })
    }) {
        "claim"
    } else if id == doc.author_session_id {
        "author"
    } else if review::assigned_review_recipient(state, doc).as_deref() == Some(id.as_str()) {
        "assignment"
    } else {
        "parent"
    };
    let projected = serde_json::to_value(super::session_response_with_live_activity(
        state,
        session.clone(),
    ))
    .ok()?;
    let activity = if session.is_stopped() {
        "stopped"
    } else {
        projected["activity_state"].as_str().unwrap_or("idle")
    };
    Some(
        json!({"session_id":id,"name":super::claims::session_info(&session).name,"via":via,"state":activity,
        "turns":if matches!(session.provider.as_str(),"claude"|"codex-fork") {Some(session.turns_completed)} else {None},
        "context_percent":session.context_used_percentage,"task_completed_at":session.agent_task_completed_at}),
    )
}
fn doc_hold(state: &AppState, doc: &OwnerDoc) -> Result<Value, ApiError> {
    Ok(match doc.pr_number {
        Some(pr) => super::claims::work_claim_store(state)
            .merge_hold(&doc.repo, pr)?
            .map(|h| h.projection())
            .unwrap_or(Value::Null),
        None => Value::Null,
    })
}
async fn change_doc_hold(
    state: Arc<AppState>,
    doc: &OwnerDoc,
    release: bool,
) -> Result<Value, ApiError> {
    let pr = doc
        .pr_number
        .ok_or_else(|| bad_request("This doc has no PR"))?;
    super::merge_holds::change(
        state,
        super::merge_holds::HoldRequest {
            repo: doc.repo.clone(),
            pr,
            reason: None,
            requester_session_id: None,
        },
        release,
        false,
    )
    .await
}

/// `GET /docs/{id}/head?sha=`: what the banners need. `pr_head_blob_differs`
/// compares the file at the PR head with the viewed revision (`?sha=`), or
/// with the latest publish without one.
async fn doc_head_response(
    state: &Arc<AppState>,
    doc: &OwnerDoc,
    viewed_sha: Option<&str>,
) -> Result<Response, ApiError> {
    let publishes = owner_doc_store(state).publishes(&doc.id)?;
    let latest = publishes
        .last()
        .ok_or(ApiError::NotFound("Doc has no published revision"))?;
    let viewed_sha = viewed_sha.map(|sha| sha.trim().to_ascii_lowercase());
    let viewed_sha = match viewed_sha.filter(|sha| !sha.is_empty()) {
        Some(sha) if is_full_commit_sha(&sha) => sha,
        Some(_) => return Err(bad_request("sha must be a full 40-character commit SHA")),
        None => latest.commit_sha.clone(),
    };
    let mut response = json!({
        "agent": doc_agent(state,doc),
        "merge_hold": doc_hold(state,doc)?,
        "pr_number": doc.pr_number,
        "pr_url": doc.pr_number.map(|pr|format!("https://github.com/{}/pull/{pr}",doc.repo)),
        "revisions": revision_entries(doc,&publishes),
        "latest_published_sha": latest.commit_sha,
        "latest_reader_path": doc_readable_path(&doc.repo, &doc.path, &latest.commit_sha),
        "pr_head_sha": null,
        "pr_head_blob_sha": null,
        "pr_head_blob_differs": false,
        "pr_head_reader_path": null,
        "pr_state": null,
        "review_submission": review::review_submission_json(state, &doc.id)?,
        "undelivered_review": review::undelivered_review_json(state, &doc.id)?,
    });
    match doc_pull_request_async(state, doc, false, false).await {
        None => {}
        Some(Err(error)) => {
            response["pr_state"] = json!("unknown");
            response["pr_error"] = json!(error);
        }
        Some(Ok(pr)) => {
            response["pr_state"] = json!(pr.state);
            response["pr_head_sha"] = json!(pr.head_sha);
            if is_full_commit_sha(&pr.head_sha) {
                response["pr_head_reader_path"] =
                    json!(doc_readable_path(&doc.repo, &doc.path, &pr.head_sha));
                // A head without the file (deleted on the branch) has nothing to show.
                if let Ok(head_bytes) = load_doc_bytes_async(state, doc, &pr.head_sha).await {
                    let head_blob = git_blob_sha(&head_bytes);
                    let viewed_blob = match publishes.iter().find(|p| p.commit_sha == viewed_sha) {
                        Some(publish) => Some(publish.blob_sha.clone()),
                        None => load_doc_bytes_async(state, doc, &viewed_sha)
                            .await
                            .ok()
                            .map(|bytes| git_blob_sha(&bytes)),
                    };
                    response["pr_head_blob_differs"] =
                        json!(viewed_blob.as_deref() != Some(head_blob.as_str()));
                    response["pr_head_blob_sha"] = json!(head_blob);
                }
            }
        }
    }
    Ok(Json(response).into_response())
}

async fn raw_doc_response(
    state: &Arc<AppState>,
    doc: &OwnerDoc,
    commit_sha: &str,
) -> Result<Response, ApiError> {
    let bytes = load_doc_bytes_async(state, doc, commit_sha).await?;
    let file_name = doc
        .path
        .rsplit('/')
        .next()
        .unwrap_or("doc")
        .replace(['"', '\\'], "_");
    Ok((
        StatusCode::OK,
        [
            (CONTENT_TYPE, "text/plain; charset=utf-8".to_owned()),
            (CACHE_CONTROL, "private, no-cache".to_owned()),
            (
                CONTENT_DISPOSITION,
                format!("inline; filename=\"{file_name}\""),
            ),
            (
                axum::http::header::X_CONTENT_TYPE_OPTIONS,
                "nosniff".to_owned(),
            ),
        ],
        Body::from(bytes),
    )
        .into_response())
}

/// The id sub-route a GET or POST names, when `first` is a stored doc id and
/// `rest` is one of that method's actions. Anything else is a readable name.
fn id_subroute(
    state: &AppState,
    first: &str,
    rest: &str,
    actions: &[&str],
) -> Result<Option<OwnerDoc>, ApiError> {
    if !is_owner_doc_id(first) || !actions.contains(&rest) {
        return Ok(None);
    }
    Ok(owner_doc_store(state).get(first)?)
}

/// `GET /docs/{a}/{*rest}`: the internal id routes (`/docs/{id}/view`,
/// `/docs/{id}/raw`) or the readable reader `/docs/<repo-name>/<path>`.
///
/// The readable form renders the pinned `?version=` (a commit SHA prefix
/// matching one of the doc's publishes), or the latest publish without one,
/// in place: it never redirects, so the address bar keeps the readable URL.
/// `?format=json` returns the doc's metadata instead, which is how `sm doc`
/// resolves a readable name.
pub(super) async fn get_owner_doc_subpath(
    State(state): State<Arc<AppState>>,
    Path((first, rest)): Path<(String, String)>,
    Query(query): Query<DocSubpathQuery>,
    request: Request,
) -> Result<Response, ApiError> {
    if rest == "ask-target" {
        return super::ask::target(state, first, request).await;
    }
    if is_owner_doc_id(&first) && rest == "shares" {
        return shares::list(state, first, request).await;
    }
    if is_owner_doc_id(&first) && rest == "ask-items" {
        return super::ask::items(state, first, request).await;
    }
    // The JSON endpoints also take the page's doc token; pages never do.
    if let Some(doc) = id_subroute(
        &state,
        &first,
        &rest,
        &["head", "drafts", "reopen-target", "review-replies"],
    )? {
        if !doc_token_presented(&state, request.headers(), &doc.id) {
            ensure_owner_page_read_allowed(&state, &request)?;
        }
        return if rest == "reopen-target" {
            let cached = state
                .owner_doc_reopen_cache
                .lock()
                .unwrap()
                .get(&doc.id)
                .filter(|(at, _)| at.elapsed() < Duration::from_secs(30))
                .map(|(_, v)| v.clone());
            let value = if let Some(value) = cached {
                value
            } else {
                let value = match reopen::target(&state, &doc).await {
                    Ok(t) => t,
                    Err(ApiError::Status { detail, .. }) => {
                        json!({"kind":"refused","reason":detail})
                    }
                    Err(e) => return Err(e),
                };
                state
                    .owner_doc_reopen_cache
                    .lock()
                    .unwrap()
                    .insert(doc.id.clone(), (std::time::Instant::now(), value.clone()));
                value
            };
            Ok(Json(value).into_response())
        } else if rest == "head" {
            doc_head_response(&state, &doc, query.sha.as_deref()).await
        } else if rest == "review-replies" {
            review_replies::reader_threads_response(&state, doc).await
        } else {
            Ok(Json(json!({ "drafts": owner_doc_store(&state).drafts(&doc.id)? })).into_response())
        };
    }
    if let Err(error) = ensure_owner_page_read_allowed(&state, &request) {
        // A doc's file cookie opens the files beside it, and nothing else.
        return match doc_file_response(&state, &first, &rest, request.headers(), false).await? {
            Some(response) => Ok(response),
            None => Err(error),
        };
    }
    if let Some(doc) = id_subroute(&state, &first, &rest, &["view", "raw"])? {
        let commit_sha = id_route_commit(&state, &doc, query.sha.as_deref())?;
        return if rest == "raw" {
            raw_doc_response(&state, &doc, &commit_sha).await
        } else {
            view_doc_response(
                &state,
                &doc,
                &commit_sha,
                web::wants_shell(&state, &request),
            )
            .await
        };
    }
    let version = query
        .version
        .as_deref()
        .map(str::trim)
        .filter(|version| !version.is_empty());
    let resolved = match owner_doc_store(&state).resolve_readable(&first, &rest, version)? {
        Ok(resolved) => resolved,
        // The unpublished-changes banner links to the PR head by version.
        Err(ReadableDocError::VersionNotFound) => {
            match readable_pr_head(&state, &first, &rest, version).await? {
                Some(resolved) => resolved,
                None => return Err(readable_not_found(ReadableDocError::VersionNotFound)),
            }
        }
        Err(ReadableDocError::NotFound) => {
            return match doc_file_response(&state, &first, &rest, request.headers(), true).await? {
                Some(response) => Ok(response),
                None => Err(readable_not_found(ReadableDocError::NotFound)),
            };
        }
        Err(error) => return Err(readable_not_found(error)),
    };
    let (doc, commit_sha) = resolved;
    if query.format.as_deref() == Some("json") {
        return doc_metadata_response(&state, &doc, request.headers(), Some(&commit_sha));
    }
    match query.format.as_deref() {
        Some("raw") => raw_doc_response(&state, &doc, &commit_sha).await,
        Some("markdown") => {
            let bytes = load_doc_bytes_async(&state, &doc, &commit_sha).await?;
            let bytes = if crate::doc_markdown::is_html(&doc.path) {
                crate::doc_markdown::convert(
                    std::str::from_utf8(&bytes).map_err(|error| bad_request(error.to_string()))?,
                )?
                .into_bytes()
            } else {
                bytes
            };
            Ok((
                [
                    (CONTENT_TYPE, "text/markdown; charset=utf-8"),
                    (CACHE_CONTROL, "private, no-cache"),
                ],
                bytes,
            )
                .into_response())
        }
        _ => {
            view_doc_response(
                &state,
                &doc,
                &commit_sha,
                web::wants_shell(&state, &request),
            )
            .await
        }
    }
}

fn readable_not_found(error: ReadableDocError) -> ApiError {
    ApiError::Status {
        status: StatusCode::NOT_FOUND,
        detail: error.detail().to_owned(),
    }
}

/// A `?version=` that matches no publish may name a PR doc's current head,
/// which is how the reader shows changes the agent pushed but hasn't
/// republished. Once the head moves on, that link is a 404 like any other
/// unknown version.
async fn readable_pr_head(
    state: &Arc<AppState>,
    name: &str,
    path: &str,
    version: Option<&str>,
) -> Result<Option<(OwnerDoc, String)>, ApiError> {
    let Some(version) = version
        .map(str::to_ascii_lowercase)
        .filter(|version| is_doc_version(version))
    else {
        return Ok(None);
    };
    for doc in owner_doc_store(state).pr_docs_named(name, path)? {
        if let Some(Ok(pr)) = doc_pull_request_async(state, &doc, false, false).await {
            if is_full_commit_sha(&pr.head_sha) && pr.head_sha.starts_with(&version) {
                return Ok(Some((doc, pr.head_sha)));
            }
        }
    }
    Ok(None)
}

/// Normal CLI/app write auth, or the doc's own token.
fn ensure_doc_write_allowed(
    state: &AppState,
    headers: &HeaderMap,
    peer_addr: SocketAddr,
    doc_id: &str,
    rest: &str,
) -> Result<(), ApiError> {
    if !doc_token_presented(state, headers, doc_id) {
        ensure_session_allowed_from_parts(
            &state.config,
            headers,
            Some(peer_addr),
            &format!("/docs/{doc_id}/{rest}"),
        )?;
    }
    ensure_core_writes_enabled(state)
}

pub(super) fn parse_json_body<T: serde::de::DeserializeOwned>(body: &Bytes) -> Result<T, ApiError> {
    serde_json::from_slice(if body.is_empty() { b"{}" } else { body })
        .map_err(|error| bad_request(format!("invalid JSON body: {error}")))
}

/// `POST /docs/{id}/retract|withdraw-review|drafts|review`.
pub(super) async fn post_owner_doc_subpath(
    State(state): State<Arc<AppState>>,
    Path((doc_id, rest)): Path<(String, String)>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    if rest == "ask" {
        return super::ask::send(state, doc_id, peer_addr, headers, body).await;
    }
    if is_owner_doc_id(&doc_id) && (rest == "shares" || rest.starts_with("shares/")) {
        return shares::post(state, doc_id, &rest, peer_addr, headers, body).await;
    }
    if !matches!(
        rest.as_str(),
        "retract"
            | "withdraw-review"
            | "drafts"
            | "review"
            | "dismiss-review"
            | "assign"
            | "merge-hold"
            | "agent/retire"
    ) {
        ensure_session_allowed_from_parts(
            &state.config,
            &headers,
            Some(peer_addr),
            &format!("/docs/{doc_id}/{rest}"),
        )?;
        return Err(ApiError::NotFound("Not found"));
    }
    if rest == "retract" {
        ensure_session_allowed_from_parts(
            &state.config,
            &headers,
            Some(peer_addr),
            &format!("/docs/{doc_id}/{rest}"),
        )?;
        ensure_core_writes_enabled(&state)?;
        find_doc(&state, &doc_id)?;
        let store = owner_doc_store(&state);
        store.retract(&doc_id)?;
        // Its shares ended: take their emails out of the Cloudflare policy.
        state.doc_share_sync.run_soon();
        // A retracted doc's review request leaves the board's Needs you.
        super::board::request_recompute(&state);
        let summary = store
            .summary(&doc_id)?
            .ok_or(ApiError::NotFound("Doc not found"))?;
        return Ok(Json(summary_json(&state.config, &summary, &headers)?).into_response());
    }
    if rest == "withdraw-review" {
        // The agent's side of No review needed (sm#2531): its author was
        // answered elsewhere, such as in chat, so nothing waits on the owner.
        ensure_session_allowed_from_parts(
            &state.config,
            &headers,
            Some(peer_addr),
            &format!("/docs/{doc_id}/{rest}"),
        )?;
        ensure_core_writes_enabled(&state)?;
        let doc = find_doc(&state, &doc_id)?;
        dismiss_review(&state, &doc).await?;
        let summary = owner_doc_store(&state)
            .summary(&doc_id)?
            .ok_or(ApiError::NotFound("Doc not found"))?;
        return Ok(Json(summary_json(&state.config, &summary, &headers)?).into_response());
    }
    ensure_doc_write_allowed(&state, &headers, peer_addr, &doc_id, &rest)?;
    let doc = find_doc(&state, &doc_id)?;
    if rest == "merge-hold" {
        return Ok(Json(change_doc_hold(state.clone(), &doc, false).await?).into_response());
    }
    if rest == "agent/retire" {
        let payload: Value = parse_json_body(&body)?;
        let id = payload["session_id"]
            .as_str()
            .ok_or_else(|| bad_request("session_id is required"))?;
        if review_wake_recipient(&state, &doc).as_deref() != Some(id) {
            return Err(ApiError::Status {
                status: StatusCode::CONFLICT,
                detail: "The doc's agent changed; reload".into(),
            });
        }
        let payload = serde_json::from_value(json!({"requester_session_id":null}))?;
        return Ok(super::retire_session_after_auth(
            state,
            id.to_owned(),
            peer_addr,
            headers,
            payload,
            None,
            super::RetireCleanupPolicy {
                allow_no_wait: false,
                wait: super::worktrees::RETIRE_CLEANUP_WAIT,
            },
        )
        .await?
        .into_response());
    }
    if rest == "drafts" {
        // Drafts don't change under a review being submitted.
        let _guard = state.owner_doc_review_lock.lock().await;
        return create_draft(&state, &doc, parse_json_body(&body)?)
            .map(|draft| Json(draft).into_response());
    }
    if rest == "dismiss-review" {
        dismiss_review(&state, &doc).await?;
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    if rest == "assign" {
        let assigned = review::assign_review(&state, &doc, parse_json_body(&body)?).await?;
        return Ok((StatusCode::CREATED, Json(assigned)).into_response());
    }
    review::submit_owner_doc_review(&state, &doc, parse_json_body(&body)?)
        .await
        .map(|(status, review)| (status, Json(review)).into_response())
}

/// `PATCH /docs/{id}/drafts/{draft_id}`: edit a draft's text, or move it to
/// another revision (`sha` and `line`) whose text still holds its quote
/// (sm#2652).
pub(super) async fn patch_owner_doc_subpath(
    State(state): State<Arc<AppState>>,
    Path((doc_id, rest)): Path<(String, String)>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    ensure_doc_write_allowed(&state, &headers, peer_addr, &doc_id, &rest)?;
    let draft_id = draft_subroute(&rest)?;
    let doc = find_doc(&state, &doc_id)?;
    let payload: UpdateDraftRequest = parse_json_body(&body)?;
    let text = payload
        .body
        .as_deref()
        .map(validated_draft_body)
        .transpose()?;
    let target = payload
        .sha
        .as_deref()
        .map(|sha| sha.trim().to_ascii_lowercase());
    if text.is_none() && target.is_none() {
        return Err(bad_request(
            "Send a new body, or a sha to move the draft to",
        ));
    }
    if target
        .as_deref()
        .is_some_and(|sha| !is_full_commit_sha(sha))
    {
        return Err(bad_request("sha must be a full 40-character commit SHA"));
    }
    if payload.line.is_some_and(|line| line < 1) {
        return Err(bad_request("line must be positive"));
    }
    let _guard = state.owner_doc_review_lock.lock().await;
    let store = owner_doc_store(&state);
    let drafts = store.drafts(&doc.id)?;
    let existing = drafts
        .iter()
        .find(|draft| draft.id == draft_id)
        .ok_or(ApiError::NotFound("Draft not found"))?;
    ensure_drafts_unfrozen(&state, &doc, &existing.commit_sha)?;
    if let Some(sha) = target.as_deref().filter(|sha| *sha != existing.commit_sha) {
        ensure_drafts_unfrozen(&state, &doc, sha)?;
        if drafts
            .iter()
            .filter(|draft| draft.commit_sha == sha)
            .count()
            >= MAX_DRAFTS_PER_REVISION
        {
            return Err(bad_request(format!(
                "A review holds at most {MAX_DRAFTS_PER_REVISION} comments; submit these first"
            )));
        }
    }
    if let Some(sha) = target.as_deref() {
        store.move_draft(&doc.id, draft_id, sha, payload.line)?;
    }
    let draft = match text {
        Some(text) => store.update_draft(&doc.id, draft_id, &text)?,
        None => store.draft(&doc.id, draft_id)?,
    }
    .ok_or(ApiError::NotFound("Draft not found"))?;
    Ok(Json(serde_json::to_value(draft)?))
}

/// `DELETE /docs/{id}/drafts/{draft_id}` and `/docs/{id}/review/{submission_id}`.
pub(super) async fn delete_owner_doc_subpath(
    State(state): State<Arc<AppState>>,
    Path((doc_id, rest)): Path<(String, String)>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    ensure_doc_write_allowed(&state, &headers, peer_addr, &doc_id, &rest)?;
    if rest == "merge-hold" {
        let doc = find_doc(&state, &doc_id)?;
        return Ok(Json(change_doc_hold(state, &doc, true).await?));
    }
    // Discard on a review that failed to post (sm#2554): its drafts stay.
    if let Some(submission_id) = rest.strip_prefix("review/") {
        let doc = find_doc(&state, &doc_id)?;
        let _guard = state.owner_doc_review_lock.lock().await;
        let store = owner_doc_store(&state);
        // A pending review sm could not delete would block every later
        // review of the PR: remove it from GitHub before forgetting it.
        let stale = store
            .review(submission_id)?
            .filter(|review| review.doc_id == doc.id && review.status == "failed")
            .and_then(|review| review.pending_review_node_id);
        if let Some(node_id) = stale {
            let source = state.owner_doc_source.clone();
            tokio::task::spawn_blocking(move || source.delete_pending_review(&node_id))
                .await
                .map_err(|error| anyhow::anyhow!("pending review delete task failed: {error}"))?
                .map_err(|error| {
                    github_failure(format!(
                        "GitHub still holds this review's unfinished draft and sm could not remove it: {error}. Try again."
                    ))
                })?;
        }
        if !store.discard_review(&doc.id, submission_id)? {
            return Err(ApiError::NotFound("No failed review with that id"));
        }
        return Ok(Json(
            json!({ "deleted": true, "submission_id": submission_id }),
        ));
    }
    let draft_id = draft_subroute(&rest)?;
    let doc = find_doc(&state, &doc_id)?;
    let _guard = state.owner_doc_review_lock.lock().await;
    let store = owner_doc_store(&state);
    let existing = store
        .drafts(&doc.id)?
        .into_iter()
        .find(|draft| draft.id == draft_id)
        .ok_or(ApiError::NotFound("Draft not found"))?;
    ensure_drafts_unfrozen(&state, &doc, &existing.commit_sha)?;
    if !store.delete_draft(&doc.id, draft_id)? {
        return Err(ApiError::NotFound("Draft not found"));
    }
    Ok(Json(json!({ "deleted": true, "id": draft_id })))
}

/// No review needed (sm#1580): clears an open review request. Sends
/// nothing to the agent.
async fn dismiss_review(state: &AppState, doc: &OwnerDoc) -> Result<(), ApiError> {
    let _guard = state.owner_doc_review_lock.lock().await;
    let store = owner_doc_store(state);
    let requested = store
        .summary(&doc.id)?
        .is_some_and(|summary| summary.state == OwnerDocState::ReviewRequested);
    if !requested || !store.dismiss_review(&doc.id)? {
        return Err(ApiError::Status {
            status: StatusCode::CONFLICT,
            detail: "No review is requested on this doc".to_owned(),
        });
    }
    super::board::request_recompute(state);
    Ok(())
}

/// A revision's drafts are frozen while a submission of it is unfinished:
/// the retry posts them, and GitHub may already hold their text.
fn ensure_drafts_unfrozen(state: &AppState, doc: &OwnerDoc, sha: &str) -> Result<(), ApiError> {
    if owner_doc_store(state)
        .unfinished_review(&doc.id, sha)?
        .is_some()
    {
        return Err(ApiError::Status {
            status: StatusCode::CONFLICT,
            detail: "A review of this revision is still being submitted; submit again to finish it before changing its drafts".to_owned(),
        });
    }
    Ok(())
}

fn draft_subroute(rest: &str) -> Result<&str, ApiError> {
    rest.strip_prefix("drafts/")
        .filter(|id| !id.is_empty() && !id.contains('/'))
        .ok_or(ApiError::NotFound("Not found"))
}

/// Draft and quote size caps: far above any real comment, well under
/// GitHub's 65536-character comment limit once quoted.
const MAX_DRAFT_BODY: usize = 20_000;
pub(super) const MAX_DRAFT_QUOTE: usize = 20_000;
/// Drafts per revision: one review carries at most this many comments, which
/// is the page size reconciliation reads back from GitHub (`comments(first:)`).
pub(super) const MAX_DRAFTS_PER_REVISION: usize = 100;

pub(super) fn validated_draft_body(body: &str) -> Result<String, ApiError> {
    let body = body.trim();
    if body.is_empty() {
        return Err(bad_request("A comment needs some text"));
    }
    if body.chars().count() > MAX_DRAFT_BODY {
        return Err(bad_request(format!(
            "Comments are limited to {MAX_DRAFT_BODY} characters"
        )));
    }
    Ok(body.to_owned())
}

#[derive(Debug, Deserialize)]
struct CreateDraftRequest {
    sha: String,
    #[serde(default)]
    line: Option<i64>,
    #[serde(default)]
    quote: String,
    body: String,
}

#[derive(Debug, Deserialize)]
struct UpdateDraftRequest {
    #[serde(default)]
    body: Option<String>,
    /// Moves the draft to this revision, anchored at `line` there.
    #[serde(default)]
    sha: Option<String>,
    #[serde(default)]
    line: Option<i64>,
}

fn create_draft(
    state: &AppState,
    doc: &OwnerDoc,
    payload: CreateDraftRequest,
) -> Result<Value, ApiError> {
    let sha = payload.sha.trim().to_ascii_lowercase();
    if !is_full_commit_sha(&sha) {
        return Err(bad_request("sha must be a full 40-character commit SHA"));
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
    let body = validated_draft_body(&payload.body)?;
    ensure_drafts_unfrozen(state, doc, &sha)?;
    let store = owner_doc_store(state);
    let on_revision = store
        .drafts(&doc.id)?
        .iter()
        .filter(|draft| draft.commit_sha == sha)
        .count();
    if on_revision >= MAX_DRAFTS_PER_REVISION {
        return Err(bad_request(format!(
            "A review holds at most {MAX_DRAFTS_PER_REVISION} comments; submit these first"
        )));
    }
    let draft = store.create_draft(&doc.id, &sha, payload.line, quote, &body)?;
    Ok(serde_json::to_value(draft)?)
}

/// Every sync pass: a review request ends, as though dismissed, once the
/// doc's PR is merged or closed. The author has moved on, so it no longer
/// waits on the owner, who can still review through Open PR and submit
/// (sm#1641). Publishing `--review` on a merged or closed PR is refused, so
/// the PR closed after the request.
pub(super) fn end_closed_pr_review_requests(state: &AppState) -> anyhow::Result<()> {
    let store = owner_doc_store(state);
    for summary in store.summaries(None, false)? {
        let (OwnerDocState::ReviewRequested, Some(pr)) = (summary.state, summary.doc.pr_number)
        else {
            continue;
        };
        match state.owner_doc_source.pull_request(&summary.doc.repo, pr) {
            Ok(pull) if !pull.is_open() => {
                // A submit in flight settles the request itself; else the
                // next pass. Taken after the `gh` call so no submit waits on it.
                let Ok(_guard) = state.owner_doc_review_lock.try_lock() else {
                    continue;
                };
                // A publish during the lookup may have moved the doc to a new PR.
                let still_requested = store.summary(&summary.doc.id)?.is_some_and(|now| {
                    now.state == OwnerDocState::ReviewRequested
                        && now.doc.pr_number == summary.doc.pr_number
                        && now.publish_count == summary.publish_count
                });
                if still_requested && store.dismiss_review(&summary.doc.id)? {
                    super::board::request_recompute(state);
                }
            }
            Ok(_) => {}
            Err(error) => eprintln!(
                "doc review sync of {}#{pr} failed: {error}",
                summary.doc.repo
            ),
        }
    }
    Ok(())
}

/// Docs for the obligations projection: stored data only, never `gh`.
pub(super) fn obligation_doc_summaries(state: &AppState) -> Result<Vec<OwnerDocSummary>, ApiError> {
    Ok(owner_doc_store(state).summaries(None, false)?)
}

pub(super) fn obligation_doc_entry(summary: &OwnerDocSummary, browser_base: Option<&str>) -> Value {
    let mut entry = json!({
        "id": summary.doc.id,
        "title": summary.doc.title,
        "state": summary.state,
        "repo": summary.doc.repo,
        "path": summary.doc.path,
        "pr_number": summary.doc.pr_number,
        "latest_commit_sha": summary.latest_commit_sha,
        "published_at": summary.published_at,
        "name": doc_name(&summary.doc.repo, &summary.doc.path),
        "reader_path": doc_reader_path(summary),
        "review_undelivered": summary.review_undelivered,
        "shared_with": summary.shared_with,
    });
    if let Some(base) = browser_base {
        entry["browser_url"] = json!(format!("{base}{}", doc_reader_path(summary)));
    }
    entry
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct PrSource {
        calls: AtomicUsize,
        result: Mutex<Result<DocPullRequest, String>>,
    }

    impl OwnerDocSource for PrSource {
        fn fetch_doc(&self, _: &str, _: &str, _: &str) -> Result<Vec<u8>, DocFetchError> {
            Ok(b"# Decision memo\n\nBuy.\n".to_vec())
        }

        fn fetch_doc_with_blob_sha(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(Vec<u8>, String), DocFetchError> {
            let bytes = self.fetch_doc("", "", "")?;
            let blob = git_blob_sha(&bytes);
            Ok((bytes, blob))
        }

        fn pull_request(&self, _: &str, _: i64) -> Result<DocPullRequest, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.result.lock().unwrap().clone()
        }
    }

    #[tokio::test]
    async fn doc_pr_cache_modes_keep_head_and_submit_fresh() {
        let dir = std::env::temp_dir().join(format!(
            "sm-doc-pr-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = AppConfig::default();
        config.paths.state_file = dir.join("sessions.json").display().to_string();
        config.sm_send.db_path = dir.join("queue.db").display().to_string();
        config.rust_core.fixture_writes_enabled = true;
        let open = DocPullRequest {
            node_id: "PR_12".into(),
            state: "open".into(),
            head_sha: "a".repeat(40),
            url: "https://github.com/acme/widgets/pull/12".into(),
        };
        let merged = DocPullRequest {
            state: "merged".into(),
            ..open.clone()
        };
        let source = Arc::new(PrSource {
            calls: AtomicUsize::new(0),
            result: Mutex::new(Ok(merged.clone())),
        });
        let state = Arc::new(AppState::new(config).with_owner_doc_source(source.clone()));
        let commit_sha = "a".repeat(40);
        let doc = owner_doc_store(&state)
            .publish(
                PublishOwnerDoc {
                    repo: "acme/widgets".into(),
                    path: "specs/memo.md".into(),
                    pr_number: Some(12),
                    session_id: "agent001".into(),
                    session_name: None,
                    title: "Decision memo".into(),
                    note: None,
                    commit_sha: commit_sha.clone(),
                    blob_sha: git_blob_sha(b"# Decision memo\n\nBuy.\n"),
                    review_requested: false,
                    checkout_root: None,
                },
                |_| true,
            )
            .unwrap()
            .doc;
        let key = ("acme/widgets".to_owned(), 12);
        let stale = || (Instant::now() - Duration::from_secs(31), open.clone());

        // Switch off: the normal 30-second rule refreshes a stale entry.
        state
            .owner_doc_pr_cache
            .lock()
            .unwrap()
            .insert(key.clone(), stale());
        let page = view_doc_response_with_cache_mode(&state, &doc, &commit_sha, false, false)
            .await
            .unwrap();
        let html = axum::body::to_bytes(page.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&html).contains("\"prState\":\"merged\""));
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);

        // Switch on: drawing the page uses the stale state without GitHub.
        state
            .owner_doc_pr_cache
            .lock()
            .unwrap()
            .insert(key.clone(), stale());
        let page = view_doc_response_with_cache_mode(&state, &doc, &commit_sha, false, true)
            .await
            .unwrap();
        let html = axum::body::to_bytes(page.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&html).contains("\"prState\":\"open\""));
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);

        // An empty cache still calls GitHub and saves the result.
        state.owner_doc_pr_cache.lock().unwrap().clear();
        let page = view_doc_response_with_cache_mode(&state, &doc, &commit_sha, false, true)
            .await
            .unwrap();
        let html = axum::body::to_bytes(page.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&html).contains("\"prState\":\"merged\""));
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            state
                .owner_doc_pr_cache
                .lock()
                .unwrap()
                .get(&key)
                .unwrap()
                .1,
            merged
        );

        // Errors are not cached, so the next page view retries.
        state.owner_doc_pr_cache.lock().unwrap().clear();
        *source.result.lock().unwrap() = Err("GitHub unavailable".into());
        for expected in [3, 4] {
            let page = view_doc_response_with_cache_mode(&state, &doc, &commit_sha, false, true)
                .await
                .unwrap();
            let html = axum::body::to_bytes(page.into_body(), usize::MAX)
                .await
                .unwrap();
            assert!(String::from_utf8_lossy(&html).contains("\"prState\":\"unknown\""));
            assert_eq!(source.calls.load(Ordering::SeqCst), expected);
            assert!(!state.owner_doc_pr_cache.lock().unwrap().contains_key(&key));
        }

        // The head check expires a stale entry; submit bypasses even a fresh one.
        *source.result.lock().unwrap() = Ok(merged.clone());
        state
            .owner_doc_pr_cache
            .lock()
            .unwrap()
            .insert(key.clone(), stale());
        let head = doc_head_response(&state, &doc, None).await.unwrap();
        let bytes = axum::body::to_bytes(head.into_body(), usize::MAX)
            .await
            .unwrap();
        let head: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(head["pr_state"], "merged");
        assert_eq!(source.calls.load(Ordering::SeqCst), 5);
        assert_eq!(doc_pull_request(&state, &key.0, 12, true), Ok(merged));
        assert_eq!(source.calls.load(Ordering::SeqCst), 6);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn contents_endpoint_encodes_path_segments() {
        assert_eq!(
            contents_endpoint("acme/widgets", "docs/my memo#1.md", &"a".repeat(40)).unwrap(),
            format!(
                "repos/acme/widgets/contents/docs/my%20memo%231.md?ref={}",
                "a".repeat(40)
            )
        );
    }

    #[test]
    fn gh_404_maps_to_not_found() {
        assert!(matches!(
            DocFetchError::from_gh("gh: Not Found (HTTP 404)".into()),
            DocFetchError::NotFound(_)
        ));
        assert!(matches!(
            DocFetchError::from_gh("HTTP 502".into()),
            DocFetchError::Other(_)
        ));
    }

    #[test]
    fn browser_url_needs_an_enabled_browser_hostname() {
        let mut config = AppConfig::default();
        config.cloudflare_access.browser.hostname = Some("sm.example.com".to_owned());
        assert_eq!(doc_browser_base_url(&config), None);
        config.cloudflare_access.browser.enabled = true;
        assert_eq!(
            doc_browser_base_url(&config).as_deref(),
            Some("https://sm.example.com")
        );
        config.cloudflare_access.browser.hostname = Some("  ".to_owned());
        assert_eq!(doc_browser_base_url(&config), None);
    }

    #[test]
    fn doc_tokens_cover_one_doc_and_expire() {
        let mut config = AppConfig::default();
        assert_eq!(issue_doc_token(&config, "d0c00001"), None);
        config.google_auth.session_cookie_secret = Some("cookie-secret".to_owned());
        let token = issue_doc_token(&config, "d0c00001").unwrap();
        assert!(token.starts_with("smdt_d0c00001."), "{token}");
        assert!(doc_token_valid(&config, "d0c00001", &token));
        // Another doc, a forged doc id, garbage, an expired token.
        assert!(!doc_token_valid(&config, "d0c00002", &token));
        let forged = token.replacen("d0c00001", "d0c00002", 1);
        assert!(!doc_token_valid(&config, "d0c00002", &forged));
        assert!(!doc_token_valid(
            &config,
            "d0c00001",
            "smdt_d0c00001.9999999999.AAAA"
        ));
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let expired =
            issue_doc_token_at(&config, "d0c00001", now - DOC_TOKEN_TTL_SECONDS - 1).unwrap();
        assert!(!doc_token_valid(&config, "d0c00001", &expired));
        // A rotated secret invalidates every token.
        config.google_auth.session_cookie_secret = Some("rotated".to_owned());
        assert!(!doc_token_valid(&config, "d0c00001", &token));
    }

    #[test]
    fn reader_url_uses_the_callers_host() {
        let path = || "/docs/widgets/memo.md?version=aaaaaaaaaaaa".to_owned();
        let mut headers = HeaderMap::new();
        assert_eq!(doc_reader_url(&headers, path()), path());
        headers.insert(HOST, "127.0.0.1:8420".parse().unwrap());
        assert_eq!(
            doc_reader_url(&headers, path()),
            format!("http://127.0.0.1:8420{}", path())
        );
        headers.insert("x-forwarded-proto", "https".parse().unwrap());
        assert_eq!(
            doc_reader_url(&headers, path()),
            format!("https://127.0.0.1:8420{}", path())
        );
    }

    #[tokio::test]
    async fn republish_updates_author_from_stopped_author_or_for_live_pr_claimant() {
        let dir = std::env::temp_dir().join(format!(
            "sm-doc-republish-author-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let state_file = dir.join("sessions.json");
        std::fs::write(
            &state_file,
            json!({"sessions": [
                {"id": "tsurugi2", "name": "tsurugi-h2", "friendly_name": "tsurugi-h2",
                 "provider": "agy", "working_dir": dir, "tmux_session": "tsurugi2",
                 "status": "idle", "created_at": "2026-12-07T00:00:00Z",
                 "last_activity": "2026-12-07T00:00:00Z"},
                {"id": "tsurugi3", "name": "tsurugi-h3", "friendly_name": "tsurugi-h3",
                 "provider": "agy", "working_dir": dir, "tmux_session": "tsurugi3",
                 "status": "stopped", "stopped_at": "2026-12-07T00:01:00Z",
                 "created_at": "2026-12-07T00:00:30Z",
                 "last_activity": "2026-12-07T00:00:30Z"},
                {"id": "stopped2", "name": "stopped-other", "friendly_name": "stopped-other",
                 "provider": "agy", "working_dir": dir, "tmux_session": "stopped2",
                 "status": "stopped", "stopped_at": "2026-12-07T00:01:00Z",
                 "created_at": "2026-12-07T00:00:30Z",
                 "last_activity": "2026-12-07T00:00:30Z"},
                {"id": "livehold", "name": "live-holder", "friendly_name": "live-holder",
                 "provider": "agy", "working_dir": dir, "tmux_session": "livehold",
                 "status": "idle", "created_at": "2026-12-07T00:00:00Z",
                 "last_activity": "2026-12-07T00:00:00Z"},
                {"id": "bystandr", "name": "live-bystander", "friendly_name": "live-bystander",
                 "provider": "agy", "working_dir": dir, "tmux_session": "bystandr",
                 "status": "idle", "created_at": "2026-12-07T00:00:00Z",
                 "last_activity": "2026-12-07T00:00:00Z"}
            ]})
            .to_string(),
        )
        .unwrap();
        let mut config = AppConfig::default();
        config.paths.state_file = state_file.display().to_string();
        config.sm_send.db_path = dir.join("queue.db").display().to_string();
        config.rust_core.fixture_writes_enabled = true;
        config.rust_core.runtime_enabled = false;
        let pr = DocPullRequest {
            node_id: "PR_2964".into(),
            state: "open".into(),
            head_sha: "b".repeat(40),
            url: "https://github.com/acme/widgets/pull/2964".into(),
        };
        let source = Arc::new(PrSource {
            calls: AtomicUsize::new(0),
            result: Mutex::new(Ok(pr)),
        });
        let state = Arc::new(AppState::new(config).with_owner_doc_source(source));
        let store = owner_doc_store(&state);
        // Simulate a failed deferred handoff that left authorship on stopped tsurugi-h3.
        let initial = store
            .publish(
                PublishOwnerDoc {
                    repo: "acme/widgets".into(),
                    path: "docs/working/2950_lineage_review.html".into(),
                    pr_number: Some(2964),
                    session_id: "tsurugi3".into(),
                    session_name: Some("tsurugi-h3".into()),
                    title: "Lineage review".into(),
                    note: None,
                    commit_sha: "a".repeat(40),
                    blob_sha: git_blob_sha(b"# Decision memo\n\nBuy.\n"),
                    review_requested: true,
                    checkout_root: None,
                },
                |_| true,
            )
            .unwrap()
            .doc;
        let post = |session_id: &str, commit_sha: String, review: bool| {
            let state = state.clone();
            let session_id = session_id.to_owned();
            async move {
                let peer: SocketAddr = "127.0.0.1:41234".parse().unwrap();
                publish_owner_doc(
                    State(state),
                    ConnectInfo(peer),
                    HeaderMap::new(),
                    Json(PublishOwnerDocRequest {
                        repo: "acme/widgets".into(),
                        path: "docs/working/2950_lineage_review.html".into(),
                        commit_sha,
                        session_id,
                        pr_number: Some(2964),
                        title: Some("Lineage review".into()),
                        note: None,
                        review,
                        checkout_root: None,
                    }),
                )
                .await
                .unwrap()
                .0
            }
        };

        // Another stopped session republishing does not churn authorship away from a stopped author.
        let kept_stopped = post("stopped2", "1".repeat(40), false).await;
        assert_eq!(kept_stopped["author_session_id"], "tsurugi3");

        // Live tsurugi-h2 republishing with --review takes over from stopped tsurugi-h3.
        let taken = post("tsurugi2", "b".repeat(40), true).await;
        assert_eq!(taken["id"], initial.id);
        assert_eq!(taken["author_session_id"], "tsurugi2");
        assert_eq!(taken["author_session_name"], "tsurugi-h2");
        assert_eq!(taken["state"], "review_requested");

        // Obligations attribute the pending owner_review wait to tsurugi-h2,
        // and review_wake_recipient routes the review wake to tsurugi-h2.
        let obligations = super::session_obligations(&state).unwrap();
        let h2 = obligations["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["session_id"] == "tsurugi2")
            .unwrap();
        assert!(h2["waiting_on"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["kind"] == "owner_review" && item["id"] == initial.id));
        let updated_doc = store.get(&initial.id).unwrap().unwrap();
        assert_eq!(
            review::review_wake_recipient(&state, &updated_doc).as_deref(),
            Some("tsurugi2")
        );

        // Another live session that does NOT hold the PR keeps live author tsurugi-h2.
        let kept_live = post("bystandr", "c".repeat(40), false).await;
        assert_eq!(kept_live["author_session_id"], "tsurugi2");

        // When live-holder takes over the PR claim (ending tsurugi-h2's claim)
        // and republishes, authorship moves to live-holder.
        let claims_store = super::claims::work_claim_store(&state);
        let dir_sessions = super::claims::session_directory(&state).unwrap();
        let gh = crate::work_claims::GhItem {
            kind: crate::work_claims::WorkKind::Pr,
            title: "Lineage review".into(),
            state: "open".into(),
            state_reason: None,
            is_draft: false,
            url: "https://github.com/acme/widgets/pull/2964".into(),
            head_ref: None,
            head_sha: Some("d".repeat(40)),
            closed_at: None,
            merged_at: None,
            closing_refs: None,
        };
        let take_result = claims_store
            .claim_explicit(
                &crate::work_claims::ClaimRequest {
                    repo: "acme/widgets".into(),
                    number: 2964,
                    kind: crate::work_claims::WorkKind::Pr,
                    claimant: dir_sessions.get("livehold").unwrap().clone(),
                    source: crate::work_claims::ClaimSource::Explicit,
                    take: true,
                    worktree_path: None,
                    branch: None,
                    tickets: Vec::new(),
                    reserve: false,
                },
                Ok(BTreeMap::from([(
                    2964,
                    crate::work_claims::ItemFetch::Found(Box::new(gh)),
                )])),
                &dir_sessions,
            )
            .unwrap();
        assert!(matches!(
            take_result.outcome,
            crate::work_claims::ClaimOutcome::Claimed { .. }
        ));
        let moved_to_pr_holder = post("livehold", "d".repeat(40), true).await;
        assert_eq!(moved_to_pr_holder["author_session_id"], "livehold");
        assert_eq!(moved_to_pr_holder["author_session_name"], "live-holder");

        std::fs::remove_dir_all(dir).unwrap();
    }
}

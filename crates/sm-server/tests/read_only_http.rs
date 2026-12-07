use axum::{
    body::{to_bytes, Body},
    extract::ConnectInfo,
    http::{HeaderMap, Request, StatusCode},
};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine as _,
};
use futures_util::{future::join, StreamExt as _};
use hmac::{Hmac, Mac};
use nix::fcntl::{Flock, FlockArg};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use sha2::Sha256;
use sm_server::btw::BtwStore;
use sm_server::config::RustShadowConfig;
use sm_server::queue::{CreateQueueJob, QueueAdmissionPolicy, RetainedQueueStore};
use sm_server::{
    config::{
        AppArtifactsConfig, AppConfig, BugReportsConfig, CodexEventsConfig, CodexForkLaunchConfig,
        CodexObservabilityConfig, CodexRequestsConfig, CodexRolloutConfig, EmailConfig,
        ExternalAccessConfig, GoogleAuthConfig, MobileTerminalConfig,
        MobileTerminalDeviceKeyConfig, MobileTerminalUserConfig, NodeConfig, PathsConfig,
        ProviderLaunchConfig, QueueRunnerConfig, QueueRunnerProcessesConfig, QueueRunnerTypeConfig,
        RustCoreConfig, SmSendConfig, ToolLoggingConfig, UsageAccountConfig,
    },
    http::{
        router, AppState, DocFetchError, DocPullRequest, DocReviewComment, DocReviewOnGitHub,
        DocReviewReply, GitHubPullRequestState, GitHubReviewComment, GitHubReviewMatch,
        GitHubReviewPoster, OwnerDocSource, ReviewRetryPolicy, SubmittedDocReview,
    },
    owner_docs::{git_blob_sha, OwnerDocStore, OwnerDocVerdict},
    runtime::TmuxRuntime,
    sessions::{SendCoreInputRequest, SessionStore},
    usage_burn::{BurnWindowSample, UsageBurnStore},
    usage_identity::{AccountIdentity, Provider, UsageIdentityStore},
};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::UnixListener;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::{
    collections::VecDeque,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tower::ServiceExt;

async fn get_json(app: axum::Router, uri: &str) -> (StatusCode, Value) {
    let (status, _headers, body) = get_response(app, uri).await;
    (status, serde_json::from_slice(&body).unwrap())
}

async fn get_response(app: axum::Router, uri: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = app
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, headers, body.to_vec())
}

async fn post_json(app: axum::Router, uri: &str, payload: Value) -> (StatusCode, Value) {
    json_request_with_headers_and_peer(
        app,
        "POST",
        uri,
        payload,
        &[],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await
}

async fn post_json_with_headers_and_peer(
    app: axum::Router,
    uri: &str,
    payload: Value,
    headers: &[(&str, &str)],
    peer_addr: Option<SocketAddr>,
) -> (StatusCode, Value) {
    json_request_with_headers_and_peer(app, "POST", uri, payload, headers, peer_addr).await
}

async fn put_json(app: axum::Router, uri: &str, payload: Value) -> (StatusCode, Value) {
    json_request_with_headers_and_peer(
        app,
        "PUT",
        uri,
        payload,
        &[],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await
}

async fn patch_json(app: axum::Router, uri: &str, payload: Value) -> (StatusCode, Value) {
    json_request_with_headers_and_peer(
        app,
        "PATCH",
        uri,
        payload,
        &[],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await
}

async fn delete_json(app: axum::Router, uri: &str, payload: Value) -> (StatusCode, Value) {
    json_request_with_headers_and_peer(
        app,
        "DELETE",
        uri,
        payload,
        &[],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await
}

async fn wait_for_queue_job_state(app: axum::Router, job_id: &str, states: &[&str]) -> Value {
    let mut last = Value::Null;
    // Generous deadline: a loaded machine can take many seconds to spawn a job.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        let (status, payload) = get_json(app.clone(), &format!("/queue-jobs/{job_id}")).await;
        assert_eq!(status, StatusCode::OK);
        if payload["state"]
            .as_str()
            .is_some_and(|state| states.contains(&state))
        {
            return payload;
        }
        last = payload;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!(
        "queue job {job_id} did not reach one of {states:?}; last state={} holding_reason={}",
        last["state"], last["holding_reason"]
    );
}

/// Queue job script that blocks until the test creates `gate` in the job's cwd,
/// so a job stays running for exactly as long as the test needs.
fn gated_script(gate: &str, body: &str) -> String {
    format!("while [ ! -e {gate} ]; do sleep 0.05; done; {body}")
}

fn release_gate(working_dir: &Path, gate: &str) {
    fs::write(working_dir.join(gate), "").unwrap();
}

fn queued_message_texts(db_path: &PathBuf, target_session_id: &str) -> Vec<String> {
    let mut last_texts = Vec::new();
    let mut stable_reads = 0;
    for attempt in 0..50 {
        if let Ok(conn) = Connection::open(db_path) {
            if let Ok(mut statement) = conn.prepare(
                "SELECT text FROM message_queue WHERE target_session_id = ?1 ORDER BY queued_at, id",
            ) {
                let texts = statement
                    .query_map([target_session_id], |row| row.get::<_, String>(0))
                    .unwrap()
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap();
                if texts == last_texts {
                    stable_reads += 1;
                } else {
                    stable_reads = 0;
                    last_texts = texts;
                }
                if (!last_texts.is_empty() && stable_reads >= 2) || attempt == 49 {
                    return last_texts;
                }
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    last_texts
}

fn session_credential_hash(credential: &str) -> String {
    Sha256::digest(credential.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn set_fixture_session_credential(state_file: &PathBuf, session_id: &str, credential: &str) {
    let mut state: Value = serde_json::from_str(&fs::read_to_string(state_file).unwrap()).unwrap();
    let session = state["sessions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|session| session["id"] == session_id)
        .unwrap_or_else(|| panic!("fixture session {session_id} not found"));
    session["session_credential_sha256"] = json!(session_credential_hash(credential));
    fs::write(state_file, serde_json::to_vec_pretty(&state).unwrap()).unwrap();
}

async fn post_retire_as_parent(
    app: axum::Router,
    session_id: &str,
    requester_session_id: &str,
    credential: &str,
) -> (StatusCode, Value) {
    post_json_with_headers_and_peer(
        app,
        &format!("/sessions/{session_id}/retire"),
        json!({ "requester_session_id": requester_session_id }),
        &[("X-SM-Session-Credential", credential)],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await
}

fn queue_job_completion_notified_at(queue_state_dir: &Path, job_id: &str) -> Option<String> {
    for attempt in 0..50 {
        let conn = Connection::open(queue_state_dir.join("queue_runner.db")).unwrap();
        let completion_notified_at = conn
            .query_row(
                "SELECT completion_notified_at FROM queue_jobs WHERE id = ?1",
                [job_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .unwrap();
        if completion_notified_at.is_some() || attempt == 49 {
            return completion_notified_at;
        }
        thread::sleep(Duration::from_millis(50));
    }
    None
}

/// One recorded review post: repo, PR number, and optional steer text.
type ReviewPostCall = (String, i64, Option<String>);

#[derive(Debug, Clone)]
struct StubGitHubReviewPoster {
    result: Arc<Mutex<Result<GitHubReviewComment, String>>>,
    calls: Arc<Mutex<Vec<ReviewPostCall>>>,
    fresh_reviews: Arc<Mutex<VecDeque<GitHubReviewMatch>>>,
    current_head_sha: Arc<Mutex<String>>,
    closed_pr_state: Arc<Mutex<Option<String>>>,
    head_after_post: Arc<Mutex<Option<String>>>,
    pickup_detected: Arc<Mutex<bool>>,
    // Codex "Something went wrong" comment, reported while the number of
    // posted `@codex review` comments is at most `failing_through_post`.
    // Reviews are withheld until that many posts have failed.
    review_failure: Arc<Mutex<Option<(GitHubReviewMatch, usize)>>>,
    // When set, a post records its call and then blocks until released.
    post_release: Arc<Mutex<Option<mpsc::Receiver<()>>>>,
}

impl StubGitHubReviewPoster {
    fn successful() -> Self {
        Self {
            result: Arc::new(Mutex::new(Ok(GitHubReviewComment {
                comment_id: Some(4701290334),
                comment_url: Some(
                    "https://github.com/rajeshgoli/session-manager/pull/967#issuecomment-4701290334"
                        .to_owned(),
                ),
                posted_at: test_now_rfc3339(),
            }))),
            calls: Arc::new(Mutex::new(Vec::new())),
            fresh_reviews: Arc::new(Mutex::new(VecDeque::new())),
            current_head_sha: Arc::new(Mutex::new(
                "1111111111111111111111111111111111111111".to_owned(),
            )),
            closed_pr_state: Arc::new(Mutex::new(None)),
            head_after_post: Arc::new(Mutex::new(None)),
            pickup_detected: Arc::new(Mutex::new(false)),
            review_failure: Arc::new(Mutex::new(None)),
            post_release: Arc::new(Mutex::new(None)),
        }
    }

    fn failing(message: &str) -> Self {
        Self {
            result: Arc::new(Mutex::new(Err(message.to_owned()))),
            calls: Arc::new(Mutex::new(Vec::new())),
            fresh_reviews: Arc::new(Mutex::new(VecDeque::new())),
            current_head_sha: Arc::new(Mutex::new(
                "1111111111111111111111111111111111111111".to_owned(),
            )),
            closed_pr_state: Arc::new(Mutex::new(None)),
            head_after_post: Arc::new(Mutex::new(None)),
            pickup_detected: Arc::new(Mutex::new(false)),
            review_failure: Arc::new(Mutex::new(None)),
            post_release: Arc::new(Mutex::new(None)),
        }
    }

    fn calls(&self) -> Vec<(String, i64, Option<String>)> {
        self.calls.lock().unwrap().clone()
    }

    fn with_fresh_review(self, review_match: GitHubReviewMatch) -> Self {
        self.fresh_reviews.lock().unwrap().push_back(review_match);
        self
    }

    fn set_current_head(&self, head_sha: &str) {
        *self.current_head_sha.lock().unwrap() = head_sha.to_owned();
    }

    fn set_closed_pr_state(&self, state: &str) {
        *self.closed_pr_state.lock().unwrap() = Some(state.to_owned());
    }

    fn set_head_after_post(&self, head_sha: &str) {
        *self.head_after_post.lock().unwrap() = Some(head_sha.to_owned());
    }

    fn set_pickup_detected(&self, detected: bool) {
        *self.pickup_detected.lock().unwrap() = detected;
    }

    fn push_fresh_review(&self, review_match: GitHubReviewMatch) {
        self.fresh_reviews.lock().unwrap().push_back(review_match);
    }

    fn set_review_failure(&self, failure: GitHubReviewMatch, failing_through_post: usize) {
        *self.review_failure.lock().unwrap() = Some((failure, failing_through_post));
    }

    fn hold_posts(&self) -> mpsc::Sender<()> {
        let (release, held) = mpsc::channel();
        *self.post_release.lock().unwrap() = Some(held);
        release
    }

    fn active_review_failure(&self) -> Option<GitHubReviewMatch> {
        let posts = self.calls.lock().unwrap().len();
        self.review_failure
            .lock()
            .unwrap()
            .clone()
            .filter(|(_, failing_through_post)| posts <= *failing_through_post)
            .map(|(failure, _)| failure)
    }
}

impl GitHubReviewPoster for StubGitHubReviewPoster {
    fn post_initial_review_request(
        &self,
        repo: &str,
        pr_number: i64,
        steer: Option<&str>,
    ) -> Result<GitHubReviewComment, String> {
        self.calls
            .lock()
            .unwrap()
            .push((repo.to_owned(), pr_number, steer.map(ToOwned::to_owned)));
        if let Some(held) = self.post_release.lock().unwrap().take() {
            let _ = held.recv();
        }
        if let Some(head_sha) = self.head_after_post.lock().unwrap().take() {
            *self.current_head_sha.lock().unwrap() = head_sha;
        }
        self.result.lock().unwrap().clone()
    }

    fn current_open_pr_head(&self, _repo: &str, _pr_number: i64) -> Result<String, String> {
        Ok(self.current_head_sha.lock().unwrap().clone())
    }

    fn detect_codex_pickup(&self, _repo: &str, _comment_id: i64) -> Result<bool, String> {
        Ok(*self.pickup_detected.lock().unwrap())
    }

    fn current_pr_state(
        &self,
        _repo: &str,
        _pr_number: i64,
    ) -> Result<GitHubPullRequestState, String> {
        if let Some(state) = self.closed_pr_state.lock().unwrap().clone() {
            return Ok(GitHubPullRequestState::Closed { state });
        }
        Ok(GitHubPullRequestState::Open {
            head_sha: self.current_head_sha.lock().unwrap().clone(),
        })
    }

    fn find_fresh_codex_review_or_comment(
        &self,
        _repo: &str,
        _pr_number: i64,
        _since: &str,
        requested_head_sha: &str,
        request_comment_id: Option<i64>,
    ) -> Result<Option<GitHubReviewMatch>, String> {
        if self.active_review_failure().is_some() {
            return Ok(None);
        }
        let mut fresh_reviews = self.fresh_reviews.lock().unwrap();
        let position = fresh_reviews.iter().position(|review_match| {
            review_match.head_sha.as_deref() == Some(requested_head_sha)
                && review_match.id.as_ref().and_then(Value::as_i64) != request_comment_id
        });
        Ok(position.and_then(|position| {
            if fresh_reviews.len() > 1 {
                fresh_reviews.remove(position)
            } else {
                fresh_reviews.get(position).cloned()
            }
        }))
    }

    fn find_fresh_codex_review(
        &self,
        _repo: &str,
        _pr_number: i64,
        _since: &str,
    ) -> Result<Option<GitHubReviewMatch>, String> {
        let mut fresh_reviews = self.fresh_reviews.lock().unwrap();
        if let Some(position) = fresh_reviews
            .iter()
            .position(|review_match| review_match.source == "review")
        {
            if fresh_reviews.len() > 1 {
                Ok(fresh_reviews.remove(position))
            } else {
                Ok(fresh_reviews.front().cloned())
            }
        } else {
            Ok(None)
        }
    }

    fn find_codex_review_failure(
        &self,
        _repo: &str,
        _pr_number: i64,
        _since: &str,
        _request_comment_id: Option<i64>,
    ) -> Result<Option<GitHubReviewMatch>, String> {
        Ok(self.active_review_failure())
    }
}

fn codex_review_failure_comment() -> GitHubReviewMatch {
    GitHubReviewMatch {
        source: "failure".to_owned(),
        created_at: "2026-06-14T02:31:00Z".to_owned(),
        id: Some(json!(4701300001_i64)),
        url: Some(
            "https://github.com/rajeshgoli/session-manager/pull/971#issuecomment-4701300001"
                .to_owned(),
        ),
        head_sha: None,
    }
}

fn codex_review_quota_comment() -> GitHubReviewMatch {
    GitHubReviewMatch {
        source: "quota".to_owned(),
        created_at: test_now_rfc3339(),
        id: Some(json!(4701300099_i64)),
        url: Some(
            "https://github.com/rajeshgoli/session-manager/pull/971#issuecomment-4701300099"
                .to_owned(),
        ),
        head_sha: None,
    }
}

fn queue_job_text_column(queue_state_dir: &Path, job_id: &str, column: &str) -> String {
    assert!(matches!(
        column,
        "exit_code_path" | "log_path" | "wrapper_path"
    ));
    let conn = Connection::open(queue_state_dir.join("queue_runner.db")).unwrap();
    conn.query_row(
        &format!("SELECT {column} FROM queue_jobs WHERE id = ?1"),
        [job_id],
        |row| row.get::<_, String>(0),
    )
    .unwrap()
}

fn set_queue_job_text_column_null(queue_state_dir: &Path, job_id: &str, column: &str) {
    assert!(matches!(column, "wrapper_path" | "log_path"));
    let conn = Connection::open(queue_state_dir.join("queue_runner.db")).unwrap();
    conn.execute(
        &format!("UPDATE queue_jobs SET {column} = NULL WHERE id = ?1"),
        [job_id],
    )
    .unwrap();
}

fn set_queue_job_holding_reason(queue_state_dir: &Path, job_id: &str, holding_reason: &str) {
    let conn = Connection::open(queue_state_dir.join("queue_runner.db")).unwrap();
    conn.execute(
        "UPDATE queue_jobs SET holding_reason = ?2 WHERE id = ?1",
        (job_id, holding_reason),
    )
    .unwrap();
}

fn mark_queue_job_terminal(
    queue_state_dir: &Path,
    job_id: &str,
    state: &str,
    started_at: &str,
    finished_at: &str,
    exit_code: i64,
) {
    assert!(matches!(
        state,
        "succeeded" | "failed" | "cancelled" | "timed_out"
    ));
    let conn = Connection::open(queue_state_dir.join("queue_runner.db")).unwrap();
    conn.execute(
        r#"
        UPDATE queue_jobs
        SET state = ?2,
            started_at = ?3,
            finished_at = ?4,
            exit_code = ?5,
            holding_reason = NULL
        WHERE id = ?1
        "#,
        (job_id, state, started_at, finished_at, exit_code),
    )
    .unwrap();
}

fn mark_queue_job_running(
    queue_state_dir: &Path,
    job_id: &str,
    started_at: &str,
    pid: i64,
    process_group_id: i64,
) {
    mark_queue_job_running_with_holding(
        queue_state_dir,
        job_id,
        started_at,
        pid,
        process_group_id,
        None,
    );
}

fn mark_queue_job_running_with_holding(
    queue_state_dir: &Path,
    job_id: &str,
    started_at: &str,
    pid: i64,
    process_group_id: i64,
    holding_reason: Option<&str>,
) {
    let conn = Connection::open(queue_state_dir.join("queue_runner.db")).unwrap();
    conn.execute(
        r#"
        UPDATE queue_jobs
        SET state = 'running',
            started_at = ?2,
            pid = ?3,
            process_group_id = ?4,
            holding_reason = ?5
        WHERE id = ?1
        "#,
        (job_id, started_at, pid, process_group_id, holding_reason),
    )
    .unwrap();
}

fn test_now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap()
}

fn queue_runtime_test_app(
    state_file: &Path,
    queue_state_dir: &Path,
    message_queue_db: &Path,
    runtime_enabled: bool,
    fixture_writes_enabled: bool,
) -> axum::Router {
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 0,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: message_queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.runtime_enabled = runtime_enabled;
    config.rust_core.fixture_writes_enabled = fixture_writes_enabled;
    router(AppState::new(config))
}

async fn create_pending_queue_job(
    app: axum::Router,
    working_dir: &Path,
    label: &str,
    script: &str,
    timeout_seconds: i64,
) -> String {
    create_pending_queue_job_of_type(app, working_dir, "tests", label, script, timeout_seconds)
        .await
}

async fn create_pending_queue_job_of_type(
    app: axum::Router,
    working_dir: &Path,
    job_type: &str,
    label: &str,
    script: &str,
    timeout_seconds: i64,
) -> String {
    let mut request = json!({
        "type": job_type,
        "label": label,
        "script": script,
        "cwd": working_dir.display().to_string(),
        "notify_target": "run12345",
        "requester_session_id": "run12345",
        "timeout_seconds": timeout_seconds
    });
    if job_type == "perf" {
        request["cpu_percent"] = json!(100);
        request["gpu_percent"] = json!(0);
        request["memory_bytes"] = json!(4_i64 * 1024 * 1024 * 1024);
    }
    let (status, payload) = post_json(app, "/queue-jobs", request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["state"], "pending");
    payload["id"].as_str().unwrap().to_owned()
}

async fn json_request_with_headers_and_peer(
    app: axum::Router,
    method: &str,
    uri: &str,
    payload: Value,
    headers: &[(&str, &str)],
    peer_addr: Option<SocketAddr>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let mut request = builder
        .body(Body::from(serde_json::to_vec(&payload).unwrap()))
        .unwrap();
    if let Some(peer_addr) = peer_addr {
        request.extensions_mut().insert(ConnectInfo(peer_addr));
    }
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

async fn post_multipart_with_host_and_peer(
    app: axum::Router,
    uri: &str,
    host: &str,
    body: Vec<u8>,
    boundary: &str,
    headers: &[(&str, String)],
    peer_addr: Option<SocketAddr>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .header("host", host)
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        );
    for (name, value) in headers {
        builder = builder.header(*name, value);
    }
    let mut request = builder.body(Body::from(body)).unwrap();
    if let Some(peer_addr) = peer_addr {
        request.extensions_mut().insert(ConnectInfo(peer_addr));
    }
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, headers, body.to_vec())
}

fn multipart_app_upload(
    boundary: &str,
    file_bytes: &[u8],
    version_code: Option<&str>,
    version_name: Option<&str>,
) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"app-debug.apk\"\r\nContent-Type: application/vnd.android.package-archive\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(file_bytes);
    body.extend_from_slice(b"\r\n");
    if let Some(version_code) = version_code {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"version_code\"\r\n\r\n{version_code}\r\n"
            )
            .as_bytes(),
        );
    }
    if let Some(version_name) = version_name {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"version_name\"\r\n\r\n{version_name}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

async fn get_json_with_host(app: axum::Router, uri: &str, host: &str) -> (StatusCode, Value) {
    get_json_with_host_and_peer(app, uri, host, None).await
}

async fn get_json_with_host_and_headers(
    app: axum::Router,
    uri: &str,
    host: &str,
    headers: &[(&str, String)],
) -> (StatusCode, Value) {
    let mut builder = Request::builder().uri(uri).header("host", host);
    for (name, value) in headers {
        builder = builder.header(*name, value);
    }
    let response = app
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

async fn get_json_with_host_and_peer(
    app: axum::Router,
    uri: &str,
    host: &str,
    peer_addr: Option<SocketAddr>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .uri(uri)
        .header("host", host)
        .body(Body::empty())
        .unwrap();
    if let Some(peer_addr) = peer_addr {
        request.extensions_mut().insert(ConnectInfo(peer_addr));
    }
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

#[tokio::test]
async fn health_matches_python_basic_shape() {
    let app = router(AppState::new(AppConfig::default()));

    let (status, payload) = get_json(app, "/health").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload, json!({ "status": "healthy" }));
}

#[tokio::test]
async fn detailed_health_has_required_top_level_fields() {
    let app = router(AppState::new(AppConfig::default()));

    let (status, payload) = get_json(app, "/health/detailed").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "healthy");
    assert!(payload["checks"].is_object());
    assert!(payload["resources"].is_object());
    assert!(payload["timestamp"].is_string());
}

#[tokio::test]
async fn what_request_is_durably_accepted_and_pollable() {
    let state_file = write_session_fixture();
    let mut config = config_with_state_file_and_queue(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, accepted) = post_json(
        app.clone(),
        "/sessions/run12345/what",
        json!({
            "prompt": "Summarize current work",
            "delivery_mode": "poll"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(accepted["target_session_id"], "run12345");
    assert_eq!(accepted["target_provider"], "claude");
    assert_eq!(accepted["target_friendly_name"], "Runner Native");
    assert_eq!(accepted["delivery_mode"], "poll");
    let request_id = accepted["request_id"].as_str().unwrap();

    let (status, record) = get_json(app, &format!("/btw-requests/{request_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(record["request_id"], request_id);
}

#[tokio::test]
async fn what_request_rejects_unsafe_prompt_and_stopped_target() {
    let state_file = write_session_fixture();
    let mut state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let stopped = state["sessions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|session| session["id"] == "stop1234")
        .unwrap();
    stopped["status"] = json!("idle");
    stopped["completion_status"] = json!("killed");
    fs::write(&state_file, state.to_string()).unwrap();
    let mut config = config_with_state_file_and_queue(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/run12345/what",
        json!({ "prompt": "one\ntwo", "delivery_mode": "poll" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(payload["detail"].as_str().unwrap().contains("single line"));

    let (status, payload) = post_json(
        app,
        "/sessions/stop1234/what",
        json!({ "delivery_mode": "poll" }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(payload["detail"], "Target session is not live");
}

#[tokio::test]
async fn session_teardown_fails_requested_what_and_marks_response_undeliverable() {
    let state_file = write_session_fixture();
    let queue_db = queue_db_path_for_state_file(&state_file);
    let mut config = config_with_state_file_and_queue(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));
    let store = BtwStore::new(queue_db).unwrap();
    let request = store
        .create(Some("run12345"), "oldstate", "claude", "session", "summary")
        .unwrap();

    let (status, payload) = post_json(app, "/sessions/run12345/retire", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "retired");
    let request = store.get(&request.request_id).unwrap().unwrap();
    assert_eq!(request.status, "failed");
    assert!(request.response_undeliverable_at.is_some());
    assert!(store.list_recoverable().unwrap().is_empty());
}

#[tokio::test]
async fn legacy_kill_route_preserves_deployed_client_response() {
    let state_file = write_session_fixture();
    let mut config = config_with_state_file_and_queue(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, payload) = post_json(app, "/sessions/run12345/kill", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "killed");
}

#[tokio::test]
async fn nodes_list_defaults_to_implicit_primary_node() {
    let app = router(AppState::new(AppConfig::default()));

    let (status, payload) = get_json(app, "/nodes").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["default"], "primary");
    assert_eq!(
        payload["nodes"],
        json!([
            {
                "id": "primary",
                "primary": true,
                "ssh": null,
                "api_url": null,
                "hook_base_url": null,
                "projects_root": null,
                "log_dir": null,
                "codex_fork_node_agent": false
            }
        ])
    );
}

#[tokio::test]
async fn nodes_list_preserves_configured_metadata_and_redacts_secrets() {
    let config_path = unique_temp_path();
    let local_env_path = unique_temp_path();
    fs::write(
        &config_path,
        r#"
nodes:
  default: macbook
  restore_inventory_cache_seconds: 42
  registry:
    macbook:
      ssh: macbook.local
      ssh_proxy_command: "cloudflared access ssh --hostname macbook.example.com"
      control_path: "~/Library/Caches/sm/macbook.sock"
      api_url: "http://macbook.local:8420"
      hook_base_url: "https://macbook.example.com/hooks"
      hook_secret: "secret-hook-value"
      node_token: "secret-node-token"
      projects_root: "/Users/rajesh/projects"
      log_dir: "/tmp/sm-node"
    worker:
      ssh: " worker.example.com "
    empty-value: "not a mapping"
"#,
    )
    .unwrap();
    let config =
        AppConfig::load_from_path_with_local_env(&config_path, Some(&local_env_path)).unwrap();
    let app = router(AppState::new(config));

    let (status, payload) = get_json(app, "/nodes").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["default"], "macbook");
    let nodes = payload["nodes"].as_array().unwrap();
    let ids = nodes
        .iter()
        .map(|entry| entry["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(ids, vec!["empty-value", "macbook", "primary", "worker"]);

    let macbook = nodes.iter().find(|entry| entry["id"] == "macbook").unwrap();
    assert_eq!(macbook["primary"], false);
    assert_eq!(macbook["ssh"], "macbook.local");
    assert_eq!(macbook["api_url"], "http://macbook.local:8420");
    assert_eq!(
        macbook["hook_base_url"],
        "https://macbook.example.com/hooks"
    );
    assert_eq!(macbook["projects_root"], "/Users/rajesh/projects");
    assert_eq!(macbook["log_dir"], "/tmp/sm-node");
    assert_eq!(macbook["codex_fork_node_agent"], false);

    let worker = nodes.iter().find(|entry| entry["id"] == "worker").unwrap();
    assert_eq!(worker["ssh"], "worker.example.com");

    let empty_value = nodes
        .iter()
        .find(|entry| entry["id"] == "empty-value")
        .unwrap();
    assert_eq!(empty_value["ssh"], Value::Null);
    assert_eq!(empty_value["api_url"], Value::Null);

    let serialized = payload.to_string();
    assert!(!serialized.contains("secret-hook-value"));
    assert!(!serialized.contains("secret-node-token"));
    assert!(!serialized.contains("cloudflared access ssh"));
    assert!(!serialized.contains("macbook.sock"));
}

#[tokio::test]
async fn nodes_list_falls_back_to_primary_when_default_is_unknown() {
    let config_path = unique_temp_path();
    let local_env_path = unique_temp_path();
    fs::write(
        &config_path,
        r#"
nodes:
  default: missing-node
  registry:
    remote:
      ssh: remote.example.com
"#,
    )
    .unwrap();
    let config =
        AppConfig::load_from_path_with_local_env(&config_path, Some(&local_env_path)).unwrap();
    let app = router(AppState::new(config));

    let (status, payload) = get_json(app, "/nodes").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["default"], "primary");
    let ids = payload["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(ids, vec!["primary", "remote"]);
}

#[tokio::test]
async fn node_ping_preserves_primary_unknown_and_remote_error_contracts() {
    let config_path = unique_temp_path();
    let local_env_path = unique_temp_path();
    fs::write(
        &config_path,
        r#"
nodes:
  registry:
    macbook:
      ssh: macbook.local
      node_token: secret-node-token
"#,
    )
    .unwrap();
    let config =
        AppConfig::load_from_path_with_local_env(&config_path, Some(&local_env_path)).unwrap();
    let app = router(AppState::new(config));

    let (status, payload) = post_json(app.clone(), "/nodes/primary/ping", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload,
        json!({
            "node": "primary",
            "ok": true,
            "error": null
        })
    );

    let (status, payload) = post_json(app.clone(), "/nodes/missing/ping", json!({})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload["detail"], "Unknown node: missing");

    let (status, payload) = post_json(app, "/nodes/macbook/ping", json!({})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        payload["detail"],
        "node-agent not connected for node macbook"
    );
    assert!(!payload.to_string().contains("secret-node-token"));
}

#[tokio::test]
async fn node_restore_candidates_project_primary_stopped_sessions() {
    let state_file = write_session_fixture();
    let mut state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let stopped = state["sessions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|session| session["id"] == "stop1234")
        .unwrap();
    stopped["status"] = json!("idle");
    stopped["completion_status"] = json!("killed");
    fs::write(&state_file, state.to_string()).unwrap();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = get_json(app, "/nodes/primary/restore-candidates?refresh=true").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["node"], "primary");
    let sessions = payload["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    let candidate = &sessions[0];
    assert_eq!(candidate["id"], "stop1234");
    assert_eq!(candidate["status"], "stopped");
    assert_eq!(candidate["node"], "primary");
    assert_eq!(candidate["origin_node"], "primary");
    assert_eq!(candidate["source_session_id"], "stop1234");
    assert_eq!(candidate["restore_source"], "server_state");
    assert_eq!(candidate["activity_state"], "stopped");
    assert_eq!(candidate["provider"], "claude");
    assert!(candidate.get("session_credential_sha256").is_none());
}

#[tokio::test]
async fn node_restore_candidates_preserve_unknown_and_remote_errors() {
    let config_path = unique_temp_path();
    let local_env_path = unique_temp_path();
    fs::write(
        &config_path,
        r#"
nodes:
  registry:
    macbook:
      ssh: macbook.local
      node_token: secret-node-token
"#,
    )
    .unwrap();
    let config =
        AppConfig::load_from_path_with_local_env(&config_path, Some(&local_env_path)).unwrap();
    let app = router(AppState::new(config));

    let (status, payload) = get_json(app.clone(), "/nodes/missing/restore-candidates").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload["detail"], "Unknown node: missing");

    let (status, payload) = get_json(app, "/nodes/macbook/restore-candidates").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        payload["detail"],
        "node-agent not connected for node macbook"
    );
    assert!(!payload.to_string().contains("secret-node-token"));
}

#[tokio::test]
async fn node_restore_candidate_restore_round_trips_primary_fixture() {
    let state_file = write_session_fixture();
    let mut state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let stopped = state["sessions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|session| session["id"] == "stop1234")
        .unwrap();
    stopped["status"] = json!("idle");
    stopped["completion_status"] = json!("killed");
    fs::write(&state_file, state.to_string()).unwrap();
    let mut config = config_with_state_file(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, payload) = post_json(
        app.clone(),
        "/nodes/primary/restore-candidates/stop1234/restore",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], "stop1234");
    assert_eq!(payload["status"], "running");
    assert_eq!(payload["stopped_at"], Value::Null);

    let (status, payload) = post_json(
        app.clone(),
        "/nodes/primary/restore-candidates/run12345/restore",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(payload["detail"], "Session is not stopped");

    let (status, payload) = post_json(
        app,
        "/nodes/primary/restore-candidates/missing/restore",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(payload["detail"], "Session not found");
}

#[tokio::test]
async fn obsolete_analytics_summary_is_not_routed() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));
    let (status, _, _) = get_response(app, "/client/analytics/summary").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn client_bug_report_enforces_auth_and_payload_bounds() {
    let state_file = write_session_fixture();
    let bug_db = unique_temp_path();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        bug_reports: BugReportsConfig {
            db_path: bug_db.display().to_string(),
            ..BugReportsConfig::default()
        },
        google_auth: GoogleAuthConfig {
            enabled: true,
            public_host: Some("sm.example.com".to_owned()),
            client_id: Some("web-client-id".to_owned()),
            android_client_id: Some("android-client-id".to_owned()),
            client_secret: Some("web-client-secret".to_owned()),
            redirect_uri: Some("https://sm.example.com/auth/google/callback".to_owned()),
            allowlist_emails: vec!["rajesh@example.com".to_owned()],
            session_cookie_secret: Some("session-cookie-secret".to_owned()),
            ..GoogleAuthConfig::default()
        },
        rust_core: RustCoreConfig {
            fixture_writes_enabled: true,
            ..RustCoreConfig::default()
        },
        ..AppConfig::default()
    }));
    let report = |page_data: Value| json!({"text": "Board is wrong", "client": "android", "page": "Board", "page_data": page_data});

    let (status, payload) = post_json_with_headers_and_peer(
        app.clone(),
        "/client/bug-reports",
        report(json!({})),
        &[("host", "sm.example.com")],
        Some(SocketAddr::from(([203, 0, 113, 10], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(payload["detail"], "Authentication required");

    // Signed in, an oversized report is refused before anything is stored
    // or sent to GitHub.
    let token = device_access_token("session-cookie-secret", "rajesh@example.com", "Rajesh");
    let (status, payload) = post_json_with_headers_and_peer(
        app.clone(),
        "/client/bug-reports",
        report(json!({"blob": "x".repeat(300_001)})),
        &[
            ("host", "sm.example.com"),
            ("authorization", &format!("Bearer {token}")),
        ],
        Some(SocketAddr::from(([203, 0, 113, 10], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(payload["detail"]
        .as_str()
        .unwrap()
        .contains("page_data exceeds"));
    assert!(!bug_db.exists());
}

/// The agent read needs a session: the CLI's local bypass or a sign-in.
#[tokio::test]
async fn bug_agent_route_guard() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        bug_reports: BugReportsConfig {
            db_path: unique_temp_path().display().to_string(),
            ..BugReportsConfig::default()
        },
        google_auth: GoogleAuthConfig {
            enabled: true,
            public_host: Some("sm.example.com".to_owned()),
            client_id: Some("web-client-id".to_owned()),
            android_client_id: Some("android-client-id".to_owned()),
            client_secret: Some("web-client-secret".to_owned()),
            redirect_uri: Some("https://sm.example.com/auth/google/callback".to_owned()),
            allowlist_emails: vec!["rajesh@example.com".to_owned()],
            session_cookie_secret: Some("session-cookie-secret".to_owned()),
            ..GoogleAuthConfig::default()
        },
        ..AppConfig::default()
    }));
    let public = Some(SocketAddr::from(([203, 0, 113, 10], 49152)));
    let token = device_access_token("session-cookie-secret", "rajesh@example.com", "Rajesh");
    for path in ["/bugs/BR-missing", "/bugs/BR-missing/screenshot.png"] {
        let (status, _) = json_request_with_headers_and_peer(
            app.clone(),
            "GET",
            path,
            Value::Null,
            &[("host", "sm.example.com")],
            public,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        let (status, _) = json_request_with_headers_and_peer(
            app.clone(),
            "GET",
            path,
            Value::Null,
            &[
                ("host", "sm.example.com"),
                ("authorization", &format!("Bearer {token}")),
            ],
            public,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn human_lookup_lists_capabilities_without_email_addresses() {
    let state_file = write_session_fixture();
    let bridge_config = write_email_bridge_config(None, None);
    let app = router(AppState::new(config_with_state_file_and_email(
        &state_file,
        &bridge_config,
        false,
    )));

    let (status, payload) = get_json(app.clone(), "/humans").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["humans"][0]["recipient"], "operator");
    assert_eq!(payload["humans"][0]["available_channels"], json!(["email"]));
    assert_eq!(payload["humans"][0]["email_use"], "fallback_only");
    assert!(
        !serde_json::to_string(&payload)
            .unwrap()
            .contains("operator@example.com"),
        "human listing must not expose private email addresses"
    );

    let (status, payload) = get_json(app, "/humans/owner").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["recipient"], "operator");
    assert!(
        !serde_json::to_string(&payload)
            .unwrap()
            .contains("operator@example.com"),
        "human lookup must not expose private email addresses"
    );
}

#[tokio::test]
async fn human_lookup_hides_unsupported_telegram_delivery_in_rust() {
    let state_file = write_session_fixture();
    let bridge_config = write_email_bridge_config(None, None);
    fs::write(
        &bridge_config,
        r#"resend:
  api_key: "test-api-key"
  domain: "example.com"
  reply_address: "reply@example.com"
humans:
  rajesh:
    display_name: "Human operator"
    aliases: ["rajeshgoli"]
    default_channel: "telegram"
    channels:
      telegram:
        enabled: true
        delivery: "sender_session_topic"
      email:
        enabled: true
        address: "operator@example.com"
        use: "fallback_only"
users:
  rajesh:
    email: "operator@example.com"
    name: "Human operator"
email_bridge:
  authorized_senders: ["operator@example.com"]
  webhook_path: "/api/email-inbound"
"#,
    )
    .unwrap();
    let app = router(AppState::new(config_with_state_file_and_email(
        &state_file,
        &bridge_config,
        false,
    )));

    let (status, payload) = get_json(app, "/humans/rajeshgoli").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["recipient"], "rajesh");
    assert_eq!(payload["default_channel"], "email");
    assert_eq!(payload["available_channels"], json!(["email"]));
    assert_eq!(payload["telegram_delivery"], Value::Null);
}

#[tokio::test]
async fn human_lookup_uses_empty_default_when_no_supported_channels_exist() {
    let state_file = write_session_fixture();
    let bridge_config = write_email_bridge_config(None, None);
    fs::write(
        &bridge_config,
        r#"resend:
  api_key: "test-api-key"
  domain: "example.com"
  reply_address: "reply@example.com"
humans:
  rajesh:
    display_name: "Human operator"
    aliases: ["rajeshgoli"]
    default_channel: "telegram"
    channels:
      telegram:
        enabled: true
        delivery: "sender_session_topic"
email_bridge:
  webhook_path: "/api/email-inbound"
"#,
    )
    .unwrap();
    let app = router(AppState::new(config_with_state_file_and_email(
        &state_file,
        &bridge_config,
        false,
    )));

    let (status, payload) = get_json(app, "/humans/rajesh").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["default_channel"], "");
    assert_eq!(payload["available_channels"], json!([]));
    assert_eq!(payload["telegram_delivery"], Value::Null);
}

#[tokio::test]
async fn registered_email_send_posts_resend_payload_with_routing_footer() {
    let (resend_url, request_rx) = spawn_resend_server(200, r#"{"id":"email_123"}"#);
    let state_file = write_session_fixture();
    let bridge_config = write_email_bridge_config(Some(&resend_url), None);
    let app = router(AppState::new(config_with_state_file_and_email(
        &state_file,
        &bridge_config,
        false,
    )));

    let (status, payload) = post_json(
        app,
        "/email/send",
        json!({
            "requester_session_id": "run12345",
            "recipients": ["teammate"],
            "subject": "Status",
            "body_text": "hello from rust"
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["message_id"], "email_123");
    assert_eq!(payload["to"][0]["username"], "teammate");
    assert_eq!(payload["to"][0]["email"], "teammate@example.com");
    let request = request_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(request["path"], "/emails");
    assert_eq!(request["authorization"], "Bearer test-api-key");
    assert_eq!(request["body"]["to"], json!(["teammate@example.com"]));
    assert_eq!(request["body"]["reply_to"], "reply@example.com");
    assert!(request["body"]["text"]
        .as_str()
        .unwrap()
        .contains("SM: Runner Native run12345 claude"));
    assert_eq!(request["body"]["headers"]["X-SM-Session-ID"], "run12345");
}

#[tokio::test]
async fn explicit_human_email_is_required_for_human_recipients() {
    let state_file = write_session_fixture();
    let bridge_config = write_email_bridge_config(None, None);
    let app = router(AppState::new(config_with_state_file_and_email(
        &state_file,
        &bridge_config,
        false,
    )));

    let (status, payload) = post_json(
        app.clone(),
        "/email/send",
        json!({
            "requester_session_id": "run12345",
            "recipients": ["owner"],
            "subject": "Status",
            "body_text": "hello"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(payload["detail"]
        .as_str()
        .unwrap()
        .contains("must use explicit human email delivery"));

    let (resend_url, request_rx) = spawn_resend_server(200, r#"{"id":"human_123"}"#);
    fs::write(&bridge_config, email_bridge_yaml(Some(&resend_url), None)).unwrap();
    let (status, payload) = post_json(
        app,
        "/humans/operator/email",
        json!({
            "requester_session_id": "run12345",
            "text": "human fallback body"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "sent");
    assert_eq!(payload["recipient"], "operator");
    assert_eq!(payload["to"], json!([{ "username": "operator" }]));
    let request = request_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(request["body"]["to"], json!(["operator@example.com"]));
    assert_eq!(request["body"]["subject"], "human fallback body");
}

#[tokio::test]
async fn inbound_email_requires_worker_proof_and_delivers_to_session() {
    let state_file = write_session_fixture();
    let mut state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let stopped = state["sessions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|session| session["id"] == "run12345")
        .unwrap();
    stopped["status"] = json!("idle");
    stopped["completion_status"] = json!("killed");
    stopped["stopped_at"] = json!("2026-06-01T00:02:00");
    fs::write(&state_file, state.to_string()).unwrap();
    let bridge_config = write_email_bridge_config(None, Some("worker-secret"));
    let app = router(AppState::new(config_with_state_file_and_email(
        &state_file,
        &bridge_config,
        true,
    )));

    let (status, payload) = post_json(
        app.clone(),
        "/api/email-inbound",
        json!({
            "from_address": "operator@example.com",
            "body": "reply\n\n--\nSM: Runner run12345 claude"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(payload["detail"], "Invalid email worker secret");

    let (status, payload) = post_json_with_headers_and_peer(
        app.clone(),
        "/api/email-inbound",
        json!({
            "from_address": "intruder@example.com",
            "body": "reply\n\n--\nSM: Runner run12345 claude"
        }),
        &[("x-email-worker-secret", "worker-secret")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(payload["detail"], "Inbound sender is not authorized");

    let (status, payload) = post_json_with_headers_and_peer(
        app.clone(),
        "/api/email-inbound",
        json!({
            "from_address": "operator@example.com",
            "body": "no routing footer"
        }),
        &[("x-email-worker-secret", "worker-secret")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "ignored");
    assert_eq!(payload["reason"], "missing_routing_footer");

    let (status, payload) = post_json_with_headers_and_peer(
        app.clone(),
        "/api/email-inbound",
        json!({
            "from_address": "operator@example.com",
            "raw_email": concat!(
                "Subject: Re: status\r\n",
                "Content-Type: multipart/alternative; boundary=\"sm-reply-boundary\"\r\n",
                "\r\n",
                "--sm-reply-boundary\r\n",
                "Content-Type: text/html; charset=utf-8\r\n",
                "\r\n",
                "<p>html fallback should not be delivered</p>\r\n",
                "--sm-reply-boundary\r\n",
                "Content-Type: text/plain; charset=utf-8\r\n",
                "Content-Transfer-Encoding: quoted-printable\r\n",
                "\r\n",
                "Here=20is=20the=20reply=0A=0A--=0ASM:=20Runner=20run12345=20claude\r\n",
                "--sm-reply-boundary--\r\n",
            )
        }),
        &[("x-email-worker-secret", "worker-secret")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "sent");
    assert_eq!(payload["session_id"], "run12345");
    assert_eq!(payload["restored"], true);
    assert_eq!(payload["delivery_result"], "delivered");

    let (_status, output) = get_json(app.clone(), "/sessions/run12345/output?lines=5").await;
    assert!(output["output"]
        .as_str()
        .unwrap()
        .contains("{sm email from operator@example.com subj: Re: status}\nHere is the reply"));

    let (status, payload) = post_json_with_headers_and_peer(
        app.clone(),
        "/api/email-inbound",
        json!({
            "from_address": "operator@example.com",
            "raw_email": "Subject: Re: parsed fallback\r\n\r\n",
            "body": "Parsed fallback body\n\n--\nSM: Runner run12345 claude"
        }),
        &[("x-email-worker-secret", "worker-secret")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "sent");
    assert_eq!(payload["session_id"], "run12345");

    let (_status, output) = get_json(app, "/sessions/run12345/output?lines=10").await;
    assert!(output["output"].as_str().unwrap().contains(
        "{sm email from operator@example.com subj: Re: parsed fallback}\nParsed fallback body"
    ));
}

/// Mapping the webhook's hostname to the Cloudflare Access browser app must not
/// change how the webhook authenticates: the worker secret, no assertion.
#[tokio::test]
async fn inbound_email_on_browser_access_hostname_still_uses_worker_secret() {
    let state_file = write_session_fixture();
    let bridge_config = write_email_bridge_config(None, Some("worker-secret"));
    let mut config = config_with_state_file_and_email(&state_file, &bridge_config, true);
    config.cloudflare_access.team_domain = Some("team.cloudflareaccess.com".to_owned());
    config.cloudflare_access.browser.enabled = true;
    config.cloudflare_access.browser.hostname = Some("sm.example.com".to_owned());
    config.cloudflare_access.browser.jwt_audience = Some("sm-browser-aud".to_owned());
    config.google_auth = GoogleAuthConfig {
        enabled: true,
        public_host: Some("sm.example.com".to_owned()),
        client_id: Some("web-client-id".to_owned()),
        client_secret: Some("web-client-secret".to_owned()),
        redirect_uri: Some("https://sm.example.com/auth/google/callback".to_owned()),
        allowlist_emails: vec!["operator@example.com".to_owned()],
        session_cookie_secret: Some("session-cookie-secret".to_owned()),
        ..GoogleAuthConfig::default()
    };
    let app = router(AppState::new(config));
    // The tunnel connects from loopback with the public Host header.
    let tunnel_peer = Some(SocketAddr::from(([127, 0, 0, 1], 49152)));

    let (status, payload) = post_json_with_headers_and_peer(
        app.clone(),
        "/api/email-inbound",
        json!({
            "from_address": "operator@example.com",
            "body": "no routing footer"
        }),
        &[("host", "sm.example.com")],
        tunnel_peer,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{payload}");
    assert_eq!(payload["detail"], "Invalid email worker secret");

    let (status, payload) = post_json_with_headers_and_peer(
        app,
        "/api/email-inbound",
        json!({
            "from_address": "operator@example.com",
            "body": "no routing footer"
        }),
        &[
            ("host", "sm.example.com"),
            ("x-email-worker-secret", "worker-secret"),
        ],
        tunnel_peer,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    assert_eq!(payload["status"], "ignored");
    assert_eq!(payload["reason"], "missing_routing_footer");
}

#[tokio::test]
async fn app_artifact_upload_metadata_and_downloads_are_auth_gated() {
    let artifact_root = unique_short_temp_dir("sm-rust-app-artifacts");
    let state_file = unique_temp_path();
    fs::write(&state_file, json!({ "sessions": [] }).to_string()).unwrap();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        app_artifacts: AppArtifactsConfig {
            root_dir: artifact_root.display().to_string(),
        },
        ..AppConfig::default()
    }));
    let boundary = "sm-rust-boundary";
    let body = multipart_app_upload(boundary, b"apk-bytes", Some("7"), Some("0.1.7"));

    let (status, _headers, response_body) = post_multipart_with_host_and_peer(
        app.clone(),
        "/deploy/session-manager-android",
        "localhost",
        body,
        boundary,
        &[],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let payload: Value = serde_json::from_slice(&response_body).unwrap();
    let artifact_hash = Sha256::digest(b"apk-bytes")
        .iter()
        .take(4)
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    assert_eq!(
        payload,
        json!({
            "ok": true,
            "app": "session-manager-android",
            "size_bytes": 9,
            "download_url": "/apps/session-manager-android/latest.apk",
            "artifact_hash": artifact_hash
        })
    );
    let app_dir = artifact_root.join("session-manager-android");
    assert_eq!(fs::read(app_dir.join("latest.apk")).unwrap(), b"apk-bytes");
    assert_eq!(
        fs::read(app_dir.join(format!("{artifact_hash}.apk"))).unwrap(),
        b"apk-bytes"
    );
    let metadata: Value =
        serde_json::from_str(&fs::read_to_string(app_dir.join("meta.json")).unwrap()).unwrap();
    assert_eq!(metadata["artifact_hash"], artifact_hash);
    assert_eq!(metadata["uploaded_by"], "local_bypass");
    assert_eq!(metadata["version_code"], 7);
    assert_eq!(metadata["version_name"], "0.1.7");

    let (status, headers, body) =
        get_response(app.clone(), "/apps/session-manager-android/latest.apk").await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(
        headers
            .get("location")
            .and_then(|value| value.to_str().ok()),
        Some(format!("/apps/session-manager-android/{artifact_hash}.apk").as_str())
    );
    assert_eq!(
        headers
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("no-cache")
    );
    assert!(body.is_empty());

    let (status, headers, body) = get_response(
        app.clone(),
        &format!("/apps/session-manager-android/{artifact_hash}.apk"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"apk-bytes");
    assert_eq!(
        headers
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("public, max-age=31536000, immutable")
    );
    assert_eq!(
        headers
            .get("content-disposition")
            .and_then(|value| value.to_str().ok()),
        Some("attachment; filename=\"session-manager-android.apk\"")
    );

    let (status, metadata_payload) =
        get_json(app.clone(), "/apps/session-manager-android/meta.json").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(metadata_payload["artifact_hash"], artifact_hash);

    let (status, headers, _) = get_response(app, "/apk").await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(
        headers
            .get("location")
            .and_then(|value| value.to_str().ok()),
        Some("/apps/session-manager-android/latest.apk")
    );
    let _ = fs::remove_dir_all(artifact_root);
}

#[tokio::test]
async fn app_artifact_upload_refuses_version_code_that_does_not_advance() {
    let artifact_root = unique_short_temp_dir("sm-rust-app-artifacts-version");
    let state_file = unique_temp_path();
    fs::write(&state_file, json!({ "sessions": [] }).to_string()).unwrap();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        app_artifacts: AppArtifactsConfig {
            root_dir: artifact_root.display().to_string(),
        },
        ..AppConfig::default()
    }));
    let boundary = "sm-rust-boundary-version";
    let deploy = |bytes: &'static [u8], code: Option<&'static str>| {
        let app = app.clone();
        async move {
            let body = multipart_app_upload(boundary, bytes, code, Some("0.5.0"));
            let (status, _headers, body) = post_multipart_with_host_and_peer(
                app,
                "/deploy/session-manager-android",
                "localhost",
                body,
                boundary,
                &[],
                Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
            )
            .await;
            (status, serde_json::from_slice::<Value>(&body).unwrap())
        }
    };

    let (status, payload) = deploy(b"apk-1155", Some("1155")).await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    for (bytes, code) in [
        (b"apk-1".as_slice(), Some("1")),
        (b"apk-same".as_slice(), Some("1155")),
        (b"apk-none".as_slice(), None),
    ] {
        let (status, payload) = deploy(bytes, code).await;
        assert_eq!(status, StatusCode::CONFLICT, "{payload}");
    }
    let metadata: Value = serde_json::from_str(
        &fs::read_to_string(artifact_root.join("session-manager-android/meta.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(metadata["version_code"], 1155);

    let (status, payload) = deploy(b"apk-1156", Some("1156")).await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    let _ = fs::remove_dir_all(artifact_root);
}

#[tokio::test]
async fn app_artifact_upload_rejects_encoded_whitespace_app_name() {
    let artifact_root = unique_short_temp_dir("sm-rust-app-artifacts-invalid");
    let state_file = unique_temp_path();
    fs::write(&state_file, json!({ "sessions": [] }).to_string()).unwrap();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        app_artifacts: AppArtifactsConfig {
            root_dir: artifact_root.display().to_string(),
        },
        ..AppConfig::default()
    }));
    let boundary = "sm-rust-boundary-invalid";
    let body = multipart_app_upload(boundary, b"apk-bytes", None, None);

    let (status, _headers, response_body) = post_multipart_with_host_and_peer(
        app,
        "/deploy/session-manager-android%20",
        "localhost",
        body,
        boundary,
        &[],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    let payload: Value = serde_json::from_slice(&response_body).unwrap();
    assert_eq!(payload["detail"], "Invalid app name");
    assert!(!artifact_root.join("session-manager-android ").exists());
    let _ = fs::remove_dir_all(artifact_root);
}

#[tokio::test]
async fn app_artifact_upload_rejects_public_unauthenticated_access_when_auth_enabled() {
    let artifact_root = unique_short_temp_dir("sm-rust-app-artifacts-auth");
    let artifact_dir = artifact_root.join("session-manager-android");
    fs::create_dir_all(&artifact_dir).unwrap();
    fs::write(
        artifact_dir.join("meta.json"),
        json!({
            "artifact_hash": "deadbeef",
            "size_bytes": 3,
            "uploaded_at": "2026-06-16T00:00:00Z",
            "uploaded_by": "test",
            "version_code": 1034,
            "version_name": "0.1.2",
        })
        .to_string(),
    )
    .unwrap();
    let state_file = unique_temp_path();
    fs::write(&state_file, json!({ "sessions": [] }).to_string()).unwrap();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        app_artifacts: AppArtifactsConfig {
            root_dir: artifact_root.display().to_string(),
        },
        google_auth: GoogleAuthConfig {
            enabled: true,
            public_host: Some("sm.example.com".to_owned()),
            client_id: Some("web-client-id".to_owned()),
            android_client_id: Some("android-client-id".to_owned()),
            client_secret: Some("web-client-secret".to_owned()),
            redirect_uri: Some("https://sm.example.com/auth/google/callback".to_owned()),
            allowlist_emails: vec!["rajesh@example.com".to_owned()],
            session_cookie_secret: Some("session-cookie-secret".to_owned()),
            ..GoogleAuthConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, payload) = get_json_with_host(
        app.clone(),
        "/apps/session-manager-android/meta.json",
        "sm.example.com",
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(payload["detail"], "Authentication required");

    let boundary = "sm-rust-boundary-denied";
    let body = multipart_app_upload(boundary, b"apk-bytes", None, None);
    let (status, _headers, body) = post_multipart_with_host_and_peer(
        app,
        "/deploy/session-manager-android",
        "sm.example.com",
        body,
        boundary,
        &[],
        Some(SocketAddr::from(([203, 0, 113, 10], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["detail"], "Authentication required");
    let _ = fs::remove_dir_all(artifact_root);
}

#[tokio::test]
async fn codex_review_requests_missing_db_returns_empty_requests() {
    let state_file = unique_temp_path();
    fs::write(&state_file, json!({ "sessions": [] }).to_string()).unwrap();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: state_file
                .with_extension("missing-codex-review.db")
                .display()
                .to_string(),
        },
        ..AppConfig::default()
    }));

    let (status, payload) = get_json(app.clone(), "/review-requests").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload, json!({ "requests": [] }));

    let (status, payload) = get_json(app, "/review-requests/missing").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload["detail"], "Codex review request not found");
}

#[tokio::test]
async fn codex_review_requests_lists_rows_with_filters_and_session_names() {
    let state_file = unique_temp_path();
    let queue_db = state_file.with_extension("codex-review-requests.db");
    fs::write(
        &state_file,
        json!({
            "sessions": [
                {
                    "id": "requester1",
                    "name": "codex-fork-requester1",
                    "working_dir": "/repo/requester",
                    "tmux_session": "codex-fork-requester1",
                    "log_file": "/tmp/requester1.log",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00Z",
                    "last_activity": "2026-06-01T00:01:00Z",
                    "provider": "codex-fork",
                    "friendly_name": "stale requester",
                    "friendly_name_updated_at_ns": 10,
                    "native_title": "native requester",
                    "native_title_updated_at_ns": 20
                },
                {
                    "id": "notify1",
                    "name": "codex-fork-notify1",
                    "working_dir": "/repo/notify",
                    "tmux_session": "codex-fork-notify1",
                    "log_file": "/tmp/notify1.log",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00Z",
                    "last_activity": "2026-06-01T00:01:00Z",
                    "native_title": "native notify"
                },
                {
                    "id": "notify2",
                    "name": "codex-fork-notify2",
                    "working_dir": "/repo/notify",
                    "tmux_session": "codex-fork-notify2",
                    "log_file": "/tmp/notify2.log",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00Z",
                    "last_activity": "2026-06-01T00:01:00Z"
                }
            ],
            "agent_registrations": [
                {
                    "role": "reviewer",
                    "session_id": "notify1",
                    "created_at": "2026-06-01T00:02:00Z"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    create_codex_review_request_fixture_db(&queue_db);
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    }));

    let (status, payload) = get_json(app.clone(), "/review-requests").await;
    assert_eq!(status, StatusCode::OK);
    let requests = payload["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["id"], "active-old");
    assert_eq!(requests[0]["repo"], "rajeshgoli/session-manager");
    assert_eq!(requests[0]["pr_number"], 830);
    assert_eq!(requests[0]["requester_name"], "native requester");
    assert_eq!(requests[0]["notify_name"], "reviewer");
    assert_eq!(requests[0]["latest_request_comment_id"], 111);
    assert_eq!(requests[0]["review_comment_id"], 222);
    assert_eq!(requests[0]["is_active"], true);
    assert_eq!(requests[1]["id"], "active-new");
    assert_eq!(requests[1]["review_comment_id"], "R_kw123");

    let (status, payload) = get_json(app.clone(), "/review-requests/active-old").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], "active-old");
    assert_eq!(payload["repo"], "rajeshgoli/session-manager");
    assert_eq!(payload["pr_number"], 830);
    assert_eq!(payload["requester_name"], "native requester");
    assert_eq!(payload["notify_name"], "reviewer");
    assert_eq!(payload["latest_request_comment_id"], 111);
    assert_eq!(payload["review_comment_id"], 222);
    assert_eq!(payload["is_active"], true);

    let (status, payload) = get_json(app.clone(), "/review-requests/missing").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload["detail"], "Codex review request not found");

    let (status, payload) = get_json(
        app.clone(),
        "/review-requests?repo=rajeshgoli/session-manager&pr_number=830&notify_target=notify1",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["requests"].as_array().unwrap().len(), 1);
    assert_eq!(payload["requests"][0]["id"], "active-old");

    let (status, payload) = get_json(app.clone(), "/registry/reviewer").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["session_id"], "notify1");

    let (status, payload) = get_json(
        app.clone(),
        "/review-requests?repo=rajeshgoli/session-manager&pr_number=830&notify_target=reviewer",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["requests"].as_array().unwrap().len(), 1);
    assert_eq!(payload["requests"][0]["id"], "active-old");

    let (status, payload) = get_json(app.clone(), "/review-requests?include_inactive=true").await;
    assert_eq!(status, StatusCode::OK);
    let ids = payload["requests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(ids, vec!["active-old", "inactive", "active-new"]);

    let (status, payload) = get_json(app, "/review-requests/inactive").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], "inactive");
    assert_eq!(payload["state"], "cancelled");
    assert_eq!(payload["is_active"], false);
}

#[tokio::test]
async fn codex_review_request_cancel_updates_active_row_and_preserves_inactive_row() {
    let state_file = unique_temp_path();
    let queue_db = state_file.with_extension("codex-review-cancel.db");
    fs::write(&state_file, json!({ "sessions": [] }).to_string()).unwrap();
    create_codex_review_request_fixture_db(&queue_db);
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, payload) =
        delete_json(app.clone(), "/review-requests/active-old", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], "active-old");
    assert_eq!(payload["state"], "cancelled");
    assert_eq!(payload["is_active"], false);
    assert_eq!(payload["last_error"], Value::Null);

    let conn = Connection::open(&queue_db).unwrap();
    let (state, is_active): (String, i64) = conn
        .query_row(
            "SELECT state, is_active FROM codex_review_request_registrations WHERE id = 'active-old'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(state, "cancelled");
    assert_eq!(is_active, 0);

    let (status, payload) = get_json(app.clone(), "/review-requests").await;
    assert_eq!(status, StatusCode::OK);
    let active_ids = payload["requests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(active_ids, vec!["active-new"]);

    let (status, payload) = delete_json(app, "/review-requests/inactive", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], "inactive");
    assert_eq!(payload["state"], "cancelled");
    assert_eq!(payload["is_active"], false);
}

#[tokio::test]
async fn codex_review_request_cancel_enforces_ownership_and_notifies_on_external_cancel() {
    let state_file = unique_temp_path();
    let queue_db = state_file.with_extension("codex-review-cancel-auth.db");
    fs::write(
        &state_file,
        json!({
            "sessions": [
                {
                    "id": "parent1",
                    "name": "parent-one",
                    "working_dir": "/repo",
                    "tmux_session": "parent-one",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00Z",
                    "last_activity": "2026-06-01T00:01:00Z"
                },
                {
                    "id": "author1",
                    "name": "far-2965-h4",
                    "parent_session_id": "parent1",
                    "working_dir": "/repo",
                    "tmux_session": "far-2965-h4",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00Z",
                    "last_activity": "2026-06-01T00:01:00Z"
                },
                {
                    "id": "stranger1",
                    "name": "sm-2765",
                    "working_dir": "/other",
                    "tmux_session": "sm-2765",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00Z",
                    "last_activity": "2026-06-01T00:01:00Z"
                },
                {
                    "id": "reviewer1",
                    "name": "far-2965-h4-reviewer",
                    "working_dir": "/repo",
                    "tmux_session": "far-2965-h4-reviewer",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00Z",
                    "last_activity": "2026-06-01T00:01:00Z"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        owner_name: "Rajesh".to_owned(),
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));
    let peer = Some(SocketAddr::from(([127, 0, 0, 1], 49152)));

    let make_paired_request = |pr_number: i64| {
        let req = RetainedQueueStore::create_codex_review_request_in_path(
            &queue_db,
            sm_server::queue::CreateCodexReviewRequest {
                repo: "rajeshgoli/fractal-algo-rust".to_owned(),
                pr_number,
                requester_session_id: Some("author1".to_owned()),
                notify_session_id: "author1".to_owned(),
                steer: None,
                requested_head_sha: "a1a0aa91a451790edddfc7381fc50685c7094637".to_owned(),
                latest_request_comment_id: None,
                latest_request_comment_url: None,
                latest_request_posted_at: "2026-12-07T17:53:50Z".to_owned(),
                poll_interval_seconds: 30,
                retry_interval_seconds: 1200,
            },
        )
        .unwrap();
        let conn = Connection::open(&queue_db).unwrap();
        conn.execute(
            "UPDATE codex_review_request_registrations
             SET reviewer_session_id = 'reviewer1',
                 checkout_snapshot = 'snap',
                 step_state = 'reviewing'
             WHERE id = ?1",
            [&req.id],
        )
        .unwrap();
        req.id
    };

    let queued_texts = |target: &str| -> Vec<String> {
        let conn = Connection::open(&queue_db).unwrap();
        let mut stmt = match conn.prepare(
            "SELECT text FROM message_queue WHERE target_session_id = ?1 ORDER BY queued_at, id",
        ) {
            Ok(stmt) => stmt,
            Err(_) => return Vec::new(),
        };
        stmt.query_map([target], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };

    // 1. Unrelated managed agent, conflicting headers, and empty header are refused.
    let req1 = make_paired_request(2972);
    let path1 = format!("/review-requests/{req1}");
    let (status, payload) = json_request_with_headers_and_peer(
        app.clone(),
        "DELETE",
        &path1,
        json!({}),
        &[("x-sm-session", "stranger1")],
        peer,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        payload["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("far-2965-h4 (author1)"),
        "unexpected detail: {payload}"
    );
    assert!(
        RetainedQueueStore::get_codex_review_request_from_path(&queue_db, &req1)
            .unwrap()
            .unwrap()
            .is_active
    );
    assert!(queued_texts("reviewer1").is_empty());
    assert!(queued_texts("author1").is_empty());

    let (status, _) = json_request_with_headers_and_peer(
        app.clone(),
        "DELETE",
        &path1,
        json!({}),
        &[
            ("x-sm-session", "author1"),
            ("x-sm-session-id", "stranger1"),
        ],
        peer,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = json_request_with_headers_and_peer(
        app.clone(),
        "DELETE",
        &path1,
        json!({}),
        &[("x-sm-session", "   ")],
        peer,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // 2. Direct parent cancels child's active request: both reviewer and author are notified.
    let (status, payload) = json_request_with_headers_and_peer(
        app.clone(),
        "DELETE",
        &path1,
        json!({}),
        &[("x-sm-session", "parent1")],
        peer,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["state"], "cancelled");
    assert_eq!(payload["is_active"], false);
    assert_eq!(queued_texts("reviewer1").len(), 1);
    assert!(
        queued_texts("reviewer1")[0].contains("parent-one (parent1) cancelled the request"),
        "{:?}",
        queued_texts("reviewer1")
    );
    assert_eq!(queued_texts("author1").len(), 1);
    assert!(
        queued_texts("author1")[0].contains(&format!(
            "Review request {req1} for PR #2972 @ a1a0aa9 was cancelled by parent-one (parent1)."
        )),
        "{:?}",
        queued_texts("author1")
    );

    // Repeating cancel on an already-cancelled request does not emit duplicate notices,
    // and an unrelated agent is still refused.
    let (status, _) = json_request_with_headers_and_peer(
        app.clone(),
        "DELETE",
        &path1,
        json!({}),
        &[("x-sm-session", "parent1")],
        peer,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(queued_texts("reviewer1").len(), 1);
    assert_eq!(queued_texts("author1").len(), 1);

    let (status, _) = json_request_with_headers_and_peer(
        app.clone(),
        "DELETE",
        &path1,
        json!({}),
        &[("x-sm-session", "stranger1")],
        peer,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // 3. Author self-cancel stops the paired reviewer with "the author cancelled" and does not self-wake.
    let req2 = make_paired_request(2973);
    let (status, payload) = json_request_with_headers_and_peer(
        app.clone(),
        "DELETE",
        &format!("/review-requests/{req2}"),
        json!({}),
        &[("x-sm-session", "author1")],
        peer,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["state"], "cancelled");
    let reviewer_msgs = queued_texts("reviewer1");
    assert_eq!(reviewer_msgs.len(), 2);
    assert!(
        reviewer_msgs[1].contains("the author cancelled the request"),
        "{reviewer_msgs:?}"
    );
    assert_eq!(queued_texts("author1").len(), 1);

    // 4. Operator cancel (no X-SM-Session header) attributes Rajesh to both reviewer and author.
    let req3 = make_paired_request(2974);
    let (status, payload) =
        delete_json(app.clone(), &format!("/review-requests/{req3}"), json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["state"], "cancelled");
    let reviewer_msgs = queued_texts("reviewer1");
    assert_eq!(reviewer_msgs.len(), 3);
    assert!(
        reviewer_msgs[2].contains("Rajesh cancelled the request"),
        "{reviewer_msgs:?}"
    );
    let author_msgs = queued_texts("author1");
    assert_eq!(author_msgs.len(), 2);
    assert!(
        author_msgs[1].contains(&format!(
            "Review request {req3} for PR #2974 @ a1a0aa9 was cancelled by Rajesh."
        )),
        "{author_msgs:?}"
    );
}

#[tokio::test]
async fn codex_review_request_re_request_after_cancel_by_id_stays_active() {
    let state_file = unique_temp_path();
    let queue_db = state_file.with_extension("codex-review-rerequest.db");
    fs::write(
        &state_file,
        json!({
            "sessions": [
                {
                    "id": "author1",
                    "name": "far-2965-h4",
                    "working_dir": "/repo",
                    "tmux_session": "far-2965-h4",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00Z",
                    "last_activity": "2026-06-01T00:01:00Z"
                },
                {
                    "id": "stranger1",
                    "name": "sm-2765",
                    "working_dir": "/other",
                    "tmux_session": "sm-2765",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00Z",
                    "last_activity": "2026-06-01T00:01:00Z"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let poster = StubGitHubReviewPoster::successful();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config).with_github_review_poster(Arc::new(poster)));
    let peer = Some(SocketAddr::from(([127, 0, 0, 1], 49152)));

    let create_body = json!({
        "pr_number": 2972,
        "repo": "rajeshgoli/fractal-algo-rust",
        "requester_session_id": "author1",
        "notify_target": "author1",
        "poll_interval_seconds": 1
    });
    let (status, first) = post_json(app.clone(), "/review-requests", create_body.clone()).await;
    assert_eq!(status, StatusCode::OK);
    let first_id = first["id"].as_str().unwrap().to_owned();

    let (status, cancelled) = json_request_with_headers_and_peer(
        app.clone(),
        "DELETE",
        &format!("/review-requests/{first_id}"),
        json!({}),
        &[("x-sm-session", "author1")],
        peer,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cancelled["state"], "cancelled");

    let (status, second) = post_json(app.clone(), "/review-requests", create_body).await;
    assert_eq!(status, StatusCode::OK);
    let second_id = second["id"].as_str().unwrap().to_owned();
    assert_ne!(first_id, second_id);
    assert_eq!(second["state"], "active");
    assert_eq!(second["is_active"], true);

    // An unrelated agent attempting to cancel the new request is refused.
    let (status, _) = json_request_with_headers_and_peer(
        app.clone(),
        "DELETE",
        &format!("/review-requests/{second_id}"),
        json!({}),
        &[("x-sm-session", "stranger1")],
        peer,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    tokio::time::sleep(Duration::from_millis(150)).await;
    let (status, current) = get_json(app, &format!("/review-requests/{second_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(current["state"], "active");
    assert_eq!(current["is_active"], true);
}

#[tokio::test]
async fn codex_review_request_create_posts_and_persists_active_row() {
    let state_file = unique_temp_path();
    let queue_db = state_file.with_extension("codex-review-create.db");
    fs::write(
        &state_file,
        json!({
            "sessions": [
                {
                    "id": "requester1",
                    "name": "codex-fork-requester1",
                    "working_dir": "/repo/requester",
                    "tmux_session": "codex-fork-requester1",
                    "log_file": "/tmp/requester1.log",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00Z",
                    "last_activity": "2026-06-01T00:01:00Z",
                    "provider": "codex-fork",
                    "native_title": "native requester"
                },
                {
                    "id": "notify1",
                    "name": "codex-fork-notify1",
                    "working_dir": "/repo/notify",
                    "tmux_session": "codex-fork-notify1",
                    "log_file": "/tmp/notify1.log",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00Z",
                    "last_activity": "2026-06-01T00:01:00Z"
                }
            ],
            "agent_registrations": [
                {
                    "role": "reviewer",
                    "session_id": "notify1",
                    "created_at": "2026-06-01T00:02:00Z"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let poster = StubGitHubReviewPoster::successful();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config).with_github_review_poster(Arc::new(poster.clone())));

    let (status, payload) = post_json(
        app.clone(),
        "/review-requests",
        json!({
            "pr_number": 967,
            "repo": "rajeshgoli/session-manager",
            "steer": "focus create",
            "requester_session_id": "requester1",
            "notify_target": "reviewer",
            "poll_interval_seconds": 45,
            "retry_interval_seconds": 900
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let request_id = payload["id"].as_str().unwrap();
    assert_eq!(request_id.len(), 12);
    assert!(request_id.chars().all(|ch| ch.is_ascii_hexdigit()));
    assert_eq!(payload["repo"], "rajeshgoli/session-manager");
    assert_eq!(payload["pr_number"], 967);
    assert_eq!(payload["requester_session_id"], "requester1");
    assert_eq!(payload["requester_name"], "native requester");
    assert_eq!(payload["notify_session_id"], "notify1");
    assert_eq!(payload["notify_name"], "reviewer");
    assert_eq!(payload["steer"], "focus create");
    assert_eq!(payload["latest_request_comment_id"], 4701290334_i64);
    assert_eq!(
        payload["latest_request_comment_url"],
        "https://github.com/rajeshgoli/session-manager/pull/967#issuecomment-4701290334"
    );
    assert_eq!(payload["attempt_count"], 1);
    assert_eq!(payload["poll_interval_seconds"], 45);
    assert_eq!(payload["retry_interval_seconds"], 900);
    assert_eq!(payload["ttl_seconds"], 3600);
    assert!(payload["expires_at"].as_str().is_some());
    assert_eq!(
        payload["requested_head_sha"],
        "1111111111111111111111111111111111111111"
    );
    assert_eq!(payload["state"], "active");
    assert_eq!(payload["is_active"], true);
    assert_eq!(
        poster.calls(),
        vec![(
            "rajeshgoli/session-manager".to_owned(),
            967,
            Some("focus create".to_owned())
        )]
    );

    let conn = Connection::open(&queue_db).unwrap();
    let row: (String, i64, String, i64, String, Option<String>, i64) = conn
        .query_row(
            r#"
            SELECT id, latest_request_comment_id, latest_request_comment_url,
                   attempt_count, state, next_retry_at, is_active
            FROM codex_review_request_registrations
            WHERE id = ?1
            "#,
            [request_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(row.0, request_id);
    assert_eq!(row.1, 4701290334);
    assert_eq!(
        row.2,
        "https://github.com/rajeshgoli/session-manager/pull/967#issuecomment-4701290334"
    );
    assert_eq!(row.3, 1);
    assert_eq!(row.4, "active");
    assert!(row.5.is_none());
    assert_eq!(row.6, 1);

    let (status, payload) = get_json(app, &format!("/review-requests/{request_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], request_id);
}

#[tokio::test]
async fn github_quota_pauses_channel_and_skips_the_next_request() {
    let state_file = write_session_fixture();
    let queue_db = state_file.with_extension("review-quota.db");
    let poster = StubGitHubReviewPoster::successful();
    poster.set_review_failure(codex_review_quota_comment(), usize::MAX);
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config).with_github_review_poster(Arc::new(poster.clone())));
    let first = json!({"pr_number": 971, "repo": "rajeshgoli/session-manager", "notify_target": "run12345", "poll_interval_seconds": 1});
    let (status, first) = post_json(app.clone(), "/review-requests", first).await;
    assert_eq!(status, StatusCode::OK);
    let first_id = first["id"].as_str().unwrap();
    let mut completed = false;
    for _ in 0..30 {
        let current: String = Connection::open(&queue_db)
            .unwrap()
            .query_row(
                "SELECT state FROM codex_review_request_registrations WHERE id = ?1",
                [first_id],
                |row| row.get(0),
            )
            .unwrap();
        if current == "no_reviewer" {
            completed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        completed,
        "quota refusal and disabled local runtime should exhaust the chain promptly"
    );
    let channel: (String, Option<String>) = Connection::open(&queue_db)
        .unwrap()
        .query_row(
            "SELECT state, next_check_at FROM review_channels WHERE name = 'github_codex'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(channel.0, "paused");
    assert!(channel.1.is_some());
    assert_eq!(poster.calls().len(), 1);
    let second = json!({"pr_number": 972, "repo": "rajeshgoli/session-manager", "notify_target": "run12345"});
    let (status, second) = post_json(app, "/review-requests", second).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["state"], "active");
    assert_eq!(second["step_index"], 1);
    assert_eq!(
        poster.calls().len(),
        1,
        "the paused channel must not post again"
    );
}

#[tokio::test]
async fn ending_a_reserved_quota_probe_allows_the_next_request_to_check() {
    let state_file = write_session_fixture();
    let queue_db = state_file.with_extension("review-probe-release.db");
    let poster = StubGitHubReviewPoster::successful();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config).with_github_review_poster(Arc::new(poster.clone())));
    let (status, first) = post_json(
        app.clone(),
        "/review-requests",
        json!({
            "pr_number": 971, "repo": "rajeshgoli/session-manager", "notify_target": "run12345"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let first_id = first["id"].as_str().unwrap();
    let conn = Connection::open(&queue_db).unwrap();
    conn.execute(
        "INSERT INTO review_channels (name, state, next_check_at, check_request_id, updated_at) VALUES ('github_codex', 'paused', '2020-01-01T00:00:00Z', ?1, '2020-01-01T00:00:00Z')",
        [first_id],
    ).unwrap();
    RetainedQueueStore::cancel_codex_review_request_in_path(&queue_db, first_id).unwrap();
    let check_id: Option<String> = conn
        .query_row(
            "SELECT check_request_id FROM review_channels WHERE name = 'github_codex'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(check_id.is_none());
    let (status, second) = post_json(
        app,
        "/review-requests",
        json!({
            "pr_number": 972, "repo": "rajeshgoli/session-manager", "notify_target": "run12345"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["state"], "active");
    assert_eq!(poster.calls().len(), 2);
}

#[tokio::test]
async fn github_error_reposts_once_then_stops() {
    let state_file = write_session_fixture();
    let queue_db = state_file.with_extension("review-error-twice.db");
    let poster = StubGitHubReviewPoster::successful();
    poster.set_review_failure(codex_review_failure_comment(), usize::MAX);
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config).with_github_review_poster(Arc::new(poster.clone())));
    let (status, response) = post_json(app, "/review-requests", json!({
        "pr_number": 971, "repo": "rajeshgoli/session-manager", "notify_target": "run12345", "poll_interval_seconds": 1,
    })).await;
    assert_eq!(status, StatusCode::OK);
    let id = response["id"].as_str().unwrap();
    let mut waiting_for_repost = false;
    for _ in 0..30 {
        let step_state: String = Connection::open(&queue_db)
            .unwrap()
            .query_row(
                "SELECT step_state FROM codex_review_request_registrations WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        if step_state == "error_wait" {
            waiting_for_repost = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(waiting_for_repost);
    Connection::open(&queue_db).unwrap().execute(
        "UPDATE codex_review_request_registrations SET step_started_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-3 minutes') WHERE id = ?1",
        [id],
    ).unwrap();
    let mut outcome = None;
    for _ in 0..50 {
        let row: (String, i64, Option<String>) = Connection::open(&queue_db).unwrap().query_row(
            "SELECT state, attempt_count, json_extract(steps_log_json, '$[0].reason') FROM codex_review_request_registrations WHERE id = ?1", [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        if row.0 == "no_reviewer" {
            outcome = Some(row);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        outcome,
        Some((
            "no_reviewer".to_owned(),
            2,
            Some("reported an error twice".to_owned())
        ))
    );
    assert_eq!(poster.calls().len(), 2);
}

#[tokio::test]
async fn failed_codex_error_repost_ends_without_repeating_comments() {
    let state_file = write_session_fixture();
    let queue_db = state_file.with_extension("review-repost-fails.db");
    let poster = StubGitHubReviewPoster::successful();
    poster.set_review_failure(codex_review_failure_comment(), usize::MAX);
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config).with_github_review_poster(Arc::new(poster.clone())));
    let (status, response) = post_json(app, "/review-requests", json!({
        "pr_number": 971, "repo": "rajeshgoli/session-manager", "notify_target": "run12345", "poll_interval_seconds": 1
    })).await;
    assert_eq!(status, StatusCode::OK);
    let id = response["id"].as_str().unwrap();
    for _ in 0..30 {
        let step: String = Connection::open(&queue_db)
            .unwrap()
            .query_row(
                "SELECT step_state FROM codex_review_request_registrations WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        if step == "error_wait" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    *poster.result.lock().unwrap() = Err("post failed".to_owned());
    Connection::open(&queue_db).unwrap().execute(
        "UPDATE codex_review_request_registrations SET step_started_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-3 minutes') WHERE id = ?1", [id]
    ).unwrap();
    let mut final_state = None;
    for _ in 0..50 {
        let row: (String, Option<String>) = Connection::open(&queue_db)
            .unwrap()
            .query_row(
                "SELECT state, json_extract(steps_log_json, '$[0].reason') FROM codex_review_request_registrations WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        if row.0 == "no_reviewer" {
            final_state = Some(row);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        final_state,
        Some((
            "no_reviewer".to_owned(),
            Some("failed to repost after Codex error: post failed".to_owned())
        ))
    );
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(poster.calls().len(), 2);
}

#[tokio::test]
async fn github_silence_stops_without_reposting() {
    let state_file = write_session_fixture();
    let queue_db = state_file.with_extension("review-silence.db");
    let poster = StubGitHubReviewPoster::successful();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config).with_github_review_poster(Arc::new(poster.clone())));
    let (status, response) = post_json(app, "/review-requests", json!({
        "pr_number": 971, "repo": "rajeshgoli/session-manager", "notify_target": "run12345", "poll_interval_seconds": 1,
    })).await;
    assert_eq!(status, StatusCode::OK);
    let id = response["id"].as_str().unwrap();
    Connection::open(&queue_db).unwrap().execute(
        "UPDATE codex_review_request_registrations SET latest_request_posted_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-6 minutes') WHERE id = ?1", [id],
    ).unwrap();
    let mut state = String::new();
    for _ in 0..30 {
        state = Connection::open(&queue_db)
            .unwrap()
            .query_row(
                "SELECT state FROM codex_review_request_registrations WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        if state == "no_reviewer" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(state, "no_reviewer");
    assert_eq!(poster.calls().len(), 1);
}

#[tokio::test]
async fn codex_review_request_create_survives_client_disconnect() {
    let state_file = write_session_fixture();
    let queue_db = state_file.with_extension("codex-review-create-disconnect.db");
    let poster = StubGitHubReviewPoster::successful();
    let release_post = poster.hold_posts();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config).with_github_review_poster(Arc::new(poster.clone())));
    let create_body = json!({
        "pr_number": 967,
        "repo": "rajeshgoli/session-manager",
        "notify_target": "run12345",
        "poll_interval_seconds": 900,
        "retry_interval_seconds": 900
    });

    // The client goes away while the `@codex review` comment is being posted.
    let abandoned = tokio::spawn(post_json(
        app.clone(),
        "/review-requests",
        create_body.clone(),
    ));
    let deadline = Instant::now() + Duration::from_secs(5);
    while poster.calls().is_empty() {
        assert!(Instant::now() < deadline, "create never reached the post");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    abandoned.abort();
    assert!(abandoned.await.unwrap_err().is_cancelled());

    // Creation is still in flight, so a concurrent create is refused.
    let (status, _) = post_json(app.clone(), "/review-requests", create_body.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Creation finishes without its client and registers the posted comment.
    release_post.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let registered = loop {
        let (status, payload) = get_json(
            app.clone(),
            "/review-requests?repo=rajeshgoli%2Fsession-manager&pr_number=967",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        if let Some(request) = payload["requests"].as_array().and_then(|rows| rows.first()) {
            if request["latest_request_comment_id"].as_i64() == Some(4701290334) {
                break request.clone();
            }
        }
        assert!(
            Instant::now() < deadline,
            "abandoned create never registered"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(registered["latest_request_comment_id"], 4701290334_i64);

    // The next create is not stuck on the lock: it reuses the registration.
    let deadline = Instant::now() + Duration::from_secs(5);
    let payload = loop {
        let (status, payload) =
            post_json(app.clone(), "/review-requests", create_body.clone()).await;
        if status == StatusCode::OK {
            break payload;
        }
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(
            Instant::now() < deadline,
            "creation lock was never released"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(payload["id"], registered["id"]);
    assert_eq!(poster.calls().len(), 1);
}

#[tokio::test]
async fn codex_review_request_create_reconciles_head_after_post() {
    let state_file = write_session_fixture();
    let queue_db = state_file.with_extension("codex-review-create-head-race.db");
    let poster = StubGitHubReviewPoster::successful();
    poster.set_head_after_post("2222222222222222222222222222222222222222");
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config).with_github_review_poster(Arc::new(poster.clone())));

    let (status, payload) = post_json(
        app,
        "/review-requests",
        json!({
            "pr_number": 967,
            "repo": "rajeshgoli/session-manager",
            "notify_target": "run12345",
            "poll_interval_seconds": 900,
            "retry_interval_seconds": 900
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload["requested_head_sha"],
        "2222222222222222222222222222222222222222"
    );
    assert_eq!(poster.calls().len(), 1);
    let persisted_head: String = Connection::open(queue_db)
        .unwrap()
        .query_row(
            "SELECT requested_head_sha FROM codex_review_request_registrations WHERE id = ?1",
            [payload["id"].as_str().unwrap()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(persisted_head, "2222222222222222222222222222222222222222");
}

#[tokio::test]
async fn codex_review_request_watcher_completes_and_queues_wake() {
    let state_file = unique_temp_path();
    let queue_db = state_file.with_extension("codex-review-create-watch.db");
    fs::write(
        &state_file,
        json!({
            "sessions": [
                {
                    "id": "notify1",
                    "name": "codex-fork-notify1",
                    "working_dir": "/repo/notify",
                    "tmux_session": "codex-fork-notify1",
                    "log_file": "/tmp/notify1.log",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00Z",
                    "last_activity": "2026-06-01T00:01:00Z"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let poster = StubGitHubReviewPoster::successful().with_fresh_review(GitHubReviewMatch {
        source: "comment".to_owned(),
        created_at: "2026-06-14T02:31:00Z".to_owned(),
        id: Some(json!(4701300000_i64)),
        url: Some(
            "https://github.com/rajeshgoli/session-manager/pull/967#issuecomment-4701300000"
                .to_owned(),
        ),
        head_sha: Some("1111111111111111111111111111111111111111".to_owned()),
    });
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config).with_github_review_poster(Arc::new(poster)));

    let (status, payload) = post_json(
        app,
        "/review-requests",
        json!({
            "pr_number": 967,
            "repo": "rajeshgoli/session-manager",
            "notify_target": "notify1",
            "poll_interval_seconds": 1,
            "retry_interval_seconds": 900
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let request_id = payload["id"].as_str().unwrap().to_owned();

    let mut completed = None;
    for _ in 0..30 {
        let conn = Connection::open(&queue_db).unwrap();
        let row: (String, i64, Option<String>) = conn
            .query_row(
                r#"
                SELECT state, is_active, review_url
                FROM codex_review_request_registrations
                WHERE id = ?1
                "#,
                [&request_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        if row.0 == "completed" {
            completed = Some(row);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let completed = completed.expect("watcher should complete retained request");
    assert_eq!(completed.1, 0);
    assert_eq!(
        completed.2.as_deref(),
        Some("https://github.com/rajeshgoli/session-manager/pull/967#issuecomment-4701300000")
    );

    let conn = Connection::open(&queue_db).unwrap();
    let message: String = conn
        .query_row(
            "SELECT text FROM message_queue WHERE target_session_id = 'notify1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        message,
        "[sm review] Review of PR #967 @ 1111111 is here: https://github.com/rajeshgoli/session-manager/pull/967#issuecomment-4701300000"
    );
}

#[tokio::test]
async fn codex_review_request_create_rejects_stopped_notify_session() {
    let state_file = write_session_fixture();
    let mut state_payload: Value = serde_json::from_slice(&fs::read(&state_file).unwrap()).unwrap();
    state_payload["sessions"][0]["status"] = json!("stopped");
    fs::write(&state_file, state_payload.to_string()).unwrap();
    let queue_db = state_file.with_extension("codex-review-stopped-create.db");
    let poster = StubGitHubReviewPoster::successful();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config).with_github_review_poster(Arc::new(poster.clone())));

    let (status, payload) = post_json(
        app,
        "/review-requests",
        json!({
            "pr_number": 971,
            "repo": "rajeshgoli/session-manager",
            "notify_target": "run12345"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        payload["detail"],
        "Cannot watch a Codex review for a stopped notify session"
    );
    assert!(poster.calls().is_empty());
}

#[tokio::test]
async fn codex_review_request_watcher_stops_before_retry_when_head_changes() {
    let state_file = write_session_fixture();
    let queue_db = state_file.with_extension("codex-review-stale-before-retry.db");
    let poster = StubGitHubReviewPoster::successful();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config).with_github_review_poster(Arc::new(poster.clone())));

    let (status, payload) = post_json(
        app,
        "/review-requests",
        json!({
            "pr_number": 971,
            "repo": "rajeshgoli/session-manager",
            "notify_target": "run12345",
            "poll_interval_seconds": 1,
            "retry_interval_seconds": 1
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let request_id = payload["id"].as_str().unwrap().to_owned();
    poster.set_current_head("2222222222222222222222222222222222222222");

    let mut row = None;
    for _ in 0..30 {
        let conn = Connection::open(&queue_db).unwrap();
        let current = conn
            .query_row(
                "SELECT state, is_active, attempt_count, next_retry_at, superseded_at, last_error FROM codex_review_request_registrations WHERE id = ?1",
                [&request_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<String>>(5)?,
                    ))
                },
            )
            .unwrap();
        if current.0 == "superseded" {
            row = Some(current);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let row = row.expect("changed PR head should supersede the stale review request");
    assert_eq!(row.1, 0);
    assert_eq!(row.2, 1, "stale request must not post another comment");
    assert!(row.3.is_none());
    assert!(row.4.is_some());
    let error = row.5.unwrap();
    assert!(error.contains("1111111111111111111111111111111111111111"));
    assert!(error.contains("2222222222222222222222222222222222222222"));
    assert_eq!(poster.calls().len(), 1);

    let messages = queued_message_texts(&queue_db, "run12345");
    assert_eq!(messages.len(), 1);
    assert!(messages[0].contains(&request_id));
    assert!(messages[0].contains("PR head moved"));
    assert!(messages[0].contains("Run `sm request-review 971`"));
}

#[tokio::test]
async fn codex_review_request_watcher_clears_retry_after_pickup() {
    let state_file = write_session_fixture();
    let queue_db = state_file.with_extension("codex-review-picked-up.db");
    let poster = StubGitHubReviewPoster::successful();
    poster.set_pickup_detected(true);
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config).with_github_review_poster(Arc::new(poster.clone())));

    let (status, payload) = post_json(
        app,
        "/review-requests",
        json!({
            "pr_number": 971,
            "repo": "rajeshgoli/session-manager",
            "notify_target": "run12345",
            "poll_interval_seconds": 1,
            "retry_interval_seconds": 1
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let request_id = payload["id"].as_str().unwrap().to_owned();

    let mut picked_up = None;
    for _ in 0..30 {
        let current: (i64, Option<String>, Option<String>) = Connection::open(&queue_db)
            .unwrap()
            .query_row(
                "SELECT attempt_count, pickup_detected_at, next_retry_at FROM codex_review_request_registrations WHERE id = ?1",
                [&request_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        if current.1.is_some() {
            picked_up = Some(current);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let picked_up = picked_up.expect("watcher should persist Codex pickup");
    assert_eq!(picked_up.0, 1, "pickup must not post another trigger");
    assert!(
        picked_up.2.is_none(),
        "pickup must clear the scheduled retry"
    );
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    assert_eq!(
        poster.calls().len(),
        1,
        "picked-up request must not be re-pinged"
    );

    poster.set_current_head("2222222222222222222222222222222222222222");
    let mut state = None;
    for _ in 0..30 {
        let current: (String, i64) = Connection::open(&queue_db)
            .unwrap()
            .query_row(
                "SELECT state, is_active FROM codex_review_request_registrations WHERE id = ?1",
                [&request_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        if current.0 == "superseded" {
            state = Some(current);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let state = state.expect("head changes after pickup must supersede the stale request");
    assert_eq!(state.1, 0);
    assert_eq!(poster.calls().len(), 1);
}

#[tokio::test]
async fn codex_review_request_watcher_terminates_when_pr_closes() {
    let state_file = write_session_fixture();
    let queue_db = state_file.with_extension("codex-review-pr-closed.db");
    let poster = StubGitHubReviewPoster::successful();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config).with_github_review_poster(Arc::new(poster.clone())));

    let (status, payload) = post_json(
        app,
        "/review-requests",
        json!({
            "pr_number": 971,
            "repo": "rajeshgoli/session-manager",
            "notify_target": "run12345",
            "poll_interval_seconds": 1,
            "retry_interval_seconds": 1
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let request_id = payload["id"].as_str().unwrap().to_owned();
    poster.set_closed_pr_state("MERGED");

    let mut row = None;
    for _ in 0..30 {
        let current: (String, i64, Option<String>, Option<String>) = Connection::open(&queue_db)
            .unwrap()
            .query_row(
                "SELECT state, is_active, next_retry_at, last_error FROM codex_review_request_registrations WHERE id = ?1",
                [&request_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        if current.0 == "pr_closed" {
            row = Some(current);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let row = row.expect("merged PR should terminate its review watcher");
    assert_eq!(row.1, 0);
    assert!(row.2.is_none());
    assert!(row
        .3
        .is_some_and(|reason| reason.contains("PR #971 is MERGED, not OPEN")));
    assert_eq!(poster.calls().len(), 1, "closed PR must not be re-pinged");
}

#[tokio::test]
async fn codex_review_request_watcher_waits_on_stopped_and_terminates_on_retired_notify_session() {
    let state_file = write_session_fixture();
    let queue_db = state_file.with_extension("codex-review-notify-stops.db");
    let poster = StubGitHubReviewPoster::successful();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config).with_github_review_poster(Arc::new(poster)));

    let (status, payload) = post_json(
        app,
        "/review-requests",
        json!({
            "pr_number": 971,
            "repo": "rajeshgoli/session-manager",
            "notify_target": "run12345",
            "poll_interval_seconds": 1,
            "retry_interval_seconds": 900
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let request_id = payload["id"].as_str().unwrap().to_owned();

    let read_row = || -> (String, i64, Option<String>) {
        Connection::open(&queue_db)
            .unwrap()
            .query_row(
                "SELECT state, is_active, last_error FROM codex_review_request_registrations WHERE id = ?1",
                [&request_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap()
    };

    // A plain stop (crash, provider exit) is restorable under the same id, so
    // the request keeps waiting across several one-second reconcile ticks.
    let mut state_payload: Value = serde_json::from_slice(&fs::read(&state_file).unwrap()).unwrap();
    state_payload["sessions"][0]["status"] = json!("stopped");
    fs::write(&state_file, state_payload.to_string()).unwrap();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let stopped_row = read_row();
    assert_eq!(
        stopped_row.1, 1,
        "a stopped notify session must not end the request"
    );
    assert_ne!(stopped_row.0, "notify_inactive");

    state_payload["sessions"][0]["completion_status"] = json!("retired");
    fs::write(&state_file, state_payload.to_string()).unwrap();
    let mut row = None;
    for _ in 0..30 {
        let current = read_row();
        if current.0 == "notify_inactive" {
            row = Some(current);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let row = row.expect("retired notify session should terminate its review watcher");
    assert_eq!(row.1, 0);
    assert!(row
        .2
        .is_some_and(|reason| reason.contains("no longer exists or is retired")));
}

#[tokio::test]
async fn codex_review_request_watcher_survives_unreadable_session_state() {
    let state_file = write_session_fixture();
    let queue_db = state_file.with_extension("codex-review-unreadable-state.db");
    let poster = StubGitHubReviewPoster::successful();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config).with_github_review_poster(Arc::new(poster)));

    let (status, payload) = post_json(
        app,
        "/review-requests",
        json!({
            "pr_number": 971,
            "repo": "rajeshgoli/session-manager",
            "notify_target": "run12345",
            "poll_interval_seconds": 1,
            "retry_interval_seconds": 900
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let request_id = payload["id"].as_str().unwrap().to_owned();
    let read_row = || -> (String, i64) {
        Connection::open(&queue_db)
            .unwrap()
            .query_row(
                "SELECT state, is_active FROM codex_review_request_registrations WHERE id = ?1",
                [&request_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    };

    // A failed read is not evidence the notify session is gone.
    let valid_state = fs::read(&state_file).unwrap();
    fs::write(&state_file, "{ not json").unwrap();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let row = read_row();
    assert_eq!(
        row.1, 1,
        "an unreadable state file must not end the request"
    );
    assert_ne!(row.0, "notify_inactive");

    // The watcher is still running: once the state is readable again, it
    // reacts to a retirement.
    let mut state_payload: Value = serde_json::from_slice(&valid_state).unwrap();
    state_payload["sessions"][0]["status"] = json!("stopped");
    state_payload["sessions"][0]["completion_status"] = json!("retired");
    fs::write(&state_file, state_payload.to_string()).unwrap();
    let mut terminated = false;
    for _ in 0..30 {
        if read_row().0 == "notify_inactive" {
            terminated = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(terminated, "watcher should survive the failed read");
}

#[tokio::test]
async fn codex_review_request_watcher_delivers_sequential_wake_to_runtime_session() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-review-wake-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let queue_db = queue_db_path_for_state_file(&state_file);
    let poster = StubGitHubReviewPoster::successful().with_fresh_review(GitHubReviewMatch {
        source: "pull_review".to_owned(),
        created_at: "2026-06-14T02:31:00Z".to_owned(),
        id: Some(json!("PRR_kwRuntimeWake")),
        url: Some(
            "https://github.com/rajeshgoli/session-manager/pull/978#pullrequestreview-1".to_owned(),
        ),
        head_sha: Some("1111111111111111111111111111111111111111".to_owned()),
    });
    let app = router(
        AppState::new(AppConfig {
            paths: PathsConfig {
                state_file: state_file.display().to_string(),
            ..PathsConfig::default()
            },
            sm_send: SmSendConfig {
                db_path: queue_db.display().to_string(),
            },
            rust_core: RustCoreConfig {
                runtime_enabled: true,
                log_dir: Some(log_dir.display().to_string()),
                tmux_socket_name: Some(tmux_socket),
                runtime_command: Some(
                    r#"/bin/sh -lc 'while IFS= read -r line; do printf "runtime:%s\n" "$line"; done'"#
                        .to_owned(),
                ),
                runtime_prompt_mode: Some("stdin".to_owned()),
                runtime_start_settle_ms: Some(100),
                send_keys_settle_ms: Some(10.0),
                send_keys_settle_max_ms: Some(50.0),
                send_keys_max_chunk_chars: Some(128),
                ..RustCoreConfig::default()
            },
            ..AppConfig::default()
        })
        .with_github_review_poster(Arc::new(poster)),
    );

    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "notifyruntime",
            "name": "notify-runtime",
            "working_dir": working_dir.display().to_string(),
            "provider": "claude",
            "initial_message": "review wake initial"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    wait_for_output_contains(app.clone(), "notifyruntime", "runtime:review wake initial").await;

    let (status, payload) = post_json(
        app.clone(),
        "/review-requests",
        json!({
            "pr_number": 978,
            "repo": "rajeshgoli/session-manager",
            "notify_target": "notifyruntime",
            "poll_interval_seconds": 1,
            "retry_interval_seconds": 900
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let request_id = payload["id"].as_str().unwrap().to_owned();
    let expected_message = "[sm review] Review of PR #978 @ 1111111 is here: https://github.com/rajeshgoli/session-manager/pull/978#pullrequestreview-1";

    let mut completed = None;
    for _ in 0..30 {
        let conn = Connection::open(&queue_db).unwrap();
        let row: (String, Option<String>) = conn
            .query_row(
                r#"
                SELECT state, review_url
                FROM codex_review_request_registrations
                WHERE id = ?1
                "#,
                [&request_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let delivered_at: Option<String> = match conn
            .query_row(
                "SELECT delivered_at FROM message_queue WHERE target_session_id = 'notifyruntime' AND text = ?1",
                [expected_message],
                |row| row.get(0),
            )
            .optional()
        {
            Ok(value) => value.flatten(),
            Err(error) if error.to_string().contains("no such table: message_queue") => None,
            Err(error) => panic!("failed to query review wake message: {error}"),
        };
        if row.0 == "completed" && delivered_at.is_some() {
            completed = Some(row);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let completed = completed.expect("watcher should complete and deliver retained request");
    assert_eq!(
        completed.1.as_deref(),
        Some("https://github.com/rajeshgoli/session-manager/pull/978#pullrequestreview-1")
    );
    wait_for_output_contains(app, "notifyruntime", expected_message).await;
}

#[tokio::test]
async fn codex_review_request_recovery_spawns_active_watchers() {
    let Some(tmux) = live_notify_tmux("review-recover", "codex-fork-notify1") else {
        return;
    };
    let state_file = unique_temp_path();
    let queue_db = state_file.with_extension("codex-review-recover-watch.db");
    fs::write(
        &state_file,
        json!({
            "sessions": [
                {
                    "id": "notify1",
                    "name": "codex-fork-notify1",
                    "working_dir": "/repo/notify",
                    "tmux_session": "codex-fork-notify1",
                    "tmux_socket_name": tmux.0,
                    "log_file": "/tmp/notify1.log",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00Z",
                    "last_activity": "2026-06-01T00:01:00Z"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    create_active_codex_review_request_fixture_db(&queue_db, "recovered-watch", "notify1", 1);
    let poster = StubGitHubReviewPoster::successful().with_fresh_review(GitHubReviewMatch {
        source: "pull_review".to_owned(),
        created_at: "2026-06-14T02:31:00Z".to_owned(),
        id: Some(json!("PRR_kwRecovered")),
        url: Some(
            "https://github.com/rajeshgoli/session-manager/pull/971#pullrequestreview-1".to_owned(),
        ),
        head_sha: Some("1111111111111111111111111111111111111111".to_owned()),
    });
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.runtime_enabled = true;
    let _app = router(AppState::new(config).with_github_review_poster(Arc::new(poster)));

    let mut completed = None;
    for _ in 0..30 {
        let conn = Connection::open(&queue_db).unwrap();
        let row: (String, i64, Option<String>) = conn
            .query_row(
                r#"
                SELECT state, is_active, review_url
                FROM codex_review_request_registrations
                WHERE id = 'recovered-watch'
                "#,
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        if row.0 == "completed" {
            completed = Some(row);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let completed = completed.expect("recovered watcher should complete retained request");
    assert_eq!(completed.1, 0);
    assert_eq!(
        completed.2.as_deref(),
        Some("https://github.com/rajeshgoli/session-manager/pull/971#pullrequestreview-1")
    );

    let conn = Connection::open(&queue_db).unwrap();
    let message: String = conn
        .query_row(
            "SELECT text FROM message_queue WHERE target_session_id = 'notify1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        message,
        "[sm review] Review of PR #971 @ 1111111 is here: https://github.com/rajeshgoli/session-manager/pull/971#pullrequestreview-1"
    );
}

#[tokio::test]
async fn codex_review_request_recovery_backfills_missing_head_before_matching_review() {
    let Some(tmux) = live_notify_tmux("review-backfill", "notify1") else {
        return;
    };
    let state_file = unique_temp_path();
    let queue_db = state_file.with_extension("codex-review-recover-missing-head.db");
    fs::write(
        &state_file,
        json!({
            "sessions": [{
                "id": "notify1", "name": "notify1", "working_dir": "/repo/notify",
                "tmux_session": "notify1", "tmux_socket_name": tmux.0,
                "log_file": "/tmp/notify1.log", "status": "running",
                "created_at": "2026-06-01T00:00:00Z", "last_activity": "2026-06-01T00:01:00Z"
            }]
        })
        .to_string(),
    )
    .unwrap();
    create_active_codex_review_request_fixture_db(&queue_db, "missing-head", "notify1", 1);
    Connection::open(&queue_db)
        .unwrap()
        .execute(
            "UPDATE codex_review_request_registrations SET requested_head_sha = NULL WHERE id = 'missing-head'",
            [],
        )
        .unwrap();
    let poster = StubGitHubReviewPoster::successful().with_fresh_review(GitHubReviewMatch {
        source: "pull_review".to_owned(),
        created_at: "2026-06-14T02:31:00Z".to_owned(),
        id: Some(json!("PRR_kwBackfilled")),
        url: Some("https://example.test/review-backfilled".to_owned()),
        head_sha: Some("1111111111111111111111111111111111111111".to_owned()),
    });
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.runtime_enabled = true;
    let _app = router(AppState::new(config).with_github_review_poster(Arc::new(poster)));

    let mut row = None;
    for _ in 0..30 {
        let current = Connection::open(&queue_db)
            .unwrap()
            .query_row(
                "SELECT state, is_active, requested_head_sha, review_url FROM codex_review_request_registrations WHERE id = 'missing-head'",
                [],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .unwrap();
        if current.0 == "completed" {
            row = Some(current);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let row = row.expect("recovered watcher should backfill the head and complete");
    assert_eq!(row.1, 0);
    assert_eq!(
        row.2.as_deref(),
        Some("1111111111111111111111111111111111111111")
    );
    assert_eq!(
        row.3.as_deref(),
        Some("https://example.test/review-backfilled")
    );
    assert_eq!(queued_message_texts(&queue_db, "notify1").len(), 1);
}

#[tokio::test]
async fn codex_review_request_recovery_terminates_missing_notify_session() {
    let state_file = unique_temp_path();
    let queue_db = state_file.with_extension("codex-review-recover-missing-notify.db");
    fs::write(&state_file, json!({ "sessions": [] }).to_string()).unwrap();
    create_active_codex_review_request_fixture_db(&queue_db, "missing-notify", "notify-missing", 1);
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.runtime_enabled = true;
    let _app = router(AppState::new(config));

    let conn = Connection::open(&queue_db).unwrap();
    let row: (String, i64, Option<String>) = conn
        .query_row(
            r#"
            SELECT state, is_active, last_error
            FROM codex_review_request_registrations
            WHERE id = 'missing-notify'
            "#,
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(row.0, "notify_inactive");
    assert_eq!(row.1, 0);
    assert!(row
        .2
        .as_deref()
        .is_some_and(|reason| reason.contains("no longer exists or is retired")));
}

#[tokio::test]
async fn codex_review_request_recovery_terminates_retired_notify_session() {
    let state_file = unique_temp_path();
    let queue_db = state_file.with_extension("codex-review-recover-retired-notify.db");
    fs::write(
        &state_file,
        json!({
            "sessions": [{
                "id": "notify-stopped", "name": "notify-stopped", "working_dir": "/repo/notify",
                "tmux_session": "notify-stopped", "log_file": "/tmp/notify-stopped.log",
                "status": "stopped", "completion_status": "retired", "created_at": "2026-06-01T00:00:00Z",
                "last_activity": "2026-06-01T00:01:00Z"
            }]
        })
        .to_string(),
    )
    .unwrap();
    create_active_codex_review_request_fixture_db(&queue_db, "stopped-notify", "notify-stopped", 1);
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.runtime_enabled = true;
    let _app = router(AppState::new(config));

    let row: (String, i64) = Connection::open(&queue_db)
        .unwrap()
        .query_row(
            "SELECT state, is_active FROM codex_review_request_registrations WHERE id = 'stopped-notify'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(row, ("notify_inactive".to_owned(), 0));
}

#[tokio::test]
async fn codex_review_request_recovery_keeps_stopped_notify_session_active() {
    let state_file = unique_temp_path();
    let queue_db = state_file.with_extension("codex-review-recover-stopped-notify.db");
    fs::write(
        &state_file,
        json!({
            "sessions": [{
                "id": "notify-stopped", "name": "notify-stopped", "working_dir": "/repo/notify",
                "tmux_session": "notify-stopped", "log_file": "/tmp/notify-stopped.log",
                "status": "stopped", "created_at": "2026-06-01T00:00:00Z",
                "last_activity": "2026-06-01T00:01:00Z"
            }]
        })
        .to_string(),
    )
    .unwrap();
    create_active_codex_review_request_fixture_db(&queue_db, "stopped-notify", "notify-stopped", 1);
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.runtime_enabled = true;
    let _app = router(
        AppState::new(config)
            .with_github_review_poster(Arc::new(StubGitHubReviewPoster::successful())),
    );

    let row: (String, i64) = Connection::open(&queue_db)
        .unwrap()
        .query_row(
            "SELECT state, is_active FROM codex_review_request_registrations WHERE id = 'stopped-notify'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_ne!(row.0, "notify_inactive");
    assert_eq!(row.1, 1, "a restorable stopped session keeps its request");
}

#[tokio::test]
async fn codex_review_request_recovery_applies_new_silence_rule_to_old_requests() {
    let state_file = unique_temp_path();
    let queue_db = state_file.with_extension("codex-review-recover-expired.db");
    fs::write(
        &state_file,
        json!({
            "sessions": [{
                "id": "notify1", "name": "notify1", "working_dir": "/repo/notify",
                "tmux_session": "notify1", "log_file": "/tmp/notify1.log", "status": "running",
                "created_at": "2026-06-01T00:00:00Z", "last_activity": "2026-06-01T00:01:00Z"
            }]
        })
        .to_string(),
    )
    .unwrap();
    create_active_codex_review_request_fixture_db(&queue_db, "expired-review", "notify1", 1);
    Connection::open(&queue_db)
        .unwrap()
        .execute(
            "UPDATE codex_review_request_registrations SET requested_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-61 minutes'), latest_request_posted_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-61 minutes') WHERE id = 'expired-review'",
            [],
        )
        .unwrap();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.runtime_enabled = true;
    let _app = router(
        AppState::new(config)
            .with_github_review_poster(Arc::new(StubGitHubReviewPoster::successful())),
    );

    for _ in 0..30 {
        let state: String = Connection::open(&queue_db)
            .unwrap()
            .query_row(
                "SELECT state FROM codex_review_request_registrations WHERE id = 'expired-review'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        if state == "no_reviewer" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let row: (String, i64, Option<String>) = Connection::open(&queue_db)
        .unwrap()
        .query_row(
            "SELECT state, is_active, last_error FROM codex_review_request_registrations WHERE id = 'expired-review'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(row.0, "no_reviewer");
    assert_eq!(row.1, 0);
    assert!(row
        .2
        .is_some_and(|reason| reason.contains("no response in 5 minutes")));
    let message: String = Connection::open(&queue_db)
        .unwrap()
        .query_row(
            "SELECT text FROM message_queue WHERE target_session_id = 'notify1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        message.starts_with("[sm review] No reviewer could take PR #971 @ 1111111."),
        "{message}"
    );
}

#[tokio::test]
async fn legacy_review_request_uses_silence_deadline_despite_oversized_poll_interval() {
    let Some(tmux) = live_notify_tmux("review-ttl", "notify1") else {
        return;
    };
    let state_file = unique_temp_path();
    let queue_db = state_file.with_extension("codex-review-bounded-ttl.db");
    fs::write(
        &state_file,
        json!({
            "sessions": [{
                "id": "notify1", "name": "notify1", "working_dir": "/repo/notify",
                "tmux_session": "notify1", "tmux_socket_name": tmux.0,
                "log_file": "/tmp/notify1.log", "status": "running",
                "created_at": "2026-06-01T00:00:00Z", "last_activity": "2026-06-01T00:01:00Z"
            }]
        })
        .to_string(),
    )
    .unwrap();
    create_active_codex_review_request_fixture_db(&queue_db, "bounded-expiry", "notify1", i64::MAX);
    Connection::open(&queue_db)
        .unwrap()
        .execute(
            "UPDATE codex_review_request_registrations SET latest_request_posted_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-6 minutes') WHERE id = 'bounded-expiry'",
            [],
        )
        .unwrap();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.runtime_enabled = true;
    let poster = StubGitHubReviewPoster::successful();
    let _app = router(AppState::new(config).with_github_review_poster(Arc::new(poster)));

    let mut finished = false;
    for _ in 0..30 {
        let row: (String, i64) = Connection::open(&queue_db)
            .unwrap()
            .query_row(
                "SELECT state, is_active FROM codex_review_request_registrations WHERE id = 'bounded-expiry'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        if row == ("no_reviewer".to_owned(), 0) {
            finished = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        finished,
        "the new five-minute silence rule must preempt an extreme legacy poll interval"
    );
}

#[tokio::test]
async fn codex_review_request_create_returns_actionable_conflict_for_other_owner() {
    let state_file = unique_temp_path();
    let queue_db = state_file.with_extension("codex-review-create-duplicate.db");
    fs::write(
        &state_file,
        json!({
            "sessions": [
                {
                    "id": "notify1",
                    "name": "codex-fork-notify1",
                    "working_dir": "/repo/notify",
                    "tmux_session": "codex-fork-notify1",
                    "log_file": "/tmp/notify1.log",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00Z",
                    "last_activity": "2026-06-01T00:01:00Z"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    create_codex_review_request_fixture_db(&queue_db);
    let poster = StubGitHubReviewPoster::successful();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config).with_github_review_poster(Arc::new(poster.clone())));

    let (status, payload) = post_json(
        app,
        "/review-requests",
        json!({
            "pr_number": 830,
            "repo": "rajeshgoli/session-manager",
            "notify_target": "notify1"
        }),
    )
    .await;

    assert_eq!(status, StatusCode::CONFLICT);
    assert!(payload["detail"].as_str().unwrap().contains("active-old"));
    assert!(payload["detail"].as_str().unwrap().contains("cancel it"));
    assert!(poster.calls().is_empty());
}

#[tokio::test]
async fn codex_review_request_supersedes_same_owner_stale_head_and_ignores_late_completion() {
    let state_file = unique_temp_path();
    let queue_db = state_file.with_extension("codex-review-supersede.db");
    fs::write(
        &state_file,
        json!({
            "sessions": [{
                "id": "notify1", "name": "notify1", "working_dir": "/repo/notify",
                "tmux_session": "notify1", "log_file": "/tmp/notify1.log", "status": "running",
                "created_at": "2026-06-01T00:00:00Z", "last_activity": "2026-06-01T00:01:00Z"
            }]
        })
        .to_string(),
    )
    .unwrap();
    let poster = StubGitHubReviewPoster::successful();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config).with_github_review_poster(Arc::new(poster.clone())));

    let (status, first) = post_json(
        app.clone(),
        "/review-requests",
        json!({
            "pr_number": 992, "repo": "rajeshgoli/session-manager", "notify_target": "notify1",
            "poll_interval_seconds": 1, "retry_interval_seconds": 900
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let first_id = first["id"].as_str().unwrap().to_owned();
    let (status, repeated) = post_json(
        app.clone(),
        "/review-requests",
        json!({
            "pr_number": 992, "repo": "rajeshgoli/session-manager", "notify_target": "notify1",
            "poll_interval_seconds": 1, "retry_interval_seconds": 900
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(repeated["id"], first_id);
    assert_eq!(
        poster.calls().len(),
        1,
        "same-head retry must not post another trigger"
    );
    poster.push_fresh_review(GitHubReviewMatch {
        source: "review".to_owned(),
        created_at: "2026-06-14T02:31:00Z".to_owned(),
        id: Some(json!(991)),
        url: Some("https://example.test/review-a".to_owned()),
        head_sha: Some("1111111111111111111111111111111111111111".to_owned()),
    });
    poster.set_current_head("2222222222222222222222222222222222222222");
    let (status, second) = post_json(
        app,
        "/review-requests",
        json!({
            "pr_number": 992, "repo": "rajeshgoli/session-manager", "notify_target": "notify1",
            "poll_interval_seconds": 1, "retry_interval_seconds": 900
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let second_id = second["id"].as_str().unwrap().to_owned();
    assert_ne!(first_id, second_id);

    tokio::time::sleep(Duration::from_millis(1200)).await;
    let conn = Connection::open(&queue_db).unwrap();
    let first_row: (String, i64, Option<String>) = conn.query_row(
        "SELECT state, is_active, superseded_by_request_id FROM codex_review_request_registrations WHERE id = ?1",
        [&first_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).unwrap();
    assert_eq!(
        first_row,
        ("superseded".to_owned(), 0, Some(second_id.clone()))
    );
    assert!(queued_message_texts(&queue_db, "notify1").is_empty());
    drop(conn);

    poster.push_fresh_review(GitHubReviewMatch {
        source: "review".to_owned(),
        created_at: "2026-06-14T02:32:00Z".to_owned(),
        id: Some(json!(992)),
        url: Some("https://example.test/review-b".to_owned()),
        head_sha: Some("2222222222222222222222222222222222222222".to_owned()),
    });
    for _ in 0..30 {
        let conn = Connection::open(&queue_db).unwrap();
        let state: String = conn
            .query_row(
                "SELECT state FROM codex_review_request_registrations WHERE id = ?1",
                [&second_id],
                |row| row.get(0),
            )
            .unwrap();
        if state == "completed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let conn = Connection::open(&queue_db).unwrap();
    let state: String = conn
        .query_row(
            "SELECT state FROM codex_review_request_registrations WHERE id = ?1",
            [&second_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "completed");
    assert_eq!(queued_message_texts(&queue_db, "notify1").len(), 1);
}

#[tokio::test]
async fn codex_review_request_create_preserves_validation_errors_and_write_gate() {
    let state_file = unique_temp_path();
    let queue_db = state_file.with_extension("codex-review-create-errors.db");
    fs::write(
        &state_file,
        json!({
            "sessions": [
                {
                    "id": "notify1",
                    "name": "codex-fork-notify1",
                    "working_dir": "/repo/notify",
                    "tmux_session": "codex-fork-notify1",
                    "log_file": "/tmp/notify1.log",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00Z",
                    "last_activity": "2026-06-01T00:01:00Z"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let disabled_app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    }));
    let (status, payload) = post_json(
        disabled_app,
        "/review-requests",
        json!({
            "pr_number": 967,
            "repo": "rajeshgoli/session-manager",
            "notify_target": "notify1"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(payload["detail"], "Rust core writes are disabled");

    let poster = StubGitHubReviewPoster::failing("gh pr comment failed: denied");
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config).with_github_review_poster(Arc::new(poster.clone())));

    let (status, payload) = post_json(
        app.clone(),
        "/review-requests",
        json!({
            "pr_number": 967,
            "repo": "rajeshgoli/session-manager",
            "notify_target": "missing"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload["detail"], "Notify target not found");
    assert!(poster.calls().is_empty());

    let (status, payload) = post_json(
        app.clone(),
        "/review-requests",
        json!({
            "pr_number": 967,
            "repo": "rajeshgoli/session-manager",
            "notify_target": "notify1",
            "poll_interval_seconds": 0
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(payload["detail"], "poll_interval_seconds must be > 0");
    assert!(poster.calls().is_empty());

    let (status, payload) = post_json(
        app.clone(),
        "/review-requests",
        json!({
            "pr_number": 967,
            "repo": "rajeshgoli/session-manager",
            "notify_target": "notify1",
            "poll_interval_seconds": i64::MAX
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        payload["detail"],
        "poll_interval_seconds must be <= the 3600 second review TTL"
    );
    assert!(poster.calls().is_empty());

    let (status, payload) = post_json(
        app.clone(),
        "/review-requests",
        json!({
            "pr_number": 0,
            "repo": "rajeshgoli/session-manager",
            "notify_target": "notify1"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(payload["detail"], "pr_number must be > 0");
    assert!(poster.calls().is_empty());

    let (status, payload) = post_json(
        app,
        "/review-requests",
        json!({
            "pr_number": 967,
            "repo": "rajeshgoli/session-manager",
            "notify_target": "notify1"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["state"], "active");
    assert_eq!(payload["step_index"], 1);
    assert_eq!(
        payload["last_error"],
        "failed to start: gh pr comment failed: denied"
    );
    assert_eq!(
        poster.calls(),
        vec![("rajeshgoli/session-manager".to_owned(), 967, None)]
    );
    assert!(queue_db.exists());
}

#[tokio::test]
async fn codex_review_request_create_surfaces_transport_failure_as_bad_gateway() {
    let state_file = unique_temp_path();
    let queue_db = state_file.with_extension("codex-review-create-transport.db");
    fs::write(
        &state_file,
        json!({
            "sessions": [{
                "id": "notify1",
                "name": "codex-fork-notify1",
                "working_dir": "/repo/notify",
                "tmux_session": "codex-fork-notify1",
                "log_file": "/tmp/notify1.log",
                "status": "running",
                "created_at": "2026-06-01T00:00:00Z",
                "last_activity": "2026-06-01T00:01:00Z"
            }]
        })
        .to_string(),
    )
    .unwrap();
    let poster = StubGitHubReviewPoster::failing(
        "GitHub transport failure after 3 attempts: tls: failed to verify certificate: x509: certificate signed by unknown authority",
    );
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config).with_github_review_poster(Arc::new(poster.clone())));

    let (status, payload) = post_json(
        app,
        "/review-requests",
        json!({
            "pr_number": 967,
            "repo": "rajeshgoli/session-manager",
            "notify_target": "notify1"
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["state"], "active");
    assert_eq!(payload["step_index"], 1);
    assert!(payload["last_error"]
        .as_str()
        .unwrap()
        .starts_with("failed to start: GitHub transport failure after 3 attempts: tls:"));
    assert_eq!(poster.calls().len(), 1);
    assert!(queue_db.exists());
}

#[tokio::test]
async fn codex_review_request_cancel_preserves_missing_and_write_gate_errors() {
    let state_file = unique_temp_path();
    let queue_db = state_file.with_extension("codex-review-cancel-gates.db");
    fs::write(&state_file, json!({ "sessions": [] }).to_string()).unwrap();
    create_codex_review_request_fixture_db(&queue_db);
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    }));

    let (status, payload) =
        delete_json(app.clone(), "/review-requests/active-old", json!({})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(payload["detail"], "Rust core writes are disabled");
    let (status, payload) = get_json(app.clone(), "/review-requests/active-old").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["state"], "completed");
    assert_eq!(payload["is_active"], true);

    let mut write_config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    write_config.rust_core.fixture_writes_enabled = true;
    let write_app = router(AppState::new(write_config));
    let (status, payload) = delete_json(write_app, "/review-requests/missing", json!({})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload["detail"], "Codex review request not found");
}

#[tokio::test]
async fn codex_review_requests_unknown_notify_target_returns_404() {
    let state_file = unique_temp_path();
    let queue_db = state_file.with_extension("codex-review-requests-empty.db");
    fs::write(&state_file, json!({ "sessions": [] }).to_string()).unwrap();
    create_codex_review_request_fixture_db(&queue_db);
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    }));

    let (status, payload) = get_json(app, "/review-requests?notify_target=missing").await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload["detail"], "Notify target not found");
}

#[tokio::test]
async fn codex_review_requests_rejects_public_host_without_auth() {
    let state_file = unique_temp_path();
    fs::write(&state_file, json!({ "sessions": [] }).to_string()).unwrap();
    let app = router(AppState::new(config_with_state_file_and_auth(&state_file)));

    let (status, payload) =
        get_json_with_host(app.clone(), "/review-requests", "sm.example.com").await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(payload["detail"], "Authentication required");
    assert_eq!(
        payload["login_url"],
        "/auth/google/login?next=%2Freview-requests"
    );

    let (status, payload) =
        get_json_with_host(app.clone(), "/review-requests/active-old", "sm.example.com").await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(payload["detail"], "Authentication required");
    assert_eq!(
        payload["login_url"],
        "/auth/google/login?next=%2Freview-requests%2Factive-old"
    );

    let (status, payload) = json_request_with_headers_and_peer(
        app,
        "DELETE",
        "/review-requests/active-old",
        json!({}),
        &[("host", "sm.example.com")],
        Some(SocketAddr::from(([203, 0, 113, 10], 49152))),
    )
    .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(payload["detail"], "Authentication required");
    assert_eq!(
        payload["login_url"],
        "/auth/google/login?next=%2Freview-requests%2Factive-old"
    );
}

#[tokio::test]
async fn queue_jobs_missing_db_returns_empty_jobs() {
    let state_file = unique_temp_path();
    let queue_state_dir = state_file.with_extension("missing-queue-runner");
    fs::write(&state_file, json!({ "sessions": [] }).to_string()).unwrap();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 0,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, payload) = get_json(app, "/queue-jobs").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload, json!({ "jobs": [], "agent_process_kills": [] }));

    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 0,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        ..AppConfig::default()
    }));
    let (status, payload) = get_json(app, "/queue-jobs/missing").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload["detail"], "Queue job not found");
}

#[tokio::test]
async fn queue_jobs_lists_rows_with_filters_and_session_names() {
    let state_file = unique_temp_path();
    let queue_state_dir = state_file.with_extension("queue-runner");
    fs::write(
        &state_file,
        json!({
            "sessions": [
                {
                    "id": "requester1",
                    "name": "codex-fork-requester1",
                    "working_dir": "/repo/requester",
                    "tmux_session": "codex-fork-requester1",
                    "log_file": "/tmp/requester1.log",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00Z",
                    "last_activity": "2026-06-01T00:01:00Z",
                    "provider": "codex-fork",
                    "friendly_name": "stale requester",
                    "friendly_name_updated_at_ns": 10,
                    "native_title": "native requester",
                    "native_title_updated_at_ns": 20
                },
                {
                    "id": "notify1",
                    "name": "codex-fork-notify1",
                    "working_dir": "/repo/notify",
                    "tmux_session": "codex-fork-notify1",
                    "log_file": "/tmp/notify1.log",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00Z",
                    "last_activity": "2026-06-01T00:01:00Z",
                    "native_title": "native notify"
                },
                {
                    "id": "notify2",
                    "name": "codex-fork-notify2",
                    "working_dir": "/repo/notify",
                    "tmux_session": "codex-fork-notify2",
                    "log_file": "/tmp/notify2.log",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00Z",
                    "last_activity": "2026-06-01T00:01:00Z"
                }
            ],
            "agent_registrations": [
                {
                    "role": "reviewer",
                    "session_id": "notify1",
                    "created_at": "2026-06-01T00:02:00Z"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    create_queue_jobs_fixture_db(&queue_state_dir);
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 0,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, payload) = get_json(app.clone(), "/queue-jobs").await;
    assert_eq!(status, StatusCode::OK);
    let jobs = payload["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0]["id"], "job-pending");
    assert_eq!(jobs[0]["type"], "tests");
    assert_eq!(jobs[0]["requester_name"], "native requester");
    assert_eq!(jobs[0]["notify_name"], "reviewer");
    assert_eq!(jobs[0]["argv"], json!(["cargo", "test"]));
    assert_eq!(jobs[0]["script_path"], Value::Null);
    assert_eq!(jobs[0]["holding_reason"], "memory");
    assert_eq!(jobs[1]["id"], "job-running");
    assert_eq!(jobs[1]["notify_name"], "codex-fork-notify2");
    assert_eq!(jobs[1]["script_path"], "/tmp/run-perf.sh");
    assert_eq!(jobs[1]["pid"], 4242);

    let (status, payload) = get_json(app.clone(), "/queue-jobs/job-pending").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], "job-pending");
    assert_eq!(payload["type"], "tests");
    assert_eq!(payload["requester_name"], "native requester");
    assert_eq!(payload["notify_name"], "reviewer");
    assert_eq!(payload["argv"], json!(["cargo", "test"]));
    assert_eq!(payload["holding_reason"], "memory");
    assert_eq!(payload["holding"]["summary"], "waiting for memory");
    assert_eq!(payload["holding"]["detail"], "Scheduler hold: memory.");

    let (status, payload) = get_json(app.clone(), "/queue-jobs/missing").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload["detail"], "Queue job not found");

    let (status, payload) =
        get_json(app.clone(), "/queue-jobs?notify_target=notify1&type=tests").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["jobs"].as_array().unwrap().len(), 1);
    assert_eq!(payload["jobs"][0]["id"], "job-pending");

    let (status, payload) =
        get_json(app.clone(), "/queue-jobs?notify_target=reviewer&type=tests").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["jobs"].as_array().unwrap().len(), 1);
    assert_eq!(payload["jobs"][0]["id"], "job-pending");

    let (status, payload) = get_json(app.clone(), "/queue-jobs?state=done").await;
    assert_eq!(status, StatusCode::OK);
    let failed_job = payload["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == "job-failed")
        .unwrap();
    assert_eq!(failed_job["requester_session_id"], "missing-requester");
    assert_eq!(failed_job["requester_name"], Value::Null);
    let done_ids = payload["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(done_ids, vec!["job-succeeded", "job-failed"]);

    let (status, payload) = get_json(app.clone(), "/queue-jobs?state=active").await;
    assert_eq!(status, StatusCode::OK);
    let active_ids = payload["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(active_ids, vec!["job-pending", "job-running"]);

    let (status, payload) = get_json(app.clone(), "/queue-jobs?state=succeeded").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["jobs"].as_array().unwrap().len(), 1);
    assert_eq!(payload["jobs"][0]["id"], "job-succeeded");

    let (status, payload) = get_json(app, "/queue-jobs?include_terminal=true").await;
    assert_eq!(status, StatusCode::OK);
    let all_ids = payload["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        all_ids,
        vec!["job-pending", "job-running", "job-succeeded", "job-failed"]
    );
}

#[tokio::test]
async fn queue_delivery_obligation_lasts_until_delivery_and_ignores_stopped_targets() {
    use sm_server::queue::QueueMessageMetadata;
    use sm_server::watch_view::display_state;

    let state_file = write_session_fixture();
    let mut raw: Value = serde_json::from_slice(&fs::read(&state_file).unwrap()).unwrap();
    let mut live = raw["sessions"][0].clone();
    live["status"] = json!("idle");
    let mut stopped = live.clone();
    stopped["id"] = json!("stopped1");
    stopped["status"] = json!("stopped");
    let mut retired = live.clone();
    retired["id"] = json!("retired1");
    retired["completion_status"] = json!("retired");
    raw["sessions"] = json!([live, stopped, retired]);
    fs::write(&state_file, raw.to_string()).unwrap();
    let queue_dir = state_file.with_extension("delivery-jobs");
    create_queue_jobs_fixture_db(&queue_dir);
    let conn = Connection::open(queue_dir.join("queue_runner.db")).unwrap();
    conn.execute("DELETE FROM queue_jobs WHERE id != 'job-succeeded'", [])
        .unwrap();
    let message_path = state_file.with_extension("delivery-messages.db");
    let queue = RetainedQueueStore::new(message_path.clone());
    // The message's recipient wins over the job's original notify target,
    // including after handoff. Revived jobs use a suffixed completion id.
    for (id, target, category) in [
        (
            "queue-completion-job-succeeded-revived-2026-06-01",
            "run12345",
            "queue-completion",
        ),
        (
            "queue-completion-job-succeeded",
            "stopped1",
            "queue-completion",
        ),
        (
            "queue-completion-job-succeeded-revived-retired",
            "retired1",
            "queue-completion",
        ),
        ("unrelated", "run12345", "other"),
    ] {
        queue
            .enqueue_message_once_with_metadata(
                id,
                target,
                "result",
                "sequential",
                QueueMessageMetadata {
                    message_category: Some(category.to_owned()),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..Default::default()
        },
        sm_send: SmSendConfig {
            db_path: message_path.display().to_string(),
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_dir.display().to_string(),
            configured: true,
            ..Default::default()
        },
        ..Default::default()
    }));
    let (status, feed) = get_json(app.clone(), "/session-obligations").await;
    assert_eq!(status, StatusCode::OK);
    let entries = feed["sessions"].as_array().unwrap();
    assert!(!entries
        .iter()
        .any(|entry| matches!(entry["session_id"].as_str(), Some("stopped1" | "retired1"))));
    let entry = entries
        .iter()
        .find(|entry| entry["session_id"] == "run12345")
        .unwrap();
    assert_eq!(
        entry["waiting_on"],
        json!([{
            "kind": "queue_delivery", "id": "job-succeeded",
            "label": "Waiting on queue delivery · done tests", "since": "2026-06-01T00:02:20"
        }])
    );
    assert_eq!(entry["waiting_since"], "2026-06-01T00:02:20");
    assert_eq!(
        display_state(&json!({"activity_state":"idle"}), Some(entry)),
        "waiting"
    );

    queue
        .mark_delivered("queue-completion-job-succeeded-revived-2026-06-01")
        .unwrap();
    let (_, feed) = get_json(app, "/session-obligations").await;
    let entry = feed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["session_id"] == "run12345");
    assert_eq!(
        display_state(&json!({"activity_state":"idle"}), entry),
        "idle"
    );
}

#[tokio::test]
async fn queue_job_log_reads_a_bounded_derived_tail() {
    let state_file = unique_temp_path();
    let queue_state_dir = state_file.with_extension("queue-runner-log");
    fs::write(&state_file, json!({ "sessions": [] }).to_string()).unwrap();
    create_queue_jobs_fixture_db(&queue_state_dir);
    let logs_dir = queue_state_dir.join("logs");
    fs::create_dir_all(&logs_dir).unwrap();
    fs::write(logs_dir.join("job-pending.log"), "one\ntwo\nthree\n").unwrap();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 0,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, payload) = get_json(app.clone(), "/queue-jobs/cargo%20tests").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], "job-pending");
    let (status, payload) = get_json(app.clone(), "/queue-jobs/cargo%20tests/log?lines=2").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["text"], "two\nthree\n");
    let (status, payload) = get_json(app.clone(), "/session-obligations").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["schema_version"], 4);
    assert_eq!(payload["sessions"].as_array().unwrap().len(), 2);
    assert_eq!(payload["sessions"][0]["session_id"], "notify1");
    assert_eq!(
        payload["sessions"][0]["waiting_on"][0]["label"],
        "cargo tests"
    );
    let conn = Connection::open(queue_state_dir.join("queue_runner.db")).unwrap();
    conn.execute(
        "UPDATE queue_jobs SET label = 'cargo tests' WHERE id = 'job-running'",
        [],
    )
    .unwrap();
    let (status, payload) = get_json(app.clone(), "/queue-jobs/cargo%20tests").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(payload["detail"].as_str().unwrap().contains("ambiguous"));

    let (status, payload) = get_json(app.clone(), "/queue-jobs/job-pending/log?lines=2").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["job_id"], "job-pending");
    assert_eq!(payload["lines"], 2);
    assert_eq!(payload["text"], "two\nthree\n");
    assert_eq!(
        payload["log_path"],
        logs_dir.join("job-pending.log").display().to_string()
    );

    let (status, payload) = get_json(app.clone(), "/queue-jobs/job-pending/log?lines=0").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(payload["detail"], "lines must be between 1 and 10000");

    let (status, payload) = get_json(app.clone(), "/queue-jobs/job-running/log").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload["detail"], "Queue job log not found");

    let (status, payload) = get_json(app, "/queue-jobs/missing/log").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload["detail"], "Queue job not found");
}

#[tokio::test]
async fn queue_jobs_uses_custom_state_file_relative_dir_by_default() {
    let base_dir = unique_temp_path().with_extension("queue-job-state-dir");
    fs::create_dir_all(&base_dir).unwrap();
    let state_file = base_dir.join("sessions.json");
    let config_file = base_dir.join("config.yaml");
    fs::write(&state_file, json!({ "sessions": [] }).to_string()).unwrap();
    fs::write(
        &config_file,
        format!("paths:\n  state_file: \"{}\"\n", state_file.display()),
    )
    .unwrap();
    create_queue_jobs_fixture_db(&base_dir.join("queue-runner"));
    let app = router(AppState::new(
        AppConfig::load_from_path(&config_file).unwrap(),
    ));

    let (status, payload) = get_json(app, "/queue-jobs").await;

    assert_eq!(status, StatusCode::OK);
    let jobs = payload["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0]["id"], "job-pending");
    assert_eq!(jobs[1]["id"], "job-running");
}

#[tokio::test]
async fn queue_jobs_derives_state_dir_for_direct_custom_state_config() {
    let base_dir = unique_temp_path().with_extension("queue-job-direct-state-dir");
    fs::create_dir_all(&base_dir).unwrap();
    let state_file = base_dir.join("sessions.json");
    fs::write(&state_file, json!({ "sessions": [] }).to_string()).unwrap();
    create_queue_jobs_fixture_db(&base_dir.join("queue-runner"));
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, payload) = get_json(app, "/queue-jobs").await;

    assert_eq!(status, StatusCode::OK);
    let jobs = payload["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0]["id"], "job-pending");
    assert_eq!(jobs[1]["id"], "job-running");
}

#[tokio::test]
async fn queue_jobs_unknown_notify_target_returns_404() {
    let state_file = unique_temp_path();
    let queue_state_dir = state_file.with_extension("queue-runner-empty");
    fs::write(&state_file, json!({ "sessions": [] }).to_string()).unwrap();
    create_queue_jobs_fixture_db(&queue_state_dir);
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 0,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, payload) = get_json(app, "/queue-jobs?notify_target=missing").await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload["detail"], "Notify target not found");
}

#[tokio::test]
async fn queue_jobs_rejects_public_host_without_auth() {
    let state_file = unique_temp_path();
    fs::write(&state_file, json!({ "sessions": [] }).to_string()).unwrap();
    let app = router(AppState::new(config_with_state_file_and_auth(&state_file)));

    let (status, payload) = get_json_with_host(app, "/queue-jobs", "sm.example.com").await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(payload["detail"], "Authentication required");
    assert_eq!(
        payload["login_url"],
        "/auth/google/login?next=%2Fqueue-jobs"
    );

    let app = router(AppState::new(config_with_state_file_and_auth(&state_file)));
    let (status, payload) =
        get_json_with_host(app, "/queue-jobs/job-pending", "sm.example.com").await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(payload["detail"], "Authentication required");
    assert_eq!(
        payload["login_url"],
        "/auth/google/login?next=%2Fqueue-jobs%2Fjob-pending"
    );
}

#[tokio::test]
async fn queue_job_create_is_disabled_by_default() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-create-disabled");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 0,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, payload) = post_json(
        app,
        "/queue-jobs",
        json!({
            "type": "tests",
            "argv": ["echo", "disabled"],
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345"
        }),
    )
    .await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(payload["detail"], "Rust core writes are disabled");
    assert!(!queue_state_dir.join("queue_runner.db").exists());
}

#[tokio::test]
async fn queue_job_create_persists_pending_job_and_files() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-create");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 0,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, payload) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "tests",
            "label": "api queue",
            "argv": ["echo", "hello queue"],
            "cwd": working_dir.display().to_string(),
            "env": {"EXTRA": "1"},
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 5
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let job_id = payload["id"].as_str().unwrap();
    assert!(job_id.starts_with("job_"));
    assert_eq!(payload["type"], "tests");
    assert_eq!(payload["label"], "api queue");
    assert_eq!(payload["requester_session_id"], "run12345");
    assert_eq!(payload["notify_session_id"], "run12345");
    assert_eq!(payload["notify_name"], "Runner Native");
    assert_eq!(payload["argv"], json!(["echo", "hello queue"]));
    assert_eq!(payload["script_path"], Value::Null);
    assert_eq!(payload["timeout_seconds"], 5);
    assert_eq!(payload["state"], "pending");
    assert_eq!(payload["holding_reason"], Value::Null);
    assert!(payload["queued_at"].as_str().unwrap().ends_with('Z'));
    assert_eq!(payload["started_at"], Value::Null);
    assert_eq!(payload["finished_at"], Value::Null);
    assert!(payload["log_path"]
        .as_str()
        .unwrap()
        .contains(&format!("logs/{job_id}.log")));

    let db_path = queue_state_dir.join("queue_runner.db");
    let conn = Connection::open(&db_path).unwrap();
    let row = conn
        .query_row(
            "SELECT id, type, label, notify_session_id, argv_json, env_json, state, exit_code_path, wrapper_path FROM queue_jobs WHERE id = ?1",
            [&job_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, String>(8)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(row.0, job_id);
    assert_eq!(row.1, "tests");
    assert_eq!(row.2, "api queue");
    assert_eq!(row.3, "run12345");
    assert_eq!(row.4, r#"["echo","hello queue"]"#);
    assert_eq!(row.5, r#"{"EXTRA":"1"}"#);
    assert_eq!(row.6, "pending");
    assert!(PathBuf::from(&row.7).ends_with(format!("{job_id}/exit.code")));
    let wrapper_path = PathBuf::from(row.8);
    let wrapper = fs::read_to_string(&wrapper_path).unwrap();
    assert!(wrapper.contains("cd "));
    assert!(wrapper.contains("export 'EXTRA'='1'"));
    assert!(wrapper.contains("'echo' 'hello queue'"));
    assert!(wrapper.contains("exit.code"));

    let (status, detail) = get_json(app.clone(), &format!("/queue-jobs/{job_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["id"], job_id);
    assert_eq!(detail["state"], "pending");

    let (status, list) = get_json(app, "/queue-jobs?notify_target=run12345").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["jobs"][0]["id"], job_id);
}

#[tokio::test]
async fn queue_job_create_validates_request_shape() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-create-validation");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 0,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, payload) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "tests",
            "argv": ["echo", "missing notify"],
            "cwd": working_dir.display().to_string()
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        payload["detail"],
        "notify_target or requester_session_id is required"
    );

    let (status, payload) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "unknown",
            "argv": ["echo", "bad type"],
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(payload["detail"], "unknown queue job type: unknown");

    let (status, payload) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "tests",
            "argv": ["echo", "both"],
            "script": "echo both",
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        payload["detail"],
        "exactly one of argv or script is required"
    );

    let (status, payload) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "perf",
            "argv": ["echo", "missing budgets"],
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        payload["detail"],
        "perf jobs require explicit timeout_seconds, cpu_percent, and memory_bytes budgets"
    );

    let (status, payload) = post_json(
        app,
        "/queue-jobs",
        json!({
            "type": "tests",
            "script": "echo missing cwd",
            "cwd": working_dir.join("missing").display().to_string(),
            "notify_target": "run12345"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(payload["detail"]
        .as_str()
        .unwrap()
        .starts_with("cwd does not exist or is not a directory:"));
}

#[tokio::test]
async fn queue_job_create_runs_when_runtime_enabled() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-runtime");
    let message_queue_db = state_file.with_extension("queue-runtime-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 0,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: message_queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.runtime_enabled = true;
    let app = router(AppState::new(config));

    let (status, payload) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "tests",
            "label": "runtime queue",
            "argv": ["/bin/zsh", "-lc", "printf queue-runtime-ok"],
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 5
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let job_id = payload["id"].as_str().unwrap().to_owned();
    assert!(matches!(
        payload["state"].as_str(),
        Some("running" | "succeeded")
    ));
    let final_payload = wait_for_queue_job_state(app, &job_id, &["succeeded"]).await;
    assert_eq!(final_payload["exit_code"], 0);
    assert!(final_payload["started_at"].as_str().is_some());
    assert!(final_payload["finished_at"].as_str().is_some());
    assert!(final_payload["pid"].as_i64().unwrap_or_default() > 0);
    assert_eq!(
        fs::read_to_string(queue_state_dir.join(format!("logs/{job_id}.log"))).unwrap(),
        "queue-runtime-ok"
    );
    assert!(queue_job_completion_notified_at(&queue_state_dir, &job_id).is_some());
    let notifications = queued_message_texts(&message_queue_db, "run12345");
    assert_eq!(notifications.len(), 1);
    assert!(queue_completion_matches(
        &notifications[0],
        &job_id,
        "succeeded"
    ));
    assert!(notifications[0].contains(" exit=0 "));
    assert!(notifications[0].contains(&format!(
        "Log: {}",
        final_payload["log_path"].as_str().unwrap()
    )));
    assert!(!notifications[0].contains("queue-runtime-ok"));
    assert!(!notifications[0].contains("log tail:"));
}

#[tokio::test]
async fn queue_job_runtime_respects_configured_max_running_jobs() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-configured-cap");
    let message_queue_db = state_file.with_extension("queue-configured-cap-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 0,
            max_running_jobs: 1,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: message_queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.runtime_enabled = true;
    let app = router(AppState::new(config));

    let (status, first) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "tests",
            "label": "configured cap first",
            "script": gated_script("first.release", "printf first-end"),
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 60
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let first_id = first["id"].as_str().unwrap().to_owned();
    let first_running = wait_for_queue_job_state(app.clone(), &first_id, &["running"]).await;
    assert_eq!(first_running["state"], "running");

    let (status, second) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "tests",
            "label": "configured cap second",
            "script": "printf second-started",
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 5
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let second_id = second["id"].as_str().unwrap().to_owned();
    assert_eq!(second["state"], "pending");
    assert_eq!(second["holding_reason"], "concurrency_cap");

    release_gate(&working_dir, "first.release");
    let first_final = wait_for_queue_job_state(app.clone(), &first_id, &["succeeded"]).await;
    assert_eq!(first_final["exit_code"], 0);
    let second_final = wait_for_queue_job_state(app, &second_id, &["succeeded"]).await;
    assert_eq!(second_final["exit_code"], 0);
    assert_eq!(second_final["holding_reason"], Value::Null);
}

#[tokio::test]
async fn queue_job_runtime_applies_configured_type_cap_and_default_timeout() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-configured-type");
    let message_queue_db = state_file.with_extension("queue-configured-type-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 0,
            max_running_jobs: 4,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: message_queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.queue_runner.types.tests = QueueRunnerTypeConfig {
        max_concurrent: 1,
        default_timeout_seconds: 60,
    };
    config.rust_core.runtime_enabled = true;
    let app = router(AppState::new(config));

    let (status, first) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "tests",
            "label": "configured type first",
            "script": gated_script("first.release", "printf first"),
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["timeout_seconds"], 60);
    let first_id = first["id"].as_str().unwrap().to_owned();
    wait_for_queue_job_state(app.clone(), &first_id, &["running"]).await;

    let (status, second) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "tests",
            "label": "configured type second",
            "script": "printf second",
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["timeout_seconds"], 60);
    assert_eq!(second["state"], "pending");
    assert_eq!(second["holding_reason"], "concurrency_cap");

    let second_id = second["id"].as_str().unwrap().to_owned();
    release_gate(&working_dir, "first.release");
    wait_for_queue_job_state(app.clone(), &first_id, &["succeeded"]).await;
    wait_for_queue_job_state(app, &second_id, &["succeeded"]).await;
}

#[tokio::test]
async fn queue_job_background_accepts_explicit_no_timeout() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-no-timeout");
    let message_queue_db = state_file.with_extension("queue-no-timeout-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 0,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: message_queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.runtime_enabled = true;
    let app = router(AppState::new(config));

    let (status, background) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "background",
            "label": "unbounded background",
            "script": "sleep 1; printf survived",
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 0
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(background["timeout_seconds"], 0);
    let background_id = background["id"].as_str().unwrap().to_owned();
    let completed = wait_for_queue_job_state(app.clone(), &background_id, &["succeeded"]).await;
    assert_eq!(completed["exit_code"], 0);

    let (status, rejected) = post_json(
        app,
        "/queue-jobs",
        json!({
            "type": "tests",
            "label": "invalid unbounded tests",
            "script": "printf invalid",
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 0
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let detail = rejected["detail"].as_str().unwrap();
    assert!(detail.contains("only background jobs may use 0"));
    assert!(detail.contains("larger positive value such as 7200 seconds"));
    assert!(detail.contains("CLI: --timeout 2h"));
}

#[tokio::test]
async fn queue_job_service_requires_explicit_capacity_configuration() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-service-unconfigured");
    let message_queue_db = state_file.with_extension("queue-service-unconfigured-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let app = queue_runtime_test_app(
        &state_file,
        &queue_state_dir,
        &message_queue_db,
        false,
        true,
    );

    let (status, rejected) = post_json(
        app,
        "/queue-jobs",
        json!({
            "type": "service",
            "label": "unconfigured service",
            "script": "printf service",
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        rejected["detail"],
        "queue service jobs require queue_runner.types.service to be configured"
    );
}

#[tokio::test]
async fn queue_job_runtime_persists_failure_and_timeout() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-terminal");
    let message_queue_db = state_file.with_extension("queue-terminal-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 0,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: message_queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.runtime_enabled = true;
    let app = router(AppState::new(config));

    let (status, failed) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "tests",
            "label": "runtime failure",
            "argv": ["/bin/zsh", "-lc", "printf failed-output; exit 7"],
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 5
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let failed_id = failed["id"].as_str().unwrap().to_owned();
    let failed_final = wait_for_queue_job_state(app.clone(), &failed_id, &["failed"]).await;
    assert_eq!(failed_final["exit_code"], 7);
    assert!(failed_final["finished_at"].as_str().is_some());
    assert_eq!(
        fs::read_to_string(queue_state_dir.join(format!("logs/{failed_id}.log"))).unwrap(),
        "failed-output"
    );
    assert!(queue_job_completion_notified_at(&queue_state_dir, &failed_id).is_some());

    let (status, timed_out) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "tests",
            "label": "runtime timeout",
            "script": "printf 'before-timeout\\n'; sleep 5; printf 'after-timeout\\n'",
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 1
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let timeout_id = timed_out["id"].as_str().unwrap().to_owned();
    let timeout_final = wait_for_queue_job_state(app.clone(), &timeout_id, &["timed_out"]).await;
    assert!(timeout_final["finished_at"].as_str().is_some());
    assert_eq!(timeout_final["termination_reason"], "timeout");
    let log = fs::read_to_string(queue_state_dir.join(format!("logs/{timeout_id}.log"))).unwrap();
    assert!(log.contains("before-timeout"));
    assert!(!log.contains("after-timeout"));
    assert!(queue_job_completion_notified_at(&queue_state_dir, &timeout_id).is_some());
    let notifications = queued_message_texts(&message_queue_db, "run12345");
    assert_eq!(notifications.len(), 2);
    assert!(queue_completion_matches(
        &notifications[0],
        &failed_id,
        "failed"
    ));
    assert!(notifications[0].contains(" exit=7 "));
    assert!(queue_completion_matches(
        &notifications[1],
        &timeout_id,
        "timed_out"
    ));
}

#[tokio::test]
async fn queue_timeout_waits_for_process_group_cleanup_after_wrapper_exits() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-timeout-group-accounting");
    let message_queue_db =
        state_file.with_extension("queue-timeout-group-accounting-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let cleanup_marker = working_dir.join("cleanup-complete");
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 3,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: message_queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.runtime_enabled = true;
    let app = router(AppState::new(config));
    let script = format!(
        "trap 'sleep 1; printf cleanup-complete > {}; exit 143' TERM\nwhile true; do sleep 1; done",
        cleanup_marker.display()
    );

    let (status, timed_out) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "tests",
            "label": "timeout group accounting",
            "script": script,
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 1
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let job_id = timed_out["id"].as_str().unwrap().to_owned();

    let final_job = wait_for_queue_job_state(app, &job_id, &["timed_out"]).await;
    assert_eq!(final_job["state"], "timed_out");
    assert_eq!(
        fs::read_to_string(cleanup_marker).unwrap(),
        "cleanup-complete"
    );
    let pgid = final_job["process_group_id"].as_i64().unwrap();
    let group_probe = Command::new("/bin/kill")
        .args(["-0", &format!("-{pgid}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(!group_probe.success());
}

fn process_guard_test_app(label: &str, job_max: i64) -> (axum::Router, PathBuf, PathBuf) {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension(format!("queue-runner-{label}"));
    let message_queue_db = state_file.with_extension(format!("{label}-message-queue.db"));
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 3,
            processes: QueueRunnerProcessesConfig {
                reserve: 1024,
                job_max,
            },
            configured: true,
            ..QueueRunnerConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: message_queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.runtime_enabled = true;
    (router(AppState::new(config)), working_dir, message_queue_db)
}

#[tokio::test]
async fn queue_job_that_outgrows_its_process_cap_is_stopped_alone() {
    let (app, working_dir, message_queue_db) = process_guard_test_app("process-cap", 4);
    let (status, created) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "tests",
            "label": "fork runaway",
            "script": "for i in 1 2 3 4 5 6; do sleep 60 & done; wait",
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 60
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let job_id = created["id"].as_str().unwrap().to_owned();

    let job = wait_for_queue_job_state(app, &job_id, &["process_limit_exceeded"]).await;
    assert_eq!(job["termination_reason"], "process_limit");
    assert_eq!(job["process_limit"], 4);
    assert_eq!(job["process_guard"]["process_limit"], 4);
    let sampled = job["process_guard"]["process_count"].as_i64().unwrap();
    assert!(sampled > 4, "{job}");
    assert!(
        job["peak_process_count"].as_i64().unwrap() >= sampled,
        "{job}"
    );
    assert!(job["memory_guard"].is_null(), "{job}");
    let pgid = job["process_group_id"].as_i64().unwrap();
    let group_probe = Command::new("/bin/kill")
        .args(["-0", &format!("-{pgid}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(!group_probe.success(), "the whole group is stopped");
    let texts = queued_message_texts(&message_queue_db, "run12345");
    assert!(
        texts.iter().any(|text| text.contains(
            "completed: process_limit_exceeded termination=process_limit process_guard: processes="
        ) && text.contains(" peak_processes=")),
        "{texts:?}"
    );
}

#[tokio::test]
async fn queue_job_records_its_peak_processes_and_its_cap() {
    let (app, working_dir, _) = process_guard_test_app("process-peak", 2048);
    let (status, created) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "tests",
            "label": "small fan-out",
            "script": "sleep 1 & sleep 1 & sleep 1 & wait",
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 60
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let job_id = created["id"].as_str().unwrap().to_owned();

    let job = wait_for_queue_job_state(app, &job_id, &["succeeded"]).await;
    assert_eq!(job["process_limit"], 2048);
    // The wrapper, the script's shell, and three sleeps.
    assert!(job["peak_process_count"].as_i64().unwrap() >= 5, "{job}");
    assert!(job["process_guard"].is_null(), "{job}");
}

#[tokio::test]
async fn queue_create_uses_default_max_wait_and_accepts_explicit_override() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-max-wait");
    let message_queue_db = state_file.with_extension("queue-max-wait-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let app = queue_runtime_test_app(
        &state_file,
        &queue_state_dir,
        &message_queue_db,
        false,
        true,
    );
    let request = |max_wait_seconds: Option<i64>| {
        let mut body = json!({
            "type": "tests",
            "label": "max wait",
            "script": "true",
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 30
        });
        if let Some(seconds) = max_wait_seconds {
            body["max_wait_seconds"] = json!(seconds);
        }
        body
    };

    let (status, default_job) = post_json(app.clone(), "/queue-jobs", request(None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(default_job["max_wait_seconds"], 300);
    let (status, explicit_job) = post_json(app.clone(), "/queue-jobs", request(Some(900))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(explicit_job["max_wait_seconds"], 900);
    let (status, rejected) = post_json(app, "/queue-jobs", request(Some(0))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        rejected["detail"],
        "max_wait_seconds must be greater than 0"
    );
}

#[tokio::test]
async fn queue_runtime_recovery_requeues_held_pending_job() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-recover-held-pending");
    let message_queue_db = state_file.with_extension("queue-recover-held-pending-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let app = queue_runtime_test_app(
        &state_file,
        &queue_state_dir,
        &message_queue_db,
        false,
        true,
    );
    let job_id = create_pending_queue_job(
        app.clone(),
        &working_dir,
        "recover held pending",
        "printf recovered-held",
        5,
    )
    .await;
    set_queue_job_holding_reason(&queue_state_dir, &job_id, "memory_pressure");

    let summary =
        RetainedQueueStore::recover_queue_jobs_in_state_dir(&queue_state_dir, &message_queue_db, 0)
            .unwrap();

    assert_eq!(summary.requeued_pending, 1);
    assert_eq!(summary.started_pending, 1);
    assert_eq!(summary.held_pending, 0);
    let final_payload = wait_for_queue_job_state(app, &job_id, &["succeeded"]).await;
    assert_eq!(final_payload["holding_reason"], Value::Null);
    assert!(final_payload["started_at"].as_str().is_some());
    let notifications = queued_message_texts(&message_queue_db, "run12345");
    assert_eq!(notifications.len(), 1);
    assert!(queue_completion_matches(
        &notifications[0],
        &job_id,
        "succeeded"
    ));
}

#[tokio::test]
async fn queue_runtime_recovery_admits_pending_jobs_through_concurrency_cap() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-recover-pending-cap");
    let message_queue_db = state_file.with_extension("queue-recover-pending-cap-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let app = queue_runtime_test_app(
        &state_file,
        &queue_state_dir,
        &message_queue_db,
        false,
        true,
    );
    let first_id = create_pending_queue_job(
        app.clone(),
        &working_dir,
        "recover cap first",
        "sleep 0.5; printf first",
        5,
    )
    .await;
    let second_id = create_pending_queue_job(
        app.clone(),
        &working_dir,
        "recover cap second",
        "sleep 0.5; printf second",
        5,
    )
    .await;
    let third_id = create_pending_queue_job(
        app.clone(),
        &working_dir,
        "recover cap third",
        "printf third",
        5,
    )
    .await;
    set_queue_job_holding_reason(&queue_state_dir, &third_id, "memory_pressure");

    let summary =
        RetainedQueueStore::recover_queue_jobs_in_state_dir(&queue_state_dir, &message_queue_db, 0)
            .unwrap();

    assert_eq!(summary.started_pending, 2);
    assert_eq!(summary.requeued_pending, 1);
    assert!(summary.held_pending >= 1);
    let (status, third_pending) = get_json(app.clone(), &format!("/queue-jobs/{third_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(third_pending["state"], "pending");
    assert_eq!(third_pending["holding_reason"], "concurrency_cap");

    let first_final = wait_for_queue_job_state(app.clone(), &first_id, &["succeeded"]).await;
    let second_final = wait_for_queue_job_state(app.clone(), &second_id, &["succeeded"]).await;
    let third_final = wait_for_queue_job_state(app, &third_id, &["succeeded"]).await;
    assert_eq!(first_final["exit_code"], 0);
    assert_eq!(second_final["exit_code"], 0);
    assert_eq!(third_final["exit_code"], 0);
}

#[tokio::test]
async fn queue_runtime_admission_displaces_background_for_ready_perf_job() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-displace-background");
    let message_queue_db = state_file.with_extension("queue-displace-background-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 2,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: message_queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.runtime_enabled = true;
    let app = router(AppState::new(config));

    let (status, first_background) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "background",
            "label": "first background",
            "script": "trap 'exit 0' TERM; printf first-start; while true; do sleep 1; done",
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 60
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let first_background_id = first_background["id"].as_str().unwrap().to_owned();
    let (status, second_background) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "background",
            "label": "second background",
            "script": gated_script("second.release", "printf second-end"),
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 60
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let second_background_id = second_background["id"].as_str().unwrap().to_owned();
    let first_running =
        wait_for_queue_job_state(app.clone(), &first_background_id, &["running"]).await;
    let second_running =
        wait_for_queue_job_state(app.clone(), &second_background_id, &["running"]).await;
    assert!(first_running["pid"].as_i64().unwrap_or_default() > 0);
    assert!(second_running["pid"].as_i64().unwrap_or_default() > 0);

    let (status, perf) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "perf",
            "label": "ready perf",
            "script": "printf perf-started",
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 10,
            "cpu_percent": 100,
            "gpu_percent": 0,
            "memory_bytes": 4294967296_i64
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(perf["cpu_percent"], 100);
    assert_eq!(perf["gpu_percent"], 0);
    assert_eq!(perf["memory_bytes"], 4_294_967_296_i64);
    let perf_id = perf["id"].as_str().unwrap().to_owned();

    let first_final =
        wait_for_queue_job_state(app.clone(), &first_background_id, &["displaced"]).await;
    assert_eq!(first_final["state"], "displaced");
    assert_eq!(first_final["termination_reason"], "perf_displacement");
    let perf_final = wait_for_queue_job_state(app.clone(), &perf_id, &["succeeded"]).await;
    assert_eq!(perf_final["exit_code"], 0);
    assert_eq!(perf_final["holding_reason"], Value::Null);
    let second_final = wait_for_queue_job_state(app, &second_background_id, &["displaced"]).await;
    assert_eq!(second_final["state"], "displaced");
    assert_eq!(second_final["termination_reason"], "perf_displacement");
    // Terminal state is persisted before its notification. A stable partial
    // message list does not mean all three completions have been queued.
    let expected = [
        (&first_background_id, "displaced"),
        (&perf_id, "succeeded"),
        (&second_background_id, "displaced"),
    ];
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let notifications = loop {
        let texts = queued_message_texts(&message_queue_db, "run12345");
        if expected.iter().all(|(id, state)| {
            texts
                .iter()
                .any(|text| queue_completion_matches(text, id, state))
        }) || std::time::Instant::now() >= deadline
        {
            break texts;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(notifications.iter().any(|text| queue_completion_matches(
        text,
        &first_background_id,
        "displaced"
    )));
    assert!(notifications
        .iter()
        .any(|text| queue_completion_matches(text, &perf_id, "succeeded")));
    assert!(notifications.iter().any(|text| queue_completion_matches(
        text,
        &second_background_id,
        "displaced"
    )));
}

#[tokio::test]
async fn queue_runtime_memory_guard_records_cause_and_sample_before_termination() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-memory-guard");
    let message_queue_db = state_file.with_extension("queue-memory-guard-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 1,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: message_queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.runtime_enabled = true;
    let app = router(AppState::new(config));

    // A one-byte budget: any live process group overruns it on the first real sample.
    let (status, perf) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "perf",
            "label": "tiny budget perf",
            "script": "sleep 5",
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 30,
            "cpu_percent": 100,
            "gpu_percent": 0,
            "memory_bytes": 1
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let perf_id = perf["id"].as_str().unwrap().to_owned();

    let finished = wait_for_queue_job_state(app, &perf_id, &["memory_exceeded", "succeeded"]).await;
    assert_eq!(finished["state"], "memory_exceeded");
    assert_eq!(finished["termination_reason"], "memory_budget");
    let guard = &finished["memory_guard"];
    assert_eq!(guard["cause"], "memory_budget");
    assert_eq!(guard["memory_limit_bytes"], 1);
    assert!(guard["process_group_rss_bytes"].as_i64().unwrap() > 1);
    assert!(guard["effective_reserve_bytes"].as_i64().unwrap() > 0);
    assert_eq!(guard["failed_host_samples"], 0);
    assert!(guard["sampled_at"].as_str().is_some());
    let notifications = queued_message_texts(&message_queue_db, "run12345");
    assert!(
        notifications.iter().any(|text| {
            queue_completion_matches(text, &perf_id, "memory_exceeded")
                && text.contains("termination=memory_budget memory_guard: rss=")
                && text.contains("limit=1B(0.0GiB)")
        }),
        "{notifications:?}"
    );
}

#[tokio::test]
async fn queue_runtime_perf_waits_for_tests_and_blocks_new_tests_through_cooldown() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-perf-waits-tests");
    let message_queue_db = state_file.with_extension("queue-perf-waits-tests-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    // The first test holds until released, so the perf job is always submitted
    // while it runs rather than racing a fixed sleep (sm#1432). The perf job
    // holds the same way, so it is still running while the second test is
    // checked (sm#1597). Their timeouts must outlast the 30-second state
    // observation deadline even when admission is delayed by other tests.
    let release = working_dir.join("release-first-test");
    let release_perf = working_dir.join("release-perf");
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 0,
            max_running_jobs: 4,
            perf_cooldown_seconds: 2,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: message_queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.runtime_enabled = true;
    let app = router(AppState::new(config));

    let (status, first_test) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "tests",
            "label": "running test before perf",
            "script": format!(
                "while [ ! -f '{}' ]; do sleep 0.05; done; printf first-test",
                release.display()
            ),
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 60
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let first_test_id = first_test["id"].as_str().unwrap().to_owned();
    wait_for_queue_job_state(app.clone(), &first_test_id, &["running"]).await;

    let (status, perf) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "perf",
            "label": "exclusive perf",
            "script": format!(
                "while [ ! -f '{}' ]; do sleep 0.05; done; printf perf",
                release_perf.display()
            ),
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 60,
            "cpu_percent": 100,
            "gpu_percent": 0,
            "memory_bytes": 4294967296_i64
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(perf["state"], "pending");
    assert_eq!(perf["holding_reason"], "awaiting_tests");
    let perf_id = perf["id"].as_str().unwrap().to_owned();

    let (status, second_test) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "tests",
            "label": "test queued behind perf",
            "script": "printf second-test",
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 5
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second_test["state"], "pending");
    assert_eq!(second_test["holding_reason"], "awaiting_tests");
    let second_test_id = second_test["id"].as_str().unwrap().to_owned();

    fs::write(&release, "").unwrap();
    wait_for_queue_job_state(app.clone(), &first_test_id, &["succeeded"]).await;
    let perf_running = wait_for_queue_job_state(app.clone(), &perf_id, &["running"]).await;
    assert_eq!(perf_running["state"], "running");
    // The admission pass clears pending jobs' reasons and marks them behind
    // the perf job only after starting it, so the reason can trail the perf
    // job's `running` state (sm#1597).
    let mut second_held = Value::Null;
    for _ in 0..80 {
        let (status, job) = get_json(app.clone(), &format!("/queue-jobs/{second_test_id}")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(job["state"], "pending", "{job}");
        second_held = job;
        if second_held["holding_reason"] == "perf_running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(second_held["holding_reason"], "perf_running");

    fs::write(&release_perf, "").unwrap();
    wait_for_queue_job_state(app.clone(), &perf_id, &["succeeded"]).await;
    wait_for_queue_job_state(app, &second_test_id, &["succeeded"]).await;
}

#[tokio::test]
async fn queue_runtime_recovery_retries_perf_after_cooldown_expires() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-recover-perf-cooldown");
    let message_queue_db =
        state_file.with_extension("queue-recover-perf-cooldown-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let app = queue_runtime_test_app(
        &state_file,
        &queue_state_dir,
        &message_queue_db,
        false,
        true,
    );
    let seed_id = create_pending_queue_job(
        app.clone(),
        &working_dir,
        "cooldown seed",
        "printf cooldown-seed",
        5,
    )
    .await;
    let perf_id = create_pending_queue_job_of_type(
        app.clone(),
        &working_dir,
        "perf",
        "perf after cooldown",
        "printf perf-after-cooldown",
        5,
    )
    .await;
    // Backdate the seed just before admission, leaving 5 s of the 30 s cooldown,
    // so a slow machine still sees the hold before it expires.
    let now = time::OffsetDateTime::now_utc();
    let started_at = (now - time::Duration::seconds(26))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let finished_at = (now - time::Duration::seconds(25))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    mark_queue_job_terminal(
        &queue_state_dir,
        &seed_id,
        "succeeded",
        &started_at,
        &finished_at,
        0,
    );

    RetainedQueueStore::admit_queue_jobs_in_state_dir(&queue_state_dir, &message_queue_db, 0)
        .unwrap();

    let (status, held) = get_json(app.clone(), &format!("/queue-jobs/{perf_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(held["state"], "pending");
    assert_eq!(held["holding_reason"], "perf_cooldown");

    let final_payload = wait_for_queue_job_state(app, &perf_id, &["succeeded"]).await;
    assert_eq!(final_payload["holding_reason"], Value::Null);
    assert_eq!(final_payload["exit_code"], 0);
    assert_eq!(
        fs::read_to_string(queue_state_dir.join(format!("logs/{perf_id}.log"))).unwrap(),
        "perf-after-cooldown"
    );
    assert!(queue_job_completion_notified_at(&queue_state_dir, &perf_id).is_some());
}

#[tokio::test]
async fn queue_runtime_admission_respects_configured_perf_cooldown() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-configured-perf-cooldown");
    let message_queue_db =
        state_file.with_extension("queue-configured-perf-cooldown-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let app = queue_runtime_test_app(
        &state_file,
        &queue_state_dir,
        &message_queue_db,
        false,
        true,
    );
    let seed_id = create_pending_queue_job(
        app.clone(),
        &working_dir,
        "configured cooldown seed",
        "printf configured-cooldown-seed",
        5,
    )
    .await;
    let perf_id = create_pending_queue_job_of_type(
        app.clone(),
        &working_dir,
        "perf",
        "configured cooldown perf",
        "printf configured-perf",
        5,
    )
    .await;
    // Seed only after fixture setup. Leave a wide observation window under
    // load; the second pass explicitly shortens the policy to admit the job.
    let now = time::OffsetDateTime::now_utc();
    let started_at = (now - time::Duration::seconds(4))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let finished_at = (now - time::Duration::seconds(3))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    mark_queue_job_terminal(
        &queue_state_dir,
        &seed_id,
        "succeeded",
        &started_at,
        &finished_at,
        0,
    );

    RetainedQueueStore::admit_queue_jobs_in_state_dir_continuing_after_failed_start_with_policy(
        &queue_state_dir,
        &message_queue_db,
        0,
        QueueAdmissionPolicy {
            max_running_jobs: 2,
            perf_cooldown_seconds: 60,
            ..QueueAdmissionPolicy::default()
        },
    )
    .unwrap();

    let (status, held) = get_json(app.clone(), &format!("/queue-jobs/{perf_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(held["state"], "pending");
    assert_eq!(held["holding_reason"], "perf_cooldown");

    RetainedQueueStore::admit_queue_jobs_in_state_dir_continuing_after_failed_start_with_policy(
        &queue_state_dir,
        &message_queue_db,
        0,
        QueueAdmissionPolicy {
            max_running_jobs: 2,
            perf_cooldown_seconds: 1,
            ..QueueAdmissionPolicy::default()
        },
    )
    .unwrap();

    let final_payload = wait_for_queue_job_state(app, &perf_id, &["succeeded"]).await;
    assert_eq!(final_payload["exit_code"], 0);
    assert_eq!(final_payload["holding_reason"], Value::Null);
}

#[tokio::test]
async fn queue_runtime_admission_serializes_concurrent_start_claims() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-concurrent-admission");
    let message_queue_db = state_file.with_extension("queue-concurrent-admission-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let marker_path = working_dir.join("started.txt");
    let app = queue_runtime_test_app(
        &state_file,
        &queue_state_dir,
        &message_queue_db,
        false,
        true,
    );
    let job_id = create_pending_queue_job(
        app.clone(),
        &working_dir,
        "concurrent admission",
        &format!("printf started >> {}; sleep 0.1", marker_path.display()),
        5,
    )
    .await;

    let mut handles = Vec::new();
    for _ in 0..8 {
        let queue_state_dir = queue_state_dir.clone();
        let message_queue_db = message_queue_db.clone();
        handles.push(thread::spawn(move || {
            RetainedQueueStore::admit_queue_jobs_in_state_dir(
                &queue_state_dir,
                &message_queue_db,
                0,
            )
            .unwrap();
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }

    let final_payload = wait_for_queue_job_state(app, &job_id, &["succeeded"]).await;
    assert_eq!(final_payload["exit_code"], 0);
    assert_eq!(
        fs::read_to_string(marker_path)
            .unwrap()
            .matches("started")
            .count(),
        1
    );
    assert!(queue_job_completion_notified_at(&queue_state_dir, &job_id).is_some());
}

#[tokio::test]
async fn queue_runtime_recovery_starts_pending_job() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-recover-pending");
    let message_queue_db = state_file.with_extension("queue-recover-pending-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let app = queue_runtime_test_app(
        &state_file,
        &queue_state_dir,
        &message_queue_db,
        false,
        true,
    );
    let job_id = create_pending_queue_job(
        app.clone(),
        &working_dir,
        "recover pending",
        "printf recovered-pending",
        5,
    )
    .await;

    let summary =
        RetainedQueueStore::recover_queue_jobs_in_state_dir(&queue_state_dir, &message_queue_db, 0)
            .unwrap();

    assert_eq!(summary.started_pending, 1);
    let final_payload = wait_for_queue_job_state(app, &job_id, &["succeeded"]).await;
    assert_eq!(final_payload["exit_code"], 0);
    assert!(queue_job_completion_notified_at(&queue_state_dir, &job_id).is_some());
    let notifications = queued_message_texts(&message_queue_db, "run12345");
    assert_eq!(notifications.len(), 1);
    assert!(queue_completion_matches(
        &notifications[0],
        &job_id,
        "succeeded"
    ));
    assert!(notifications[0].contains(&format!(
        "Log: {}",
        final_payload["log_path"].as_str().unwrap()
    )));
    assert!(!notifications[0].contains("recovered-pending"));
    assert!(!notifications[0].contains("log tail:"));
}

#[test]
fn queue_runtime_retries_durable_terminal_completion_wakes_once() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-retry-completions");
    let message_queue_db = state_file.with_extension("queue-retry-completions-message-queue.db");
    create_queue_jobs_fixture_db(&queue_state_dir);

    let historical_notified =
        RetainedQueueStore::retry_unnotified_queue_job_completions_in_state_dir(
            &queue_state_dir,
            &message_queue_db,
        )
        .unwrap();
    assert_eq!(historical_notified, 0);
    assert!(!message_queue_db.exists());

    let conn = Connection::open(queue_state_dir.join("queue_runner.db")).unwrap();
    conn.execute(
        "UPDATE queue_jobs SET completion_notification_required = 1 WHERE state IN ('succeeded', 'failed')",
        [],
    )
    .unwrap();
    drop(conn);

    fs::create_dir_all(&message_queue_db).unwrap();
    assert!(
        RetainedQueueStore::retry_unnotified_queue_job_completions_in_state_dir(
            &queue_state_dir,
            &message_queue_db,
        )
        .is_err()
    );
    assert!(queue_job_completion_notified_at(&queue_state_dir, "job-succeeded").is_none());
    assert!(queue_job_completion_notified_at(&queue_state_dir, "job-failed").is_none());
    fs::remove_dir(&message_queue_db).unwrap();

    let notified = RetainedQueueStore::retry_unnotified_queue_job_completions_in_state_dir(
        &queue_state_dir,
        &message_queue_db,
    )
    .unwrap();
    assert_eq!(notified, 2);
    assert!(queue_job_completion_notified_at(&queue_state_dir, "job-succeeded").is_some());
    assert!(queue_job_completion_notified_at(&queue_state_dir, "job-failed").is_some());
    assert_eq!(queued_message_texts(&message_queue_db, "notify1").len(), 1);
    assert_eq!(queued_message_texts(&message_queue_db, "notify2").len(), 1);

    let notified_again = RetainedQueueStore::retry_unnotified_queue_job_completions_in_state_dir(
        &queue_state_dir,
        &message_queue_db,
    )
    .unwrap();
    assert_eq!(notified_again, 0);
    assert_eq!(queued_message_texts(&message_queue_db, "notify1").len(), 1);
    assert_eq!(queued_message_texts(&message_queue_db, "notify2").len(), 1);
}

#[tokio::test]
async fn queue_runtime_recovery_continues_after_bad_pending_job() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-recover-bad-pending");
    let message_queue_db = state_file.with_extension("queue-recover-bad-pending-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let app = queue_runtime_test_app(
        &state_file,
        &queue_state_dir,
        &message_queue_db,
        false,
        true,
    );
    let bad_job_id = create_pending_queue_job(
        app.clone(),
        &working_dir,
        "recover bad pending",
        "printf should-not-start",
        5,
    )
    .await;
    let good_job_id = create_pending_queue_job(
        app.clone(),
        &working_dir,
        "recover good pending",
        "printf recovered-after-bad-pending",
        5,
    )
    .await;
    set_queue_job_text_column_null(&queue_state_dir, &bad_job_id, "wrapper_path");

    let summary =
        RetainedQueueStore::recover_queue_jobs_in_state_dir(&queue_state_dir, &message_queue_db, 0)
            .unwrap();

    assert_eq!(summary.finished_failed, 1);
    assert_eq!(summary.started_pending, 1);
    let (bad_status, bad_detail) =
        get_json(app.clone(), &format!("/queue-jobs/{bad_job_id}")).await;
    assert_eq!(bad_status, StatusCode::OK);
    assert_eq!(bad_detail["state"], "failed");
    let good_final = wait_for_queue_job_state(app, &good_job_id, &["succeeded"]).await;
    assert_eq!(good_final["exit_code"], 0);
    let notifications = queued_message_texts(&message_queue_db, "run12345");
    assert_eq!(notifications.len(), 2);
    assert!(queue_completion_matches(
        &notifications[0],
        &bad_job_id,
        "failed"
    ));
    assert!(queue_completion_matches(
        &notifications[1],
        &good_job_id,
        "succeeded"
    ));
}

#[tokio::test]
async fn queue_job_create_continues_after_bad_existing_pending_job() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-create-after-bad-pending");
    let message_queue_db = state_file.with_extension("queue-create-after-bad-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let seed_app = queue_runtime_test_app(
        &state_file,
        &queue_state_dir,
        &message_queue_db,
        false,
        true,
    );
    let bad_job_id = create_pending_queue_job(
        seed_app,
        &working_dir,
        "bad existing pending",
        "printf should-not-start",
        5,
    )
    .await;
    set_queue_job_text_column_null(&queue_state_dir, &bad_job_id, "wrapper_path");

    let app = queue_runtime_test_app(
        &state_file,
        &queue_state_dir,
        &message_queue_db,
        true,
        false,
    );
    let (status, created) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "tests",
            "label": "created after bad pending",
            "script": "printf created-after-bad",
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 5
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let created_id = created["id"].as_str().unwrap().to_owned();

    let bad_final = wait_for_queue_job_state(app.clone(), &bad_job_id, &["failed"]).await;
    assert_eq!(bad_final["state"], "failed");
    let created_final = wait_for_queue_job_state(app, &created_id, &["succeeded"]).await;
    assert_eq!(created_final["exit_code"], 0);
    let notifications = queued_message_texts(&message_queue_db, "run12345");
    assert_eq!(notifications.len(), 2);
    assert!(queue_completion_matches(
        &notifications[0],
        &bad_job_id,
        "failed"
    ));
    assert!(queue_completion_matches(
        &notifications[1],
        &created_id,
        "succeeded"
    ));
}

#[tokio::test]
async fn queue_runtime_recovery_finishes_running_job_with_exit_code() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-recover-exit");
    let message_queue_db = state_file.with_extension("queue-recover-exit-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let app = queue_runtime_test_app(
        &state_file,
        &queue_state_dir,
        &message_queue_db,
        false,
        true,
    );
    let job_id = create_pending_queue_job(
        app.clone(),
        &working_dir,
        "recover exit",
        "printf recovered-exit",
        5,
    )
    .await;
    let exit_code_path = queue_job_text_column(&queue_state_dir, &job_id, "exit_code_path");
    let log_path = queue_job_text_column(&queue_state_dir, &job_id, "log_path");
    fs::write(&exit_code_path, "0\n").unwrap();
    fs::write(&log_path, "recovered-exit").unwrap();
    mark_queue_job_running(
        &queue_state_dir,
        &job_id,
        &test_now_rfc3339(),
        9_999_999,
        9_999_999,
    );

    let summary =
        RetainedQueueStore::recover_queue_jobs_in_state_dir(&queue_state_dir, &message_queue_db, 0)
            .unwrap();

    assert_eq!(summary.recovered_running, 1);
    assert_eq!(summary.finished_succeeded, 1);
    let (status, detail) = get_json(app, &format!("/queue-jobs/{job_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["state"], "succeeded");
    assert_eq!(detail["exit_code"], 0);
    let notifications = queued_message_texts(&message_queue_db, "run12345");
    assert_eq!(notifications.len(), 1);
    assert!(queue_completion_matches(
        &notifications[0],
        &job_id,
        "succeeded"
    ));
}

#[tokio::test]
async fn queue_runtime_recovery_marks_dead_running_job_failed() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-recover-dead");
    let message_queue_db = state_file.with_extension("queue-recover-dead-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let app = queue_runtime_test_app(
        &state_file,
        &queue_state_dir,
        &message_queue_db,
        false,
        true,
    );
    let job_id = create_pending_queue_job(
        app.clone(),
        &working_dir,
        "recover dead",
        "printf never-ran",
        5,
    )
    .await;
    mark_queue_job_running(
        &queue_state_dir,
        &job_id,
        &test_now_rfc3339(),
        9_999_999,
        9_999_999,
    );

    let summary =
        RetainedQueueStore::recover_queue_jobs_in_state_dir(&queue_state_dir, &message_queue_db, 0)
            .unwrap();

    assert_eq!(summary.recovered_running, 1);
    assert_eq!(summary.finished_failed, 1);
    let (status, detail) = get_json(app, &format!("/queue-jobs/{job_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["state"], "failed");
    assert_eq!(detail["exit_evidence"], "missing_partial_output");
    assert_eq!(detail["termination_reason"], Value::Null);
    assert!(queue_job_completion_notified_at(&queue_state_dir, &job_id).is_some());
}

#[cfg(unix)]
#[tokio::test]
async fn queue_runtime_recovery_honors_persisted_running_cancellation() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-recover-cancelling");
    let message_queue_db = state_file.with_extension("queue-recover-cancelling-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let app = queue_runtime_test_app(
        &state_file,
        &queue_state_dir,
        &message_queue_db,
        false,
        true,
    );
    let job_id = create_pending_queue_job(
        app.clone(),
        &working_dir,
        "recover cancelling",
        "printf never-completes",
        30,
    )
    .await;
    let ready_path = queue_state_dir.join("recover-cancelling.ready");
    let mut child = Command::new("/bin/zsh")
        .arg("-lc")
        .arg("printf ready > \"$READY_PATH\"; while true; do sleep 1; done")
        .env("READY_PATH", &ready_path)
        .process_group(0)
        .spawn()
        .unwrap();
    let _ready = wait_for_file_contains(&ready_path, "ready").await;
    let pid = i64::from(child.id());
    mark_queue_job_running_with_holding(
        &queue_state_dir,
        &job_id,
        &test_now_rfc3339(),
        pid,
        pid,
        Some("cancelling"),
    );

    let summary =
        RetainedQueueStore::recover_queue_jobs_in_state_dir(&queue_state_dir, &message_queue_db, 0)
            .unwrap();

    assert_eq!(summary.recovered_running, 1);
    // A deliberate stop of a live job is waited out by its poller, so
    // startup is never held for a job's stop grace (sm#2146).
    assert_eq!(summary.polling_running, 1);
    let mut exited = false;
    for _ in 0..50 {
        if child.try_wait().unwrap().is_some() {
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if !exited {
        let _ = Command::new("/bin/kill")
            .arg("-KILL")
            .arg(format!("-{pid}"))
            .status();
        let _ = child.wait();
    }
    assert!(exited, "recovered cancelling process was not stopped");
    let mut detail = Value::Null;
    for _ in 0..50 {
        let (status, current) = get_json(app.clone(), &format!("/queue-jobs/{job_id}")).await;
        assert_eq!(status, StatusCode::OK);
        detail = current;
        if detail["state"] != "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(detail["state"], "cancelled");
    assert!(queue_job_completion_notified_at(&queue_state_dir, &job_id).is_some());
}

#[cfg(unix)]
#[tokio::test]
async fn queue_runtime_recovery_polls_live_running_job_to_completion() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-recover-live");
    let message_queue_db = state_file.with_extension("queue-recover-live-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let app = queue_runtime_test_app(
        &state_file,
        &queue_state_dir,
        &message_queue_db,
        false,
        true,
    );
    let job_id = create_pending_queue_job(
        app.clone(),
        &working_dir,
        "recover live",
        "printf placeholder",
        5,
    )
    .await;
    let exit_code_path = queue_job_text_column(&queue_state_dir, &job_id, "exit_code_path");
    let log_path = queue_job_text_column(&queue_state_dir, &job_id, "log_path");
    let ready_path = queue_state_dir.join("recover-live.ready");
    let mut child = Command::new("/bin/zsh")
        .arg("-lc")
        .arg("printf ready > \"$READY_PATH\"; sleep 0.3; printf recovered-live > \"$LOG_PATH\"; printf '0\\n' > \"$EXIT_CODE_PATH\"")
        .env("READY_PATH", &ready_path)
        .env("LOG_PATH", &log_path)
        .env("EXIT_CODE_PATH", &exit_code_path)
        .process_group(0)
        .spawn()
        .unwrap();
    let _ready = wait_for_file_contains(&ready_path, "ready").await;
    let pid = i64::from(child.id());
    mark_queue_job_running(&queue_state_dir, &job_id, &test_now_rfc3339(), pid, pid);

    let summary =
        RetainedQueueStore::recover_queue_jobs_in_state_dir(&queue_state_dir, &message_queue_db, 0)
            .unwrap();
    assert_eq!(summary.recovered_running, 1);
    assert_eq!(summary.polling_running, 1);
    let waiter = thread::spawn(move || child.wait());
    let final_payload = wait_for_queue_job_state(app, &job_id, &["succeeded"]).await;
    assert_eq!(final_payload["exit_code"], 0);
    let _ = waiter.join();
    let notifications = queued_message_texts(&message_queue_db, "run12345");
    assert_eq!(notifications.len(), 1);
    assert!(notifications[0].contains(&format!("Log: {log_path}")));
    assert!(!notifications[0].contains("recovered-live"));
    assert!(!notifications[0].contains("log tail:"));
}

// A failed liveness sample once recorded a live job as failed without an exit
// receipt (#1506). Startup recovery must return such a row to running, tell the
// owner, and still deliver the real completion.
fn mark_queue_job_failed_without_receipt(queue_state_dir: &Path, job_id: &str) {
    let conn = Connection::open(queue_state_dir.join("queue_runner.db")).unwrap();
    conn.execute(
        r#"
        UPDATE queue_jobs
        SET state = 'failed',
            exit_code = NULL,
            finished_at = ?2,
            completion_notification_required = 1,
            completion_notified_at = ?2
        WHERE id = ?1
        "#,
        (job_id, test_now_rfc3339()),
    )
    .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn queue_runtime_recovery_revives_live_job_marked_failed_without_receipt() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-revive-live");
    let message_queue_db = state_file.with_extension("queue-revive-live-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let app = queue_runtime_test_app(
        &state_file,
        &queue_state_dir,
        &message_queue_db,
        false,
        true,
    );
    let job_id = create_pending_queue_job(
        app.clone(),
        &working_dir,
        "revive live",
        "printf placeholder",
        60,
    )
    .await;
    let exit_code_path = queue_job_text_column(&queue_state_dir, &job_id, "exit_code_path");
    let wrapper_path = queue_job_text_column(&queue_state_dir, &job_id, "wrapper_path");
    let ready_path = queue_state_dir.join("revive-live.ready");
    let go_path = queue_state_dir.join("revive-live.go");
    fs::write(
        &wrapper_path,
        format!(
            "printf ready > '{}'; while [ ! -e '{}' ]; do sleep 0.05; done; printf '0\\n' > '{}'\n",
            ready_path.display(),
            go_path.display(),
            exit_code_path
        ),
    )
    .unwrap();
    let mut child = Command::new("/bin/zsh")
        .arg(&wrapper_path)
        .process_group(0)
        .spawn()
        .unwrap();
    let _ready = wait_for_file_contains(&ready_path, "ready").await;
    let pid = i64::from(child.id());
    mark_queue_job_running(&queue_state_dir, &job_id, &test_now_rfc3339(), pid, pid);
    mark_queue_job_failed_without_receipt(&queue_state_dir, &job_id);

    let summary =
        RetainedQueueStore::recover_queue_jobs_in_state_dir(&queue_state_dir, &message_queue_db, 0)
            .unwrap();
    assert_eq!(summary.revived_failed, 1);
    assert_eq!(summary.polling_running, 1);
    let (status, detail) = get_json(app.clone(), &format!("/queue-jobs/{job_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["state"], "running");
    let notices = queued_message_texts(&message_queue_db, "run12345");
    assert_eq!(notices.len(), 1);
    assert!(notices[0].contains("is still running"));

    fs::write(&go_path, "go").unwrap();
    let waiter = thread::spawn(move || child.wait());
    let final_payload = wait_for_queue_job_state(app, &job_id, &["succeeded"]).await;
    assert_eq!(final_payload["exit_code"], 0);
    let _ = waiter.join();
    assert!(queue_job_completion_notified_at(&queue_state_dir, &job_id).is_some());
    let notifications = queued_message_texts(&message_queue_db, "run12345");
    assert_eq!(notifications.len(), 2);
    assert!(notifications[1].contains("completed: succeeded"));
    assert!(notifications[1].contains("supersedes the earlier failed"));
}

#[cfg(unix)]
#[tokio::test]
async fn queue_runtime_recovery_keeps_failed_row_when_pid_is_not_its_wrapper() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-revive-foreign");
    let message_queue_db = state_file.with_extension("queue-revive-foreign-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let app = queue_runtime_test_app(
        &state_file,
        &queue_state_dir,
        &message_queue_db,
        false,
        true,
    );
    let job_id = create_pending_queue_job(
        app.clone(),
        &working_dir,
        "revive foreign",
        "printf placeholder",
        60,
    )
    .await;
    // A live process that is not this job's wrapper stands in for a recycled pid.
    let mut foreign = Command::new("/bin/sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    let pid = i64::from(foreign.id());
    mark_queue_job_running(&queue_state_dir, &job_id, &test_now_rfc3339(), pid, pid);
    mark_queue_job_failed_without_receipt(&queue_state_dir, &job_id);

    let summary =
        RetainedQueueStore::recover_queue_jobs_in_state_dir(&queue_state_dir, &message_queue_db, 0)
            .unwrap();
    let _ = foreign.kill();
    let _ = foreign.wait();
    assert_eq!(summary.revived_failed, 0);
    assert_eq!(summary.polling_running, 0);
    let (status, detail) = get_json(app, &format!("/queue-jobs/{job_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["state"], "failed");
}

#[cfg(unix)]
#[tokio::test]
async fn queue_runtime_recovery_poller_survives_transient_queue_database_error() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-recover-db-lock");
    let message_queue_db = state_file.with_extension("queue-recover-db-lock-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let app = queue_runtime_test_app(
        &state_file,
        &queue_state_dir,
        &message_queue_db,
        false,
        true,
    );
    let job_id = create_pending_queue_job(
        app.clone(),
        &working_dir,
        "recover db lock",
        "printf placeholder",
        60,
    )
    .await;
    let exit_code_path = queue_job_text_column(&queue_state_dir, &job_id, "exit_code_path");
    let ready_path = queue_state_dir.join("recover-db-lock.ready");
    let go_path = queue_state_dir.join("recover-db-lock.go");
    let mut child = Command::new("/bin/zsh")
        .arg("-lc")
        .arg("printf ready > \"$READY_PATH\"; while [ ! -e \"$GO_PATH\" ]; do sleep 0.05; done; printf '0\\n' > \"$EXIT_CODE_PATH\"")
        .env("READY_PATH", &ready_path)
        .env("GO_PATH", &go_path)
        .env("EXIT_CODE_PATH", &exit_code_path)
        .process_group(0)
        .spawn()
        .unwrap();
    let _ready = wait_for_file_contains(&ready_path, "ready").await;
    let pid = i64::from(child.id());
    mark_queue_job_running(&queue_state_dir, &job_id, &test_now_rfc3339(), pid, pid);
    let summary =
        RetainedQueueStore::recover_queue_jobs_in_state_dir(&queue_state_dir, &message_queue_db, 0)
            .unwrap();
    assert_eq!(summary.polling_running, 1);

    // Make the queue database unopenable for several poll ticks, standing in for a
    // lock held past the busy timeout: the poller must retry, not give up.
    let db_path = queue_state_dir.join("queue_runner.db");
    let original_mode = fs::metadata(&db_path).unwrap().permissions().mode();
    fs::set_permissions(&db_path, fs::Permissions::from_mode(0o000)).unwrap();
    thread::sleep(Duration::from_secs(1));
    fs::set_permissions(&db_path, fs::Permissions::from_mode(original_mode)).unwrap();

    fs::write(&go_path, "go").unwrap();
    let waiter = thread::spawn(move || child.wait());
    let final_payload = wait_for_queue_job_state(app, &job_id, &["succeeded"]).await;
    assert_eq!(final_payload["exit_code"], 0);
    let _ = waiter.join();
}

#[cfg(unix)]
#[tokio::test]
async fn queue_runtime_recovery_waits_for_process_group_after_wrapper_exit() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-recover-group-linger");
    let message_queue_db = state_file.with_extension("queue-recover-group-linger-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let app = queue_runtime_test_app(
        &state_file,
        &queue_state_dir,
        &message_queue_db,
        false,
        true,
    );
    let job_id = create_pending_queue_job(
        app.clone(),
        &working_dir,
        "recover group linger",
        "printf placeholder",
        60,
    )
    .await;
    let exit_code_path = queue_job_text_column(&queue_state_dir, &job_id, "exit_code_path");
    let marker_path = queue_state_dir.join("recover-group-linger.done");
    let mut child = Command::new("/bin/zsh")
        .arg("-lc")
        .arg("(sleep 2; printf done > \"$MARKER_PATH\") & printf '0\\n' > \"$EXIT_CODE_PATH\"")
        .env("MARKER_PATH", &marker_path)
        .env("EXIT_CODE_PATH", &exit_code_path)
        .process_group(0)
        .spawn()
        .unwrap();
    let pid = i64::from(child.id());
    child.wait().unwrap();
    assert!(std::path::Path::new(&exit_code_path).exists());
    mark_queue_job_running(&queue_state_dir, &job_id, &test_now_rfc3339(), pid, pid);

    let summary =
        RetainedQueueStore::recover_queue_jobs_in_state_dir(&queue_state_dir, &message_queue_db, 0)
            .unwrap();
    assert_eq!(summary.polling_running, 1);
    assert_eq!(summary.finished_succeeded, 0);
    let final_payload = wait_for_queue_job_state(app, &job_id, &["succeeded"]).await;
    assert_eq!(final_payload["exit_code"], 0);
    assert!(
        marker_path.exists(),
        "job finished while its process group was still running"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn queue_runtime_recovery_at_service_capacity_preserves_non_service_reserve() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-recover-service-capacity");
    let message_queue_db =
        state_file.with_extension("queue-recover-service-capacity-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 0,
            max_running_jobs: 4,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: message_queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.queue_runner.types.service = Some(QueueRunnerTypeConfig {
        max_concurrent: 2,
        default_timeout_seconds: 60,
    });
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));
    let first_service = create_pending_queue_job_of_type(
        app.clone(),
        &working_dir,
        "service",
        "recover service one",
        "printf placeholder",
        60,
    )
    .await;
    let second_service = create_pending_queue_job_of_type(
        app.clone(),
        &working_dir,
        "service",
        "recover service two",
        "printf placeholder",
        60,
    )
    .await;
    let background = create_pending_queue_job_of_type(
        app.clone(),
        &working_dir,
        "background",
        "recover finite background",
        "printf finite-background",
        60,
    )
    .await;
    let mut first_child = Command::new("/bin/zsh")
        .arg("-lc")
        .arg("sleep 0.3")
        .process_group(0)
        .spawn()
        .unwrap();
    let mut second_child = Command::new("/bin/zsh")
        .arg("-lc")
        .arg("sleep 0.3")
        .process_group(0)
        .spawn()
        .unwrap();
    for (job_id, child) in [
        (&first_service, &first_child),
        (&second_service, &second_child),
    ] {
        let pid = i64::from(child.id());
        mark_queue_job_running(&queue_state_dir, job_id, &test_now_rfc3339(), pid, pid);
    }

    let summary = RetainedQueueStore::recover_queue_jobs_in_state_dir_with_policy(
        &queue_state_dir,
        &message_queue_db,
        0,
        QueueAdmissionPolicy {
            max_running_jobs: 4,
            service_max_concurrent: 2,
            ..QueueAdmissionPolicy::default()
        },
    )
    .unwrap();
    assert_eq!(summary.recovered_running, 2);
    assert_eq!(summary.polling_running, 2);
    assert_eq!(summary.started_pending, 1);
    let completed = wait_for_queue_job_state(app, &background, &["succeeded"]).await;
    assert_eq!(completed["type"], "background");
    assert_eq!(completed["exit_code"], 0);
    let _ = first_child.wait();
    let _ = second_child.wait();
}

#[cfg(unix)]
#[tokio::test]
async fn queue_runtime_recovery_over_service_capacity_holds_only_at_applicable_limits() {
    let state_dir = unique_temp_path().with_extension("queue-recover-reduced-service-capacity");
    let message_queue_db = state_dir.with_extension("message-queue.db");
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
                env: Default::default(),
                timeout_seconds: 60,
                cpu_percent: None,
                gpu_percent: None,
                memory_bytes: None,
                rank_tickets: None,
            },
        )
        .unwrap()
    };
    let services = [
        create_job("service", "old service one"),
        create_job("service", "old service two"),
        create_job("service", "old service three"),
        create_job("service", "old service four"),
    ];
    let background = create_job("background", "finite background");
    let pending_service = create_job("service", "new service");
    set_queue_job_holding_reason(&state_dir, &background.id, "memory_pressure");
    let mut children = services
        .iter()
        .map(|service| {
            let child = Command::new("/bin/zsh")
                .arg("-lc")
                .arg("sleep 30")
                .process_group(0)
                .spawn()
                .unwrap();
            let pid = i64::from(child.id());
            mark_queue_job_running(&state_dir, &service.id, &test_now_rfc3339(), pid, pid);
            child
        })
        .collect::<Vec<_>>();

    let summary = RetainedQueueStore::recover_queue_jobs_in_state_dir_with_policy(
        &state_dir,
        &message_queue_db,
        0,
        QueueAdmissionPolicy {
            // Previously admitted under 8/4; now reduced to 4/3.
            max_running_jobs: 4,
            service_max_concurrent: 3,
            ..QueueAdmissionPolicy::default()
        },
    )
    .unwrap();
    assert_eq!(summary.recovered_running, 4);
    assert_eq!(summary.started_pending, 0);
    for service in &services {
        let record = RetainedQueueStore::get_queue_job_from_path(
            &state_dir.join("queue_runner.db"),
            &service.id,
        )
        .unwrap()
        .unwrap();
        assert_eq!(record.state, "running");
    }
    let background_record = RetainedQueueStore::get_queue_job_from_path(
        &state_dir.join("queue_runner.db"),
        &background.id,
    )
    .unwrap()
    .unwrap();
    assert_eq!(background_record.state, "pending");
    assert_eq!(
        background_record.holding_reason.as_deref(),
        Some("concurrency_cap")
    );

    // With global room, service overcapacity no longer wedges finite work.
    RetainedQueueStore::admit_queue_jobs_in_state_dir_continuing_after_failed_start_with_policy(
        &state_dir,
        &message_queue_db,
        0,
        QueueAdmissionPolicy {
            max_running_jobs: 8,
            service_max_concurrent: 3,
            ..QueueAdmissionPolicy::default()
        },
    )
    .unwrap();
    let background_record = RetainedQueueStore::get_queue_job_from_path(
        &state_dir.join("queue_runner.db"),
        &background.id,
    )
    .unwrap()
    .unwrap();
    assert!(background_record.started_at.is_some());
    let service_record = RetainedQueueStore::get_queue_job_from_path(
        &state_dir.join("queue_runner.db"),
        &pending_service.id,
    )
    .unwrap()
    .unwrap();
    assert_eq!(service_record.state, "pending");
    assert_eq!(
        service_record.holding_reason.as_deref(),
        Some("concurrency_cap")
    );

    for child in &mut children {
        let _ = child.kill();
        let _ = child.wait();
    }
    let _ = fs::remove_dir_all(&state_dir);
    let _ = fs::remove_file(&message_queue_db);
}

#[cfg(unix)]
#[tokio::test]
async fn queue_runtime_recovery_times_out_and_stops_live_running_job() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-recover-timeout");
    let message_queue_db = state_file.with_extension("queue-recover-timeout-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let app = queue_runtime_test_app(
        &state_file,
        &queue_state_dir,
        &message_queue_db,
        false,
        true,
    );
    let job_id = create_pending_queue_job(
        app.clone(),
        &working_dir,
        "recover timeout",
        "printf never-completes",
        1,
    )
    .await;
    let ready_path = queue_state_dir.join("recover-timeout.ready");
    let mut child = Command::new("/bin/zsh")
        .arg("-lc")
        .arg("trap '' TERM; printf ready > \"$READY_PATH\"; while true; do sleep 1; done")
        .env("READY_PATH", &ready_path)
        .process_group(0)
        .spawn()
        .unwrap();
    let _ready = wait_for_file_contains(&ready_path, "ready").await;
    let pid = i64::from(child.id());
    mark_queue_job_running(&queue_state_dir, &job_id, "2026-06-14T00:00:00Z", pid, pid);

    let summary =
        RetainedQueueStore::recover_queue_jobs_in_state_dir(&queue_state_dir, &message_queue_db, 0)
            .unwrap();

    assert_eq!(summary.recovered_running, 1);
    // A deliberate stop of a live job is waited out by its poller, so
    // startup is never held for a job's stop grace (sm#2146).
    assert_eq!(summary.polling_running, 1);
    let mut exited = false;
    for _ in 0..50 {
        if child.try_wait().unwrap().is_some() {
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if !exited {
        let _ = Command::new("/bin/kill")
            .arg("-KILL")
            .arg(format!("-{pid}"))
            .status();
        let _ = child.wait();
    }
    assert!(exited, "recovered timed-out process was not stopped");
    let mut detail = Value::Null;
    for _ in 0..50 {
        let (status, current) = get_json(app.clone(), &format!("/queue-jobs/{job_id}")).await;
        assert_eq!(status, StatusCode::OK);
        detail = current;
        if detail["state"] != "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(detail["state"], "timed_out");
    assert!(queue_job_completion_notified_at(&queue_state_dir, &job_id).is_some());
}

#[tokio::test]
async fn queue_job_cancel_persists_pending_cancel() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-cancel");
    let message_queue_db = state_file.with_extension("queue-cancel-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 0,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: message_queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, payload) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "tests",
            "label": "cancel queue",
            "argv": ["echo", "cancel"],
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 5
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["state"], "pending");
    let job_id = payload["id"].as_str().unwrap();

    let (status, cancelled) =
        delete_json(app.clone(), &format!("/queue-jobs/{job_id}"), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["id"], job_id);
    assert_eq!(cancelled["state"], "cancelled");
    assert!(cancelled["finished_at"].as_str().is_some());

    let (status, detail) = get_json(app, &format!("/queue-jobs/{job_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["state"], "cancelled");
    assert!(queue_job_completion_notified_at(&queue_state_dir, job_id).is_some());
    let notifications = queued_message_texts(&message_queue_db, "run12345");
    assert_eq!(notifications.len(), 1);
    assert!(queue_completion_matches(
        &notifications[0],
        job_id,
        "cancelled"
    ));
}

#[tokio::test]
async fn queue_job_cancel_does_not_admit_pending_jobs_without_runtime_ownership() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-cancel-no-runtime-admission");
    let message_queue_db = state_file.with_extension("queue-cancel-no-runtime-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 0,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: message_queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let first_id = create_pending_queue_job(
        app.clone(),
        &working_dir,
        "cancel fixture first",
        "printf first-should-not-run",
        5,
    )
    .await;
    let second_id = create_pending_queue_job(
        app.clone(),
        &working_dir,
        "cancel fixture second",
        "printf second-should-not-run",
        5,
    )
    .await;

    let (status, cancelled) = delete_json(
        app.clone(),
        "/queue-jobs/cancel%20fixture%20first",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cancelled["id"], first_id);
    assert_eq!(cancelled["state"], "cancelled");

    tokio::time::sleep(Duration::from_millis(200)).await;
    let (status, second_detail) = get_json(app, &format!("/queue-jobs/{second_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second_detail["state"], "pending");
    assert_eq!(second_detail["pid"], Value::Null);
    // Readable aliases reserve an empty log at enqueue; no runner wrote output.
    assert_eq!(
        fs::read(queue_state_dir.join(format!("logs/{second_id}.log"))).unwrap(),
        b""
    );
}

#[tokio::test]
async fn queue_job_cancel_terminates_running_job() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-cancel-running");
    let message_queue_db = state_file.with_extension("queue-cancel-running-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 0,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: message_queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.runtime_enabled = true;
    let app = router(AppState::new(config));

    let (status, payload) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "tests",
            "label": "cancel running queue",
            "script": "printf 'before-cancel\\n'; sleep 5; printf 'after-cancel\\n'",
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 20
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let job_id = payload["id"].as_str().unwrap().to_owned();
    let running = wait_for_queue_job_state(app.clone(), &job_id, &["running"]).await;
    assert!(running["pid"].as_i64().unwrap_or_default() > 0);
    let log_path = queue_state_dir.join(format!("logs/{job_id}.log"));
    let log = wait_for_file_contains(&log_path, "before-cancel").await;
    assert!(!log.contains("after-cancel"));

    let (status, cancelled) =
        delete_json(app.clone(), &format!("/queue-jobs/{job_id}"), json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cancelled["state"], "cancelled");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (status, detail) = get_json(app, &format!("/queue-jobs/{job_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["state"], "cancelled");
    let log = fs::read_to_string(&log_path).unwrap();
    assert!(log.contains("before-cancel"));
    assert!(!log.contains("after-cancel"));
    assert!(queue_job_completion_notified_at(&queue_state_dir, &job_id).is_some());
    let notifications = queued_message_texts(&message_queue_db, "run12345");
    assert_eq!(notifications.len(), 1);
    assert!(queue_completion_matches(
        &notifications[0],
        &job_id,
        "cancelled"
    ));
    assert!(notifications[0].contains(&format!("Log: {}", log_path.display())));
    assert!(!notifications[0].contains("before-cancel"));
    assert!(!notifications[0].contains("log tail:"));
}

#[tokio::test]
async fn queue_job_cancel_admits_next_pending_job() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-cancel-admits-next");
    let message_queue_db = state_file.with_extension("queue-cancel-admits-next-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let app = queue_runtime_test_app(
        &state_file,
        &queue_state_dir,
        &message_queue_db,
        true,
        false,
    );

    let (status, first) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "tests",
            "label": "cancel admits first",
            "script": gated_script("first.release", "printf first-end"),
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 60
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let first_id = first["id"].as_str().unwrap().to_owned();
    let (status, second) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "tests",
            "label": "cancel admits second",
            "script": gated_script("second.release", "printf second-end"),
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 60
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let second_id = second["id"].as_str().unwrap().to_owned();
    let first_running = wait_for_queue_job_state(app.clone(), &first_id, &["running"]).await;
    let second_running = wait_for_queue_job_state(app.clone(), &second_id, &["running"]).await;
    assert!(first_running["pid"].as_i64().unwrap_or_default() > 0);
    assert!(second_running["pid"].as_i64().unwrap_or_default() > 0);

    let third_id = create_pending_queue_job(
        app.clone(),
        &working_dir,
        "cancel admits third",
        "printf third-started",
        10,
    )
    .await;
    let (status, third_pending) = get_json(app.clone(), &format!("/queue-jobs/{third_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(third_pending["state"], "pending");
    assert_eq!(third_pending["holding_reason"], "concurrency_cap");

    let (status, cancelled) = delete_json(
        app.clone(),
        "/queue-jobs/cancel%20admits%20first",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cancelled["id"], first_id);
    assert_eq!(cancelled["state"], "cancelled");
    let third_final = wait_for_queue_job_state(app.clone(), &third_id, &["succeeded"]).await;
    assert_eq!(third_final["exit_code"], 0);
    assert_eq!(third_final["holding_reason"], Value::Null);
    assert_eq!(
        fs::read_to_string(queue_state_dir.join(format!("logs/{third_id}.log"))).unwrap(),
        "third-started"
    );
    release_gate(&working_dir, "second.release");
    let second_final = wait_for_queue_job_state(app, &second_id, &["succeeded"]).await;
    assert_eq!(second_final["exit_code"], 0);
    assert!(queue_job_completion_notified_at(&queue_state_dir, &first_id).is_some());
    assert!(queue_job_completion_notified_at(&queue_state_dir, &third_id).is_some());
}

#[cfg(unix)]
#[tokio::test]
async fn queue_job_cancel_force_stops_unmonitored_running_process_group() {
    let state_file = write_session_fixture();
    let queue_state_dir = state_file.with_extension("queue-runner-cancel-unmonitored");
    let message_queue_db = state_file.with_extension("queue-cancel-unmonitored-message-queue.db");
    let working_dir = unique_temp_path().with_extension("queue-cwd");
    fs::create_dir_all(&working_dir).unwrap();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 0,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: message_queue_db.display().to_string(),
        },
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, payload) = post_json(
        app.clone(),
        "/queue-jobs",
        json!({
            "type": "tests",
            "label": "cancel unmonitored queue",
            "argv": ["echo", "cancel"],
            "cwd": working_dir.display().to_string(),
            "notify_target": "run12345",
            "requester_session_id": "run12345",
            "timeout_seconds": 30
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let job_id = payload["id"].as_str().unwrap().to_owned();
    let ready_path = queue_state_dir.join("unmonitored.ready");
    let mut child = Command::new("/bin/zsh")
        .arg("-lc")
        .arg("trap '' TERM; printf ready > \"$READY_PATH\"; while true; do sleep 1; done")
        .env("READY_PATH", &ready_path)
        .process_group(0)
        .spawn()
        .unwrap();
    let _ready = wait_for_file_contains(&ready_path, "ready").await;
    let pid = i64::from(child.id());
    let conn = Connection::open(queue_state_dir.join("queue_runner.db")).unwrap();
    conn.execute(
        r#"
        UPDATE queue_jobs
        SET state = 'running',
            started_at = '2026-06-14T00:00:00Z',
            pid = ?2,
            process_group_id = ?2
        WHERE id = ?1
        "#,
        (&job_id, pid),
    )
    .unwrap();

    let (status, cancelled) =
        delete_json(app.clone(), &format!("/queue-jobs/{job_id}"), json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cancelled["state"], "cancelled");

    let mut exited = false;
    for _ in 0..50 {
        if child.try_wait().unwrap().is_some() {
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if !exited {
        let _ = Command::new("/bin/kill")
            .arg("-KILL")
            .arg(format!("-{pid}"))
            .status();
        let _ = child.wait();
    }
    assert!(exited, "unmonitored queue process was not force-stopped");
    assert!(queue_job_completion_notified_at(&queue_state_dir, &job_id).is_some());
    let notifications = queued_message_texts(&message_queue_db, "run12345");
    assert_eq!(notifications.len(), 1);
    assert!(queue_completion_matches(
        &notifications[0],
        &job_id,
        "cancelled"
    ));
}

#[tokio::test]
async fn auth_session_reports_disabled_bypass_when_google_auth_not_requested() {
    let app = router(AppState::new(AppConfig::default()));

    let (status, payload) = get_json(app, "/auth/session").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload,
        json!({
            "enabled": false,
            "authenticated": true,
            "bypass": true,
            "email": null,
            "name": null
        })
    );
}

#[tokio::test]
async fn device_google_auth_route_preserves_validation_and_config_errors() {
    let app = router(AppState::new(AppConfig::default()));

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/device/google")
                .header("content-type", "application/json")
                .body(Body::from(b"{}".to_vec()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        String::from_utf8_lossy(&body).contains("id_token"),
        "body={}",
        String::from_utf8_lossy(&body)
    );

    let (status, payload) = post_json(
        app,
        "/auth/device/google",
        json!({"id_token": "google-id-token"}),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(payload["detail"], "Google auth is not configured");
}

#[tokio::test]
async fn tmux_client_hook_preserves_local_only_and_event_validation() {
    let app = router(AppState::new(AppConfig::default()));

    let (status, payload) = post_json_with_headers_and_peer(
        app.clone(),
        "/hooks/tmux-client?event=unsupported",
        json!({}),
        &[("host", "127.0.0.1:8421")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(payload["detail"], "unsupported tmux client event");

    let (status, payload) = post_json_with_headers_and_peer(
        app.clone(),
        "/hooks/tmux-client?event=client-session-changed&session=tmux-test&tty=%2Fdev%2Fttys008&client_pid=123",
        json!({}),
        &[("host", "127.0.0.1:8421")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "ok");
    assert_eq!(payload["tmux_client_event_version"], 1);

    let (status, payload) = get_json(app.clone(), "/events/state").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["tmux_client_event_version"], 1);
    assert_eq!(
        payload["last_tmux_client_event"]["type"],
        "tmux_client_event"
    );
    assert_eq!(
        payload["last_tmux_client_event"]["event"],
        "client-session-changed"
    );
    assert_eq!(
        payload["last_tmux_client_event"]["tmux_session"],
        "tmux-test"
    );
    assert_eq!(payload["last_tmux_client_event"]["tty"], "/dev/ttys008");
    assert_eq!(payload["last_tmux_client_event"]["client_pid"], "123");
    assert_eq!(payload["last_tmux_client_event"]["version"], 1);
    assert!(payload["last_tmux_client_event"]["received_at"].is_string());

    let (status, payload) = post_json_with_headers_and_peer(
        app.clone(),
        "/hooks/tmux-client?event=client-detached&session=tmux-test",
        json!({}),
        &[("host", "127.0.0.1:8421")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["tmux_client_event_version"], 2);

    let (status, payload) = post_json_with_headers_and_peer(
        app,
        "/hooks/tmux-client?event=client-session-changed",
        json!({}),
        &[("host", "127.0.0.1:8421")],
        Some(SocketAddr::from(([203, 0, 113, 10], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        payload["detail"],
        "tmux client hooks must originate locally"
    );
}

#[tokio::test]
async fn tmux_client_hook_revives_stopped_codex_fork_with_live_tmux_session() {
    if !tmux_available() {
        return;
    }

    let state_file = unique_temp_path();
    let log_dir = unique_short_temp_dir("sm-rust-hook-revive");
    let working_dir = unique_short_temp_dir("sm-rust-hook-revive-work");
    fs::create_dir_all(&log_dir).unwrap();
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-hook-revive-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let tmux_session = "codex-fork-revive";
    let status = Command::new("tmux")
        .args([
            "-L",
            &tmux_socket,
            "new-session",
            "-d",
            "-s",
            tmux_session,
            "sleep 60",
        ])
        .status()
        .unwrap();
    assert!(status.success());
    assert!(tmux_session_exists(&tmux_socket, tmux_session));

    fs::write(
        &state_file,
        json!({
            "sessions": [
                {
                    "id": "remote-revive",
                    "name": "remote-codex-fork-revive",
                    "working_dir": working_dir.display().to_string(),
                    "tmux_session": tmux_session,
                    "tmux_socket_name": tmux_socket,
                    "provider": "codex-fork",
                    "node": "macbook",
                    "log_file": log_dir.join("remote-revive.log").display().to_string(),
                    "provider_resume_id": "remote-thread-123",
                    "friendly_name": "remote-hidden-agent",
                    "status": "stopped",
                    "stopped_at": "2026-06-17T20:16:56Z",
                    "completion_status": "killed",
                    "completion_message": "retry error",
                    "completed_at": "2026-06-17T20:16:56Z",
                    "error_message": "codex_fork_control_degraded: stale control socket",
                    "created_at": "2026-06-17T19:00:00Z",
                    "last_activity": "2026-06-17T20:16:56Z"
                },
                {
                    "id": "retired-local",
                    "name": "codex-fork-retired-local",
                    "working_dir": working_dir.display().to_string(),
                    "tmux_session": tmux_session,
                    "tmux_socket_name": tmux_socket,
                    "provider": "codex-fork",
                    "log_file": log_dir.join("retired-local.log").display().to_string(),
                    "provider_resume_id": "retired-thread-123",
                    "friendly_name": "retired-local-agent",
                    "status": "stopped",
                    "stopped_at": "2026-06-17T20:16:56Z",
                    "completion_status": "killed",
                    "completion_message": "Terminated via sm kill",
                    "completed_at": "2026-06-17T20:16:56Z",
                    "created_at": "2026-06-17T19:00:00Z",
                    "last_activity": "2026-06-17T20:16:56Z"
                },
                {
                    "id": "revive1",
                    "name": "codex-fork-revive",
                    "working_dir": working_dir.display().to_string(),
                    "tmux_session": tmux_session,
                    "tmux_socket_name": tmux_socket,
                    "provider": "codex-fork",
                    "log_file": log_dir.join("revive1.log").display().to_string(),
                    "provider_resume_id": "provider-thread-123",
                    "friendly_name": "hidden-live-agent",
                    "status": "stopped",
                    "stopped_at": "2026-06-17T20:16:56Z",
                    "completion_status": null,
                    "completion_message": null,
                    "completed_at": null,
                    "error_message": "codex_fork_control_degraded: stale control socket",
                    "created_at": "2026-06-17T19:00:00Z",
                    "last_activity": "2026-06-17T20:16:56Z"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();

    let mut config = config_with_state_file(&state_file);
    config.rust_core.runtime_enabled = true;
    config.rust_core.tmux_socket_name = Some(tmux_socket.clone());
    config.rust_core.log_dir = Some(log_dir.display().to_string());
    let app = router(AppState::new(config));

    let (status, payload) = get_json(app.clone(), "/sessions").await;
    assert_eq!(status, StatusCode::OK);
    assert!(payload["sessions"].as_array().unwrap().is_empty());

    let (status, payload) = post_json_with_headers_and_peer(
        app.clone(),
        "/hooks/tmux-client?event=client-detached&session=codex-fork-revive",
        json!({}),
        &[("host", "127.0.0.1:8421")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "ok");
    assert!(payload.get("revived_session_id").is_none());

    let (status, payload) = get_json(app.clone(), "/sessions").await;
    assert_eq!(status, StatusCode::OK);
    assert!(payload["sessions"].as_array().unwrap().is_empty());

    let (status, payload) = post_json_with_headers_and_peer(
        app.clone(),
        "/hooks/tmux-client?event=client-session-changed&session=&client_session=codex-fork-revive",
        json!({}),
        &[("host", "127.0.0.1:8421")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "ok");
    assert_eq!(payload["revived_session_id"], "revive1");

    let (status, payload) = get_json(app, "/sessions").await;
    assert_eq!(status, StatusCode::OK);
    let sessions = payload["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["id"], "revive1");
    assert_eq!(sessions[0]["status"], "idle");
    assert_eq!(sessions[0]["stopped_at"], Value::Null);

    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let remote = state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "remote-revive")
        .unwrap();
    assert_eq!(remote["status"], "stopped");
    assert_eq!(remote["node"], "macbook");
    let retired = state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "retired-local")
        .unwrap();
    assert_eq!(retired["status"], "stopped");
    assert_eq!(retired["completion_status"], "killed");
    let restored = state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "revive1")
        .unwrap();
    assert_eq!(restored["status"], "idle");
    assert_eq!(restored["stopped_at"], Value::Null);
    assert_eq!(restored["completion_status"], Value::Null);
    assert_eq!(restored["error_message"], Value::Null);
}

#[tokio::test]
async fn shadow_http_reports_match_for_stable_read_only_route() {
    let app = router(AppState::new(AppConfig::default()));
    let python_body = serde_json::to_vec(&json!({ "status": "healthy" })).unwrap();

    let (status, payload) = post_json(
        app.clone(),
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/health",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(&python_body)
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read");
    assert_eq!(payload["comparison"], "match");
    assert_eq!(payload["would_write"], false);
    assert_eq!(payload["predicted_status"], 200);
    assert_eq!(payload["body_sha256_match"], true);
}

#[tokio::test]
async fn shadow_http_treats_events_state_as_status_only() {
    let app = router(AppState::new(AppConfig::default()));
    let python_body = serde_json::to_vec(&json!({
        "tmux_client_event_version": 42,
        "last_tmux_client_event": {
            "type": "tmux_client_event",
            "event": "client-attached",
            "tmux_session": "codex-fork-live",
            "version": 42
        }
    }))
    .unwrap();

    let (status, payload) = post_json(
        app.clone(),
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/events/state",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(&python_body)
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read_status_only");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["would_write"], false);
    assert_eq!(payload["predicted_status"], 200);
    assert_eq!(payload["predicted_body_sha256"], Value::Null);
    assert_eq!(payload["body_sha256_match"], Value::Null);
}

#[tokio::test]
async fn shadow_http_treats_nodes_as_status_only_until_node_agents_are_ported() {
    let app = router(AppState::new(AppConfig::default()));
    let python_body = br#"{"default":"primary","nodes":[{"id":"primary","primary":true,"ssh":null,"api_url":null,"hook_base_url":null,"projects_root":null,"log_dir":null,"codex_fork_node_agent":true}]}"#;

    let (status, payload) = post_json(
        app.clone(),
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/nodes",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(python_body)
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read_status_only");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["would_write"], false);
    assert_eq!(payload["predicted_status"], 200);
    assert_eq!(payload["predicted_body_sha256"], Value::Null);

    let python_body = br#"{"node":"primary","ok":true,"error":null}"#;
    let (status, payload) = post_json(
        app.clone(),
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "POST",
                "path": "/nodes/primary/ping",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(python_body)
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read_status_only");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["would_write"], false);
    assert_eq!(payload["predicted_status"], 200);
    assert_eq!(payload["predicted_body_sha256"], Value::Null);
}

#[tokio::test]
async fn shadow_http_treats_live_session_lists_as_status_only() {
    let app = router(AppState::new(config_with_state_file(
        &write_session_fixture(),
    )));

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/sessions",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(b"{\"sessions\":[{\"activity_state\":\"working\"}]}")
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read_status_only");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["predicted_status"], 200);
    assert_eq!(payload["predicted_body_sha256"], Value::Null);
    assert_eq!(payload["body_sha256_match"], Value::Null);
}

#[tokio::test]
async fn shadow_http_treats_live_session_detail_as_status_only() {
    let app = router(AppState::new(config_with_state_file(
        &write_session_fixture(),
    )));

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/sessions/run12345",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(b"{\"id\":\"run12345\",\"activity_state\":\"working\"}")
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read_status_only");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["predicted_status"], 200);
    assert_eq!(payload["predicted_body_sha256"], Value::Null);
    assert_eq!(payload["body_sha256_match"], Value::Null);
}

#[tokio::test]
async fn shadow_http_reports_codex_review_request_detail_200_as_status_only() {
    let state_file = unique_temp_path();
    let queue_db = state_file.with_extension("codex-review-requests.db");
    fs::write(&state_file, json!({ "sessions": [] }).to_string()).unwrap();
    create_codex_review_request_fixture_db(&queue_db);
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    }));
    let python_body = br#"{"id":"active-old","repo":"rajeshgoli/session-manager","pr_number":830,"requester_session_id":"requester1","requester_name":"requester1","notify_session_id":"notify1","notify_name":"notify1","steer":"focus nodes","requested_at":"2026-06-01T00:00:00","latest_request_comment_id":111,"latest_request_comment_url":"https://example.com/comment/111","latest_request_posted_at":"2026-06-01T00:00:01","attempt_count":2,"next_retry_at":"2026-06-01T00:10:00","poll_interval_seconds":30,"retry_interval_seconds":600,"pickup_detected_at":"2026-06-01T00:02:00","pickup_source":"issue_comment","review_landed_at":"2026-06-01T00:03:00","review_source":"pull_review","review_comment_id":222,"review_url":"https://example.com/review/222","last_polled_at":"2026-06-01T00:04:00","last_error":null,"state":"completed","is_active":true}"#;

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/review-requests/active-old",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(python_body)
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read_status_only");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["predicted_status"], 200);
    assert_eq!(payload["predicted_body_sha256"], Value::Null);
    assert_eq!(payload["body_sha256_match"], Value::Null);
}

#[tokio::test]
async fn shadow_http_reports_codex_review_request_detail_404() {
    let state_file = unique_temp_path();
    fs::write(&state_file, json!({ "sessions": [] }).to_string()).unwrap();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: state_file
                .with_extension("missing-codex-review.db")
                .display()
                .to_string(),
        },
        ..AppConfig::default()
    }));
    let python_body =
        serde_json::to_vec(&json!({ "detail": "Codex review request not found" })).unwrap();

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/review-requests/missing",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 404,
                "body_sha256": sha256_hex(&python_body)
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read");
    assert_eq!(payload["comparison"], "match");
    assert_eq!(payload["predicted_status"], 404);
    assert_eq!(payload["body_sha256_match"], true);
}

#[tokio::test]
async fn shadow_http_reports_codex_review_request_cancel_as_status_only_without_writing() {
    let state_file = unique_temp_path();
    let queue_db = state_file.with_extension("codex-review-requests-shadow-delete.db");
    fs::write(&state_file, json!({ "sessions": [] }).to_string()).unwrap();
    create_codex_review_request_fixture_db(&queue_db);
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    }));
    let python_body = br#"{"id":"active-old","state":"cancelled","is_active":false}"#;

    let (status, payload) = post_json(
        app.clone(),
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "DELETE",
                "path": "/review-requests/active-old",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(python_body)
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload["support_status"],
        "implemented_retained_write_status_only"
    );
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["would_write"], false);
    assert_eq!(payload["predicted_status"], 200);
    assert_eq!(payload["predicted_body_sha256"], Value::Null);
    assert_eq!(payload["body_sha256_match"], Value::Null);

    let (status, detail) = get_json(app, "/review-requests/active-old").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["state"], "completed");
    assert_eq!(detail["is_active"], true);
}

#[tokio::test]
async fn shadow_http_reports_codex_review_request_create_as_status_only_without_writing() {
    let state_file = unique_temp_path();
    let queue_db = state_file.with_extension("codex-review-requests-shadow-create.db");
    fs::write(&state_file, json!({ "sessions": [] }).to_string()).unwrap();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        ..AppConfig::default()
    }));

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "POST",
                "path": "/review-requests",
                "query_string": "",
                "headers": {},
                "body_sha256": sha256_hex(b"{\"pr_number\":967}")
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(b"{\"id\":\"python-owned\"}")
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload["support_status"],
        "implemented_retained_write_status_only"
    );
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["would_write"], false);
    assert_eq!(payload["predicted_status"], 200);
    assert_eq!(payload["predicted_body_sha256"], Value::Null);
    assert_eq!(payload["body_sha256_match"], Value::Null);
    assert!(!queue_db.exists());
}

#[tokio::test]
async fn shadow_http_reports_tool_calls_200_as_status_only() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));
    let python_body = br#"{"session_id":"run12345","tool_calls":[{"timestamp":"2026-06-01 00:02:00","tool_name":"Bash","hook_type":"PreToolUse"}]}"#;

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/sessions/run12345/tool-calls",
                "query_string": "limit=10",
                "headers": {}
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(python_body)
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read_status_only");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["predicted_status"], 200);
    assert_eq!(payload["predicted_body_sha256"], Value::Null);
    assert_eq!(payload["body_sha256_match"], Value::Null);
}

#[tokio::test]
async fn shadow_http_reports_tool_calls_404() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));
    let python_body = serde_json::to_vec(&json!({ "detail": "Session not found" })).unwrap();

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/sessions/missing/tool-calls",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 404,
                "body_sha256": sha256_hex(&python_body)
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read");
    assert_eq!(payload["comparison"], "match");
    assert_eq!(payload["predicted_status"], 404);
    assert_eq!(payload["body_sha256_match"], true);
}

#[tokio::test]
async fn shadow_http_reports_activity_actions_200_as_status_only() {
    let state_file = write_codex_app_session_fixture("codexproj");
    let app = router(AppState::new(config_with_state_file(&state_file)));
    let python_body = br#"{"actions":[]}"#;

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/sessions/codexproj/activity-actions",
                "query_string": "limit=%32&limit=3",
                "headers": {}
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(python_body)
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read_status_only");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["predicted_status"], 200);
    assert_eq!(payload["body_sha256"], Value::Null);
}

#[tokio::test]
async fn shadow_http_reports_activity_actions_stable_failures() {
    let state_file = write_codex_app_session_fixture("codexproj");
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = post_json(
        app.clone(),
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/sessions/missing/activity-actions",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 404,
                "body_sha256": sha256_hex(br#"{"detail":"Session not found"}"#)
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read");
    assert_eq!(payload["comparison"], "match");
    assert_eq!(payload["predicted_status"], 404);

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/sessions/codexproj/activity-actions",
                "query_string": "limit=0",
                "headers": {}
            },
            "python_response": {
                "status": 422,
                "body_sha256": sha256_hex(b"{}")
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read_status_only");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["predicted_status"], 422);
}

#[tokio::test]
async fn shadow_http_reports_codex_events_200_as_status_only() {
    let state_file = write_codex_app_session_fixture("codexapp1");
    let app = router(AppState::new(config_with_state_file(&state_file)));
    let python_body = br#"{"events":[{"session_id":"codexapp1","seq":1,"timestamp":"2026-06-01T00:01:00+00:00","event_type":"turn_started","turn_id":"turn-a","payload_preview":{"message":"start"},"persisted":true}],"earliest_seq":1,"latest_seq":1,"next_seq":2,"history_gap":false,"gap_reason":null}"#;

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/sessions/codexapp1/codex-events",
                "query_string": "limit=200",
                "headers": {}
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(python_body)
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read_status_only");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["predicted_status"], 200);
    assert_eq!(payload["predicted_body_sha256"], Value::Null);
    assert_eq!(payload["body_sha256_match"], Value::Null);
}

#[tokio::test]
async fn shadow_http_reports_codex_events_404() {
    let state_file = write_codex_app_session_fixture("codexapp1");
    let app = router(AppState::new(config_with_state_file(&state_file)));
    let python_body = serde_json::to_vec(&json!({ "detail": "Session not found" })).unwrap();

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/sessions/missing/codex-events",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 404,
                "body_sha256": sha256_hex(&python_body)
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read");
    assert_eq!(payload["comparison"], "match");
    assert_eq!(payload["predicted_status"], 404);
    assert_eq!(payload["body_sha256_match"], true);
}

#[tokio::test]
async fn shadow_http_reports_codex_events_invalid_query_as_status_only_422() {
    let state_file = write_codex_app_session_fixture("codexapp1");
    let app = router(AppState::new(config_with_state_file(&state_file)));
    let python_body = br#"{"detail":[{"type":"greater_than_equal","loc":["query","limit"],"msg":"Input should be greater than or equal to 1","input":"0","ctx":{"ge":1}}]}"#;

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/sessions/codexapp1/codex-events",
                "query_string": "limit=0",
                "headers": {}
            },
            "python_response": {
                "status": 422,
                "body_sha256": sha256_hex(python_body)
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read_status_only");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["predicted_status"], 422);
    assert_eq!(payload["predicted_body_sha256"], Value::Null);
    assert_eq!(payload["body_sha256_match"], Value::Null);
}

#[tokio::test]
async fn shadow_http_uses_decoded_last_codex_events_query_value() {
    let state_file = write_codex_app_session_fixture("codexapp1");
    let app = router(AppState::new(config_with_state_file(&state_file)));
    let python_body = br#"{"events":[],"earliest_seq":null,"latest_seq":null,"next_seq":1,"history_gap":false,"gap_reason":null}"#;

    let (status, payload) = post_json(
        app.clone(),
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/sessions/codexapp1/codex-events",
                "query_string": "limit=0&limit=%32",
                "headers": {}
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(python_body)
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read_status_only");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["predicted_status"], 200);

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/sessions/codexapp1/codex-events",
                "query_string": "limit=2&limit=0",
                "headers": {}
            },
            "python_response": {
                "status": 422,
                "body_sha256": sha256_hex(b"{}")
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read_status_only");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["predicted_status"], 422);

    let app = router(AppState::new(config_with_state_file(&state_file)));
    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/sessions/codexpending/codex-pending-requests",
                "query_string": "include_orphaned=%20true%20",
                "headers": {}
            },
            "python_response": {
                "status": 422,
                "body_sha256": sha256_hex(b"{}")
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read_status_only");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["predicted_status"], 422);
}

#[tokio::test]
async fn shadow_http_reports_codex_pending_requests_200_as_status_only() {
    let state_file = write_codex_app_session_fixture("codexpending");
    let app = router(AppState::new(config_with_state_file(&state_file)));
    let python_body = br#"{"requests":[]}"#;

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/sessions/codexpending/codex-pending-requests",
                "query_string": "include_orphaned=%74&include_orphaned=true",
                "headers": {}
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(python_body)
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read_status_only");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["predicted_status"], 200);
    assert_eq!(payload["body_sha256"], Value::Null);
}

#[tokio::test]
async fn shadow_http_reports_codex_pending_requests_stable_failures() {
    let state_file = write_codex_app_session_fixture("codexpending");
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = post_json(
        app.clone(),
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/sessions/missing/codex-pending-requests",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 404,
                "body_sha256": sha256_hex(br#"{"detail":"Session not found"}"#)
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read");
    assert_eq!(payload["comparison"], "match");
    assert_eq!(payload["predicted_status"], 404);

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/sessions/codexpending/codex-pending-requests",
                "query_string": "include_orphaned=maybe",
                "headers": {}
            },
            "python_response": {
                "status": 422,
                "body_sha256": sha256_hex(b"{}")
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read_status_only");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["predicted_status"], 422);
}

#[tokio::test]
async fn shadow_http_reports_queue_job_detail_404() {
    let state_file = unique_temp_path();
    fs::write(&state_file, json!({ "sessions": [] }).to_string()).unwrap();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: state_file
                .with_extension("missing-queue-runner")
                .display()
                .to_string(),
            cancel_grace_seconds: 0,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        ..AppConfig::default()
    }));
    let python_body = serde_json::to_vec(&json!({ "detail": "Queue job not found" })).unwrap();

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/queue-jobs/missing",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 404,
                "body_sha256": sha256_hex(&python_body)
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read");
    assert_eq!(payload["comparison"], "match");
    assert_eq!(payload["predicted_status"], 404);
    assert_eq!(payload["body_sha256_match"], true);
}

#[tokio::test]
async fn shadow_http_reports_queue_job_detail_200_as_status_only() {
    let state_file = unique_temp_path();
    let queue_state_dir = state_file.with_extension("queue-runner");
    fs::write(&state_file, json!({ "sessions": [] }).to_string()).unwrap();
    create_queue_jobs_fixture_db(&queue_state_dir);
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        queue_runner: QueueRunnerConfig {
            state_dir: queue_state_dir.display().to_string(),
            cancel_grace_seconds: 0,
            configured: true,
            ..QueueRunnerConfig::default()
        },
        ..AppConfig::default()
    }));
    let python_body = br#"{"id":"job-pending","type":"tests","label":"cargo tests","requester_session_id":"requester1","requester_name":null,"notify_session_id":"notify1","notify_name":"notify1","cwd":"/repo","argv":["cargo","test"],"script_path":null,"env":{},"timeout_seconds":900,"state":"pending","holding_reason":"memory","queued_at":"2026-06-01T00:00:00","started_at":null,"finished_at":null,"pid":null,"process_group_id":null,"exit_code":null,"log_path":"/tmp/job-pending.log","exit_code_path":null,"wrapper_path":null,"queued_notified_at":null,"started_notified_at":null,"completion_notified_at":null}"#;

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/queue-jobs/job-pending",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(python_body)
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read_status_only");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["predicted_status"], 200);
    assert_eq!(payload["predicted_body_sha256"], Value::Null);
    assert_eq!(payload["body_sha256_match"], Value::Null);
}

#[tokio::test]
async fn shadow_http_does_not_predict_malformed_queue_job_detail_paths() {
    let app = router(AppState::new(AppConfig::default()));

    for path in ["/queue-jobs/", "/queue-jobs/job-pending/extra"] {
        let (status, payload) = post_json(
            app.clone(),
            "/__shadow/http",
            json!({
                "schema_version": 1,
                "request": {
                    "method": "GET",
                    "path": path,
                    "query_string": "",
                    "headers": {}
                },
                "python_response": {
                    "status": 404,
                    "body_sha256": sha256_hex(b"{\"detail\":\"Not Found\"}")
                }
            }),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["support_status"], "unsupported");
        assert_eq!(payload["comparison"], "not_compared");
        assert_eq!(payload["predicted_status"], Value::Null);
        assert_eq!(payload["body_sha256_match"], Value::Null);
    }
}

#[tokio::test]
async fn shadow_http_reports_body_mismatch_for_stable_read_only_route() {
    let app = router(AppState::new(AppConfig::default()));

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/health",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(b"different")
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read");
    assert_eq!(payload["comparison"], "body_mismatch");
    assert_eq!(payload["body_sha256_match"], false);
}

#[tokio::test]
async fn shadow_http_classifies_core_writes_without_side_effects() {
    let app = router(AppState::new(AppConfig::default()));

    let (status, payload) = post_json(
        app.clone(),
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "POST",
                "path": "/sessions",
                "query_string": "",
                "headers": {},
                "body_sha256": sha256_hex(b"{\"working_dir\":\"~\"}")
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(b"{\"id\":\"python-owned\"}")
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "unsupported_retained_write");
    assert_eq!(payload["comparison"], "not_compared");
    assert_eq!(payload["would_write"], false);
    assert!(payload["detail"]
        .as_str()
        .unwrap()
        .contains("never performs retained write side effects"));

    let (status, payload) = post_json(
        app.clone(),
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "POST",
                "path": "/nodes/primary/restore-candidates/stop1234/restore",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(b"{\"id\":\"stop1234\"}")
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "unsupported_retained_write");
    assert_eq!(payload["comparison"], "not_compared");
    assert_eq!(payload["would_write"], false);
    assert!(payload["detail"]
        .as_str()
        .unwrap()
        .contains("never performs retained write side effects"));
}

#[tokio::test]
async fn shadow_http_classifies_native_mobile_writes_without_side_effects() {
    let app = router(AppState::new(AppConfig::default()));
    for path in ["/client/bug-reports", "/deploy/session-manager-android"] {
        let (status, payload) = post_json(
            app.clone(),
            "/__shadow/http",
            json!({
                "schema_version": 1,
                "request": {
                    "method": "POST",
                    "path": path,
                    "query_string": "",
                    "headers": {},
                    "body_sha256": sha256_hex(b"{}")
                },
                "python_response": {
                    "status": 200,
                    "body_sha256": sha256_hex(b"{\"status\":\"python-owned\"}")
                }
            }),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(
            payload["support_status"], "unsupported_retained_write",
            "{path}"
        );
        assert_eq!(payload["comparison"], "not_compared", "{path}");
        assert_eq!(payload["would_write"], false, "{path}");
    }
}

#[tokio::test]
async fn shadow_http_reports_app_artifact_reads_as_status_only() {
    let artifact_root = unique_short_temp_dir("sm-rust-shadow-app-artifacts");
    let app_dir = artifact_root.join("session-manager-android");
    fs::create_dir_all(&app_dir).unwrap();
    fs::write(app_dir.join("deadbeef.apk"), b"apk-bytes").unwrap();
    fs::write(app_dir.join("latest.apk"), b"apk-bytes").unwrap();
    fs::write(
        app_dir.join("meta.json"),
        json!({
            "artifact_hash": "deadbeef",
            "size_bytes": 9,
            "uploaded_at": "2026-06-15T00:00:00Z",
            "uploaded_by": "local_bypass",
            "version_code": 1016,
            "version_name": "0.1.0-shadow"
        })
        .to_string(),
    )
    .unwrap();
    let app = router(AppState::new(AppConfig {
        app_artifacts: AppArtifactsConfig {
            root_dir: artifact_root.display().to_string(),
        },
        ..AppConfig::default()
    }));

    for (path, python_status) in [
        ("/apk", 302),
        ("/apps/session-manager-android/latest.apk", 302),
        ("/apps/session-manager-android/deadbeef.apk", 200),
        ("/apps/session-manager-android/meta.json", 200),
    ] {
        let (status, payload) = post_json(
            app.clone(),
            "/__shadow/http",
            json!({
                "schema_version": 1,
                "request": {
                    "method": "GET",
                    "path": path,
                    "query_string": "",
                    "headers": {}
                },
                "python_response": {
                    "status": python_status,
                    "body_sha256": sha256_hex(b"live-artifact-body-or-redirect")
                }
            }),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(
            payload["support_status"], "implemented_read_status_only",
            "{path}"
        );
        assert_eq!(payload["comparison"], "status_match", "{path}");
        assert_eq!(payload["would_write"], false, "{path}");
        assert_eq!(payload["predicted_status"], python_status, "{path}");
        assert_eq!(payload["predicted_body_sha256"], Value::Null, "{path}");
        assert_eq!(payload["body_sha256_match"], Value::Null, "{path}");
    }

    let _ = fs::remove_dir_all(artifact_root);
}

#[tokio::test]
async fn shadow_http_reports_app_artifact_missing_reads_with_stable_body() {
    let artifact_root = unique_short_temp_dir("sm-rust-shadow-missing-app-artifacts");
    let malformed_app_dir = artifact_root.join("malformed-app");
    fs::create_dir_all(&malformed_app_dir).unwrap();
    fs::write(malformed_app_dir.join("meta.json"), b"{not-json").unwrap();
    let app = router(AppState::new(AppConfig {
        app_artifacts: AppArtifactsConfig {
            root_dir: artifact_root.display().to_string(),
        },
        ..AppConfig::default()
    }));

    for (path, detail) in [
        (
            "/apps/session-manager-android/meta.json",
            "Artifact metadata not found",
        ),
        (
            "/apps/session-manager-android/latest.apk",
            "Artifact not found",
        ),
        (
            "/apps/session-manager-android/deadbeef.apk",
            "Artifact not found",
        ),
    ] {
        let body = serde_json::to_vec(&json!({ "detail": detail })).unwrap();
        let (status, payload) = post_json(
            app.clone(),
            "/__shadow/http",
            json!({
                "schema_version": 1,
                "request": {
                    "method": "GET",
                    "path": path,
                    "query_string": "",
                    "headers": {}
                },
                "python_response": {
                    "status": 404,
                    "body_sha256": sha256_hex(&body)
                }
            }),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(payload["support_status"], "implemented_read", "{path}");
        assert_eq!(payload["comparison"], "match", "{path}");
        assert_eq!(payload["predicted_status"], 404, "{path}");
        assert_eq!(payload["body_sha256_match"], true, "{path}");
    }

    let unreadable_body =
        serde_json::to_vec(&json!({ "detail": "Artifact metadata unreadable" })).unwrap();
    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/apps/malformed-app/meta.json",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 500,
                "body_sha256": sha256_hex(&unreadable_body)
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read");
    assert_eq!(payload["comparison"], "match");
    assert_eq!(payload["predicted_status"], 500);
    assert_eq!(payload["body_sha256_match"], true);

    let _ = fs::remove_dir_all(artifact_root);
}

#[tokio::test]
async fn shadow_http_reports_device_google_auth_as_status_only() {
    let app = router(AppState::new(config_with_state_file_and_auth(
        &write_session_fixture(),
    )));

    let (status, payload) = post_json(
        app.clone(),
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "POST",
                "path": "/auth/device/google",
                "query_string": "",
                "headers": {},
                "body_sha256": sha256_hex(b"{\"id_token\":\"valid\"}")
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(b"{\"access_token\":\"python-owned\"}")
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read_status_only");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["would_write"], false);
    assert_eq!(payload["predicted_status"], 200);
    assert_eq!(payload["predicted_body_sha256"], Value::Null);
    assert_eq!(payload["body_sha256_match"], Value::Null);

    let app = router(AppState::new(config_with_state_file_and_auth(
        &write_session_fixture(),
    )));
    let (status, payload) = post_json(
        app.clone(),
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "POST",
                "path": "/auth/device/google",
                "query_string": "",
                "headers": {},
                "body_sha256": sha256_hex(b"{\"id_token\":\"invalid\"}")
            },
            "python_response": {
                "status": 401,
                "body_sha256": sha256_hex(b"{\"detail\":\"Invalid Google ID token\"}")
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read_status_only");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["would_write"], false);
    assert_eq!(payload["predicted_status"], 401);
    assert_eq!(payload["predicted_body_sha256"], Value::Null);
    assert_eq!(payload["body_sha256_match"], Value::Null);

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "POST",
                "path": "/auth/device/google",
                "query_string": "",
                "headers": {},
                "body_sha256": sha256_hex(b"{\"id_token\":\"unallowlisted\"}")
            },
            "python_response": {
                "status": 403,
                "body_sha256": sha256_hex(b"{\"detail\":\"Google account is not allowlisted\"}")
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read_status_only");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["would_write"], false);
    assert_eq!(payload["predicted_status"], 403);
    assert_eq!(payload["predicted_body_sha256"], Value::Null);
    assert_eq!(payload["body_sha256_match"], Value::Null);

    let app = router(AppState::new(AppConfig::default()));
    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "POST",
                "path": "/auth/device/google",
                "query_string": "",
                "headers": {},
                "body_sha256": sha256_hex(b"{\"id_token\":\"valid\"}")
            },
            "python_response": {
                "status": 503,
                "body_sha256": sha256_hex(b"{\"detail\":\"Google auth is not configured\"}")
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read_status_only");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["predicted_status"], 503);
    assert_eq!(payload["predicted_body_sha256"], Value::Null);
}

#[tokio::test]
async fn shadow_http_preserves_python_auth_denial_for_app_artifact_reads() {
    let app = router(AppState::new(AppConfig::default()));

    for path in ["/apk", "/apps/session-manager-android/meta.json"] {
        let (status, payload) = post_json(
            app.clone(),
            "/__shadow/http",
            json!({
                "schema_version": 1,
                "request": {
                    "method": "GET",
                    "path": path,
                    "query_string": "",
                    "headers": {}
                },
                "python_response": {
                    "status": 401,
                    "body_sha256": sha256_hex(b"{\"detail\":\"Authentication required\"}")
                }
            }),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(payload["support_status"], "python_auth_denial", "{path}");
        assert_eq!(payload["comparison"], "status_match", "{path}");
        assert_eq!(payload["would_write"], false, "{path}");
    }
}

#[tokio::test]
async fn shadow_http_rejects_remote_without_shadow_secret() {
    let app = router(AppState::new(AppConfig::default()));
    let python_body = serde_json::to_vec(&json!({ "status": "healthy" })).unwrap();

    let (status, payload) = post_json_with_headers_and_peer(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/health",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(&python_body)
            }
        }),
        &[],
        Some(SocketAddr::from(([203, 0, 113, 10], 49152))),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        payload["detail"],
        "Rust shadow endpoint requires local peer or shadow secret"
    );
}

#[tokio::test]
async fn shadow_http_allows_remote_with_configured_shadow_secret() {
    let app = router(AppState::new(AppConfig {
        rust_shadow: RustShadowConfig {
            secret: Some("shared-shadow-secret".to_owned()),
        },
        ..AppConfig::default()
    }));
    let python_body = serde_json::to_vec(&json!({ "status": "healthy" })).unwrap();

    let (status, payload) = post_json_with_headers_and_peer(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/health",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(&python_body)
            }
        }),
        &[("x-sm-rust-shadow-secret", "shared-shadow-secret")],
        Some(SocketAddr::from(([203, 0, 113, 10], 49152))),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["comparison"], "match");
}

#[tokio::test]
async fn shadow_http_requires_configured_secret_even_from_loopback() {
    let app = router(AppState::new(AppConfig {
        rust_shadow: RustShadowConfig {
            secret: Some("shared-shadow-secret".to_owned()),
        },
        ..AppConfig::default()
    }));
    let python_body = serde_json::to_vec(&json!({ "status": "healthy" })).unwrap();

    let (status, payload) = post_json_with_headers_and_peer(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/health",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(&python_body)
            }
        }),
        &[],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        payload["detail"],
        "Rust shadow endpoint requires local peer or shadow secret"
    );
}

#[tokio::test]
async fn shadow_http_preserves_python_auth_denial_for_protected_reads() {
    let app = router(AppState::new(AppConfig::default()));

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/sessions",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 401,
                "body_sha256": sha256_hex(b"{\"detail\":\"Authentication required\"}")
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "python_auth_denial");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["predicted_status"], 401);
    assert_eq!(payload["predicted_body_sha256"], Value::Null);
}

#[tokio::test]
async fn shadow_http_treats_auth_session_as_status_only() {
    let app = router(AppState::new(AppConfig {
        google_auth: GoogleAuthConfig {
            enabled: true,
            public_host: Some("sm.example.com".to_owned()),
            client_id: Some("web-client".to_owned()),
            client_secret: Some("web-secret".to_owned()),
            redirect_uri: Some("https://sm.example.com/auth/google/callback".to_owned()),
            allowlist_emails: vec!["user@example.com".to_owned()],
            session_cookie_secret: Some("cookie-secret".to_owned()),
            ..GoogleAuthConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/auth/session",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(b"{\"authenticated\":true}")
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read_status_only");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["predicted_body_sha256"], Value::Null);
}

#[tokio::test]
async fn shadow_http_treats_bootstrap_as_status_only_for_mobile_terminal_metadata() {
    let app = router(AppState::new(AppConfig {
        mobile_terminal: MobileTerminalConfig {
            enabled: true,
            ..MobileTerminalConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/client/bootstrap",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(b"{\"external_access\":{\"mobile_terminal_supported\":true}}")
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read_status_only");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["predicted_status"], 200);
    assert_eq!(payload["predicted_body_sha256"], Value::Null);
}

#[tokio::test]
async fn shadow_http_does_not_treat_static_sessions_route_as_session_id() {
    let app = router(AppState::new(AppConfig::default()));

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/sessions/context-monitor",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(b"{\"enabled\":true}")
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read");
    assert_eq!(payload["comparison"], "body_mismatch");
    assert_eq!(payload["predicted_status"], 200);
}

#[tokio::test]
async fn auth_session_reports_local_bypass_for_localhost_when_auth_is_misconfigured() {
    let app = router(AppState::new(AppConfig {
        google_auth: GoogleAuthConfig {
            enabled: true,
            public_host: Some("sm.example.com".to_owned()),
            ..GoogleAuthConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, payload) = get_json_with_host_and_peer(
        app,
        "/auth/session",
        "localhost:8421",
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload,
        json!({
            "enabled": true,
            "authenticated": true,
            "bypass": true,
            "email": null,
            "name": null
        })
    );
}

#[tokio::test]
async fn auth_session_refuses_public_host_without_ready_google_auth() {
    let app = router(AppState::new(AppConfig {
        google_auth: GoogleAuthConfig {
            enabled: true,
            public_host: Some("sm.example.com".to_owned()),
            ..GoogleAuthConfig::default()
        },
        ..AppConfig::default()
    }));

    // The public host answers only a login, which incomplete Google auth cannot give (#2603).
    let (status, payload) = get_json_with_host(app, "/auth/session", "sm.example.com").await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{payload}");
    assert_eq!(payload["detail"], "Google auth is enabled but incomplete");
}

#[tokio::test]
async fn auth_session_does_not_bypass_for_spoofed_localhost_host_from_remote_peer() {
    let app = router(AppState::new(AppConfig {
        google_auth: GoogleAuthConfig {
            enabled: true,
            public_host: Some("sm.example.com".to_owned()),
            ..GoogleAuthConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, payload) = get_json_with_host_and_peer(
        app,
        "/auth/session",
        "localhost:8421",
        Some(SocketAddr::from(([203, 0, 113, 10], 49152))),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload,
        json!({
            "enabled": true,
            "authenticated": false,
            "bypass": false,
            "email": null,
            "name": null,
            "error": "misconfigured"
        })
    );
}

#[tokio::test]
async fn bootstrap_preserves_native_schema_without_termux_or_terminal_when_disabled() {
    let app = router(AppState::new(AppConfig {
        google_auth: GoogleAuthConfig {
            client_id: Some("web-client-id".to_owned()),
            ..GoogleAuthConfig::default()
        },
        external_access: ExternalAccessConfig {
            public_http_host: Some("sm.example.com".to_owned()),
            public_ssh_host: Some("ssh.sm.example.com".to_owned()),
            ssh_username: Some("rajesh".to_owned()),
            ..ExternalAccessConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, payload) = get_json(app, "/client/bootstrap").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload,
        json!({
            "auth": {
                "mode": "browser_session_cookie",
                "session_endpoint": "/auth/session",
                "login_endpoint": "/auth/google/login",
                "logout_endpoint": "/auth/logout",
                "device_auth_endpoint": "/auth/device/google",
                "device_auth_token_type": "Bearer",
                "google_server_client_id": "web-client-id"
            },
            "external_access": {
                "public_http_host": "sm.example.com",
                "public_ssh_host": "ssh.sm.example.com",
                "ssh_username": "rajesh",
                "termux_attach_supported": false,
                "mobile_terminal_supported": false,
                "mobile_terminal_ws_url": null,
                "studio_ssh_enabled": false,
                "studio_ssh_host": "studio-ssh.rajeshgo.li"
            },
            "session_open_defaults": {
                "preferred_action": "details",
                "termux_package": "com.termux"
            },
            "switches": {}
        })
    );
    assert!(payload["external_access"]
        .get("ssh_proxy_command")
        .is_none());
}

#[tokio::test]
async fn bootstrap_advertises_configured_mobile_terminal() {
    let app = router(AppState::new(AppConfig {
        google_auth: GoogleAuthConfig {
            client_id: Some("web-client-id".to_owned()),
            ..GoogleAuthConfig::default()
        },
        external_access: ExternalAccessConfig {
            public_http_host: Some("sm.example.com".to_owned()),
            ..ExternalAccessConfig::default()
        },
        mobile_terminal: MobileTerminalConfig {
            enabled: true,
            ..MobileTerminalConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, payload) = get_json(app, "/client/bootstrap").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload["external_access"]["mobile_terminal_supported"],
        true
    );
    assert_eq!(
        payload["external_access"]["mobile_terminal_ws_url"],
        "wss://sm.example.com/client/terminal"
    );
    assert_eq!(
        payload["session_open_defaults"],
        json!({
            "preferred_action": "mobile_terminal",
            "termux_package": "com.termux"
        })
    );
}

#[tokio::test]
async fn bootstrap_does_not_advertise_mobile_terminal_without_public_ws_url() {
    let app = router(AppState::new(AppConfig {
        mobile_terminal: MobileTerminalConfig {
            enabled: true,
            ..MobileTerminalConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, payload) = get_json(app, "/client/bootstrap").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload["external_access"]["mobile_terminal_supported"],
        false
    );
    assert_eq!(
        payload["external_access"]["mobile_terminal_ws_url"],
        Value::Null
    );
    assert_eq!(
        payload["session_open_defaults"],
        json!({
            "preferred_action": "details",
            "termux_package": "com.termux"
        })
    );
}

#[tokio::test]
async fn absent_routes_are_not_implemented() {
    let app = router(AppState::new(AppConfig::default()));

    let (status, payload) = get_json(app, "/api/sessions").await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload, json!({ "detail": "Not Found" }));
}

#[tokio::test]
async fn events_state_returns_fallback_snapshot() {
    let app = router(AppState::new(AppConfig::default()));

    let (status, payload) = get_json(app, "/events/state").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload,
        json!({
            "tmux_client_event_version": 0,
            "last_tmux_client_event": null
        })
    );
}

#[tokio::test]
async fn events_stream_emits_hello_frame_with_sse_headers() {
    let app = router(AppState::new(AppConfig::default()));

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/events")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let mut body_stream = response.into_body().into_data_stream();
    let first_chunk = body_stream.next().await.unwrap().unwrap();

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("text/event-stream")
    );
    assert_eq!(
        headers
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("no-cache")
    );
    assert_eq!(
        headers
            .get("x-accel-buffering")
            .and_then(|value| value.to_str().ok()),
        Some("no")
    );
    assert_eq!(
        String::from_utf8(first_chunk.to_vec()).unwrap(),
        "event: hello\ndata: {\"tmux_client_event_version\":0,\"last_tmux_client_event\":null}\n\n"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(20), body_stream.next())
            .await
            .is_err(),
        "SSE stream closed before the keepalive interval"
    );
}

#[tokio::test]
async fn events_stream_broadcasts_tmux_client_hook_events() {
    let app = router(AppState::new(AppConfig::default()));

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/events")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body_stream = response.into_body().into_data_stream();
    let first_chunk = body_stream.next().await.unwrap().unwrap();
    assert_eq!(
        String::from_utf8(first_chunk.to_vec()).unwrap(),
        "event: hello\ndata: {\"tmux_client_event_version\":0,\"last_tmux_client_event\":null}\n\n"
    );

    let (status, payload) = post_json_with_headers_and_peer(
        app,
        "/hooks/tmux-client?event=client-attached&session=tmux-live&tty=%2Fdev%2Fttys008&client_pid=456",
        json!({}),
        &[("host", "127.0.0.1:8421")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["tmux_client_event_version"], 1);

    let event_chunk = tokio::time::timeout(Duration::from_secs(1), body_stream.next())
        .await
        .expect("timed out waiting for tmux client event")
        .unwrap()
        .unwrap();
    let event_text = String::from_utf8(event_chunk.to_vec()).unwrap();
    assert!(
        event_text.starts_with("event: tmux_client_event\n"),
        "{event_text}"
    );
    assert!(
        event_text.contains("\"event\":\"client-attached\""),
        "{event_text}"
    );
    assert!(
        event_text.contains("\"tmux_session\":\"tmux-live\""),
        "{event_text}"
    );
    assert!(
        event_text.contains("\"tty\":\"/dev/ttys008\""),
        "{event_text}"
    );
    assert!(
        event_text.contains("\"client_pid\":\"456\""),
        "{event_text}"
    );
    assert!(event_text.contains("\"version\":1"), "{event_text}");
}

#[tokio::test]
async fn events_stream_hello_includes_latest_tmux_client_event_state() {
    let app = router(AppState::new(AppConfig::default()));

    let (status, payload) = post_json_with_headers_and_peer(
        app.clone(),
        "/hooks/tmux-client?event=client-attached&session=tmux-before-stream",
        json!({}),
        &[("host", "127.0.0.1:8421")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["tmux_client_event_version"], 1);

    let response = app
        .oneshot(
            Request::builder()
                .uri("/events")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body_stream = response.into_body().into_data_stream();
    let first_chunk = body_stream.next().await.unwrap().unwrap();
    let hello_text = String::from_utf8(first_chunk.to_vec()).unwrap();
    assert!(hello_text.starts_with("event: hello\n"), "{hello_text}");
    assert!(
        hello_text.contains("\"tmux_client_event_version\":1"),
        "{hello_text}"
    );
    assert!(
        hello_text.contains("\"event\":\"client-attached\""),
        "{hello_text}"
    );
    assert!(
        hello_text.contains("\"tmux_session\":\"tmux-before-stream\""),
        "{hello_text}"
    );
}

#[tokio::test]
async fn events_state_rejects_public_host_when_google_auth_enabled() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file_and_auth(&state_file)));

    let (status, payload) = get_json_with_host(app, "/events/state", "sm.example.com").await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        payload,
        json!({
            "detail": "Authentication required",
            "login_url": "/auth/google/login?next=%2Fevents%2Fstate"
        })
    );
}

#[tokio::test]
async fn sessions_lists_running_sessions_and_filters_stopped_by_default() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = get_json(app, "/sessions").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["sessions"].as_array().unwrap().len(), 2);
    assert_eq!(payload["sessions"][0]["id"], "run12345");
    assert_eq!(payload["sessions"][0]["friendly_name"], "Runner Native");
    assert_eq!(payload["sessions"][0]["activity_state"], "idle");
    assert_eq!(payload["sessions"][0]["provider"], "claude");
    assert_eq!(payload["sessions"][1]["id"], "oldstate");
    assert_eq!(payload["sessions"][1]["friendly_name"], "claude-oldstate");
    assert_eq!(payload["sessions"][1]["status"], "idle");
    assert_eq!(payload["sessions"][1]["activity_state"], "idle");
    assert!(payload["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .all(|session| session["id"] != "stop1234"));
}

#[tokio::test]
async fn sessions_excludes_killed_completion_even_if_status_drifted_idle() {
    let state_file = write_session_fixture();
    let mut state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let session = state["sessions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|session| session["id"] == "oldstate")
        .unwrap();
    session["status"] = json!("idle");
    session["completion_status"] = json!("killed");
    session["stopped_at"] = json!("2026-06-01T00:02:00Z");
    fs::write(&state_file, state.to_string()).unwrap();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = get_json(app, "/sessions").await;

    assert_eq!(status, StatusCode::OK);
    assert!(payload["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .all(|session| session["id"] != "oldstate"));
}

#[tokio::test]
async fn context_usage_hook_is_served_and_records_tokens() {
    // The route existed only in the Python server until #1132, so every status
    // line post 404'd and tokens_used stayed at its fixture value forever.
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = post_json(
        app.clone(),
        "/hooks/context-usage",
        json!({
            "session_id": "run12345",
            "used_percentage": 41.5,
            "total_input_tokens": 83_000
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "ok");
    assert_eq!(payload["used_percentage"], json!(41.5));

    let (status, payload) = get_json(app.clone(), "/sessions/run12345").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["tokens_used"], json!(83_000));

    let (status, payload) = get_json(app.clone(), "/sessions/run12345/context").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["session_id"], "run12345");
    assert_eq!(payload["used_percentage"], json!(41.5));
    assert_eq!(payload["total_input_tokens"], json!(83_000));
    assert_eq!(payload["lifecycle_status"], "running");
    assert_eq!(payload["state"], "normal");
    assert_eq!(payload["context_monitor_enabled"], true);

    // Before the first API call Claude reports a null percentage on every
    // render; that must not clobber the last real reading.
    let (status, payload) = post_json(
        app.clone(),
        "/hooks/context-usage",
        json!({ "session_id": "run12345", "used_percentage": null }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "ok");
    assert!(payload["used_percentage"].is_null());

    let (status, payload) = get_json(app, "/sessions/run12345").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["tokens_used"], json!(83_000));
}

#[tokio::test]
async fn context_usage_hook_takes_a_1m_model_over_the_reported_window() {
    // Claude Code reports `context_window_size` 200000 for Opus 1M agents
    // (seen live on 1 October 2026: 345,884 tokens at 35%).
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));
    for (model_id, reported, expected) in [
        (Some("claude-opus-5-5[1m]"), Some(200_000), 1_000_000),
        (Some("claude-sonnet-5-5"), Some(200_000), 200_000),
        (None, Some(400_000), 400_000),
        (None, None, 200_000),
    ] {
        let (status, _) = post_json(
            app.clone(),
            "/hooks/context-usage",
            json!({"session_id": "run12345", "used_percentage": 35.0,
                   "total_input_tokens": 70_000, "context_window_tokens": reported,
                   "model_id": model_id}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let state: Value =
            serde_json::from_str(&std::fs::read_to_string(&state_file).unwrap()).unwrap();
        let session = state["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|session| session["id"] == "run12345")
            .unwrap();
        assert_eq!(
            session["context_window_tokens"],
            json!(expected),
            "{model_id:?}"
        );
    }
}

#[tokio::test]
async fn context_usage_hook_records_claude_rate_limits_in_the_configured_usage_database() {
    let state_file = write_session_fixture();
    let usage_db_path = unique_temp_path().with_extension("usage.db");
    let now = time::OffsetDateTime::now_utc();
    let identity_store = UsageIdentityStore::new(&usage_db_path).unwrap();
    identity_store
        .record_observation(
            Provider::Claude,
            Some(&AccountIdentity {
                provider: Provider::Claude,
                external_id: "claude-test-account".to_owned(),
                label: None,
                plan_tier: None,
                extra_usage_enabled: Some(true),
            }),
            now - time::Duration::minutes(1),
            None,
            None,
        )
        .unwrap();
    let mut config = config_with_state_file(&state_file);
    config.usage.enabled = true;
    config.usage.db_path = usage_db_path.display().to_string();
    let app = router(AppState::new(config));

    let (status, payload) = post_json(
        app,
        "/hooks/context-usage",
        json!({
            "session_id": "run12345",
            "used_percentage": 42.0,
            "total_input_tokens": 84_000,
            "rate_limits": {
                "five_hour": {
                    "used_percentage": 12.0,
                    "resets_at": (now + time::Duration::hours(5)).format(&time::format_description::well_known::Rfc3339).unwrap()
                },
                "seven_day": {
                    "used_percentage": 34.0,
                    "resets_at": (now + time::Duration::days(7)).format(&time::format_description::well_known::Rfc3339).unwrap()
                }
            },
            "sm_hook_emitted_at": now.format(&time::format_description::well_known::Rfc3339).unwrap()
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "ok");

    let connection = Connection::open(usage_db_path).unwrap();
    let rows = connection
        .prepare(
            "SELECT account_key, window_kind, percent, source FROM burn_samples ORDER BY window_kind",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, f64>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![
            (
                "claude:claude-test-account".to_owned(),
                "session_5h".to_owned(),
                12.0,
                "statusline".to_owned(),
            ),
            (
                "claude:claude-test-account".to_owned(),
                "weekly_all".to_owned(),
                34.0,
                "statusline".to_owned(),
            ),
        ]
    );
    let state: Value = serde_json::from_str(&fs::read_to_string(state_file).unwrap()).unwrap();
    assert_eq!(
        state["sessions"][0]["account_key"],
        "claude:claude-test-account"
    );
}

#[tokio::test]
async fn context_usage_hook_normalizes_numeric_rate_limit_timestamps_and_isolates_malformed_windows(
) {
    let state_file = write_session_fixture();
    let usage_db_path = unique_temp_path().with_extension("usage.db");
    let now = time::OffsetDateTime::now_utc();
    let identity_store = UsageIdentityStore::new(&usage_db_path).unwrap();
    identity_store
        .record_observation(
            Provider::Claude,
            Some(&AccountIdentity {
                provider: Provider::Claude,
                external_id: "claude-numeric-account".to_owned(),
                label: None,
                plan_tier: None,
                extra_usage_enabled: Some(true),
            }),
            now - time::Duration::minutes(1),
            None,
            None,
        )
        .unwrap();
    let mut config = config_with_state_file(&state_file);
    config.usage.enabled = true;
    config.usage.db_path = usage_db_path.display().to_string();
    let app = router(AppState::new(config));
    let numeric_reset = now + time::Duration::hours(5);

    let (status, payload) = post_json(
        app,
        "/hooks/context-usage",
        json!({
            "session_id": "run12345",
            "rate_limits": {
                "five_hour": {
                    "used_percentage": 12.0,
                    "resets_at": numeric_reset.unix_timestamp()
                },
                "seven_day": {
                    "used_percentage": 34.0,
                    "resets_at": "not-a-timestamp"
                }
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "ok");
    assert_eq!(
        payload["warnings"],
        json!(["seven_day.resets_at is not a valid RFC3339 string or Unix epoch second"])
    );

    let connection = Connection::open(usage_db_path).unwrap();
    let rows = connection
        .prepare("SELECT window_kind, percent, resets_at FROM burn_samples ORDER BY window_kind")
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, f64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, "session_5h");
    assert_eq!(rows[0].1, 12.0);
    assert_eq!(
        time::OffsetDateTime::parse(&rows[0].2, &time::format_description::well_known::Rfc3339)
            .unwrap(),
        time::OffsetDateTime::from_unix_timestamp(numeric_reset.unix_timestamp()).unwrap()
    );
}

#[tokio::test]
async fn usage_routes_preserve_exact_account_burn_and_optionally_include_children() {
    let state_file = unique_temp_path();
    fs::write(
        &state_file,
        json!({
            "sessions": [
                {
                    "id": "parent01",
                    "name": "claude-parent01",
                    "friendly_name": "parent",
                    "working_dir": "/repo",
                    "tmux_session": "claude-parent01",
                    "provider": "claude",
                    "account_key": "claude:usage-account",
                    "usage_cap_fraction": 0.5,
                    "status": "running",
                    "created_at": "2026-08-10T00:00:00Z",
                    "last_activity": "2026-08-10T00:00:00Z"
                },
                {
                    "id": "child001",
                    "name": "claude-child001",
                    "friendly_name": "child",
                    "working_dir": "/repo",
                    "tmux_session": "claude-child001",
                    "provider": "claude",
                    "parent_session_id": "parent01",
                    "account_key": "claude:usage-account",
                    "status": "running",
                    "created_at": "2026-08-10T00:00:00Z",
                    "last_activity": "2026-08-10T00:00:00Z"
                },
                {
                    "id": "idle0001",
                    "name": "claude-idle0001",
                    "friendly_name": "idle",
                    "working_dir": "/repo",
                    "tmux_session": "claude-idle0001",
                    "provider": "claude",
                    "account_key": "claude:usage-account",
                    "status": "running",
                    "created_at": "2026-08-10T00:00:00Z",
                    "last_activity": "2026-08-10T00:00:00Z"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let usage_db_path = unique_temp_path().with_extension("usage.db");
    let now = time::OffsetDateTime::now_utc();
    let reset = now + time::Duration::days(7);
    let account = AccountIdentity {
        provider: Provider::Claude,
        external_id: "usage-account".to_owned(),
        label: None,
        plan_tier: Some("max".to_owned()),
        extra_usage_enabled: Some(true),
    };
    UsageIdentityStore::new(&usage_db_path)
        .unwrap()
        .record_observation(
            Provider::Claude,
            Some(&account),
            now - time::Duration::minutes(1),
            None,
            None,
        )
        .unwrap();
    let codex_without_windows = AccountIdentity {
        provider: Provider::Codex,
        external_id: "usage-codex-no-windows".to_owned(),
        label: None,
        plan_tier: Some("pro".to_owned()),
        extra_usage_enabled: Some(false),
    };
    UsageIdentityStore::new(&usage_db_path)
        .unwrap()
        .record_observation(
            Provider::Codex,
            Some(&codex_without_windows),
            now - time::Duration::minutes(1),
            None,
            None,
        )
        .unwrap();
    UsageBurnStore::new(&usage_db_path)
        .unwrap()
        .record_for_account(
            &account.account_key(),
            &[BurnWindowSample {
                window_kind: "weekly_all".to_owned(),
                window_scope: None,
                duration_minutes: 10_080,
                percent: 40.0,
                resets_at: reset,
                severity: None,
                is_active: Some(true),
            }],
            "test",
            now,
        )
        .unwrap();
    let mut config = config_with_state_file(&state_file);
    config.usage.enabled = true;
    config.usage.db_path = usage_db_path.display().to_string();
    config.usage.accounts = vec![UsageAccountConfig {
        key: account.account_key(),
        label: "primary".to_owned(),
    }];
    let app = router(AppState::new(config));

    let connection = Connection::open(&usage_db_path).unwrap();
    let observed_at = now
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let window_start: String = connection
        .query_row(
            "SELECT window_start FROM burn_samples WHERE account_key = ?1 AND window_kind = 'weekly_all'",
            [account.account_key()],
            |row| row.get(0),
        )
        .unwrap();
    for (seat_id, friendly_name) in [("parent01", "parent"), ("child001", "child")] {
        connection
            .execute(
                r#"
                INSERT INTO seat_meta (
                  seat_id, observed_at, friendly_name, provider, model,
                  project_key, working_dir, parent_seat_id, root_seat_id
                ) VALUES (?1, ?2, ?3, 'claude', 'claude-sonnet-5',
                          '/repo/.git', '/repo', ?4, 'parent01')
                "#,
                rusqlite::params![
                    seat_id,
                    observed_at,
                    friendly_name,
                    (seat_id == "child001").then_some("parent01")
                ],
            )
            .unwrap();
        connection
            .execute(
                r#"
                INSERT INTO message_ledger (
                  message_id, request_id, is_sidechain, has_speed, total_tokens, seat_id,
                  account_key, project_key, source_ref, source_seq, bucket_ts, model, effort,
                  input_tokens, output_tokens, reasoning_tokens, cache_write_5m, cache_write_1h,
                  cache_read_tokens, credit_metered, recorded_at
                ) VALUES (?1, NULL, 0, 0, 100, ?2, ?3, '/repo/.git', ?2, NULL, ?4,
                          'claude-sonnet-5', NULL, 100, 0, 0, 0, 0, 0, 0, ?4)
                "#,
                rusqlite::params![
                    format!("usage-{seat_id}"),
                    seat_id,
                    account.account_key(),
                    observed_at
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO message_window (msg_id, window_kind, window_start) VALUES (?1, 'weekly_all', ?2)",
                rusqlite::params![connection.last_insert_rowid(), window_start],
            )
            .unwrap();
    }
    let (status, own) = get_json(app.clone(), "/sessions/parent01/usage?since_reset=true").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(own["accounts"][0]["windows"][0]["account_percent"], 40.0);
    assert_eq!(own["accounts"][0]["windows"][0]["total_percent"], 20.0);
    assert_eq!(own["accounts"][0]["label"], "primary");
    assert_eq!(own["accounts"][0]["active"], true);
    assert_eq!(own["target"]["usage_cap_fraction"], 0.5);
    assert_eq!(own["target"]["descendant_count"], 0);
    assert_eq!(own["target"]["available_descendant_count"], 1);
    assert_eq!(
        own["accounts"][0]["windows"][0]["seats"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        own["accounts"][0]["windows"][0]["seats"][0]["seat_id"],
        "parent01"
    );
    assert_eq!(
        own["accounts"][0]["windows"][0]["seats"][0]["total_tokens"],
        100
    );
    assert_eq!(
        own["accounts"][0]["windows"][0]["cap_consumed_percent"],
        40.0
    );

    let (status, subtree) = get_json(
        app.clone(),
        "/sessions/parent01/usage?include_children=true&since_reset=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(subtree["target"]["descendant_count"], 1);
    assert_eq!(subtree["target"]["available_descendant_count"], 1);
    assert_eq!(
        subtree["accounts"][0]["windows"][0]["seats"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        subtree["accounts"][0]["windows"][0]["account_percent"],
        40.0
    );
    assert_eq!(subtree["accounts"][0]["windows"][0]["total_percent"], 40.0);
    assert_eq!(
        subtree["accounts"][0]["windows"][0]["cap_consumed_percent"],
        80.0
    );

    let (status, accounts) = get_json(app.clone(), "/usage/accounts?since_reset=true").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(accounts["decision"]["status"], "non_actionable");
    assert_eq!(accounts["accounts"].as_array().unwrap().len(), 2);
    assert_eq!(
        accounts["accounts"][0]["windows"][0]["account_percent"], 40.0,
        "account view must pass through the exact first-party burn sample"
    );
    assert_eq!(
        accounts["accounts"][1]["account_key"],
        codex_without_windows.account_key()
    );
    assert_eq!(accounts["accounts"][1]["active"], true);
    assert!(accounts["accounts"][1]["windows"]
        .as_array()
        .unwrap()
        .is_empty());
    let (status, idle) = get_json(app.clone(), "/sessions/idle0001/usage?since_reset=true").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(idle["accounts"][0]["account_key"], account.account_key());
    assert_eq!(idle["accounts"][0]["windows"][0]["self_percent"], 0.0);
    assert_eq!(idle["accounts"][0]["windows"][0]["account_percent"], 40.0);

    let previous_account_key = "claude:previous-account";
    UsageIdentityStore::new(&usage_db_path)
        .unwrap()
        .ensure_account(
            &AccountIdentity {
                provider: Provider::Claude,
                external_id: "previous-account".to_owned(),
                label: None,
                plan_tier: Some("max".to_owned()),
                extra_usage_enabled: Some(true),
            },
            now,
        )
        .unwrap();
    UsageBurnStore::new(&usage_db_path)
        .unwrap()
        .record_for_account(
            previous_account_key,
            &[BurnWindowSample {
                window_kind: "weekly_all".to_owned(),
                window_scope: None,
                duration_minutes: 10_080,
                percent: 80.0,
                resets_at: reset,
                severity: None,
                is_active: Some(true),
            }],
            "test",
            now,
        )
        .unwrap();
    let previous_window_start: String = connection
        .query_row(
            "SELECT window_start FROM burn_samples WHERE account_key = ?1 AND window_kind = 'weekly_all'",
            [previous_account_key],
            |row| row.get(0),
        )
        .unwrap();
    connection
        .execute(
            r#"
            INSERT INTO message_ledger (
              message_id, request_id, is_sidechain, has_speed, total_tokens, seat_id,
              account_key, project_key, source_ref, source_seq, bucket_ts, model, effort,
              input_tokens, output_tokens, reasoning_tokens, cache_write_5m, cache_write_1h,
              cache_read_tokens, credit_metered, recorded_at
            ) VALUES ('previous-child', NULL, 0, 0, 100, 'child001', ?1, '/repo/.git',
                      'child001', NULL, ?2, 'claude-sonnet-5', NULL,
                      100, 0, 0, 0, 0, 0, 0, ?2)
            "#,
            rusqlite::params![previous_account_key, observed_at],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO message_window (msg_id, window_kind, window_start) VALUES (?1, 'weekly_all', ?2)",
            rusqlite::params![connection.last_insert_rowid(), previous_window_start],
        )
        .unwrap();

    let (status, children) = get_json(app, "/sessions/parent01/children?usage=true").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(children["children"][0]["weekly_usage_percent"], 20.0);
}

#[tokio::test]
async fn compaction_complete_returns_the_handoff_path_for_reinjection() {
    // post_compact_recovery.sh reads the path off this response rather than from
    // /sessions/{id}: that route sits behind Google auth, which a hook on a
    // remote node cannot satisfy — it carries only a node hook secret, and only
    // /hooks/* accepts one.
    let state_file = write_session_fixture();
    let mut state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let handoff = unique_temp_path();
    fs::write(&handoff, "handoff contents").unwrap();
    state["sessions"][0]["last_handoff_path"] = json!(handoff.display().to_string());
    fs::write(&state_file, state.to_string()).unwrap();

    let app = router(AppState::new(config_with_state_file(&state_file)));
    let (status, payload) = post_json(
        app.clone(),
        "/hooks/context-usage",
        json!({ "session_id": "run12345", "event": "compaction_complete" }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "compaction_complete_logged");
    assert_eq!(
        payload["last_handoff_path"],
        json!(handoff.display().to_string())
    );

    // A session that never ran a handoff reports null rather than omitting it.
    let (status, payload) = post_json(
        app,
        "/hooks/context-usage",
        json!({ "session_id": "oldstate", "event": "compaction_complete" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(payload["last_handoff_path"].is_null());
}

#[tokio::test]
async fn context_usage_hook_rejects_a_sample_emitted_before_the_current_cycle() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    // A status-line render that raced the reset: emitted before it, delivered
    // after it by its own detached curl.
    let (status, _) = post_json(
        app.clone(),
        "/hooks/context-usage",
        json!({
            "session_id": "run12345",
            "event": "context_reset",
            "sm_hook_emitted_at": "2026-01-01T00:00:00.000000Z"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, payload) = post_json(
        app.clone(),
        "/hooks/context-usage",
        json!({
            "session_id": "run12345",
            "used_percentage": 90.0,
            "total_input_tokens": 180_000,
            "sm_hook_emitted_at": "2020-01-01T00:00:00.000000Z"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "stale_sample");

    let (status, payload) = get_json(app, "/sessions/run12345").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["tokens_used"], json!(42));
}

#[tokio::test]
async fn context_usage_hook_drops_undecodable_bodies_without_erroring() {
    // route_auth_matrix.md:144 — decodes JSON or returns 204. A hook that gets a
    // client error back is a hook failure surfaced in a live pane.
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    for body in ["", "{\"session_id\":", "not json at all"] {
        let mut request = Request::builder()
            .method("POST")
            .uri("/hooks/context-usage")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 49152))));

        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            status,
            StatusCode::NO_CONTENT,
            "body: {body:?} -> {}",
            String::from_utf8_lossy(&bytes)
        );
        assert!(bytes.is_empty());
    }
}

#[tokio::test]
async fn context_usage_hook_reports_unregistered_and_unknown_sessions() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = post_json(
        app.clone(),
        "/hooks/context-usage",
        json!({ "session_id": "oldstate", "used_percentage": 90.0 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "not_registered");

    let (status, payload) = post_json(
        app,
        "/hooks/context-usage",
        json!({ "session_id": "nosuchid", "used_percentage": 90.0 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "unknown_session");
}

#[tokio::test]
async fn claude_user_prompt_submit_hook_marks_session_working_at_turn_start() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = post_json(
        app.clone(),
        "/hooks/claude",
        json!({
            "hook_event_name": "Stop",
            "session_manager_id": "run12345"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload, json!({ "status": "ok" }));

    let (status, payload) = get_json(app.clone(), "/sessions/run12345").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["activity_state"], "idle");

    let (status, payload) = post_json(
        app.clone(),
        "/hooks/claude",
        json!({
            "hook_event_name": "UserPromptSubmit",
            "session_manager_id": "run12345",
            "prompt": "please review the diff"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload, json!({ "status": "ok" }));

    let (status, payload) = get_json(app, "/sessions/run12345").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "running");
    assert_eq!(payload["activity_state"], "working");

    let raw_state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let session = raw_state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "run12345")
        .unwrap();
    assert_eq!(session["status"], "running");
    assert!(session["activity_hook_at"].is_string());
    assert!(session["activity_turn_start_hook_at"].is_string());
}

#[tokio::test]
async fn claude_stop_hook_delivered_after_the_next_turn_does_not_reset_it_to_idle() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, _) = post_json(
        app.clone(),
        "/hooks/claude",
        json!({
            "hook_event_name": "UserPromptSubmit",
            "session_manager_id": "run12345",
            "sm_hook_emitted_at": "2026-06-01T00:00:11.000000Z"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // The previous turn's Stop finally arrives, emitted a second earlier.
    let (status, _) = post_json(
        app.clone(),
        "/hooks/claude",
        json!({
            "hook_event_name": "Stop",
            "session_manager_id": "run12345",
            "sm_hook_emitted_at": "2026-06-01T00:00:10.000000Z"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, payload) = get_json(app, "/sessions/run12345").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "running");
    assert_eq!(payload["activity_state"], "working");
}

#[tokio::test]
async fn claude_stop_hook_alone_leaves_the_pane_fallback_in_charge() {
    // A session outside a repo that installs UserPromptSubmit only ever sees
    // Stop. Its stored idle must not be treated as conclusive, or every later
    // turn would read idle until the first PreToolUse.
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, _) = post_json(
        app.clone(),
        "/hooks/claude",
        json!({
            "hook_event_name": "Stop",
            "session_manager_id": "run12345"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let raw_state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let session = raw_state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "run12345")
        .unwrap();
    assert_eq!(session["status"], "idle");
    assert!(session["activity_turn_start_hook_at"].is_null());
}

#[tokio::test]
async fn claude_stop_hook_marks_session_idle_for_watch_clients() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = post_json(
        app.clone(),
        "/hooks/claude",
        json!({
            "hook_event_name": "Stop",
            "session_manager_id": "run12345",
            "sm_last_message": "done with the turn",
            "sm_native_title": "Review docs",
            "sm_transcript_mtime_ns": 424242_i64
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload, json!({ "status": "ok" }));

    let (status, payload) = get_json(app, "/sessions/run12345").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "idle");
    assert_eq!(payload["activity_state"], "idle");

    let raw_state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let session = raw_state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "run12345")
        .unwrap();
    assert_eq!(session["last_action_summary"], "done with the turn");
    assert_eq!(session["native_title"], "Review docs");
    assert_eq!(session["native_title_source_mtime_ns"], 424242_i64);
    assert_eq!(session["native_title_updated_at_ns"], 424242_i64);
}

#[tokio::test]
async fn claude_stop_hook_reads_local_transcript_metadata_when_not_inlined() {
    let state_file = write_session_fixture();
    let transcript_path = unique_temp_path().with_extension("jsonl");
    fs::write(
        &transcript_path,
        [
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"old output"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"latest output"}]}}"#,
            r#"{"type":"custom-title","customTitle":"Transcript Native Title"}"#,
        ]
        .join("\n"),
    )
    .unwrap();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = post_json_with_headers_and_peer(
        app.clone(),
        "/hooks/claude",
        json!({
            "hook_event_name": "Stop",
            "session_manager_id": "run12345",
            "transcript_path": transcript_path.display().to_string()
        }),
        &[("host", "localhost:8420")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload, json!({ "status": "ok" }));

    let (status, payload) = get_json(app, "/sessions/run12345").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "idle");
    assert_eq!(payload["activity_state"], "idle");

    let raw_state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let session = raw_state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "run12345")
        .unwrap();
    assert_eq!(session["last_action_summary"], "latest output");
    assert_eq!(session["native_title"], "Transcript Native Title");
    assert_eq!(
        session["transcript_path"],
        transcript_path.display().to_string()
    );
    assert_eq!(
        session["provider_resume_id"],
        transcript_path.file_stem().unwrap().to_str().unwrap()
    );
    assert_eq!(
        session["native_title_updated_at_ns"],
        session["native_title_source_mtime_ns"]
    );
    assert!(session["native_title_updated_at_ns"].as_i64().unwrap() > 0);
}

#[tokio::test]
async fn claude_stop_hooks_append_distinct_provider_sessions_without_losing_the_first() {
    let state_file = write_session_fixture();
    let usage_db_path = state_file.with_extension("usage.db");
    let transcript_dir = unique_temp_path();
    fs::create_dir_all(&transcript_dir).unwrap();
    let first_transcript = transcript_dir.join("provider-session-first.jsonl");
    let second_transcript = transcript_dir.join("provider-session-second.jsonl");
    let legacy_transcript = transcript_dir.join("provider-session-before-deployment.jsonl");
    let mut state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let session = state["sessions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|session| session["id"] == "run12345")
        .unwrap();
    session["provider_resume_id"] = json!("provider-session-before-deployment");
    session["transcript_path"] = json!(legacy_transcript.display().to_string());
    fs::write(&state_file, serde_json::to_string_pretty(&state).unwrap()).unwrap();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    for transcript_path in [&first_transcript, &second_transcript] {
        let (status, payload) = post_json(
            app.clone(),
            "/hooks/claude",
            json!({
                "hook_event_name": "Stop",
                "session_manager_id": "run12345",
                "sm_last_message": "turn complete",
                "sm_native_title": "Session chain fixture",
                "sm_transcript_mtime_ns": 424242_i64,
                "transcript_path": transcript_path.display().to_string()
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload, json!({ "status": "ok" }));
    }

    let connection = Connection::open(&usage_db_path).unwrap();
    let mut statement = connection
        .prepare(
            "SELECT provider_session_id, artifact_path FROM seat_sessions WHERE seat_id = 'run12345' ORDER BY provider_session_id",
        )
        .unwrap();
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![
            (
                "provider-session-before-deployment".to_owned(),
                legacy_transcript.display().to_string(),
            ),
            (
                "provider-session-first".to_owned(),
                first_transcript.display().to_string(),
            ),
            (
                "provider-session-second".to_owned(),
                second_transcript.display().to_string(),
            ),
        ]
    );

    let raw_state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let session = raw_state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "run12345")
        .unwrap();
    assert_eq!(
        session["transcript_path"],
        second_transcript.display().to_string()
    );
    assert_eq!(session["provider_resume_id"], "provider-session-second");
}

#[tokio::test]
async fn custom_usage_database_contains_identity_and_session_chain_tables() {
    let state_file = write_session_fixture();
    let default_sibling = state_file.with_extension("usage.db");
    let usage_db_path = unique_temp_path().with_extension("custom-usage.db");
    UsageIdentityStore::new(&usage_db_path).unwrap();
    let mut config = config_with_state_file(&state_file);
    config.usage.enabled = true;
    config.usage.db_path = usage_db_path.display().to_string();
    let app = router(AppState::new(config));

    let (status, payload) = post_json(
        app,
        "/hooks/claude",
        json!({
            "hook_event_name": "Stop",
            "session_manager_id": "run12345",
            "transcript_path": "/tmp/custom-usage-thread.jsonl"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload, json!({ "status": "ok" }));

    let connection = Connection::open(usage_db_path).unwrap();
    let tables = connection
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name IN ('accounts', 'account_timeline', 'seat_sessions') ORDER BY name",
        )
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        tables,
        vec!["account_timeline", "accounts", "seat_sessions"]
    );
    let count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM seat_sessions WHERE seat_id = 'run12345' AND provider_session_id = 'custom-usage-thread'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    assert!(!default_sibling.exists());
}

#[tokio::test]
async fn claude_stop_hook_survives_a_usage_database_write_failure() {
    let state_file = write_session_fixture();
    let usage_db_path = state_file.with_extension("usage.db");
    let mut config = config_with_state_file(&state_file);
    config.usage.enabled = true;
    config.usage.db_path = usage_db_path.display().to_string();
    let app = router(AppState::new(config));

    // Terminal stores require this database at startup. Fail ledger writes only
    // after initialization, without replacing a file held by pooled connections.
    let connection = Connection::open(&usage_db_path).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_seat_session_insert BEFORE INSERT ON seat_sessions
             BEGIN SELECT RAISE(ABORT, 'injected usage ledger write failure'); END;",
        )
        .unwrap();

    let (status, payload) = post_json(
        app,
        "/hooks/claude",
        json!({
            "hook_event_name": "Stop",
            "session_manager_id": "run12345",
            "sm_last_message": "turn complete despite ledger failure",
            "transcript_path": "/tmp/provider-session-after-failure.jsonl"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload, json!({ "status": "ok" }));

    let raw_state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let session = raw_state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "run12345")
        .unwrap();
    assert_eq!(session["status"], "idle");
    assert_eq!(
        session["last_action_summary"],
        "turn complete despite ledger failure"
    );
    assert_eq!(
        session["transcript_path"],
        "/tmp/provider-session-after-failure.jsonl"
    );
    assert_eq!(
        session["provider_resume_id"],
        "provider-session-after-failure"
    );
    let recorded_sessions: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM seat_sessions WHERE seat_id = 'run12345' AND provider_session_id = 'provider-session-after-failure'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(recorded_sessions, 0);
}

#[tokio::test]
async fn claude_stop_hook_retries_local_transcript_metadata_read() {
    let state_file = write_session_fixture();
    let transcript_path = unique_temp_path().with_extension("jsonl");
    let delayed_path = transcript_path.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(100));
        fs::write(
            delayed_path,
            [
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"delayed output"}]}}"#,
                r#"{"type":"agent-name","agentName":"Delayed Native Title"}"#,
            ]
            .join("\n"),
        )
        .unwrap();
    });
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = post_json_with_headers_and_peer(
        app.clone(),
        "/hooks/claude",
        json!({
            "hook_event_name": "Stop",
            "session_manager_id": "run12345",
            "transcript_path": transcript_path.display().to_string()
        }),
        &[("host", "localhost:8420")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload, json!({ "status": "ok" }));

    let raw_state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let session = raw_state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "run12345")
        .unwrap();
    assert_eq!(session["last_action_summary"], "delayed output");
    assert_eq!(session["native_title"], "Delayed Native Title");
    assert_eq!(
        session["provider_resume_id"],
        transcript_path.file_stem().unwrap().to_str().unwrap()
    );
}

#[tokio::test]
async fn tool_use_hook_marks_session_working_and_records_tool_name() {
    let state_file = write_session_fixture();
    let tool_db = unique_temp_path().with_extension("tool_usage.db");
    let mut config = config_with_state_file(&state_file);
    config.tool_logging = ToolLoggingConfig {
        db_path: tool_db.display().to_string(),
    };
    let app = router(AppState::new(config));

    let (status, payload) = post_json(
        app.clone(),
        "/hooks/tool-use",
        json!({
            "hook_event_name": "PreToolUse",
            "session_manager_id": "oldstate",
            "session_id": "claude-native-session",
            "tool_use_id": "toolu_123",
            "tool_name": "Bash",
            "cwd": "/repo",
            "tool_input": {
                "command": "git branch -D stale"
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload, json!({ "status": "logged" }));

    let (status, payload) = get_json(app, "/sessions/oldstate").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "running");
    assert_eq!(payload["activity_state"], "working");
    assert_eq!(payload["last_tool_name"], "Bash");
    assert!(payload["last_tool_call"].is_string());

    let conn = Connection::open(&tool_db).unwrap();
    let row = conn
        .query_row(
            "SELECT session_id, claude_session_id, hook_type, tool_name, tool_use_id, cwd, project_name, tool_input, bash_command, is_destructive, destructive_type FROM tool_usage",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, bool>(9)?,
                    row.get::<_, String>(10)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        row,
        (
            "oldstate".to_owned(),
            "claude-native-session".to_owned(),
            "PreToolUse".to_owned(),
            "Bash".to_owned(),
            "toolu_123".to_owned(),
            "/repo".to_owned(),
            "repo".to_owned(),
            json!({ "command": "git branch -D stale" }).to_string(),
            "git branch -D stale".to_owned(),
            true,
            "git_branch_delete".to_owned(),
        )
    );
}

#[tokio::test]
async fn tool_use_hook_marks_session_working_before_audit_db_failure() {
    let state_file = write_session_fixture();
    let not_a_dir = unique_temp_path().with_extension("not-a-dir");
    fs::write(&not_a_dir, "not a directory").unwrap();
    let mut config = config_with_state_file(&state_file);
    config.tool_logging = ToolLoggingConfig {
        db_path: not_a_dir.join("tool_usage.db").display().to_string(),
    };
    let app = router(AppState::new(config));

    let (status, _payload) = post_json(
        app.clone(),
        "/hooks/tool-use",
        json!({
            "hook_event_name": "PreToolUse",
            "session_manager_id": "oldstate",
            "tool_name": "Bash",
            "tool_input": {
                "command": "echo fixture"
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);

    let (status, payload) = get_json(app, "/sessions/oldstate").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "running");
    assert_eq!(payload["activity_state"], "working");
    assert_eq!(payload["last_tool_name"], "Bash");
}

#[tokio::test]
async fn claude_stop_hook_does_not_refresh_title_update_time_for_unchanged_title() {
    let state_file = write_session_fixture();
    let mut raw_state: Value =
        serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let session = raw_state["sessions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|session| session["id"] == "run12345")
        .unwrap();
    session["native_title"] = json!("Same Native Title");
    session["native_title_updated_at_ns"] = json!(2000_i64);
    session["friendly_name"] = json!("Explicit Name");
    session["friendly_name_is_explicit"] = json!(true);
    session["friendly_name_updated_at_ns"] = json!(3000_i64);
    fs::write(&state_file, serde_json::to_vec_pretty(&raw_state).unwrap()).unwrap();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = post_json(
        app.clone(),
        "/hooks/claude",
        json!({
            "hook_event_name": "Stop",
            "session_manager_id": "run12345",
            "sm_native_title": "Same Native Title",
            "sm_transcript_mtime_ns": 5000_i64
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload, json!({ "status": "ok" }));

    let raw_state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let session = raw_state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "run12345")
        .unwrap();
    assert_eq!(session["native_title_source_mtime_ns"], 5000_i64);
    assert_eq!(session["native_title_updated_at_ns"], 2000_i64);

    let (status, payload) = get_json(app, "/sessions/run12345").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["friendly_name"], "Explicit Name");
}

#[tokio::test]
async fn remote_hook_secret_is_required_for_remote_node_sessions() {
    let state_file = write_session_fixture();
    let mut raw_state: Value =
        serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let session = raw_state["sessions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|session| session["id"] == "run12345")
        .unwrap();
    session["node"] = json!("macbook");
    fs::write(&state_file, serde_json::to_vec_pretty(&raw_state).unwrap()).unwrap();

    let mut config = config_with_state_file(&state_file);
    config.nodes.registry.insert(
        "macbook".to_owned(),
        NodeConfig {
            id: "macbook".to_owned(),
            hook_secret: Some("secret-hook".to_owned()),
            ..NodeConfig::default()
        },
    );
    let app = router(AppState::new(config));

    let remote_peer = Some(SocketAddr::from(([203, 0, 113, 8], 49152)));
    let (status, payload) = post_json_with_headers_and_peer(
        app.clone(),
        "/hooks/claude",
        json!({
            "hook_event_name": "Stop",
            "session_manager_id": "run12345"
        }),
        &[],
        remote_peer,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(payload, json!({ "detail": "Invalid hook secret" }));

    let (status, payload) = post_json_with_headers_and_peer(
        app,
        "/hooks/claude",
        json!({
            "hook_event_name": "Stop",
            "session_manager_id": "run12345"
        }),
        &[("x-sm-hook-secret", "secret-hook")],
        remote_peer,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload, json!({ "status": "ok" }));
}

#[tokio::test]
async fn primary_hooks_require_auth_from_public_remote_requests() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file_and_auth(&state_file)));
    let remote_peer = Some(SocketAddr::from(([203, 0, 113, 9], 49152)));

    let (status, payload) = post_json_with_headers_and_peer(
        app.clone(),
        "/hooks/claude",
        json!({
            "hook_event_name": "Stop",
            "session_manager_id": "run12345"
        }),
        &[("host", "sm.example.com")],
        remote_peer,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        payload,
        json!({
            "detail": "Authentication required",
            "login_url": "/auth/google/login?next=%2Fhooks%2Fclaude"
        })
    );

    let (status, payload) = post_json_with_headers_and_peer(
        app,
        "/hooks/tool-use",
        json!({
            "hook_event_name": "PreToolUse",
            "session_manager_id": "run12345",
            "tool_name": "Bash"
        }),
        &[("host", "sm.example.com")],
        remote_peer,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        payload,
        json!({
            "detail": "Authentication required",
            "login_url": "/auth/google/login?next=%2Fhooks%2Ftool-use"
        })
    );
}

#[tokio::test]
async fn sessions_can_include_stopped_sessions() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = get_json(app, "/sessions?include_stopped=true").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["sessions"].as_array().unwrap().len(), 3);
    assert_eq!(payload["sessions"][2]["id"], "stop1234");
    assert_eq!(payload["sessions"][2]["activity_state"], "stopped");
}

#[tokio::test]
async fn client_sessions_adds_attach_descriptor_without_termux_when_mobile_disabled() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = get_json(app, "/client/sessions").await;

    assert_eq!(status, StatusCode::OK);
    let first = &payload["sessions"][0];
    assert_eq!(first["id"], "run12345");
    assert_eq!(first["attach_descriptor"]["attach_supported"], true);
    assert_eq!(
        first["attach_descriptor"]["tmux_session"],
        "claude-run12345"
    );
    assert_eq!(first["attach_descriptor"]["message"], Value::Null);
    assert_eq!(first["termux_attach"], Value::Null);
    assert_eq!(first["mobile_terminal"]["supported"], false);
    assert_eq!(
        first["mobile_terminal"]["reason"],
        "mobile terminal attach is disabled"
    );
    assert_eq!(first["primary_action"]["type"], "details");
    assert!(payload["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .all(|session| session["id"] != "stop1234"));
}

#[tokio::test]
async fn client_sessions_advertises_mobile_terminal_for_authorized_local_user() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file_and_mobile_terminal(
        &state_file,
    )));

    let (status, payload) = get_json_with_host_and_peer(
        app,
        "/client/sessions",
        "localhost:8421",
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let first = &payload["sessions"][0];
    assert_eq!(first["id"], "run12345");
    assert_eq!(first["termux_attach"], Value::Null);
    assert_eq!(
        first["mobile_terminal"],
        json!({
            "supported": true,
            "transport": "sm-https-tmux",
            "ticket_endpoint": "/client/sessions/run12345/attach-ticket",
            "ws_url": "wss://sm.example.com/client/terminal",
            "tmux_session": "claude-run12345",
            "tmux_socket_name": null,
            "runtime_mode": "detached_runtime",
            "requires_device_key": true
        })
    );
    assert_eq!(
        first["primary_action"],
        json!({
            "type": "mobile_terminal",
            "label": "Attach"
        })
    );
}

#[tokio::test]
async fn session_detail_returns_one_projected_session() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = get_json(app, "/sessions/run12345").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], "run12345");
    assert_eq!(payload["friendly_name"], "Runner Native");
    assert_eq!(payload["activity_state"], "idle");
    assert_eq!(payload["provider"], "claude");
}

#[tokio::test]
async fn session_detail_resolves_exact_friendly_name() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = get_json(app, "/sessions/Runner").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], "run12345");
    assert_eq!(payload["friendly_name"], "Runner Native");
}

#[tokio::test]
async fn session_detail_returns_404_for_unknown_session() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = get_json(app, "/sessions/missing-session").await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload, json!({ "detail": "Session not found" }));
}

#[tokio::test]
async fn client_session_detail_returns_mobile_metadata_for_one_session() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = get_json(app, "/client/sessions/run12345").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], "run12345");
    assert_eq!(payload["attach_descriptor"]["attach_supported"], true);
    assert_eq!(payload["termux_attach"], Value::Null);
    assert_eq!(payload["mobile_terminal"]["supported"], false);
    assert_eq!(
        payload["mobile_terminal"]["reason"],
        "mobile terminal attach is disabled"
    );
    assert_eq!(payload["primary_action"]["type"], "details");
}

#[tokio::test]
async fn client_session_detail_explains_mobile_terminal_auth_gap_without_actor() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file_and_mobile_terminal(
        &state_file,
    )));

    let (status, payload) = get_json(app, "/client/sessions/run12345").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], "run12345");
    assert_eq!(payload["attach_descriptor"]["attach_supported"], true);
    assert_eq!(payload["mobile_terminal"]["supported"], false);
    assert_eq!(
        payload["mobile_terminal"]["reason"],
        "authenticated mobile terminal user is required"
    );
    assert_eq!(payload["primary_action"]["type"], "details");
}

#[tokio::test]
async fn client_session_detail_preserves_attach_unsupported_primary_action_reason() {
    let state_file = write_session_fixture();
    let mut state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let stopped = state["sessions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|session| session["id"] == "stop1234")
        .unwrap();
    stopped["status"] = json!("idle");
    stopped["completion_status"] = json!("killed");
    fs::write(&state_file, state.to_string()).unwrap();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = get_json(app, "/client/sessions/stop1234").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], "stop1234");
    assert_eq!(payload["status"], "stopped");
    assert_eq!(payload["attach_descriptor"]["attach_supported"], false);
    assert_eq!(payload["attach_descriptor"]["lifecycle_state"], "stopped");
    assert_eq!(
        payload["attach_descriptor"]["message"],
        "Session is stopped"
    );
    assert_eq!(
        payload["primary_action"],
        json!({
            "type": "details",
            "label": "View details",
            "reason": "Session is stopped"
        })
    );
}

#[tokio::test]
async fn session_detail_prunes_stale_role_aliases() {
    let state_file = write_registry_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = get_json(app.clone(), "/sessions/stale-role").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload, json!({ "detail": "Session not found" }));

    let (status, payload) = get_json(app.clone(), "/client/sessions/stale-role").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload, json!({ "detail": "Session not found" }));

    let (status, payload) = get_json(app, "/sessions/reviewer").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], "child001");
}

#[tokio::test]
async fn session_output_tails_fixture_log_file() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = get_json(app, "/sessions/run12345/output?lines=2").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["session_id"], "run12345");
    assert_eq!(
        payload["output"],
        "fixture log line 2\nfixture log line 3\n"
    );
}

#[tokio::test]
async fn session_output_resolves_exact_friendly_name() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = get_json(app, "/sessions/Runner/output?lines=2").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["session_id"], "run12345");
    assert_eq!(
        payload["output"],
        "fixture log line 2\nfixture log line 3\n"
    );
}

#[tokio::test]
async fn rendered_session_output_rejects_remote_tmux_sessions() {
    let state_file = unique_temp_path();
    fs::write(
        &state_file,
        json!({
            "sessions": [
                {
                    "id": "remoteout",
                    "name": "codex-fork-remoteout",
                    "working_dir": "/repo",
                    "tmux_session": "codex-fork-remoteout",
                    "node": "macbook",
                    "provider": "codex-fork",
                    "log_file": "/tmp/remoteout.log",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00",
                    "last_activity": "2026-06-01T00:01:00"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) =
        get_json(app, "/sessions/remoteout/output?lines=10&rendered=true").await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        payload["detail"],
        "Rendered output is unavailable for remote node macbook"
    );
}

#[tokio::test]
async fn rendered_session_output_is_empty_for_tmuxless_codex_app() {
    let state_file = unique_temp_path();
    fs::write(
        &state_file,
        json!({
            "sessions": [
                {
                    "id": "appout",
                    "name": "codex-app-appout",
                    "working_dir": "/repo",
                    "tmux_session": "",
                    "node": "primary",
                    "provider": "codex-app",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00",
                    "last_activity": "2026-06-01T00:01:00"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = get_json(app, "/sessions/appout/output?lines=10&rendered=true").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["session_id"], "appout");
    assert!(payload["output"].is_null());
}

#[tokio::test]
async fn session_tool_calls_reads_activity_spans_for_all_providers() {
    for provider in ["claude", "codex", "codex-fork", "codex-app"] {
        let state_file = write_session_fixture();
        let mut sessions: Value =
            serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
        sessions["sessions"][0]["provider"] = json!(provider);
        fs::write(&state_file, sessions.to_string()).unwrap();
        let activity_db = unique_temp_path();
        create_tool_activity_fixture_db(&activity_db);
        let app = router(AppState::new(AppConfig {
            paths: PathsConfig {
                state_file: state_file.display().to_string(),
                ..PathsConfig::default()
            },
            usage: sm_server::config::UsageConfig {
                enabled: true,
                ..Default::default()
            },
            activity: sm_server::config::ActivityConfig {
                db_path: activity_db.display().to_string(),
            },
            ..AppConfig::default()
        }));
        for identifier in ["run12345", "Runner"] {
            let (status, payload) = get_json(
                app.clone(),
                &format!("/sessions/{identifier}/tool-calls?limit=2"),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{provider}");
            assert_eq!(
                payload,
                json!({"session_id":"run12345", "tool_calls":[
                    {"timestamp":"2026-06-01T00:02:00.123Z", "tool_name":"Bash", "hook_type":"ActivitySpan"},
                    {"timestamp":"2026-06-01T00:01:00Z", "tool_name":"read", "hook_type":"ActivitySpan"}
                ]}),
                "{provider}"
            );
        }
        let (status, payload) =
            get_json(app.clone(), "/sessions/run12345/tool-calls?limit=100").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["tool_calls"].as_array().unwrap().len(), 3);
        assert_eq!(payload["tool_calls"][2]["tool_name"], "edit");
        let (status, _) = get_json(app, "/sessions/run12345/tool-calls?limit=101").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
}

#[tokio::test]
async fn session_tool_calls_handles_empty_activity_database() {
    let state_file = write_session_fixture();
    let activity_db = unique_temp_path();
    let conn = Connection::open(&activity_db).unwrap();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        usage: sm_server::config::UsageConfig {
            enabled: true,
            ..Default::default()
        },
        activity: sm_server::config::ActivityConfig {
            db_path: activity_db.display().to_string(),
        },
        ..AppConfig::default()
    }));
    let (status, payload) = get_json(app, "/sessions/run12345/tool-calls").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload, json!({"session_id":"run12345", "tool_calls":[]}));
    drop(conn);
}

#[tokio::test]
async fn session_activity_actions_projects_codex_observability_rows() {
    let state_file = write_codex_app_session_fixture("codexproj");
    let observability_db = unique_temp_path();
    create_codex_activity_fixture_db(&observability_db);
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        codex_observability: CodexObservabilityConfig {
            db_path: observability_db.display().to_string(),
        },
        ..AppConfig::default()
    }));

    let (status, payload) = get_json(
        app.clone(),
        "/sessions/codexproj/activity-actions?limit=%32&limit=3",
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["actions"].as_array().unwrap().len(), 3);
    assert_eq!(
        payload["actions"][0],
        json!({
            "source_provider": "codex-app",
            "action_kind": "command",
            "summary_text": "Started: pytest -q",
            "status": "running",
            "started_at": "2026-02-21T10:00:00+00:00",
            "ended_at": null,
            "session_id": "codexproj",
            "turn_id": "turn-1",
            "item_id": "item-1"
        })
    );
    assert_eq!(
        payload["actions"][1]["summary_text"],
        "Failed pytest -q: non-zero exit"
    );
    assert_eq!(
        payload["actions"][1]["started_at"],
        "2026-02-21T10:00:00+00:00"
    );
    assert_eq!(
        payload["actions"][1]["ended_at"],
        "2026-02-21T10:00:05+00:00"
    );
    assert_eq!(payload["actions"][2]["action_kind"], "approval");
    assert_eq!(
        payload["actions"][2]["summary_text"],
        "Approval decision: accept"
    );
    assert_eq!(payload["actions"][2]["status"], "completed");

    let (status, payload) = get_json(
        app,
        "/sessions/codex-app-codexproj/activity-actions?limit=3",
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["actions"].as_array().unwrap().len(), 3);
    assert_eq!(payload["actions"][0]["session_id"], "codexproj");
}

#[tokio::test]
async fn session_activity_actions_handles_empty_and_gating_errors() {
    let state_file = write_codex_app_session_fixture("codexproj");
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = get_json(app.clone(), "/sessions/codexproj/activity-actions").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload, json!({ "actions": [] }));

    let (status, payload) = get_json(app.clone(), "/sessions/missing/activity-actions").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload["detail"], "Session not found");

    let non_codex_state = write_session_fixture();
    let non_codex_app = router(AppState::new(config_with_state_file(&non_codex_state)));
    let (status, payload) = get_json(non_codex_app, "/sessions/run12345/activity-actions").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        payload["detail"],
        "activity actions supported only for provider=codex-app"
    );

    let disabled_app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        codex_rollout: CodexRolloutConfig {
            enable_observability_projection: false,
            ..CodexRolloutConfig::default()
        },
        ..AppConfig::default()
    }));
    let (status, payload) = get_json(disabled_app, "/sessions/codexproj/activity-actions").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        payload["detail"],
        "codex activity projection disabled by rollout flag"
    );

    let (status, payload) = get_json(app, "/sessions/codexproj/activity-actions?limit=201").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(payload["detail"], "limit must be between 1 and 200");
}

#[tokio::test]
async fn session_codex_events_reads_recent_events_with_python_cursor_shape() {
    let state_file = write_codex_app_session_fixture("codexapp1");
    let events_db = unique_temp_path();
    create_codex_events_fixture_db(&events_db);
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        codex_events: CodexEventsConfig {
            db_path: events_db.display().to_string(),
        },
        ..AppConfig::default()
    }));

    let (status, payload) = get_json(app.clone(), "/sessions/codexapp1/codex-events?limit=2").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["earliest_seq"], 1);
    assert_eq!(payload["latest_seq"], 4);
    assert_eq!(payload["next_seq"], 5);
    assert_eq!(payload["history_gap"], false);
    assert_eq!(payload["gap_reason"], Value::Null);
    assert_eq!(
        payload["events"],
        json!([
            {
                "session_id": "codexapp1",
                "seq": 3,
                "timestamp": "2026-06-01T00:03:00+00:00",
                "event_type": "item_completed",
                "turn_id": "turn-a",
                "payload_preview": {"raw": "not-json"},
                "persisted": true
            },
            {
                "session_id": "codexapp1",
                "seq": 4,
                "timestamp": "2026-06-01T00:04:00+00:00",
                "event_type": "turn_completed",
                "turn_id": null,
                "payload_preview": null,
                "persisted": true
            }
        ])
    );

    let (status, payload) =
        get_json(app, "/sessions/codex-app-codexapp1/codex-events?limit=2").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["latest_seq"], 4);
    assert_eq!(payload["events"].as_array().unwrap().len(), 2);
    assert_eq!(payload["events"][0]["session_id"], "codexapp1");
}

#[tokio::test]
async fn session_codex_events_since_seq_reports_retention_gap() {
    let state_file = write_codex_app_session_fixture("codexapp1");
    let events_db = unique_temp_path();
    create_codex_events_fixture_db(&events_db);
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        codex_events: CodexEventsConfig {
            db_path: events_db.display().to_string(),
        },
        ..AppConfig::default()
    }));

    let (status, payload) =
        get_json(app, "/sessions/codexapp1/codex-events?since_seq=0&limit=2").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["history_gap"], false);
    assert_eq!(payload["gap_reason"], Value::Null);
    assert_eq!(payload["events"][0]["seq"], 1);
    assert_eq!(payload["next_seq"], 3);

    let state_file = write_codex_app_session_fixture("retainedgap");
    let events_db = unique_temp_path();
    create_codex_events_retention_gap_fixture_db(&events_db);
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        codex_events: CodexEventsConfig {
            db_path: events_db.display().to_string(),
        },
        ..AppConfig::default()
    }));
    let (status, payload) = get_json(app, "/sessions/retainedgap/codex-events?since_seq=1").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["earliest_seq"], 4);
    assert_eq!(payload["latest_seq"], 5);
    assert_eq!(payload["history_gap"], true);
    assert_eq!(payload["gap_reason"], "retention");
    assert_eq!(payload["events"][0]["seq"], 4);
}

#[tokio::test]
async fn session_codex_events_handles_missing_db_session_and_provider_errors() {
    let state_file = write_codex_app_session_fixture("codexapp1");
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        codex_events: CodexEventsConfig {
            db_path: state_file
                .with_extension("missing-codex-events.db")
                .display()
                .to_string(),
        },
        ..AppConfig::default()
    }));

    let (status, payload) = get_json(app.clone(), "/sessions/codexapp1/codex-events").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload,
        json!({
            "events": [],
            "earliest_seq": null,
            "latest_seq": null,
            "next_seq": 1,
            "history_gap": false,
            "gap_reason": null
        })
    );

    let (status, payload) = get_json(app.clone(), "/sessions/missing/codex-events").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload["detail"], "Session not found");

    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));
    let (status, payload) = get_json(app, "/sessions/run12345/codex-events").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        payload["detail"],
        "codex-events supported only for provider=codex-app"
    );

    let state_file = write_codex_app_session_fixture("codexapp1");
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        codex_rollout: CodexRolloutConfig {
            enable_durable_events: false,
            ..CodexRolloutConfig::default()
        },
        ..AppConfig::default()
    }));
    let (status, payload) = get_json(app, "/sessions/codexapp1/codex-events").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        payload["detail"],
        "codex durable events disabled by rollout flag"
    );
}

#[tokio::test]
async fn session_codex_events_rejects_invalid_query_values_before_session_lookup() {
    let state_file = write_codex_app_session_fixture("codexapp1");
    let app = router(AppState::new(config_with_state_file(&state_file)));

    for (uri, detail) in [
        (
            "/sessions/codexapp1/codex-events?limit=0",
            "limit must be between 1 and 500",
        ),
        (
            "/sessions/codexapp1/codex-events?limit=abc",
            "limit must be between 1 and 500",
        ),
        (
            "/sessions/codexapp1/codex-events?since_seq=-1",
            "since_seq must be >= 0 and less than 9223372036854775807",
        ),
        (
            "/sessions/codexapp1/codex-events?since_seq=9223372036854775807",
            "since_seq must be >= 0 and less than 9223372036854775807",
        ),
        (
            "/sessions/missing/codex-events?limit=0",
            "limit must be between 1 and 500",
        ),
    ] {
        let (status, payload) = get_json(app.clone(), uri).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "uri={uri}");
        assert_eq!(payload["detail"], detail, "uri={uri}");
    }
}

#[tokio::test]
async fn session_codex_events_decodes_query_and_uses_last_duplicate_value() {
    let state_file = write_codex_app_session_fixture("codexapp1");
    let events_db = unique_temp_path();
    create_codex_events_fixture_db(&events_db);
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        codex_events: CodexEventsConfig {
            db_path: events_db.display().to_string(),
        },
        ..AppConfig::default()
    }));

    let (status, payload) = get_json(
        app.clone(),
        "/sessions/codexapp1/codex-events?limit=%32&since_seq=%31",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["events"][0]["seq"], 2);
    assert_eq!(payload["events"].as_array().unwrap().len(), 2);

    let (status, payload) = get_json(
        app.clone(),
        "/sessions/codexapp1/codex-events?limit=0&limit=2",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["events"].as_array().unwrap().len(), 2);

    let (status, payload) = get_json(app, "/sessions/codexapp1/codex-events?limit=2&limit=0").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(payload["detail"], "limit must be between 1 and 500");
}

#[tokio::test]
async fn session_codex_pending_requests_reads_pending_and_optional_orphaned_rows() {
    let state_file = write_codex_app_session_fixture("codexpending");
    let requests_db = unique_temp_path();
    create_codex_pending_requests_fixture_db(&requests_db);
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        codex_requests: CodexRequestsConfig {
            db_path: requests_db.display().to_string(),
        },
        ..AppConfig::default()
    }));

    let (status, payload) =
        get_json(app.clone(), "/sessions/codexpending/codex-pending-requests").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload,
        json!({
            "requests": [
                {
                    "request_id": "req-pending",
                    "session_id": "codexpending",
                    "thread_id": "thread-a",
                    "turn_id": "turn-a",
                    "item_id": "item-a",
                    "request_type": "request_approval",
                    "request_method": "item/commandExecution/requestApproval",
                    "status": "pending",
                    "requested_at": "2026-06-01T00:00:00+00:00",
                    "expires_at": "2026-06-01T00:05:00+00:00",
                    "resolved_payload": null,
                    "resolved_at": null,
                    "resolution_source": null,
                    "error_code": null,
                    "error_message": null
                }
            ]
        })
    );

    let (status, payload) = get_json(
        app.clone(),
        "/sessions/codexpending/codex-pending-requests?include_orphaned=false&include_orphaned=%74",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let requests = payload["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["request_id"], "req-pending");
    assert_eq!(requests[1]["request_id"], "req-orphaned");
    assert_eq!(requests[1]["status"], "orphaned");
    assert_eq!(requests[1]["resolution_source"], "policy");
    assert_eq!(requests[1]["error_code"], "server_restarted");

    let (status, payload) = get_json(
        app,
        "/sessions/codex-app-codexpending/codex-pending-requests",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let requests = payload["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["session_id"], "codexpending");
}

#[tokio::test]
async fn session_codex_pending_requests_handles_empty_and_gating_errors() {
    let state_file = write_codex_app_session_fixture("codexpending");
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) =
        get_json(app.clone(), "/sessions/codexpending/codex-pending-requests").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload, json!({ "requests": [] }));

    let (status, payload) = get_json(app.clone(), "/sessions/missing/codex-pending-requests").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload["detail"], "Session not found");

    let non_codex_state = write_session_fixture();
    let non_codex_app = router(AppState::new(config_with_state_file(&non_codex_state)));
    let (status, payload) =
        get_json(non_codex_app, "/sessions/run12345/codex-pending-requests").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        payload["detail"],
        "codex requests supported only for provider=codex-app"
    );

    let disabled_app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        codex_rollout: CodexRolloutConfig {
            enable_structured_requests: false,
            ..CodexRolloutConfig::default()
        },
        ..AppConfig::default()
    }));
    let (status, payload) = get_json(
        disabled_app,
        "/sessions/codexpending/codex-pending-requests",
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        payload["detail"],
        "codex structured requests disabled by rollout flag"
    );

    let (status, payload) = get_json(
        app.clone(),
        "/sessions/codexpending/codex-pending-requests?include_orphaned=maybe",
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(payload["detail"], "include_orphaned must be a boolean");

    let (status, payload) = get_json(
        app,
        "/sessions/codexpending/codex-pending-requests?include_orphaned=%20true%20",
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(payload["detail"], "include_orphaned must be a boolean");
}

#[tokio::test]
async fn session_tool_calls_handles_missing_db_and_invalid_limit() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        usage: sm_server::config::UsageConfig {
            enabled: true,
            ..Default::default()
        },
        activity: sm_server::config::ActivityConfig {
            db_path: state_file
                .with_extension("missing-activity.db")
                .display()
                .to_string(),
        },
        ..AppConfig::default()
    }));

    let (status, payload) = get_json(app.clone(), "/sessions/run12345/tool-calls").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload,
        json!({ "session_id": "run12345", "tool_calls": [] })
    );

    let (status, payload) = get_json(app.clone(), "/sessions/missing/tool-calls").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload["detail"], "Session not found");

    let (status, payload) = get_json(app, "/sessions/run12345/tool-calls?limit=0").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(payload["detail"], "limit must be between 1 and 100");
}

#[tokio::test]
async fn fixture_core_writes_are_disabled_by_default() {
    let state_file = write_session_fixture();
    let queue_db_path = queue_db_path_for_state_file(&state_file);
    let app = router(AppState::new(config_with_state_file_and_queue(&state_file)));

    let (status, payload) = post_json(
        app,
        "/sessions",
        json!({
            "id": "rustcore",
            "name": "rust-core",
            "working_dir": "/repo",
            "provider": "claude"
        }),
    )
    .await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        payload,
        json!({ "detail": "Rust core writes are disabled" })
    );
    assert!(
        !queue_db_path.exists(),
        "disabled Rust core writes must not create the retained queue DB"
    );
}

#[test]
fn runtime_core_inherits_existing_tmux_socket_config() {
    let config_path = unique_temp_path();
    let missing_env_path = unique_temp_path();

    fs::write(
        &config_path,
        r#"
tmux:
  socket_name: "session-manager"
  native_scrollback: true
  history_limit: 100000
timeouts:
  tmux:
    send_keys_settle_seconds: 0.25
    send_keys_settle_max_seconds: 1.25
    send_keys_settle_per_ki_chars: 0.07
    send_keys_settle_per_extra_line: 0.02
    send_keys_max_chunk_chars: 2048
    send_keys_chunk_gap_seconds: 0.03
rust_core:
  runtime_enabled: true
"#,
    )
    .unwrap();
    let config =
        AppConfig::load_from_path_with_local_env(&config_path, Some(&missing_env_path)).unwrap();
    assert_eq!(
        config.rust_core.tmux_socket_name.as_deref(),
        Some("session-manager")
    );
    assert_eq!(config.rust_core.tmux_native_scrollback, Some(true));
    assert_eq!(config.rust_core.tmux_history_limit, Some(100000));
    assert_eq!(config.rust_core.send_keys_settle_ms, Some(250.0));
    assert_eq!(config.rust_core.send_keys_settle_max_ms, Some(1250.0));
    assert_eq!(config.rust_core.send_keys_settle_per_ki_ms, Some(70.0));
    assert_eq!(
        config.rust_core.send_keys_settle_per_extra_line_ms,
        Some(20.0)
    );
    assert_eq!(config.rust_core.send_keys_max_chunk_chars, Some(2048));
    assert_eq!(config.rust_core.send_keys_chunk_gap_ms, Some(30.0));

    fs::write(
        &config_path,
        r#"
tmux:
  socket_name: "session-manager"
rust_core:
  runtime_enabled: true
  tmux_socket_name: "rust-core-only"
  tmux_native_scrollback: false
  tmux_history_limit: 50000
"#,
    )
    .unwrap();
    let config =
        AppConfig::load_from_path_with_local_env(&config_path, Some(&missing_env_path)).unwrap();
    assert_eq!(
        config.rust_core.tmux_socket_name.as_deref(),
        Some("rust-core-only")
    );
    assert_eq!(config.rust_core.tmux_native_scrollback, Some(false));
    assert_eq!(config.rust_core.tmux_history_limit, Some(50000));

    fs::write(
        &config_path,
        r#"
tmux:
  socket_name: "session-manager"
rust_core:
  runtime_enabled: true
"#,
    )
    .unwrap();
    let config =
        AppConfig::load_from_path_with_local_env(&config_path, Some(&missing_env_path)).unwrap();
    assert_eq!(
        config.rust_core.tmux_socket_name.as_deref(),
        Some("session-manager")
    );
    assert_eq!(config.rust_core.tmux_native_scrollback, Some(true));
    assert_eq!(config.rust_core.tmux_history_limit, Some(100000));

    fs::write(
        &config_path,
        r#"
rust_core:
  runtime_enabled: true
  tmux_socket_name: "session-manager"
"#,
    )
    .unwrap();
    let config =
        AppConfig::load_from_path_with_local_env(&config_path, Some(&missing_env_path)).unwrap();
    assert_eq!(
        config.rust_core.tmux_socket_name.as_deref(),
        Some("session-manager")
    );
    assert_eq!(config.rust_core.tmux_native_scrollback, Some(true));
    assert_eq!(config.rust_core.tmux_history_limit, Some(100000));
}

#[tokio::test]
async fn fixture_core_lifecycle_creates_sends_outputs_and_retires() {
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        rust_core: RustCoreConfig {
            fixture_writes_enabled: true,
            log_dir: Some(log_dir.display().to_string()),
            ..RustCoreConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "rustcore",
            "name": "rust-core",
            "working_dir": "/repo",
            "provider": "claude",
            "initial_message": "initial fixture prompt"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], "rustcore");
    assert_eq!(payload["status"], "running");
    assert_eq!(payload["friendly_name"], "rust-core");
    set_fixture_session_credential(&state_file, "rustcore", "rustcore-credential");

    let (status, payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "otherparent",
            "name": "other-parent",
            "working_dir": "/repo",
            "provider": "claude"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], "otherparent");
    set_fixture_session_credential(&state_file, "otherparent", "otherparent-credential");

    let (status, payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "rustchild",
            "name": "rust-child",
            "parent_session_id": "rustcore",
            "provider": "claude",
            "initial_message": "child fixture prompt"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], "rustchild");
    assert_eq!(payload["parent_session_id"], "rustcore");
    assert_eq!(payload["working_dir"], "/repo");

    let (status, payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "rustgrandchild",
            "name": "rust-grandchild",
            "parent_session_id": "rustchild",
            "provider": "claude"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["parent_session_id"], "rustchild");

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/rustcore/input",
        json!({
            "text": "hello from rust fixture",
            "delivery_mode": "sequential"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["delivered"], true);
    assert_eq!(payload["delivery_mode"], "sequential");
    assert_eq!(payload["notify_after_seconds"], Value::Null);

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/rustcore/input",
        json!({
            "text": "urgent fixture note",
            "delivery_mode": "urgent",
            "notify_after_seconds": 7
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["delivered"], true);
    assert_eq!(payload["delivery_mode"], "urgent");
    assert_eq!(payload["notify_after_seconds"], 7);

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/rustcore/agent-status",
        json!({
            "text": "writing Rust status"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "updated");
    assert_eq!(payload["agent_status_text"], "writing Rust status");

    let (status, payload) = get_json(app.clone(), "/sessions/rustcore/output?lines=4").await;
    assert_eq!(status, StatusCode::OK);
    assert!(payload["output"]
        .as_str()
        .unwrap()
        .contains("hello from rust fixture"));

    let (status, payload) = get_json(app.clone(), "/sessions/rustcore").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["agent_status_text"], "writing Rust status");

    let (status, payload) = post_retire_as_parent(
        app.clone(),
        "rustchild",
        "otherparent",
        "otherparent-credential",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload["error"],
        "Cannot retire session rustchild - not your child session"
    );

    let (status, payload) = get_json(app.clone(), "/sessions/rustchild").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "running");

    let (status, payload) =
        post_retire_as_parent(app.clone(), "rustcore", "rustcore", "rustcore-credential").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload["error"],
        "Cannot retire session rustcore - not your child session"
    );

    let (status, payload) = post_retire_as_parent(
        app.clone(),
        "rustgrandchild",
        "rustcore",
        "rustcore-credential",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload["error"],
        "Cannot retire session rustgrandchild - not your child session"
    );

    let (status, payload) = get_json(app.clone(), "/sessions/rustgrandchild").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "running");

    let (status, payload) = post_retire_as_parent(
        app.clone(),
        "rustchild",
        "rustcore",
        "stale-rustcore-credential",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        payload["detail"],
        "session credential is missing, stale, or does not match the claimed requester"
    );
    let (status, payload) = get_json(app.clone(), "/sessions/rustchild").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "running");

    let (status, payload) =
        post_retire_as_parent(app.clone(), "rustchild", "rustcore", "rustcore-credential").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "retired");
    assert_eq!(payload["session_id"], "rustchild");

    let (status, payload) = get_json(app.clone(), "/sessions/rustchild").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "stopped");
    assert_eq!(
        payload["terminal_provenance"]["authority"],
        "authenticated_parent"
    );
    assert_eq!(
        payload["terminal_provenance"]["actor_session_id"],
        "rustcore"
    );

    // A repeated operator request must be harmless and retain the actor that
    // authorized the original terminal transition.
    let (status, payload) = post_json(app.clone(), "/sessions/rustchild/retire", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "retired");
    let (status, payload) = get_json(app.clone(), "/sessions/rustchild").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload["terminal_provenance"]["authority"],
        "authenticated_parent"
    );

    let (status, payload) = post_json(app.clone(), "/sessions/missingcore/retire", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["error"], "Session missingcore not found");

    let (status, payload) = post_json(app.clone(), "/sessions/rustcore/retire", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "retired");

    let (status, payload) = get_json(app.clone(), "/sessions/rustcore").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["terminal_provenance"]["authority"], "operator");
    assert_eq!(payload["terminal_provenance"]["source"], "api_access");

    let (status, payload) = get_json(app, "/sessions?include_stopped=true").await;
    assert_eq!(status, StatusCode::OK);
    let rustcore = payload["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "rustcore")
        .unwrap();
    assert_eq!(rustcore["status"], "stopped");
}

#[tokio::test]
async fn runtime_restart_preserves_live_tmux_child_until_attributed_retirement() {
    if !tmux_available() {
        return;
    }

    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-1314-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let tmux_session = "restart-provenance-child";
    start_test_tmux_session(&tmux_socket, tmux_session);
    // The parent must be live too, or startup marks it stopped and it can no
    // longer retire its child.
    start_test_tmux_session(&tmux_socket, "restart-provenance-parent");

    fs::write(
        &state_file,
        json!({
            "sessions": [
                {
                    "id": "restartparent",
                    "name": "restart-parent",
                    "working_dir": working_dir.display().to_string(),
                    "tmux_session": "restart-provenance-parent",
                    "tmux_socket_name": tmux_socket,
                    "node": "primary",
                    "provider": "claude",
                    "status": "running",
                    "session_credential_sha256": session_credential_hash("restart-parent-credential"),
                    "created_at": "2026-08-18T04:00:00Z",
                    "last_activity": "2026-08-18T04:00:00Z"
                },
                {
                    "id": "restartchild",
                    "name": "restart-child",
                    "parent_session_id": "restartparent",
                    "working_dir": working_dir.display().to_string(),
                    "tmux_session": tmux_session,
                    "tmux_socket_name": tmux_socket,
                    "node": "primary",
                    "provider": "claude",
                    "status": "idle",
                    "created_at": "2026-08-18T04:00:00Z",
                    "last_activity": "2026-08-18T04:00:00Z"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();

    let mut config = config_with_state_file(&state_file);
    config.rust_core.runtime_enabled = true;
    config.rust_core.log_dir = Some(log_dir.display().to_string());
    config.rust_core.tmux_socket_name = Some(tmux_socket.clone());

    // AppState construction is the restart-adjacent recovery path. It may
    // observe this live child, but it must not make a terminal decision.
    let _first_server = AppState::new(config.clone());
    let app_after_restart = router(AppState::new(config));
    assert!(tmux_session_exists(&tmux_socket, tmux_session));

    let (status, payload) = post_retire_as_parent(
        app_after_restart.clone(),
        "restartchild",
        "restartparent",
        "stale-restart-parent-credential",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        payload["detail"],
        "session credential is missing, stale, or does not match the claimed requester"
    );
    assert!(tmux_session_exists(&tmux_socket, tmux_session));

    let (status, payload) = post_retire_as_parent(
        app_after_restart.clone(),
        "restartchild",
        "restartparent",
        "restart-parent-credential",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "retired");
    assert!(!tmux_session_exists(&tmux_socket, tmux_session));

    let (status, payload) = get_json(app_after_restart, "/sessions/restartchild").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["terminal_provenance"]["cause"], "explicit_retire");
    assert_eq!(
        payload["terminal_provenance"]["actor_session_id"],
        "restartparent"
    );
    assert_eq!(payload["terminal_provenance"]["tmux_disposition"], "killed");
}

#[tokio::test]
async fn fixture_core_input_batch_reports_per_recipient_results() {
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        rust_core: RustCoreConfig {
            fixture_writes_enabled: true,
            log_dir: Some(log_dir.display().to_string()),
            ..RustCoreConfig::default()
        },
        ..AppConfig::default()
    }));

    for (id, name) in [
        ("batchfixturea", "batch-fixture-a"),
        ("batchfixtureb", "batch-fixture-b"),
        ("batchstopped", "batch-stopped"),
    ] {
        let (status, payload) = post_json(
            app.clone(),
            "/sessions",
            json!({
                "id": id,
                "name": name,
                "working_dir": "/repo",
                "provider": "claude"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["id"], id);
    }
    let (status, payload) =
        post_json(app.clone(), "/sessions/batchstopped/retire", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "retired");

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/input-batch",
        json!({
            "recipients": ["batchfixturea, batchfixtureb", "batchstopped", "missingbatch", "batchfixturea"],
            "text": "fixture batch payload",
            "delivery_mode": "sequential"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["requested_count"], 4);
    assert_eq!(payload["success_count"], 2);
    assert_eq!(payload["failure_count"], 2);
    assert_eq!(payload["delivery_mode"], "sequential");
    let results = payload["results"].as_array().unwrap();
    assert_eq!(results[0]["identifier"], "batchfixturea");
    assert_eq!(results[0]["status"], "delivered");
    assert_eq!(results[0]["delivery_kind"], "session");
    assert_eq!(results[0]["session_id"], "batchfixturea");
    assert_eq!(results[0]["target_name"], "batch-fixture-a");
    assert_eq!(results[1]["identifier"], "batchfixtureb");
    assert_eq!(results[1]["status"], "delivered");
    assert_eq!(results[2]["identifier"], "batchstopped");
    assert_eq!(results[2]["status"], "failed");
    assert_eq!(results[2]["delivery_kind"], "none");
    assert_eq!(
        results[2]["detail"],
        "Not delivered: batch-stopped (batchstopped) is retired. Run `sm restore batchstopped` to bring it back."
    );
    assert_eq!(results[3]["identifier"], "missingbatch");
    assert_eq!(results[3]["status"], "failed");
    assert_eq!(results[3]["delivery_kind"], "none");
    assert_eq!(results[3]["detail"], "Session 'missingbatch' not found");

    let (status, payload) = get_json(app.clone(), "/sessions/batchfixturea/output?lines=5").await;
    assert_eq!(status, StatusCode::OK);
    assert!(payload["output"]
        .as_str()
        .unwrap()
        .contains("fixture batch payload"));
    let (status, payload) = get_json(app, "/sessions/batchfixtureb/output?lines=5").await;
    assert_eq!(status, StatusCode::OK);
    assert!(payload["output"]
        .as_str()
        .unwrap()
        .contains("fixture batch payload"));
}

#[tokio::test]
async fn fixture_core_session_graph_endpoints_round_trip_state() {
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        rust_core: RustCoreConfig {
            fixture_writes_enabled: true,
            log_dir: Some(log_dir.display().to_string()),
            ..RustCoreConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "graphparent",
            "name": "graph-parent",
            "working_dir": "/repo",
            "provider": "claude"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "graphchild",
            "name": "graph-child",
            "parent_session_id": "graphparent",
            "provider": "claude"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "graphgrandchild",
            "name": "graph-grandchild",
            "parent_session_id": "graphchild",
            "provider": "claude"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "graphgreatgrandchild",
            "name": "graph-great-grandchild",
            "parent_session_id": "graphgrandchild",
            "provider": "claude"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, payload) = get_json(app.clone(), "/sessions/graphparent/children").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["parent_session_id"], "graphparent");
    assert_eq!(payload["children"].as_array().unwrap().len(), 1);
    assert_eq!(payload["children"][0]["id"], "graphchild");
    assert_eq!(payload["children"][0]["friendly_name"], "graph-child");

    let (status, payload) =
        get_json(app.clone(), "/sessions/graphparent/children?recursive=true").await;
    assert_eq!(status, StatusCode::OK);
    let child_ids = payload["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|child| child["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        child_ids,
        vec!["graphchild", "graphgrandchild", "graphgreatgrandchild"]
    );

    let (status, payload) = get_json(app.clone(), "/sessions/graphchild/attach-descriptor").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["attach"]["attach_supported"], true);
    assert_eq!(payload["attach"]["tmux_session"], "sm-rust-graphchild");

    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "graphcodexapp",
            "name": "graph-codex-app",
            "provider": "codex-app"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, payload) =
        get_json(app.clone(), "/sessions/graphcodexapp/attach-descriptor").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["attach"]["attach_supported"], false);
    assert_eq!(
        payload["attach"]["message"],
        "Attach not supported for Codex app sessions"
    );

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/graphchild/context-monitor",
        json!({
            "enabled": true,
            "requester_session_id": "graphparent",
            "notify_session_id": "graphparent"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload,
        json!({
            "status": "ok",
            "enabled": true,
            "enforced": true,
            "warning_percentage": 50.0,
            "critical_percentage": 65.0,
            "threshold_percentages": [50.0, 65.0],
            "threshold_source": "default"
        })
    );

    let (status, payload) = get_json(app.clone(), "/sessions/context-monitor").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["monitored"][0]["session_id"], "graphchild");
    assert_eq!(payload["monitored"][0]["notify_session_id"], "graphparent");

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/graphcodexapp/context-monitor",
        json!({
            "enabled": true,
            "requester_session_id": "graphcodexapp",
            "notify_session_id": "graphcodexapp"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(payload["detail"]
        .as_str()
        .is_some_and(|detail| detail.contains("no measured context gauge")));

    let (status, payload) = get_json(app.clone(), "/sessions/context-monitor").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["monitored"].as_array().unwrap().len(), 1);
    assert_eq!(payload["monitored"][0]["session_id"], "graphchild");

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/graphchild/agent-status",
        json!({ "text": "old task state" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["agent_status_text"], "old task state");

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/graphparent/clear",
        json!({ "prompt": "root reset denied" }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        payload["detail"],
        "Can only clear child sessions. Target session has no parent."
    );

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/graphchild/clear",
        json!({
            "prompt": "sibling reset denied",
            "requester_session_id": "graphgrandchild"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        payload["detail"],
        "Not authorized. You can only clear your child sessions. Target session parent: graphparent"
    );

    let mut state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let child_entry = state["sessions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|session| session["id"] == "graphchild")
        .unwrap();
    child_entry["completion_status"] = json!("completed");
    child_entry["completion_message"] = json!("stale completed message");
    child_entry["completed_at"] = json!("2026-06-01T00:02:00Z");
    child_entry["agent_task_completed_at"] = json!("2026-06-01T00:03:00Z");
    fs::write(&state_file, state.to_string()).unwrap();

    let (status, payload) = get_json(
        app.clone(),
        "/sessions/graphparent/children?status=completed",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["children"].as_array().unwrap().len(), 1);
    assert_eq!(payload["children"][0]["completion_status"], "completed");

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/graphchild/clear",
        json!({ "prompt": "new task after clear" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload,
        json!({ "status": "cleared", "session_id": "graphchild" })
    );

    let (status, payload) = get_json(app.clone(), "/sessions/graphchild").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["agent_status_text"], Value::Null);

    let (status, payload) = get_json(app.clone(), "/sessions/graphparent/children").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["children"][0]["completion_status"], Value::Null);
    assert_eq!(payload["children"][0]["completion_message"], Value::Null);

    let (status, payload) = get_json(
        app.clone(),
        "/sessions/graphparent/children?status=completed",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["children"].as_array().unwrap().len(), 0);

    let (status, payload) = get_json(app.clone(), "/sessions/graphchild/output?lines=5").await;
    assert_eq!(status, StatusCode::OK);
    assert!(payload["output"]
        .as_str()
        .unwrap()
        .contains("new task after clear"));

    // A stale CLI's old body is refused; `sm handoff` moved to --link/--path.
    let (status, payload) = post_json(
        app.clone(),
        "/sessions/graphchild/handoff",
        json!({
            "requester_session_id": "graphchild",
            "file_path": "/tmp/handoff.md"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        payload["detail"],
        "sm handoff was updated; rerun sm handoff --path <file>"
    );

    let (status, payload) = post_json(app.clone(), "/sessions/graphchild/retire", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "retired");

    let (status, payload) = get_json(app.clone(), "/sessions/graphparent/children").await;
    assert_eq!(status, StatusCode::OK);
    assert!(payload["children"]
        .as_array()
        .unwrap()
        .iter()
        .all(|child| child["id"] != "graphchild"));

    let (status, payload) = get_json(
        app.clone(),
        "/sessions/graphparent/children?include_terminated=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let graphchild = payload["children"]
        .as_array()
        .unwrap()
        .iter()
        .find(|child| child["id"] == "graphchild")
        .unwrap();
    assert_eq!(graphchild["completion_status"], "retired");
    assert_eq!(graphchild["completion_message"], "Retired via sm retire");

    let (status, payload) = get_json(app.clone(), "/sessions/graphchild/attach-descriptor").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["attach"]["attach_supported"], false);
    assert_eq!(payload["attach"]["message"], "Session is stopped");

    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let child = state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "graphchild")
        .unwrap()
        .clone();
    let mut state = state;
    let sessions = state["sessions"].as_array_mut().unwrap();
    let child_entry = sessions
        .iter_mut()
        .find(|session| session["id"] == "graphchild")
        .unwrap();
    child_entry["completion_status"] = json!("killed");
    child_entry["completion_message"] = json!("stale killed message");
    child_entry["completed_at"] = json!("2026-06-01T00:02:00Z");
    child_entry["agent_task_completed_at"] = json!("2026-06-01T00:03:00Z");
    assert_ne!(child, *child_entry);
    fs::write(&state_file, state.to_string()).unwrap();

    let (status, payload) = post_json(app.clone(), "/sessions/graphchild/restore", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], "graphchild");
    assert_eq!(payload["status"], "running");
    assert_eq!(payload["stopped_at"], Value::Null);
    assert_eq!(payload["completion_status"], Value::Null);
    assert_eq!(payload["completion_message"], Value::Null);
    assert_eq!(payload["completed_at"], Value::Null);
    assert_eq!(payload["agent_task_completed_at"], Value::Null);

    let (status, payload) = post_json(app, "/sessions/graphchild/restore", json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(payload, json!({ "detail": "Session is not stopped" }));
}

#[tokio::test]
async fn fixture_subagent_endpoints_round_trip_python_state_shape() {
    let state_file = write_session_fixture();
    let mut config = config_with_state_file(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/missing/subagents",
        json!({
            "agent_id": "agent-missing",
            "agent_type": "engineer"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload["detail"], "Session not found");

    let (status, payload) = get_json(app.clone(), "/sessions/run12345/subagents").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload,
        json!({ "session_id": "run12345", "subagents": [] })
    );

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/run12345/subagents",
        json!({
            "agent_id": "agent456789",
            "agent_type": "engineer"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["agent_id"], "agent456789");
    assert_eq!(payload["agent_type"], "engineer");
    assert_eq!(payload["parent_session_id"], "run12345");
    assert_eq!(payload["status"], "running");
    assert_eq!(payload["stopped_at"], Value::Null);
    assert_eq!(payload["summary"], Value::Null);
    assert_python_naive_timestamp(payload["started_at"].as_str().unwrap_or_default());

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/run12345/subagents/not-there/stop",
        json!({ "summary": "ignored" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload["detail"], "Subagent not-there not found");

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/run12345/subagents/agent456789/stop",
        json!({
            "summary": "Finished useful work",
            "transcript_path": "/tmp/agent456789.jsonl"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload,
        json!({
            "session_id": "run12345",
            "agent_id": "agent456789",
            "status": "stopped",
            "summary": "Finished useful work"
        })
    );

    let (status, payload) = get_json(app.clone(), "/sessions/run12345/subagents").await;
    assert_eq!(status, StatusCode::OK);
    let subagents = payload["subagents"].as_array().unwrap();
    assert_eq!(subagents.len(), 1);
    assert_eq!(subagents[0]["agent_id"], "agent456789");
    assert_eq!(subagents[0]["status"], "completed");
    assert_eq!(subagents[0]["summary"], "Finished useful work");
    assert_python_naive_timestamp(subagents[0]["stopped_at"].as_str().unwrap_or_default());

    let raw_state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let session = raw_state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "run12345")
        .unwrap();
    let stored = &session["subagents"][0];
    assert_eq!(stored["agent_id"], "agent456789");
    assert_eq!(stored["agent_type"], "engineer");
    assert_eq!(stored["parent_session_id"], "run12345");
    assert_eq!(stored["transcript_path"], "/tmp/agent456789.jsonl");
    assert_eq!(stored["status"], "completed");
    assert_eq!(stored["summary"], "Finished useful work");
    assert_python_naive_timestamp(stored["started_at"].as_str().unwrap_or_default());
    assert_python_naive_timestamp(stored["stopped_at"].as_str().unwrap_or_default());
}

#[tokio::test]
async fn fixture_completion_endpoints_preserve_python_compatible_state() {
    let state_file = write_completion_fixture();
    let queue_db_path = queue_db_path_for_state_file(&state_file);
    let mut config = config_with_state_file_and_queue(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/child001/task-complete",
        json!({ "requester_session_id": "other001" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(payload["error"].as_str().unwrap().contains("self-directed"));

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/child001/task-complete",
        json!({ "requester_session_id": "child001" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "completed");
    assert_eq!(payload["session_id"], "child001");
    assert_eq!(payload["em_notified"], true);
    assert!(payload["agent_task_completed_at"].is_string());

    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let child = state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "child001")
        .unwrap();
    assert!(child["agent_task_completed_at"].is_string());
    assert_eq!(child["agent_status_text"], Value::Null);
    assert_eq!(child["agent_status_at"], Value::Null);
    assert_eq!(
        state["retained_remind_registrations"][0]["is_active"],
        false
    );
    assert_eq!(
        state["retained_parent_wake_registrations"][0]["is_active"],
        false
    );
    assert_eq!(
        state["retained_pending_messages"][0]["text"],
        "[sm task-complete] agent child001(worker-1) completed its task."
    );
    assert_eq!(
        state["retained_pending_messages"][0]["target_session_id"],
        "em001"
    );
    assert_eq!(
        state["retained_pending_messages"][0]["delivery_mode"],
        "important"
    );
    let queue_conn = Connection::open(&queue_db_path).unwrap();
    let queued_message: (String, String, String) = queue_conn
        .query_row(
            "SELECT target_session_id, text, delivery_mode FROM message_queue WHERE message_category = 'task_complete'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        queued_message,
        (
            "em001".to_owned(),
            "[sm task-complete] agent child001(worker-1) completed its task.".to_owned(),
            "important".to_owned()
        )
    );

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/child001/input",
        json!({
            "text": "follow-up work after completion",
            "delivery_mode": "sequential"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["delivered"], true);
    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let child = state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "child001")
        .unwrap();
    assert_eq!(child["agent_task_completed_at"], Value::Null);

    let state_file = write_completion_fixture();
    let mut config = config_with_state_file_and_queue(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));
    let (status, payload) = post_json(
        app.clone(),
        "/sessions/child001/turn-complete",
        json!({ "requester_session_id": "child001" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload,
        json!({ "status": "turn_completed", "session_id": "child001" })
    );

    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let child = state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "child001")
        .unwrap();
    assert_eq!(child["agent_task_completed_at"], Value::Null);
    assert_eq!(
        state["retained_remind_registrations"][0]["is_active"],
        false
    );
    assert_eq!(
        state["retained_parent_wake_registrations"][0]["is_active"],
        true
    );
}

#[tokio::test]
async fn fixture_notify_on_stop_preserves_authorization_and_state_contract() {
    let state_file = write_completion_fixture();
    let queue_db_path = queue_db_path_for_state_file(&state_file);
    let mut config = config_with_state_file_and_queue(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/missing/notify-on-stop",
        json!({ "sender_session_id": "em001", "requester_session_id": "em001" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload["detail"], "Session not found");

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/child001/notify-on-stop",
        json!({ "sender_session_id": "child001", "requester_session_id": "child001" }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        payload["detail"],
        "Only EM sessions (is_em=True) may arm stop notifications"
    );

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/child001/notify-on-stop",
        json!({ "sender_session_id": "em002", "requester_session_id": "em002" }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        payload["detail"],
        "Cannot arm stop notify — not the parent of target session"
    );

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/child001/notify-on-stop",
        json!({ "sender_session_id": "missing", "requester_session_id": "em001" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(payload["detail"], "sender_session_id \"missing\" not found");

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/fork001/notify-on-stop",
        json!({ "sender_session_id": "em001", "requester_session_id": "em001" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "suppressed");
    assert_eq!(
        payload["reason"],
        "notify_on_stop disabled for codex-fork sessions"
    );

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/child001/notify-on-stop",
        json!({
            "sender_session_id": "em001",
            "requester_session_id": "em001",
            "delay_seconds": 8
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload,
        json!({ "status": "ok", "session_id": "child001", "sender_session_id": "em001" })
    );

    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    assert_eq!(
        state["retained_stop_notify_states"][0]["session_id"],
        "child001"
    );
    assert_eq!(
        state["retained_stop_notify_states"][0]["sender_session_id"],
        "em001"
    );
    assert_eq!(state["retained_stop_notify_states"][0]["sender_name"], "em");
    assert_eq!(state["retained_stop_notify_states"][0]["delay_seconds"], 8);
    assert_eq!(
        state["retained_stop_notify_states"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let queue_conn = Connection::open(&queue_db_path).unwrap();
    let stop_notify: (String, String, i64) = queue_conn
        .query_row(
            "SELECT sender_session_id, sender_name, delay_seconds FROM rust_stop_notify_states WHERE session_id = 'child001'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(stop_notify, ("em001".to_owned(), "em".to_owned(), 8));
}

#[tokio::test]
async fn fixture_retire_honors_delayed_stop_notify_without_runtime() {
    let state_file = write_completion_fixture();
    let queue_db_path = queue_db_path_for_state_file(&state_file);
    let mut config = config_with_state_file_and_queue(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/child001/notify-on-stop",
        json!({
            "sender_session_id": "em001",
            "requester_session_id": "em001",
            "delay_seconds": 1
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "ok");

    let (status, payload) = post_json(app.clone(), "/sessions/child001/retire", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "retired");

    let queue_conn = Connection::open(&queue_db_path).unwrap();
    let immediate_count: i64 = queue_conn
        .query_row(
            "SELECT COUNT(*) FROM message_queue WHERE target_session_id = 'em001' AND message_category = 'stop_notify'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(immediate_count, 0);

    tokio::time::sleep(Duration::from_millis(1200)).await;
    let delayed: (String, String, Option<String>) = queue_conn
        .query_row(
            r#"
            SELECT text, delivery_mode, message_category
            FROM message_queue
            WHERE target_session_id = 'em001' AND message_category = 'stop_notify'
            "#,
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        delayed,
        (
            "[sm] worker-1 (child001) completed (Stop hook fired)".to_owned(),
            "important".to_owned(),
            Some("stop_notify".to_owned())
        )
    );
    let remaining_stop_notify_count: i64 = queue_conn
        .query_row(
            "SELECT COUNT(*) FROM rust_stop_notify_states WHERE session_id = 'child001'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining_stop_notify_count, 0);
}

#[tokio::test]
async fn fixture_registry_and_maintainer_endpoints_round_trip_state() {
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        rust_core: RustCoreConfig {
            fixture_writes_enabled: true,
            log_dir: Some(log_dir.display().to_string()),
            ..RustCoreConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "registryowner",
            "name": "registry-owner",
            "working_dir": "/repo",
            "provider": "claude"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "otherowner",
            "name": "other-owner",
            "working_dir": "/repo",
            "provider": "claude"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, payload) = put_json(
        app.clone(),
        "/sessions/registryowner/maintainer",
        json!({ "requester_session_id": "otherowner" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(payload["detail"], "sm maintainer is self-directed only");

    let (status, payload) = put_json(
        app.clone(),
        "/sessions/registryowner/maintainer",
        json!({ "requester_session_id": "registryowner" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], "registryowner");
    assert_eq!(payload["aliases"], json!(["maintainer"]));
    assert_eq!(payload["is_maintainer"], true);

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/registryowner/registry",
        json!({
            "requester_session_id": "registryowner",
            "role": "Review Owner"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["role"], "review-owner");
    assert_eq!(payload["session_id"], "registryowner");
    assert_eq!(payload["friendly_name"], "maintainer");
    assert_eq!(payload["provider"], "claude");
    assert_eq!(payload["activity_state"], "working");

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/otherowner/registry",
        json!({
            "requester_session_id": "otherowner",
            "role": "review-owner"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        payload["detail"],
        "Role \"review-owner\" is already registered to registryowner"
    );

    let (status, payload) = get_json(app.clone(), "/registry/review-owner").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["role"], "review-owner");
    assert_eq!(payload["session_id"], "registryowner");

    let (status, payload) = get_json(app.clone(), "/registry").await;
    assert_eq!(status, StatusCode::OK);
    let roles = payload["registrations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["role"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(roles, vec!["maintainer", "review-owner"]);

    let (status, payload) = get_json(app.clone(), "/sessions/registryowner").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["aliases"], json!(["maintainer", "review-owner"]));

    let (status, payload) = delete_json(
        app.clone(),
        "/sessions/otherowner/registry",
        json!({
            "requester_session_id": "otherowner",
            "role": "review-owner"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(payload["detail"], "Role is not owned by this session");

    let (status, payload) = delete_json(
        app.clone(),
        "/sessions/registryowner/registry",
        json!({
            "requester_session_id": "registryowner",
            "role": "review-owner"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["role"], "review-owner");
    assert_eq!(payload["session_id"], "registryowner");

    let (status, payload) = get_json(app.clone(), "/registry/review-owner").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload, json!({ "detail": "Role not registered" }));

    let (status, payload) = delete_json(
        app.clone(),
        "/sessions/registryowner/maintainer",
        json!({ "requester_session_id": "registryowner" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], "registryowner");
    assert_eq!(payload["aliases"], json!([]));
    assert_eq!(payload["is_maintainer"], false);
}

#[tokio::test]
async fn patch_session_metadata_updates_friendly_name_and_em_state() {
    let state_file = unique_temp_path();
    let queue_db = unique_temp_path();
    let log_dir = unique_temp_path();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db.display().to_string(),
        },
        rust_core: RustCoreConfig {
            fixture_writes_enabled: true,
            log_dir: Some(log_dir.display().to_string()),
            ..RustCoreConfig::default()
        },
        ..AppConfig::default()
    }));

    for (session_id, name) in [("rename1", "rename-one"), ("rename2", "rename-two")] {
        let (status, _payload) = post_json(
            app.clone(),
            "/sessions",
            json!({
                "id": session_id,
                "name": name,
                "working_dir": "/repo",
                "provider": "claude"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "rename-codex",
            "name": "rename-codex",
            "working_dir": "/repo",
            "provider": "codex"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, payload) = patch_json(
        app.clone(),
        "/sessions/rename1",
        json!({
            "friendly_name": "deskbar-name",
            "is_em": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], "rename1");
    assert_eq!(payload["friendly_name"], "deskbar-name");
    assert_eq!(payload["is_em"], true);
    assert_eq!(payload["role"], "em");

    let queue_conn = Connection::open(&queue_db).unwrap();
    let queued_message: (String, String, String, String) = queue_conn
        .query_row(
            "SELECT target_session_id, text, delivery_mode, message_category FROM message_queue WHERE target_session_id = 'rename1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        queued_message,
        (
            "rename1".to_owned(),
            "/rename deskbar-name".to_owned(),
            "sequential".to_owned(),
            "native_rename".to_owned()
        )
    );

    let (status, payload) = patch_json(
        app.clone(),
        "/sessions/rename-codex",
        json!({ "friendly_name": "codex-display" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["friendly_name"], "codex-display");
    let pending_codex_native_renames: i64 = queue_conn
        .query_row(
            "SELECT COUNT(*) FROM message_queue WHERE target_session_id = 'rename-codex' AND message_category = 'native_rename' AND delivered_at IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(pending_codex_native_renames, 0);

    let state = fs::read_to_string(&state_file).unwrap();
    let mut raw: Value = serde_json::from_str(&state).unwrap();
    let sessions = raw["sessions"].as_array().unwrap();
    let renamed = sessions
        .iter()
        .find(|session| session["id"] == "rename1")
        .unwrap();
    assert_eq!(renamed["friendly_name"], "deskbar-name");
    assert_eq!(renamed["friendly_name_is_explicit"], true);
    assert!(renamed["friendly_name_updated_at_ns"].as_i64().unwrap() > 0);

    let rename1 = raw["sessions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|session| session["id"] == "rename1")
        .unwrap();
    rename1["native_title"] = json!("deskbar-current");
    fs::write(&state_file, serde_json::to_string(&raw).unwrap()).unwrap();

    let (status, payload) = patch_json(
        app.clone(),
        "/sessions/rename1",
        json!({ "friendly_name": "deskbar-current" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["friendly_name"], "deskbar-current");
    let pending_native_renames: i64 = queue_conn
        .query_row(
            "SELECT COUNT(*) FROM message_queue WHERE target_session_id = 'rename1' AND message_category = 'native_rename' AND delivered_at IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(pending_native_renames, 0);

    let (status, payload) =
        patch_json(app.clone(), "/sessions/rename2", json!({ "is_em": true })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["is_em"], true);

    let (status, payload) = get_json(app.clone(), "/sessions/rename1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["is_em"], false);
    assert_eq!(payload["role"], Value::Null);
}

#[tokio::test]
async fn patch_session_metadata_drains_native_rename_when_runtime_enabled() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let queue_db_path = queue_db_path_for_state_file(&state_file);
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-name-test-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db_path.display().to_string(),
        },
        rust_core: RustCoreConfig {
            runtime_enabled: true,
            log_dir: Some(log_dir.display().to_string()),
            tmux_socket_name: Some(tmux_socket),
            runtime_command: Some(
                r#"/bin/sh -lc 'while IFS= read -r line; do printf "line:%s\n" "$line"; done'"#
                    .to_owned(),
            ),
            runtime_prompt_mode: Some("stdin".to_owned()),
            runtime_start_settle_ms: Some(100),
            send_keys_settle_ms: Some(10.0),
            send_keys_settle_max_ms: Some(50.0),
            ..RustCoreConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "rename-runtime",
            "name": "rename-runtime",
            "working_dir": working_dir.display().to_string(),
            "provider": "claude"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // Claude took its name at launch (`--name`), so nothing waits to rename it.
    let launch_native_renames: i64 = Connection::open(&queue_db_path)
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM message_queue WHERE target_session_id = 'rename-runtime' AND message_category = 'native_rename'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(launch_native_renames, 0);

    let queue = RetainedQueueStore::new(queue_db_path.clone());
    queue
        .enqueue_message(
            "rename-runtime",
            "ordinary queued input",
            "sequential",
            None,
        )
        .unwrap();

    let (status, payload) = patch_json(
        app.clone(),
        "/sessions/rename-runtime",
        json!({ "friendly_name": "runtime-name" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["friendly_name"], "runtime-name");

    wait_for_output_contains(app.clone(), "rename-runtime", "line:/rename runtime-name").await;
    let delivered_native_renames: i64 = Connection::open(&queue_db_path)
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM message_queue WHERE target_session_id = 'rename-runtime' AND message_category = 'native_rename' AND delivered_at IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(delivered_native_renames, 1);
    let pending_ordinary_messages: i64 = Connection::open(&queue_db_path)
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM message_queue WHERE target_session_id = 'rename-runtime' AND message_category IS NULL AND delivered_at IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(pending_ordinary_messages, 1);
}

#[tokio::test]
async fn patch_session_metadata_rejects_invalid_and_reserved_friendly_names() {
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        rust_core: RustCoreConfig {
            fixture_writes_enabled: true,
            log_dir: Some(log_dir.display().to_string()),
            ..RustCoreConfig::default()
        },
        human_recipient_reserved_names: vec!["human-owner".to_owned()],
        ..AppConfig::default()
    }));

    for (session_id, name) in [
        ("registryowner", "registry-owner"),
        ("otherowner", "other-owner"),
    ] {
        let (status, _payload) = post_json(
            app.clone(),
            "/sessions",
            json!({
                "id": session_id,
                "name": name,
                "working_dir": "/repo",
                "provider": "claude"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    let (status, payload) = patch_json(
        app.clone(),
        "/sessions/registryowner",
        json!({ "friendly_name": "bad name" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        payload["detail"],
        "Invalid name: Name must be alphanumeric with - or _ only (no spaces)"
    );

    let (status, payload) = put_json(
        app.clone(),
        "/sessions/registryowner/maintainer",
        json!({ "requester_session_id": "registryowner" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["aliases"], json!(["maintainer"]));

    let (status, payload) = patch_json(
        app.clone(),
        "/sessions/otherowner",
        json!({ "friendly_name": "maintainer" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        payload["detail"],
        "Name \"maintainer\" is reserved for registry identity \"maintainer\""
    );

    let (status, payload) = patch_json(
        app.clone(),
        "/sessions/registryowner",
        json!({ "friendly_name": "not-maintainer" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        payload["detail"],
        "Session identity is controlled by registry role \"maintainer\""
    );

    let (status, payload) = patch_json(
        app.clone(),
        "/sessions/otherowner",
        json!({ "friendly_name": "human-owner" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        payload["detail"],
        "Name \"human-owner\" is reserved for configured human recipient \"human-owner\""
    );
}

#[tokio::test]
async fn patch_session_metadata_is_em_does_not_load_human_config() {
    let state_file = unique_temp_path();
    let bridge_config = unique_temp_path();
    let log_dir = unique_temp_path();
    fs::write(&bridge_config, "humans: [").unwrap();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        email: EmailConfig {
            bridge_config: bridge_config.display().to_string(),
        },
        rust_core: RustCoreConfig {
            fixture_writes_enabled: true,
            log_dir: Some(log_dir.display().to_string()),
            ..RustCoreConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "emonly",
            "name": "em-only",
            "working_dir": "/repo",
            "provider": "claude"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, payload) =
        patch_json(app.clone(), "/sessions/emonly", json!({ "is_em": true })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["is_em"], true);
    assert_eq!(payload["role"], "em");
}

#[tokio::test]
async fn shadow_http_predicts_patch_session_metadata_without_writing() {
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        rust_core: RustCoreConfig {
            fixture_writes_enabled: true,
            log_dir: Some(log_dir.display().to_string()),
            ..RustCoreConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "shadowpatch",
            "name": "shadow-patch",
            "working_dir": "/repo",
            "provider": "claude"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, payload) = post_json(
        app.clone(),
        "/__shadow/http",
        json!({
            "request": {
                "method": "PATCH",
                "path": "/sessions/shadowpatch"
            },
            "python_response": {
                "status": 200,
                "body_sha256": "ignored"
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload["support_status"],
        "implemented_retained_write_status_only"
    );
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["would_write"], false);

    let (status, payload) = get_json(app.clone(), "/sessions/shadowpatch").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["friendly_name"], "shadow-patch");
}

#[tokio::test]
async fn fixture_registry_prunes_stale_roles_and_updates_maintainer_alias() {
    let state_file = unique_temp_path();
    fs::write(
        &state_file,
        json!({
            "sessions": [
                {
                    "id": "liveagent",
                    "name": "claude-liveagent",
                    "working_dir": "/repo",
                    "tmux_session": "claude-liveagent",
                    "log_file": "/tmp/liveagent.log",
                    "status": "running",
                    "provider": "claude",
                    "created_at": "2026-06-01T00:00:00",
                    "last_activity": "2026-06-01T00:01:00"
                },
                {
                    "id": "restorable",
                    "name": "claude-restorable",
                    "working_dir": "/repo",
                    "tmux_session": "claude-restorable",
                    "log_file": "/tmp/restorable.log",
                    "status": "stopped",
                    "provider": "claude",
                    "provider_resume_id": "resume-restorable",
                    "created_at": "2026-06-01T00:00:00",
                    "last_activity": "2026-06-01T00:01:00",
                    "stopped_at": "2026-06-01T00:02:00"
                },
                {
                    "id": "staleagent",
                    "name": "claude-staleagent",
                    "working_dir": "/repo",
                    "tmux_session": "claude-staleagent",
                    "log_file": "/tmp/staleagent.log",
                    "status": "stopped",
                    "provider": "claude",
                    "created_at": "2026-06-01T00:00:00",
                    "last_activity": "2026-06-01T00:01:00",
                    "stopped_at": "2026-06-01T00:02:00",
                    "session_credential_sha256": "must-not-leave-server-state"
                }
            ],
            "maintainer_session_id": "staleagent",
            "agent_registrations": [
                {
                    "role": "Live Role",
                    "session_id": "liveagent",
                    "created_at": "2026-06-01T00:03:00"
                },
                {
                    "role": "Restorable Role",
                    "session_id": "restorable",
                    "created_at": "2026-06-01T00:03:01"
                },
                {
                    "role": "Stale Role",
                    "session_id": "staleagent",
                    "created_at": "2026-06-01T00:03:02"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = get_json(app.clone(), "/registry").await;
    assert_eq!(status, StatusCode::OK);
    let roles = payload["registrations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["role"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(roles, vec!["live-role"]);

    let (status, payload) = get_json(app.clone(), "/registry/stale-role").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload, json!({ "detail": "Role not registered" }));

    let (status, payload) = get_json(app.clone(), "/registry/restorable-role").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload, json!({ "detail": "Role not registered" }));

    let raw_state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    assert_eq!(raw_state["maintainer_session_id"], Value::Null);
    assert_eq!(
        raw_state["agent_role_last_session_ids"]["stale-role"],
        "staleagent"
    );
    assert_eq!(
        raw_state["agent_role_last_session_ids"]["restorable-role"],
        "restorable"
    );
    assert!(raw_state["agent_registrations"]
        .as_array()
        .unwrap()
        .iter()
        .all(|entry| entry["role"] != "stale-role" && entry["role"] != "restorable-role"));
}

#[tokio::test]
async fn fixture_registry_clears_stale_legacy_maintainer_without_registration() {
    let state_file = unique_temp_path();
    fs::write(
        &state_file,
        json!({
            "sessions": [
                {
                    "id": "staleonly",
                    "name": "claude-staleonly",
                    "working_dir": "/repo",
                    "tmux_session": "claude-staleonly",
                    "log_file": "/tmp/staleonly.log",
                    "status": "stopped",
                    "provider": "claude",
                    "created_at": "2026-06-01T00:00:00",
                    "last_activity": "2026-06-01T00:01:00",
                    "stopped_at": "2026-06-01T00:02:00"
                }
            ],
            "maintainer_session_id": "staleonly",
            "agent_registrations": []
        })
        .to_string(),
    )
    .unwrap();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = get_json(app, "/registry").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload, json!({ "registrations": [] }));

    let raw_state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    assert_eq!(raw_state["maintainer_session_id"], Value::Null);
    assert_eq!(
        raw_state["agent_role_last_session_ids"]["maintainer"],
        "staleonly"
    );
}

#[tokio::test]
async fn fixture_registry_clear_removes_recovered_maintainer_history() {
    let state_file = unique_temp_path();
    fs::write(
        &state_file,
        json!({
            "sessions": [
                {
                    "id": "maintainer1",
                    "name": "claude-maintainer1",
                    "working_dir": "/repo",
                    "tmux_session": "claude-maintainer1",
                    "log_file": "/tmp/maintainer1.log",
                    "status": "running",
                    "provider": "claude",
                    "friendly_name": "maintainer",
                    "created_at": "2026-06-01T00:00:00",
                    "last_activity": "2026-06-01T00:01:00"
                }
            ],
            "maintainer_session_id": null,
            "agent_role_last_session_ids": {
                "maintainer": "maintainer1"
            },
            "agent_registrations": []
        })
        .to_string(),
    )
    .unwrap();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        rust_core: RustCoreConfig {
            fixture_writes_enabled: true,
            ..RustCoreConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, payload) = get_json(app.clone(), "/registry").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["registrations"][0]["role"], "maintainer");
    assert_eq!(payload["registrations"][0]["session_id"], "maintainer1");

    let (status, payload) = delete_json(
        app.clone(),
        "/sessions/maintainer1/maintainer",
        json!({ "requester_session_id": "maintainer1" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["aliases"], json!([]));
    assert_eq!(payload["is_maintainer"], false);

    let (status, payload) = get_json(app.clone(), "/registry").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload, json!({ "registrations": [] }));
    let (status, payload) = get_json(app, "/registry/maintainer").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload, json!({ "detail": "Role not registered" }));

    let raw_state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    assert_eq!(raw_state["maintainer_session_id"], Value::Null);
    assert!(raw_state["agent_role_last_session_ids"]
        .as_object()
        .is_some_and(|last| !last.contains_key("maintainer")));
}

#[tokio::test]
async fn shadow_attach_descriptor_uses_status_only_for_live_sessions() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));
    let python_body = serde_json::to_vec(&json!({
        "attach": {
            "session_id": "stop1234",
            "provider": "claude",
            "attach_supported": false,
            "python_only_runtime_field": "live descriptor values can drift"
        }
    }))
    .unwrap();

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/sessions/stop1234/attach-descriptor",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 200,
                "body_sha256": sha256_hex(&python_body)
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read_status_only");
    assert_eq!(payload["comparison"], "status_match");
    assert_eq!(payload["body_sha256_match"], Value::Null);
}

#[tokio::test]
async fn shadow_attach_descriptor_compares_missing_session_body() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));
    let expected_body = serde_json::to_vec(&json!({ "detail": "Session not found" })).unwrap();

    let (status, payload) = post_json(
        app,
        "/__shadow/http",
        json!({
            "schema_version": 1,
            "request": {
                "method": "GET",
                "path": "/sessions/missing/attach-descriptor",
                "query_string": "",
                "headers": {}
            },
            "python_response": {
                "status": 404,
                "body_sha256": sha256_hex(&expected_body)
            }
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["support_status"], "implemented_read");
    assert_eq!(payload["comparison"], "match");
    assert_eq!(payload["body_sha256_match"], true);
}

#[tokio::test]
async fn fixture_core_spawn_endpoint_inherits_parent_fields() {
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let parent_dir = unique_temp_path();
    fs::create_dir_all(&parent_dir).unwrap();
    fs::write(
        &state_file,
        json!({
            "sessions": [
                {
                    "id": "parentfixture",
                    "name": "claude-parentfixture",
                    "working_dir": parent_dir.display().to_string(),
                    "tmux_session": "claude-parentfixture",
                    "node": "primary",
                    "provider": "claude",
                    "log_file": "/tmp/parentfixture.log",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00",
                    "last_activity": "2026-06-01T00:01:00"
                }
            ],
            "agent_registrations": [
                {
                    "role": "parent-alias",
                    "session_id": "parentfixture"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        rust_core: RustCoreConfig {
            fixture_writes_enabled: true,
            log_dir: Some(log_dir.display().to_string()),
            ..RustCoreConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/spawn",
        json!({
            "id": "trackedchildfixture",
            "parent_session_id": "parentfixture",
            "prompt": "tracked child fixture prompt",
            "name": "tracked-child-fixture",
            "track_seconds": 300
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        payload,
        json!({ "detail": "Rust core spawn does not support track_seconds yet" })
    );
    let (status, _payload) = get_json(app.clone(), "/sessions/trackedchildfixture").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/spawn",
        json!({
            "id": "childfixture",
            "parent_session_id": "parent-alias",
            "prompt": "child fixture prompt",
            "name": "child-fixture"
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["session_id"], "childfixture");
    assert_eq!(payload["friendly_name"], "child-fixture");
    assert_eq!(payload["parent_session_id"], "parentfixture");
    assert_eq!(payload["working_dir"], parent_dir.display().to_string());
    assert_eq!(payload["node"], "primary");
    assert_eq!(payload["provider"], "claude");

    let (status, payload) = get_json(app, "/sessions/childfixture").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["parent_session_id"], "parentfixture");
    assert_eq!(payload["working_dir"], parent_dir.display().to_string());
}

/// sm#2625: a child of the parent's provider starts with the parent's
/// context monitor (alerts the parent sent itself go to the child) and its
/// per-agent handoff policy; a child of another provider does not.
#[tokio::test]
async fn fixture_core_spawn_inherits_context_management_for_the_same_provider() {
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let parent_dir = unique_temp_path();
    fs::create_dir_all(&parent_dir).unwrap();
    let handoff =
        json!({"enabled": true, "threshold_percent": 55.0, "set_at": "2026-06-01T00:00:00Z"});
    fs::write(
        &state_file,
        json!({"sessions": [{
            "id": "ctxparent", "name": "claude-ctxparent",
            "working_dir": parent_dir.display().to_string(),
            "tmux_session": "claude-ctxparent", "node": "primary", "provider": "claude",
            "log_file": "/tmp/ctxparent.log", "status": "running",
            "created_at": "2026-06-01T00:00:00", "last_activity": "2026-06-01T00:01:00",
            "context_monitor_enabled": true, "context_monitor_notify": "ctxparent",
            "context_monitor_threshold_percentages": [60, 80],
            "context_warning_sent": true,
            "handoff_policy_override": handoff,
        }]})
        .to_string(),
    )
    .unwrap();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        rust_core: RustCoreConfig {
            fixture_writes_enabled: true,
            log_dir: Some(log_dir.display().to_string()),
            ..RustCoreConfig::default()
        },
        ..AppConfig::default()
    }));
    for (id, provider) in [("ctxclaude", "claude"), ("ctxcodex", "codex")] {
        let (status, payload) = post_json(
            app.clone(),
            "/sessions/spawn",
            json!({"id": id, "parent_session_id": "ctxparent", "prompt": "work",
                "provider": provider}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{payload}");
    }
    let stored: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let find = |id: &str| {
        stored["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|session| session["id"] == id)
            .unwrap()
            .clone()
    };
    let same = find("ctxclaude");
    assert_eq!(same["context_monitor_enabled"], true, "{same}");
    assert_eq!(same["context_monitor_notify"], "ctxclaude", "{same}");
    assert_eq!(
        same["context_monitor_threshold_percentages"],
        json!([60, 80])
    );
    assert_ne!(same["context_warning_sent"], true, "{same}");
    assert_eq!(same["handoff_policy_override"], handoff);
    let other = find("ctxcodex");
    assert_ne!(other["context_monitor_enabled"], true, "{other}");
    assert!(other["handoff_policy_override"].is_null(), "{other}");
}

#[tokio::test]
async fn fixture_core_spawn_auto_arms_em_stop_notify_for_retained_children() {
    let state_file = write_completion_fixture();
    let log_dir = unique_temp_path();
    let queue_db_path = queue_db_path_for_state_file(&state_file);
    let mut config = config_with_state_file_and_queue(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    config.rust_core.log_dir = Some(log_dir.display().to_string());
    let app = router(AppState::new(config));

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/spawn",
        json!({
            "id": "spawnchild",
            "parent_session_id": "em001",
            "prompt": "spawn child prompt",
            "name": "spawn-child",
            "provider": "claude"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["session_id"], "spawnchild");

    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let stop_notify = state["retained_stop_notify_states"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["session_id"] == "spawnchild")
        .unwrap();
    assert_eq!(stop_notify["sender_session_id"], "em001");
    assert_eq!(stop_notify["sender_name"], "em");
    assert_eq!(stop_notify["delay_seconds"], 8);
    let queue_conn = Connection::open(&queue_db_path).unwrap();
    let db_stop_notify: (String, String, i64) = queue_conn
        .query_row(
            "SELECT sender_session_id, sender_name, delay_seconds FROM rust_stop_notify_states WHERE session_id = 'spawnchild'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(db_stop_notify, ("em001".to_owned(), "em".to_owned(), 8));

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/spawn",
        json!({
            "id": "spawnfork",
            "parent_session_id": "em001",
            "prompt": "spawn codex fork prompt",
            "name": "spawn-fork",
            "provider": "codex-fork"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["session_id"], "spawnfork");

    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    assert!(state["retained_stop_notify_states"]
        .as_array()
        .unwrap()
        .iter()
        .all(|entry| entry["session_id"] != "spawnfork"));
}

#[tokio::test]
async fn fixture_core_writes_preserve_concurrent_session_updates() {
    let state_file = unique_temp_path();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        rust_core: RustCoreConfig {
            fixture_writes_enabled: true,
            log_dir: Some(unique_temp_path().display().to_string()),
            ..RustCoreConfig::default()
        },
        ..AppConfig::default()
    }));

    let first = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "rustcore1",
            "name": "rust-core-1",
            "working_dir": "/repo",
            "provider": "claude"
        }),
    );
    let second = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "rustcore2",
            "name": "rust-core-2",
            "working_dir": "/repo",
            "provider": "claude"
        }),
    );

    let ((status1, _payload1), (status2, _payload2)) = join(first, second).await;
    assert_eq!(status1, StatusCode::OK);
    assert_eq!(status2, StatusCode::OK);

    let (status, payload) = get_json(app, "/sessions").await;
    assert_eq!(status, StatusCode::OK);
    let mut ids = payload["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|session| session["id"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    ids.sort();
    assert_eq!(ids, vec!["rustcore1", "rustcore2"]);
}

#[tokio::test]
async fn fixture_core_logs_do_not_collide_for_sanitized_session_ids() {
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        rust_core: RustCoreConfig {
            fixture_writes_enabled: true,
            log_dir: Some(log_dir.display().to_string()),
            ..RustCoreConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, _first) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "ab",
            "name": "rust-core-ab",
            "initial_message": "first prompt only"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _second) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "a/b",
            "name": "rust-core-slash",
            "initial_message": "second prompt only"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let log_files = state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|session| session["log_file"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(log_files.len(), 2);
    assert_ne!(log_files[0], log_files[1]);

    let (status, payload) = get_json(app, "/sessions/ab/output?lines=10").await;
    assert_eq!(status, StatusCode::OK);
    let output = payload["output"].as_str().unwrap();
    assert!(output.contains("first prompt only"));
    assert!(!output.contains("second prompt only"));
}

#[tokio::test]
async fn runtime_core_lifecycle_uses_tmux_backend_when_enabled() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let queue_db_path = queue_db_path_for_state_file(&state_file);
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
        ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db_path_for_state_file(&state_file)
                .display()
                .to_string(),
        },
        rust_core: RustCoreConfig {
            runtime_enabled: true,
            log_dir: Some(log_dir.display().to_string()),
            tmux_socket_name: Some(tmux_socket.clone()),
            runtime_command: Some(
                r#"/bin/sh -lc 'printf ">"; while IFS= read -r line; do printf "\nargv:%s\nids:%s:%s:%s\nruntime:%s\n>" "$*" "$SESSION_MANAGER_ID" "$CLAUDE_SESSION_MANAGER_ID" "$ENABLE_TOOL_SEARCH" "$line"; done' runtime-sh"#
                    .to_owned(),
            ),
            runtime_prompt_mode: Some("stdin".to_owned()),
            runtime_start_settle_ms: Some(100),
            send_keys_settle_ms: Some(10.0),
            send_keys_settle_max_ms: Some(50.0),
            send_keys_max_chunk_chars: Some(128),
            ..RustCoreConfig::default()
        },
        ..AppConfig::default()
    };
    let app = router(AppState::new(config.clone()));

    let (status, payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "runtimecore",
            "name": "runtime-core",
            "working_dir": working_dir.display().to_string(),
            "provider": "claude",
            "initial_message": "initial runtime prompt"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], "runtimecore");
    assert_eq!(payload["status"], "running");
    assert_eq!(payload["tmux_socket_name"], tmux_socket);
    assert!(payload.get("session_credential_sha256").is_none());
    let created_state: Value =
        serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let created_credential_hash = created_state["sessions"][0]["session_credential_sha256"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(created_credential_hash.len(), 64);
    assert_eq!(
        created_state["session_runtime_launches"][0]["status"],
        "applied"
    );
    assert_eq!(
        created_state["session_runtime_launches"][0]["credential_sha256"],
        created_credential_hash
    );
    assert!(!fs::read_to_string(&state_file)
        .unwrap()
        .contains("SM_SESSION_CREDENTIAL"));
    let tmux_session = payload["tmux_session"].as_str().unwrap().to_owned();

    let payload =
        wait_for_output_contains(app.clone(), "runtimecore", "runtime:initial runtime prompt")
            .await;
    assert_eq!(payload["session_id"], "runtimecore");
    let (status, rendered) = get_json(
        app.clone(),
        "/sessions/runtimecore/output?lines=5&rendered=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rendered = rendered["output"].as_str().unwrap();
    assert!(rendered.contains("runtime:initial runtime prompt"));
    assert!(rendered.lines().count() <= 5);
    assert!(!rendered.contains('\u{1b}'));
    wait_for_output_contains(
        app.clone(),
        "runtimecore",
        "ids:runtimecore:runtimecore:false",
    )
    .await;

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/runtimecore/input",
        json!({
            "text": "second runtime message",
            "delivery_mode": "sequential"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["delivered"], true);

    wait_for_output_contains(app.clone(), "runtimecore", "runtime:second runtime message").await;
    let queue_conn = Connection::open(&queue_db_path).unwrap();
    let delivered_at: Option<String> = queue_conn
        .query_row(
            "SELECT delivered_at FROM message_queue WHERE target_session_id = 'runtimecore' AND text = 'second runtime message'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(delivered_at.is_some());

    let long_runtime_message = format!("{}chunked-runtime-tail", "x".repeat(500));
    let (status, payload) = post_json(
        app.clone(),
        "/sessions/runtimecore/input",
        json!({
            "text": long_runtime_message,
            "delivery_mode": "sequential"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["delivered"], true);
    wait_for_output_contains(app.clone(), "runtimecore", "chunked-runtime-tail").await;

    assert!(tmux_enter_copy_mode(&tmux_socket, &tmux_session));
    assert_eq!(tmux_pane_in_mode(&tmux_socket, &tmux_session), Some(1));
    let (status, payload) = post_json(
        app.clone(),
        "/sessions/runtimecore/input",
        json!({
            "text": "copy mode runtime message",
            "delivery_mode": "sequential"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["delivered"], true);
    wait_for_output_contains(
        app.clone(),
        "runtimecore",
        "runtime:copy mode runtime message",
    )
    .await;

    let (status, payload) = post_json(app.clone(), "/sessions/runtimecore/retire", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "retired");

    let (status, payload) = get_json(app.clone(), "/sessions/runtimecore").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "stopped");
    assert!(!tmux_session_exists(&tmux_socket, &tmux_session));

    let (status, payload) =
        post_json(app.clone(), "/sessions/runtimecore/restore", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], "runtimecore");
    assert_eq!(payload["status"], "running");
    assert_eq!(payload["completion_status"], Value::Null);
    assert!(payload.get("session_credential_sha256").is_none());
    let restored_state: Value =
        serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let restored_credential_hash = restored_state["sessions"][0]["session_credential_sha256"]
        .as_str()
        .unwrap();
    assert_eq!(restored_credential_hash.len(), 64);
    assert_ne!(restored_credential_hash, created_credential_hash);
    assert!(tmux_session_exists(&tmux_socket, &tmux_session));

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/runtimecore/input",
        json!({
            "text": "restored runtime message",
            "delivery_mode": "sequential"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["delivered"], true);
    wait_for_output_contains(
        app.clone(),
        "runtimecore",
        "runtime:restored runtime message",
    )
    .await;

    let mut interrupted_state: Value =
        serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let launches = interrupted_state["session_runtime_launches"]
        .as_array_mut()
        .unwrap();
    assert_eq!(launches.len(), 2);
    launches[1]["status"] = json!("launching");
    launches[1]["updated_at"] = json!("2026-08-11T00:00:00Z");
    interrupted_state["sessions"][0]["provider_resume_id"] = json!("runtime-thread-1");
    interrupted_state["sessions"][0]["completion_status"] = json!("completed");
    interrupted_state["sessions"][0]["completion_message"] = json!("stale completion");
    interrupted_state["sessions"][0]["completed_at"] = json!("2026-08-11T00:00:00Z");
    interrupted_state["sessions"][0]["agent_task_completed_at"] = json!("2026-08-11T00:00:00Z");
    fs::write(
        &state_file,
        serde_json::to_vec_pretty(&interrupted_state).unwrap(),
    )
    .unwrap();
    drop(app);

    let recovered_app = router(AppState::new(config.clone()));
    let recovered_state: Value =
        serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let recovered_hash = recovered_state["sessions"][0]["session_credential_sha256"]
        .as_str()
        .unwrap();
    assert_ne!(recovered_hash, restored_credential_hash);
    assert_eq!(
        recovered_state["session_runtime_launches"][1]["status"],
        "applied"
    );
    assert_eq!(
        recovered_state["session_runtime_launches"][1]["credential_sha256"],
        recovered_hash
    );
    assert_eq!(
        recovered_state["sessions"][0]["completion_status"],
        Value::Null
    );
    assert_eq!(
        recovered_state["sessions"][0]["completion_message"],
        Value::Null
    );
    assert_eq!(recovered_state["sessions"][0]["completed_at"], Value::Null);
    assert_eq!(
        recovered_state["sessions"][0]["agent_task_completed_at"],
        Value::Null
    );
    assert!(tmux_session_exists(&tmux_socket, &tmux_session));
    let (status, payload) = post_json(
        recovered_app.clone(),
        "/sessions/runtimecore/input",
        json!({
            "text": "recovered launch message",
            "delivery_mode": "sequential"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["delivered"], true);
    wait_for_output_contains(
        recovered_app.clone(),
        "runtimecore",
        "runtime:recovered launch message",
    )
    .await;

    let hash_before_rotation = recovered_hash.to_owned();
    let (status, rotation) = post_json_with_headers_and_peer(
        recovered_app.clone(),
        "/sessions/runtimecore/credential-rotation",
        json!({}),
        &[("host", "127.0.0.1")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(rotation["status"], "waiting_idle");
    let waiting_state: Value =
        serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    assert_eq!(
        waiting_state["sessions"][0]["session_credential_sha256"],
        hash_before_rotation
    );

    let (status, payload) = post_json(
        recovered_app.clone(),
        "/hooks/claude",
        json!({
            "hook_event_name": "Stop",
            "session_manager_id": "runtimecore"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload, json!({ "status": "ok" }));
    let deadline = Instant::now() + Duration::from_secs(5);
    let rotated_state = loop {
        let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
        if state["session_credential_rotations"][0]["status"] == "applied" {
            break state;
        }
        assert!(
            Instant::now() < deadline,
            "credential rotation did not apply"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let rotated_hash = rotated_state["sessions"][0]["session_credential_sha256"]
        .as_str()
        .unwrap();
    assert_ne!(rotated_hash, hash_before_rotation);
    assert_eq!(
        rotated_state["session_runtime_launches"][2]["operation_kind"],
        "recredential"
    );
    assert_eq!(
        rotated_state["session_runtime_launches"][2]["status"],
        "applied"
    );
    assert_eq!(
        rotated_state["session_runtime_launches"][2]["credential_rotation_id"],
        rotation["id"]
    );
    assert_eq!(
        rotated_state["session_credential_rotations"][0]["runtime_launch_id"],
        rotated_state["session_runtime_launches"][2]["id"]
    );
    let (status, repeated_rotation) = post_json_with_headers_and_peer(
        recovered_app.clone(),
        "/sessions/runtimecore/credential-rotation",
        json!({}),
        &[("host", "127.0.0.1")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(repeated_rotation["id"], rotation["id"]);
    let (status, rotations) = json_request_with_headers_and_peer(
        recovered_app.clone(),
        "GET",
        "/session-credential-rotations",
        Value::Null,
        &[("host", "127.0.0.1")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rotations["rotations"][0]["id"], rotation["id"]);
    let (status, _) = json_request_with_headers_and_peer(
        recovered_app.clone(),
        "GET",
        "/session-credential-rotations",
        Value::Null,
        &[("host", "sm.example.com")],
        Some(SocketAddr::from(([203, 0, 113, 10], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let hash_after_rotation = rotated_hash.to_owned();
    let mut interrupted_rotation = rotated_state;
    interrupted_rotation["session_runtime_launches"][2]["status"] = json!("launching");
    interrupted_rotation["session_credential_rotations"][0]["status"] = json!("relaunching");
    interrupted_rotation["session_credential_rotations"][0]["applied_at"] = Value::Null;
    fs::write(
        &state_file,
        serde_json::to_vec_pretty(&interrupted_rotation).unwrap(),
    )
    .unwrap();
    drop(recovered_app);

    let _recovered_rotation_app = router(AppState::new(config));
    let recovered_rotation: Value =
        serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    assert_eq!(
        recovered_rotation["session_runtime_launches"][2]["status"],
        "applied"
    );
    assert_eq!(
        recovered_rotation["session_credential_rotations"][0]["status"],
        "applied"
    );
    assert!(recovered_rotation["session_credential_rotations"][0]["applied_at"].is_string());
    assert_ne!(
        recovered_rotation["sessions"][0]["session_credential_sha256"],
        hash_after_rotation
    );
}

#[tokio::test]
async fn runtime_core_delivers_sm_send_metadata_rows() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let queue_db_path = queue_db_path_for_state_file(&state_file);
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-side-effects-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = runtime_app(&state_file, &log_dir, &tmux_socket);

    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "runtimesmsend",
            "working_dir": working_dir.display().to_string(),
            "provider": "claude",
            "initial_message": "sm send initial"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, payload) = patch_json(
        app.clone(),
        "/sessions/runtimesmsend",
        json!({"friendly_name": "runtime-sm-send"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["friendly_name"], "runtime-sm-send");
    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "runtimesender",
            "name": "runtime-sender",
            "working_dir": working_dir.display().to_string(),
            "provider": "claude",
            "initial_message": "sender initial"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    wait_for_output_contains(app.clone(), "runtimesmsend", "runtime:sm send initial").await;

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/runtime-sm-send/input",
        json!({
            "text": "ordinary sm send metadata delivered",
            "sender_session_id": "runtimesender",
            "delivery_mode": "sequential",
            "from_sm_send": true,
            "timeout_seconds": 60,
            "notify_on_stop": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["delivered"], true);
    assert_eq!(payload["status"], "running");
    wait_for_output_contains(
        app.clone(),
        "runtimesmsend",
        "runtime:ordinary sm send metadata delivered",
    )
    .await;

    let queue_conn = Connection::open(&queue_db_path).unwrap();
    // One message_queue row, in the column order of the SELECT below.
    type PendingRow = (
        String,
        Option<String>,
        Option<String>,
        i64,
        Option<String>,
        i64,
        Option<i64>,
        i64,
        Option<i64>,
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let pending: PendingRow = queue_conn
        .query_row(
            r#"
            SELECT text, sender_session_id, sender_name, from_sm_send, timeout_at,
                   notify_on_delivery, notify_after_seconds, notify_on_stop,
                   remind_soft_threshold, remind_hard_threshold,
                   remind_cancel_on_reply_session_id, parent_session_id,
                   response_relay_source, delivered_at
            FROM message_queue
            WHERE target_session_id = 'runtimesmsend'
              AND text LIKE '%ordinary sm send metadata delivered'
            "#,
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                    row.get(10)?,
                    row.get(11)?,
                    row.get(12)?,
                    row.get(13)?,
                ))
            },
        )
        .unwrap();
    let timeout_at = pending.4.clone();
    assert!(timeout_at.is_some());
    assert_eq!(
        pending.0,
        "[Input from: runtime-sender (runtimes) via sm send]\nordinary sm send metadata delivered"
    );
    assert_eq!(pending.1.as_deref(), Some("runtimesender"));
    assert_eq!(pending.2.as_deref(), Some("runtime-sender"));
    assert_eq!(pending.3, 1);
    assert_eq!(pending.4, timeout_at);
    assert_eq!(pending.5, 0);
    assert_eq!(pending.6, None);
    assert_eq!(pending.7, 0);
    assert_eq!(pending.8, None);
    assert_eq!(pending.9, None);
    assert_eq!(pending.10, None);
    assert_eq!(pending.11, None);
    assert_eq!(pending.12.as_deref(), Some("sm-send"));
    assert!(pending.13.is_some());
}

#[tokio::test]
async fn runtime_core_stamps_sm_send_delivered_after_queueing() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let queue_db_path = queue_db_path_for_state_file(&state_file);
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-queued-stamp-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = runtime_app(&state_file, &log_dir, &tmux_socket);

    for (id, name) in [
        ("stamprecv", "stamp-recipient"),
        ("stampsend", "stamp-sender"),
    ] {
        let (status, _payload) = post_json(
            app.clone(),
            "/sessions",
            json!({
                "id": id,
                "name": name,
                "working_dir": working_dir.display().to_string(),
                "provider": "claude",
                "initial_message": format!("{id} initial")
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    wait_for_output_contains(app.clone(), "stamprecv", "runtime:stamprecv initial").await;

    // A message `sm send` queued 17m20s ago that has not reached the
    // recipient yet, followed by a fresh one that drains it.
    let sent_at = time::OffsetDateTime::now_utc() - time::Duration::seconds(17 * 60 + 20);
    let sent_at_text = sent_at
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let sent_clock = sent_at
        .format(time::macros::format_description!(
            "[hour]:[minute]:[second]"
        ))
        .unwrap();
    Connection::open(&queue_db_path)
        .unwrap()
        .execute(
            r#"
            INSERT INTO message_queue
                (id, target_session_id, sender_session_id, sender_name, text,
                 delivery_mode, from_sm_send, queued_at, response_relay_source)
            VALUES ('stale-claim', 'stamprecv', 'stampsend', 'stamp-sender', ?1,
                    'sequential', 1, ?2, 'sm-send')
            "#,
            rusqlite::params![
                "[Input from: stamp-sender (stampsen) via sm send]\nI am the seated orchestrator",
                sent_at_text
            ],
        )
        .unwrap();
    let (status, payload) = post_json(
        app.clone(),
        "/sessions/stamprecv/input",
        json!({
            "text": "fresh message",
            "sender_session_id": "stampsend",
            "delivery_mode": "sequential",
            "from_sm_send": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["delivered"], true);
    let payload = wait_for_output_contains(app.clone(), "stamprecv", "runtime:fresh message").await;

    // The pane wraps long lines, so compare with all whitespace removed.
    let compact = |text: &str| text.split_whitespace().collect::<String>();
    let output = compact(payload["output"].as_str().unwrap());
    let stamped = compact(&format!(
        "runtime:[Input from: stamp-sender (stampsen) via sm send \u{b7} sent {sent_clock} UTC, \
         delivered 17m later; sender state may have changed since]"
    ));
    assert!(output.contains(&stamped), "{output}");
    assert!(output.contains(&compact("runtime:I am the seated orchestrator")));
    // The fresh message went out as soon as it was sent, so it is not stamped.
    assert!(output.contains(&compact(
        "runtime:[Input from: stamp-sender (stampsen) via sm send]"
    )));
    assert!(output.contains(&compact("runtime:fresh message")));
    // The queue keeps the text as sent; only the delivered copy is stamped.
    let stored: String = Connection::open(&queue_db_path)
        .unwrap()
        .query_row(
            "SELECT text FROM message_queue WHERE id = 'stale-claim' AND delivered_at IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        stored,
        "[Input from: stamp-sender (stampsen) via sm send]\nI am the seated orchestrator"
    );
}

#[tokio::test]
async fn runtime_core_input_batch_delivers_to_multiple_sessions() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-input-batch-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = runtime_app(&state_file, &log_dir, &tmux_socket);

    for (id, prompt) in [
        ("runtimebatcha", "runtime batch a initial"),
        ("runtimebatchb", "runtime batch b initial"),
    ] {
        let (status, payload) = post_json(
            app.clone(),
            "/sessions",
            json!({
                "id": id,
                "working_dir": working_dir.display().to_string(),
                "provider": "claude",
                "initial_message": prompt
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["id"], id);
        wait_for_output_contains(app.clone(), id, &format!("runtime:{prompt}")).await;
    }

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/input-batch",
        json!({
            "recipients": ["runtimebatcha,runtimebatchb", "missingruntimebatch"],
            "text": "runtime batch payload",
            "delivery_mode": "sequential"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["requested_count"], 3);
    assert_eq!(payload["success_count"], 2);
    assert_eq!(payload["failure_count"], 1);
    let results = payload["results"].as_array().unwrap();
    assert_eq!(results[0]["identifier"], "runtimebatcha");
    assert_eq!(results[0]["status"], "delivered");
    assert_eq!(results[0]["delivery_kind"], "session");
    assert_eq!(results[1]["identifier"], "runtimebatchb");
    assert_eq!(results[1]["status"], "delivered");
    assert_eq!(results[2]["identifier"], "missingruntimebatch");
    assert_eq!(results[2]["status"], "failed");
    assert_eq!(
        results[2]["detail"],
        "Session 'missingruntimebatch' not found"
    );
    wait_for_output_contains(
        app.clone(),
        "runtimebatcha",
        "runtime:runtime batch payload",
    )
    .await;
    wait_for_output_contains(app, "runtimebatchb", "runtime:runtime batch payload").await;
}

#[tokio::test]
async fn runtime_core_materializes_send_delivery_side_effects() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let queue_db_path = queue_db_path_for_state_file(&state_file);
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-side-effects-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = runtime_app(&state_file, &log_dir, &tmux_socket);

    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "runtimeem",
            "working_dir": working_dir.display().to_string(),
            "provider": "claude",
            "initial_message": "em side effect initial"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "runtimechild",
            "working_dir": working_dir.display().to_string(),
            "provider": "claude",
            "parent_session_id": "runtimeem",
            "initial_message": "child side effect initial"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let mut raw_state: Value =
        serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let em = raw_state["sessions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|session| session["id"] == "runtimeem")
        .unwrap();
    em["is_em"] = Value::Bool(true);
    em["friendly_name"] = Value::String("runtime-em".to_owned());
    fs::write(
        &state_file,
        serde_json::to_string_pretty(&raw_state).unwrap(),
    )
    .unwrap();
    wait_for_output_contains(
        app.clone(),
        "runtimechild",
        "runtime:child side effect initial",
    )
    .await;

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/runtimechild/input",
        json!({
            "text": "side effect delivery should be materialized",
            "delivery_mode": "sequential",
            "sender_session_id": "runtimeem",
            "from_sm_send": true,
            "notify_on_delivery": true,
            "notify_after_seconds": 1,
            "notify_on_stop": true,
            "remind_soft_threshold": 30,
            "remind_hard_threshold": 45,
            "remind_cancel_on_reply_session_id": "runtimeem",
            "parent_session_id": "runtimeem"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["delivered"], true);
    wait_for_output_contains(
        app.clone(),
        "runtimechild",
        "runtime:side effect delivery should be materialized",
    )
    .await;
    wait_for_output_contains(
        app.clone(),
        "runtimeem",
        "[sm] Message delivered to runtimechild",
    )
    .await;

    let queue_conn = Connection::open(&queue_db_path).unwrap();
    let original: (
        Option<String>,
        i64,
        Option<i64>,
        i64,
        Option<i64>,
        Option<String>,
    ) = queue_conn
        .query_row(
            r#"
                SELECT delivered_at, notify_on_delivery, notify_after_seconds,
                       notify_on_stop, remind_soft_threshold, parent_session_id
                FROM message_queue
                WHERE target_session_id = 'runtimechild'
                  AND COALESCE(message_category, '') != 'native_rename'
                "#,
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .unwrap();
    assert!(original.0.is_some());
    assert_eq!(original.1, 1);
    assert_eq!(original.2, Some(1));
    assert_eq!(original.3, 1);
    assert_eq!(original.4, Some(30));
    assert_eq!(original.5.as_deref(), Some("runtimeem"));

    let delivery_notification_count: i64 = queue_conn
        .query_row(
            "SELECT COUNT(*) FROM message_queue WHERE target_session_id = 'runtimeem' AND text LIKE '[sm] Message delivered%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(delivery_notification_count, 1);

    tokio::time::sleep(Duration::from_millis(1200)).await;
    wait_for_output_contains(
        app.clone(),
        "runtimeem",
        "[sm] Reminder: 1s since your message to runtimechild was delivered",
    )
    .await;
    let followup_count: i64 = queue_conn
        .query_row(
            "SELECT COUNT(*) FROM message_queue WHERE target_session_id = 'runtimeem' AND text LIKE '[sm] Reminder: 1s since%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(followup_count, 1);

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/runtimechild/input",
        json!({
            "text": "stale sender still reaches target",
            "delivery_mode": "sequential",
            "sender_session_id": "missing-runtime-sender",
            "from_sm_send": true,
            "notify_on_delivery": true,
            "notify_after_seconds": 1,
            "notify_on_stop": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["delivered"], true);
    wait_for_output_contains(
        app.clone(),
        "runtimechild",
        "runtime:stale sender still reaches target",
    )
    .await;
    let stale_sender_row: (Option<String>, i64, Option<i64>, i64) = queue_conn
        .query_row(
            r#"
            SELECT sender_session_id, notify_on_delivery, notify_after_seconds, notify_on_stop
            FROM message_queue
            WHERE target_session_id = 'runtimechild'
              AND text = 'stale sender still reaches target'
            "#,
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(stale_sender_row, (None, 0, None, 0));
    let stale_sender_notification_count: i64 = queue_conn
        .query_row(
            "SELECT COUNT(*) FROM message_queue WHERE target_session_id = 'missing-runtime-sender'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stale_sender_notification_count, 0);

    let remind: (i64, i64, Option<String>, i64) = queue_conn
        .query_row(
            "SELECT soft_threshold_seconds, hard_threshold_seconds, cancel_on_reply_session_id, is_active FROM remind_registrations WHERE target_session_id = 'runtimechild'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(remind, (30, 45, Some("runtimeem".to_owned()), 1));
    let parent_wake: (String, i64, i64) = queue_conn
        .query_row(
            "SELECT parent_session_id, period_seconds, is_active FROM parent_wake_registrations WHERE child_session_id = 'runtimechild'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(parent_wake, ("runtimeem".to_owned(), 600, 1));
    let stop_notify: (String, String, i64) = queue_conn
        .query_row(
            "SELECT sender_session_id, sender_name, delay_seconds FROM rust_stop_notify_states WHERE session_id = 'runtimechild'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        stop_notify,
        ("runtimeem".to_owned(), "runtime-em".to_owned(), 0)
    );

    let raw_state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    assert_eq!(
        raw_state["retained_stop_notify_states"][0]["sender_session_id"],
        "runtimeem"
    );
    assert_eq!(
        raw_state["retained_remind_registrations"][0]["target_session_id"],
        "runtimechild"
    );
    assert_eq!(
        raw_state["retained_parent_wake_registrations"][0]["parent_session_id"],
        "runtimeem"
    );
}

#[tokio::test]
async fn runtime_core_retire_delivers_stop_notify_side_effects() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let queue_db_path = queue_db_path_for_state_file(&state_file);
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-stop-notify-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = runtime_app(&state_file, &log_dir, &tmux_socket);

    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "runtimestopem",
            "name": "runtime-stop-em",
            "working_dir": working_dir.display().to_string(),
            "provider": "claude",
            "initial_message": "stop em initial"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "runtimestopchild",
            "name": "runtime-stop-child",
            "working_dir": working_dir.display().to_string(),
            "provider": "claude",
            "parent_session_id": "runtimestopem",
            "initial_message": "stop child initial"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let mut raw_state: Value =
        serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let em = raw_state["sessions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|session| session["id"] == "runtimestopem")
        .unwrap();
    em["is_em"] = Value::Bool(true);
    fs::write(
        &state_file,
        serde_json::to_string_pretty(&raw_state).unwrap(),
    )
    .unwrap();
    wait_for_output_contains(
        app.clone(),
        "runtimestopchild",
        "runtime:stop child initial",
    )
    .await;

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/runtimestopchild/notify-on-stop",
        json!({
            "sender_session_id": "runtimestopem",
            "requester_session_id": "runtimestopem",
            "delay_seconds": 0
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "ok");

    let (status, payload) =
        post_json(app.clone(), "/sessions/runtimestopchild/retire", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "retired");
    wait_for_output_contains(
        app.clone(),
        "runtimestopem",
        "[sm] runtime-stop-child (runtimes) completed (Stop hook fired)",
    )
    .await;

    let queue_conn = Connection::open(&queue_db_path).unwrap();
    let notification: (i64, String, String) = queue_conn
        .query_row(
            r#"
            SELECT delivered_at IS NOT NULL, delivery_mode, COALESCE(message_category, '')
            FROM message_queue
            WHERE target_session_id = 'runtimestopem'
              AND text LIKE '[sm] runtime-stop-child%'
            "#,
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        notification,
        (1, "important".to_owned(), "stop_notify".to_owned())
    );
    let remaining_stop_notify_count: i64 = queue_conn
        .query_row(
            "SELECT COUNT(*) FROM rust_stop_notify_states WHERE session_id = 'runtimestopchild'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining_stop_notify_count, 0);
    let raw_state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    assert!(raw_state["retained_stop_notify_states"]
        .as_array()
        .unwrap()
        .iter()
        .all(|entry| entry["session_id"] != "runtimestopchild"));

    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "runtimegoneem",
            "name": "runtime-gone-em",
            "working_dir": working_dir.display().to_string(),
            "provider": "claude",
            "initial_message": "gone em initial"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "runtimeghostchild",
            "name": "runtime-ghost-child",
            "working_dir": working_dir.display().to_string(),
            "provider": "claude",
            "parent_session_id": "runtimegoneem",
            "initial_message": "ghost child initial"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let mut raw_state: Value =
        serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let sessions = raw_state["sessions"].as_array_mut().unwrap();
    let gone_em = sessions
        .iter_mut()
        .find(|session| session["id"] == "runtimegoneem")
        .unwrap();
    gone_em["is_em"] = Value::Bool(true);
    fs::write(
        &state_file,
        serde_json::to_string_pretty(&raw_state).unwrap(),
    )
    .unwrap();
    let (status, payload) = post_json(
        app.clone(),
        "/sessions/runtimeghostchild/notify-on-stop",
        json!({
            "sender_session_id": "runtimegoneem",
            "requester_session_id": "runtimegoneem",
            "delay_seconds": 0
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "ok");

    let mut raw_state: Value =
        serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    raw_state["sessions"]
        .as_array_mut()
        .unwrap()
        .retain(|session| session["id"] != "runtimegoneem");
    fs::write(
        &state_file,
        serde_json::to_string_pretty(&raw_state).unwrap(),
    )
    .unwrap();

    let (status, payload) =
        post_json(app.clone(), "/sessions/runtimeghostchild/retire", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "retired");
    let stale_sender_notification_count: i64 = queue_conn
        .query_row(
            "SELECT COUNT(*) FROM message_queue WHERE target_session_id = 'runtimegoneem' AND COALESCE(message_category, '') != 'native_rename'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stale_sender_notification_count, 0);
    let remaining_ghost_stop_notify_count: i64 = queue_conn
        .query_row(
            "SELECT COUNT(*) FROM rust_stop_notify_states WHERE session_id = 'runtimeghostchild'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining_ghost_stop_notify_count, 0);
}

#[tokio::test]
async fn runtime_core_task_complete_wakes_parent_runtime() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let queue_db_path = queue_db_path_for_state_file(&state_file);
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-task-complete-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = runtime_app(&state_file, &log_dir, &tmux_socket);

    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "runtimetaskparent",
            "name": "runtime-task-parent",
            "working_dir": working_dir.display().to_string(),
            "provider": "claude",
            "initial_message": "task parent initial"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "runtimetaskchild",
            "name": "runtime-task-child",
            "working_dir": working_dir.display().to_string(),
            "provider": "claude",
            "parent_session_id": "runtimetaskparent",
            "initial_message": "task child initial"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    wait_for_output_contains(
        app.clone(),
        "runtimetaskchild",
        "runtime:task child initial",
    )
    .await;
    let mut raw_state: Value =
        serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    raw_state["sessions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|session| session["id"] == "runtimetaskparent")
        .unwrap()["agent_task_completed_at"] = json!("2026-06-09T00:01:00Z");
    fs::write(
        &state_file,
        serde_json::to_string_pretty(&raw_state).unwrap(),
    )
    .unwrap();

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/runtimetaskchild/task-complete",
        json!({ "requester_session_id": "runtimetaskchild" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "completed");
    assert_eq!(payload["em_notified"], true);

    let notification =
        "[sm task-complete] agent runtimetaskchild(runtime-task-child) completed its task.";
    wait_for_output_contains(app.clone(), "runtimetaskparent", notification).await;

    let queue_conn = Connection::open(&queue_db_path).unwrap();
    let queued: (i64, String, Option<String>) = queue_conn
        .query_row(
            r#"
            SELECT delivered_at IS NOT NULL, delivery_mode, message_category
            FROM message_queue
            WHERE target_session_id = 'runtimetaskparent'
              AND message_category = 'task_complete'
            "#,
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        queued,
        (1, "important".to_owned(), Some("task_complete".to_owned()))
    );
    let raw_state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let parent = raw_state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "runtimetaskparent")
        .unwrap();
    assert_eq!(parent["agent_task_completed_at"], Value::Null);
    let child = raw_state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "runtimetaskchild")
        .unwrap();
    assert!(child["agent_task_completed_at"].is_string());
    assert_eq!(
        raw_state["retained_pending_messages"][0]["text"],
        notification
    );

    let remote_parent_log = unique_temp_path();
    let child_log = unique_temp_path();
    let remote_state = json!({
        "sessions": [
            {
                "id": "remotetaskparent",
                "name": "remote-task-parent",
                "friendly_name": "remote-parent",
                "working_dir": working_dir.display().to_string(),
                "tmux_session": "remote-task-parent",
                "log_file": remote_parent_log.display().to_string(),
                "status": "running",
                "node": "macbook",
                "created_at": "2026-06-09T00:00:00Z",
                "last_activity": "2026-06-09T00:00:00Z",
                "agent_task_completed_at": "2026-06-09T00:01:00Z"
            },
            {
                "id": "remotetaskchild",
                "name": "remote-task-child",
                "friendly_name": "remote-child",
                "working_dir": working_dir.display().to_string(),
                "tmux_session": "remote-task-child",
                "log_file": child_log.display().to_string(),
                "status": "running",
                "node": "primary",
                "parent_session_id": "remotetaskparent",
                "created_at": "2026-06-09T00:00:00Z",
                "last_activity": "2026-06-09T00:00:00Z"
            }
        ],
        "retained_pending_messages": [],
        "retained_remind_registrations": [],
        "retained_parent_wake_registrations": [],
        "retained_stop_notify_states": []
    });
    fs::write(
        &state_file,
        serde_json::to_string_pretty(&remote_state).unwrap(),
    )
    .unwrap();
    let (status, payload) = post_json(
        app.clone(),
        "/sessions/remotetaskchild/task-complete",
        json!({ "requester_session_id": "remotetaskchild" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "completed");
    assert_eq!(payload["em_notified"], true);
    let remote_queued: (i64, String, Option<String>) = queue_conn
        .query_row(
            r#"
            SELECT delivered_at IS NOT NULL, delivery_mode, message_category
            FROM message_queue
            WHERE target_session_id = 'remotetaskparent'
              AND message_category = 'task_complete'
            "#,
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        remote_queued,
        (0, "important".to_owned(), Some("task_complete".to_owned()))
    );
    let remote_raw_state: Value =
        serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let remote_parent = remote_raw_state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "remotetaskparent")
        .unwrap();
    assert!(remote_parent["agent_task_completed_at"].is_string());

    let missing_parent_child_log = unique_temp_path();
    let missing_parent_state = json!({
        "sessions": [
            {
                "id": "missingparentchild",
                "name": "missing-parent-child",
                "friendly_name": "missing-parent-child",
                "working_dir": working_dir.display().to_string(),
                "tmux_session": "missing-parent-child",
                "log_file": missing_parent_child_log.display().to_string(),
                "status": "running",
                "node": "primary",
                "parent_session_id": "deletedparent",
                "created_at": "2026-06-09T00:00:00Z",
                "last_activity": "2026-06-09T00:00:00Z"
            }
        ],
        "retained_pending_messages": [],
        "retained_remind_registrations": [],
        "retained_parent_wake_registrations": [],
        "retained_stop_notify_states": []
    });
    fs::write(
        &state_file,
        serde_json::to_string_pretty(&missing_parent_state).unwrap(),
    )
    .unwrap();
    let (status, payload) = post_json(
        app.clone(),
        "/sessions/missingparentchild/task-complete",
        json!({ "requester_session_id": "missingparentchild" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "completed");
    assert_eq!(payload["em_notified"], true);
    let missing_parent_queued: (i64, String, Option<String>) = queue_conn
        .query_row(
            r#"
            SELECT delivered_at IS NOT NULL, delivery_mode, message_category
            FROM message_queue
            WHERE target_session_id = 'deletedparent'
              AND message_category = 'task_complete'
            "#,
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        missing_parent_queued,
        (0, "important".to_owned(), Some("task_complete".to_owned()))
    );
    let missing_parent_raw_state: Value =
        serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let missing_parent_child = missing_parent_raw_state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "missingparentchild")
        .unwrap();
    assert!(missing_parent_child["agent_task_completed_at"].is_string());
}

#[tokio::test]
async fn runtime_core_priority_sends_bypass_sequential_queue_backlog() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let queue_db_path = queue_db_path_for_state_file(&state_file);
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-priority-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = runtime_app(&state_file, &log_dir, &tmux_socket);

    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "runtimepriority",
            "working_dir": working_dir.display().to_string(),
            "provider": "claude",
            "initial_message": "priority initial"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    wait_for_output_contains(app.clone(), "runtimepriority", "runtime:priority initial").await;

    let queue = RetainedQueueStore::new(queue_db_path.clone());
    for index in 0..12 {
        queue
            .enqueue_message(
                "runtimepriority",
                &format!("stale sequential backlog {index}"),
                "sequential",
                None,
            )
            .unwrap();
    }

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/runtimepriority/input",
        json!({
            "text": "sequential after large backlog",
            "delivery_mode": "sequential"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["delivered"], true);
    wait_for_output_contains(
        app.clone(),
        "runtimepriority",
        "runtime:sequential after large backlog",
    )
    .await;

    for index in 0..12 {
        queue
            .enqueue_message(
                "runtimepriority",
                &format!("second stale sequential backlog {index}"),
                "sequential",
                None,
            )
            .unwrap();
    }

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/runtimepriority/input",
        json!({
            "text": "important priority message",
            "delivery_mode": "important"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["delivered"], true);
    wait_for_output_contains(
        app.clone(),
        "runtimepriority",
        "runtime:important priority message",
    )
    .await;

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/runtimepriority/input",
        json!({
            "text": "urgent priority message",
            "delivery_mode": "urgent"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["delivered"], true);
    wait_for_output_contains(app.clone(), "runtimepriority", "urgent priority message").await;

    let queue_conn = Connection::open(&queue_db_path).unwrap();
    let delivered_priority_count: i64 = queue_conn
        .query_row(
            r#"
            SELECT COUNT(*)
            FROM message_queue
            WHERE target_session_id = 'runtimepriority'
                AND text IN (
                    'sequential after large backlog',
                    'important priority message',
                    'urgent priority message'
                )
                AND delivered_at IS NOT NULL
            "#,
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(delivered_priority_count, 3);
    let delivered_backlog_count: i64 = queue_conn
        .query_row(
            r#"
            SELECT COUNT(*)
            FROM message_queue
            WHERE target_session_id = 'runtimepriority'
                AND text LIKE 'second stale sequential backlog%'
                AND delivered_at IS NOT NULL
            "#,
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(delivered_backlog_count, 0);
}

#[tokio::test]
async fn runtime_core_replays_retained_urgent_rows_with_interrupt_semantics() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let queue_db_path = queue_db_path_for_state_file(&state_file);
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-retained-urgent-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = runtime_app(&state_file, &log_dir, &tmux_socket);

    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "runtimeurgentreplay",
            "working_dir": working_dir.display().to_string(),
            "provider": "claude",
            "initial_message": "urgent replay initial"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    wait_for_output_contains(
        app.clone(),
        "runtimeurgentreplay",
        "runtime:urgent replay initial",
    )
    .await;

    let queue = RetainedQueueStore::new(queue_db_path.clone());
    let urgent_id = queue
        .enqueue_message(
            "runtimeurgentreplay",
            "retained urgent replay",
            "urgent",
            None,
        )
        .unwrap();

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/runtimeurgentreplay/input",
        json!({
            "text": "sequential trigger after retained urgent",
            "delivery_mode": "sequential"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["delivered"], true);
    let payload = wait_for_output_contains(
        app.clone(),
        "runtimeurgentreplay",
        "sequential trigger after retained urgent",
    )
    .await;
    let output = payload["output"].as_str().unwrap_or_default();
    assert!(
        output.contains("runtime:\u{2}\u{1b}retained urgent replay"),
        "retained urgent row was not replayed through the interrupt path: {output:?}",
    );
    assert!(queue.message_delivered(&urgent_id).unwrap());
}

#[tokio::test]
async fn runtime_core_handoff_plain_codex_keeps_the_queued_brief() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let socket = format!(
        "sm-codex-handoff-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(socket.clone());
    fs::create_dir_all(&log_dir).unwrap();
    let provider = log_dir.join("fake-codex-handoff");
    let sessions_root = state_file.with_extension("codex-home").join("sessions");
    fs::write(
        &provider,
        format!(
            r#"#!/usr/bin/env python3
import datetime, json, os, pathlib, sys
root = pathlib.Path({sessions_root:?}) / datetime.datetime.now(datetime.timezone.utc).strftime('%Y/%m/%d')
root.mkdir(parents=True, exist_ok=True)
sid = 'thread-' + os.environ['CLAUDE_SESSION_MANAGER_ID']
event = dict(type='session_meta', payload=dict(id=sid, cwd=os.getcwd(),
    timestamp=datetime.datetime.now(datetime.timezone.utc).isoformat()))
(root / ('rollout-' + sid + '.jsonl')).write_text(json.dumps(event) + '\n')
print('› ', end='', flush=True)
for line in sys.stdin:
    print('runtime:' + line.rstrip('\n') + '\n› ', end='', flush=True)
"#,
            sessions_root = sessions_root.display().to_string()
        ),
    )
    .unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o755)).unwrap();
    let app = runtime_app_with_command(
        &state_file,
        &log_dir,
        &socket,
        &provider.display().to_string(),
    );
    let (status, body) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id":"codexhand", "name":"codex-hand", "provider":"codex",
            "working_dir":working_dir.display().to_string()
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["provider_resume_id"], "thread-codexhand");
    let mut state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    state["sessions"][0]["status"] = json!("idle");
    fs::write(&state_file, state.to_string()).unwrap();
    let (status, body) = post_json(app.clone(), "/sessions/codexhand/handoff", json!({
        "requester_session_id":"codexhand", "note":{"kind":"link","value":"https://example.com/next"}
    })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut done = Value::Null;
    for _ in 0..100 {
        let (_, body) = get_json(app.clone(), "/sessions/codexhand").await;
        if body["handoff"]["state"] == "done" {
            done = body;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        done["handoff"]["state"],
        "done",
        "{}",
        fs::read_to_string(&state_file).unwrap()
    );
    let successor = done["handoff"]["successor"]["id"].as_str().unwrap();
    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let launch = state["session_runtime_launches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|launch| launch["session_id"] == successor)
        .unwrap();
    assert_eq!(launch["status"], "applied");
    assert_eq!(launch["force_initial_prompt_stdin"], false);
    assert!(launch["initial_message"].is_null());
    assert_ne!(state["handoff_deferred_sessions"][successor], true);
    wait_for_output_contains(app, successor, "Handoff note: run `sm handoff show`").await;
}

#[tokio::test]
async fn runtime_core_handoff_starts_a_successor_after_the_turn_ends() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-handoff-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket);
    let app = runtime_app_with_structured_claude_provider(
        &state_file,
        &log_dir,
        _tmux_guard.0.as_str(),
        true,
        false,
        false,
    );
    for (id, name, parent) in [
        ("handparent", "hand-parent", Value::Null),
        ("handpred", "hand-pred", json!("handparent")),
    ] {
        let (status, payload) = post_json(
            app.clone(),
            "/sessions",
            json!({
                "id": id,
                "name": name,
                "working_dir": working_dir.display().to_string(),
                "provider": "claude",
                "parent_session_id": parent,
                "model": "opus",
                "reasoning_effort": "high",
                "initial_message": format!("{id} up"),
                "spawn_prompt_source": {"kind":"stdin"}
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{payload}");
        wait_for_output_contains(app.clone(), id, &format!("received:{id} up")).await;
    }
    let hook = |event: &str, at: &str| {
        json!({
            "hook_event_name": event,
            "session_manager_id": "handpred",
            "sm_hook_emitted_at": at
        })
    };
    let (status, _) = post_json(
        app.clone(),
        "/hooks/claude",
        hook("UserPromptSubmit", "2026-08-11T20:00:00.000000Z"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/handpred/handoff",
        json!({"requester_session_id": "handpred", "file_path": "/tmp/HANDOFF.md"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        payload["detail"],
        "sm handoff was updated; rerun sm handoff --path <file>"
    );
    let note = "https://github.com/acme/widgets/pull/9#issuecomment-1";
    let (status, payload) = post_json(
        app.clone(),
        "/sessions/handpred/handoff",
        json!({"requester_session_id": "handpred", "note": {"kind": "link", "value": note}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    assert_eq!(
        payload["message"],
        "Handoff accepted. End your turn now; sm will start your successor when it ends and retire this session."
    );

    // Mid-turn: nothing starts until the turn ends.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (_, payload) = get_json(app.clone(), "/sessions/handpred").await;
    assert_eq!(payload["handoff"]["state"], "accepted");
    assert_eq!(payload["handoff"]["display"], "handing off");

    let (status, _) = post_json(
        app.clone(),
        "/hooks/claude",
        hook("Stop", "2026-08-11T20:00:01.000000Z"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let mut done = Value::Null;
    for _ in 0..60 {
        let (_, payload) = get_json(app.clone(), "/sessions/handpred").await;
        if payload["handoff"]["state"] == "done" {
            done = payload;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(done["handoff"]["state"], "done", "handoff did not finish");
    assert_eq!(done["status"], "stopped");
    let successor_id = done["handoff"]["successor"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(done["handoff"]["successor"]["name"], "hand-pred-h2");
    assert_eq!(done["handoff"]["display"], "→ hand-pred-h2");

    let (_, successor) = get_json(app.clone(), &format!("/sessions/{successor_id}")).await;
    assert_eq!(successor["parent_session_id"], "handparent");
    assert_eq!(successor["handoff"]["predecessor"]["id"], "handpred");
    wait_for_output_contains(
        app.clone(),
        &successor_id,
        "received:[sm handoff] You are taking over from hand-pred (handpred)",
    )
    .await;
    let raw_state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let predecessor = raw_state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "handpred")
        .unwrap();
    assert_eq!(predecessor["terminal_provenance"]["source"], "handed_off");
    assert_eq!(
        predecessor["terminal_provenance"]["actor_session_id"],
        successor_id.as_str()
    );
    let stored_successor = raw_state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == successor_id.as_str())
        .unwrap();
    assert_eq!(stored_successor["model"], "opus");
    assert_eq!(stored_successor["reasoning_effort"], "high");
    assert_eq!(stored_successor["predecessor_session_id"], "handpred");
    let launch = raw_state["session_runtime_launches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|launch| launch["session_id"] == successor_id)
        .unwrap();
    assert_eq!(launch["force_initial_prompt_stdin"], true);
    assert_eq!(launch["status"], "applied");
    let prompt = launch["initial_message"].as_str().unwrap();
    assert!(prompt.contains(&format!("Read it first: {note}")));
    assert!(prompt.ends_with("Start from the note's next steps."));
    assert!(!prompt.contains("Run `sm handoff show`, then continue"));
    let intent = raw_state["spawn_launch_intents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|intent| intent["session_id"] == successor_id)
        .unwrap();
    assert_eq!(
        fs::read_to_string(intent["artifact"]["path"].as_str().unwrap()).unwrap(),
        prompt
    );

    // A message to the retired agent reaches its successor (D.8).
    let (status, payload) = post_json(
        app.clone(),
        "/sessions/handpred/input",
        json!({"text": "after handoff"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    assert_eq!(
        payload["forwarded"],
        format!("hand-pred handed off; delivered to hand-pred-h2 ({successor_id}).")
    );
    wait_for_output_contains(app.clone(), &successor_id, "received:after handoff").await;
    // The parent has nothing to act on, so sm does not tell it (#2654).
    let (_, parent) = get_json(app.clone(), "/sessions/handparent/output?lines=200").await;
    assert!(
        !parent["output"]
            .as_str()
            .unwrap_or_default()
            .contains("[sm handoff]"),
        "{parent}"
    );

    // Model a restart after the successor accepted the prompt but before the
    // server durably acknowledged it. Recovery must stop the actual surviving
    // process before retaining its transferred record as stopped.
    let successor_tmux = stored_successor["tmux_session"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut interrupted: Value =
        serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let launch = interrupted["session_runtime_launches"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|launch| launch["session_id"] == successor_id)
        .unwrap();
    launch["status"] = json!("launching");
    fs::write(&state_file, interrupted.to_string()).unwrap();
    drop(app);
    let recovered = runtime_app_with_structured_claude_provider(
        &state_file,
        &log_dir,
        _tmux_guard.0.as_str(),
        true,
        false,
        false,
    );
    let (_, session) = get_json(recovered, &format!("/sessions/{successor_id}")).await;
    assert_eq!(session["status"], "stopped");
    assert!(!std::process::Command::new("tmux")
        .args([
            "-L",
            _tmux_guard.0.as_str(),
            "has-session",
            "-t",
            &format!("={successor_tmux}")
        ])
        .output()
        .unwrap()
        .status
        .success());
    let recovered: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    assert_eq!(
        recovered["session_runtime_launches"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[tokio::test]
async fn runtime_core_spawn_endpoint_uses_tmux_and_parent_fields() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let parent_dir = unique_temp_path();
    fs::create_dir_all(&parent_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-spawn-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = runtime_app_with_codex_fork_initial_brief_provider(
        &state_file,
        &log_dir,
        &tmux_socket,
        true,
        Duration::from_millis(200),
        true,
    );

    let (status, parent_payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "runtimeparent",
            "name": "runtime-parent",
            "working_dir": parent_dir.display().to_string(),
            "provider": "claude",
            "initial_message": "parent runtime prompt"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let parent_tmux_session = parent_payload["tmux_session"].as_str().unwrap().to_owned();
    wait_for_output_contains(
        app.clone(),
        "runtimeparent",
        "runtime:parent runtime prompt",
    )
    .await;

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/spawn",
        json!({
            "id": "runtimechild",
            "parent_session_id": "runtimeparent",
            "prompt": "spawn endpoint runtime prompt",
            "name": "runtime-child",
            "model": "opus",
            "reasoning_effort": "xhigh",
            "provider": "codex-fork",
            "wait": 5
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{payload}");
    assert_eq!(payload["session_id"], "runtimechild");
    assert_eq!(payload["friendly_name"], "runtime-child");
    assert_eq!(payload["parent_session_id"], "runtimeparent");
    assert_eq!(payload["working_dir"], parent_dir.display().to_string());
    assert_eq!(payload["node"], "primary");
    assert_eq!(payload["provider"], "codex-fork");
    assert_eq!(payload["model"], "opus");
    assert_eq!(payload["reasoning_effort"], "xhigh");
    let tmux_session = payload["tmux_session"].as_str().unwrap().to_owned();
    assert!(tmux_session.starts_with("sm-rust-codex-fork-runtimechild-"));

    wait_for_output_contains(
        app.clone(),
        "runtimechild",
        "received:spawn endpoint runtime prompt",
    )
    .await;

    let (status, payload) = get_json(app.clone(), "/sessions/runtimechild").await;
    assert_eq!(status, StatusCode::OK);
    assert!(payload.get("model").is_none());
    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let runtime_child = state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "runtimechild")
        .unwrap();
    assert_eq!(runtime_child["model"], "opus");
    assert_eq!(runtime_child["reasoning_effort"], "xhigh");
    let intent = state["spawn_launch_intents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|intent| intent["session_id"] == "runtimechild")
        .unwrap();
    let launch = state["session_runtime_launches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|launch| launch["session_id"] == "runtimechild")
        .unwrap();
    assert_eq!(intent["artifact"]["source"]["kind"], "positional");
    assert_eq!(launch["spawn_launch_intent_id"], intent["id"]);
    assert_eq!(launch["spawn_brief_sha256"], intent["artifact"]["sha256"]);
    assert_eq!(launch["initial_message"], "spawn endpoint runtime prompt");
    assert_eq!(launch["force_initial_prompt_stdin"], true);
    assert_eq!(
        fs::read_to_string(intent["artifact"]["path"].as_str().unwrap()).unwrap(),
        "spawn endpoint runtime prompt"
    );

    let (status, payload) =
        post_json(app.clone(), "/sessions/runtimechild/retire", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "retired");
    assert!(!tmux_session_exists(&tmux_socket, &tmux_session));

    wait_for_output_contains(
        app.clone(),
        "runtimeparent",
        "Child runtime-child (runtimec) completed: Session exited",
    )
    .await;

    let (status, payload) =
        post_json(app.clone(), "/sessions/runtimeparent/retire", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "retired");
    assert!(!tmux_session_exists(&tmux_socket, &parent_tmux_session));
}

#[tokio::test]
async fn runtime_core_spawn_wait_reports_live_idle_child_as_idle() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let parent_dir = unique_temp_path();
    fs::create_dir_all(&parent_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-spawn-idle-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = runtime_app_with_codex_fork_initial_brief_provider(
        &state_file,
        &log_dir,
        &tmux_socket,
        true,
        Duration::from_millis(200),
        true,
    );

    let (status, _) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "idleparent",
            "name": "idle-parent",
            "working_dir": parent_dir.display().to_string(),
            "provider": "claude",
            "initial_message": "parent idle prompt"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    wait_for_output_contains(app.clone(), "idleparent", "runtime:parent idle prompt").await;

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/spawn",
        json!({
            "id": "idlechild",
            "parent_session_id": "idleparent",
            "prompt": "idle child prompt",
            "name": "idle-child",
            "provider": "codex-fork",
            "wait": 1
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    wait_for_output_contains(app.clone(), "idlechild", "received:idle child prompt").await;

    // The child is alive and idle: the parent hears idle, not completed,
    // and nothing from the child's screen (#2140).
    let parent_output = wait_for_output_contains(
        app.clone(),
        "idleparent",
        "Child idle-child (idlechil) idle for ",
    )
    .await;
    let parent_output = parent_output["output"].as_str().unwrap_or_default();
    assert!(!parent_output.contains("idle-child (idlechil) completed"));
    assert!(!parent_output.contains("received:idle child prompt"));

    for id in ["idlechild", "idleparent"] {
        let (status, _) =
            post_json(app.clone(), &format!("/sessions/{id}/retire"), json!({})).await;
        assert_eq!(status, StatusCode::OK);
    }
}

#[tokio::test]
async fn runtime_core_spawn_brief_accepts_file_and_stdin_sources_after_delayed_composer_ready() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-spawn-brief-sources-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = runtime_app_with_codex_fork_initial_brief_provider(
        &state_file,
        &log_dir,
        &tmux_socket,
        false,
        Duration::from_millis(200),
        true,
    );

    let boundary_prompt = format!("{};tail;", "x".repeat(127));
    let multiline_prompt = format!("{}FINAL_LINE", "Unicode 計画; line\n".repeat(520));
    for (id, prompt, source) in [
        (
            "brieffile",
            boundary_prompt.as_str(),
            json!({"kind": "file", "path": "/tmp/brief.md"}),
        ),
        (
            "briefstdin",
            multiline_prompt.as_str(),
            json!({"kind": "stdin"}),
        ),
    ] {
        let (status, payload) = post_json(
            app.clone(),
            "/sessions",
            json!({
                "id": id,
                "name": id,
                "working_dir": working_dir.display().to_string(),
                "provider": "codex-fork",
                "initial_message": prompt,
                "spawn_prompt_source": source
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{payload}");
        wait_for_output_contains(app.clone(), id, prompt.lines().last().unwrap()).await;
    }

    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let intents = state["spawn_launch_intents"].as_array().unwrap();
    assert_eq!(intents.len(), 2);
    for (intent, source) in intents.iter().zip(["file", "stdin"]) {
        assert_eq!(intent["artifact"]["source"]["kind"], source);
        assert!(intent["session_id"].is_string());
        assert!(fs::metadata(intent["artifact"]["path"].as_str().unwrap()).is_ok());
    }
}

#[tokio::test]
async fn runtime_core_spawn_brief_ack_timeout_is_recoverable_and_never_retries() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-spawn-brief-timeout-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = runtime_app_with_codex_fork_initial_brief_provider(
        &state_file,
        &log_dir,
        &tmux_socket,
        false,
        Duration::ZERO,
        false,
    );

    let (status, parent) = post_json(
        app.clone(),
        "/sessions",
        json!({"id": "briefparent", "name": "brief-parent",
            "working_dir": working_dir.display().to_string(), "provider": "codex-fork"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{parent}");
    let (status, payload) = post_json(
        app.clone(),
        "/sessions/spawn",
        json!({
            "id": "briefnoack",
            "name": "brief-no-ack",
            "working_dir": working_dir.display().to_string(),
            "provider": "codex-fork",
            "parent_session_id": "briefparent",
            "prompt": "ACK_TIMEOUT_SENTINEL",
            "prompt_source": {"kind": "stdin"},
            "ticket": 1964,
            "ticket_repo": "acme/widgets"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let detail = payload["detail"].as_str().unwrap();
    assert!(
        detail.contains("not resent to avoid duplicate work"),
        "{detail}"
    );
    assert_eq!(payload["code"], "spawn_acceptance_unknown");
    assert_eq!(payload["session_id"], "briefnoack");
    assert_eq!(payload["provider_session_id"], "initial-brief-thread");
    assert_eq!(payload["retry_safe"], false);
    assert_eq!(payload["ticket_claim"]["claim"]["session_id"], "briefnoack");
    let claims =
        sm_server::work_claims::WorkClaimStore::new(queue_db_path_for_state_file(&state_file))
            .claims_for_item("acme/widgets", 1964)
            .unwrap();
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].session_id, "briefnoack");
    assert!(claims[0].reserved_at.is_none());
    assert!(claims[0].ended_at.is_none());
    let (status, session) = get_json(app.clone(), "/sessions/briefnoack").await;
    assert_eq!(status, StatusCode::OK, "{session}");
    // The original runtime remains reachable after the observation timeout.
    wait_for_output_contains(app.clone(), "briefnoack", "received:ACK_TIMEOUT_SENTINEL").await;

    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    assert!(state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|session| session["id"] == "briefnoack" && session["status"] == "running"));
    let intent = &state["spawn_launch_intents"][0];
    assert_eq!(
        fs::read_to_string(intent["artifact"]["path"].as_str().unwrap()).unwrap(),
        "ACK_TIMEOUT_SENTINEL"
    );
    let launch = &state["session_runtime_launches"][1];
    assert_eq!(launch["status"], "applied");
    assert_eq!(payload["brief_sha256"], intent["artifact"]["sha256"]);
    let logs = fs::read_to_string(
        state["session_runtime_launches"][1]["log_file"]
            .as_str()
            .unwrap(),
    )
    .unwrap_or_default();
    assert_eq!(
        logs.matches("received:ACK_TIMEOUT_SENTINEL").count(),
        1,
        "{logs}"
    );
}

#[tokio::test]
async fn runtime_core_claude_spawn_brief_never_retries_an_unobserved_submission() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-spawn-brief-unverified-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = runtime_app_with_structured_claude_provider(
        &state_file,
        &log_dir,
        &tmux_socket,
        false,
        false,
        false,
    );

    let (status, payload) = post_json(
        app,
        "/sessions",
        json!({
            "id": "claudeunobserved",
            "name": "claude-unobserved",
            "working_dir": working_dir.display().to_string(),
            "provider": "claude",
            "initial_message": "CLAUDE_UNOBSERVED_SENTINEL",
            "spawn_prompt_source": {"kind": "positional"}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{payload}");
    assert!(payload["detail"]
        .as_str()
        .unwrap()
        .contains("not resent to avoid duplicate work"));
    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let launch = &state["session_runtime_launches"][0];
    assert_eq!(launch["status"], "applied");
    let snapshot =
        Path::new(launch["log_file"].as_str().unwrap()).with_extension("failed-spawn.txt");
    assert!(fs::read_to_string(&snapshot)
        .unwrap()
        .contains("CLAUDE_UNOBSERVED_SENTINEL"));
    let detail = payload["detail"].as_str().unwrap();
    assert_eq!(payload["session_id"], "claudeunobserved");
    assert_eq!(payload["retry_safe"], false);
    assert!(detail.contains(launch["provider_resume_id"].as_str().unwrap()));
    let logs = fs::read_to_string(launch["log_file"].as_str().unwrap()).unwrap_or_default();
    assert_eq!(
        logs.matches("received:CLAUDE_UNOBSERVED_SENTINEL").count(),
        1
    );
}

#[tokio::test]
async fn runtime_core_claude_spawn_brief_accepts_matching_nested_transcript_user_turn() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-claude-brief-accepted-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = runtime_app_with_structured_claude_provider(
        &state_file,
        &log_dir,
        &tmux_socket,
        true,
        true,
        true,
    );

    let (status, payload) = post_json(
        app,
        "/sessions",
        json!({
            "id": "claudeaccepted",
            "name": "claude-accepted",
            "working_dir": working_dir.display().to_string(),
            "provider": "claude",
            "initial_message": "CLAUDE_ACCEPTED_SENTINEL",
            "spawn_prompt_source": {"kind": "file", "path": "/tmp/claude-accepted.md"}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let launch = &state["session_runtime_launches"][0];
    assert_eq!(launch["status"], "applied");
    let provider_session_id = launch["provider_resume_id"].as_str().unwrap();
    assert_eq!(provider_session_id.len(), 36);
    assert_eq!(provider_session_id.as_bytes()[14], b'4');
    assert!(matches!(
        provider_session_id.as_bytes()[19],
        b'8' | b'9' | b'a' | b'b'
    ));
    assert_eq!(
        state["sessions"][0]["provider_resume_id"],
        provider_session_id
    );
    let logs = fs::read_to_string(launch["log_file"].as_str().unwrap()).unwrap_or_default();
    assert_eq!(logs.matches("received:CLAUDE_ACCEPTED_SENTINEL").count(), 1);
}

/// Regression for #1521: Claude 2.1.280 writes no transcript before the first
/// turn, so waiting for one before submitting the brief deadlocked every spawn.
#[tokio::test]
async fn runtime_core_claude_spawn_brief_accepts_transcript_created_by_the_brief() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-claude-brief-lazy-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = runtime_app_with_structured_claude_provider(
        &state_file,
        &log_dir,
        &tmux_socket,
        true,
        false,
        false,
    );

    let (status, payload) = post_json(
        app,
        "/sessions",
        json!({
            "id": "claudelazy",
            "name": "claude-lazy",
            "working_dir": working_dir.display().to_string(),
            "provider": "claude",
            "initial_message": format!("CLAUDE_LAZY_SENTINEL\n\n  Preserve indentation and 漢字.\n{}\n", "long brief ".repeat(150)),
            "spawn_prompt_source": {"kind": "positional"}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let launch = &state["session_runtime_launches"][0];
    assert_eq!(launch["status"], "applied");
    let provider_session_id = launch["provider_resume_id"].as_str().unwrap();
    assert_eq!(provider_session_id.len(), 36);
    assert_eq!(provider_session_id.as_bytes()[14], b'4');
    assert!(matches!(
        provider_session_id.as_bytes()[19],
        b'8' | b'9' | b'a' | b'b'
    ));
    assert_eq!(
        state["sessions"][0]["provider_resume_id"],
        provider_session_id
    );
    let logs = fs::read_to_string(launch["log_file"].as_str().unwrap()).unwrap_or_default();
    assert_eq!(logs.matches("received:CLAUDE_LAZY_SENTINEL").count(), 1);
}

#[tokio::test]
async fn runtime_core_claude_spawn_brief_answers_folder_trust_before_submitting() {
    if !tmux_available() {
        return;
    }
    for (yes_selected, reset_once) in [(false, false), (true, false), (false, true)] {
        let state_file = unique_temp_path();
        let log_dir = unique_temp_path();
        let working_dir = unique_temp_path();
        fs::create_dir_all(&working_dir).unwrap();
        fs::create_dir_all(&log_dir).unwrap();
        let mut trust = include_str!("fixtures/claude_directory_trust.txt").to_owned();
        if yes_selected {
            trust = trust
                .replace("❯ No, exit", "  No, exit")
                .replace("  Yes, I trust this folder", "❯ Yes, I trust this folder");
        }
        fs::write(log_dir.join("directory-trust.txt"), trust).unwrap();
        if reset_once {
            fs::write(log_dir.join("directory-trust-reset-once"), "").unwrap();
        }
        let tmux_socket = format!(
            "sm-claude-trust-{}-{yes_selected}-{reset_once}",
            std::process::id()
        );
        let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
        let app = runtime_app_with_structured_claude_provider(
            &state_file,
            &log_dir,
            &tmux_socket,
            true,
            false,
            false,
        );
        let (status, payload) = post_json(
            app,
            "/sessions",
            json!({
                "id": "claudetrusted",
                "name": "claude-trusted",
                "working_dir": working_dir.display().to_string(),
                "provider": "claude",
                "initial_message": "CLAUDE_TRUST_SENTINEL",
                "spawn_prompt_source": {"kind": "file", "path": "/tmp/trust-brief.md"}
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{payload}");
        let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
        let launch = &state["session_runtime_launches"][0];
        let logs = fs::read_to_string(launch["log_file"].as_str().unwrap()).unwrap();
        assert_eq!(logs.matches("folder-trust-confirmed").count(), 1, "{logs}");
        assert_eq!(
            logs.matches("received:CLAUDE_TRUST_SENTINEL").count(),
            1,
            "{logs}"
        );
    }
}

#[tokio::test]
async fn runtime_core_spawn_wait_detects_naturally_exited_tmux_child() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let parent_dir = unique_temp_path();
    fs::create_dir_all(&parent_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-spawn-exit-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = runtime_app_with_codex_fork_initial_brief_provider(
        &state_file,
        &log_dir,
        &tmux_socket,
        false,
        Duration::ZERO,
        true,
    );

    let (status, parent_payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "naturalparent",
            "name": "natural-parent",
            "working_dir": parent_dir.display().to_string(),
            "provider": "claude",
            "initial_message": "parent prompt"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let parent_tmux_session = parent_payload["tmux_session"].as_str().unwrap().to_owned();
    wait_for_output_contains(app.clone(), "naturalparent", "runtime:parent prompt").await;

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/spawn",
        json!({
            "id": "naturalchild",
            "parent_session_id": "naturalparent",
            "prompt": "natural-child-prompt",
            "name": "natural-child",
            "provider": "codex-fork",
            "wait": 10
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let child_tmux_session = payload["tmux_session"].as_str().unwrap();

    wait_for_output_contains(
        app.clone(),
        "naturalparent",
        "Child natural-child (naturalc) completed: Session exited",
    )
    .await;
    assert!(!tmux_session_exists(&tmux_socket, child_tmux_session));

    let (status, payload) =
        post_json(app.clone(), "/sessions/naturalparent/retire", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "retired");
    assert!(!tmux_session_exists(&tmux_socket, &parent_tmux_session));
}

#[tokio::test]
async fn runtime_core_spawn_wait_uses_runtime_output_as_activity() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let parent_dir = unique_temp_path();
    fs::create_dir_all(&parent_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-spawn-active-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = runtime_app_with_codex_fork_initial_brief_provider(
        &state_file,
        &log_dir,
        &tmux_socket,
        false,
        Duration::ZERO,
        true,
    );

    let (status, parent_payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "activeparent",
            "name": "active-parent",
            "working_dir": parent_dir.display().to_string(),
            "provider": "claude",
            "initial_message": "parent prompt"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let parent_tmux_session = parent_payload["tmux_session"].as_str().unwrap().to_owned();
    wait_for_output_contains(app.clone(), "activeparent", "runtime:parent prompt").await;

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/spawn",
        json!({
            "id": "activechild",
            "parent_session_id": "activeparent",
            "prompt": "active-child-prompt",
            "name": "active-child",
            "provider": "codex-fork",
            "wait": 1
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let child_tmux_session = payload["tmux_session"].as_str().unwrap();

    let parent_output = wait_for_output_contains(
        app.clone(),
        "activeparent",
        "Child active-child (activech) completed: Session exited",
    )
    .await;
    assert!(!parent_output["output"]
        .as_str()
        .unwrap_or_default()
        .contains("idle for"));
    assert!(!tmux_session_exists(&tmux_socket, child_tmux_session));

    let (status, payload) =
        post_json(app.clone(), "/sessions/activeparent/retire", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "retired");
    assert!(!tmux_session_exists(&tmux_socket, &parent_tmux_session));
}

#[tokio::test]
async fn runtime_core_send_and_retire_use_persisted_tmux_socket() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let socket_a = format!(
        "sm-rust-test-a-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let socket_b = format!("{socket_a}-b");
    let _guard_a = TestTmuxSocket(socket_a.clone());
    let _guard_b = TestTmuxSocket(socket_b.clone());
    let app_a = runtime_app(&state_file, &log_dir, &socket_a);
    let app_b = runtime_app(&state_file, &log_dir, &socket_b);

    let (status, payload) = post_json(
        app_a.clone(),
        "/sessions",
        json!({
            "id": "runtimepersisted",
            "name": "runtime-persisted",
            "working_dir": working_dir.display().to_string(),
            "provider": "claude",
            "initial_message": "persisted socket initial"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["tmux_socket_name"], socket_a);
    let tmux_session = payload["tmux_session"].as_str().unwrap().to_owned();
    wait_for_output_contains(
        app_a.clone(),
        "runtimepersisted",
        "runtime:persisted socket initial",
    )
    .await;

    let (status, payload) = post_json(
        app_b.clone(),
        "/sessions/runtimepersisted/input",
        json!({ "text": "sent through changed config socket" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["delivered"], true);
    wait_for_output_contains(
        app_b.clone(),
        "runtimepersisted",
        "runtime:sent through changed config socket",
    )
    .await;

    let (status, payload) = post_json(app_b, "/sessions/runtimepersisted/retire", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "retired");
    assert!(!tmux_session_exists(&socket_a, &tmux_session));
}

#[tokio::test]
async fn runtime_core_expands_bare_home_working_dir_for_tmux() {
    if !tmux_available() {
        return;
    }
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let tmux_socket = format!(
        "sm-rust-test-home-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = runtime_app(&state_file, &log_dir, &tmux_socket);

    let (status, payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "runtimehome",
            "name": "runtime-home",
            "working_dir": "~",
            "provider": "claude",
            "initial_message": "home runtime prompt"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["working_dir"], "~");
    let tmux_session = payload["tmux_session"].as_str().unwrap().to_owned();
    let home_path = PathBuf::from(home);
    assert_eq!(
        tmux_pane_current_path(&tmux_socket, &tmux_session).as_deref(),
        Some(home_path.as_path())
    );

    let (status, payload) = post_json(app.clone(), "/sessions/runtimehome/retire", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "retired");

    let (status, payload) = post_json(app, "/sessions/runtimehome/restore", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], "runtimehome");
    assert_eq!(payload["status"], "running");
    assert_eq!(
        tmux_pane_current_path(&tmux_socket, &tmux_session).as_deref(),
        Some(home_path.as_path())
    );
}

#[tokio::test]
async fn runtime_core_marks_missing_tmux_stopped_on_send_and_retire() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-missing-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = runtime_app(&state_file, &log_dir, &tmux_socket);

    let (status, _payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "runtimemissingsender",
            "name": "runtime-missing-sender",
            "working_dir": working_dir.display().to_string(),
            "provider": "claude",
            "initial_message": "missing sender initial"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "runtimemissingsend",
            "name": "runtime-missing-send",
            "working_dir": working_dir.display().to_string(),
            "provider": "claude",
            "initial_message": "missing send initial"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let tmux_session = payload["tmux_session"].as_str().unwrap().to_owned();
    assert!(tmux_kill_session(&tmux_socket, &tmux_session));

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/runtimemissingsend/input",
        json!({
            "text": "after external kill",
            "delivery_mode": "sequential",
            "sender_session_id": "runtimemissingsender",
            "from_sm_send": true,
            "notify_on_delivery": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["delivered"], false);
    assert_eq!(payload["status"], "stopped");
    let queue_conn = Connection::open(queue_db_path_for_state_file(&state_file)).unwrap();
    let pending: (String, Option<String>, i64) = queue_conn
        .query_row(
            r#"
            SELECT text, delivered_at, notify_on_delivery
            FROM message_queue
            WHERE target_session_id = 'runtimemissingsend'
              AND COALESCE(message_category, '') != 'native_rename'
            "#,
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        pending,
        (
            "[Input from: runtime-missing-sender (runtimem) via sm send]\nafter external kill"
                .to_owned(),
            None,
            1
        )
    );
    let sender_notification_count: i64 = queue_conn
        .query_row(
            "SELECT COUNT(*) FROM message_queue WHERE target_session_id = 'runtimemissingsender' AND text LIKE '[sm] Message delivered%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(sender_notification_count, 0);

    let (status, payload) = get_json(app.clone(), "/sessions/runtimemissingsend").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "stopped");
    assert!(payload["stopped_at"].as_str().is_some());
    assert_eq!(
        payload["terminal_provenance"]["cause"],
        "tmux_disappearance"
    );
    assert_eq!(
        payload["terminal_provenance"]["authority"],
        "runtime_observed"
    );

    let (status, payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "runtimemissingretire",
            "name": "runtime-missing-retire",
            "working_dir": working_dir.display().to_string(),
            "provider": "claude",
            "initial_message": "missing retire initial"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let tmux_session = payload["tmux_session"].as_str().unwrap().to_owned();
    assert!(tmux_kill_session(&tmux_socket, &tmux_session));

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/runtimemissingretire/retire",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "retired");

    let (status, payload) = get_json(app, "/sessions/runtimemissingretire").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "stopped");
    assert!(payload["stopped_at"].as_str().is_some());
    assert_eq!(payload["terminal_provenance"]["cause"], "explicit_retire");
    assert_eq!(payload["terminal_provenance"]["authority"], "operator");
    assert_eq!(
        payload["terminal_provenance"]["tmux_disposition"],
        "already_absent"
    );
}

#[tokio::test]
async fn runtime_core_does_not_queue_sends_to_terminal_sessions_with_status_drift() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    fs::write(
        &state_file,
        json!({
            "sessions": [
                {
                    "id": "runtimestopped",
                    "name": "runtime-stopped",
                    "working_dir": "/repo",
                    "tmux_session": "claude-runtimestopped",
                    "node": "primary",
                    "provider": "claude",
                    "log_file": "/tmp/runtimestopped.log",
                    "status": "idle",
                    "completion_status": "killed",
                    "created_at": "2026-06-01T00:00:00",
                    "last_activity": "2026-06-01T00:01:00",
                    "stopped_at": "2026-06-01T00:02:00"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let log_dir = unique_temp_path();
    let app = runtime_app(&state_file, &log_dir, "sm-rust-test-stopped-send");

    let (status, payload) = post_json(
        app,
        "/sessions/runtimestopped/input",
        json!({
            "text": "do not retain for stopped session",
            "delivery_mode": "sequential"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["delivered"], false);
    assert_eq!(payload["status"], "stopped");
    // Startup may create the queue database, so check for a retained row
    // rather than for the file.
    let queue_db = queue_db_path_for_state_file(&state_file);
    if queue_db.exists() {
        let retained: i64 = Connection::open(&queue_db)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM message_queue WHERE target_session_id = 'runtimestopped'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(retained, 0);
    }
}

#[tokio::test]
async fn runtime_core_rejects_unsupported_provider() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-provider-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = runtime_app(&state_file, &log_dir, &tmux_socket);

    let (status, payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "runtimecodex",
            "working_dir": working_dir.display().to_string(),
            "provider": "gemini",
            "initial_message": "codex should not launch claude"
        }),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        payload,
        json!({ "detail": "Rust runtime does not support provider gemini" })
    );
    let (status, _) = get_json(app, "/sessions/runtimecodex").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn runtime_core_restores_codex_session() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-codex-restore-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = runtime_app(&state_file, &log_dir, &tmux_socket);

    let (status, payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "runtimecodex",
            "working_dir": working_dir.display().to_string(),
            "provider": "codex",
            "initial_message": "stock codex initial prompt"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["provider"], "codex");
    let created_at = payload["created_at"].as_str().unwrap().to_owned();
    let tmux_session = payload["tmux_session"].as_str().unwrap().to_owned();
    wait_for_output_contains(app.clone(), "runtimecodex", "stock codex initial prompt").await;

    let (status, payload) =
        post_json(app.clone(), "/sessions/runtimecodex/retire", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "retired");
    assert!(!tmux_session_exists(&tmux_socket, &tmux_session));

    let mut state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    state["sessions"][0]["status"] = json!("idle");
    fs::write(&state_file, state.to_string()).unwrap();

    let day_dir = state_file
        .with_extension("codex-home")
        .join("sessions")
        .join(&created_at[0..4])
        .join(&created_at[5..7])
        .join(&created_at[8..10]);
    fs::create_dir_all(&day_dir).unwrap();
    fs::write(
        day_dir.join("rollout-stock-thread-123.jsonl"),
        format!(
            "{}\n",
            json!({
                "type": "session_meta",
                "payload": {
                    "id": "stock-thread-123",
                    "cwd": working_dir.display().to_string(),
                    "timestamp": created_at
                }
            })
        ),
    )
    .unwrap();

    let (status, payload) =
        post_json(app.clone(), "/sessions/runtimecodex/restore", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["provider"], "codex");
    assert_eq!(payload["provider_resume_id"], "stock-thread-123");
    assert_eq!(payload["status"], "running");
    assert!(tmux_session_exists(&tmux_socket, &tmux_session));
    let (status, payload) = post_json(
        app.clone(),
        "/sessions/runtimecodex/input",
        json!({
            "text": "restored stock codex prompt",
            "delivery_mode": "sequential"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["delivered"], true);
    let output =
        wait_for_output_contains(app, "runtimecodex", "argv:resume stock-thread-123").await;
    assert!(output["output"]
        .as_str()
        .unwrap()
        .contains("argv:resume stock-thread-123"));
}

#[tokio::test]
async fn runtime_core_delayed_initial_codex_binding_updates_session_chain() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let working_dir = unique_short_temp_dir("sm-rust-codex-create-bind");
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-codex-create-bind-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = runtime_app_with_codex_composer(&state_file, &log_dir, &tmux_socket);
    let now = time::OffsetDateTime::now_utc();
    let sessions_root = state_file.with_extension("codex-home").join("sessions");
    let day_dir = sessions_root
        .join(format!("{:04}", now.year()))
        .join(format!("{:02}", now.month() as u8))
        .join(format!("{:02}", now.day()));
    fs::create_dir_all(&day_dir).unwrap();
    let rollout_path = day_dir.join("rollout-delayed-create-thread.jsonl");

    let (status, payload) = post_json(
        app,
        "/sessions",
        json!({
            "id": "createcodex",
            "name": "create-codex",
            "working_dir": working_dir.display().to_string(),
            "provider": "codex"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(payload["provider_resume_id"].is_null());
    // Write the rollout only after create has given up on inline binding, so
    // a slow create under a loaded suite cannot bind it inline (sm#1432).
    fs::write(
        rollout_path,
        format!(
            "{}\n",
            json!({
                "type": "session_meta",
                "payload": {
                    "id": "delayed-create-thread",
                    "cwd": working_dir.display().to_string(),
                    "timestamp": (time::OffsetDateTime::now_utc()
                        + time::Duration::seconds(1))
                        .format(&time::format_description::well_known::Rfc3339)
                        .unwrap()
                }
            })
        ),
    )
    .unwrap();

    // The session record and the usage ledger row are written separately, so
    // wait for both before asserting (sm#1432).
    let mut bound = false;
    let mut ledger_rows = None;
    for _ in 0..30 {
        let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
        bound = state["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|session| session["id"] == "createcodex")
            .is_some_and(|session| session["provider_resume_id"] == "delayed-create-thread");
        ledger_rows = Connection::open(state_file.with_extension("usage.db"))
            .and_then(|connection| {
                connection.query_row(
                    "SELECT COUNT(*) FROM seat_sessions WHERE seat_id = 'createcodex' AND provider_session_id = 'delayed-create-thread'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
            })
            .ok();
        if bound && ledger_rows == Some(1) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        bound,
        "deferred creation binding did not update the session"
    );
    assert_eq!(ledger_rows, Some(1));
}

#[tokio::test]
async fn runtime_core_clear_rebinds_plain_codex_provider_session_chain() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let working_dir = unique_short_temp_dir("sm-rust-codex-clear-rebind");
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-codex-clear-rebind-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = runtime_app_with_codex_composer(&state_file, &log_dir, &tmux_socket);

    let (status, _) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "clearcodex",
            "name": "clear-codex",
            "working_dir": working_dir.display().to_string(),
            "provider": "codex"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let now = time::OffsetDateTime::now_utc();
    let sessions_root = state_file.with_extension("codex-home").join("sessions");
    let day_dir = sessions_root
        .join(format!("{:04}", now.year()))
        .join(format!("{:02}", now.month() as u8))
        .join(format!("{:02}", now.day()));
    fs::create_dir_all(&day_dir).unwrap();
    let mut state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let session = state["sessions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|session| session["id"] == "clearcodex")
        .unwrap();
    session["parent_session_id"] = json!("operator-parent");
    session["provider_resume_id"] = json!("old-thread");
    session["created_at"] = json!("2026-07-01T12:00:00Z");
    fs::write(&state_file, serde_json::to_string_pretty(&state).unwrap()).unwrap();

    let new_rollout = day_dir.join("rollout-new-thread.jsonl");
    let new_working_dir = working_dir.clone();
    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(250));
        fs::write(
            new_rollout,
            format!(
                "{}\n",
                json!({
                    "type": "session_meta",
                    "payload": {
                        "id": "new-thread",
                        "cwd": new_working_dir.display().to_string(),
                        "timestamp": (time::OffsetDateTime::now_utc()
                            + time::Duration::seconds(1))
                            .format(&time::format_description::well_known::Rfc3339)
                            .unwrap()
                    }
                })
            ),
        )
        .unwrap();
    });

    let (status, payload) = post_json(
        app,
        "/sessions/clearcodex/clear",
        json!({ "prompt": "continue in the replacement thread" }),
    )
    .await;
    writer.join().unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload,
        json!({ "status": "cleared", "session_id": "clearcodex" })
    );

    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let session = state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "clearcodex")
        .unwrap();
    assert_eq!(session["provider_resume_id"], "new-thread");

    let connection = Connection::open(state_file.with_extension("usage.db")).unwrap();
    let provider_session_ids = connection
        .prepare(
            "SELECT provider_session_id FROM seat_sessions WHERE seat_id = 'clearcodex' ORDER BY provider_session_id",
        )
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(provider_session_ids, vec!["new-thread", "old-thread"]);
}

#[tokio::test]
async fn runtime_core_lifecycle_uses_codex_fork_launch_config() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let queue_db_path = queue_db_path_for_state_file(&state_file);
    let log_dir = unique_short_temp_dir("smrf");
    let working_dir = unique_temp_path();
    fs::create_dir_all(&log_dir).unwrap();
    fs::create_dir_all(&working_dir).unwrap();
    let codex_bin_dir = working_dir.join("codex fork bin");
    fs::create_dir_all(&codex_bin_dir).unwrap();
    let codex_binary = codex_bin_dir.join("fake-codex-fork");
    fs::write(
        &codex_binary,
        r#"#!/bin/sh
event_stream=""
previous=""
for arg in "$@"; do
  if [ "$previous" = "--event-stream" ]; then
    event_stream="$arg"
  fi
  previous="$arg"
done
if [ -n "$event_stream" ]; then
  printf '{"event_type":"thread/started","payload":{"thread":{"id":"provider-thread-123"}}}\n' >> "$event_stream"
  printf '{"event_type":"turn_started","payload":{}}\n' >> "$event_stream"
fi
sleep 0.2
printf 'argv:%s\n' "$*"
printf 'ids:%s:%s:%s\n' "$SESSION_MANAGER_ID" "$CLAUDE_SESSION_MANAGER_ID" "$ENABLE_TOOL_SEARCH"
if [ -n "$event_stream" ]; then
  printf '{"event_type":"turn_complete","payload":{}}\n' >> "$event_stream"
fi
while true; do sleep 1; done
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        let mut permissions = fs::metadata(&codex_binary).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&codex_binary, permissions).unwrap();
    }
    let (event_path, control_path) = codex_fork_artifact_paths(&log_dir, "runtimefork");
    fs::write(&event_path, "stale event").unwrap();
    fs::write(&control_path, "stale control").unwrap();
    let tmux_socket = format!(
        "sm-rust-test-codex-fork-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db_path.display().to_string(),
        },
        codex_fork: CodexForkLaunchConfig {
            command: codex_binary.display().to_string(),
            args: vec![
                "--dangerously-bypass-approvals-and-sandbox".to_owned(),
                "-c".to_owned(),
                "check_for_update_on_startup=false".to_owned(),
            ],
            default_model: Some("gpt-default".to_owned()),
            event_schema_version: 7,
            control_tmux_fallback_enabled: true,
            create_startup_timeout_seconds: 60,
        },
        rust_core: RustCoreConfig {
            runtime_enabled: true,
            log_dir: Some(log_dir.display().to_string()),
            tmux_socket_name: Some(tmux_socket.clone()),
            runtime_prompt_mode: Some("argv".to_owned()),
            runtime_start_settle_ms: Some(100),
            ..RustCoreConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "runtimefork",
            "working_dir": working_dir.display().to_string(),
            "provider": "codex-fork",
            "initial_message": "hello from codex fork",
            "reasoning_effort": "ultra"
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["provider"], "codex-fork");
    assert_eq!(payload["status"], "running");
    assert_eq!(payload["tmux_socket_name"], tmux_socket);
    assert_eq!(payload["provider_resume_id"], "provider-thread-123");
    assert!(payload["tmux_session"]
        .as_str()
        .unwrap()
        .contains("codex-fork"));
    let event_text = fs::read_to_string(&event_path).unwrap();
    assert!(!event_text.contains("stale event"));
    assert!(event_text.contains("provider-thread-123"));
    assert!(
        !control_path.exists(),
        "Rust runtime should remove stale codex-fork control sockets before launch"
    );

    let output = wait_for_output_contains(app.clone(), "runtimefork", "--event-stream").await;
    let output_text = output["output"].as_str().unwrap();
    assert!(output_text.contains("--dangerously-bypass-approvals-and-sandbox"));
    assert!(output_text.contains("-c check_for_update_on_startup=false"));
    assert!(output_text.contains(&event_path.display().to_string()));
    assert!(output_text.contains("--event-schema-version 7"));
    assert!(output_text.contains(&control_path.display().to_string()));
    assert!(output_text.contains("--model gpt-default"));
    assert!(output_text.contains("-c model_reasoning_effort=ultra"));
    assert!(output_text.contains("-- hello from codex fork"));
    assert!(output_text.contains("ids:runtimefork:runtimefork:false"));
    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    assert_eq!(state["sessions"][0]["reasoning_effort"], "ultra");
    let connection = Connection::open(state_file.with_extension("usage.db")).unwrap();
    let provider_session_id: String = connection
        .query_row(
            "SELECT provider_session_id FROM seat_sessions WHERE seat_id = 'runtimefork'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(provider_session_id, "provider-thread-123");
    let mut lifecycle_status = String::new();
    for _ in 0..30 {
        let (_, session) = get_json(app.clone(), "/sessions/runtimefork").await;
        lifecycle_status = session["status"].as_str().unwrap().to_owned();
        if session["status"] == "idle" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(lifecycle_status, "idle");

    #[cfg(unix)]
    {
        let control_requests =
            spawn_codex_fork_control_socket(control_path.clone(), "epoch-runtimefork");
        let (status, payload) = post_json(
            app.clone(),
            "/sessions/runtimefork/input",
            json!({
                "text": "control socket message",
                "delivery_mode": "direct"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["delivered"], true);

        let epoch_request = control_requests
            .recv_timeout(Duration::from_secs(2))
            .expect("codex-fork get_epoch request");
        assert_eq!(epoch_request["command"], "get_epoch");
        let submit_request = control_requests
            .recv_timeout(Duration::from_secs(2))
            .expect("codex-fork submit_message request");
        assert_eq!(submit_request["command"], "submit_message");
        assert_eq!(submit_request["expected_epoch"], "epoch-runtimefork");
        assert_eq!(submit_request["message"], "control socket message");

        let stale_requests = spawn_codex_fork_stale_epoch_control_socket(
            control_path.clone(),
            "epoch-runtimefork-stale",
            "epoch-runtimefork-fresh",
        );
        let (status, payload) = post_json(
            app.clone(),
            "/sessions/runtimefork/input",
            json!({
                "text": "control socket retry message",
                "delivery_mode": "direct"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["delivered"], true);

        let first_epoch_request = stale_requests
            .recv_timeout(Duration::from_secs(2))
            .expect("first codex-fork get_epoch request");
        assert_eq!(first_epoch_request["command"], "get_epoch");
        let stale_submit_request = stale_requests
            .recv_timeout(Duration::from_secs(2))
            .expect("stale codex-fork submit_message request");
        assert_eq!(stale_submit_request["command"], "submit_message");
        assert_eq!(
            stale_submit_request["expected_epoch"],
            "epoch-runtimefork-stale"
        );
        let refresh_epoch_request = stale_requests
            .recv_timeout(Duration::from_secs(2))
            .expect("refreshed codex-fork get_epoch request");
        assert_eq!(refresh_epoch_request["command"], "get_epoch");
        let retry_submit_request = stale_requests
            .recv_timeout(Duration::from_secs(2))
            .expect("retried codex-fork submit_message request");
        assert_eq!(retry_submit_request["command"], "submit_message");
        assert_eq!(
            retry_submit_request["expected_epoch"],
            "epoch-runtimefork-fresh"
        );
        assert_eq!(
            retry_submit_request["message"],
            "control socket retry message"
        );

        let rename_requests =
            spawn_codex_fork_control_socket(control_path.clone(), "epoch-runtimefork-rename");
        let (status, payload) = patch_json(
            app.clone(),
            "/sessions/runtimefork",
            json!({ "friendly_name": "deskbar-rename" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["friendly_name"], "deskbar-rename");
        let runtime = TmuxRuntime::from_app_config(&AppConfig {
            rust_core: RustCoreConfig {
                runtime_enabled: true,
                log_dir: Some(log_dir.display().to_string()),
                tmux_socket_name: Some(tmux_socket.clone()),
                ..RustCoreConfig::default()
            },
            ..AppConfig::default()
        });
        SessionStore::new_with_queue(state_file.clone(), queue_db_path.clone())
            .drain_runtime_pending_messages_for_session("runtimefork", &runtime)
            .unwrap();
        let rename_epoch_request = rename_requests
            .recv_timeout(Duration::from_secs(2))
            .expect("codex-fork rename get_epoch request");
        assert_eq!(rename_epoch_request["command"], "get_epoch");
        let rename_request = rename_requests
            .recv_timeout(Duration::from_secs(2))
            .expect("codex-fork set_thread_name request");
        assert_eq!(rename_request["command"], "set_thread_name");
        assert_eq!(rename_request["expected_epoch"], "epoch-runtimefork-rename");
        assert_eq!(rename_request["name"], "deskbar-rename");
        assert!(rename_request.get("message").is_none());
        let delivered_native_renames: i64 = Connection::open(&queue_db_path)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM message_queue WHERE target_session_id = 'runtimefork' AND message_category = 'native_rename' AND delivered_at IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(delivered_native_renames, 1);

        let _ = fs::remove_file(&control_path);
        assert!(!control_path.exists());
        let (status, payload) = post_json(
            app.clone(),
            "/sessions/runtimefork/input",
            json!({
                "text": "tmux fallback message",
                "delivery_mode": "direct"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["delivered"], true);
        let fallback_output =
            wait_for_output_contains(app.clone(), "runtimefork", "tmux fallback message").await;
        assert!(fallback_output["output"]
            .as_str()
            .unwrap()
            .contains("tmux fallback message"));

        let disabled_fallback_runtime = TmuxRuntime::from_app_config(&AppConfig {
            codex_fork: CodexForkLaunchConfig {
                control_tmux_fallback_enabled: false,
                ..CodexForkLaunchConfig::default()
            },
            rust_core: RustCoreConfig {
                runtime_enabled: true,
                log_dir: Some(log_dir.display().to_string()),
                tmux_socket_name: Some(tmux_socket.clone()),
                ..RustCoreConfig::default()
            },
            ..AppConfig::default()
        });
        let (status, delivered) =
            SessionStore::new_with_queue(state_file.clone(), queue_db_path.clone())
                .send_core_input_with_runtime(
                    "runtimefork",
                    SendCoreInputRequest {
                        text: "disabled fallback message".to_owned(),
                        delivery_mode: "direct".to_owned(),
                        sender_session_id: None,
                        from_sm_send: false,
                        timeout_seconds: None,
                        notify_on_delivery: false,
                        notify_after_seconds: None,
                        notify_on_stop: false,
                        remind_soft_threshold: None,
                        remind_hard_threshold: None,
                        remind_cancel_on_reply_session_id: None,
                        parent_session_id: None,
                        restore: false,
                    },
                    &disabled_fallback_runtime,
                )
                .unwrap()
                .map(|result| (result.status, result.delivered))
                .unwrap();
        assert_eq!(status, "idle");
        assert!(!delivered);
        let (_, still_running_session) = get_json(app.clone(), "/sessions/runtimefork").await;
        assert_eq!(still_running_session["status"], "idle");
    }

    let tmux_session = payload["tmux_session"].as_str().unwrap().to_owned();
    let (status, payload) = post_json(app.clone(), "/sessions/runtimefork/retire", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["status"], "retired");
    assert!(!tmux_session_exists(&tmux_socket, &tmux_session));
    fs::write(&event_path, "stale event after stop").unwrap();
    let _ = fs::remove_file(&control_path);
    fs::write(&control_path, "stale control after stop").unwrap();

    let mut state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    state["sessions"][0]["provider_resume_id"] = Value::Null;
    fs::write(&state_file, state.to_string()).unwrap();

    let (status, payload) =
        post_json(app.clone(), "/sessions/runtimefork/restore", json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        payload,
        json!({ "detail": "Cannot restore codex-fork session without provider_resume_id" })
    );
    assert!(!tmux_session_exists(&tmux_socket, &tmux_session));

    let mut state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    state["sessions"][0]["provider_resume_id"] = json!("provider-thread-123");
    fs::write(&state_file, state.to_string()).unwrap();

    let (status, payload) =
        post_json(app.clone(), "/sessions/runtimefork/restore", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["provider"], "codex-fork");
    assert_eq!(payload["status"], "running");
    assert!(tmux_session_exists(&tmux_socket, &tmux_session));
    let restore_event_text = wait_for_file_contains(&event_path, "provider-thread-123").await;
    assert!(!restore_event_text.contains("stale event after stop"));
    assert!(
        !control_path.exists(),
        "Rust runtime should remove stale codex-fork control sockets before restore"
    );
    let mut restored_text = String::new();
    for _ in 0..30 {
        let output = wait_for_output_contains(app.clone(), "runtimefork", "--event-stream").await;
        restored_text = output["output"].as_str().unwrap().to_owned();
        if restored_text
            .matches("ids:runtimefork:runtimefork:false")
            .count()
            >= 2
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        restored_text
            .matches("ids:runtimefork:runtimefork:false")
            .count()
            >= 2,
        "restore should launch a second codex-fork process; output={restored_text:?}"
    );
    assert!(restored_text.contains("--dangerously-bypass-approvals-and-sandbox"));
    assert!(restored_text.contains("resume provider-thread-123"));
    assert!(restored_text.contains("--event-schema-version 7"));
    assert!(restored_text.contains("--model gpt-default"));
    assert!(restored_text.contains("-c model_reasoning_effort=ultra"));
}

#[tokio::test]
async fn runtime_launch_recovery_finalizes_codex_fork_identity_and_attribution() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let queue_db_path = queue_db_path_for_state_file(&state_file);
    let log_dir = unique_short_temp_dir("smrfr");
    let working_dir = unique_temp_path();
    fs::create_dir_all(&log_dir).unwrap();
    fs::create_dir_all(&working_dir).unwrap();
    let codex_binary = working_dir.join("fake-recovery-codex-fork");
    fs::write(
        &codex_binary,
        r#"#!/bin/sh
event_stream=""
previous=""
for arg in "$@"; do
  if [ "$previous" = "--event-stream" ]; then
    event_stream="$arg"
  fi
  previous="$arg"
done
printf '{"event_type":"thread/started","payload":{"thread":{"id":"recovered-provider-thread"}}}\n' >> "$event_stream"
while true; do sleep 1; done
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        let mut permissions = fs::metadata(&codex_binary).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&codex_binary, permissions).unwrap();
    }
    let tmux_socket = format!(
        "sm-rust-test-codex-fork-recovery-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let session_id = "recoverfork";
    let tmux_session = "sm-rust-codex-fork-recoverfork-0123456789ab";
    let log_file = core_log_file_path(&log_dir, session_id);
    fs::write(
        &state_file,
        serde_json::to_vec_pretty(&json!({
            "sessions": [{
                "id": session_id,
                "name": "codex-fork-recoverfork",
                "working_dir": working_dir.display().to_string(),
                "tmux_session": tmux_session,
                "tmux_socket_name": tmux_socket,
                "node": "primary",
                "provider": "codex-fork",
                "log_file": log_file.display().to_string(),
                "provider_resume_id": null,
                "session_credential_sha256": "old-credential",
                "status": "stopped",
                "stopped_at": "2026-08-11T00:00:00Z",
                "created_at": "2026-08-11T00:00:00Z",
                "last_activity": "2026-08-11T00:00:00Z"
            }],
            "session_runtime_launches": [{
                "id": "launchrecover1",
                "operation_kind": "create",
                "session_id": session_id,
                "tmux_session": tmux_session,
                "tmux_socket_name": tmux_socket,
                "working_dir": working_dir.display().to_string(),
                "log_file": log_file.display().to_string(),
                "provider": "codex-fork",
                "provider_resume_id": null,
                "credential_rotation_id": null,
                "initial_message": null,
                "model": null,
                "reasoning_effort": null,
                "credential_sha256": "old-credential",
                "status": "launching",
                "created_at": "2026-08-11T00:00:00Z",
                "updated_at": "2026-08-11T00:00:00Z",
                "failure_reason": null
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db_path.display().to_string(),
        },
        codex_fork: CodexForkLaunchConfig {
            command: codex_binary.display().to_string(),
            args: vec![],
            default_model: None,
            event_schema_version: 2,
            control_tmux_fallback_enabled: true,
            create_startup_timeout_seconds: 60,
        },
        rust_core: RustCoreConfig {
            runtime_enabled: true,
            log_dir: Some(log_dir.display().to_string()),
            tmux_socket_name: Some(tmux_socket.clone()),
            runtime_prompt_mode: Some("argv".to_owned()),
            runtime_start_settle_ms: Some(50),
            ..RustCoreConfig::default()
        },
        ..AppConfig::default()
    };

    let app = router(AppState::new(config));
    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    assert_eq!(state["session_runtime_launches"][0]["status"], "applied");
    assert_eq!(
        state["session_runtime_launches"][0]["provider_resume_id"],
        "recovered-provider-thread"
    );
    assert!(matches!(
        state["sessions"][0]["status"].as_str(),
        Some("running" | "idle")
    ));
    assert_eq!(
        state["sessions"][0]["provider_resume_id"],
        "recovered-provider-thread"
    );
    let connection = Connection::open(state_file.with_extension("usage.db")).unwrap();
    let attributed_provider_session: String = connection
        .query_row(
            "SELECT provider_session_id FROM seat_sessions WHERE seat_id = 'recoverfork'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(attributed_provider_session, "recovered-provider-thread");
    // Startup recovery resumes monitoring at the existing stream's end. Emit
    // fresh root-thread events only after AppState has installed that monitor.
    let (event_path, _) = codex_fork_artifact_paths(&log_dir, session_id);
    let mut event_stream = fs::OpenOptions::new()
        .append(true)
        .open(event_path)
        .unwrap();
    let (status, session) = get_json(app.clone(), "/sessions/recoverfork").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(session["status"], "running");
    for (event_type, expected_status) in [
        ("turn_complete", "idle"),
        ("turn_started", "running"),
        ("turn_complete", "idle"),
    ] {
        writeln!(
            event_stream,
            "{}",
            json!({
                "schema_version": 2,
                "session_id": "recovered-provider-thread",
                "event_type": event_type,
                "payload": {}
            })
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let (status, session) = get_json(app.clone(), "/sessions/recoverfork").await;
            assert_eq!(status, StatusCode::OK);
            if session["status"] == expected_status {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "recovered event monitor did not apply {event_type}: {session}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

#[tokio::test]
async fn runtime_core_codex_fork_sanitizes_artifact_paths() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&log_dir).unwrap();
    fs::create_dir_all(&working_dir).unwrap();
    let codex_binary = working_dir.join("fake-codex-fork");
    fs::write(
        &codex_binary,
        r#"#!/bin/sh
event_stream=""
previous=""
for arg in "$@"; do
  if [ "$previous" = "--event-stream" ]; then
    event_stream="$arg"
  fi
  previous="$arg"
done
if [ -n "$event_stream" ]; then
  printf '{"event_type":"thread/started","payload":{"thread_id":"safe-provider-thread"}}\n' >> "$event_stream"
fi
sleep 0.2
printf 'argv:%s\n' "$*"
while true; do sleep 1; done
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        let mut permissions = fs::metadata(&codex_binary).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&codex_binary, permissions).unwrap();
    }
    let raw_session_id = "../runtimefork";
    let (event_path, control_path) = codex_fork_artifact_paths(&log_dir, raw_session_id);
    let unsafe_event_path = log_dir.join("../runtimefork.codex-fork.events.jsonl");
    let tmux_socket = format!(
        "sm-rust-test-codex-fork-safe-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        codex_fork: CodexForkLaunchConfig {
            command: codex_binary.display().to_string(),
            args: vec![
                "-c".to_owned(),
                "check_for_update_on_startup=false".to_owned(),
            ],
            default_model: None,
            event_schema_version: 2,
            control_tmux_fallback_enabled: true,
            create_startup_timeout_seconds: 60,
        },
        rust_core: RustCoreConfig {
            runtime_enabled: true,
            log_dir: Some(log_dir.display().to_string()),
            tmux_socket_name: Some(tmux_socket),
            runtime_prompt_mode: Some("argv".to_owned()),
            runtime_start_settle_ms: Some(100),
            ..RustCoreConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, payload) = post_json(
        app,
        "/sessions",
        json!({
            "id": raw_session_id,
            "working_dir": working_dir.display().to_string(),
            "provider": "codex-fork"
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["id"], raw_session_id);
    let log_file = core_log_file_path(&log_dir, raw_session_id);
    let output_text = wait_for_file_contains(&log_file, "--event-stream").await;
    assert!(output_text.contains(&event_path.display().to_string()));
    assert!(output_text.contains(&control_path.display().to_string()));
    assert!(
        !output_text.contains("../runtimefork.codex-fork.events.jsonl"),
        "codex-fork artifact path must not include caller-controlled path separators"
    );
    assert!(
        !unsafe_event_path.exists(),
        "codex-fork launch must not create artifacts outside the configured log directory"
    );
}

#[tokio::test]
async fn runtime_core_rejects_remote_node_create_before_local_tmux_launch() {
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let app = runtime_app(&state_file, &log_dir, "sm-rust-test-remote-create");

    let (status, payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "runtimeremote",
            "working_dir": ".",
            "provider": "claude",
            "node": "macbook",
            "initial_message": "remote node should not launch locally"
        }),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        payload,
        json!({ "detail": "Rust runtime does not support remote node macbook" })
    );
    let (status, _) = get_json(app, "/sessions/runtimeremote").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn runtime_core_rejects_child_create_that_inherits_remote_parent_node() {
    let state_file = unique_temp_path();
    fs::write(
        &state_file,
        json!({
            "sessions": [
                {
                    "id": "remoteparent",
                    "name": "claude-remoteparent",
                    "working_dir": "/remote/repo",
                    "tmux_session": "claude-remoteparent",
                    "node": "macbook",
                    "provider": "claude",
                    "log_file": "/tmp/remoteparent.log",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00",
                    "last_activity": "2026-06-01T00:01:00"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let log_dir = unique_temp_path();
    let app = runtime_app(&state_file, &log_dir, "sm-rust-test-remote-child");

    let (status, payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "remotechild",
            "parent_session_id": "remoteparent",
            "provider": "claude",
            "initial_message": "child should inherit remote node and reject"
        }),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        payload,
        json!({ "detail": "Rust runtime does not support remote node macbook" })
    );
    let (status, _) = get_json(app, "/sessions/remotechild").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn runtime_core_rejects_remote_node_send_and_retire_without_mutating_state() {
    let state_file = unique_temp_path();
    fs::write(
        &state_file,
        json!({
            "sessions": [
                {
                    "id": "remoteruntime",
                    "name": "claude-remoteruntime",
                    "working_dir": "/repo",
                    "tmux_session": "claude-remoteruntime",
                    "node": "macbook",
                    "provider": "claude",
                    "log_file": "/tmp/remoteruntime.log",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00",
                    "last_activity": "2026-06-01T00:01:00"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let log_dir = unique_temp_path();
    let app = runtime_app(&state_file, &log_dir, "sm-rust-test-remote-existing");

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/remoteruntime/input",
        json!({ "text": "do not send to local tmux" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        payload,
        json!({ "detail": "Rust runtime does not support remote node macbook" })
    );

    let (status, payload) =
        post_json(app.clone(), "/sessions/remoteruntime/retire", json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        payload,
        json!({ "detail": "Rust runtime does not support remote node macbook" })
    );

    let (status, payload) = get_json(app, "/sessions/remoteruntime").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["node"], "macbook");
    assert_eq!(payload["status"], "running");
    assert_eq!(payload["stopped_at"], Value::Null);
}

#[tokio::test]
async fn runtime_core_fails_create_when_stdin_prompt_cannot_be_delivered() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-exit-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db_path_for_state_file(&state_file)
                .display()
                .to_string(),
        },
        rust_core: RustCoreConfig {
            runtime_enabled: true,
            log_dir: Some(log_dir.display().to_string()),
            tmux_socket_name: Some(tmux_socket.clone()),
            runtime_command: Some("/bin/sh -lc 'exit 0'".to_owned()),
            runtime_prompt_mode: Some("stdin".to_owned()),
            runtime_start_settle_ms: Some(100),
            ..RustCoreConfig::default()
        },
        ..AppConfig::default()
    }));

    let (status, payload) = post_json(
        app.clone(),
        "/sessions",
        json!({
            "id": "runtimeexited",
            "working_dir": working_dir.display().to_string(),
            "provider": "claude",
            "initial_message": "cannot be delivered"
        }),
    )
    .await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        payload,
        json!({ "detail": "tmux session exited before initial prompt could be delivered" })
    );
    let (status, _) = get_json(app, "/sessions/runtimeexited").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn session_output_tails_large_log_file_from_end() {
    let state_file = unique_temp_path();
    let log_file = unique_temp_path();
    fs::write(
        &log_file,
        format!(
            "{}\nlast retained line\nfinal retained line\n",
            "x".repeat(2 * 1024 * 1024)
        ),
    )
    .unwrap();
    fs::write(
        &state_file,
        json!({
            "sessions": [
                {
                    "id": "largeout",
                    "name": "claude-largeout",
                    "working_dir": "/repo",
                    "tmux_session": "claude-largeout",
                    "node": "primary",
                    "provider": "claude",
                    "log_file": log_file.display().to_string(),
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00",
                    "last_activity": "2026-06-01T00:01:00"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = get_json(app, "/sessions/largeout/output?lines=2").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload["output"],
        "last retained line\nfinal retained line\n"
    );
}

#[tokio::test]
async fn sessions_missing_state_file_returns_empty_list() {
    let state_file = unique_temp_path();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = get_json(app, "/sessions").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload, json!({ "sessions": [] }));
}

#[tokio::test]
async fn sessions_reject_public_host_when_google_auth_enabled() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file_and_auth(&state_file)));

    let (status, payload) = get_json_with_host(app, "/sessions", "sm.example.com").await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        payload,
        json!({
            "detail": "Authentication required",
            "login_url": "/auth/google/login?next=%2Fsessions"
        })
    );
}

#[tokio::test]
async fn sessions_allow_public_device_bearer_when_google_auth_enabled() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file_and_auth(&state_file)));
    let token = device_access_token("session-cookie-secret", "rajesh@example.com", "Rajesh");

    let (status, payload) = get_json_with_host_and_headers(
        app,
        "/sessions",
        "sm.example.com",
        &[("authorization", format!("Bearer {token}"))],
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["sessions"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn client_sessions_allow_public_browser_cookie_when_google_auth_enabled() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file_and_auth(&state_file)));
    let cookie = starlette_session_cookie(
        "session-cookie-secret",
        json!({
            "google_authenticated": true,
            "google_email": "rajesh@example.com",
            "google_name": "Rajesh"
        }),
    );

    let (status, payload) = get_json_with_host_and_headers(
        app,
        "/client/sessions",
        "sm.example.com",
        &[("cookie", format!("sm_auth={cookie}"))],
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["sessions"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn auth_session_reports_device_bearer_when_google_auth_enabled() {
    let token = device_access_token("session-cookie-secret", "rajesh@example.com", "Rajesh");
    let app = router(AppState::new(config_with_state_file_and_auth(
        &unique_temp_path(),
    )));

    let (status, payload) = get_json_with_host_and_headers(
        app,
        "/auth/session",
        "sm.example.com",
        &[("authorization", format!("Bearer {token}"))],
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload,
        json!({
            "enabled": true,
            "authenticated": true,
            "bypass": false,
            "email": "rajesh@example.com",
            "name": "Rajesh",
            "auth_type": "device_bearer"
        })
    );
}

#[tokio::test]
async fn client_sessions_allow_local_bypass_when_google_auth_enabled() {
    let state_file = write_session_fixture();
    let app = router(AppState::new(config_with_state_file_and_auth(&state_file)));

    let (status, payload) = get_json_with_host_and_peer(
        app,
        "/client/sessions",
        "localhost:8421",
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["sessions"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn sessions_project_top_level_registry_and_adoption_state() {
    let state_file = write_registry_fixture();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = get_json(app.clone(), "/sessions").await;

    assert_eq!(status, StatusCode::OK);
    let sessions = payload["sessions"].as_array().unwrap();
    let maintainer = sessions
        .iter()
        .find(|session| session["id"] == "em123456")
        .unwrap();
    let child = sessions
        .iter()
        .find(|session| session["id"] == "child001")
        .unwrap();
    assert_eq!(maintainer["aliases"], json!(["maintainer"]));
    assert_eq!(maintainer["is_maintainer"], true);
    assert_eq!(maintainer["friendly_name"], "maintainer");
    assert_eq!(child["aliases"], json!(["reviewer"]));
    assert_eq!(
        child["pending_adoption_proposals"],
        json!([
            {
                "id": "proposal1",
                "proposer_session_id": "em123456",
                "proposer_name": "maintainer",
                "target_session_id": "child001",
                "created_at": "2026-06-01T00:03:00",
                "status": "stale",
                "decided_at": null,
                "actionable": false,
                "failure_reason": "legacy adoption proposal requires a new consent request"
            }
        ])
    );

    let (status, payload) = get_json(app, "/registry").await;
    assert_eq!(status, StatusCode::OK);
    let roles = payload["registrations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["role"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(roles, vec!["maintainer", "reviewer"]);
    let raw_state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    assert!(raw_state["agent_registrations"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry["role"] == "maintainer" && entry["session_id"] == "em123456"));
}

#[tokio::test]
async fn reparent_request_requires_bound_credentials_and_dual_agent_consent() {
    let state_file = write_reparent_fixture();
    let mut config = config_with_state_file(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, payload) = post_json(
        app.clone(),
        "/sessions/child/reparent-requests",
        json!({
            "requester_session_id": "oldparent",
            "target_parent_session_id": "newparent"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(payload["detail"].as_str().unwrap().contains("Credential"));

    let (status, payload) = post_json_with_headers_and_peer(
        app.clone(),
        "/sessions/child/reparent-requests",
        json!({
            "requester_session_id": "oldparent",
            "target_parent_session_id": "newparent"
        }),
        &[("x-sm-session-credential", "new-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(payload["detail"]
        .as_str()
        .unwrap()
        .contains("does not match"));

    let (status, created) = post_json_with_headers_and_peer(
        app.clone(),
        "/sessions/child/reparent-requests",
        json!({
            "requester_session_id": "oldparent",
            "target_parent_session_id": "newparent"
        }),
        &[("x-sm-session-credential", "old-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["kind"], "single");
    assert_eq!(created["expected_parent_session_id"], "oldparent");
    assert_eq!(
        created["required_agent_approvals"],
        json!(["newparent", "oldparent"])
    );
    assert_eq!(created["required_human_approval"], false);
    assert_eq!(created["ready_to_apply"], false);
    let request_id = created["id"].as_str().unwrap();

    let (status, approved) = post_json_with_headers_and_peer(
        app.clone(),
        &format!("/reparent-requests/{request_id}/approve"),
        json!({ "requester_session_id": "newparent" }),
        &[("x-sm-session-credential", "new-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(approved["status"], "applied");
    assert_eq!(approved["apply_stage"], "applied");
    assert_eq!(approved["ready_to_apply"], false);
    assert_eq!(approved["approvals"].as_array().unwrap().len(), 2);

    let raw_state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let child = raw_state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "child")
        .unwrap();
    assert_eq!(child["parent_session_id"], "newparent");
    assert_eq!(raw_state["reparent_requests"][0]["status"], "applied");
    assert_eq!(raw_state["reparent_requests"][0]["ready_to_apply"], false);
}

#[tokio::test]
async fn reparent_request_rejects_unauthorized_cycles_and_overlapping_edges() {
    let state_file = write_reparent_fixture();
    let mut config = config_with_state_file(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, payload) = post_json_with_headers_and_peer(
        app.clone(),
        "/sessions/child/reparent-requests",
        json!({
            "requester_session_id": "unrelated",
            "target_parent_session_id": "newparent"
        }),
        &[("x-sm-session-credential", "unrelated-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(payload["detail"]
        .as_str()
        .unwrap()
        .contains("current parent"));

    let (status, payload) = post_json_with_headers_and_peer(
        app.clone(),
        "/sessions/child/reparent-requests",
        json!({
            "requester_session_id": "oldparent",
            "target_parent_session_id": "grandchild"
        }),
        &[("x-sm-session-credential", "old-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(payload["detail"].as_str().unwrap().contains("cycle"));

    let (status, created) = post_json_with_headers_and_peer(
        app.clone(),
        "/sessions/child/reparent-requests",
        json!({
            "requester_session_id": "newparent",
            "target_parent_session_id": "newparent"
        }),
        &[("x-sm-session-credential", "new-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(!created["id"].as_str().unwrap().is_empty());

    let (status, payload) = post_json_with_headers_and_peer(
        app,
        "/sessions/child/reparent-requests",
        json!({
            "requester_session_id": "oldparent",
            "target_parent_session_id": "unrelated"
        }),
        &[("x-sm-session-credential", "old-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(payload["detail"]
        .as_str()
        .unwrap()
        .contains("already controls"));
}

#[tokio::test]
async fn reparent_request_reserves_failed_post_quiesce_edges() {
    let state_file = write_reparent_fixture();
    let mut config = config_with_state_file(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, created) = post_json_with_headers_and_peer(
        app.clone(),
        "/sessions/child/reparent-requests",
        json!({
            "requester_session_id": "oldparent",
            "target_parent_session_id": "newparent"
        }),
        &[("x-sm-session-credential", "old-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let mut raw_state: Value =
        serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    raw_state["reparent_requests"][0]["status"] = json!("failed");
    raw_state["reparent_requests"][0]["apply_stage"] = json!("json_routing_quiesced");
    raw_state["reparent_requests"][0]["failure_reason"] = json!("fixture route failure");
    fs::write(&state_file, serde_json::to_vec_pretty(&raw_state).unwrap()).unwrap();

    let (status, payload) = post_json_with_headers_and_peer(
        app,
        "/sessions/child/reparent-requests",
        json!({
            "requester_session_id": "oldparent",
            "target_parent_session_id": "newparent"
        }),
        &[("x-sm-session-credential", "old-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(payload["detail"]
        .as_str()
        .unwrap()
        .contains(created["id"].as_str().unwrap()));
}

#[tokio::test]
async fn reparent_request_uses_human_gate_when_the_recorded_parent_is_not_live() {
    let state_file = write_reparent_fixture();
    let mut config = config_with_state_file(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, created) = post_json_with_headers_and_peer(
        app.clone(),
        "/sessions/orphan/reparent-requests",
        json!({
            "requester_session_id": "newparent",
            "target_parent_session_id": "newparent"
        }),
        &[("x-sm-session-credential", "new-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["expected_parent_session_id"], "stoppedparent");
    assert_eq!(created["expected_parent_is_live"], false);
    assert_eq!(created["required_agent_approvals"], json!(["newparent"]));
    assert_eq!(created["required_human_approval"], true);
    assert_eq!(created["ready_to_apply"], false);

    let request_id = created["id"].as_str().unwrap();
    let (status, repeated) = post_json_with_headers_and_peer(
        app.clone(),
        &format!("/reparent-requests/{request_id}/approve"),
        json!({ "requester_session_id": "newparent" }),
        &[("x-sm-session-credential", "new-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(repeated["status"], "pending");
    assert_eq!(repeated["ready_to_apply"], false);

    let (status, unauthorized) = post_json_with_headers_and_peer(
        app.clone(),
        &format!("/reparent-requests/{request_id}/human-approve"),
        json!({}),
        &[("host", "sm.example.com")],
        Some(SocketAddr::from(([203, 0, 113, 10], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        unauthorized["detail"],
        "Operator authentication is required"
    );

    let (status, human_approved) = post_json_with_headers_and_peer(
        app.clone(),
        &format!("/reparent-requests/{request_id}/human-approve"),
        json!({}),
        &[("host", "127.0.0.1")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(human_approved["status"], "applied");
    assert_eq!(human_approved["apply_stage"], "applied");
    assert_eq!(human_approved["ready_to_apply"], false);
    assert_eq!(human_approved["approvals"][1]["actor_kind"], "human");
    assert_eq!(human_approved["approvals"][1]["actor_id"], "local_bypass");

    let (status, repeated_human) = post_json_with_headers_and_peer(
        app.clone(),
        &format!("/reparent-requests/{request_id}/human-approve"),
        json!({}),
        &[("host", "127.0.0.1")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(repeated_human["approvals"].as_array().unwrap().len(), 2);

    let (status, conflicting) = post_json_with_headers_and_peer(
        app.clone(),
        &format!("/reparent-requests/{request_id}/reject"),
        json!({ "requester_session_id": "newparent" }),
        &[("x-sm-session-credential", "new-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(conflicting["detail"]
        .as_str()
        .unwrap()
        .contains("already approved"));

    let (status, conflicting_human) = post_json_with_headers_and_peer(
        app,
        &format!("/reparent-requests/{request_id}/human-reject"),
        json!({}),
        &[("host", "127.0.0.1")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(conflicting_human["detail"]
        .as_str()
        .unwrap()
        .contains("already approved"));
}

#[tokio::test]
async fn reparent_request_rejection_is_terminal_and_same_decision_is_idempotent() {
    let state_file = write_reparent_fixture();
    let mut config = config_with_state_file(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, created) = post_json_with_headers_and_peer(
        app.clone(),
        "/sessions/child/reparent-requests",
        json!({
            "requester_session_id": "oldparent",
            "target_parent_session_id": "newparent"
        }),
        &[("x-sm-session-credential", "old-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let request_id = created["id"].as_str().unwrap();

    for _ in 0..2 {
        let (status, rejected) = post_json_with_headers_and_peer(
            app.clone(),
            &format!("/reparent-requests/{request_id}/reject"),
            json!({ "requester_session_id": "newparent" }),
            &[("x-sm-session-credential", "new-token")],
            Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(rejected["status"], "rejected");
        assert_eq!(rejected["ready_to_apply"], false);
    }

    let (status, payload) = post_json_with_headers_and_peer(
        app,
        &format!("/reparent-requests/{request_id}/approve"),
        json!({ "requester_session_id": "newparent" }),
        &[("x-sm-session-credential", "new-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(payload["detail"]
        .as_str()
        .unwrap()
        .contains("already rejected"));
}

#[tokio::test]
async fn reparent_request_expiration_is_persisted_and_blocks_missing_approval() {
    let state_file = write_reparent_fixture();
    let mut config = config_with_state_file(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, created) = post_json_with_headers_and_peer(
        app.clone(),
        "/sessions/child/reparent-requests",
        json!({
            "requester_session_id": "oldparent",
            "target_parent_session_id": "newparent"
        }),
        &[("x-sm-session-credential", "old-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let request_id = created["id"].as_str().unwrap().to_owned();

    let mut raw_state: Value =
        serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    raw_state["reparent_requests"][0]["expires_at"] = json!("2020-01-01T00:00:00Z");
    fs::write(&state_file, serde_json::to_vec_pretty(&raw_state).unwrap()).unwrap();

    let (status, record) = get_json(app.clone(), &format!("/reparent-requests/{request_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(record["status"], "expired");
    assert_eq!(record["ready_to_apply"], false);

    let (status, payload) = post_json_with_headers_and_peer(
        app,
        &format!("/reparent-requests/{request_id}/approve"),
        json!({ "requester_session_id": "newparent" }),
        &[("x-sm-session-credential", "new-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::GONE);
    assert_eq!(payload["detail"], "Reparent request expired");
}

#[tokio::test]
async fn reparent_request_with_invalid_expiration_fails_closed() {
    let state_file = write_reparent_fixture();
    let mut config = config_with_state_file(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, created) = post_json_with_headers_and_peer(
        app.clone(),
        "/sessions/child/reparent-requests",
        json!({
            "requester_session_id": "oldparent",
            "target_parent_session_id": "newparent"
        }),
        &[("x-sm-session-credential", "old-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let request_id = created["id"].as_str().unwrap().to_owned();

    let mut raw_state: Value =
        serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    raw_state["reparent_requests"][0]["expires_at"] = json!("not-a-timestamp");
    fs::write(&state_file, serde_json::to_vec_pretty(&raw_state).unwrap()).unwrap();

    let (status, record) = get_json(app, &format!("/reparent-requests/{request_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(record["status"], "stale");
    assert_eq!(record["ready_to_apply"], false);
    assert_eq!(
        record["failure_reason"],
        "request expiry timestamp is invalid"
    );
}

#[tokio::test]
async fn reparent_request_read_marks_changed_topology_stale() {
    let state_file = write_reparent_fixture();
    let mut config = config_with_state_file(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, created) = post_json_with_headers_and_peer(
        app.clone(),
        "/sessions/child/reparent-requests",
        json!({
            "requester_session_id": "oldparent",
            "target_parent_session_id": "newparent"
        }),
        &[("x-sm-session-credential", "old-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let request_id = created["id"].as_str().unwrap().to_owned();

    let mut raw_state: Value =
        serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let child = raw_state["sessions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|session| session["id"] == "child")
        .unwrap();
    child["parent_session_id"] = json!("unrelated");
    fs::write(&state_file, serde_json::to_vec_pretty(&raw_state).unwrap()).unwrap();

    let (status, record) = get_json(app, &format!("/reparent-requests/{request_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(record["status"], "stale");
    assert_eq!(record["ready_to_apply"], false);
    assert!(record["failure_reason"]
        .as_str()
        .unwrap()
        .contains("parent changed"));
}

#[tokio::test]
async fn reparent_request_polls_are_snapshot_only_while_apply_lock_is_held() {
    let state_file = write_reparent_fixture();
    let mut config = config_with_state_file(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, created) = post_json_with_headers_and_peer(
        app.clone(),
        "/sessions/child/reparent-requests",
        json!({
            "requester_session_id": "oldparent",
            "target_parent_session_id": "newparent"
        }),
        &[("x-sm-session-credential", "old-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let request_id = created["id"].as_str().unwrap().to_owned();

    let before = fs::read(&state_file).unwrap();
    let before_modified = fs::metadata(&state_file).unwrap().modified().unwrap();
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(state_file.with_extension("reparent-apply.lock"))
        .unwrap();
    let _apply_lock = Flock::lock(lock_file, FlockArg::LockExclusive).unwrap();

    let polls = (0..32).map(|_| get_json(app.clone(), "/reparent-requests"));
    let detail_uri = format!("/reparent-requests/{request_id}");
    let detail = get_json(app.clone(), &detail_uri);
    let (collections, (detail_status, detail)) =
        tokio::time::timeout(Duration::from_millis(250), async {
            (futures_util::future::join_all(polls).await, detail.await)
        })
        .await
        .expect("reparent polls waited on the apply lock");
    for (status, payload) in collections {
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["requests"].as_array().unwrap().len(), 1);
    }
    assert_eq!(detail_status, StatusCode::OK);
    assert_eq!(detail["id"], request_id);
    assert_eq!(fs::read(&state_file).unwrap(), before);
    assert_eq!(
        fs::metadata(&state_file).unwrap().modified().unwrap(),
        before_modified
    );
}

#[tokio::test]
async fn idle_reparent_background_pass_does_not_rewrite_state() {
    let state_file = write_reparent_fixture();
    let queue_db = queue_db_path_for_state_file(&state_file);
    let mut config = config_with_state_file_and_queue(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let state = AppState::new(config);
    let app = router(state.clone());

    let (status, _) = post_json_with_headers_and_peer(
        app,
        "/sessions/child/reparent-requests",
        json!({
            "requester_session_id": "oldparent",
            "target_parent_session_id": "newparent"
        }),
        &[("x-sm-session-credential", "old-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(queued_message_texts(&queue_db, "newparent").len(), 1);

    let before = fs::read(&state_file).unwrap();
    let before_modified = fs::metadata(&state_file).unwrap().modified().unwrap();
    state.reconcile_reparent_background().unwrap();
    assert_eq!(fs::read(&state_file).unwrap(), before);
    assert_eq!(
        fs::metadata(&state_file).unwrap().modified().unwrap(),
        before_modified
    );
}

#[tokio::test]
async fn reparent_background_transition_persists_and_enqueues_terminal_intents() {
    let state_file = write_reparent_fixture();
    let queue_db = queue_db_path_for_state_file(&state_file);
    let mut config = config_with_state_file_and_queue(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let state = AppState::new(config);
    let app = router(state.clone());

    let (status, created) = post_json_with_headers_and_peer(
        app,
        "/sessions/child/reparent-requests",
        json!({
            "requester_session_id": "oldparent",
            "target_parent_session_id": "newparent"
        }),
        &[("x-sm-session-credential", "old-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let request_id = created["id"].as_str().unwrap();

    let mut raw_state: Value =
        serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    raw_state["reparent_requests"][0]["expires_at"] = json!("2020-01-01T00:00:00Z");
    fs::write(&state_file, serde_json::to_vec_pretty(&raw_state).unwrap()).unwrap();

    state.reconcile_reparent_background().unwrap();

    let raw_state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let record = &raw_state["reparent_requests"][0];
    assert_eq!(record["id"], request_id);
    assert_eq!(record["status"], "expired");
    let terminal_intents = record["notification_intents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|intent| intent["event"] == "terminal:expired")
        .collect::<Vec<_>>();
    assert_eq!(terminal_intents.len(), 2);
    assert!(terminal_intents
        .iter()
        .all(|intent| intent["enqueued_at"].as_str().is_some()));
    assert_eq!(queued_message_texts(&queue_db, "newparent").len(), 2);
    assert_eq!(queued_message_texts(&queue_db, "oldparent").len(), 1);
}

#[tokio::test]
async fn reparent_request_creation_persists_and_queues_exact_actionable_notification() {
    let state_file = write_reparent_fixture();
    let queue_db = queue_db_path_for_state_file(&state_file);
    let mut config = config_with_state_file_and_queue(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, created) = post_json_with_headers_and_peer(
        app.clone(),
        "/sessions/child/reparent-requests",
        json!({
            "requester_session_id": "oldparent",
            "target_parent_session_id": "newparent"
        }),
        &[("x-sm-session-credential", "old-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let request_id = created["id"].as_str().unwrap();

    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let intents = state["reparent_requests"][0]["notification_intents"]
        .as_array()
        .unwrap();
    assert_eq!(intents.len(), 1);
    assert_eq!(intents[0]["recipient_session_id"], "newparent");
    assert!(intents[0]["enqueued_at"].as_str().is_some());

    let messages = queued_message_texts(&queue_db, "newparent");
    assert_eq!(messages.len(), 1);
    let message = &messages[0];
    assert!(message.contains(&format!("single request {request_id} from oldparent")));
    assert!(message.contains("child: oldparent -> newparent"));
    assert!(message.contains(&format!("sm reparent approve {request_id}")));
    assert!(message.contains(&format!("sm reparent reject {request_id}")));

    let (status, scoped) = get_json_with_host_and_headers(
        app,
        "/reparent-requests",
        "localhost",
        &[
            ("x-sm-session-id", "unrelated".to_owned()),
            ("x-sm-session-credential", "unrelated-token".to_owned()),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(scoped["requests"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn reparent_request_projects_a_same_edge_winner_as_durable_supersession() {
    let state_file = write_reparent_fixture();
    let mut config = config_with_state_file(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, loser) = post_json_with_headers_and_peer(
        app.clone(),
        "/sessions/child/reparent-requests",
        json!({
            "requester_session_id": "oldparent",
            "target_parent_session_id": "newparent"
        }),
        &[("x-sm-session-credential", "old-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let loser_id = loser["id"].as_str().unwrap().to_owned();

    // Reproduce a request that was advertised before another same-edge request
    // won. The old request must remain addressable rather than becoming a 404.
    let mut state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    state["reparent_requests"][0]["created_at"] = json!("2026-08-18T00:59:00Z");
    let mut winner = state["reparent_requests"][0].clone();
    winner["id"] = json!("winner01");
    winner["status"] = json!("applied");
    winner["ready_to_apply"] = json!(false);
    winner["applied_at"] = json!("2026-08-18T01:00:00Z");
    winner["decided_at"] = json!("2026-08-18T01:00:00Z");
    state["reparent_requests"]
        .as_array_mut()
        .unwrap()
        .push(winner);
    state["sessions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|session| session["id"] == "child")
        .unwrap()["parent_session_id"] = json!("newparent");
    fs::write(&state_file, serde_json::to_vec_pretty(&state).unwrap()).unwrap();

    let (status, projected) =
        get_json(app.clone(), &format!("/reparent-requests/{loser_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(projected["status"], "superseded");
    assert_eq!(projected["superseded_by_request_id"], "winner01");
    assert!(projected["failure_reason"]
        .as_str()
        .unwrap()
        .contains("winner01"));

    let (status, response) = post_json_with_headers_and_peer(
        app,
        &format!("/reparent-requests/{loser_id}/approve"),
        json!({ "requester_session_id": "newparent" }),
        &[("x-sm-session-credential", "new-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(response["detail"].as_str().unwrap().contains("winner01"));
}

#[tokio::test]
async fn reparent_request_does_not_supersede_from_an_unrelated_historical_plan() {
    let state_file = write_reparent_fixture();
    let mut config = config_with_state_file(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, loser) = post_json_with_headers_and_peer(
        app.clone(),
        "/sessions/child/reparent-requests",
        json!({
            "requester_session_id": "oldparent",
            "target_parent_session_id": "newparent"
        }),
        &[("x-sm-session-credential", "old-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let loser_id = loser["id"].as_str().unwrap();

    let mut state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    state["reparent_requests"][0]["created_at"] = json!("2026-08-18T00:59:00Z");
    let mut historical = state["reparent_requests"][0].clone();
    historical["id"] = json!("oldwinner");
    historical["status"] = json!("applied");
    historical["ready_to_apply"] = json!(false);
    historical["applied_at"] = json!("2026-08-18T01:00:00Z");
    // Same child/destination but a different immutable topology plan.
    historical["topology_fingerprint"] = json!("different-historical-plan");
    state["reparent_requests"]
        .as_array_mut()
        .unwrap()
        .push(historical);
    state["sessions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|session| session["id"] == "newparent")
        .unwrap()["status"] = json!("stopped");
    fs::write(&state_file, serde_json::to_vec_pretty(&state).unwrap()).unwrap();

    let (status, projected) = get_json(app, &format!("/reparent-requests/{loser_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(projected["status"], "stale");
    assert!(projected["superseded_by_request_id"].is_null());
}

#[tokio::test]
async fn reparent_request_immediately_delivers_approval_prompt_to_an_idle_runtime() {
    if !tmux_available() {
        return;
    }
    let state_file = unique_temp_path();
    let queue_db = queue_db_path_for_state_file(&state_file);
    let log_dir = unique_temp_path();
    let working_dir = unique_temp_path();
    fs::create_dir_all(&working_dir).unwrap();
    let tmux_socket = format!(
        "sm-rust-test-reparent-notify-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let _tmux_guard = TestTmuxSocket(tmux_socket.clone());
    let app = runtime_app(&state_file, &log_dir, &tmux_socket);

    for (id, parent) in [
        ("notifyold", None),
        ("notifynew", None),
        ("notifychild", Some("notifyold")),
    ] {
        let mut payload = json!({
            "id": id,
            "working_dir": working_dir.display().to_string(),
            "provider": "claude",
            "initial_message": format!("initial {id}")
        });
        if let Some(parent) = parent {
            payload["parent_session_id"] = json!(parent);
        }
        let (status, _) = post_json(app.clone(), "/sessions", payload).await;
        assert_eq!(status, StatusCode::OK);
        wait_for_output_contains(app.clone(), id, &format!("runtime:initial {id}")).await;
    }

    let mut state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    for session in state["sessions"].as_array_mut().unwrap() {
        let credential = match session["id"].as_str().unwrap() {
            "notifyold" => "notify-old-token",
            "notifynew" => "notify-new-token",
            "notifychild" => "notify-child-token",
            other => panic!("unexpected session {other}"),
        };
        session["session_credential_sha256"] = json!(session_credential_hash(credential));
    }
    fs::write(&state_file, serde_json::to_vec_pretty(&state).unwrap()).unwrap();

    let (status, _) = post_json(
        app.clone(),
        "/hooks/claude",
        json!({
            "hook_event_name": "Stop",
            "session_manager_id": "notifynew"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, created) = post_json_with_headers_and_peer(
        app.clone(),
        "/sessions/notifychild/reparent-requests",
        json!({
            "requester_session_id": "notifyold",
            "target_parent_session_id": "notifynew"
        }),
        &[("x-sm-session-credential", "notify-old-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let request_id = created["id"].as_str().unwrap();
    wait_for_output_contains(
        app,
        "notifynew",
        &format!("sm reparent approve {request_id}"),
    )
    .await;

    let delivered: (i64, String) = Connection::open(queue_db)
        .unwrap()
        .query_row(
            r#"
            SELECT delivered_at IS NOT NULL, message_category
            FROM message_queue
            WHERE target_session_id = 'notifynew'
              AND message_category = 'reparent'
            "#,
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(delivered, (1, "reparent".to_owned()));
}

#[tokio::test]
async fn reparent_tree_dry_run_reports_exact_plan_without_persisting_a_request() {
    let state_file = write_reparent_tree_fixture();
    let mut config = config_with_state_file(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, preview) = post_json_with_headers_and_peer(
        app,
        "/sessions/source01/reparent-tree-requests",
        json!({
            "requester_session_id": "source01",
            "target_session_id": "target01",
            "dry_run": true
        }),
        &[("x-sm-session-credential", "source-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(preview["kind"], "tree");
    assert_eq!(
        preview["frozen_live_child_ids"],
        json!(["target01", "sibling01"])
    );
    assert_eq!(
        preview["edge_changes"],
        json!([
            {
                "session_id": "target01",
                "expected_parent_session_id": "source01",
                "new_parent_session_id": "grand001"
            },
            {
                "session_id": "source01",
                "expected_parent_session_id": "grand001",
                "new_parent_session_id": "target01"
            },
            {
                "session_id": "sibling01",
                "expected_parent_session_id": "source01",
                "new_parent_session_id": "target01"
            }
        ])
    );
    assert_eq!(
        preview["required_agent_approvals"],
        json!(["grand001", "source01", "target01"])
    );
    assert_eq!(preview["required_human_approval"], false);
    assert!(preview["blockers"].as_array().unwrap().is_empty());
    assert_eq!(preview["json_routing_changes"].as_array().unwrap().len(), 6);
    assert!(preview["queue_routing_changes"]
        .as_array()
        .unwrap()
        .is_empty());

    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    assert!(state["reparent_requests"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn reparent_tree_dry_run_rejects_an_overlapping_active_request_like_apply() {
    let state_file = write_reparent_tree_fixture();
    let mut config = config_with_state_file(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, active) = post_json_with_headers_and_peer(
        app.clone(),
        "/sessions/sibling01/reparent-requests",
        json!({
            "requester_session_id": "source01",
            "target_parent_session_id": "grand001"
        }),
        &[("x-sm-session-credential", "source-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let active_id = active["id"].as_str().unwrap();

    let (status, rejection) = post_json_with_headers_and_peer(
        app,
        "/sessions/source01/reparent-tree-requests",
        json!({
            "requester_session_id": "source01",
            "target_session_id": "target01",
            "dry_run": true
        }),
        &[("x-sm-session-credential", "source-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;

    assert_eq!(status, StatusCode::CONFLICT);
    let detail = rejection["detail"].as_str().unwrap();
    assert!(detail.contains(active_id));
    assert!(detail.contains("sibling01"));

    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    assert_eq!(state["reparent_requests"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn reparent_tree_dry_run_rejects_an_unrelated_authenticated_session() {
    let state_file = write_reparent_tree_fixture();
    let mut state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    state["sessions"].as_array_mut().unwrap().push(json!({
        "id": "outsider",
        "name": "claude-outsider",
        "working_dir": "/repo",
        "tmux_session": "claude-outsider",
        "provider": "claude",
        "status": "running",
        "created_at": "2026-06-01T00:00:00Z",
        "last_activity": "2026-06-01T00:01:00Z",
        "session_credential_sha256": session_credential_hash("outsider-token")
    }));
    fs::write(&state_file, serde_json::to_vec_pretty(&state).unwrap()).unwrap();
    let mut config = config_with_state_file(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, payload) = post_json_with_headers_and_peer(
        app,
        "/sessions/source01/reparent-tree-requests",
        json!({
            "requester_session_id": "outsider",
            "target_session_id": "target01",
            "dry_run": true
        }),
        &[("x-sm-session-credential", "outsider-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(payload["detail"]
        .as_str()
        .unwrap()
        .contains("source, target, or live source parent"));
}

#[tokio::test]
async fn reparent_tree_requires_all_agents_and_moves_only_frozen_live_children() {
    let state_file = write_reparent_tree_fixture();
    let mut config = config_with_state_file(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, created) = post_json_with_headers_and_peer(
        app.clone(),
        "/sessions/source01/reparent-tree-requests",
        json!({
            "requester_session_id": "source01",
            "target_session_id": "target01"
        }),
        &[("x-sm-session-credential", "source-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["ready_to_apply"], false);
    let request_id = created["id"].as_str().unwrap();

    let (status, target_approved) = post_json_with_headers_and_peer(
        app.clone(),
        &format!("/reparent-requests/{request_id}/approve"),
        json!({ "requester_session_id": "target01" }),
        &[("x-sm-session-credential", "target-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(target_approved["status"], "pending");

    let (status, applied) = post_json_with_headers_and_peer(
        app,
        &format!("/reparent-requests/{request_id}/approve"),
        json!({ "requester_session_id": "grand001" }),
        &[("x-sm-session-credential", "grand-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(applied["status"], "applied");

    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let parent = |id: &str| {
        state["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|session| session["id"] == id)
            .and_then(|session| session["parent_session_id"].as_str())
    };
    assert_eq!(parent("target01"), Some("grand001"));
    assert_eq!(parent("source01"), Some("target01"));
    assert_eq!(parent("sibling01"), Some("target01"));
    assert_eq!(parent("stopped01"), Some("source01"));
    for (child, expected) in [
        ("target01", "grand001"),
        ("source01", "target01"),
        ("sibling01", "target01"),
    ] {
        let session = state["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|session| session["id"] == child)
            .unwrap();
        assert_eq!(session["context_monitor_notify"], expected);
        assert_eq!(session["context_monitor_enabled"], true);
        let wake = state["retained_parent_wake_registrations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|wake| wake["child_session_id"] == child)
            .unwrap();
        assert_eq!(wake["parent_session_id"], expected);
        assert_eq!(wake["is_active"], true);
    }
}

#[tokio::test]
async fn reparent_tree_stales_when_the_frozen_live_child_set_changes() {
    let state_file = write_reparent_tree_fixture();
    let mut config = config_with_state_file(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, created) = post_json_with_headers_and_peer(
        app.clone(),
        "/sessions/source01/reparent-tree-requests",
        json!({
            "requester_session_id": "source01",
            "target_session_id": "target01"
        }),
        &[("x-sm-session-credential", "source-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let mut state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    state["sessions"].as_array_mut().unwrap().push(json!({
        "id": "latechild",
        "name": "claude-latechild",
        "working_dir": "/repo",
        "tmux_session": "claude-latechild",
        "provider": "claude",
        "status": "running",
        "created_at": "2026-06-01T00:00:00Z",
        "last_activity": "2026-06-01T00:01:00Z",
        "parent_session_id": "source01"
    }));
    fs::write(&state_file, serde_json::to_vec_pretty(&state).unwrap()).unwrap();

    let (status, record) = get_json(
        app,
        &format!("/reparent-requests/{}", created["id"].as_str().unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(record["status"], "stale");
    assert!(record["failure_reason"]
        .as_str()
        .unwrap()
        .contains("live-child set changed"));
}

#[tokio::test]
async fn reparent_tree_promotes_a_root_child_without_stranding_parent_routes() {
    let state_file = write_reparent_tree_fixture();
    let mut state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let source = state["sessions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|session| session["id"] == "source01")
        .unwrap();
    source["parent_session_id"] = Value::Null;
    source["context_monitor_enabled"] = json!(false);
    source["context_monitor_notify"] = Value::Null;
    state["sessions"]
        .as_array_mut()
        .unwrap()
        .retain(|session| session["id"] != "grand001");
    state["retained_parent_wake_registrations"]
        .as_array_mut()
        .unwrap()
        .retain(|wake| wake["child_session_id"] != "source01");
    fs::write(&state_file, serde_json::to_vec_pretty(&state).unwrap()).unwrap();

    let mut config = config_with_state_file(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));
    let (status, created) = post_json_with_headers_and_peer(
        app.clone(),
        "/sessions/source01/reparent-tree-requests",
        json!({
            "requester_session_id": "source01",
            "target_session_id": "target01"
        }),
        &[("x-sm-session-credential", "source-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        created["required_agent_approvals"],
        json!(["source01", "target01"])
    );
    assert_eq!(created["required_human_approval"], false);

    let (status, applied) = post_json_with_headers_and_peer(
        app,
        &format!(
            "/reparent-requests/{}/approve",
            created["id"].as_str().unwrap()
        ),
        json!({ "requester_session_id": "target01" }),
        &[("x-sm-session-credential", "target-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(applied["status"], "applied");

    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let target = state["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == "target01")
        .unwrap();
    assert!(target["parent_session_id"].is_null());
    assert!(target["context_monitor_notify"].is_null());
    assert_eq!(target["context_monitor_enabled"], false);
    let target_wake = state["retained_parent_wake_registrations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|wake| wake["child_session_id"] == "target01")
        .unwrap();
    assert_eq!(target_wake["parent_session_id"], "source01");
    assert_eq!(target_wake["is_active"], false);
}

#[tokio::test]
async fn reparent_tree_atomically_succeeds_between_owner_started_peer_roots() {
    let state_file = write_reparent_tree_fixture();
    let mut state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let sessions = state["sessions"].as_array_mut().unwrap();
    for session_id in ["source01", "target01"] {
        let session = sessions
            .iter_mut()
            .find(|session| session["id"] == session_id)
            .unwrap();
        session["parent_session_id"] = Value::Null;
        session["context_monitor_enabled"] = json!(false);
        session["context_monitor_notify"] = Value::Null;
    }
    sessions.retain(|session| session["id"] != "grand001");
    state["retained_parent_wake_registrations"]
        .as_array_mut()
        .unwrap()
        .retain(|wake| {
            wake["child_session_id"] != "source01" && wake["child_session_id"] != "target01"
        });
    fs::write(&state_file, serde_json::to_vec_pretty(&state).unwrap()).unwrap();

    let mut config = config_with_state_file(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));
    let (status, created) = post_json_with_headers_and_peer(
        app.clone(),
        "/sessions/source01/reparent-tree-requests",
        json!({
            "requester_session_id": "source01",
            "target_session_id": "target01"
        }),
        &[("x-sm-session-credential", "source-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["peer_root_succession"], true);
    assert_eq!(
        created["required_agent_approvals"],
        json!(["source01", "target01"])
    );

    let (status, applied) = post_json_with_headers_and_peer(
        app,
        &format!(
            "/reparent-requests/{}/approve",
            created["id"].as_str().unwrap()
        ),
        json!({ "requester_session_id": "target01" }),
        &[("x-sm-session-credential", "target-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(applied["status"], "applied");

    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let parent = |id: &str| {
        state["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|session| session["id"] == id)
            .and_then(|session| session["parent_session_id"].as_str())
    };
    assert_eq!(parent("target01"), None);
    assert_eq!(parent("source01"), Some("target01"));
    assert_eq!(parent("sibling01"), Some("target01"));
    assert_eq!(parent("stopped01"), Some("source01"));
}

#[tokio::test]
async fn reparent_tree_detaches_a_stopped_parent_and_consecutive_rotations_need_no_human() {
    let state_file = write_reparent_tree_fixture();
    let mut state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let grandparent = state["sessions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|session| session["id"] == "grand001")
        .unwrap();
    grandparent["status"] = json!("stopped");
    fs::write(&state_file, serde_json::to_vec_pretty(&state).unwrap()).unwrap();

    let mut config = config_with_state_file(&state_file);
    config.rust_core.fixture_writes_enabled = true;
    let app = router(AppState::new(config));

    let (status, preview) = post_json_with_headers_and_peer(
        app.clone(),
        "/sessions/source01/reparent-tree-requests",
        json!({
            "requester_session_id": "source01",
            "target_session_id": "target01",
            "dry_run": true
        }),
        &[("x-sm-session-credential", "source-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(preview["required_human_approval"], false);
    assert_eq!(
        preview["required_agent_approvals"],
        json!(["source01", "target01"])
    );
    assert_eq!(
        preview["edge_changes"][0]["new_parent_session_id"],
        Value::Null
    );
    assert_eq!(
        preview["edge_changes"][1]["expected_parent_session_id"],
        "grand001"
    );

    let (status, first) = post_json_with_headers_and_peer(
        app.clone(),
        "/sessions/source01/reparent-tree-requests",
        json!({
            "requester_session_id": "source01",
            "target_session_id": "target01"
        }),
        &[("x-sm-session-credential", "source-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(first["required_human_approval"], false);
    assert_eq!(
        first["required_agent_approvals"],
        json!(["source01", "target01"])
    );
    assert_eq!(first["expected_parent_session_id"], "grand001");
    assert_eq!(first["expected_parent_is_live"], false);
    assert_eq!(first["detach_non_live_parent"], true);

    let (status, first_applied) = post_json_with_headers_and_peer(
        app.clone(),
        &format!(
            "/reparent-requests/{}/approve",
            first["id"].as_str().unwrap()
        ),
        json!({ "requester_session_id": "target01" }),
        &[("x-sm-session-credential", "target-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first_applied["status"], "applied");

    let (status, second) = post_json_with_headers_and_peer(
        app.clone(),
        "/sessions/target01/reparent-tree-requests",
        json!({
            "requester_session_id": "target01",
            "target_session_id": "sibling01"
        }),
        &[("x-sm-session-credential", "target-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(second["required_human_approval"], false);
    assert_eq!(
        second["required_agent_approvals"],
        json!(["sibling01", "target01"])
    );
    assert_eq!(second["expected_parent_session_id"], Value::Null);

    let (status, second_applied) = post_json_with_headers_and_peer(
        app,
        &format!(
            "/reparent-requests/{}/approve",
            second["id"].as_str().unwrap()
        ),
        json!({ "requester_session_id": "sibling01" }),
        &[("x-sm-session-credential", "sibling-token")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second_applied["status"], "applied");

    let state: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
    let parent = |id: &str| {
        state["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|session| session["id"] == id)
            .and_then(|session| session["parent_session_id"].as_str())
    };
    assert_eq!(parent("sibling01"), None);
    assert_eq!(parent("target01"), Some("sibling01"));
    assert_eq!(parent("source01"), Some("sibling01"));
    assert_eq!(
        state["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|session| session["id"] == "grand001")
            .unwrap()["status"],
        "stopped"
    );
}

fn config_with_state_file(state_file: &Path) -> AppConfig {
    AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        ..AppConfig::default()
    }
}

fn config_with_state_file_and_mobile_terminal(state_file: &Path) -> AppConfig {
    let mut config = config_with_state_file(state_file);
    config.external_access.public_http_host = Some("sm.example.com".to_owned());
    config.mobile_terminal.enabled = true;
    config.mobile_terminal.allowed_users.insert(
        "local_bypass".to_owned(),
        MobileTerminalUserConfig {
            interactive_shell_access: true,
            registered_device_keys: vec![MobileTerminalDeviceKeyConfig {
                id: "android-1".to_owned(),
                public_key: "-----BEGIN PUBLIC KEY-----\nfixture\n-----END PUBLIC KEY-----"
                    .to_owned(),
                enabled: true,
            }],
            ..MobileTerminalUserConfig::default()
        },
    );
    config
}

fn config_with_state_file_and_email(
    state_file: &Path,
    bridge_config: &Path,
    fixture_writes_enabled: bool,
) -> AppConfig {
    AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        email: EmailConfig {
            bridge_config: bridge_config.display().to_string(),
        },
        rust_core: RustCoreConfig {
            fixture_writes_enabled,
            ..RustCoreConfig::default()
        },
        ..AppConfig::default()
    }
}

fn config_with_state_file_and_queue(state_file: &Path) -> AppConfig {
    AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db_path_for_state_file(state_file)
                .display()
                .to_string(),
        },
        ..AppConfig::default()
    }
}

fn queue_db_path_for_state_file(state_file: &Path) -> PathBuf {
    state_file.with_extension("message_queue.db")
}

fn create_codex_review_request_fixture_db(path: &PathBuf) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE codex_review_request_registrations (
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
            is_active INTEGER DEFAULT 1
        );
        "#,
    )
    .unwrap();
    conn.execute(
        r#"
        INSERT INTO codex_review_request_registrations
            (id, repo, pr_number, requester_session_id, notify_session_id, steer, requested_head_sha,
             requested_at, latest_request_comment_id, latest_request_comment_url,
             latest_request_posted_at, attempt_count, next_retry_at,
             poll_interval_seconds, retry_interval_seconds, pickup_detected_at,
             pickup_source, review_landed_at, review_source, review_comment_id,
             review_url, last_polled_at, last_error, state, is_active)
        VALUES
            ('active-old', 'rajeshgoli/session-manager', 830, 'requester1', 'notify1', 'focus nodes', '1111111111111111111111111111111111111111',
             '2026-06-01T00:00:00', 111, 'https://example.com/comment/111',
             '2026-06-01T00:00:01', 2, '2026-06-01T00:10:00',
             30, 600, '2026-06-01T00:02:00',
             'issue_comment', '2026-06-01T00:03:00', 'pull_review', 222,
             'https://example.com/review/222', '2026-06-01T00:04:00', NULL, 'completed', 1),
            ('inactive', 'rajeshgoli/session-manager', 831, NULL, 'notify1', NULL, NULL,
             '2026-06-01T00:01:00', NULL, NULL,
             NULL, 1, NULL,
             30, 600, NULL,
             NULL, NULL, NULL, NULL,
             NULL, NULL, 'cancelled', 'cancelled', 0),
            ('active-new', 'rajeshgoli/other', 7, NULL, 'notify2', NULL, '1111111111111111111111111111111111111111',
             '2026-06-01T00:02:00', NULL, NULL,
             NULL, 1, NULL,
             45, 900, NULL,
             NULL, '2026-06-01T00:03:30', 'pull_review', 'R_kw123',
             'https://example.com/review/R_kw123', NULL, NULL, 'completed', 1)
        "#,
        [],
    )
    .unwrap();
}

fn create_active_codex_review_request_fixture_db(
    path: &PathBuf,
    request_id: &str,
    notify_session_id: &str,
    poll_interval_seconds: i64,
) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE codex_review_request_registrations (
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
            is_active INTEGER DEFAULT 1
        );
        "#,
    )
    .unwrap();
    conn.execute(
        r#"
        INSERT INTO codex_review_request_registrations
            (id, repo, pr_number, requester_session_id, notify_session_id, steer, requested_head_sha,
             requested_at, latest_request_comment_id, latest_request_comment_url,
             latest_request_posted_at, attempt_count, next_retry_at,
             poll_interval_seconds, retry_interval_seconds, pickup_detected_at,
             pickup_source, review_landed_at, review_source, review_comment_id,
             review_url, last_polled_at, last_error, state, is_active)
        VALUES
            (?1, 'rajeshgoli/session-manager', 971, 'requester1', ?2, 'recover watchers', '1111111111111111111111111111111111111111',
             strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), 4701290334,
             'https://github.com/rajeshgoli/session-manager/pull/971#issuecomment-4701290334',
             strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), 1,
             strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+15 minutes'),
             ?3, 600, NULL,
             NULL, NULL, NULL, NULL,
             NULL, NULL, NULL, 'active', 1)
        "#,
        rusqlite::params![request_id, notify_session_id, poll_interval_seconds],
    )
    .unwrap();
}

fn create_queue_jobs_fixture_db(state_dir: &PathBuf) {
    fs::create_dir_all(state_dir).unwrap();
    let conn = Connection::open(state_dir.join("queue_runner.db")).unwrap();
    sm_server::managed_artifacts::queue::init(&conn).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE queue_jobs (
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
            completion_notified_at TEXT
        );
        "#,
    )
    .unwrap();
    conn.execute(
        r#"
        INSERT INTO queue_jobs
            (id, type, label, requester_session_id, notify_session_id, cwd,
             argv_json, script_path, env_json, timeout_seconds, state,
             holding_reason, queued_at, started_at, finished_at, pid,
             process_group_id, exit_code, log_path, exit_code_path, wrapper_path,
             queued_notified_at, started_notified_at, completion_notified_at)
        VALUES
            ('job-pending', 'tests', 'cargo tests', 'requester1', 'notify1', '/repo',
             '["cargo","test"]', NULL, '{}', 900, 'pending',
             'memory', '2026-06-01T00:00:00', NULL, NULL, NULL,
             NULL, NULL, '/tmp/job-pending.log', NULL, NULL,
             NULL, NULL, NULL),
            ('job-running', 'perf', 'perf run', NULL, 'notify2', '/repo/perf',
             NULL, '/tmp/run-perf.sh', '{}', 2700, 'running',
             NULL, '2026-06-01T00:01:00', '2026-06-01T00:01:30', NULL, 4242,
             4242, NULL, '/tmp/job-running.log', NULL, NULL,
             NULL, NULL, NULL),
            ('job-succeeded', 'tests', 'done tests', 'requester1', 'notify1', '/repo',
             '["true"]', NULL, '{}', 900, 'succeeded',
             NULL, '2026-06-01T00:02:00', '2026-06-01T00:02:10', '2026-06-01T00:02:20', 4343,
             4343, 0, '/tmp/job-succeeded.log', NULL, NULL,
             NULL, NULL, NULL),
            ('job-failed', 'background', 'failed background', 'missing-requester', 'notify2', '/repo/bg',
             NULL, '/tmp/fail.sh', '{}', 3600, 'failed',
             NULL, '2026-06-01T00:03:00', '2026-06-01T00:03:10', '2026-06-01T00:03:20', 4444,
             4444, 2, '/tmp/job-failed.log', NULL, NULL,
             NULL, NULL, NULL)
        "#,
        [],
    )
    .unwrap();
}

fn create_tool_activity_fixture_db(path: &PathBuf) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE activity_spans (
            seat_id TEXT NOT NULL, source_ref TEXT NOT NULL,
            started_at_ms INTEGER NOT NULL, ended_at_ms INTEGER NOT NULL,
            kind TEXT NOT NULL, tool TEXT, item_id TEXT NOT NULL,
            PRIMARY KEY (source_ref, item_id)
        );
        INSERT INTO activity_spans VALUES
            ('run12345', 'transcript', 1780272120123, 1780272121000, 'shell', 'Bash', 'call-3'),
            ('run12345', 'transcript', 1780272000000, 1780272001000, 'edit', '', 'call-1'),
            ('run12345', 'transcript', 1780272060000, 1780272061000, 'read', NULL, 'call-2'),
            ('oldstate', 'other', 1780272240000, 1780272241000, 'read', 'Glob', 'other-call');
        "#,
    )
    .unwrap();
}

fn create_codex_events_fixture_db(path: &PathBuf) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE codex_session_events (
            session_id TEXT NOT NULL,
            seq INTEGER NOT NULL,
            timestamp TEXT NOT NULL,
            event_type TEXT NOT NULL,
            turn_id TEXT,
            payload_preview_json TEXT,
            PRIMARY KEY (session_id, seq)
        );
        INSERT INTO codex_session_events
            (session_id, seq, timestamp, event_type, turn_id, payload_preview_json)
        VALUES
            ('codexapp1', 1, '2026-06-01T00:01:00+00:00', 'turn_started', 'turn-a', '{"message":"start"}'),
            ('codexapp1', 2, '2026-06-01T00:02:00+00:00', 'item_started', 'turn-a', '{"tool_name":"Read"}'),
            ('codexapp1', 3, '2026-06-01T00:03:00+00:00', 'item_completed', 'turn-a', 'not-json'),
            ('codexapp1', 4, '2026-06-01T00:04:00+00:00', 'turn_completed', NULL, NULL),
            ('othercodex', 1, '2026-06-01T00:05:00+00:00', 'turn_started', 'turn-b', '{"ignored":true}');
        "#,
    )
    .unwrap();
}

fn create_codex_events_retention_gap_fixture_db(path: &PathBuf) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE codex_session_events (
            session_id TEXT NOT NULL,
            seq INTEGER NOT NULL,
            timestamp TEXT NOT NULL,
            event_type TEXT NOT NULL,
            turn_id TEXT,
            payload_preview_json TEXT,
            PRIMARY KEY (session_id, seq)
        );
        INSERT INTO codex_session_events
            (session_id, seq, timestamp, event_type, turn_id, payload_preview_json)
        VALUES
            ('retainedgap', 4, '2026-06-01T00:04:00+00:00', 'item_completed', 'turn-r', '{"tool_name":"Bash"}'),
            ('retainedgap', 5, '2026-06-01T00:05:00+00:00', 'turn_completed', 'turn-r', '{"ok":true}');
        "#,
    )
    .unwrap();
}

fn create_codex_pending_requests_fixture_db(path: &PathBuf) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE codex_pending_requests (
            request_id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            process_generation TEXT NOT NULL,
            rpc_request_id INTEGER,
            thread_id TEXT,
            turn_id TEXT,
            item_id TEXT,
            request_type TEXT NOT NULL,
            request_method TEXT NOT NULL,
            requested_at TEXT NOT NULL,
            expires_at TEXT,
            status TEXT NOT NULL,
            request_payload_json TEXT,
            resolved_payload_json TEXT,
            resolved_at TEXT,
            resolution_source TEXT,
            error_code TEXT,
            error_message TEXT
        );
        INSERT INTO codex_pending_requests
            (request_id, session_id, process_generation, rpc_request_id, thread_id,
             turn_id, item_id, request_type, request_method, requested_at, expires_at,
             status, request_payload_json, resolved_payload_json, resolved_at,
             resolution_source, error_code, error_message)
        VALUES
            ('req-pending', 'codexpending', 'gen-a', 7, 'thread-a',
             'turn-a', 'item-a', 'request_approval', 'item/commandExecution/requestApproval',
             '2026-06-01T00:00:00+00:00', '2026-06-01T00:05:00+00:00',
             'pending', '{"turnId":"turn-a"}', NULL, NULL,
             NULL, NULL, NULL),
            ('req-orphaned', 'codexpending', 'gen-old', 8, 'thread-b',
             'turn-b', 'item-b', 'request_user_input', 'item/tool/requestUserInput',
             '2026-06-01T00:01:00+00:00', '2026-06-01T00:06:00+00:00',
             'orphaned', '{"turnId":"turn-b"}', NULL, '2026-06-01T00:02:00+00:00',
             'policy', 'server_restarted', 'server restarted before request resolution'),
            ('req-resolved', 'codexpending', 'gen-a', 9, NULL,
             NULL, NULL, 'request_approval', 'item/fileChange/requestApproval',
             '2026-06-01T00:02:00+00:00', '2026-06-01T00:07:00+00:00',
             'resolved', '{}', '{"decision":"accept"}', '2026-06-01T00:03:00+00:00',
             'api', NULL, NULL),
            ('req-expired', 'codexpending', 'gen-a', 10, NULL,
             NULL, NULL, 'request_user_input', 'item/tool/requestUserInput',
             '2026-06-01T00:03:00+00:00', '2026-06-01T00:08:00+00:00',
             'expired', '{}', NULL, '2026-06-01T00:04:00+00:00',
             'policy', 'request_expired', 'request expired before explicit response'),
            ('req-other', 'othercodex', 'gen-a', 11, NULL,
             NULL, NULL, 'request_approval', 'item/commandExecution/requestApproval',
             '2026-06-01T00:04:00+00:00', '2026-06-01T00:09:00+00:00',
             'pending', '{}', NULL, NULL,
             NULL, NULL, NULL);
        "#,
    )
    .unwrap();
}

fn create_codex_activity_fixture_db(path: &PathBuf) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE codex_tool_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id TEXT NOT NULL,
            thread_id TEXT,
            turn_id TEXT,
            item_id TEXT,
            request_id TEXT,
            event_type TEXT NOT NULL,
            item_type TEXT,
            phase TEXT,
            command TEXT,
            cwd TEXT,
            exit_code INTEGER,
            file_path TEXT,
            diff_summary TEXT,
            approval_decision TEXT,
            latency_ms INTEGER,
            final_status TEXT,
            error_code TEXT,
            error_message TEXT,
            raw_payload_json TEXT,
            provider TEXT NOT NULL DEFAULT 'codex-app',
            schema_version INTEGER,
            created_at TEXT NOT NULL
        );
        INSERT INTO codex_tool_events
            (session_id, thread_id, turn_id, item_id, request_id, event_type,
             item_type, phase, command, cwd, exit_code, file_path, diff_summary,
             approval_decision, latency_ms, final_status, error_code, error_message,
             raw_payload_json, provider, schema_version, created_at)
        VALUES
            ('codexproj', 'thread-1', 'turn-1', 'item-1', NULL, 'started',
             'commandExecution', 'pre', 'pytest -q', '/repo', NULL, NULL, NULL,
             NULL, NULL, NULL, NULL, NULL,
             '{}', 'codex-app', 2, '2026-02-21T10:00:00+00:00'),
            ('codexproj', 'thread-1', 'turn-1', 'item-1', NULL, 'failed',
             'commandExecution', 'post', 'pytest -q', '/repo', 1, NULL, NULL,
             NULL, 5000, 'failed', 'nonzero', 'non-zero exit',
             '{}', 'codex-app', 2, '2026-02-21T10:00:05+00:00'),
            ('codexproj', 'thread-2', 'turn-2', 'item-2', 'req-1', 'approval_decision',
             'fileChange', 'post', NULL, '/repo', NULL, 'src/main.py', NULL,
             'accept', NULL, NULL, NULL, NULL,
             '{}', 'codex-app', 2, '2026-02-21T10:01:00+00:00'),
            ('otherproj', 'thread-x', 'turn-x', 'item-x', NULL, 'started',
             'commandExecution', 'pre', 'ignored', '/repo', NULL, NULL, NULL,
             NULL, NULL, NULL, NULL, NULL,
             '{}', 'codex-app', 2, '2026-02-21T10:02:00+00:00');
        "#,
    )
    .unwrap();
}

fn assert_python_naive_timestamp(value: &str) {
    assert!(
        value.contains('T'),
        "timestamp should use ISO separator: {value}"
    );
    assert!(!value.ends_with('Z'), "timestamp should be naive: {value}");
    assert!(
        value.len() > 10,
        "timestamp should include a date and time: {value}"
    );
    assert!(
        !value[10..].contains('+') && !value[10..].contains('-'),
        "timestamp should not include an offset: {value}"
    );
}

fn config_with_state_file_and_auth(state_file: &Path) -> AppConfig {
    AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        google_auth: GoogleAuthConfig {
            enabled: true,
            public_host: Some("sm.example.com".to_owned()),
            client_id: Some("web-client-id".to_owned()),
            android_client_id: Some("android-client-id".to_owned()),
            client_secret: Some("web-client-secret".to_owned()),
            redirect_uri: Some("https://sm.example.com/auth/google/callback".to_owned()),
            allowlist_emails: vec!["rajesh@example.com".to_owned()],
            session_cookie_secret: Some("session-cookie-secret".to_owned()),
            ..GoogleAuthConfig::default()
        },
        ..AppConfig::default()
    }
}

fn write_session_fixture() -> PathBuf {
    let path = unique_temp_path();
    let log_file = unique_temp_path();
    fs::write(
        &log_file,
        "fixture log line 1\nfixture log line 2\nfixture log line 3\n",
    )
    .unwrap();
    fs::write(
        &path,
        json!({
            "sessions": [
                {
                    "id": "run12345",
                    "name": "claude-run12345",
                    "working_dir": "/repo",
                    "tmux_session": "claude-run12345",
                    "tmux_socket_name": null,
                    "node": "primary",
                    "provider": "claude",
                    "log_file": log_file.display().to_string(),
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00",
                    "last_activity": "2026-06-01T00:01:00",
                    "friendly_name": "Runner",
                    "friendly_name_is_explicit": false,
                    "friendly_name_updated_at_ns": 10,
                    "native_title": "Runner Native",
                    "native_title_updated_at_ns": 20,
                    "current_task": "Working",
                    "tokens_used": 42,
                    "context_monitor_enabled": true
                },
                {
                    "id": "oldstate",
                    "name": "claude-oldstate",
                    "working_dir": "/repo",
                    "tmux_session": "claude-oldstate",
                    "log_file": "/tmp/oldstate.log",
                    "status": "waiting_permission",
                    "created_at": "2026-06-01T00:00:00",
                    "last_activity": "2026-06-01T00:01:00"
                },
                {
                    "id": "stop1234",
                    "name": "claude-stop1234",
                    "working_dir": "/repo",
                    "tmux_session": "claude-stop1234",
                    "log_file": "/tmp/stop1234.log",
                    "status": "stopped",
                    "created_at": "2026-06-01T00:00:00",
                    "last_activity": "2026-06-01T00:01:00",
                    "stopped_at": "2026-06-01T00:02:00"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    path
}

fn write_codex_app_session_fixture(session_id: &str) -> PathBuf {
    let path = unique_temp_path();
    fs::write(
        &path,
        json!({
            "sessions": [
                {
                    "id": session_id,
                    "name": format!("codex-app-{session_id}"),
                    "working_dir": "/repo",
                    "tmux_session": format!("codex-app-{session_id}"),
                    "tmux_socket_name": null,
                    "node": "primary",
                    "provider": "codex-app",
                    "log_file": format!("/tmp/{session_id}.log"),
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00",
                    "last_activity": "2026-06-01T00:01:00"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    path
}

fn write_completion_fixture() -> PathBuf {
    let path = unique_temp_path();
    fs::write(
        &path,
        json!({
            "sessions": [
                {
                    "id": "em001",
                    "name": "claude-em001",
                    "working_dir": "/repo",
                    "tmux_session": "claude-em001",
                    "log_file": "/tmp/em001.log",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00Z",
                    "last_activity": "2026-06-01T00:01:00Z",
                    "friendly_name": "em",
                    "is_em": true
                },
                {
                    "id": "em002",
                    "name": "claude-em002",
                    "working_dir": "/repo",
                    "tmux_session": "claude-em002",
                    "log_file": "/tmp/em002.log",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00Z",
                    "last_activity": "2026-06-01T00:01:00Z",
                    "friendly_name": "other-em",
                    "is_em": true
                },
                {
                    "id": "child001",
                    "name": "claude-child001",
                    "working_dir": "/repo",
                    "tmux_session": "claude-child001",
                    "log_file": "/tmp/child001.log",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00Z",
                    "last_activity": "2026-06-01T00:01:00Z",
                    "friendly_name": "worker-1",
                    "parent_session_id": "em001",
                    "agent_task_completed_at": null
                },
                {
                    "id": "fork001",
                    "name": "codex-fork-fork001",
                    "working_dir": "/repo",
                    "tmux_session": "codex-fork-fork001",
                    "log_file": "/tmp/fork001.log",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00Z",
                    "last_activity": "2026-06-01T00:01:00Z",
                    "provider": "codex-fork",
                    "parent_session_id": "em001"
                }
            ],
            "retained_remind_registrations": [
                {
                    "session_id": "child001",
                    "is_active": true
                }
            ],
            "retained_parent_wake_registrations": [
                {
                    "child_session_id": "child001",
                    "parent_session_id": "em001",
                    "period_seconds": 600,
                    "is_active": true
                }
            ],
            "retained_pending_messages": [],
            "retained_stop_notify_states": []
        })
        .to_string(),
    )
    .unwrap();
    path
}

fn write_registry_fixture() -> PathBuf {
    let path = unique_temp_path();
    fs::write(
        &path,
        json!({
            "sessions": [
                {
                    "id": "em123456",
                    "name": "claude-em123456",
                    "working_dir": "/repo",
                    "tmux_session": "claude-em123456",
                    "log_file": "/tmp/em123456.log",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00",
                    "last_activity": "2026-06-01T00:01:00",
                    "friendly_name": "em-ops",
                    "is_em": true
                },
                {
                    "id": "child001",
                    "name": "claude-child001",
                    "working_dir": "/repo",
                    "tmux_session": "claude-child001",
                    "log_file": "/tmp/child001.log",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00",
                    "last_activity": "2026-06-01T00:01:00"
                },
                {
                    "id": "deadrole",
                    "name": "claude-deadrole",
                    "working_dir": "/repo",
                    "tmux_session": "claude-deadrole",
                    "log_file": "/tmp/deadrole.log",
                    "status": "stopped",
                    "created_at": "2026-06-01T00:00:00",
                    "last_activity": "2026-06-01T00:01:00",
                    "stopped_at": "2026-06-01T00:02:00"
                }
            ],
            "maintainer_session_id": "em123456",
            "agent_registrations": [
                {
                    "role": "Reviewer",
                    "session_id": "child001",
                    "created_at": "2026-06-01T00:02:00"
                },
                {
                    "role": "Stale Role",
                    "session_id": "deadrole",
                    "created_at": "2026-06-01T00:02:30"
                }
            ],
            "adoption_proposals": [
                {
                    "id": "proposal1",
                    "proposer_session_id": "em123456",
                    "target_session_id": "child001",
                    "created_at": "2026-06-01T00:03:00",
                    "status": "pending",
                    "decided_at": null
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    path
}

fn write_reparent_fixture() -> PathBuf {
    let path = unique_temp_path();
    let session = |id: &str, status: &str, parent_session_id: Option<&str>, credential: &str| {
        let mut value = json!({
            "id": id,
            "name": format!("claude-{id}"),
            "working_dir": "/repo",
            "tmux_session": format!("claude-{id}"),
            "log_file": format!("/tmp/{id}.log"),
            "provider": "claude",
            "status": status,
            "created_at": "2026-06-01T00:00:00Z",
            "last_activity": "2026-06-01T00:01:00Z",
            "session_credential_sha256": session_credential_hash(credential)
        });
        if let Some(parent_session_id) = parent_session_id {
            value["parent_session_id"] = json!(parent_session_id);
        }
        value
    };
    fs::write(
        &path,
        serde_json::to_vec_pretty(&json!({
            "sessions": [
                session("oldparent", "running", None, "old-token"),
                session("newparent", "running", None, "new-token"),
                session("unrelated", "running", None, "unrelated-token"),
                session("child", "running", Some("oldparent"), "child-token"),
                session("grandchild", "running", Some("child"), "grandchild-token"),
                session("stoppedparent", "stopped", None, "stopped-token"),
                session("orphan", "running", Some("stoppedparent"), "orphan-token")
            ],
            "adoption_proposals": [
                {
                    "id": "legacy-proposal",
                    "proposer_session_id": "newparent",
                    "target_session_id": "child",
                    "created_at": "2026-06-01T00:02:00Z",
                    "status": "pending",
                    "decided_at": null
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    path
}

fn write_reparent_tree_fixture() -> PathBuf {
    let path = unique_temp_path();
    let session = |id: &str, status: &str, parent_session_id: Option<&str>, credential: &str| {
        let mut value = json!({
            "id": id,
            "name": format!("claude-{id}"),
            "working_dir": "/repo",
            "tmux_session": format!("claude-{id}"),
            "log_file": format!("/tmp/{id}.log"),
            "provider": "claude",
            "status": status,
            "created_at": "2026-06-01T00:00:00Z",
            "last_activity": "2026-06-01T00:01:00Z",
            "session_credential_sha256": session_credential_hash(credential)
        });
        if let Some(parent_session_id) = parent_session_id {
            value["parent_session_id"] = json!(parent_session_id);
            if status == "running" {
                value["context_monitor_enabled"] = json!(true);
                value["context_monitor_notify"] = json!(parent_session_id);
                value["context_monitor_notify_source"] = json!("parent_derived");
            }
        }
        value
    };
    fs::write(
        &path,
        serde_json::to_vec_pretty(&json!({
            "sessions": [
                session("grand001", "running", None, "grand-token"),
                session("source01", "running", Some("grand001"), "source-token"),
                session("target01", "running", Some("source01"), "target-token"),
                session("sibling01", "running", Some("source01"), "sibling-token"),
                session("stopped01", "stopped", Some("source01"), "stopped-token")
            ],
            "retained_parent_wake_registrations": [
                {
                    "id": "wake-source01",
                    "child_session_id": "source01",
                    "parent_session_id": "grand001",
                    "period_seconds": 600,
                    "is_active": true
                },
                {
                    "id": "wake-target01",
                    "child_session_id": "target01",
                    "parent_session_id": "source01",
                    "period_seconds": 600,
                    "is_active": true
                },
                {
                    "id": "wake-sibling01",
                    "child_session_id": "sibling01",
                    "parent_session_id": "source01",
                    "period_seconds": 600,
                    "is_active": true
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    path
}

fn write_email_bridge_config(api_base_url: Option<&str>, worker_secret: Option<&str>) -> PathBuf {
    let path = unique_temp_path();
    fs::write(&path, email_bridge_yaml(api_base_url, worker_secret)).unwrap();
    path
}

fn email_bridge_yaml(api_base_url: Option<&str>, worker_secret: Option<&str>) -> String {
    let api_base_url = api_base_url.unwrap_or("http://127.0.0.1:9");
    let worker_secret_yaml = worker_secret
        .map(|secret| format!("  worker_secret: \"{secret}\"\n"))
        .unwrap_or_default();
    format!(
        r#"resend:
  api_key: "test-api-key"
  domain: "example.com"
  reply_address: "reply@example.com"
  api_base_url: "{api_base_url}"
humans:
  operator:
    display_name: "Human operator"
    aliases: ["owner"]
    default_channel: "email"
    channels:
      email:
        enabled: true
        address: "operator@example.com"
        use: "fallback_only"
users:
  operator:
    email: "operator@example.com"
    name: "Human operator"
    aliases: ["owner"]
  teammate:
    email: "teammate@example.com"
    name: "Team Mate"
    aliases: ["tm"]
email_bridge:
  authorized_senders: ["operator@example.com"]
{worker_secret_yaml}  worker_secret_header: "x-email-worker-secret"
  session_id_header: "x-email-session-id"
  webhook_path: "/api/email-inbound"
"#
    )
}

fn spawn_resend_server(
    status: u16,
    response_body: &'static str,
) -> (String, mpsc::Receiver<Value>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut request_line = String::new();
        reader.read_line(&mut request_line).unwrap();
        let path = request_line
            .split_whitespace()
            .nth(1)
            .unwrap_or("")
            .to_owned();
        let mut authorization = String::new();
        let mut content_length = 0_usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((name, value)) = trimmed.split_once(':') {
                if name.eq_ignore_ascii_case("authorization") {
                    authorization = value.trim().to_owned();
                }
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.trim().parse::<usize>().unwrap();
                }
            }
        }
        let mut body = vec![0_u8; content_length];
        reader.read_exact(&mut body).unwrap();
        let body_json: Value = serde_json::from_slice(&body).unwrap();
        sender
            .send(json!({
                "path": path,
                "authorization": authorization,
                "body": body_json,
            }))
            .unwrap();
        let response = format!(
            "HTTP/1.1 {status} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response_body}",
            response_body.len()
        );
        stream.write_all(response.as_bytes()).unwrap();
    });
    (format!("http://{address}"), receiver)
}

fn unique_temp_path() -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "sm-rust-read-only-sessions-{}-{nanos}-{}.json",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ))
}

fn unique_short_temp_dir(prefix: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    PathBuf::from(format!(
        "/tmp/{}-{}-{}",
        prefix,
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ))
}

fn runtime_app(state_file: &Path, log_dir: &Path, tmux_socket: &str) -> axum::Router {
    runtime_app_with_command(
        state_file,
        log_dir,
        tmux_socket,
        r#"/bin/sh -lc 'while IFS= read -r line; do printf "argv:%s\nids:%s:%s:%s\nruntime:%s\n" "$*" "$SESSION_MANAGER_ID" "$CLAUDE_SESSION_MANAGER_ID" "$ENABLE_TOOL_SEARCH" "$line"; done' runtime-sh"#,
    )
}

fn runtime_app_with_structured_claude_provider(
    state_file: &Path,
    log_dir: &PathBuf,
    tmux_socket: &str,
    acknowledge: bool,
    nested_transcript: bool,
    transcript_at_startup: bool,
) -> axum::Router {
    fs::create_dir_all(log_dir).unwrap();
    let transcript_root = state_file.with_extension("claude-projects");
    let provider = log_dir.join("fake-structured-claude");
    let transcript_layout = if nested_transcript {
        format!(
            r#"transcript='{}'/"$project_dir"/"$session_id"/chat.jsonl"#,
            transcript_root.display()
        )
    } else {
        format!(
            r#"transcript='{}'/"$project_dir"/"$session_id".jsonl"#,
            transcript_root.display()
        )
    };
    let acknowledgement = if acknowledge { "True" } else { "False" };
    // Claude 2.1.280 creates its transcript only when the first turn arrives.
    let create_transcript = r#"mkdir -p "$(dirname "$transcript")"
[ -f "$transcript" ] || printf '{"type":"mode","sessionId":"%s"}\n' "$session_id" > "$transcript"
"#;
    let startup_transcript = if transcript_at_startup {
        create_transcript
    } else {
        ""
    };
    fs::write(
        &provider,
        format!(
            r#"#!/bin/sh
session_id=''
previous=''
for argument in "$@"; do
  if [ "$previous" = "--session-id" ]; then session_id="$argument"; fi
  previous="$argument"
done
project_dir=$(pwd -P | sed 's#/#-#g')
{transcript_layout}
{startup_transcript}exec python3 -u - "$transcript" "$session_id" <<'PYTHON'
import json, os, sys, tty
path, session_id = sys.argv[1:]
fd = os.open('/dev/tty', os.O_RDWR)
tty.setraw(fd)
# Optional startup picker models Claude's default No and requires a separate
# navigation event, a repainted Yes selection, and Enter before any brief.
trust_path = {trust_path:?}
if os.path.exists(trust_path):
    with open(trust_path) as prompt_file:
        trust = prompt_file.read()
    reset_once = os.path.exists(os.path.join(os.path.dirname(trust_path), 'directory-trust-reset-once'))
    def paint_trust():
        os.write(fd, ('\x1b[2J\x1b[H' + trust.replace('\n', '\r\n')).encode())
    while True:
        paint_trust()
        if '❯ No, exit' in trust:
            navigation = b''
            while not navigation.endswith(b'\x1b[B'):
                navigation += os.read(fd, 1)
                if b'\r' in navigation or b'\n' in navigation:
                    raise RuntimeError('confirmed No or pasted brief before selecting Yes')
            trust = trust.replace('❯ No, exit', '  No, exit').replace('  Yes, I trust this folder', '❯ Yes, I trust this folder')
            paint_trust()
        if os.read(fd, 1) != b'\r':
            raise RuntimeError('expected literal trust confirmation before brief')
        if not reset_once:
            break
        reset_once = False
        trust = trust.replace('❯ Yes, I trust this folder', '  Yes, I trust this folder').replace('  No, exit', '❯ No, exit')
    print('folder-trust-confirmed', flush=True)
    os.write(fd, b'\x1b[2J\x1b[H')
# Model the initial composer: only a complete bracketed paste followed by a
# literal carriage return submits. Preserve newlines and UTF-8 within the paste.
os.write(fd, b'\x1b[?2004h')
print('renderer layout deliberately irrelevant\r\n❯', end='', flush=True)
pending = b''
while True:
    pending += os.read(fd, 4096)
    start, end = b'\x1b[200~', b'\x1b[201~\r'
    if pending.startswith(start):
        if not pending.endswith(end):
            continue
        line = pending[len(start):-len(end)].decode('utf-8')
    else:
        # Ordinary messages can use unbracketed single-line terminal input.
        if not pending.endswith(b'\r'):
            continue
        line = pending[:-1].decode('utf-8')
    pending = b''
    print('received:' + line, flush=True)
    if {acknowledgement}:
        os.makedirs(os.path.dirname(path), exist_ok=True)
        content = '\n\n<pasted_content id="c10a">\n' + line + '\n</pasted_content id="c10a">\n'
        entry = dict(type='user', sessionId=session_id, message=dict(content=content))
        with open(path, 'a') as transcript:
            transcript.write(json.dumps(entry) + '\n')
    print('renderer changed again\r\n❯', end='', flush=True)
PYTHON
"#,
            trust_path = log_dir.join("directory-trust.txt").display().to_string()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        let mut permissions = fs::metadata(&provider).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&provider, permissions).unwrap();
    }

    router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db_path_for_state_file(state_file)
                .display()
                .to_string(),
        },
        claude: ProviderLaunchConfig {
            command: provider.display().to_string(),
            args: Vec::new(),
            default_model: None,
            session_index_path: None,
            transcript_root: Some(transcript_root.display().to_string()),
        },
        rust_core: RustCoreConfig {
            runtime_enabled: true,
            log_dir: Some(log_dir.display().to_string()),
            tmux_socket_name: Some(tmux_socket.to_owned()),
            runtime_prompt_mode: Some("stdin".to_owned()),
            runtime_initial_brief_ready_timeout_ms: Some(2_000),
            runtime_initial_brief_ack_timeout_ms: Some(300),
            send_keys_settle_ms: Some(10.0),
            send_keys_settle_max_ms: Some(50.0),
            send_keys_max_chunk_chars: Some(128),
            ..RustCoreConfig::default()
        },
        ..AppConfig::default()
    }))
}

struct InitialBriefTicketSource;

impl sm_server::work_claims::WorkItemSource for InitialBriefTicketSource {
    fn fetch(
        &self,
        repo: &str,
        numbers: &[i64],
    ) -> Result<sm_server::work_claims::BatchFetch, String> {
        use sm_server::work_claims::{GhItem, ItemFetch, WorkKind};
        Ok(numbers
            .iter()
            .map(|number| {
                (
                    *number,
                    ItemFetch::Found(Box::new(GhItem {
                        is_draft: false,
                        kind: WorkKind::Ticket,
                        title: format!("Ticket {number}"),
                        state: "open".to_owned(),
                        state_reason: None,
                        url: format!("https://github.com/{repo}/issues/{number}"),
                        head_ref: None,
                        head_sha: None,
                        closed_at: None,
                        merged_at: None,
                        closing_refs: None,
                    })),
                )
            })
            .collect())
    }
}

fn runtime_app_with_codex_fork_initial_brief_provider(
    state_file: &Path,
    log_dir: &PathBuf,
    tmux_socket: &str,
    directory_trust: bool,
    composer_delay: Duration,
    acknowledge: bool,
) -> axum::Router {
    fs::create_dir_all(log_dir).unwrap();
    let provider = log_dir.join("fake-codex-fork-initial-brief");
    let trust = if directory_trust {
        "printf 'Do you trust the contents of this directory?\\nYes, continue\\nNo, quit\\nPress enter to continue\\n'; IFS= read -r ignored;\n"
    } else {
        ""
    };
    let delay = if composer_delay.is_zero() {
        "".to_owned()
    } else {
        format!("sleep {}\n", composer_delay.as_secs_f64())
    };
    let script = [
        "#!/bin/sh\nif [ \"$1\" = \"debug\" ] && [ \"$2\" = \"models\" ]; then printf '{\"models\":[{\"slug\":\"opus\",\"visibility\":\"list\"}]}' ; exit 0; fi\nevent_stream=''\nprevious=''\nfor arg in \"$@\"; do\n  if [ \"$previous\" = \"--event-stream\" ]; then event_stream=\"$arg\"; fi\n  previous=\"$arg\"\ndone\nprintf '{\"event_type\":\"thread/started\",\"payload\":{\"thread\":{\"id\":\"initial-brief-thread\"}}}\n' >> \"$event_stream\"\n",
        trust,
        delay.as_str(),
        if acknowledge { "ack=yes\n" } else { "ack=no\n" },
        r#"exec python3 -u - "$event_stream" "$ack" <<'PYTHON'
import json, os, sys, time, tty
path, ack = sys.argv[1:]
fd = os.open('/dev/tty', os.O_RDWR)
tty.setraw(fd)
start, end = b'\x1b[200~', b'\x1b[201~\r'
while True:
    print('› ', end='', flush=True)
    pending = bytearray()
    while not pending.endswith(end):
        pending.extend(os.read(fd, 4096))
    assert pending.startswith(start)
    line = pending[len(start):-len(end)].decode()
    print('received:' + line, flush=True)
    if ack == 'yes':
        event = dict(event_type='op_submitted', payload=dict(UserTurn=dict(items=[dict(type='text', text=line)])))
        with open(path, 'a') as stream:
            print(json.dumps(event), file=stream)
    if line == 'natural-child-prompt':
        time.sleep(0.5)
        break
    if line == 'active-child-prompt':
        for i in range(1, 9):
            print(f'runtime:heartbeat-{i}', flush=True)
            time.sleep(0.2)
        break
PYTHON
"#,
    ]
    .concat();
    fs::write(&provider, script).unwrap();
    #[cfg(unix)]
    {
        let mut permissions = fs::metadata(&provider).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&provider, permissions).unwrap();
    }
    let runtime_command = r#"/bin/sh -lc 'while IFS= read -r line; do printf "runtime:%s\n" "$line"; done' runtime-sh"#;
    router(
        AppState::new(AppConfig {
            paths: PathsConfig {
                state_file: state_file.display().to_string(),
                ..PathsConfig::default()
            },
            sm_send: SmSendConfig {
                db_path: queue_db_path_for_state_file(state_file)
                    .display()
                    .to_string(),
            },
            codex_fork: CodexForkLaunchConfig {
                command: provider.display().to_string(),
                args: Vec::new(),
                default_model: None,
                event_schema_version: 2,
                control_tmux_fallback_enabled: true,
                create_startup_timeout_seconds: 60,
            },
            rust_core: RustCoreConfig {
                runtime_enabled: true,
                log_dir: Some(log_dir.display().to_string()),
                tmux_socket_name: Some(tmux_socket.to_owned()),
                runtime_command: Some(runtime_command.to_owned()),
                runtime_prompt_mode: Some("stdin".to_owned()),
                runtime_initial_brief_ready_timeout_ms: Some(2_000),
                runtime_initial_brief_ack_timeout_ms: Some(300),
                send_keys_settle_ms: Some(10.0),
                send_keys_settle_max_ms: Some(50.0),
                send_keys_max_chunk_chars: Some(128),
                ..RustCoreConfig::default()
            },
            ..AppConfig::default()
        })
        .with_work_item_source(std::sync::Arc::new(InitialBriefTicketSource)),
    )
}

fn runtime_app_with_codex_composer(
    state_file: &Path,
    log_dir: &Path,
    tmux_socket: &str,
) -> axum::Router {
    runtime_app_with_command(
        state_file,
        log_dir,
        tmux_socket,
        r#"/bin/sh -lc 'printf "› "; while IFS= read -r line; do printf "\nargv:%s\nids:%s:%s:%s\nruntime:%s\n› " "$*" "$SESSION_MANAGER_ID" "$CLAUDE_SESSION_MANAGER_ID" "$ENABLE_TOOL_SEARCH" "$line"; done' runtime-sh"#,
    )
}

fn runtime_app_with_command(
    state_file: &Path,
    log_dir: &Path,
    tmux_socket: &str,
    runtime_command: &str,
) -> axum::Router {
    router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: queue_db_path_for_state_file(state_file)
                .display()
                .to_string(),
        },
        rust_core: RustCoreConfig {
            runtime_enabled: true,
            log_dir: Some(log_dir.display().to_string()),
            tmux_socket_name: Some(tmux_socket.to_owned()),
            runtime_command: Some(runtime_command.to_owned()),
            runtime_prompt_mode: Some("stdin".to_owned()),
            runtime_start_settle_ms: Some(100),
            runtime_initial_brief_ready_timeout_ms: Some(2_000),
            runtime_initial_brief_ack_timeout_ms: Some(300),
            send_keys_settle_ms: Some(10.0),
            send_keys_settle_max_ms: Some(50.0),
            send_keys_max_chunk_chars: Some(128),
            ..RustCoreConfig::default()
        },
        codex: ProviderLaunchConfig {
            command: runtime_command.to_owned(),
            args: Vec::new(),
            default_model: None,
            session_index_path: Some(
                state_file
                    .with_extension("codex-home")
                    .join("session_index.jsonl")
                    .display()
                    .to_string(),
            ),
            transcript_root: None,
        },
        ..AppConfig::default()
    }))
}

async fn wait_for_output_contains(app: axum::Router, session_id: &str, needle: &str) -> Value {
    for _ in 0..30 {
        let (status, payload) = get_json(
            app.clone(),
            &format!("/sessions/{session_id}/output?lines=20"),
        )
        .await;
        if status == StatusCode::OK
            && payload["output"]
                .as_str()
                .unwrap_or_default()
                .contains(needle)
        {
            return payload;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for output containing {needle:?}");
}

async fn wait_for_file_contains(path: &PathBuf, needle: &str) -> String {
    for _ in 0..30 {
        let text = fs::read_to_string(path).unwrap_or_default();
        if text.contains(needle) {
            return text;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!(
        "timed out waiting for {} to contain {needle:?}",
        path.display()
    );
}

#[cfg(unix)]
fn spawn_codex_fork_control_socket(path: PathBuf, epoch: &'static str) -> mpsc::Receiver<Value> {
    let _ = fs::remove_file(&path);
    let listener = UnixListener::bind(&path).unwrap();
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut raw_request = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut raw_request)
                .unwrap();
            let request: Value = serde_json::from_str(&raw_request).unwrap();
            sender.send(request.clone()).unwrap();
            let response = match request.get("command").and_then(Value::as_str) {
                Some("get_epoch") => json!({
                    "ok": true,
                    "epoch": epoch,
                    "result": { "epoch": epoch }
                }),
                Some("submit_message") => json!({
                    "ok": true,
                    "epoch": epoch,
                    "result": {}
                }),
                Some("set_thread_name") => json!({
                    "ok": true,
                    "epoch": epoch,
                    "result": {}
                }),
                Some(command) => json!({
                    "ok": false,
                    "error": {
                        "code": "unknown_command",
                        "message": format!("unknown command {command}")
                    }
                }),
                None => json!({
                    "ok": false,
                    "error": {
                        "code": "missing_command",
                        "message": "missing command"
                    }
                }),
            };
            let mut raw_response = serde_json::to_string(&response).unwrap();
            raw_response.push('\n');
            stream.write_all(raw_response.as_bytes()).unwrap();
        }
    });
    receiver
}

#[cfg(unix)]
fn spawn_codex_fork_stale_epoch_control_socket(
    path: PathBuf,
    stale_epoch: &'static str,
    fresh_epoch: &'static str,
) -> mpsc::Receiver<Value> {
    let _ = fs::remove_file(&path);
    let listener = UnixListener::bind(&path).unwrap();
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        for index in 0..4 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut raw_request = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut raw_request)
                .unwrap();
            let request: Value = serde_json::from_str(&raw_request).unwrap();
            sender.send(request.clone()).unwrap();
            let response = match (index, request.get("command").and_then(Value::as_str)) {
                (0, Some("get_epoch")) => json!({
                    "ok": true,
                    "epoch": stale_epoch,
                    "result": { "epoch": stale_epoch }
                }),
                (1, Some("submit_message")) => json!({
                    "ok": false,
                    "error": {
                        "code": "stale_epoch",
                        "message": "stale epoch"
                    }
                }),
                (2, Some("get_epoch")) => json!({
                    "ok": true,
                    "epoch": fresh_epoch,
                    "result": { "epoch": fresh_epoch }
                }),
                (3, Some("submit_message")) => json!({
                    "ok": true,
                    "epoch": fresh_epoch,
                    "result": {}
                }),
                (_, Some(command)) => json!({
                    "ok": false,
                    "error": {
                        "code": "unexpected_command",
                        "message": format!("unexpected command {command}")
                    }
                }),
                (_, None) => json!({
                    "ok": false,
                    "error": {
                        "code": "missing_command",
                        "message": "missing command"
                    }
                }),
            };
            let mut raw_response = serde_json::to_string(&response).unwrap();
            raw_response.push('\n');
            stream.write_all(raw_response.as_bytes()).unwrap();
        }
    });
    receiver
}

fn core_log_file_path(log_dir: &Path, session_id: &str) -> PathBuf {
    log_dir.join(format!("{}.log", safe_session_basename(session_id)))
}

fn codex_fork_artifact_paths(log_dir: &Path, session_id: &str) -> (PathBuf, PathBuf) {
    let basename = safe_session_basename(session_id);
    (
        log_dir.join(format!("{basename}.codex-fork.events.jsonl")),
        log_dir.join(format!("{basename}.codex-fork.control.sock")),
    )
}

fn safe_session_basename(session_id: &str) -> String {
    format!(
        "{}-{}",
        sanitize_path_component(session_id),
        stable_session_id_hash(session_id)
    )
}

fn sanitize_path_component(value: &str) -> String {
    let mut safe = value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
        .collect::<String>();
    if safe.is_empty() {
        safe = "session".to_owned();
    }
    safe
}

fn stable_session_id_hash(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    let mut hash = String::with_capacity(12);
    for byte in &digest[..6] {
        hash.push_str(&format!("{byte:02x}"));
    }
    hash
}

fn tmux_available() -> bool {
    Command::new("tmux")
        .arg("-V")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn tmux_session_exists(socket: &str, session: &str) -> bool {
    Command::new("tmux")
        .arg("-L")
        .arg(socket)
        .arg("has-session")
        .arg("-t")
        .arg(session)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn tmux_kill_session(socket: &str, session: &str) -> bool {
    Command::new("tmux")
        .arg("-L")
        .arg(socket)
        .arg("kill-session")
        .arg("-t")
        .arg(session)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn tmux_enter_copy_mode(socket: &str, session: &str) -> bool {
    Command::new("tmux")
        .arg("-L")
        .arg(socket)
        .arg("copy-mode")
        .arg("-t")
        .arg(session)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn tmux_pane_in_mode(socket: &str, session: &str) -> Option<i32> {
    let output = Command::new("tmux")
        .arg("-L")
        .arg(socket)
        .arg("display-message")
        .arg("-p")
        .arg("-t")
        .arg(session)
        .arg("#{pane_in_mode}")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    match String::from_utf8_lossy(&output.stdout).trim() {
        "0" => Some(0),
        "1" => Some(1),
        _ => None,
    }
}

fn tmux_pane_current_path(socket: &str, session: &str) -> Option<PathBuf> {
    let output = Command::new("tmux")
        .arg("-L")
        .arg(socket)
        .arg("display-message")
        .arg("-p")
        .arg("-t")
        .arg(session)
        .arg("#{pane_current_path}")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(PathBuf::from(
        String::from_utf8_lossy(&output.stdout).trim(),
    ))
}

/// Starts a live tmux session on a private socket so startup reconciliation
/// keeps a fixture notify session running. None when tmux is unavailable.
fn live_notify_tmux(label: &str, session: &str) -> Option<TestTmuxSocket> {
    if !tmux_available() {
        return None;
    }
    let socket = format!(
        "sm-rust-{label}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let guard = TestTmuxSocket(socket);
    let status = Command::new("tmux")
        .args([
            "-L",
            &guard.0,
            "new-session",
            "-d",
            "-s",
            session,
            "sleep 60",
        ])
        .status()
        .unwrap();
    assert!(status.success());
    Some(guard)
}

struct TestTmuxSocket(String);

impl Drop for TestTmuxSocket {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .arg("-L")
            .arg(&self.0)
            .arg("kill-server")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

/// Starts a detached tmux session so a fixture session with this name is
/// live. Without it, startup marks the fixture stopped because its runtime
/// is missing.
fn start_test_tmux_session(socket: &str, session: &str) {
    assert!(Command::new("tmux")
        .args([
            "-L",
            socket,
            "new-session",
            "-d",
            "-s",
            session,
            "sleep 120"
        ])
        .status()
        .unwrap()
        .success());
}

fn device_access_token(secret: &str, email: &str, name: &str) -> String {
    let exp = unix_timestamp() + 3600;
    let payload = json!({
        "v": 1,
        "type": "device_access",
        "email": email,
        "name": name,
        "iat": unix_timestamp(),
        "exp": exp
    });
    let payload_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
    let signature = hmac_sha256_urlsafe(secret.as_bytes(), payload_b64.as_bytes());
    format!("smat_{payload_b64}.{signature}")
}

fn starlette_session_cookie(secret: &str, payload: Value) -> String {
    let payload_b64 = STANDARD.encode(serde_json::to_vec(&payload).unwrap());
    let timestamp_b64 = URL_SAFE_NO_PAD.encode(int_to_bytes(unix_timestamp() as u64));
    let value = format!("{payload_b64}.{timestamp_b64}");
    let derived_key = itsdangerous_django_concat_key(secret);
    let signature = hmac_sha1_urlsafe(&derived_key, value.as_bytes());
    format!("{value}.{signature}")
}

fn hmac_sha256_urlsafe(key: &[u8], value: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
    mac.update(value);
    URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

fn sha256_hex(value: &[u8]) -> String {
    let digest = Sha256::digest(value);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hmac_sha1_urlsafe(key: &[u8], value: &[u8]) -> String {
    let mut mac = Hmac::<Sha1>::new_from_slice(key).unwrap();
    mac.update(value);
    URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

fn itsdangerous_django_concat_key(secret: &str) -> Vec<u8> {
    let mut hasher = Sha1::new();
    hasher.update(b"itsdangerous.Signersigner");
    hasher.update(secret.as_bytes());
    hasher.finalize().to_vec()
}

fn int_to_bytes(value: u64) -> Vec<u8> {
    let bytes = value.to_be_bytes();
    let first_nonzero = bytes
        .iter()
        .position(|byte| *byte != 0)
        .unwrap_or(bytes.len() - 1);
    bytes[first_nonzero..].to_vec()
}

fn unix_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn queue_completion_matches(text: &str, id: &str, state: &str) -> bool {
    text.contains(&format!("completed: {state}")) && text.contains(&format!("ID: {id}"))
}

/// Repo, path, and commit SHA of a stubbed doc file.
type DocFileKey = (String, String, String);

#[derive(Clone, Default)]
struct StubDocSource {
    files: Arc<Mutex<std::collections::BTreeMap<DocFileKey, Vec<u8>>>>,
    fetches: Arc<AtomicU64>,
    wrong_blob_sha: bool,
    /// Every fetch fails this way, as GitHub being down does.
    fetch_error: Option<String>,
    github: Arc<Mutex<FakeGitHub>>,
}

/// GitHub's pending-review behaviour as the spec's findings record it.
#[derive(Default)]
struct FakeGitHub {
    reopen_info: Option<Value>,
    /// The PR history lookup fails this way, as GitHub being down does.
    reopen_error: Option<String>,
    branch_state: Option<Value>,
    open_prs: Option<Value>,
    review_target: Option<(i64, String)>,
    lose_pr_response: bool,
    /// pr number -> (state, head sha)
    prs: std::collections::BTreeMap<i64, (String, String)>,
    reviews: Vec<FakeReview>,
    calls: Vec<String>,
    /// LINE threads on these lines come back `null` without an error (F2).
    null_lines: std::collections::BTreeSet<i64>,
    /// LINE threads on these lines are refused (F1).
    error_lines: std::collections::BTreeSet<i64>,
    fail_file_threads: bool,
    fail_submit: bool,
    /// GitHub refuses the submit outright: no retry helps.
    refuse_submit: bool,
    /// This many submits fail transiently before one goes through.
    flaky_submits: usize,
    /// GitHub takes this long to answer a submit.
    submit_delay: Duration,
    /// The mutation takes effect but its response is lost.
    lose_pending_response: bool,
    lose_line_response: bool,
    fail_delete: bool,
    /// Paths the PR's diff leaves out: GitHub takes no comments on them.
    unchanged_paths: std::collections::BTreeSet<String>,
    /// `review_replies` answers, by review database id.
    replies: std::collections::BTreeMap<i64, Vec<DocReviewReply>>,
    /// `review_comments` answers: every review comment on the PR.
    comments: Vec<DocReviewComment>,
}

#[derive(Clone, Debug)]
struct FakeReview {
    node_id: String,
    database_id: i64,
    commit: String,
    state: String,
    body: String,
    threads: Vec<(Option<i64>, String)>,
}

impl FakeGitHub {
    fn set_pr(&mut self, pr: i64, state: &str, head: &str) {
        self.prs.insert(pr, (state.to_owned(), head.to_owned()));
    }

    fn add_review(&mut self, commit: &str, state: &str, body: &str) -> String {
        let database_id = 1000 + self.reviews.len() as i64;
        let node_id = format!("PRR_{database_id}");
        self.reviews.push(FakeReview {
            node_id: node_id.clone(),
            database_id,
            commit: commit.to_owned(),
            state: state.to_owned(),
            body: body.to_owned(),
            threads: Vec::new(),
        });
        node_id
    }

    fn review_mut(&mut self, node_id: &str) -> Option<&mut FakeReview> {
        self.reviews
            .iter_mut()
            .find(|review| review.node_id == node_id)
    }
}

fn review_url(database_id: i64) -> String {
    format!("https://github.com/acme/widgets/pull/12#pullrequestreview-{database_id}")
}

impl StubDocSource {
    fn put(&self, repo: &str, path: &str, sha: &str, bytes: &[u8]) {
        self.files.lock().unwrap().insert(
            (repo.to_owned(), path.to_owned(), sha.to_owned()),
            bytes.to_vec(),
        );
    }
}

impl OwnerDocSource for StubDocSource {
    fn doc_pr_info(&self, _: &str, _: i64) -> Result<Value, String> {
        let github = self.github.lock().unwrap();
        if let Some(error) = &github.reopen_error {
            return Err(error.clone());
        }
        github
            .reopen_info
            .clone()
            .ok_or("history unavailable".into())
    }
    fn doc_branch_state(&self, _: &str, _: &str) -> Result<Value, String> {
        self.github
            .lock()
            .unwrap()
            .branch_state
            .clone()
            .ok_or("branch unavailable".into())
    }
    fn doc_open_prs(&self, _: &str, _: &str) -> Result<Value, String> {
        self.github
            .lock()
            .unwrap()
            .open_prs
            .clone()
            .ok_or("open PRs unavailable".into())
    }
    fn ensure_doc_review_pr(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<(i64, String), String> {
        let mut g = self.github.lock().unwrap();
        if let Some(target) = g.review_target.clone() {
            return Ok(target);
        }
        g.calls.push("create_review_pr".into());
        let head = "d".repeat(40);
        g.set_pr(99, "open", &head);
        g.review_target = Some((99, head.clone()));
        if g.lose_pr_response {
            g.lose_pr_response = false;
            return Err("lost creation response".into());
        }
        Ok((99, head))
    }
    fn reopen_doc_pr(&self, _: &str, pr: i64) -> Result<(), String> {
        let mut g = self.github.lock().unwrap();
        g.calls.push("reopen_pr".into());
        g.prs.get_mut(&pr).unwrap().0 = "open".into();
        Ok(())
    }

    fn fetch_doc(&self, repo: &str, path: &str, sha: &str) -> Result<Vec<u8>, DocFetchError> {
        self.fetches.fetch_add(1, Ordering::SeqCst);
        if let Some(error) = &self.fetch_error {
            return Err(DocFetchError::Other(error.clone()));
        }
        self.files
            .lock()
            .unwrap()
            .get(&(repo.to_owned(), path.to_owned(), sha.to_owned()))
            .cloned()
            .ok_or_else(|| DocFetchError::NotFound("gh: Not Found (HTTP 404)".to_owned()))
    }

    fn fetch_doc_with_blob_sha(
        &self,
        repo: &str,
        path: &str,
        sha: &str,
    ) -> Result<(Vec<u8>, String), DocFetchError> {
        let bytes = self.fetch_doc(repo, path, sha)?;
        let blob = if self.wrong_blob_sha {
            "0".repeat(40)
        } else {
            git_blob_sha(&bytes)
        };
        Ok((bytes, blob))
    }

    fn pull_request(&self, repo: &str, pr_number: i64) -> Result<DocPullRequest, String> {
        let mut github = self.github.lock().unwrap();
        github.calls.push("pull_request".to_owned());
        let (state, head) = github
            .prs
            .get(&pr_number)
            .cloned()
            .ok_or_else(|| format!("PR #{pr_number} not found"))?;
        Ok(DocPullRequest {
            node_id: format!("PR_{pr_number}"),
            state,
            head_sha: head,
            url: format!("https://github.com/{repo}/pull/{pr_number}"),
        })
    }

    fn pr_changes_path(&self, _repo: &str, _pr_number: i64, path: &str) -> Result<bool, String> {
        let mut github = self.github.lock().unwrap();
        github.calls.push("pr_files".to_owned());
        Ok(!github.unchanged_paths.contains(path))
    }

    fn add_pending_review(
        &self,
        _pr_node_id: &str,
        commit_sha: &str,
        body: &str,
    ) -> Result<String, String> {
        let mut github = self.github.lock().unwrap();
        github.calls.push("add_pending_review".to_owned());
        if github
            .reviews
            .iter()
            .any(|review| review.state == "PENDING")
        {
            return Err("User can only have one pending review per pull request".to_owned());
        }
        let node = github.add_review(commit_sha, "PENDING", body);
        if github.lose_pending_response {
            return Err("gh api graphql failed: timed out after 30s".to_owned());
        }
        Ok(node)
    }

    fn add_review_thread(
        &self,
        review_node_id: &str,
        _path: &str,
        line: Option<i64>,
        body: &str,
    ) -> Result<bool, String> {
        let mut github = self.github.lock().unwrap();
        github.calls.push(match line {
            Some(line) => format!("line_thread {line}"),
            None => "file_thread".to_owned(),
        });
        match line {
            Some(line) if github.error_lines.contains(&line) => {
                return Err("Line could not be resolved".to_owned())
            }
            Some(line) if github.null_lines.contains(&line) => return Ok(false),
            None if github.fail_file_threads => return Err("Something went wrong".to_owned()),
            _ => {}
        }
        let lose = line.is_some() && github.lose_line_response;
        let review = github
            .review_mut(review_node_id)
            .ok_or_else(|| "no such review".to_owned())?;
        review.threads.push((line, body.to_owned()));
        if lose {
            return Err("gh api graphql failed: timed out after 30s".to_owned());
        }
        Ok(true)
    }

    fn submit_pending_review(
        &self,
        review_node_id: &str,
        body: &str,
    ) -> Result<SubmittedDocReview, String> {
        let delay = self.github.lock().unwrap().submit_delay;
        std::thread::sleep(delay);
        let mut github = self.github.lock().unwrap();
        github.calls.push("submit".to_owned());
        if github.flaky_submits > 0 {
            github.flaky_submits -= 1;
            return Err("gh api graphql failed: HTTP 502 Bad Gateway".to_owned());
        }
        if github.fail_submit {
            return Err("Something went wrong while executing your query".to_owned());
        }
        if github.refuse_submit {
            return Err("Review cannot be submitted".to_owned());
        }
        let review = github
            .review_mut(review_node_id)
            .ok_or_else(|| "no such review".to_owned())?;
        review.state = "COMMENTED".to_owned();
        review.body = body.to_owned();
        Ok(SubmittedDocReview {
            database_id: Some(review.database_id),
            url: review_url(review.database_id),
            submitted_at: None,
        })
    }

    fn delete_pending_review(&self, review_node_id: &str) -> Result<(), String> {
        let mut github = self.github.lock().unwrap();
        github.calls.push("delete".to_owned());
        if github.fail_delete {
            return Err("gh api graphql failed: timed out after 30s".to_owned());
        }
        let before = github.reviews.len();
        github
            .reviews
            .retain(|review| !(review.node_id == review_node_id && review.state == "PENDING"));
        if github.reviews.len() == before {
            return Err("Could not resolve to a node".to_owned());
        }
        Ok(())
    }

    fn review_replies(
        &self,
        _repo: &str,
        _pr: i64,
        review_id: i64,
        _since: &str,
    ) -> Result<Vec<DocReviewReply>, String> {
        let mut github = self.github.lock().unwrap();
        github.calls.push("review_replies".to_owned());
        Ok(github.replies.get(&review_id).cloned().unwrap_or_default())
    }

    fn review_comments(&self, _repo: &str, _pr: i64) -> Result<Vec<DocReviewComment>, String> {
        let mut github = self.github.lock().unwrap();
        github.calls.push("review_comments".to_owned());
        Ok(github.comments.clone())
    }

    fn viewer_reviews(&self, _repo: &str, _pr: i64) -> Result<Vec<DocReviewOnGitHub>, String> {
        let mut github = self.github.lock().unwrap();
        github.calls.push("viewer_reviews".to_owned());
        Ok(github
            .reviews
            .iter()
            .map(|review| DocReviewOnGitHub {
                node_id: review.node_id.clone(),
                database_id: Some(review.database_id),
                url: review_url(review.database_id),
                state: review.state.clone(),
                submitted_at: None,
                body: review.body.clone(),
                comments: review
                    .threads
                    .iter()
                    .map(|(line, body)| (body.clone(), line.is_some()))
                    .collect(),
            })
            .collect())
    }
}

fn owner_docs_app(source: StubDocSource) -> (axum::Router, PathBuf) {
    owner_docs_app_with(source, |_| {})
}

fn owner_docs_app_retrying(
    source: StubDocSource,
    policy: ReviewRetryPolicy,
) -> (axum::Router, PathBuf) {
    let (state, dir) = owner_docs_state_with(source, |_| {});
    (router(state.with_owner_doc_review_retry(policy)), dir)
}

fn owner_docs_app_with(
    source: StubDocSource,
    configure: impl FnOnce(&mut AppConfig),
) -> (axum::Router, PathBuf) {
    let (state, dir) = owner_docs_state_with(source, configure);
    (router(state), dir)
}

fn owner_docs_state_with(
    source: StubDocSource,
    configure: impl FnOnce(&mut AppConfig),
) -> (AppState, PathBuf) {
    let dir = unique_temp_path();
    fs::create_dir_all(&dir).unwrap();
    (owner_docs_state_in(&dir, source, configure), dir)
}

/// A server over `dir`'s state, as a restart builds it.
fn owner_docs_state_in(
    dir: &Path,
    source: StubDocSource,
    configure: impl FnOnce(&mut AppConfig),
) -> AppState {
    let dir = dir.to_path_buf();
    let state_file = dir.join("sessions.json");
    let session = |id: &str, parent: Option<&str>| {
        json!({
            "id": id,
            "name": format!("claude-{id}"),
            "friendly_name": format!("{id}-writer"),
            "working_dir": "/repo",
            "tmux_session": format!("claude-{id}"),
            "log_file": "/tmp/doc.log",
            "status": "running",
            "created_at": "2026-09-24T00:00:00Z",
            "last_activity": "2026-09-24T00:01:00Z",
            "parent_session_id": parent,
        })
    };
    let retired = |id: &str, parent: Option<&str>| {
        let mut record = session(id, parent);
        record["status"] = json!("stopped");
        record["completion_status"] = json!("retired");
        record
    };
    fs::write(
        &state_file,
        json!({"sessions": [
            session("author01", None),
            session("child001", Some("author01")),
            session("other001", None),
            retired("retired1", Some("author01")),
            retired("orphan01", None),
        ]})
        .to_string(),
    )
    .unwrap();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: dir.join("message_queue.db").display().to_string(),
        },
        owner_name: "Rajesh".to_owned(),
        ..AppConfig::default()
    };
    config.rust_core.fixture_writes_enabled = true;
    configure(&mut config);
    AppState::new(config)
        .with_owner_doc_source(Arc::new(source))
        .with_owner_doc_review_retry(fast_review_retry())
}

/// The review worker's schedule, shrunk so a test sees retries and the
/// final give-up in well under a second.
fn fast_review_retry() -> ReviewRetryPolicy {
    ReviewRetryPolicy {
        delays: vec![Duration::from_millis(20)],
        then_every: Duration::from_millis(20),
        give_up_after: Duration::from_millis(300),
    }
}

fn owner_doc_session<'a>(obligations: &'a Value, session_id: &str) -> &'a Value {
    obligations["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["session_id"] == session_id)
        .unwrap()
}

#[tokio::test]
async fn owner_docs_publish_read_and_project_state() {
    const REPO: &str = "acme/widgets";
    let (c1, c2, c3) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
    let memo = b"<!doctype html><html><head><title>Decision memo</title></head>\n<body><p>Buy</p></body></html>\n";
    let memo_v2 = b"<!doctype html><html><head><title>Decision memo</title></head>\n<body><p>Sell</p></body></html>\n";
    let source = StubDocSource::default();
    source.put(REPO, "specs/memo.html", &c1, memo);
    source.put(REPO, "specs/memo.html", &c2, memo); // unrelated push
    source.put(REPO, "specs/memo.html", &c3, memo_v2);
    source.put(
        REPO,
        "notes/readout.md",
        &c1,
        b"# Readout\n\n| a |\n|---|\n| 1 |\n",
    );
    source.put(REPO, "logs/run.txt", &c1, b"<b>not markup</b>");
    let (app, _dir) = owner_docs_app(source.clone());

    let publish = |path: &str, sha: &str, pr: Option<i64>, session: &str| {
        json!({"repo": REPO, "path": path, "commit_sha": sha, "pr_number": pr,
               "session_id": session})
    };
    let (status, doc) = post_json(
        app.clone(),
        "/docs",
        publish("specs/memo.html", &c1, Some(12), "author01"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{doc}");
    assert_eq!(doc["created"], true);
    assert_eq!(doc["title"], "Decision memo");
    assert_eq!(doc["state"], "new");
    assert_eq!(doc["author_session_name"], "author01-writer");
    assert_eq!(doc["latest_blob_sha"], git_blob_sha(memo));
    let id = doc["id"].as_str().unwrap().to_owned();
    assert_eq!(doc["name"], "widgets/specs/memo.html");
    assert_eq!(
        doc["reader_path"],
        "/docs/widgets/specs/memo.html?version=aaaaaaaaaaaa"
    );

    // The internal id route sends the address bar to the readable form.
    let (status, headers, _) = get_response(app.clone(), &format!("/docs/{id}")).await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(
        headers["location"],
        "/docs/widgets/specs/memo.html?version=aaaaaaaaaaaa"
    );

    // HTML is served as-is, from the cache filled at publish.
    let fetches = source.fetches.load(Ordering::SeqCst);
    let (status, headers, body) =
        get_response(app.clone(), &format!("/docs/{id}/view?sha={c1}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "text/html; charset=utf-8");
    // The owner's HTML is kept apart from the line anchors and the review
    // client, injected just before </body>.
    let body = String::from_utf8(body).unwrap();
    let memo_text = String::from_utf8(memo.to_vec()).unwrap();
    let (before_client, client) = body.split_once("<style id=\"sm-doc-style\">").unwrap();
    assert_eq!(
        before_client.replace(" data-sm-line=\"2\"", ""),
        memo_text.split_once("</body>").unwrap().0
    );
    assert!(
        before_client.contains("<p data-sm-line=\"2\">Buy</p>"),
        "{body}"
    );
    assert!(client.ends_with("</script></body></html>\n"), "{client}");
    assert_eq!(source.fetches.load(Ordering::SeqCst), fetches);

    let (_, obligations) = get_json(app.clone(), "/session-obligations").await;
    assert_eq!(obligations["schema_version"], 4);
    let author = owner_doc_session(&obligations, "author01");
    assert_eq!(author["docs"][0]["id"], id);
    assert_eq!(
        author["docs"][0]["reader_path"],
        "/docs/widgets/specs/memo.html?version=aaaaaaaaaaaa"
    );
    assert_eq!(author["docs"][0]["state"], "read");
    assert_eq!(author["docs"][0]["pr_number"], 12);
    assert_eq!(author["docs"][0]["latest_commit_sha"], c1);
    assert!(author["waiting_on"].as_array().unwrap().is_empty());

    // Republishing the same key is a publish event on the same doc; a push
    // that leaves the blob alone keeps it read.
    let (_, again) = post_json(
        app.clone(),
        "/docs",
        publish("specs/memo.html", &c2, Some(12), "author01"),
    )
    .await;
    assert_eq!(again["id"], id);
    assert_eq!(again["created"], false);
    assert_eq!(again["publish_count"], 2);
    assert_eq!(again["state"], "read");
    let (_, again) = post_json(
        app.clone(),
        "/docs",
        json!({"repo": REPO, "path": "specs/memo.html", "commit_sha": c3, "pr_number": 12,
               "session_id": "author01", "title": "Memo v2", "note": "addressed review"}),
    )
    .await;
    assert_eq!(again["state"], "updated");
    assert_eq!(again["title"], "Memo v2");
    assert_eq!(again["note"], "addressed review");
    // Commit-only publish of the same path is a different doc.
    let (_, commit_only) = post_json(
        app.clone(),
        "/docs",
        publish("specs/memo.html", &c1, None, "author01"),
    )
    .await;
    assert_eq!(commit_only["created"], true);
    assert_ne!(commit_only["id"], id);

    let (_, meta) = get_json(app.clone(), &format!("/docs/{id}?format=json")).await;
    assert_eq!(meta["publishes"].as_array().unwrap().len(), 3);
    assert_eq!(meta["latest_commit_sha"], c3);

    // Markdown renders; other files are escaped inside <pre>.
    let (_, md) = post_json(
        app.clone(),
        "/docs",
        publish("notes/readout.md", &c1, None, "child001"),
    )
    .await;
    assert_eq!(md["title"], "Readout");
    let (_, _, body) = get_response(
        app.clone(),
        &format!("/docs/{}/view", md["id"].as_str().unwrap()),
    )
    .await;
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("<h1 data-sm-line=\"1\">Readout</h1>") && body.contains("<table>"));
    let (_, txt) = post_json(
        app.clone(),
        "/docs",
        publish("logs/run.txt", &c1, None, "other001"),
    )
    .await;
    let txt_id = txt["id"].as_str().unwrap().to_owned();
    let (_, _, body) = get_response(app.clone(), &format!("/docs/{txt_id}/view")).await;
    assert!(String::from_utf8(body)
        .unwrap()
        .contains("<pre>&lt;b&gt;not markup&lt;/b&gt;</pre>"));
    let (status, headers, body) = get_response(app.clone(), &format!("/docs/{txt_id}/raw")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "text/plain; charset=utf-8");
    assert_eq!(body, b"<b>not markup</b>");

    // The session tree list includes descendants and nothing else.
    let (_, list) = get_json(app.clone(), "/docs?session=author01&tree=true").await;
    let mut listed: Vec<_> = list["docs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|doc| doc["path"].as_str().unwrap().to_owned())
        .collect();
    listed.sort();
    assert_eq!(
        listed,
        ["notes/readout.md", "specs/memo.html", "specs/memo.html"]
    );
    let (_, list) = get_json(app.clone(), "/docs?session=author01").await;
    assert_eq!(list["docs"].as_array().unwrap().len(), 2);

    // Retract hides the doc from lists and the projection only.
    let (status, retracted) =
        post_json(app.clone(), &format!("/docs/{txt_id}/retract"), json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert!(retracted["retracted_at"].is_string());
    let (_, list) = get_json(app.clone(), "/docs").await;
    assert!(!list["docs"]
        .as_array()
        .unwrap()
        .iter()
        .any(|doc| doc["id"] == txt_id.as_str()));
    let (_, obligations) = get_json(app.clone(), "/session-obligations").await;
    assert!(obligations["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .all(|entry| entry["session_id"] != "other001"));
    let (status, _, _) = get_response(app.clone(), &format!("/docs/{txt_id}/view")).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn owner_docs_readable_urls_resolve_names_and_versions() {
    const REPO: &str = "acme/widgets";
    let (c1, c2) = ("a".repeat(40), "c".repeat(40));
    let (near1, near2) = (
        format!("abcdef1{}", "1".repeat(33)),
        format!("abcdef1{}", "2".repeat(33)),
    );
    let source = StubDocSource::default();
    for (sha, body) in [
        (&c1, "# v1\n"),
        (&c2, "# v2\n"),
        (&near1, "# near1\n"),
        (&near2, "# near2\n"),
    ] {
        source.put(REPO, "specs/memo.md", sha, body.as_bytes());
    }
    source.put(REPO, "notes/my memo#1.md", &c1, b"# Spaced\n");
    source.put(REPO, "view", &c1, b"root file named view");
    let (app, _dir) = owner_docs_app(source);
    let publish = |path: &str, sha: &str, pr: Option<i64>| {
        json!({"repo": REPO, "path": path, "commit_sha": sha, "pr_number": pr,
               "session_id": "author01"})
    };
    let body_of = |body: Vec<u8>| String::from_utf8(body).unwrap();

    let (_, doc) = post_json(app.clone(), "/docs", publish("specs/memo.md", &c1, Some(7))).await;
    let id = doc["id"].as_str().unwrap().to_owned();
    let (_, doc) = post_json(app.clone(), "/docs", publish("specs/memo.md", &c2, Some(7))).await;
    assert_eq!(
        doc["reader_path"],
        "/docs/widgets/specs/memo.md?version=cccccccccccc"
    );

    // Pinned versions render in place: no redirect, so the address bar
    // keeps the readable URL. Case of the SHA and the repo name is ignored.
    for (uri, expected) in [
        ("/docs/widgets/specs/memo.md?version=aaaaaaaaaaaa", "v1"),
        ("/docs/widgets/specs/memo.md?version=aaaaaaa", "v1"),
        (&*format!("/docs/widgets/specs/memo.md?version={c1}"), "v1"),
        ("/docs/widgets/specs/memo.md?version=CCCCCCCCCCCC", "v2"),
        ("/docs/Widgets/specs/memo.md?version=cccccccccccc", "v2"),
        // Latest publish without a version.
        ("/docs/widgets/specs/memo.md", "v2"),
    ] {
        let (status, headers, body) = get_response(app.clone(), uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert!(headers.get("location").is_none(), "{uri}");
        assert!(
            body_of(body).contains(&format!("<h1 data-sm-line=\"1\">{expected}</h1>")),
            "{uri}"
        );
    }

    // `?format=json` is how `sm doc` resolves a readable name.
    let (status, meta) = get_json(
        app.clone(),
        "/docs/widgets/specs/memo.md?format=json&version=aaaaaaaaaaaa",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(meta["id"], id);
    assert_eq!(meta["name"], "widgets/specs/memo.md");
    assert_eq!(meta["publishes"].as_array().unwrap().len(), 2);

    // Unknown repo, path or version, and malformed versions, are 404s.
    post_json(
        app.clone(),
        "/docs",
        publish("specs/memo.md", &near1, Some(7)),
    )
    .await;
    post_json(
        app.clone(),
        "/docs",
        publish("specs/memo.md", &near2, Some(7)),
    )
    .await;
    for (uri, detail) in [
        ("/docs/gadgets/specs/memo.md", "Doc not found"),
        ("/docs/widgets/specs/absent.md", "Doc not found"),
        (
            "/docs/widgets/specs/absent.md?version=aaaaaaaaaaaa",
            "Doc not found",
        ),
        (
            "/docs/widgets/specs/memo.md?version=bbbbbbbbbbbb",
            "Version not found",
        ),
        (
            "/docs/widgets/specs/memo.md?version=aaaaaa",
            "Version not found",
        ),
        (
            "/docs/widgets/specs/memo.md?version=HEAD",
            "Version not found",
        ),
        (
            "/docs/widgets/specs/memo.md?version=abcdef1",
            "Version matches more than one commit; use more characters",
        ),
    ] {
        let (status, body) = get_json(app.clone(), uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
        assert_eq!(body["detail"], detail, "{uri}");
    }
    let (_, _, body) =
        get_response(app.clone(), "/docs/widgets/specs/memo.md?version=abcdef12").await;
    assert!(body_of(body).contains("<h1 data-sm-line=\"1\">near2</h1>"));

    // A commit-only doc on the same path is a second doc; without a version
    // the newest publish across both wins.
    post_json(app.clone(), "/docs", publish("specs/memo.md", &c1, None)).await;
    let (_, _, body) = get_response(app.clone(), "/docs/widgets/specs/memo.md").await;
    assert!(body_of(body).contains("<h1 data-sm-line=\"1\">v1</h1>"));
    let (_, meta) = get_json(app.clone(), "/docs/widgets/specs/memo.md?format=json").await;
    assert_ne!(meta["id"], id);
    assert!(meta["pr_number"].is_null());

    // Paths are percent-encoded segment by segment.
    let (_, doc) = post_json(
        app.clone(),
        "/docs",
        publish("notes/my memo#1.md", &c1, None),
    )
    .await;
    let reader_path = doc["reader_path"].as_str().unwrap().to_owned();
    assert_eq!(
        reader_path,
        "/docs/widgets/notes/my%20memo%231.md?version=aaaaaaaaaaaa"
    );
    let (status, _, body) = get_response(app.clone(), &reader_path).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body_of(body).contains("<h1 data-sm-line=\"1\">Spaced</h1>"));

    // `view` after a repo name is a path, not the id route.
    post_json(app.clone(), "/docs", publish("view", &c1, None)).await;
    let (status, _, body) = get_response(app.clone(), "/docs/widgets/view").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body_of(body).contains("root file named view"));

    // A readable name never takes a write.
    let (status, _) = post_json(app.clone(), "/docs/widgets/specs/memo.md", json!({})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn owner_docs_publish_rejects_bad_input_and_reports_missing_files() {
    let source = StubDocSource::default();
    source.put("acme/widgets", "memo.md", &"a".repeat(40), b"# Memo\n");
    let (app, _dir) = owner_docs_app(source);
    let body = |overrides: Value| {
        let mut body = json!({"repo": "acme/widgets", "path": "memo.md",
                              "commit_sha": "a".repeat(40), "session_id": "author01"});
        for (key, value) in overrides.as_object().unwrap() {
            body[key] = value.clone();
        }
        body
    };
    for (overrides, expected) in [
        (json!({"path": "../etc/passwd"}), StatusCode::BAD_REQUEST),
        (json!({"repo": "nope"}), StatusCode::BAD_REQUEST),
        (json!({"commit_sha": "HEAD"}), StatusCode::BAD_REQUEST),
        (json!({"session_id": "missing1"}), StatusCode::BAD_REQUEST),
        (json!({"review": true}), StatusCode::BAD_REQUEST),
        (json!({"path": "absent.md"}), StatusCode::NOT_FOUND),
    ] {
        let (status, payload) = post_json(app.clone(), "/docs", body(overrides.clone())).await;
        assert_eq!(status, expected, "{overrides} -> {payload}");
    }
    let (status, _) = get_json(app.clone(), "/docs/zzzzzzzz").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = get_json(app.clone(), "/docs/0123abcd/view?sha=HEAD").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let mismatched = StubDocSource {
        wrong_blob_sha: true,
        ..StubDocSource::default()
    };
    mismatched.put("acme/widgets", "memo.md", &"a".repeat(40), b"# Memo\n");
    let (app, _dir) = owner_docs_app(mismatched);
    let (status, payload) = post_json(app, "/docs", body(json!({}))).await;
    // 503, not 502: Cloudflare would replace a 502 and hide the detail.
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(payload["detail"]
        .as_str()
        .unwrap()
        .contains("Blob SHA mismatch"));

    let github_down = StubDocSource {
        fetch_error: Some("gh: HTTP 500".to_owned()),
        ..StubDocSource::default()
    };
    let (app, _dir) = owner_docs_app(github_down);
    let (status, payload) = post_json(app, "/docs", body(json!({}))).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{payload}");
    assert_eq!(payload["detail"], "gh: HTTP 500");
}

#[tokio::test]
async fn owner_doc_routes_require_auth_when_google_auth_is_enabled() {
    let app = router(AppState::new(AppConfig {
        google_auth: GoogleAuthConfig {
            enabled: true,
            public_host: Some("sm.example.com".to_owned()),
            ..GoogleAuthConfig::default()
        },
        ..AppConfig::default()
    }));
    for uri in [
        "/docs",
        "/docs/0123abcd",
        "/docs/0123abcd/view",
        "/docs/0123abcd/raw",
        "/docs/0123abcd/head",
        "/docs/0123abcd/drafts",
        "/docs/widgets/specs/memo.html",
        "/docs/widgets/specs/memo.html?version=aaaaaaaaaaaa",
    ] {
        let (status, _) = get_json_with_host_and_peer(
            app.clone(),
            uri,
            "sm.example.com",
            Some(SocketAddr::from(([203, 0, 113, 7], 443))),
        )
        .await;
        assert!(
            matches!(
                status,
                StatusCode::UNAUTHORIZED | StatusCode::SERVICE_UNAVAILABLE
            ),
            "{uri}: {status}"
        );
    }
    for (method, uri) in [
        ("POST", "/docs/0123abcd/drafts"),
        ("POST", "/docs/0123abcd/review"),
        ("PATCH", "/docs/0123abcd/drafts/abc"),
        ("DELETE", "/docs/0123abcd/drafts/abc"),
    ] {
        let (status, _) = json_request_with_headers_and_peer(
            app.clone(),
            method,
            uri,
            json!({}),
            &[("host", "sm.example.com")],
            Some(SocketAddr::from(([203, 0, 113, 7], 443))),
        )
        .await;
        assert!(
            matches!(
                status,
                StatusCode::UNAUTHORIZED | StatusCode::SERVICE_UNAVAILABLE
            ),
            "{method} {uri}: {status}"
        );
    }
}

const REVIEW_MEMO: &[u8] = b"<!doctype html>\n<html><body>\n<p>Buy the dip.</p>\n<p>Size it small.</p>\n<p>Exit on close.</p>\n</body></html>\n";

fn queued_wakes(dir: &std::path::Path, text_prefix: &str) -> Vec<(String, String)> {
    let conn = Connection::open(dir.join("message_queue.db")).unwrap();
    // No wake yet means no queue table yet.
    let Ok(mut statement) =
        conn.prepare("SELECT target_session_id, text FROM message_queue ORDER BY queued_at")
    else {
        return Vec::new();
    };
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<Vec<(String, String)>, _>>()
        .unwrap();
    rows.into_iter()
        .filter(|(_, text)| text.starts_with(text_prefix))
        .collect()
}

/// Publishes `specs/memo.html` on PR 12 at `commit` and returns its doc id.
async fn publish_review_memo(
    app: &axum::Router,
    path: &str,
    commit: &str,
    session: &str,
    review: bool,
) -> Value {
    let (status, doc) = post_json(
        app.clone(),
        "/docs",
        json!({"repo": "acme/widgets", "path": path, "commit_sha": commit, "pr_number": 12,
               "session_id": session, "title": "Decision memo", "review": review}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{doc}");
    doc
}

async fn add_draft(
    app: &axum::Router,
    id: &str,
    sha: &str,
    line: Value,
    quote: &str,
    body: &str,
) -> Value {
    let (status, draft) = post_json(
        app.clone(),
        &format!("/docs/{id}/drafts"),
        json!({"sha": sha, "line": line, "quote": quote, "body": body}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{draft}");
    draft
}

fn review_memo_source(head: &str) -> StubDocSource {
    let source = StubDocSource::default();
    for sha in [&"a".repeat(40), &"b".repeat(40)] {
        for path in ["specs/memo.html", "specs/a.html", "specs/b.html"] {
            source.put("acme/widgets", path, sha, REVIEW_MEMO);
        }
    }
    source.github.lock().unwrap().set_pr(12, "open", head);
    source
}

/// The doc's `review_submission` once the worker has finished with
/// `submission_id`: posted or failed (sm#2554).
async fn settled_submission(app: &axum::Router, doc_id: &str, submission_id: &str) -> Value {
    for _ in 0..400 {
        let (_, head) = get_json(app.clone(), &format!("/docs/{doc_id}/head")).await;
        let sub = &head["review_submission"];
        if sub["submission_id"] == submission_id
            && matches!(sub["status"].as_str(), Some("posted" | "failed"))
        {
            return sub.clone();
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{submission_id} did not settle");
}

/// `POST /docs/{id}/review`, then wait for the worker: the posted row as a
/// same-id retry returns it, or `{"status": "failed", "detail": error}`.
async fn submit_review(app: &axum::Router, doc_id: &str, payload: Value) -> (StatusCode, Value) {
    let path = format!("/docs/{doc_id}/review");
    let (status, queued) = post_json(app.clone(), &path, payload.clone()).await;
    if status != StatusCode::ACCEPTED {
        return (status, queued);
    }
    let submission_id = payload["submission_id"].as_str().unwrap();
    let settled = settled_submission(app, doc_id, submission_id).await;
    if settled["status"] == "failed" {
        return (
            status,
            json!({"status": "failed", "detail": settled["error"]}),
        );
    }
    let (status, posted) = post_json(app.clone(), &path, payload).await;
    assert_eq!(status, StatusCode::OK, "{posted}");
    (status, posted)
}

/// One open PR whose draft flag a merge hold flips.
#[derive(Default)]
struct DraftFlag(std::sync::Mutex<bool>);
impl sm_server::work_claims::merge_holds::MergeHoldSource for DraftFlag {
    fn pull_request(
        &self,
        _: &str,
        pr: i64,
    ) -> Result<sm_server::work_claims::merge_holds::HoldPr, String> {
        Ok(sm_server::work_claims::merge_holds::HoldPr {
            node_id: pr.to_string(),
            state: "open".into(),
            is_draft: *self.0.lock().unwrap(),
        })
    }
    fn set_draft(&self, _: &str, draft: bool) -> Result<(), String> {
        *self.0.lock().unwrap() = draft;
        Ok(())
    }
}

/// Unticking the hold box on the review form releases a standing hold
/// before the review posts, so the wake carries no "do not merge" (sm#2685).
#[tokio::test]
async fn owner_doc_review_with_hold_unticked_releases_the_hold() {
    let c1 = "a".repeat(40);
    let source = review_memo_source(&c1);
    let drafts = Arc::new(DraftFlag::default());
    let (state, dir) = owner_docs_state_with(source, |_| {});
    let app = router(state.with_merge_hold_source(drafts.clone()));
    let doc = publish_review_memo(&app, "specs/memo.html", &c1, "author01", true).await;
    let id = doc["id"].as_str().unwrap().to_owned();
    let (status, held) = post_json(app.clone(), &format!("/docs/{id}/merge-hold"), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{held}");
    assert!(*drafts.0.lock().unwrap());
    let (_, head) = get_json(app.clone(), &format!("/docs/{id}/head")).await;
    assert!(head["merge_hold"].is_object(), "{head}");

    let submit = json!({"submission_id": "sub-release1", "sha": c1, "verdict": "approve",
                        "body": "You may merge.", "hold": false, "release_hold": true});
    let (status, review) = submit_review(&app, &id, submit.clone()).await;
    assert_eq!(status, StatusCode::OK, "{review}");
    assert_eq!(review["status"], "posted");
    let (_, head) = get_json(app.clone(), &format!("/docs/{id}/head")).await;
    assert!(head["merge_hold"].is_null(), "{head}");
    assert!(
        !*drafts.0.lock().unwrap(),
        "the PR is ready for review again"
    );
    let wakes = queued_wakes(&dir, "[sm review] Rajesh's review");
    assert_eq!(wakes.len(), 1);
    assert!(!wakes[0].1.contains("[sm hold]"), "{}", wakes[0].1);

    // A retry of the same submission finds the hold already gone.
    let (status, again) = post_json(app.clone(), &format!("/docs/{id}/review"), submit).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    fs::remove_dir_all(dir).unwrap();
}

/// A schedule that parks a row after its first transient failure, so a test
/// can look at it mid-retry and then retry it with [`retry_review_now`].
fn parked_review_retry() -> ReviewRetryPolicy {
    ReviewRetryPolicy {
        delays: vec![Duration::from_secs(3600)],
        then_every: Duration::from_secs(3600),
        give_up_after: Duration::from_secs(7200),
    }
}

/// Waits until the worker has tried `submission_id` once and parked it.
async fn parked(dir: &Path, submission_id: &str) -> Value {
    let store = OwnerDocStore::new(dir.join("message_queue.db"));
    for _ in 0..400 {
        let row = store.review(submission_id).unwrap().unwrap();
        if row.error.is_some() {
            return json!({"status": row.status, "error": row.error});
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{submission_id} was not parked");
}

/// Makes a parked row due now, then resubmits it (which wakes the worker)
/// and waits for the outcome.
async fn retry_review_now(
    app: &axum::Router,
    dir: &Path,
    doc_id: &str,
    payload: Value,
) -> (StatusCode, Value) {
    Connection::open(dir.join("message_queue.db"))
        .unwrap()
        .execute(
            "UPDATE owner_doc_reviews SET next_attempt_ms = 0 WHERE id = ?1",
            [payload["submission_id"].as_str().unwrap()],
        )
        .unwrap();
    submit_review(app, doc_id, payload).await
}

#[tokio::test]
async fn owner_doc_review_posts_one_github_review_and_wakes_the_author_once() {
    let (c1, c2) = ("a".repeat(40), "b".repeat(40));
    let source = review_memo_source(&c1);
    let (app, dir) = owner_docs_app(source.clone());

    // --review needs an open PR and marks the doc; the author waits on the owner.
    let doc = publish_review_memo(&app, "specs/memo.html", &c1, "author01", true).await;
    let id = doc["id"].as_str().unwrap().to_owned();
    assert_eq!(doc["state"], "review_requested");
    assert_eq!(doc["publish"]["review_requested"], true);
    let (_, obligations) = get_json(app.clone(), "/session-obligations").await;
    let author = owner_doc_session(&obligations, "author01");
    assert_eq!(author["waiting_on"][0]["kind"], "owner_review");
    assert_eq!(author["waiting_on"][0]["id"], id);
    assert_eq!(
        author["waiting_on"][0]["label"],
        "Owner review · Decision memo"
    );

    // The reader carries line anchors and the review client, commenting on.
    let (status, _, page) = get_response(app.clone(), "/docs/widgets/specs/memo.html").await;
    assert_eq!(status, StatusCode::OK);
    let page = String::from_utf8(page).unwrap();
    assert!(
        page.contains("<p data-sm-line=\"3\">Buy the dip.</p>"),
        "{page}"
    );
    assert!(page.contains(&format!("\"docId\":\"{id}\"")), "{page}");
    assert!(page.contains("\"canComment\":true") && page.contains("\"prState\":\"open\""));
    assert!(
        page.contains("\"token\":null"),
        "no session secret, no token"
    );

    // Drafts: line 3 posts inline; line 4 comes back null and line 5 is
    // refused, so both fall back to the file; a line-less draft is a file
    // comment; every comment quotes its selection.
    {
        let mut github = source.github.lock().unwrap();
        github.null_lines.insert(4);
        github.error_lines.insert(5);
    }
    let first = add_draft(&app, &id, &c1, json!(3), "Buy the dip.", "Why now?").await;
    add_draft(&app, &id, &c1, json!(4), "Size it small.", "How small?").await;
    add_draft(&app, &id, &c1, json!(5), "Exit on close.", "Or earlier?").await;
    add_draft(&app, &id, &c1, Value::Null, "", "Overall too terse.").await;
    let scratch = add_draft(&app, &id, &c1, json!(3), "Buy", "scratch").await;
    let (status, edited) = patch_json(
        app.clone(),
        &format!("/docs/{id}/drafts/{}", first["id"].as_str().unwrap()),
        json!({"body": "Why now, exactly?"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    // A draft moves to another revision, keeping its text (sm#2652).
    let scratch_path = format!("/docs/{id}/drafts/{}", scratch["id"].as_str().unwrap());
    let (status, moved) =
        patch_json(app.clone(), &scratch_path, json!({"sha": c2, "line": 7})).await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!(
        (&moved["commit_sha"], &moved["line"], &moved["body"]),
        (&json!(c2), &json!(7), &json!("scratch"))
    );
    for payload in [
        json!({}),
        json!({"sha": "HEAD"}),
        json!({"sha": c2, "line": 0}),
    ] {
        let (status, _) = patch_json(app.clone(), &scratch_path, payload).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    let (status, _) = delete_json(
        app.clone(),
        &format!("/docs/{id}/drafts/{}", scratch["id"].as_str().unwrap()),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, drafts) = get_json(app.clone(), &format!("/docs/{id}/drafts")).await;
    assert_eq!(drafts["drafts"].as_array().unwrap().len(), 4);
    for (payload, expected) in [
        (json!({"sha": "HEAD", "body": "x"}), StatusCode::BAD_REQUEST),
        (json!({"sha": c1, "body": "  "}), StatusCode::BAD_REQUEST),
        (
            json!({"sha": c1, "line": 0, "body": "x"}),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let (status, _) = post_json(app.clone(), &format!("/docs/{id}/drafts"), payload).await;
        assert_eq!(status, expected);
    }

    let submit = json!({"submission_id": "sub-aaaaaaaa", "sha": c1,
                        "verdict": "changes_requested", "body": "Tighten it."});
    let (status, review) = submit_review(&app, &id, submit.clone()).await;
    assert_eq!(status, StatusCode::OK, "{review}");
    assert_eq!(review["status"], "posted");
    assert_eq!(review["line_comment_count"], 1);
    assert_eq!(review["file_comment_count"], 3);
    assert_eq!(review["delivered_to_session_id"], "author01");
    let url = review["github_review_url"].as_str().unwrap().to_owned();

    let posted = {
        let github = source.github.lock().unwrap();
        assert_eq!(github.reviews.len(), 1);
        let calls: Vec<_> = github
            .calls
            .iter()
            .filter(|c| *c != "pull_request" && *c != "pr_files")
            .cloned()
            .collect();
        assert_eq!(
            calls,
            [
                "add_pending_review",
                "line_thread 3",
                "line_thread 4",
                "file_thread",
                "line_thread 5",
                // An error may be a lost response: check before falling back.
                "viewer_reviews",
                "file_thread",
                "file_thread",
                "submit"
            ]
        );
        github.reviews[0].clone()
    };
    // Pinned to the viewed commit; the event is COMMENT with the verdict in the body.
    assert_eq!(posted.commit, c1);
    assert_eq!(posted.state, "COMMENTED");
    assert_eq!(
        posted.body,
        "**Verdict: Changes requested**\n\nTighten it.\n\n<!-- sm-review:sub-aaaaaaaa -->"
    );
    assert_eq!(
        posted.threads,
        [
            (Some(3), "> Buy the dip.\n\nWhy now, exactly?".to_owned()),
            (None, "> Size it small.\n\nHow small?".to_owned()),
            (None, "> Exit on close.\n\nOr earlier?".to_owned()),
            (None, "Overall too terse.".to_owned()),
        ]
    );
    let (_, drafts) = get_json(app.clone(), &format!("/docs/{id}/drafts")).await;
    assert!(drafts["drafts"].as_array().unwrap().is_empty());

    // The reader gets the agent's replies grouped under the comment they
    // answer (sm#2305), and every comment of every posted review (sm#2652).
    let comment = |id: i64, review: i64, reply_to: Option<i64>, body: &str| DocReviewComment {
        id,
        review_id: Some(review),
        in_reply_to: reply_to,
        body: body.into(),
        url: format!("https://github.com/acme/widgets/pull/12#discussion_r{id}"),
    };
    source.github.lock().unwrap().comments = vec![
        comment(
            401,
            posted.database_id,
            None,
            "> Buy the dip.\n\nWhy now, exactly?",
        ),
        comment(402, posted.database_id, None, "Overall too terse."),
        comment(501, 9999, Some(401), " Momentum turned on the weekly. "),
    ];
    let (status, threads) = get_json(app.clone(), &format!("/docs/{id}/review-replies")).await;
    assert_eq!(status, StatusCode::OK, "{threads}");
    assert_eq!(threads["review"]["commit_sha"], c1.as_str());
    let answered = json!({
        "quote": "Buy the dip.",
        "comment": "Why now, exactly?",
        "url": "https://github.com/acme/widgets/pull/12#discussion_r401",
        "replies": [{
            "body": "Momentum turned on the weekly.",
            "html": "<p>Momentum turned on the weekly.</p>\n",
            "url": "https://github.com/acme/widgets/pull/12#discussion_r501"
        }]
    });
    assert_eq!(threads["threads"], json!([answered.clone()]));
    let history = &threads["history"];
    assert_eq!(history.as_array().unwrap().len(), 1, "{history}");
    assert_eq!(history[0]["commit_sha"], c1.as_str());
    assert_eq!(history[0]["verdict"], "changes_requested");
    assert_eq!(history[0]["body"], "Tighten it.");
    assert_eq!(history[0]["pr"], 12);
    assert_eq!(history[0]["url"], url.as_str());
    assert_eq!(
        history[0]["comments"],
        json!([answered, {
            "quote": "",
            "comment": "Overall too terse.",
            "url": "https://github.com/acme/widgets/pull/12#discussion_r402",
            "replies": []
        }])
    );
    let wakes = queued_wakes(&dir, "[sm review] Rajesh's review");
    assert_eq!(
        wakes,
        [(
            "author01".to_owned(),
            format!(
                "[sm review] Rajesh's review of \"Decision memo\" (PR #12 @ aaaaaaa) is here: {url}\nVerdict: changes requested · 1 line comment · 3 file comments\nRajesh wrote:\n> Tighten it."
            )
        )]
    );

    // A retry of the same submission changes nothing.
    let calls_before = source.github.lock().unwrap().calls.len();
    let (status, again) = post_json(app.clone(), &format!("/docs/{id}/review"), submit).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(again["github_review_url"], url.as_str());
    assert_eq!(source.github.lock().unwrap().calls.len(), calls_before);
    assert_eq!(queued_wakes(&dir, "[sm review] Rajesh's review").len(), 1);

    let (_, meta) = get_json(app.clone(), &format!("/docs/{id}?format=json")).await;
    assert_eq!(meta["state"], "reviewed");
    assert_eq!(meta["reviews"][0]["verdict"], "changes_requested");
    assert_eq!(meta["reviews"][0]["github_review_url"], url.as_str());
    let (_, obligations) = get_json(app.clone(), "/session-obligations").await;
    assert!(owner_doc_session(&obligations, "author01")["waiting_on"]
        .as_array()
        .unwrap()
        .is_empty());

    // Asking again for the same blob is a new request.
    let doc = publish_review_memo(&app, "specs/memo.html", &c2, "author01", true).await;
    assert_eq!(doc["state"], "review_requested");

    // A closed PR with unavailable branch history refuses submission, but permits drafting.
    source.github.lock().unwrap().set_pr(12, "closed", &c2);
    let (_, refused) = submit_review(
        &app,
        &id,
        json!({"submission_id": "sub-bbbbbbbb", "sha": c2, "verdict": "approve"}),
    )
    .await;
    assert_eq!(refused["status"], "failed", "{refused}");
    let (status, _) = post_json(
        app.clone(),
        "/docs",
        json!({"repo": "acme/widgets", "path": "specs/memo.html", "commit_sha": c2,
               "pr_number": 12, "session_id": "author01", "review": true}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (_, _, page) = get_response(app.clone(), "/docs/widgets/specs/memo.html").await;
    assert!(String::from_utf8(page)
        .unwrap()
        .contains("\"canComment\":true"));
    assert_eq!(source.github.lock().unwrap().reviews.len(), 1);
}

#[tokio::test]
async fn owner_doc_review_request_ends_when_its_pr_merges_or_closes() {
    let c1 = "a".repeat(40);
    let source = review_memo_source(&c1);
    let (state, _dir) = owner_docs_state_with(source.clone(), |_| {});
    let app = router(state.clone());
    publish_review_memo(&app, "specs/memo.html", &c1, "author01", true).await;
    let state_of = |path: &'static str| {
        let app = app.clone();
        async move {
            let (_, list) = get_json(app, "/docs?session=author01").await;
            let doc = list["docs"]
                .as_array()
                .unwrap()
                .iter()
                .find(|doc| doc["path"] == path)
                .cloned();
            doc.unwrap()["state"].as_str().unwrap().to_owned()
        }
    };
    let waiting = |obligations: &Value| {
        !owner_doc_session(obligations, "author01")["waiting_on"]
            .as_array()
            .unwrap()
            .is_empty()
    };
    let sweep = |state: &AppState| {
        let state = state.clone();
        tokio::task::spawn_blocking(move || state.end_closed_pr_review_requests().unwrap())
    };

    // An open PR keeps the request.
    sweep(&state).await.unwrap();
    let (_, obligations) = get_json(app.clone(), "/session-obligations").await;
    assert!(waiting(&obligations));

    // The author merges without a review: the request ends, the doc reads as read.
    source.github.lock().unwrap().set_pr(12, "merged", &c1);
    sweep(&state).await.unwrap();
    let (_, obligations) = get_json(app.clone(), "/session-obligations").await;
    assert!(!waiting(&obligations), "{obligations}");
    assert_ne!(state_of("specs/memo.html").await, "review_requested");

    // A closed, unmerged PR ends it too; a PR that fails to load changes nothing.
    source.github.lock().unwrap().set_pr(12, "open", &c1);
    publish_review_memo(&app, "specs/a.html", &c1, "author01", true).await;
    source.github.lock().unwrap().prs.remove(&12);
    sweep(&state).await.unwrap();
    assert_eq!(state_of("specs/a.html").await, "review_requested");
    source.github.lock().unwrap().set_pr(12, "closed", &c1);
    sweep(&state).await.unwrap();
    assert_ne!(state_of("specs/a.html").await, "review_requested");
}

#[tokio::test]
async fn owner_doc_on_a_pr_that_does_not_change_it_is_refused_at_publish_and_submit() {
    let c1 = "a".repeat(40);
    let source = review_memo_source(&c1);
    let (app, dir) = owner_docs_app(source.clone());
    let id = publish_review_memo(&app, "specs/memo.html", &c1, "author01", true).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    add_draft(&app, &id, &c1, json!(3), "Buy the dip.", "Why now?").await;

    // The PR later stops changing the doc: the submit says why, nothing
    // reaches GitHub, and the drafts stay.
    {
        let mut github = source.github.lock().unwrap();
        github.unchanged_paths.insert("specs/memo.html".to_owned());
        github.calls.clear();
    }
    for attempt in 0..2 {
        let (_, error) = submit_review(
            &app,
            &id,
            json!({"submission_id": "sub-nodiff1", "sha": c1, "verdict": "comment"}),
        )
        .await;
        assert_eq!(error["status"], "failed", "attempt {attempt}: {error}");
        assert!(
            error["detail"]
                .as_str()
                .unwrap()
                .contains("PR #12 does not change specs/memo.html"),
            "{error}"
        );
    }
    {
        let github = source.github.lock().unwrap();
        assert!(github.reviews.is_empty());
        assert!(
            !github.calls.contains(&"add_pending_review".to_owned()),
            "{:?}",
            github.calls
        );
    }
    let (_, drafts) = get_json(app.clone(), &format!("/docs/{id}/drafts")).await;
    assert_eq!(drafts["drafts"].as_array().unwrap().len(), 1);
    assert!(queued_wakes(&dir, "[sm review]").is_empty());

    // Publishing a doc on such a PR is refused, with or without --review.
    for review in [true, false] {
        let (status, error) = post_json(
            app.clone(),
            "/docs",
            json!({"repo": "acme/widgets", "path": "specs/memo.html", "commit_sha": c1,
                   "pr_number": 12, "session_id": "author01", "review": review}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert!(
            error["detail"]
                .as_str()
                .unwrap()
                .contains("Push a change to specs/memo.html"),
            "{error}"
        );
    }

    // Once the head moves on, the reviewed revision is an older one. GitHub
    // resolves its comments against the diff at that commit (spec F7), so
    // the head diff no longer decides and the same submission posts.
    source
        .github
        .lock()
        .unwrap()
        .set_pr(12, "open", &"b".repeat(40));
    let (status, review) = submit_review(
        &app,
        &id,
        json!({"submission_id": "sub-nodiff1", "sha": c1, "verdict": "comment"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{review}");
    assert_eq!(review["line_comment_count"], 1);
}

#[tokio::test]
async fn owner_doc_review_failure_deletes_the_pending_review_and_keeps_drafts() {
    let c1 = "a".repeat(40);
    let source = review_memo_source(&c1);
    let (app, dir) = owner_docs_app(source.clone());
    let id = publish_review_memo(&app, "specs/memo.html", &c1, "author01", true).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    add_draft(&app, &id, &c1, json!(3), "Buy the dip.", "Why now?").await;
    add_draft(&app, &id, &c1, Value::Null, "", "Overall.").await;

    for failure in ["submit", "file_thread"] {
        {
            let mut github = source.github.lock().unwrap();
            github.fail_submit = failure == "submit";
            github.fail_file_threads = failure == "file_thread";
            github.calls.clear();
        }
        let submission = format!("sub-fail-{failure}");
        let (_, error) = submit_review(
            &app,
            &id,
            json!({"submission_id": submission, "sha": c1, "verdict": "comment"}),
        )
        .await;
        // GitHub's "Something went wrong" is transient: retried until the
        // policy gives up, each attempt cleaning up its pending review.
        assert_eq!(error["status"], "failed", "{error}");
        {
            let github = source.github.lock().unwrap();
            assert!(
                github.reviews.is_empty(),
                "{failure}: pending review left behind"
            );
            assert!(
                github.calls.contains(&"delete".to_owned()),
                "{:?}",
                github.calls
            );
        }
        // The drafts stay.
        let (_, drafts) = get_json(app.clone(), &format!("/docs/{id}/drafts")).await;
        assert_eq!(drafts["drafts"].as_array().unwrap().len(), 2);
    }
    assert!(queued_wakes(&dir, "[sm review]").is_empty());

    // A leftover pending review under the owner's account blocks the next one.
    {
        let mut github = source.github.lock().unwrap();
        github.fail_submit = false;
        github.fail_file_threads = false;
        github.add_review(&c1, "PENDING", "started in the GitHub UI");
    }
    let (_, blocked) = submit_review(
        &app,
        &id,
        json!({"submission_id": "sub-blocked1", "sha": c1, "verdict": "comment"}),
    )
    .await;
    assert_eq!(blocked["status"], "failed", "{blocked}");
    source.github.lock().unwrap().reviews.clear();
    let (status, review) = submit_review(
        &app,
        &id,
        json!({"submission_id": "sub-works01", "sha": c1, "verdict": "comment"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{review}");
    assert_eq!(review["line_comment_count"], 1);
    assert_eq!(review["file_comment_count"], 1);
    assert_eq!(queued_wakes(&dir, "[sm review]").len(), 1);
}

#[tokio::test]
async fn owner_doc_review_reconciles_a_submission_a_crash_interrupted() {
    let c1 = "a".repeat(40);
    let blob = git_blob_sha(REVIEW_MEMO);
    let source = review_memo_source(&c1);
    let (app, dir) = owner_docs_app(source.clone());
    let store = OwnerDocStore::new(dir.join("message_queue.db"));
    let marker = |id: &str| format!("<!-- sm-review:{id} -->");

    // Crash after submitPullRequestReview: the review is on GitHub, the row
    // still says submitting. The retry finishes from GitHub, posting nothing.
    let doc_a = publish_review_memo(&app, "specs/a.html", &c1, "author01", true).await;
    let id_a = doc_a["id"].as_str().unwrap();
    add_draft(&app, id_a, &c1, json!(3), "Buy the dip.", "Why now?").await;
    // GitHub's side first: the worker may pick the row up the moment it exists.
    {
        let mut github = source.github.lock().unwrap();
        let node = github.add_review(
            &c1,
            "COMMENTED",
            &format!("**Verdict: Comments**\n\n{}", marker("sub-crash-after")),
        );
        let review = github.review_mut(&node).unwrap();
        review
            .threads
            .push((Some(3), "> Buy the dip.\n\nWhy now?".to_owned()));
        review.threads.push((None, "Overall.".to_owned()));
        github.calls.clear();
    }
    store
        .begin_review(
            "sub-crash-after",
            id_a,
            &c1,
            &blob,
            OwnerDocVerdict::Comment,
            None,
        )
        .unwrap();
    let submit_a = json!({"submission_id": "sub-crash-after", "sha": c1, "verdict": "comment"});
    for _ in 0..2 {
        let (status, review) = submit_review(&app, id_a, submit_a.clone()).await;
        assert_eq!(status, StatusCode::OK, "{review}");
        assert_eq!(review["status"], "posted");
        assert_eq!(review["line_comment_count"], 1);
        assert_eq!(review["file_comment_count"], 1);
    }
    assert_eq!(source.github.lock().unwrap().calls, ["viewer_reviews"]);
    assert_eq!(source.github.lock().unwrap().reviews.len(), 1);
    assert_eq!(queued_wakes(&dir, "[sm review]").len(), 1);
    let (_, drafts) = get_json(app.clone(), &format!("/docs/{id_a}/drafts")).await;
    assert!(drafts["drafts"].as_array().unwrap().is_empty());

    // Crash after addPullRequestReview, one of two threads added: the retry
    // resumes the pending review, adds only the missing thread, submits it.
    source.github.lock().unwrap().reviews.clear();
    let doc_b = publish_review_memo(&app, "specs/b.html", &c1, "author01", true).await;
    let id_b = doc_b["id"].as_str().unwrap();
    add_draft(&app, id_b, &c1, json!(3), "Buy the dip.", "Why now?").await;
    add_draft(&app, id_b, &c1, json!(4), "Size it small.", "How small?").await;
    {
        let mut github = source.github.lock().unwrap();
        let node = github.add_review(
            &c1,
            "PENDING",
            &format!("**Verdict: Approved**\n\n{}", marker("sub-crash-mid")),
        );
        github
            .review_mut(&node)
            .unwrap()
            .threads
            .push((Some(3), "> Buy the dip.\n\nWhy now?".to_owned()));
        github.calls.clear();
        // Under the fake's lock, so the worker cannot start the row before
        // its pending review id is recorded.
        store
            .begin_review(
                "sub-crash-mid",
                id_b,
                &c1,
                &blob,
                OwnerDocVerdict::Approve,
                None,
            )
            .unwrap();
        store
            .set_pending_review_node_id("sub-crash-mid", Some(&node))
            .unwrap();
    }
    let (status, review) = submit_review(
        &app,
        id_b,
        json!({"submission_id": "sub-crash-mid", "sha": c1, "verdict": "approve"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{review}");
    assert_eq!(review["line_comment_count"], 2);
    {
        let github = source.github.lock().unwrap();
        assert_eq!(github.calls, ["viewer_reviews", "line_thread 4", "submit"]);
        assert_eq!(github.reviews.len(), 1);
        assert_eq!(github.reviews[0].threads.len(), 2);
        assert_eq!(github.reviews[0].state, "COMMENTED");
    }

    // Crash before anything reached GitHub: the retry starts clean.
    source.github.lock().unwrap().reviews.clear();
    add_draft(&app, id_b, &c1, json!(5), "Exit on close.", "Or earlier?").await;
    source.github.lock().unwrap().calls.clear();
    store
        .begin_review(
            "sub-crash-before",
            id_b,
            &c1,
            &blob,
            OwnerDocVerdict::Comment,
            None,
        )
        .unwrap();
    let (status, review) = submit_review(
        &app,
        id_b,
        json!({"submission_id": "sub-crash-before", "sha": c1, "verdict": "comment"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{review}");
    assert_eq!(
        source.github.lock().unwrap().calls,
        [
            "viewer_reviews",
            "pull_request",
            "pr_files",
            "add_pending_review",
            "line_thread 5",
            "submit"
        ]
    );
    assert_eq!(queued_wakes(&dir, "[sm review]").len(), 3);
}

#[tokio::test]
async fn owner_doc_review_wake_goes_to_a_retired_authors_parent_or_nobody() {
    let c1 = "a".repeat(40);
    let source = review_memo_source(&c1);
    let (app, dir) = owner_docs_app(source.clone());
    for (path, author, submission, expected) in [
        ("specs/a.html", "retired1", "sub-retired1", Some("author01")),
        ("specs/b.html", "orphan01", "sub-orphan01", None),
    ] {
        let id = publish_review_memo(&app, path, &c1, author, false).await["id"]
            .as_str()
            .unwrap()
            .to_owned();
        add_draft(&app, &id, &c1, json!(3), "Buy the dip.", "Why now?").await;
        let (status, review) = submit_review(
            &app,
            &id,
            json!({"submission_id": submission, "sha": c1, "verdict": "comment"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{review}");
        assert_eq!(review["delivered_to_session_id"], json!(expected));
        let (_, meta) = get_json(app.clone(), &format!("/docs/{id}?format=json")).await;
        assert_eq!(meta["review_undelivered"], expected.is_none(), "{meta}");
    }
    let wakes = queued_wakes(&dir, "[sm review]");
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0].0, "author01");
    let (_, obligations) = get_json(app.clone(), "/session-obligations").await;
    assert_eq!(
        owner_doc_session(&obligations, "orphan01")["docs"][0]["review_undelivered"],
        true
    );
}

#[tokio::test]
async fn owner_doc_reader_defaults_to_the_latest_publish_and_links_the_pr_head() {
    let (c1, head) = ("a".repeat(40), "c".repeat(40));
    let source = review_memo_source(&head);
    source.put(
        "acme/widgets",
        "specs/memo.html",
        &head,
        b"<html><body>\n<p>Pushed, not republished.</p>\n</body></html>\n",
    );
    let (app, _dir) = owner_docs_app(source.clone());
    let id = publish_review_memo(&app, "specs/memo.html", &c1, "author01", false).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, _, page) = get_response(app.clone(), "/docs/widgets/specs/memo.html").await;
    let page = String::from_utf8(page).unwrap();
    assert!(
        page.contains(&format!("\"sha\":\"{c1}\"")),
        "latest publish, not the PR head"
    );
    assert!(page.contains("Buy the dip."));

    let (status, heads) = get_json(app.clone(), &format!("/docs/{id}/head")).await;
    assert_eq!(status, StatusCode::OK, "{heads}");
    assert_eq!(heads["latest_published_sha"], c1.as_str());
    assert_eq!(heads["pr_head_sha"], head.as_str());
    assert_eq!(heads["pr_state"], "open");
    assert_eq!(heads["pr_head_blob_differs"], true);
    assert_eq!(
        heads["pr_head_reader_path"],
        "/docs/widgets/specs/memo.html?version=cccccccccccc"
    );
    // The banner's link renders the unpublished head in place.
    let (status, _, page) = get_response(
        app.clone(),
        "/docs/widgets/specs/memo.html?version=cccccccccccc",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let page = String::from_utf8(page).unwrap();
    assert!(
        page.contains("Pushed, not republished.") && page.contains(&format!("\"sha\":\"{head}\""))
    );
    let (_, heads) = get_json(app.clone(), &format!("/docs/{id}/head?sha={head}")).await;
    assert_eq!(heads["pr_head_blob_differs"], false);
    // Any other unknown version is still a 404.
    let (status, _) = get_json(
        app.clone(),
        "/docs/widgets/specs/memo.html?version=dddddddddddd",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A head whose file matches the published blob is not "newer".
    source
        .github
        .lock()
        .unwrap()
        .set_pr(12, "open", &"b".repeat(40));
    let (app, _dir) = owner_docs_app(source);
    let id = publish_review_memo(&app, "specs/memo.html", &c1, "author01", false).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, heads) = get_json(app.clone(), &format!("/docs/{id}/head")).await;
    assert_eq!(heads["pr_head_blob_differs"], false);
}

fn doc_file_token(secret: &str, doc_id: &str, expires_at: i64) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(format!("files|{doc_id}|{expires_at}").as_bytes());
    format!(
        "smdf_{doc_id}.{expires_at}.{}",
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    )
}

fn doc_token(secret: &str, doc_id: &str, expires_at: i64) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(format!("{doc_id}|{expires_at}").as_bytes());
    format!(
        "smdt_{doc_id}.{expires_at}.{}",
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    )
}

#[tokio::test]
async fn owner_doc_token_opens_the_json_endpoints_for_its_own_doc_only() {
    const SECRET: &str = "doc-token-test-secret";
    let c1 = "a".repeat(40);
    let source = review_memo_source(&c1);
    let (app, dir) = owner_docs_app_with(source, |config| {
        config.google_auth = GoogleAuthConfig {
            enabled: true,
            public_host: Some("sm.example.com".to_owned()),
            session_cookie_secret: Some(SECRET.to_owned()),
            ..GoogleAuthConfig::default()
        };
    });
    let store = OwnerDocStore::new(dir.join("message_queue.db"));
    let publish = |path: &str| sm_server::owner_docs::PublishOwnerDoc {
        repo: "acme/widgets".into(),
        path: path.into(),
        pr_number: Some(12),
        session_id: "author01".into(),
        session_name: None,
        title: "Memo".into(),
        note: None,
        commit_sha: "a".repeat(40),
        blob_sha: git_blob_sha(REVIEW_MEMO),
        review_requested: false,
        checkout_root: None,
    };
    let id = store
        .publish(publish("specs/memo.html"), |_| true)
        .unwrap()
        .doc
        .id;
    let other = store
        .publish(publish("specs/a.html"), |_| true)
        .unwrap()
        .doc
        .id;
    let now = unix_timestamp();
    let valid = doc_token(SECRET, &id, now + 3600);
    let external = SocketAddr::from(([203, 0, 113, 7], 443));
    let get = |uri: String, token: Option<String>| {
        let app = app.clone();
        async move {
            let mut request = Request::builder().uri(uri).header("host", "sm.example.com");
            if let Some(token) = token {
                request = request.header("x-sm-doc-token", token);
            }
            let mut request = request.body(Body::empty()).unwrap();
            request.extensions_mut().insert(ConnectInfo(external));
            app.oneshot(request).await.unwrap().status()
        }
    };
    // Its own doc, at any revision.
    assert_eq!(
        get(format!("/docs/{id}/head"), Some(valid.clone())).await,
        StatusCode::OK
    );
    assert_eq!(
        get(format!("/docs/{id}/head?sha={c1}"), Some(valid.clone())).await,
        StatusCode::OK
    );
    assert_eq!(
        get(format!("/docs/{id}/drafts"), Some(valid.clone())).await,
        StatusCode::OK
    );
    let (status, draft) = post_json_with_headers_and_peer(
        app.clone(),
        &format!("/docs/{id}/drafts"),
        json!({"sha": c1, "line": 3, "quote": "Buy", "body": "Why?"}),
        &[
            ("host", "sm.example.com"),
            ("x-sm-doc-token", valid.as_str()),
        ],
        Some(external),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{draft}");
    // Not another doc, not expired or forged, and never the page itself.
    for (uri, token) in [
        (format!("/docs/{other}/head"), Some(valid.clone())),
        (format!("/docs/{other}/drafts"), Some(valid.clone())),
        (
            format!("/docs/{id}/head"),
            Some(doc_token(SECRET, &id, now - 1)),
        ),
        (
            format!("/docs/{id}/head"),
            Some(doc_token("wrong-secret", &id, now + 3600)),
        ),
        (format!("/docs/{id}/head"), None),
        (format!("/docs/{id}/view"), Some(valid.clone())),
        (
            "/docs/widgets/specs/memo.html".to_owned(),
            Some(valid.clone()),
        ),
    ] {
        let status = get(uri.clone(), token).await;
        assert!(
            matches!(
                status,
                StatusCode::UNAUTHORIZED | StatusCode::SERVICE_UNAVAILABLE
            ),
            "{uri}: {status}"
        );
    }
    let (status, _) = post_json_with_headers_and_peer(
        app.clone(),
        &format!("/docs/{other}/review"),
        json!({"submission_id": "sub-otherdoc", "sha": c1, "verdict": "comment"}),
        &[
            ("host", "sm.example.com"),
            ("x-sm-doc-token", valid.as_str()),
        ],
        Some(external),
    )
    .await;
    assert!(matches!(
        status,
        StatusCode::UNAUTHORIZED | StatusCode::SERVICE_UNAVAILABLE
    ));
}

async fn get_with_headers(
    app: &axum::Router,
    uri: &str,
    headers: &[(&str, &str)],
    peer: Option<SocketAddr>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut request = Request::builder().uri(uri);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let mut request = request.body(Body::empty()).unwrap();
    if let Some(peer) = peer {
        request.extensions_mut().insert(ConnectInfo(peer));
    }
    let response = app.clone().oneshot(request).await.unwrap();
    let (status, headers) = (response.status(), response.headers().clone());
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, headers, body.to_vec())
}

/// `docs/working/walk.html` references `walk/chart.png`; the image changed
/// between the two publishes.
fn walkthrough_source(c1: &str, c2: &str) -> StubDocSource {
    let source = StubDocSource::default();
    let page = b"<html><body>\n<img src=\"walk/chart.png\">\n</body></html>\n";
    for (sha, image) in [(c1, &b"png-v1"[..]), (c2, &b"png-v2"[..])] {
        source.put("acme/widgets", "docs/working/walk.html", sha, page);
        source.put("acme/widgets", "docs/working/walk/chart.png", sha, image);
        source.put(
            "acme/widgets",
            "docs/working/walk/notes.html",
            sha,
            b"<p>x</p>",
        );
        source.put("acme/widgets", "other/chart.png", sha, b"elsewhere");
    }
    source
}

#[tokio::test]
async fn owner_doc_reader_serves_the_files_beside_a_doc_at_the_revision_read() {
    let (c1, c2) = ("a".repeat(40), "c".repeat(40));
    let (app, _dir) = owner_docs_app(walkthrough_source(&c1, &c2));
    for sha in [&c1, &c2] {
        let (status, doc) = post_json(
            app.clone(),
            "/docs",
            json!({"repo": "acme/widgets", "path": "docs/working/walk.html",
                   "commit_sha": sha, "session_id": "author01"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{doc}");
    }
    let image = "/docs/widgets/docs/working/walk/chart.png";

    // Without a Referer, the newest publish.
    let (status, headers, body) = get_response(app.clone(), image).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"png-v2");
    assert_eq!(headers["content-type"], "image/png");
    assert_eq!(headers["x-content-type-options"], "nosniff");
    let etag = headers["etag"].to_str().unwrap().to_owned();

    // The revision the page shows, named by the Referer.
    let (status, _, body) = get_with_headers(
        &app,
        image,
        &[(
            "referer",
            "https://sm.example.com/docs/widgets/docs/working/walk.html?version=aaaaaaaaaaaa",
        )],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"png-v1");

    // Unchanged since the last read.
    let (status, _, body) =
        get_with_headers(&app, image, &[("if-none-match", etag.as_str())], None).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());

    // Outside the doc's directory, not a static file type, or not in git.
    for (uri, detail) in [
        ("/docs/widgets/other/chart.png", "Doc not found"),
        (
            "/docs/widgets/docs/working/walk/notes.html",
            "Doc not found",
        ),
        ("/docs/gadgets/docs/working/walk/chart.png", "Doc not found"),
        (
            "/docs/widgets/docs/working/walk/absent.png",
            "docs/working/walk/absent.png does not exist at ccccccc",
        ),
    ] {
        let (status, body) = get_json(app.clone(), uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
        assert_eq!(body["detail"], detail, "{uri}");
    }
}

#[tokio::test]
async fn owner_doc_page_cookie_opens_only_the_files_beside_that_doc() {
    const SECRET: &str = "doc-file-cookie-secret";
    let (c1, c2) = ("a".repeat(40), "c".repeat(40));
    let (app, dir) = owner_docs_app_with(walkthrough_source(&c1, &c2), |config| {
        config.google_auth = GoogleAuthConfig {
            enabled: true,
            public_host: Some("sm.example.com".to_owned()),
            session_cookie_secret: Some(SECRET.to_owned()),
            ..GoogleAuthConfig::default()
        };
    });
    let store = OwnerDocStore::new(dir.join("message_queue.db"));
    let publish = |path: &str| sm_server::owner_docs::PublishOwnerDoc {
        repo: "acme/widgets".into(),
        path: path.into(),
        pr_number: None,
        session_id: "author01".into(),
        session_name: None,
        title: "Walkthrough".into(),
        note: None,
        commit_sha: c1.clone(),
        blob_sha: "0".repeat(40),
        review_requested: false,
        checkout_root: None,
    };
    let id = store
        .publish(publish("docs/working/walk.html"), |_| true)
        .unwrap()
        .doc
        .id;
    let other = store
        .publish(publish("other/memo.html"), |_| true)
        .unwrap()
        .doc
        .id;

    // The page sets the cookie, scoped to its directory. (A local read skips
    // owner auth, the way the Android reader's device token passes it.)
    let (status, headers, _) = get_with_headers(
        &app,
        "/docs/widgets/docs/working/walk.html",
        &[("host", "localhost")],
        Some(SocketAddr::from(([127, 0, 0, 1], 49152))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let cookie = headers["set-cookie"].to_str().unwrap();
    assert!(
        cookie.starts_with(&format!("sm_doc_{id}=smdf_{id}."))
            && cookie.contains("; Path=/docs/widgets/docs/working/;")
            && cookie.contains("HttpOnly"),
        "{cookie}"
    );

    let external = Some(SocketAddr::from(([203, 0, 113, 7], 443)));
    let valid = format!(
        "sm_doc_{id}={}",
        doc_file_token(SECRET, &id, unix_timestamp() + 3600)
    );
    let get = |uri: &'static str, cookie: String| {
        let app = app.clone();
        async move {
            get_with_headers(
                &app,
                uri,
                &[("host", "sm.example.com"), ("cookie", cookie.as_str())],
                external,
            )
            .await
        }
    };
    let (status, headers, body) =
        get("/docs/widgets/docs/working/walk/chart.png", valid.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "image/png");
    assert_eq!(body, b"png-v1");

    // Not the page, not another doc's files, not an expired or foreign cookie.
    for (uri, cookie) in [
        ("/docs/widgets/docs/working/walk.html", valid.clone()),
        ("/docs/widgets/other/chart.png", valid.clone()),
        (
            "/docs/widgets/docs/working/walk/chart.png",
            format!(
                "sm_doc_{id}={}",
                doc_file_token(SECRET, &id, unix_timestamp() - 1)
            ),
        ),
        (
            "/docs/widgets/docs/working/walk/chart.png",
            format!(
                "sm_doc_{other}={}",
                doc_file_token(SECRET, &other, unix_timestamp() + 3600)
            ),
        ),
        ("/docs/widgets/docs/working/walk/chart.png", String::new()),
        // The page token the page's scripts can read does not open files.
        (
            "/docs/widgets/docs/working/walk/chart.png",
            format!(
                "sm_doc_{id}={}",
                doc_token(SECRET, &id, unix_timestamp() + 3600)
            ),
        ),
    ] {
        let (status, _, _) = get(uri, cookie.clone()).await;
        assert!(
            matches!(
                status,
                StatusCode::UNAUTHORIZED | StatusCode::SERVICE_UNAVAILABLE
            ),
            "{uri} {cookie}: {status}"
        );
    }
}

#[tokio::test]
async fn owner_doc_review_a_newer_submission_from_another_device_takes_over() {
    let c1 = "a".repeat(40);
    let source = review_memo_source(&c1);
    let (app, dir) = owner_docs_app_retrying(source.clone(), parked_review_retry());
    let id = publish_review_memo(&app, "specs/memo.html", &c1, "author01", true).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    add_draft(&app, &id, &c1, json!(3), "Buy the dip.", "Why now?").await;
    let payload = |submission: &str, verdict: &str, body: &str| {
        json!({"submission_id": submission, "sha": "a".repeat(40),
               "verdict": verdict, "body": body})
    };
    let path = format!("/docs/{id}/review");

    // Tab A's attempt is refused: its row is failed, the drafts stay.
    source.github.lock().unwrap().refuse_submit = true;
    let (_, failed) = submit_review(&app, &id, payload("sub-tab-a", "approve", "Ship it.")).await;
    assert_eq!(failed["status"], "failed", "{failed}");
    // Device B submits the same drafts under its own id and gets stuck.
    {
        let mut github = source.github.lock().unwrap();
        github.refuse_submit = false;
        github.fail_submit = true;
        github.fail_delete = true;
    }
    let (status, _) = post_json(
        app.clone(),
        &path,
        payload("sub-device-b", "changes_requested", "Not yet."),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(parked(&dir, "sub-device-b").await["status"], "submitting");
    {
        let mut github = source.github.lock().unwrap();
        github.fail_submit = false;
        github.fail_delete = false;
        github.calls.clear();
    }
    let store = OwnerDocStore::new(dir.join("message_queue.db"));

    // Tab A's retry does not revive its own row past B's: it is handed B's
    // submission to resume, verdict and text included.
    let (status, refused) = post_json(
        app.clone(),
        &path,
        payload("sub-tab-a", "approve", "Ship it."),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(
        refused["unfinished_review"],
        json!({"id": "sub-device-b", "verdict": "changes_requested", "body": "Not yet."})
    );
    assert_eq!(store.review("sub-tab-a").unwrap().unwrap().status, "failed");
    assert!(source.github.lock().unwrap().calls.is_empty());

    // Confirming resumes B's; A's retry after that is closed, not posted.
    let (status, review) =
        retry_review_now(&app, &dir, &id, payload("sub-device-b", "comment", "")).await;
    assert_eq!(status, StatusCode::OK, "{review}");
    assert_eq!(review["verdict"], "changes_requested");
    let (status, refused) = post_json(
        app.clone(),
        &path,
        payload("sub-tab-a", "approve", "Ship it."),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["unfinished_review"], Value::Null);
    assert_eq!(store.review("sub-tab-a").unwrap().unwrap().status, "failed");
    assert_eq!(source.github.lock().unwrap().reviews.len(), 1);
    assert_eq!(queued_wakes(&dir, "[sm review]").len(), 1);

    // The newest failed attempt still retries under its own id.
    add_draft(&app, &id, &c1, json!(3), "Buy the dip.", "And later?").await;
    source.github.lock().unwrap().refuse_submit = true;
    let (_, failed) = submit_review(&app, &id, payload("sub-tab-a-2", "comment", "")).await;
    assert_eq!(failed["status"], "failed", "{failed}");
    assert_eq!(
        failed["detail"],
        "GitHub refused the review: Review cannot be submitted"
    );
    source.github.lock().unwrap().refuse_submit = false;
    let (status, review) = submit_review(&app, &id, payload("sub-tab-a-2", "comment", "")).await;
    assert_eq!(status, StatusCode::OK, "{review}");
    assert_eq!(queued_wakes(&dir, "[sm review]").len(), 2);
}

#[tokio::test]
async fn owner_doc_review_retries_under_one_id_never_post_twice() {
    let c1 = "a".repeat(40);
    let source = review_memo_source(&c1);
    let (app, dir) = owner_docs_app_retrying(source.clone(), parked_review_retry());
    let body = |submission: &str| json!({"submission_id": submission, "sha": "a".repeat(40), "verdict": "comment"});
    let submit = |id: String, submission: &'static str| {
        let app = app.clone();
        async move { submit_review(&app, &id, body(submission)).await }
    };
    let start = |id: String, submission: &'static str| {
        let app = app.clone();
        async move { post_json(app, &format!("/docs/{id}/review"), body(submission)).await }
    };
    let doc = |path: &'static str| {
        let app = app.clone();
        async move {
            let c1 = "a".repeat(40);
            let id = publish_review_memo(&app, path, &c1, "author01", true).await["id"]
                .as_str()
                .unwrap()
                .to_owned();
            add_draft(&app, &id, &c1, json!(3), "Buy the dip.", "Why now?").await;
            add_draft(&app, &id, &c1, Value::Null, "", "Overall.").await;
            id
        }
    };
    let take_only_review = |source: &StubDocSource| {
        let mut github = source.github.lock().unwrap();
        assert_eq!(github.reviews.len(), 1, "{:?}", github.reviews);
        github.reviews.remove(0)
    };

    // A failed attempt is retried under the same id once GitHub recovers.
    let id = doc("specs/memo.html").await;
    source.github.lock().unwrap().fail_submit = true;
    let (status, _) = start(id.clone(), "sub-retry-failed").await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let retrying = parked(&dir, "sub-retry-failed").await;
    assert_eq!(retrying["status"], "submitting", "{retrying}");
    source.github.lock().unwrap().fail_submit = false;
    let (status, review) = retry_review_now(&app, &dir, &id, body("sub-retry-failed")).await;
    assert_eq!(status, StatusCode::OK, "{review}");
    assert_eq!(take_only_review(&source).threads.len(), 2);

    // addPullRequestReview takes effect but its response is lost: the review
    // found by its marker is used, not abandoned.
    let id = doc("specs/a.html").await;
    source.github.lock().unwrap().lose_pending_response = true;
    let (status, review) = submit(id, "sub-lost-pending").await;
    source.github.lock().unwrap().lose_pending_response = false;
    assert_eq!(status, StatusCode::OK, "{review}");
    let posted = take_only_review(&source);
    assert_eq!(posted.state, "COMMENTED");
    assert_eq!(posted.threads.len(), 2);

    // Submitting fails and so does deleting the pending review: the row
    // stays recoverable, and the retry resumes that pending review without
    // repeating its threads.
    let id = doc("specs/b.html").await;
    {
        let mut github = source.github.lock().unwrap();
        github.fail_submit = true;
        github.fail_delete = true;
    }
    let (status, error) = start(id.clone(), "sub-stuck-delete").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{error}");
    parked(&dir, "sub-stuck-delete").await;
    let store = OwnerDocStore::new(dir.join("message_queue.db"));
    assert_eq!(
        store.review("sub-stuck-delete").unwrap().unwrap().status,
        "submitting"
    );
    // Until it resolves, its drafts are frozen, and a reloaded page (which
    // lost the id) is handed the unfinished submission to resume.
    let (_, drafts) = get_json(app.clone(), &format!("/docs/{id}/drafts")).await;
    let draft_id = drafts["drafts"][0]["id"].as_str().unwrap().to_owned();
    let (status, _) = patch_json(
        app.clone(),
        &format!("/docs/{id}/drafts/{draft_id}"),
        json!({"body": "edited mid-submit"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = delete_json(
        app.clone(),
        &format!("/docs/{id}/drafts/{draft_id}"),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = post_json(
        app.clone(),
        &format!("/docs/{id}/drafts"),
        json!({"sha": c1, "line": 3, "body": "added mid-submit"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (_, _, page) = get_response(app.clone(), "/docs/widgets/specs/b.html").await;
    assert!(String::from_utf8(page).unwrap().contains(
        "\"unfinishedReview\":{\"body\":\"\",\"id\":\"sub-stuck-delete\",\"verdict\":\"comment\"}"
    ));
    {
        let mut github = source.github.lock().unwrap();
        github.fail_submit = false;
        github.fail_delete = false;
        github.calls.clear();
    }
    // A page that never saw it (loaded before it began) is handed its
    // verdict and text to confirm, not left to post them unseen.
    let (status, refused) = start(id.clone(), "sub-after-reload").await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(
        refused["unfinished_review"],
        json!({"id": "sub-stuck-delete", "verdict": "comment", "body": ""})
    );
    assert!(source.github.lock().unwrap().calls.is_empty());
    let (status, review) = retry_review_now(&app, &dir, &id, body("sub-stuck-delete")).await;
    assert_eq!(review["submission_id"], "sub-stuck-delete");
    assert_eq!(status, StatusCode::OK, "{review}");
    assert_eq!(
        source.github.lock().unwrap().calls,
        ["viewer_reviews", "submit"]
    );
    assert_eq!(take_only_review(&source).threads.len(), 2);
    let (_, _, page) = get_response(app.clone(), "/docs/widgets/specs/b.html").await;
    assert!(String::from_utf8(page)
        .unwrap()
        .contains("\"unfinishedReview\":null"));

    // A line thread that took but whose response was lost is not repeated
    // as a file comment.
    let (_, meta) = get_json(app.clone(), "/docs/widgets/specs/memo.html?format=json").await;
    let memo = meta["id"].as_str().unwrap().to_owned();
    add_draft(&app, &memo, &c1, json!(3), "Buy the dip.", "Again?").await;
    source.github.lock().unwrap().lose_line_response = true;
    let (status, review) = submit(memo.clone(), "sub-lost-line").await;
    source.github.lock().unwrap().lose_line_response = false;
    assert_eq!(status, StatusCode::OK, "{review}");
    assert_eq!(review["line_comment_count"], 1);
    assert_eq!(review["file_comment_count"], 0);
    assert_eq!(
        take_only_review(&source).threads,
        [(Some(3), "> Buy the dip.\n\nAgain?".to_owned())]
    );

    // One wake per posted review, however many attempts it took.
    assert_eq!(queued_wakes(&dir, "[sm review]").len(), 4);

    // A revision holds at most 100 drafts, the page reconciliation reads.
    for n in 0..100 {
        add_draft(&app, &memo, &c1, json!(3), "Buy", &format!("note {n}")).await;
    }
    let (status, refused) = post_json(
        app.clone(),
        &format!("/docs/{memo}/drafts"),
        json!({"sha": c1, "line": 3, "quote": "Buy", "body": "one too many"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    // Another revision has its own budget.
    add_draft(&app, &memo, &"b".repeat(40), json!(3), "Buy", "elsewhere").await;
}

/// Appendix I.10: the submit answers once the review is saved, and GitHub
/// posting and the agent's wake follow without the page (sm#2554).
#[tokio::test]
async fn owner_doc_review_submit_answers_before_github_is_done() {
    let c1 = "a".repeat(40);
    let source = review_memo_source(&c1);
    let (app, dir) = owner_docs_app(source.clone());
    let id = publish_review_memo(&app, "specs/memo.html", &c1, "author01", true).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    add_draft(&app, &id, &c1, json!(3), "Buy the dip.", "Why now?").await;
    source.github.lock().unwrap().submit_delay = Duration::from_secs(3);
    let payload = json!({"submission_id": "sub-instant1", "sha": c1, "verdict": "approve"});
    let path = format!("/docs/{id}/review");

    // The answer comes while GitHub is still inside its 3 s submit: nothing
    // is on GitHub yet. (The 300 ms target is for the release build; this
    // debug build spends most of that opening SQLite connections.)
    let started = Instant::now();
    let (status, queued) = post_json(app.clone(), &path, payload.clone()).await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert!(source
        .github
        .lock()
        .unwrap()
        .reviews
        .iter()
        .all(|review| review.state == "PENDING"));
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
    assert_eq!(
        queued,
        json!({"submission_id": "sub-instant1", "status": "queued"})
    );

    // While GitHub is still answering, the same id only reports progress.
    let (_, head) = get_json(app.clone(), &format!("/docs/{id}/head")).await;
    let sub = &head["review_submission"];
    assert_eq!(sub["submission_id"], "sub-instant1");
    assert!(
        matches!(sub["status"].as_str(), Some("queued" | "submitting")),
        "{sub}"
    );
    assert!(sub["queued_at"].is_string(), "{sub}");
    let (status, again) = post_json(app.clone(), &path, payload.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{again}");
    assert!(queued_wakes(&dir, "[sm review]").is_empty());

    let settled = settled_submission(&app, &id, "sub-instant1").await;
    assert_eq!(settled["status"], "posted", "{settled}");
    assert!(settled["github_review_url"].is_string());
    assert_eq!(settled["delivered_to_session_id"], "author01");
    let submits = source
        .github
        .lock()
        .unwrap()
        .calls
        .iter()
        .filter(|call| *call == "submit")
        .count();
    assert_eq!(submits, 1);
    assert_eq!(source.github.lock().unwrap().reviews.len(), 1);
    assert_eq!(queued_wakes(&dir, "[sm review]").len(), 1);
    let (status, posted) = post_json(app.clone(), &path, payload).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(posted["status"], "posted");
}

#[tokio::test]
async fn owner_doc_review_retries_transient_failures_and_ends_refusals_at_once() {
    let c1 = "a".repeat(40);
    let source = review_memo_source(&c1);
    let (app, dir) = owner_docs_app_retrying(
        source.clone(),
        ReviewRetryPolicy {
            delays: vec![Duration::from_millis(20)],
            then_every: Duration::from_millis(20),
            give_up_after: Duration::from_secs(30),
        },
    );
    let id = publish_review_memo(&app, "specs/memo.html", &c1, "author01", true).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    add_draft(&app, &id, &c1, json!(3), "Buy the dip.", "Why now?").await;

    // Five 502s, then GitHub recovers: the sixth attempt posts, once.
    source.github.lock().unwrap().flaky_submits = 5;
    let (status, review) = submit_review(
        &app,
        &id,
        json!({"submission_id": "sub-flaky001", "sha": c1, "verdict": "comment"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{review}");
    {
        let github = source.github.lock().unwrap();
        assert_eq!(github.calls.iter().filter(|c| *c == "submit").count(), 6);
        assert_eq!(
            github
                .reviews
                .iter()
                .filter(|r| r.state != "PENDING")
                .count(),
            1
        );
    }
    let store = OwnerDocStore::new(dir.join("message_queue.db"));
    let row = store.review("sub-flaky001").unwrap().unwrap();
    assert_eq!(row.schedule.attempts, 5);
    assert_eq!(row.error, None);
    assert_eq!(queued_wakes(&dir, "[sm review]").len(), 1);

    // A refusal ends the row at once, with GitHub's message on head.
    add_draft(&app, &id, &c1, json!(3), "Buy the dip.", "Still?").await;
    source.github.lock().unwrap().refuse_submit = true;
    let (_, failed) = submit_review(
        &app,
        &id,
        json!({"submission_id": "sub-refused1", "sha": c1, "verdict": "comment"}),
    )
    .await;
    assert_eq!(failed["status"], "failed");
    assert_eq!(
        failed["detail"],
        "GitHub refused the review: Review cannot be submitted"
    );
    assert_eq!(
        store
            .review("sub-refused1")
            .unwrap()
            .unwrap()
            .schedule
            .attempts,
        0
    );
    let (_, drafts) = get_json(app.clone(), &format!("/docs/{id}/drafts")).await;
    assert_eq!(drafts["drafts"].as_array().unwrap().len(), 1);

    // Discard drops the failed row; its drafts stay as drafts.
    let (status, _) = delete_json(
        app.clone(),
        &format!("/docs/{id}/review/sub-refused1"),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(store.review("sub-refused1").unwrap().is_none());
    let (_, drafts) = get_json(app.clone(), &format!("/docs/{id}/drafts")).await;
    assert_eq!(drafts["drafts"].as_array().unwrap().len(), 1);
    let (status, _) = delete_json(
        app.clone(),
        &format!("/docs/{id}/review/sub-flaky001"),
        json!({}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a posted review is not discarded"
    );
}

/// Review findings on #2556: a GitHub outage while resolving a closed PR's
/// target is retried, and a pending review sm could not delete keeps the
/// submission open until it is resumed or deleted.
#[tokio::test]
async fn owner_doc_review_never_strands_a_pending_review_or_a_target_outage() {
    let c1 = "a".repeat(40);
    let source = review_memo_source(&c1);
    let (app, dir) = owner_docs_app_retrying(source.clone(), parked_review_retry());
    let store = OwnerDocStore::new(dir.join("message_queue.db"));
    let id = publish_review_memo(&app, "specs/memo.html", &c1, "author01", true).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    add_draft(&app, &id, &c1, json!(3), "Buy the dip.", "Why now?").await;

    // Refused, and the pending review cannot be deleted: still submitting.
    {
        let mut github = source.github.lock().unwrap();
        github.refuse_submit = true;
        github.fail_delete = true;
    }
    let stuck = json!({"submission_id": "sub-orphan01", "sha": c1, "verdict": "comment"});
    let (status, _) = post_json(app.clone(), &format!("/docs/{id}/review"), stuck.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(parked(&dir, "sub-orphan01").await["status"], "submitting");
    // Once the delete works, the retry resumes it, is refused again, and
    // cleans up before failing.
    source.github.lock().unwrap().fail_delete = false;
    let (_, failed) = retry_review_now(&app, &dir, &id, stuck).await;
    assert_eq!(failed["status"], "failed", "{failed}");
    assert!(source.github.lock().unwrap().reviews.is_empty());
    let row = store.review("sub-orphan01").unwrap().unwrap();
    assert_eq!(row.pending_review_node_id, None);
    let (status, _) = delete_json(
        app.clone(),
        &format!("/docs/{id}/review/sub-orphan01"),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Given up on with the pending review still there (the retry hour ran
    // out): Discard deletes it from GitHub first, or refuses.
    let (app, dir) = owner_docs_app(source.clone());
    let store = OwnerDocStore::new(dir.join("message_queue.db"));
    let id = publish_review_memo(&app, "specs/memo.html", &c1, "author01", true).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    add_draft(&app, &id, &c1, json!(3), "Buy the dip.", "Why now?").await;
    source.github.lock().unwrap().fail_delete = true;
    let (_, failed) = submit_review(
        &app,
        &id,
        json!({"submission_id": "sub-orphan02", "sha": c1, "verdict": "comment"}),
    )
    .await;
    assert_eq!(failed["status"], "failed", "{failed}");
    assert!(store
        .review("sub-orphan02")
        .unwrap()
        .unwrap()
        .pending_review_node_id
        .is_some());
    let discard = format!("/docs/{id}/review/sub-orphan02");
    let (status, _) = delete_json(app.clone(), &discard, json!({})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(store.review("sub-orphan02").unwrap().is_some());
    {
        let mut github = source.github.lock().unwrap();
        github.fail_delete = false;
        github.refuse_submit = false;
    }
    let (status, _) = delete_json(app.clone(), &discard, json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert!(source.github.lock().unwrap().reviews.is_empty());

    // A closed PR whose history lookup hits a GitHub outage waits and
    // retries instead of failing.
    let (app, dir) = owner_docs_app_retrying(source.clone(), parked_review_retry());
    let id = publish_review_memo(&app, "specs/memo.html", &c1, "author01", true).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    {
        let mut github = source.github.lock().unwrap();
        github.set_pr(12, "closed", &c1);
        github.reopen_error = Some("gh api graphql failed: HTTP 502 Bad Gateway".into());
        github.branch_state = Some(json!({"tip": c1, "prs": []}));
    }
    let closed = json!({"submission_id": "sub-outage01", "sha": c1, "verdict": "comment"});
    let (status, _) = post_json(app.clone(), &format!("/docs/{id}/review"), closed.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let waiting = parked(&dir, "sub-outage01").await;
    assert_eq!(waiting["status"], "queued", "{waiting}");
    {
        let mut github = source.github.lock().unwrap();
        github.reopen_error = None;
        github.reopen_info = Some(json!({"state": "CLOSED", "headRefName": "topic"}));
    }
    let (status, posted) = retry_review_now(&app, &dir, &id, closed).await;
    assert_eq!(status, StatusCode::OK, "{posted}");
}

#[tokio::test]
async fn owner_doc_review_worker_finishes_rows_a_restart_left() {
    let c1 = "a".repeat(40);
    let blob = git_blob_sha(REVIEW_MEMO);
    let source = review_memo_source(&c1);
    let (app, dir) = owner_docs_app(source.clone());
    let doc_a = publish_review_memo(&app, "specs/a.html", &c1, "author01", true).await;
    let doc_b = publish_review_memo(&app, "specs/b.html", &c1, "author01", true).await;
    let (id_a, id_b) = (
        doc_a["id"].as_str().unwrap().to_owned(),
        doc_b["id"].as_str().unwrap().to_owned(),
    );
    add_draft(&app, &id_a, &c1, json!(3), "Buy the dip.", "Why now?").await;
    add_draft(&app, &id_b, &c1, json!(3), "Buy the dip.", "Why now?").await;
    drop(app);
    // The previous run saved one row and had started the other.
    let store = OwnerDocStore::new(dir.join("message_queue.db"));
    store
        .queue_review(
            "sub-restart-q",
            &id_a,
            &c1,
            OwnerDocVerdict::Comment,
            None,
            false,
            false,
            0,
        )
        .unwrap();
    store
        .begin_review(
            "sub-restart-s",
            &id_b,
            &c1,
            &blob,
            OwnerDocVerdict::Comment,
            None,
        )
        .unwrap();

    // A scratch server (runtime off) on this state leaves them alone.
    let scratch = router(owner_docs_state_in(&dir, source.clone(), |_| {}));
    let (status, _) = post_json(
        scratch.clone(),
        &format!("/docs/{id_a}/review"),
        json!({"submission_id": "sub-restart-q", "sha": c1, "verdict": "comment"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        store.review("sub-restart-q").unwrap().unwrap().status,
        "queued"
    );
    assert!(source.github.lock().unwrap().reviews.is_empty());
    drop(scratch);

    // The live server picks both up at startup.
    let live = router(owner_docs_state_in(&dir, source.clone(), |config| {
        config.rust_core.runtime_enabled = true;
    }));
    assert_eq!(
        settled_submission(&live, &id_a, "sub-restart-q").await["status"],
        "posted"
    );
    assert_eq!(
        settled_submission(&live, &id_b, "sub-restart-s").await["status"],
        "posted"
    );
    assert_eq!(source.github.lock().unwrap().reviews.len(), 2);
    assert_eq!(queued_wakes(&dir, "[sm review]").len(), 2);
}

#[tokio::test]
async fn session_root_route_resolves_the_persisted_parent_chain() {
    let state_file = unique_temp_path();
    let session = |id: &str, parent: Option<&str>| {
        json!({
            "id": id,
            "name": format!("claude-{id}"),
            "working_dir": "/repo",
            "tmux_session": format!("claude-{id}"),
            "log_file": format!("/tmp/{id}.log"),
            "status": "running",
            "created_at": "2026-06-01T00:00:00",
            "last_activity": "2026-06-01T00:01:00",
            "parent_session_id": parent,
        })
    };
    fs::write(
        &state_file,
        json!({
            "sessions": [
                session("rootseat", None),
                session("childset", Some("rootseat")),
                session("grandset", Some("childset")),
                session("orphanst", Some("missing1")),
            ]
        })
        .to_string(),
    )
    .unwrap();
    let app = router(AppState::new(config_with_state_file(&state_file)));

    let (status, payload) = get_json(app.clone(), "/sessions/grandset/root").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload,
        json!({
            "session_id": "grandset",
            "root_session_id": "rootseat",
            "chain": ["grandset", "childset", "rootseat"],
        })
    );

    let (status, payload) = get_json(app.clone(), "/sessions/rootseat/root").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["root_session_id"], "rootseat");

    let (status, payload) = get_json(app.clone(), "/sessions/orphanst/root").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        payload["detail"],
        "Cannot resolve /root: session orphanst names parent missing1, which has no record"
    );

    let (status, payload) = get_json(app, "/sessions/nobody01/root").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(payload["detail"], "Session not found");
}

#[tokio::test]
async fn owner_doc_merged_review_retries_creation_without_duplicate_pr_or_publish() {
    let sha = "a".repeat(40);
    let tip = "c".repeat(40);
    let head = "d".repeat(40);
    let source = review_memo_source(&sha);
    let (app, dir) = owner_docs_app(source.clone());
    let id = publish_review_memo(&app, "specs/memo.html", &sha, "author01", true).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    add_draft(&app, &id, &sha, json!(3), "Buy the dip.", "Why now?").await;
    for rev in [&tip, &head] {
        source.put("acme/widgets", "specs/memo.html", rev, b"New document");
    }
    {
        let mut g = source.github.lock().unwrap();
        g.set_pr(12, "merged", &sha);
        g.reopen_info =
            Some(json!({"state":"MERGED","baseRefName":"epic","mergedAt":"2026-01-01"}));
        g.branch_state = Some(json!({"tip":tip,"prs":[]}));
        g.lose_pr_response = true;
    }
    let (status, t) = get_json(app.clone(), &format!("/docs/{id}/reopen-target")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(t["base"], "epic");
    assert_eq!(t["doc_changed"], true);
    let payload = json!({"submission_id":"merged-sub-001","sha":sha,"verdict":"comment","body":"Please reconsider"});
    let (_, failed) = submit_review(&app, &id, payload.clone()).await;
    assert_eq!(failed["status"], "failed", "{failed}");
    let store = OwnerDocStore::new(dir.join("message_queue.db"));
    assert_eq!(
        store.review_target("merged-sub-001").unwrap().unwrap()["tip_sha"],
        tip
    );
    for _ in 0..2 {
        let (status, res) = submit_review(&app, &id, payload.clone()).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(res["file_comment_count"], 1);
        assert_eq!(res["line_comment_count"], 0);
    }
    let g = source.github.lock().unwrap();
    assert_eq!(
        g.calls
            .iter()
            .filter(|c| c.as_str() == "create_review_pr")
            .count(),
        1
    );
    assert_eq!(g.reviews.len(), 1);
    assert!(g.reviews[0].threads.is_empty());
    assert_eq!(g.reviews[0].commit, head);
    assert!(g.reviews[0].body.contains("written against aaaaaaa"));
    assert!(g.reviews[0].body.contains("Why now?"));
    assert_eq!(store.get(&id).unwrap().unwrap().pr_number, Some(99));
    let publishes = store.publishes(&id).unwrap();
    assert_eq!(publishes.len(), 2);
    assert_eq!(publishes[0].pr_number, Some(12));
    assert_eq!(publishes[1].pr_number, Some(99));
}

#[tokio::test]
async fn owner_doc_deleted_at_merge_still_takes_a_review_on_a_new_pr() {
    let sha = "a".repeat(40);
    let tip = "c".repeat(40);
    let head = "d".repeat(40);
    let source = review_memo_source(&sha);
    let (app, dir) = owner_docs_app(source.clone());
    let id = publish_review_memo(&app, "specs/memo.html", &sha, "author01", true).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    add_draft(&app, &id, &sha, json!(3), "Buy the dip.", "Why now?").await;
    {
        let mut g = source.github.lock().unwrap();
        g.set_pr(12, "merged", &sha);
        g.reopen_info =
            Some(json!({"state":"MERGED","baseRefName":"main","mergedAt":"2026-01-01"}));
        g.branch_state = Some(json!({"tip":tip,"prs":[]}));
    }
    let (status, t) = get_json(app.clone(), &format!("/docs/{id}/reopen-target")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(t["kind"], "new_pr", "{t}");
    assert_eq!(t["doc_deleted"], true);
    let payload = json!({"submission_id":"deleted-sub-001","sha":sha,"verdict":"comment","body":"Make it mine"});
    let (status, res) = submit_review(&app, &id, payload).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["file_comment_count"], 1);
    {
        let g = source.github.lock().unwrap();
        assert_eq!(g.reviews.len(), 1);
        assert_eq!(g.reviews[0].commit, head);
        let body = &g.reviews[0].body;
        assert!(body.contains(&format!(
            "specs/memo.html is not on main. The reviewed revision is commit {sha}, published on PR #12."
        )));
        assert!(body.contains("Why now?"));
    }
    let store = OwnerDocStore::new(dir.join("message_queue.db"));
    assert_eq!(
        store.publishes(&id).unwrap().len(),
        1,
        "nothing to republish"
    );
    let wakes = queued_wakes(&dir, "[sm review]");
    assert_eq!(wakes.len(), 1);
    assert!(
        wakes[0].1.contains("Opened PR #99 from main"),
        "{}",
        wakes[0].1
    );
    assert!(wakes[0].1.contains("specs/memo.html is not on main"));
}

#[tokio::test]
async fn owner_doc_without_pr_review_goes_to_the_open_pr_changing_it() {
    let sha = "a".repeat(40);
    let head = "d".repeat(40);
    let source = review_memo_source(&sha);
    let (app, dir) = owner_docs_app(source.clone());
    let (status, doc) = post_json(
        app.clone(),
        "/docs",
        json!({"repo": "acme/widgets", "path": "specs/memo.html", "commit_sha": sha,
               "session_id": "author01", "title": "Decision memo"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{doc}");
    let id = doc["id"].as_str().unwrap().to_owned();
    assert_eq!(doc["pr_number"], Value::Null);
    let (status, _, page) = get_response(app.clone(), "/docs/widgets/specs/memo.html").await;
    assert_eq!(status, StatusCode::OK);
    let page = String::from_utf8(page).unwrap();
    assert!(page.contains("\"canComment\":true"), "{page}");
    add_draft(&app, &id, &sha, json!(3), "Buy the dip.", "Why now?").await;
    source.put("acme/widgets", "specs/memo.html", &head, b"New document");
    {
        let mut g = source.github.lock().unwrap();
        g.set_pr(40, "open", &head);
        g.open_prs = Some(json!({"default_branch":"main","prs":[40]}));
    }
    let (status, t) = get_json(app.clone(), &format!("/docs/{id}/reopen-target")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(t, json!({"kind":"attach","pr":40}));
    let payload = json!({"submission_id":"no-pr-sub-001","sha":sha,"verdict":"comment"});
    for _ in 0..2 {
        let (status, res) = submit_review(&app, &id, payload.clone()).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(res["file_comment_count"], 1);
    }
    let g = source.github.lock().unwrap();
    assert!(!g
        .calls
        .iter()
        .any(|c| c == "create_review_pr" || c == "reopen_pr"));
    assert_eq!(g.reviews.len(), 1);
    assert!(g.reviews[0].threads.is_empty());
    assert_eq!(g.reviews[0].commit, head);
    assert!(g.reviews[0].body.contains("written against aaaaaaa"));
    assert!(g.reviews[0].body.contains("Why now?"));
    let store = OwnerDocStore::new(dir.join("message_queue.db"));
    assert_eq!(store.get(&id).unwrap().unwrap().pr_number, Some(40));
    let publishes = store.publishes(&id).unwrap();
    assert_eq!(
        publishes.iter().map(|p| p.pr_number).collect::<Vec<_>>(),
        [None, Some(40)]
    );
    assert_eq!(
        store.review_target("no-pr-sub-001").unwrap().unwrap()["doc_changed"],
        true
    );
}

#[tokio::test]
async fn owner_doc_closed_review_reopens_once_and_preserves_original_commit() {
    let sha = "a".repeat(40);
    let source = review_memo_source(&sha);
    let (app, _dir) = owner_docs_app(source.clone());
    let id = publish_review_memo(&app, "specs/memo.html", &sha, "author01", true).await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    {
        let mut g = source.github.lock().unwrap();
        g.set_pr(12, "closed", &sha);
        g.reopen_info = Some(json!({"state":"CLOSED","headRefName":"topic"}));
        g.branch_state = Some(json!({"tip":sha,"prs":[]}));
    }
    let payload = json!({"submission_id":"closed-sub-001","sha":sha,"verdict":"comment"});
    for _ in 0..2 {
        let (status, res) = submit_review(&app, &id, payload.clone()).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let g = source.github.lock().unwrap();
    assert_eq!(
        g.calls.iter().filter(|c| c.as_str() == "reopen_pr").count(),
        1
    );
    assert_eq!(g.reviews.len(), 1);
    assert_eq!(g.reviews[0].commit, sha);
}

#[tokio::test]
async fn owner_doc_publish_moves_closed_doc_and_preserves_history_but_not_open_doc() {
    for old_state in ["merged", "closed", "open"] {
        let sha = "a".repeat(40);
        let source = review_memo_source(&sha);
        let (app, dir) = owner_docs_app(source.clone());
        let id = publish_review_memo(&app, "specs/memo.html", &sha, "author01", true).await["id"]
            .as_str()
            .unwrap()
            .to_owned();
        {
            let mut g = source.github.lock().unwrap();
            g.set_pr(12, old_state, &sha);
            g.set_pr(13, "open", &sha);
        }
        let payload = json!({"repo":"acme/widgets","path":"specs/memo.html","commit_sha":sha,"pr_number":13,"session_id":"author01"});
        let (status, res) = post_json(app.clone(), "/docs", payload.clone()).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        let new_id = res["id"].as_str().unwrap();
        assert_eq!(new_id == id, old_state != "open");
        let store = OwnerDocStore::new(dir.join("message_queue.db"));
        let pubs = store.publishes(new_id).unwrap();
        assert_eq!(pubs.last().unwrap().pr_number, Some(13));
        if old_state != "open" {
            assert_eq!(pubs.len(), 2);
            assert_eq!(pubs[0].pr_number, Some(12));
        }
        let (_, again) = post_json(app.clone(), "/docs", payload).await;
        assert_eq!(again["id"], new_id);
    }
}

#[tokio::test]
async fn session_tool_calls_usage_disabled_reads_pre_tool_use_rows() {
    let state_file = write_session_fixture();
    let tool_db = unique_temp_path();
    create_tool_usage_fixture_db(&tool_db);
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        tool_logging: ToolLoggingConfig {
            db_path: tool_db.display().to_string(),
        },
        ..AppConfig::default()
    }));

    let (status, payload) = get_json(app.clone(), "/sessions/run12345/tool-calls?limit=2").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["session_id"], "run12345");
    assert_eq!(
        payload["tool_calls"],
        json!([
            {
                "timestamp": "2026-06-01 00:02:00",
                "tool_name": "Bash",
                "hook_type": "PreToolUse"
            },
            {
                "timestamp": "2026-06-01 00:01:00",
                "tool_name": "Read",
                "hook_type": "PreToolUse"
            }
        ])
    );

    let (status, payload) = get_json(app, "/sessions/Runner/tool-calls?limit=2").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["session_id"], "run12345");
    assert_eq!(payload["tool_calls"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn session_tool_calls_usage_disabled_projects_codex_fork_observability_rows() {
    let state_file = unique_temp_path();
    fs::write(
        &state_file,
        json!({
            "sessions": [
                {
                    "id": "forktools",
                    "name": "codex-fork-forktools",
                    "working_dir": "/repo",
                    "tmux_session": "codex-fork-forktools",
                    "tmux_socket_name": null,
                    "node": "primary",
                    "provider": "codex-fork",
                    "log_file": "/tmp/forktools.log",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00",
                    "last_activity": "2026-06-01T00:01:00",
                    "friendly_name": "fork-tools"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let observability_db = unique_temp_path();
    create_codex_observability_fixture_db(&observability_db);
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        codex_observability: CodexObservabilityConfig {
            db_path: observability_db.display().to_string(),
        },
        ..AppConfig::default()
    }));

    let (status, payload) = get_json(app.clone(), "/sessions/forktools/tool-calls?limit=2").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["session_id"], "forktools");
    assert_eq!(
        payload["tool_calls"],
        json!([
            {
                "timestamp": "2026-06-01T00:03:00+00:00",
                "tool_name": "Bash",
                "hook_type": "CodexForkToolCall"
            },
            {
                "timestamp": "2026-06-01T00:05:00+00:00",
                "tool_name": "Edit",
                "hook_type": "CodexForkToolCall"
            }
        ])
    );

    let (status, payload) = get_json(app, "/sessions/fork-tools/tool-calls?limit=2").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["session_id"], "forktools");
    assert_eq!(payload["tool_calls"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn session_tool_calls_codex_fork_missing_observability_db_returns_empty_rows() {
    let state_file = unique_temp_path();
    fs::write(
        &state_file,
        json!({
            "sessions": [
                {
                    "id": "forktools",
                    "name": "codex-fork-forktools",
                    "working_dir": "/repo",
                    "tmux_session": "codex-fork-forktools",
                    "provider": "codex-fork",
                    "log_file": "/tmp/forktools.log",
                    "status": "running",
                    "created_at": "2026-06-01T00:00:00",
                    "last_activity": "2026-06-01T00:01:00"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let app = router(AppState::new(AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        codex_observability: CodexObservabilityConfig {
            db_path: state_file
                .with_extension("missing-codex-observability.db")
                .display()
                .to_string(),
        },
        ..AppConfig::default()
    }));

    let (status, payload) = get_json(app, "/sessions/forktools/tool-calls").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        payload,
        json!({ "session_id": "forktools", "tool_calls": [] })
    );
}

fn create_tool_usage_fixture_db(path: &PathBuf) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE tool_usage (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            timestamp DATETIME DEFAULT CURRENT_TIMESTAMP,
            session_id TEXT,
            hook_type TEXT NOT NULL,
            tool_name TEXT NOT NULL
        );
        INSERT INTO tool_usage (timestamp, session_id, hook_type, tool_name)
        VALUES
            ('2026-06-01 00:00:00', 'run12345', 'PreToolUse', 'Write'),
            ('2026-06-01 00:01:00', 'run12345', 'PreToolUse', 'Read'),
            ('2026-06-01 00:02:00', 'run12345', 'PreToolUse', 'Bash'),
            ('2026-06-01 00:03:00', 'run12345', 'PostToolUse', 'Bash'),
            ('2026-06-01 00:04:00', 'oldstate', 'PreToolUse', 'Glob');
        "#,
    )
    .unwrap();
}

fn create_codex_observability_fixture_db(path: &PathBuf) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE codex_tool_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id TEXT NOT NULL,
            raw_payload_json TEXT,
            created_at TEXT NOT NULL
        );
        INSERT INTO codex_tool_events (session_id, raw_payload_json, created_at)
        VALUES
            ('forktools', '{"tool_name":"Read"}', '2026-06-01T00:00:00+00:00'),
            ('forktools', '{"event_type":"no-tool"}', '2026-06-01T00:01:00+00:00'),
            ('forktools', 'not-json', '2026-06-01T00:02:00+00:00'),
            ('forktools', '{"tool_name":"Bash"}', '2026-06-01T00:03:00+00:00'),
            ('otherfork', '{"tool_name":"Ignore"}', '2026-06-01T00:04:00+00:00'),
            ('forktools', NULL, '2026-06-01T00:04:30+00:00'),
            ('forktools', '{"tool_name":"Edit"}', '2026-06-01T00:05:00+00:00');
        "#,
    )
    .unwrap();
}

//! Owner doc review additions (sm#1580): a `--review` publish notifies the
//! owner, No review needed clears a request, and Assign starts a new agent
//! on a review nobody was left to take.

use axum::{
    body::{to_bytes, Body},
    extract::ConnectInfo,
    http::{Request, StatusCode},
};
use rusqlite::Connection;
use serde_json::{json, Value};
use sm_server::{
    config::{AppConfig, PathsConfig, SmSendConfig},
    http::{
        router, AppState, DocFetchError, DocPullRequest, DocReviewComment, DocReviewOnGitHub,
        OwnerDocSource, SubmittedDocReview,
    },
    owner_docs::{
        git_blob_sha, OwnerDocStore, OwnerDocVerdict, PostedOwnerDocReview, ShareRecipient,
    },
    owner_messages::{NewOwnerMessage, OwnerMessageStore},
};
use std::{
    collections::BTreeMap,
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};
use tower::ServiceExt;

const REPO: &str = "acme/widgets";
const MEMO: &[u8] = b"# Decision memo\n\nBuy.\n";

fn temp_dir() -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "sm-owner-doc-http-{}-{nanos}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Files by `(path, sha)`; every PR is open.
#[derive(Default)]
struct Source {
    files: Mutex<BTreeMap<(String, String), Vec<u8>>>,
    fail_submit: Mutex<bool>,
    comments: Mutex<Vec<DocReviewComment>>,
}

impl OwnerDocSource for Source {
    fn fetch_doc(&self, _repo: &str, path: &str, sha: &str) -> Result<Vec<u8>, DocFetchError> {
        self.files
            .lock()
            .unwrap()
            .get(&(path.to_owned(), sha.to_owned()))
            .cloned()
            .ok_or_else(|| DocFetchError::NotFound("HTTP 404".to_owned()))
    }

    fn fetch_doc_with_blob_sha(
        &self,
        repo: &str,
        path: &str,
        sha: &str,
    ) -> Result<(Vec<u8>, String), DocFetchError> {
        let bytes = self.fetch_doc(repo, path, sha)?;
        let blob = git_blob_sha(&bytes);
        Ok((bytes, blob))
    }

    fn pull_request(&self, repo: &str, pr_number: i64) -> Result<DocPullRequest, String> {
        Ok(DocPullRequest {
            node_id: format!("PR_{pr_number}"),
            state: "open".to_owned(),
            head_sha: "a".repeat(40),
            url: format!("https://github.com/{repo}/pull/{pr_number}"),
        })
    }

    fn add_pending_review(
        &self,
        _pr_node_id: &str,
        _commit_sha: &str,
        _body: &str,
    ) -> Result<String, String> {
        Ok("PRR_pending_1".to_owned())
    }

    fn submit_pending_review(
        &self,
        _review_node_id: &str,
        _body: &str,
    ) -> Result<SubmittedDocReview, String> {
        if *self.fail_submit.lock().unwrap() {
            return Err("HTTP 422 validation failed".to_owned());
        }
        Ok(SubmittedDocReview {
            database_id: Some(77),
            url: "https://github.com/acme/widgets/pull/12#pullrequestreview-77".to_owned(),
            submitted_at: Some(
                time::OffsetDateTime::now_utc()
                    .format(&time::format_description::well_known::Rfc3339)
                    .unwrap(),
            ),
        })
    }

    fn delete_pending_review(&self, _review_node_id: &str) -> Result<(), String> {
        Ok(())
    }

    fn viewer_reviews(
        &self,
        _repo: &str,
        _pr_number: i64,
    ) -> Result<Vec<DocReviewOnGitHub>, String> {
        Ok(Vec::new())
    }

    fn review_comments(&self, _repo: &str, _pr: i64) -> Result<Vec<DocReviewComment>, String> {
        Ok(self.comments.lock().unwrap().clone())
    }
}

struct Fixture {
    app: axum::Router,
    dir: PathBuf,
    state_file: PathBuf,
    source: Arc<Source>,
}

/// `author01` live (claude, opus, high); `retired1` retired with no parent
/// (codex-fork, gpt-5, xhigh).
fn fixture() -> Fixture {
    let dir = temp_dir();
    let state_file = dir.join("sessions.json");
    let session = |id: &str, provider: &str, model: &str, effort: &str, retired: bool| {
        let mut record = json!({
            "id": id, "name": format!("{provider}-{id}"), "friendly_name": format!("{id}-writer"),
            "working_dir": "/repo", "tmux_session": format!("{provider}-{id}"),
            "log_file": dir.join(format!("{id}.log")).display().to_string(),
            "status": if retired { "stopped" } else { "running" },
            "provider": provider, "model": model, "reasoning_effort": effort,
            "created_at": "2026-09-24T00:00:00Z", "last_activity": "2026-09-24T00:01:00Z",
        });
        if retired {
            record["completion_status"] = json!("retired");
        }
        record
    };
    fs::write(
        &state_file,
        json!({"sessions": [
            session("author01", "claude", "opus", "high", false),
            session("retired1", "codex-fork", "gpt-5", "xhigh", true),
        ]})
        .to_string(),
    )
    .unwrap();
    let source = Arc::new(Source::default());
    for sha in ["a", "b", "c"] {
        source
            .files
            .lock()
            .unwrap()
            .insert(("specs/memo.md".to_owned(), sha.repeat(40)), MEMO.to_vec());
    }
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
    config.push.db_path = dir.join("owner_push.db").display().to_string();
    config.work_claims.worktree_root = dir.join("worktrees").display().to_string();
    config.rust_core.fixture_writes_enabled = true;
    config.rust_core.log_dir = Some(dir.join("logs").display().to_string());
    Fixture {
        app: router(AppState::new(config).with_owner_doc_source(source.clone())),
        dir,
        state_file,
        source,
    }
}

async fn request(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 49152))));
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn publish(
    f: &Fixture,
    session: &str,
    sha: &str,
    review: bool,
    checkout_root: Option<&Path>,
) -> Value {
    let (status, body) = request(
        &f.app,
        "POST",
        "/docs",
        Some(json!({
            "repo": REPO, "path": "specs/memo.md", "pr_number": 12,
            "commit_sha": sha.repeat(40), "session_id": session, "review": review,
            "checkout_root": checkout_root.map(|root| root.display().to_string()),
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

#[tokio::test]
async fn ask_an_ended_authors_doc_starts_one_reader_at_the_published_commit() {
    let f = fixture();
    let checkout = f.dir.join("ask-source");
    fs::create_dir_all(checkout.join("specs")).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&checkout)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "reader@example.com"]);
    git(&["config", "user.name", "Reader test"]);
    fs::write(checkout.join("specs/memo.md"), MEMO).unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "publish"]);
    let sha = git(&["rev-parse", "HEAD"]);
    f.source
        .files
        .lock()
        .unwrap()
        .insert(("specs/memo.md".into(), sha.clone()), MEMO.to_vec());
    let (status, published) = request(
        &f.app,
        "POST",
        "/docs",
        Some(json!({
            "repo": REPO, "path": "specs/memo.md", "pr_number": 12,
            "commit_sha": sha, "session_id": "retired1", "checkout_root": checkout,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{published}");
    let doc_id = published["id"].as_str().unwrap();
    let endpoint = format!("/docs/{doc_id}/ask");
    let (status, before) =
        request(&f.app, "GET", &format!("/docs/{doc_id}/ask-target"), None).await;
    assert_eq!(status, StatusCode::OK, "{before}");
    assert_eq!(before["default"], "reader");
    assert_eq!(before["author"]["live"], false);
    assert_eq!(before["author"]["restorable"], true);
    assert!(before["reader"].is_null());

    let (status, first) = request(
        &f.app,
        "POST",
        &endpoint,
        Some(json!({
            "text": "Why buy?", "quote": "Buy.", "target": "reader"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let reader_id = first["recipient"]["id"].as_str().unwrap();
    let reader_path = f
        .dir
        .join("worktrees")
        .join(format!("widgets-ask-{doc_id}"));
    assert_eq!(git(&["rev-parse", "HEAD"]), sha);
    let head = std::process::Command::new("git")
        .arg("-C")
        .arg(&reader_path)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), sha);
    let sessions: Value =
        serde_json::from_str(&fs::read_to_string(&f.state_file).unwrap()).unwrap();
    let reader = sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == reader_id)
        .unwrap();
    assert_eq!(reader["provider"], "claude");
    assert_eq!(reader["model"], "sonnet");
    assert_eq!(reader["reasoning_effort"], "high");
    assert_eq!(reader["parent_session_id"], Value::Null);
    assert_eq!(reader["working_dir"], reader_path.display().to_string());
    let first_prompt = fs::read_to_string(reader["log_file"].as_str().unwrap()).unwrap();
    assert!(first_prompt.contains("Answer this question now:"));
    assert!(first_prompt.contains("Why buy?"));
    let conn = Connection::open(f.dir.join("message_queue.db")).unwrap();
    let (body, delivered): (String, String) = conn
        .query_row(
            "SELECT body, delivered_text FROM owner_message_notes WHERE id = ?1",
            [first["id"].as_str().unwrap()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(body, "> Buy.\n\nWhy buy?");
    assert!(delivered.contains("[Question from Rajesh about \"Decision memo\" rev "));
    assert!(delivered.ends_with("Answer with sm send rajesh."));
    let first_delivery_count: i64 = conn
        .query_row(
            "SELECT count(*) FROM message_queue WHERE id = ?1",
            [format!("owner-note-{}", first["id"].as_str().unwrap())],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(first_delivery_count, 0);

    let (status, second) = request(
        &f.app,
        "POST",
        &endpoint,
        Some(json!({
            "text": "What changes the answer?", "target": "reader"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["recipient"]["id"], reader_id);
    let later_delivery_count: i64 = conn
        .query_row(
            "SELECT count(*) FROM message_queue WHERE id = ?1",
            [format!("owner-note-{}", second["id"].as_str().unwrap())],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(later_delivery_count, 1);
    let count: i64 = conn
        .query_row(
            "SELECT count(*) FROM owner_doc_readers WHERE doc_id = ?1",
            [doc_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    OwnerMessageStore::new(f.dir.join("message_queue.db"))
        .create(NewOwnerMessage {
            human: "rajesh".into(),
            sender_session_id: reader_id.into(),
            sender_session_name: "ask-widgets".into(),
            title: "Why buy?".into(),
            body_markdown: "The memo's reader answer".into(),
            blocking: false,
            blocked: false,
        })
        .unwrap();
    let thread_key = before["thread_key"].as_str().unwrap();
    let encoded_key = thread_key
        .replace(':', "%3A")
        .replace('/', "%2F")
        .replace('#', "%23");
    let thread_url = format!("/inbox/thread/{encoded_key}?format=json");
    let (status, thread) = request(&f.app, "GET", &thread_url, None).await;
    assert_eq!(status, StatusCode::OK, "{thread}");
    assert!(thread["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["html"]
            .as_str()
            .unwrap_or("")
            .contains("The memo's reader answer")));
    fs::write(
        checkout.join("specs/memo.md"),
        "# Decision memo\n\nRevised.\n",
    )
    .unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "republish"]);
    let revised_sha = git(&["rev-parse", "HEAD"]);
    f.source.files.lock().unwrap().insert(
        ("specs/memo.md".into(), revised_sha.clone()),
        b"# Decision memo\n\nRevised.\n".to_vec(),
    );
    let (status, republished) = request(
        &f.app,
        "POST",
        "/docs",
        Some(json!({
            "repo": REPO, "path": "specs/memo.md", "pr_number": 12,
            "commit_sha": revised_sha, "session_id": "retired1", "checkout_root": checkout,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{republished}");
    assert_eq!(republished["id"], doc_id);
    let (status, target) =
        request(&f.app, "GET", &format!("/docs/{doc_id}/ask-target"), None).await;
    assert_eq!(status, StatusCode::OK, "{target}");
    assert!(target["reader"].is_null());
    let (status, revised) = request(
        &f.app,
        "POST",
        &endpoint,
        Some(json!({"text": "What changed?", "target": "reader"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{revised}");
    let revised_reader_id = revised["recipient"]["id"].as_str().unwrap();
    assert_ne!(revised_reader_id, reader_id);
    let revised_head = std::process::Command::new("git")
        .arg("-C")
        .arg(&reader_path)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&revised_head.stdout).trim(),
        revised_sha
    );
    let sessions: Value =
        serde_json::from_str(&fs::read_to_string(&f.state_file).unwrap()).unwrap();
    let old_reader = sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == reader_id)
        .unwrap();
    assert_eq!(old_reader["status"], "stopped");
    let docs = OwnerDocStore::new(f.dir.join("message_queue.db"));
    docs.set_reader(doc_id, "later-reader", "/later/worktree")
        .unwrap();
    let (status, thread) = request(&f.app, "GET", &thread_url, None).await;
    assert_eq!(status, StatusCode::OK, "{thread}");
    assert!(thread["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["html"]
            .as_str()
            .unwrap_or("")
            .contains("The memo's reader answer")));
    git(&["worktree", "remove", reader_path.to_str().unwrap()]);
    fs::remove_dir_all(f.dir).unwrap();
}

#[tokio::test]
async fn ask_a_live_author_uses_the_author_and_the_docs_work_thread() {
    let f = fixture();
    let published = publish(&f, "author01", "a", false, None).await;
    let doc_id = published["id"].as_str().unwrap();
    let (status, target) =
        request(&f.app, "GET", &format!("/docs/{doc_id}/ask-target"), None).await;
    assert_eq!(status, StatusCode::OK, "{target}");
    assert_eq!(target["default"], "author");
    assert_eq!(target["author"]["live"], true);
    assert_eq!(target["author"]["restorable"], false);
    let (status, answer) = request(
        &f.app,
        "POST",
        &format!("/docs/{doc_id}/ask"),
        Some(json!({"text": "What makes this a buy?", "target": "author"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["recipient"]["id"], "author01");
    assert_eq!(answer["thread_key"], target["thread_key"]);
    let conn = Connection::open(f.dir.join("message_queue.db")).unwrap();
    let (recipient, thread_key): (String, String) = conn
        .query_row(
            "SELECT delivered_to_session_id, thread_key FROM owner_message_notes WHERE id = ?1",
            [answer["id"].as_str().unwrap()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(recipient, "author01");
    assert_eq!(thread_key, target["thread_key"].as_str().unwrap());
    OwnerMessageStore::new(f.dir.join("message_queue.db"))
        .create(NewOwnerMessage {
            human: "rajesh".into(),
            sender_session_id: "author01".into(),
            sender_session_name: "author01-writer".into(),
            title: "Answer about the memo".into(),
            body_markdown: "The author answer is here".into(),
            blocking: false,
            blocked: false,
        })
        .unwrap();
    let encoded_key = target["thread_key"]
        .as_str()
        .unwrap()
        .replace(':', "%3A")
        .replace('/', "%2F")
        .replace('#', "%23");
    let (status, thread) = request(
        &f.app,
        "GET",
        &format!("/inbox/thread/{encoded_key}?format=json"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{thread}");
    assert!(thread["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["html"]
            .as_str()
            .unwrap_or("")
            .contains("The author answer is here")));
    assert!(OwnerDocStore::new(f.dir.join("message_queue.db"))
        .reader(doc_id)
        .unwrap()
        .is_none());
    fs::remove_dir_all(f.dir).unwrap();
}

/// `(kind, subject_id, title, body, reader_path)` of every notice.
fn notices(f: &Fixture) -> Vec<(String, String, String, String, String)> {
    let path = f.dir.join("owner_push.db");
    if !path.exists() {
        return Vec::new();
    }
    let conn = Connection::open(path).unwrap();
    let mut statement = conn
        .prepare(
            "SELECT kind, subject_id, title, body, reader_path FROM owner_notices ORDER BY rowid",
        )
        .unwrap();
    statement
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

async fn waiting_on(f: &Fixture, session_id: &str) -> Value {
    let (_, feed) = request(&f.app, "GET", "/session-obligations", None).await;
    feed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["session_id"] == session_id)
        .map(|entry| entry["waiting_on"].clone())
        .unwrap_or(Value::Null)
}

/// A posted review of the doc's latest publish, delivered to `delivered_to`.
fn post_review(f: &Fixture, doc_id: &str, submission: &str, delivered_to: Option<&str>) {
    let store = OwnerDocStore::new(f.dir.join("message_queue.db"));
    store
        .begin_review(
            submission,
            doc_id,
            &"a".repeat(40),
            &git_blob_sha(MEMO),
            OwnerDocVerdict::ChangesRequested,
            Some("Tighten it."),
        )
        .unwrap();
    store
        .finish_review(
            submission,
            &PostedOwnerDocReview {
                github_review_id: Some(7),
                github_review_url: "https://github.com/acme/widgets/pull/12#pullrequestreview-7"
                    .into(),
                posted_at: None,
                line_comment_count: 1,
                file_comment_count: 0,
                draft_ids: Vec::new(),
                wake: delivered_to.map(|id| (id.to_owned(), "[sm review] ...".to_owned())),
            },
        )
        .unwrap();
}

#[tokio::test]
async fn review_request_creates_notice() {
    let f = fixture();
    let plain = publish(&f, "author01", "a", false, None).await;
    assert_eq!(plain["owner_name"], "Rajesh");
    assert!(notices(&f).is_empty(), "a plain publish notifies nobody");
    let reviewed = publish(&f, "author01", "b", true, Some(&f.dir)).await;
    assert_eq!(
        reviewed["publish"]["checkout_root"],
        f.dir.display().to_string()
    );
    let publish_id = reviewed["publish"]["id"].as_i64().unwrap();
    assert_eq!(
        notices(&f),
        vec![(
            "review_requested".to_owned(),
            publish_id.to_string(),
            "author01-writer asks for your review".to_owned(),
            "Decision memo".to_owned(),
            "/docs/widgets/specs/memo.md?version=bbbbbbbbbbbb".to_owned(),
        )]
    );
    assert_eq!(reviewed["review_round"]["repeats"], false);
    // A request the owner was already notified of is not pushed again
    // (sm#2466).
    let repeat = publish(&f, "author01", "c", true, None).await;
    assert_eq!(repeat["review_round"]["repeats"], true);
    assert_eq!(repeat["state"], "review_requested");
    assert_eq!(notices(&f).len(), 1);
    // After the owner's review, the next request notifies again.
    post_review(&f, reviewed["id"].as_str().unwrap(), "sub1", None);
    let next_round = publish(&f, "author01", "a", true, None).await;
    assert_eq!(next_round["review_round"]["repeats"], false);
    assert_eq!(notices(&f).len(), 2);
    // A relative checkout root is dropped.
    let relative = publish(&f, "author01", "a", false, Some(Path::new("repo"))).await;
    assert_eq!(relative["publish"]["checkout_root"], Value::Null);
}

#[tokio::test]
async fn dismiss_review_clears_waiting() {
    let f = fixture();
    let doc = publish(&f, "author01", "a", true, None).await;
    let id = doc["id"].as_str().unwrap();
    let waiting = waiting_on(&f, "author01").await;
    assert_eq!(waiting[0]["kind"], "owner_review");
    let (status, _) = request(&f.app, "POST", &format!("/docs/{id}/dismiss-review"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(waiting_on(&f, "author01").await, json!([]));
    let (_, meta) = request(&f.app, "GET", &format!("/docs/{id}?format=json"), None).await;
    assert_eq!(meta["state"], "new");
    let (status, _) = request(&f.app, "POST", &format!("/docs/{id}/dismiss-review"), None).await;
    assert_eq!(status, StatusCode::CONFLICT, "nothing left to dismiss");
    // The next request on the PR asks again, without a second notification
    // (sm#2466).
    let again = publish(&f, "author01", "b", true, None).await;
    assert_eq!(again["review_round"]["repeats"], true);
    assert_eq!(again["state"], "review_requested");
    assert_eq!(waiting_on(&f, "author01").await[0]["kind"], "owner_review");
    assert_eq!(notices(&f).len(), 1, "only the first request notified");

    // A retired author's request is omitted from waiting on its own.
    let f = fixture();
    let retired = publish(&f, "retired1", "b", true, None).await;
    let (_, meta) = request(
        &f.app,
        "GET",
        &format!("/docs/{}?format=json", retired["id"].as_str().unwrap()),
        None,
    )
    .await;
    assert_eq!(meta["state"], "review_requested");
    assert_eq!(meta["author_session_id"], "retired1");
    assert_eq!(waiting_on(&f, "retired1").await, json!([]));
}

/// sm#2531: the agent withdraws its own request, e.g. after the owner
/// approved in chat.
#[tokio::test]
async fn withdraw_review_clears_waiting() {
    let f = fixture();
    let doc = publish(&f, "author01", "a", true, None).await;
    let id = doc["id"].as_str().unwrap();
    assert_eq!(waiting_on(&f, "author01").await[0]["kind"], "owner_review");
    let (status, body) =
        request(&f.app, "POST", &format!("/docs/{id}/withdraw-review"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["state"], "new");
    assert_eq!(waiting_on(&f, "author01").await, json!([]));
    let (status, _) = request(&f.app, "POST", &format!("/docs/{id}/withdraw-review"), None).await;
    assert_eq!(status, StatusCode::CONFLICT, "nothing left to withdraw");
}

#[tokio::test]
async fn assign_undelivered_review_spawns_agent() {
    let f = fixture();
    let checkout = f.dir.join("checkout");
    fs::create_dir_all(&checkout).unwrap();
    let gone = f.dir.join("deleted-worktree");
    publish(&f, "retired1", "a", false, Some(&checkout)).await;
    let doc = publish(&f, "retired1", "a", true, Some(&gone)).await;
    let id = doc["id"].as_str().unwrap().to_owned();
    post_review(&f, &id, "sub-assign-1", None);
    let assign = format!("/docs/{id}/assign");
    // Any reader load offers Assign while the review waits (sm#2643).
    let (_, head) = request(&f.app, "GET", &format!("/docs/{id}/head"), None).await;
    assert_eq!(head["undelivered_review"]["submission_id"], "sub-assign-1");

    let (status, body) = request(
        &f.app,
        "POST",
        &assign,
        Some(json!({"review_id": "sub-assign-1"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let session_id = body["session_id"].as_str().unwrap().to_owned();
    // Assignment must reach the reader before the agent claims its PR.
    assert_eq!(body["agent"]["session_id"], session_id);
    assert_eq!(body["agent"]["via"], "assignment");
    let (status, head) = request(&f.app, "GET", &format!("/docs/{id}/head"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(head["agent"]["session_id"], session_id);
    assert_eq!(head["agent"]["via"], "assignment");
    assert_eq!(head["undelivered_review"], Value::Null);
    // The new agent: same provider, model and effort as the ended author,
    // in the newest checkout that still exists, no parent.
    let sessions: Value =
        serde_json::from_str(&fs::read_to_string(&f.state_file).unwrap()).unwrap();
    let session = sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == session_id.as_str())
        .unwrap()
        .clone();
    assert_eq!(session["provider"], "codex-fork");
    assert_eq!(session["model"], "gpt-5");
    assert_eq!(session["reasoning_effort"], "xhigh");
    assert_eq!(session["working_dir"], checkout.display().to_string());
    assert_eq!(session["parent_session_id"], Value::Null);
    let log = fs::read_to_string(session["log_file"].as_str().unwrap()).unwrap();
    assert!(
        log.contains(
            "[sm review] Your task is Rajesh's latest review of \"Decision memo\" on PR #12 in acme/widgets. \
             The agent that wrote the doc has ended, so the review is yours.\n\
             [sm review] Rajesh's review of \"Decision memo\" (PR #12 @ aaaaaaa) is here: \
             https://github.com/acme/widgets/pull/12#pullrequestreview-7\n\
             Verdict: changes requested · 1 line comment\n\
             Rajesh wrote:\n\
             > Tighten it.\n\
             Check out the PR branch in your own worktree, run `sm pr` from it to claim the PR, \
             address the review, push, and republish with `sm doc publish specs/memo.md --pr 12 --review`."
        ),
        "{log}"
    );
    // The review is now delivered: the banner goes, a second tap is a 409.
    let (_, meta) = request(&f.app, "GET", &format!("/docs/{id}?format=json"), None).await;
    assert_eq!(meta["review_undelivered"], false);
    assert_eq!(
        meta["reviews"][0]["delivered_to_session_id"],
        session_id.as_str()
    );
    let (status, body) = request(
        &f.app,
        "POST",
        &assign,
        Some(json!({"review_id": "sub-assign-1"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .starts_with("Review is already with "),
        "{body}"
    );
}

/// sm#2869: a shared reviewer's review that posts after the doc's agent
/// ended is offered for Assign, and the assigned agent is told whose it is.
#[tokio::test]
async fn assign_undelivered_shared_review_names_the_reviewer() {
    let f = fixture();
    let checkout = f.dir.join("checkout");
    fs::create_dir_all(&checkout).unwrap();
    let doc = publish(&f, "retired1", "a", false, Some(&checkout)).await;
    let id = doc["id"].as_str().unwrap().to_owned();
    let store = OwnerDocStore::new(f.dir.join("message_queue.db"));
    let share = store
        .upsert_shares(
            &id,
            &"a".repeat(40),
            None,
            &[ShareRecipient {
                name: "Alice Chen".into(),
                email: "alice@example.com".into(),
            }],
            time::OffsetDateTime::now_utc(),
        )
        .unwrap()
        .remove(0);
    store
        .queue_share_review(
            "share-assign-1",
            &id,
            &share.id,
            &"a".repeat(40),
            OwnerDocVerdict::Comment,
            Some("Section 3 is unclear."),
            &[],
            0,
        )
        .unwrap();
    store
        .start_review("share-assign-1", &git_blob_sha(MEMO), None)
        .unwrap();
    store
        .finish_review(
            "share-assign-1",
            &PostedOwnerDocReview {
                github_review_id: Some(8),
                github_review_url: "https://github.com/acme/widgets/pull/12#pullrequestreview-8"
                    .into(),
                posted_at: None,
                line_comment_count: 0,
                file_comment_count: 0,
                draft_ids: Vec::new(),
                wake: None,
            },
        )
        .unwrap();
    let (_, head) = request(&f.app, "GET", &format!("/docs/{id}/head"), None).await;
    assert_eq!(
        head["undelivered_review"]["submission_id"], "share-assign-1",
        "{head}"
    );

    let (status, body) = request(
        &f.app,
        "POST",
        &format!("/docs/{id}/assign"),
        Some(json!({"review_id": "share-assign-1"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let session_id = body["session_id"].as_str().unwrap().to_owned();
    let (_, head) = request(&f.app, "GET", &format!("/docs/{id}/head"), None).await;
    assert_eq!(head["agent"]["session_id"], session_id);
    assert_eq!(head["undelivered_review"], Value::Null);
    let sessions: Value =
        serde_json::from_str(&fs::read_to_string(&f.state_file).unwrap()).unwrap();
    let log_file = sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["id"] == session_id.as_str())
        .unwrap()["log_file"]
        .as_str()
        .unwrap()
        .to_owned();
    let log = fs::read_to_string(log_file).unwrap();
    assert!(
        log.contains(
            "[sm review] Your task is Alice Chen's (shared reviewer, not Rajesh) latest review of \
             \"Decision memo\" on PR #12 in acme/widgets."
        ),
        "{log}"
    );
    assert!(
        log.contains(
            "[sm review] Alice Chen (shared reviewer, not Rajesh) reviewed \"Decision memo\""
        ),
        "{log}"
    );
    assert!(!log.contains("Rajesh's review"), "{log}");
}

/// sm#1606: a review nobody was woken for stops waiting once a revision is
/// published after it, since some agent took it up. The flag clears and
/// Assign refuses, even if that agent has since ended too.
#[tokio::test]
async fn republish_after_undelivered_review_clears_it() {
    let f = fixture();
    let doc = publish(&f, "retired1", "a", true, Some(&f.dir)).await;
    let id = doc["id"].as_str().unwrap().to_owned();
    post_review(&f, &id, "sub-answer-1", None);
    let (_, meta) = request(&f.app, "GET", &format!("/docs/{id}?format=json"), None).await;
    assert_eq!(meta["review_undelivered"], true, "{meta}");

    publish(&f, "retired1", "b", true, Some(&f.dir)).await;
    let (_, meta) = request(&f.app, "GET", &format!("/docs/{id}?format=json"), None).await;
    assert_eq!(meta["review_undelivered"], false, "{meta}");
    let (status, body) = request(
        &f.app,
        "POST",
        &format!("/docs/{id}/assign"),
        Some(json!({"review_id": "sub-answer-1"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body["detail"],
        "A newer revision was published after this review; reload"
    );

    // A publish while the review was still on its way to GitHub is not an
    // answer: the agent could not have seen it.
    let store = OwnerDocStore::new(f.dir.join("message_queue.db"));
    store
        .begin_review(
            "sub-answer-2",
            &id,
            &"b".repeat(40),
            &git_blob_sha(MEMO),
            OwnerDocVerdict::Comment,
            None,
        )
        .unwrap();
    publish(&f, "retired1", "c", true, Some(&f.dir)).await;
    store
        .finish_review(
            "sub-answer-2",
            &PostedOwnerDocReview {
                github_review_id: Some(8),
                github_review_url: "https://github.com/acme/widgets/pull/12#pullrequestreview-8"
                    .into(),
                posted_at: None,
                line_comment_count: 0,
                file_comment_count: 0,
                draft_ids: Vec::new(),
                wake: None,
            },
        )
        .unwrap();
    let (_, meta) = request(&f.app, "GET", &format!("/docs/{id}?format=json"), None).await;
    assert_eq!(meta["review_undelivered"], true, "{meta}");

    // GitHub's own post time wins over when sm learned of it: a review that
    // reached GitHub before a publish, but was only reconciled after (a
    // crash mid-submit), counts as answered by that publish.
    store
        .begin_review(
            "sub-answer-3",
            &id,
            &"c".repeat(40),
            &git_blob_sha(MEMO),
            OwnerDocVerdict::Comment,
            None,
        )
        .unwrap();
    let on_github = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    publish(&f, "retired1", "a", true, Some(&f.dir)).await;
    store
        .finish_review(
            "sub-answer-3",
            &PostedOwnerDocReview {
                github_review_id: Some(9),
                github_review_url: "https://github.com/acme/widgets/pull/12#pullrequestreview-9"
                    .into(),
                posted_at: Some(on_github),
                line_comment_count: 0,
                file_comment_count: 0,
                draft_ids: Vec::new(),
                wake: None,
            },
        )
        .unwrap();
    let (_, meta) = request(&f.app, "GET", &format!("/docs/{id}?format=json"), None).await;
    assert_eq!(meta["review_undelivered"], false, "{meta}");
}

#[tokio::test]
async fn assign_refuses_delivered_or_unknown_checkout() {
    let f = fixture();
    // No checkout recorded.
    let doc = publish(&f, "retired1", "a", true, None).await;
    let id = doc["id"].as_str().unwrap().to_owned();
    let assign = format!("/docs/{id}/assign");
    post_review(&f, &id, "sub-old-0001", None);
    post_review(&f, &id, "sub-new-0001", None);
    let (status, body) = request(
        &f.app,
        "POST",
        &assign,
        Some(json!({"review_id": "sub-new-0001"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body["detail"],
        "No local checkout is known for widgets; start the agent yourself."
    );
    // Not the latest review; not this doc's review.
    let (_, body) = request(
        &f.app,
        "POST",
        &assign,
        Some(json!({"review_id": "sub-old-0001"})),
    )
    .await;
    assert_eq!(body["detail"], "A newer review exists; reload");
    let (_, body) = request(
        &f.app,
        "POST",
        &assign,
        Some(json!({"review_id": "sub-nope-001"})),
    )
    .await;
    assert_eq!(body["detail"], "Review not found");

    // Another agent took the doc over and republished: it has an agent again.
    publish(&f, "author01", "b", false, Some(&f.dir)).await;
    let (_, body) = request(
        &f.app,
        "POST",
        &assign,
        Some(json!({"review_id": "sub-new-0001"})),
    )
    .await;
    assert_eq!(
        body["detail"],
        "The doc has an agent again: author01-writer"
    );

    // A delivered review.
    let other = fixture();
    let doc = publish(&other, "author01", "a", true, Some(&other.dir)).await;
    let id = doc["id"].as_str().unwrap().to_owned();
    post_review(&other, &id, "sub-deliv-01", Some("author01"));
    let (status, body) = request(
        &other.app,
        "POST",
        &format!("/docs/{id}/assign"),
        Some(json!({"review_id": "sub-deliv-01"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["detail"], "Review is already with author01-writer");
}

#[tokio::test]
async fn doc_cat_formats_do_not_record_owner_views() {
    let f = fixture();
    publish(&f, "author01", "a", false, None).await;
    publish(&f, "author01", "b", false, None).await;
    for (format, content_type) in [
        ("markdown", "text/markdown; charset=utf-8"),
        ("raw", "text/plain; charset=utf-8"),
    ] {
        for version in ["", "&version=aaaaaaaaaaaa"] {
            let mut req = Request::builder()
                .uri(format!(
                    "/docs/widgets/specs/memo.md?format={format}{version}"
                ))
                .body(Body::empty())
                .unwrap();
            req.extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 49152))));
            let res = f.app.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(res.headers()["content-type"], content_type);
            assert_eq!(
                to_bytes(res.into_body(), usize::MAX)
                    .await
                    .unwrap()
                    .as_ref(),
                MEMO
            );
        }
    }
    let conn = Connection::open(f.dir.join("message_queue.db")).unwrap();
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM owner_doc_views", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    let (status, _) = request(
        &f.app,
        "GET",
        "/docs/widgets/specs/memo.md?format=markdown&version=dddddddddddd",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    fs::remove_dir_all(f.dir).unwrap();
}

#[tokio::test]
async fn doc_cat_metadata_selects_unpublished_pr_head() {
    let f = fixture();
    publish(&f, "author01", "b", false, None).await;
    let (status, meta) = request(
        &f.app,
        "GET",
        "/docs/widgets/specs/memo.md?format=json&version=aaaaaaaaaaaa",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(meta["selected_commit_sha"], "a".repeat(40));
    assert_eq!(meta["latest_commit_sha"], "b".repeat(40));
    fs::remove_dir_all(f.dir).unwrap();
}

#[tokio::test]
async fn ordinary_review_delivery_is_not_a_document_assignment() {
    let f = fixture();
    let doc = publish(&f, "retired1", "a", false, None).await;
    let id = doc["id"].as_str().unwrap();
    post_review(&f, id, "sub-delivery-only", Some("author01"));
    let (_, head) = request(&f.app, "GET", &format!("/docs/{id}/head"), None).await;
    assert!(head["agent"].is_null(), "{head}");
    let store = OwnerDocStore::new(f.dir.join("message_queue.db"));
    post_review(&f, id, "sub-explicit-assign", None);
    assert!(store
        .assign_review("sub-explicit-assign", "author01")
        .unwrap());
    let (_, head) = request(&f.app, "GET", &format!("/docs/{id}/head"), None).await;
    assert_eq!(head["agent"]["session_id"], "author01");
    // A later normal delivery keeps the explicit assignment available.
    post_review(&f, id, "sub-later-delivery", Some("author01"));
    assert_eq!(
        store.assigned_doc_session(id).unwrap().as_deref(),
        Some("author01")
    );
    let mut sessions: Value =
        serde_json::from_str(&fs::read_to_string(&f.state_file).unwrap()).unwrap();
    sessions["sessions"][0]["status"] = json!("stopped");
    fs::write(&f.state_file, sessions.to_string()).unwrap();
    let (_, head) = request(&f.app, "GET", &format!("/docs/{id}/head"), None).await;
    assert!(head["agent"].is_null(), "{head}");
}

#[tokio::test]
async fn browser_doc_page_injects_navigation_without_changing_metadata() {
    let f = fixture();
    publish(&f, "author01", "a", false, None).await;
    let mut req = Request::builder()
        .uri("/docs/widgets/specs/memo.md?from=%2Finbox")
        .header("host", "localhost")
        .body(Body::empty())
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 49152))));
    let response = f.app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(
        to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("/assets/reader-bar.js"));
    assert!(html.contains("sm-doc-client"));
    let (status, meta) = request(
        &f.app,
        "GET",
        "/docs/widgets/specs/memo.md?format=json",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(meta["selected_commit_sha"], "a".repeat(40));
    fs::remove_dir_all(f.dir).unwrap();
}

async fn wait_review_settled(app: &axum::Router, doc_id: &str, submission_id: &str) -> Value {
    for _ in 0..200 {
        let (status, head) = request(app, "GET", &format!("/docs/{doc_id}/head"), None).await;
        assert_eq!(status, StatusCode::OK, "{head}");
        let sub = &head["review_submission"];
        if sub["submission_id"] == submission_id
            && matches!(sub["status"].as_str(), Some("posted" | "failed"))
        {
            return sub.clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("{submission_id} did not settle");
}

#[tokio::test]
async fn doc_review_submit_clears_blocked_and_prior_messages() {
    let f = fixture();
    let doc = publish(&f, "author01", "a", false, None).await;
    let doc_id = doc["id"].as_str().unwrap().to_owned();
    let sha = "a".repeat(40);
    let messages = OwnerMessageStore::new(f.dir.join("message_queue.db"));
    // Agent sends an ordinary message summarizing the doc, then marks itself blocked.
    messages
        .create(NewOwnerMessage {
            human: "rajesh".into(),
            sender_session_id: "author01".into(),
            sender_session_name: "author01-writer".into(),
            title: "Readout ready".into(),
            body_markdown: "Readout ready for your sign-off.".into(),
            blocking: false,
            blocked: false,
        })
        .unwrap();
    let blocked = match messages
        .create(NewOwnerMessage {
            human: "rajesh".into(),
            sender_session_id: "author01".into(),
            sender_session_name: "author01-writer".into(),
            title: "Blocked: awaits sign-off".into(),
            body_markdown: "Readout awaits Rajesh sign-off.".into(),
            blocking: true,
            blocked: true,
        })
        .unwrap()
    {
        sm_server::owner_messages::CreateOwnerMessage::Created(message) => message,
        other => panic!("unexpected create outcome: {other:?}"),
    };

    let watch_author = |app: axum::Router| async move {
        let (status, state) = request(&app, "GET", "/watch/state", None).await;
        assert_eq!(status, StatusCode::OK, "{state}");
        state["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == "author01")
            .unwrap()
            .clone()
    };

    let before = watch_author(f.app.clone()).await;
    assert_eq!(before["facts"]["you"]["kind"], "blocked", "{before}");
    assert_eq!(before["attention"]["section"], "blocked", "{before}");

    // A failed review submission must NOT clear the agent's blocked state.
    *f.source.fail_submit.lock().unwrap() = true;
    let (status, _) = request(
        &f.app,
        "POST",
        &format!("/docs/{doc_id}/review"),
        Some(json!({
            "submission_id": "sub-fail-2756",
            "sha": sha,
            "verdict": "comment",
            "body": "Needs edits."
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let settled = wait_review_settled(&f.app, &doc_id, "sub-fail-2756").await;
    assert_eq!(settled["status"], "failed", "{settled}");
    let after_fail = watch_author(f.app.clone()).await;
    assert_eq!(
        after_fail["facts"]["you"]["kind"], "blocked",
        "{after_fail}"
    );

    // Once the review posts and wakes author01, both blocked and prior ordinary messages clear.
    *f.source.fail_submit.lock().unwrap() = false;
    let (status, _) = request(
        &f.app,
        "POST",
        &format!("/docs/{doc_id}/review"),
        Some(json!({
            "submission_id": "sub-pass-2756",
            "sha": sha,
            "verdict": "comment",
            "body": "Looks good, proceed."
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let settled = wait_review_settled(&f.app, &doc_id, "sub-pass-2756").await;
    assert_eq!(settled["status"], "posted", "{settled}");

    let after = watch_author(f.app.clone()).await;
    assert!(after["facts"]["you"].is_null(), "{after}");
    assert_eq!(after["waiting_on"], json!([]), "{after}");
    assert_ne!(after["attention"]["section"], "blocked", "{after}");
    assert_ne!(after["attention"]["section"], "you", "{after}");

    let stored = messages.get(&blocked.id).unwrap().unwrap();
    assert!(stored.handled_at.is_some());
    assert_eq!(stored.handled_via.as_deref(), Some("doc_review"));

    let (status, inbox) = request(&f.app, "GET", "/inbox?format=json&layout=2", None).await;
    assert_eq!(status, StatusCode::OK, "{inbox}");
    assert!(
        inbox["waiting"].as_array().unwrap().is_empty(),
        "waiting list should clear after doc review: {inbox}"
    );

    let (status, thread) = request(
        &f.app,
        "GET",
        "/inbox/thread/agent%3Aauthor01?format=json",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{thread}");
    assert_ne!(
        thread["waiting_item_id"],
        json!(blocked.id),
        "blocked message must not remain the waiting item: {thread}"
    );
    assert!(
        thread["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["text"] == "You reviewed the doc"),
        "{thread}"
    );
    // Once the unread ordinary message has been viewed, the thread has no waiting item left.
    let (status, thread_after_read) = request(
        &f.app,
        "GET",
        "/inbox/thread/agent%3Aauthor01?format=json",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{thread_after_read}");
    assert!(
        thread_after_read["waiting_item_id"].is_null(),
        "{thread_after_read}"
    );

    // A new blocked message after the review still surfaces as blocked.
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    messages
        .create(NewOwnerMessage {
            human: "rajesh".into(),
            sender_session_id: "author01".into(),
            sender_session_name: "author01-writer".into(),
            title: "Blocked: follow-up".into(),
            body_markdown: "Need your call on stage 3.".into(),
            blocking: true,
            blocked: true,
        })
        .unwrap();
    let later = watch_author(f.app.clone()).await;
    assert_eq!(later["facts"]["you"]["kind"], "blocked", "{later}");
    fs::remove_dir_all(f.dir).unwrap();
}

/// sm#2876: the owner's review history carries a shared reviewer's posted
/// review with `reviewer_name`; the owner's own entry is unchanged and still
/// alone feeds `review` and `threads`.
#[tokio::test]
async fn review_replies_history_includes_shared_reviews_with_the_reviewer_name() {
    let f = fixture();
    let doc = publish(&f, "author01", "a", false, None).await;
    let id = doc["id"].as_str().unwrap().to_owned();
    post_review(&f, &id, "owner-review-1", None);
    let store = OwnerDocStore::new(f.dir.join("message_queue.db"));
    let share = store
        .upsert_shares(
            &id,
            &"a".repeat(40),
            None,
            &[ShareRecipient {
                name: "Alice Chen".into(),
                email: "alice@example.com".into(),
            }],
            time::OffsetDateTime::now_utc(),
        )
        .unwrap()
        .remove(0);
    store
        .queue_share_review(
            "share-review-1",
            &id,
            &share.id,
            &"a".repeat(40),
            OwnerDocVerdict::Comment,
            Some("Section 3 is unclear."),
            &[],
            0,
        )
        .unwrap();
    store
        .start_review("share-review-1", &git_blob_sha(MEMO), None)
        .unwrap();
    store
        .finish_review(
            "share-review-1",
            &PostedOwnerDocReview {
                github_review_id: Some(8),
                github_review_url: "https://github.com/acme/widgets/pull/12#pullrequestreview-8"
                    .into(),
                posted_at: None,
                line_comment_count: 0,
                file_comment_count: 0,
                draft_ids: Vec::new(),
                wake: None,
            },
        )
        .unwrap();
    let comment = |id: i64, review: i64, body: &str| DocReviewComment {
        id,
        review_id: Some(review),
        in_reply_to: None,
        body: body.into(),
        url: format!("https://github.com/acme/widgets/pull/12#discussion_r{id}"),
    };
    *f.source.comments.lock().unwrap() = vec![
        comment(401, 7, "Owner note."),
        comment(402, 8, "Alice's note."),
    ];

    let (status, body) = request(&f.app, "GET", &format!("/docs/{id}/review-replies"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = body["history"].as_array().unwrap();
    assert_eq!(history.len(), 2, "{body}");
    // The owner's entry has no reviewer fields, exactly as before.
    assert_eq!(history[0]["verdict"], "changes_requested");
    assert_eq!(history[0]["comments"][0]["comment"], "Owner note.");
    assert!(history[0].get("reviewer_name").is_none(), "{body}");
    assert!(history[0].get("share_id").is_none(), "{body}");
    assert_eq!(history[1]["verdict"], "comment");
    assert_eq!(history[1]["body"], "Section 3 is unclear.");
    assert_eq!(history[1]["reviewer_name"], "Alice Chen");
    assert_eq!(history[1]["share_id"], share.id.as_str());
    assert_eq!(history[1]["comments"][0]["comment"], "Alice's note.");
    // `review` still names the owner's review, not the later shared one.
    assert_eq!(
        body["review"]["url"],
        "https://github.com/acme/widgets/pull/12#pullrequestreview-7"
    );
}

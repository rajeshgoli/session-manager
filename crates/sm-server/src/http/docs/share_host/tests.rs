//! The share host over HTTP (sm#2865, appendices E and F; ticket-2 row of
//! appendix J): the route allowlist, the per-request email check, the pinned
//! revision, the dependency list, the owner's preview, headers, and the
//! reviewer's drafts.

use super::*;
use crate::doc_shares::tests::FakeAccess;
use crate::http::tests::{
    cloudflare_access_config, google_auth_config, seed_cloudflare_access_jwks,
    test_browser_access_assertion,
};
use crate::owner_docs::{OwnerDocStore, PublishOwnerDoc, ShareRecipient};
use axum::body::to_bytes;
use axum::http::header::{ETAG, REFERRER_POLICY, X_FRAME_OPTIONS};
use tower::ServiceExt;

const HOST: &str = "share.example.com";
const DOC: &str = "docs/working/a.html";
const ALICE: &str = "alice@example.com";
const FAR: usize = 4_102_444_800;

fn commit(c: char) -> String {
    c.to_string().repeat(40)
}

/// Repo files by `(path, commit)`.
struct Files(BTreeMap<(String, String), Vec<u8>>);

impl OwnerDocSource for Files {
    fn fetch_doc(&self, _: &str, path: &str, sha: &str) -> Result<Vec<u8>, DocFetchError> {
        self.0
            .get(&(path.to_owned(), sha.to_owned()))
            .cloned()
            .ok_or_else(|| DocFetchError::NotFound(format!("{path}@{sha}")))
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
}

fn files() -> Files {
    let a = commit('a');
    let b = commit('b');
    let mut map = BTreeMap::new();
    let mut put = |path: &str, sha: &str, body: &str| {
        map.insert((path.to_owned(), sha.to_owned()), body.as_bytes().to_vec());
    };
    put(
        DOC,
        &a,
        r#"<html><head><link rel="stylesheet" href="a_files/site.css"></head><body>
        <h1>Board letter first revision</h1><p>Para one.</p>
        <img src="a_files/chart.png"><a href="../specs/b.pdf">B</a>
        <a href="other_memo.html">other</a></body></html>"#,
    );
    put(
        DOC,
        &b,
        "<html><body><h1>Board letter second revision</h1></body></html>",
    );
    for sha in [&a, &b] {
        put(
            "docs/working/a_files/site.css",
            sha,
            "body{background:url(bg.png)}",
        );
        put("docs/working/a_files/chart.png", sha, "chart");
        put("docs/working/a_files/bg.png", sha, "bg");
        put("docs/specs/b.pdf", sha, "pdf");
        put("docs/working/other_memo.html", sha, "<p>private</p>");
        put("docs/working/data.csv", sha, "a,b");
    }
    Files(map)
}

struct App {
    router: Router,
    store: OwnerDocStore,
    owner: String,
    doc_id: String,
    share_id: String,
    dir: std::path::PathBuf,
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn publish(store: &OwnerDocStore, path: &str, sha: &str) -> OwnerDoc {
    store
        .publish(
            PublishOwnerDoc {
                repo: "acme/widgets".into(),
                path: path.into(),
                pr_number: Some(7),
                session_id: "agent001".into(),
                session_name: None,
                title: "Board letter".into(),
                note: None,
                commit_sha: sha.into(),
                blob_sha: "1".repeat(40),
                review_requested: false,
                checkout_root: None,
            },
            |_| true,
        )
        .unwrap()
        .doc
}

fn share(store: &OwnerDocStore, doc_id: &str, sha: &str, email: &str, ago_days: i64) -> String {
    store
        .upsert_shares(
            doc_id,
            sha,
            Some("Please read section 3"),
            &[ShareRecipient {
                name: "Alice Chen".into(),
                email: email.into(),
            }],
            OffsetDateTime::now_utc() - time::Duration::days(ago_days),
        )
        .unwrap()
        .remove(0)
        .id
}

fn app_with(enabled: bool) -> App {
    let mut config = google_auth_config();
    config.cloudflare_access = cloudflare_access_config().cloudflare_access;
    config.cloudflare_access.share.enabled = enabled;
    config.cloudflare_access.share.hostname = Some(HOST.into());
    config.cloudflare_access.share.jwt_audience = Some("sm-share-aud".into());
    config.rust_core.fixture_writes_enabled = true;
    let dir = std::env::temp_dir().join(format!(
        "sm-share-host-{}-{}",
        std::process::id(),
        rand_core::RngCore::next_u64(&mut rand_core::OsRng)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("message_queue.db");
    config.sm_send.db_path = db.to_string_lossy().into_owned();
    let owner = crate::doc_shares::owner_email(&config).unwrap();
    let store = OwnerDocStore::new(db);
    let doc = publish(&store, DOC, &commit('a'));
    publish(&store, DOC, &commit('b'));
    let share_id = share(&store, &doc.id, &commit('a'), ALICE, 0);
    let state = AppState::new(config)
        .with_share_api(FakeAccess::with_emails(&[&owner]))
        .with_owner_doc_source(Arc::new(files()));
    seed_cloudflare_access_jwks(&state);
    App {
        router: router(state),
        store,
        owner,
        doc_id: doc.id,
        share_id,
        dir,
    }
}

fn app() -> App {
    app_with(true)
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
    fn header(&self, name: impl axum::http::header::AsHeaderName) -> &str {
        self.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
    }
}

async fn call(
    app: &App,
    method: Method,
    uri: &str,
    host: &str,
    assertion: Option<String>,
    body: Option<Value>,
) -> Reply {
    let mut request = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header("host", host)
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
        .unwrap();
    if let Some(assertion) = assertion {
        request
            .headers_mut()
            .insert("cf-access-jwt-assertion", assertion.parse().unwrap());
    }
    // Cloudflare's tunnel connects from loopback: that must not bypass anything.
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 4200))));
    let response = app.router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), 1 << 22)
        .await
        .unwrap()
        .to_vec();
    Reply {
        status,
        headers,
        body,
    }
}

fn as_share(email: &str) -> Option<String> {
    Some(test_browser_access_assertion("sm-share-aud", email, FAR))
}

async fn get_as(app: &App, uri: &str, email: &str) -> Reply {
    call(app, Method::GET, uri, HOST, as_share(email), None).await
}

fn page(share_id: &str) -> String {
    format!("/s/{share_id}/{DOC}")
}

fn assert_share_headers(reply: &Reply) {
    assert_eq!(reply.header(REFERRER_POLICY), "no-referrer");
    assert_eq!(reply.header(X_FRAME_OPTIONS), "DENY");
}

#[tokio::test]
async fn every_path_off_the_allowlist_is_an_empty_404() {
    let app = app();
    let id = app.share_id.clone();
    let doc_view = format!("/docs/{}/view", app.doc_id);
    let paths = [
        "/".to_owned(),
        "/docs".to_owned(),
        "/docs/widgets/docs/working/a.html".to_owned(),
        doc_view,
        "/client/sessions".to_owned(),
        "/read/docs/widgets/docs/working/a.html".to_owned(),
        "/health".to_owned(),
        "/assets/reader-bar.js".to_owned(),
        "/s/".to_owned(),
        format!("/s/{id}"),
        format!("/s/{id}/"),
        format!("/s/{id}/~api/other"),
        format!("/s/{id}/~api/drafts/"),
        "/~share-assets/".to_owned(),
        "/~share-assets/doc_client.js".to_owned(),
        "/~share-assets/../health".to_owned(),
    ];
    for path in &paths {
        for assertion in [as_share(ALICE), None] {
            let reply = call(&app, Method::GET, path, HOST, assertion, None).await;
            assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}");
            assert!(reply.body.is_empty(), "{path}: {}", reply.text());
            assert_share_headers(&reply);
        }
    }
    // Allowlisted paths with the wrong method are off the list too.
    for (method, path) in [
        (Method::POST, page(&id)),
        (Method::DELETE, format!("/s/{id}/~api/drafts")),
        (Method::GET, format!("/s/{id}/~api/review")),
        (Method::POST, "/~share-assets/reviewer.js".to_owned()),
    ] {
        let reply = call(&app, method.clone(), &path, HOST, as_share(ALICE), None).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{method} {path}");
        assert!(reply.body.is_empty());
    }
}

#[tokio::test]
async fn sharing_off_answers_404_to_everything() {
    let app = app_with(false);
    for path in [page(&app.share_id), "/~share-assets/reviewer.js".to_owned()] {
        let reply = get_as(&app, &path, ALICE).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}");
        assert!(reply.body.is_empty());
    }
}

#[tokio::test]
async fn share_routes_are_404_on_other_hosts() {
    let app = app();
    let browser = Some(test_browser_access_assertion(
        "sm-browser-aud",
        &app.owner,
        FAR,
    ));
    for path in [
        page(&app.share_id),
        format!("/s/{}/~api/head", app.share_id),
        "/~share-assets/reviewer.js".to_owned(),
    ] {
        let reply = call(
            &app,
            Method::GET,
            &path,
            "sm.example.com",
            browser.clone(),
            None,
        )
        .await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}");
        let reply = call(&app, Method::GET, &path, "localhost", None, None).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn a_share_assertion_opens_nothing_on_the_browser_or_app_host() {
    let app = app();
    for host in ["sm.example.com", "sm-app.example.com"] {
        for path in ["/docs", "/health"] {
            let reply = call(&app, Method::GET, path, host, as_share(&app.owner), None).await;
            assert_eq!(reply.status, StatusCode::FORBIDDEN, "{host}{path}");
        }
    }
    // And a browser assertion does not open the share host.
    let browser = Some(test_browser_access_assertion("sm-browser-aud", ALICE, FAR));
    let reply = call(&app, Method::GET, &page(&app.share_id), HOST, browser, None).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    let reply = call(&app, Method::GET, &page(&app.share_id), HOST, None, None).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn every_failed_check_gives_the_same_403() {
    let app = app();
    let a = commit('a');
    let revoked = share(&app.store, &app.doc_id, &a, "bob@example.com", 0);
    let doc_id = app.doc_id.clone();
    app.store
        .revoke_share(&doc_id, &revoked, OffsetDateTime::now_utc())
        .unwrap();
    let expired = share(&app.store, &app.doc_id, &a, "carol@example.com", 31);
    let retracted_doc = publish(&app.store, "docs/working/r.html", &a);
    let retracted = share(&app.store, &retracted_doc.id, &a, "dana@example.com", 0);
    app.store.retract(&retracted_doc.id).unwrap();
    let unknown = crate::owner_docs::generate_share_id();

    let reference = get_as(&app, &page(&app.share_id), "mallory@example.com").await;
    assert_eq!(reference.status, StatusCode::FORBIDDEN);
    assert!(reference.text().contains(NOT_SHARED_PAGE));
    assert!(!reference.text().contains("Board letter"));
    assert_share_headers(&reference);
    let cases = [
        (page(&revoked), "bob@example.com"),
        (page(&expired), "carol@example.com"),
        (
            format!("/s/{retracted}/docs/working/r.html"),
            "dana@example.com",
        ),
        (page(&unknown), ALICE),
        (page("shr_not-an-id"), ALICE),
        // A file request fails the check before the file list is read.
        (
            format!("/s/{}/docs/working/a_files/chart.png", app.share_id),
            "mallory@example.com",
        ),
    ];
    for (path, email) in &cases {
        let reply = get_as(&app, path, email).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{path}");
        assert_eq!(reply.body, reference.body, "{path}");
    }
    for id in [&app.share_id, &revoked, &expired, &retracted, &unknown] {
        let email = if *id == app.share_id {
            "mallory@example.com"
        } else {
            ALICE
        };
        let reply = get_as(&app, &format!("/s/{id}/~api/head"), email).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{id}");
        assert_eq!(reply.json(), json!({"detail": "not shared"}));
    }
}

#[tokio::test]
async fn the_page_shows_the_pinned_revision_without_owner_tokens() {
    let app = app();
    let reply = get_as(
        &app,
        &format!("{}?version={}", page(&app.share_id), &commit('b')[..12]),
        ALICE,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let html = reply.text();
    assert!(html.contains("Board letter first revision"));
    assert!(!html.contains("second revision"));
    assert!(html.contains("/~share-assets/reviewer.js"));
    assert!(html.contains(r#""mode":"share""#));
    assert!(html.contains(&format!(r#""apiBase":"/s/{}/~api""#, app.share_id)));
    assert!(!html.contains("smdt_"), "no doc token");
    assert!(!html.contains("doc_client.js"));
    assert!(reply.headers.get(SET_COOKIE).is_none(), "no file cookie");
    assert_eq!(reply.header(CACHE_CONTROL), "private, no-store");
    assert_share_headers(&reply);

    let head = get_as(&app, &format!("/s/{}/~api/head", app.share_id), ALICE).await;
    assert_eq!(head.status, StatusCode::OK);
    assert_eq!(head.header(CACHE_CONTROL), "private, no-store");
    let head = head.json();
    assert_eq!(head["commit_sha"], commit('a'));
    assert_eq!(head["title"], "Board letter");
    assert_eq!(head["reviewer_name"], "Alice Chen");
    assert_eq!(head["note"], "Please read section 3");
    assert_eq!(head["preview"], false);
    assert_eq!(head["drafts"], json!([]));
    assert_eq!(head["sent"], json!([]));
    assert!(head["owner_name"].as_str().is_some_and(|n| !n.is_empty()));

    // Sharing again moves the page to the new revision, on the same link.
    share(&app.store, &app.doc_id, &commit('b'), ALICE, 0);
    let reply = get_as(&app, &page(&app.share_id), ALICE).await;
    assert!(reply.text().contains("Board letter second revision"));
}

#[tokio::test]
async fn files_are_limited_to_what_the_doc_references() {
    let app = app();
    let id = app.share_id.clone();
    for (path, content_type, body) in [
        ("docs/working/a_files/chart.png", "image/png", "chart"),
        ("docs/specs/b.pdf", "application/pdf", "pdf"),
        (
            "docs/working/a_files/site.css",
            "text/css; charset=utf-8",
            "body{background:url(bg.png)}",
        ),
        // Referenced by the stylesheet, resolved against it.
        ("docs/working/a_files/bg.png", "image/png", "bg"),
    ] {
        let reply = get_as(&app, &format!("/s/{id}/{path}"), ALICE).await;
        assert_eq!(reply.status, StatusCode::OK, "{path}");
        assert_eq!(reply.text(), body);
        assert_eq!(reply.header(CONTENT_TYPE), content_type);
        assert_eq!(reply.header(CACHE_CONTROL), "private, no-cache");
        assert_eq!(reply.header(X_CONTENT_TYPE_OPTIONS), "nosniff");
        assert_share_headers(&reply);
        let etag = reply.header(ETAG).to_owned();
        assert!(!etag.is_empty());
        let mut request = axum::http::Request::builder()
            .uri(format!("/s/{id}/{path}"))
            .header("host", HOST)
            .header("if-none-match", etag)
            .header("cf-access-jwt-assertion", as_share(ALICE).unwrap())
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 4200))));
        let response = app.router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED, "{path}");
    }
    // Siblings the doc does not reference, and other docs, are not served.
    for path in [
        "docs/working/other_memo.html",
        "docs/working/data.csv",
        "docs/working/a_files/missing.png",
    ] {
        let reply = get_as(&app, &format!("/s/{id}/{path}"), ALICE).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}");
        assert!(reply.body.is_empty());
    }
    // The second revision references none of them.
    share(&app.store, &app.doc_id, &commit('b'), ALICE, 0);
    let reply = get_as(
        &app,
        &format!("/s/{id}/docs/working/a_files/chart.png"),
        ALICE,
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_owner_previews_read_only() {
    let app = app();
    let id = app.share_id.clone();
    let draft = json!({"sha": commit('a'), "line": 2, "quote": "Para one.", "body": "Unsent"});
    let made = call(
        &app,
        Method::POST,
        &format!("/s/{id}/~api/drafts"),
        HOST,
        as_share(ALICE),
        Some(draft.clone()),
    )
    .await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.text());
    let before = app.store.share(&id).unwrap().unwrap().expires_at;

    let reply = get_as(&app, &page(&id), &app.owner).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.text().contains(r#""preview":true"#));
    assert!(reply.text().contains(r#""canComment":false"#));
    assert!(
        !reply.text().contains("Unsent"),
        "the reviewer's drafts stay private"
    );
    let head = get_as(&app, &format!("/s/{id}/~api/head"), &app.owner)
        .await
        .json();
    assert_eq!(head["preview"], true);
    assert_eq!(head["drafts"], json!([]));
    let file = get_as(&app, &format!("/s/{id}/docs/specs/b.pdf"), &app.owner).await;
    assert_eq!(file.status, StatusCode::OK);

    let draft_id = made.json()["id"].as_str().unwrap().to_owned();
    for (method, path, body) in [
        (Method::GET, format!("/s/{id}/~api/drafts"), None),
        (Method::POST, format!("/s/{id}/~api/drafts"), Some(draft)),
        (
            Method::PUT,
            format!("/s/{id}/~api/drafts/{draft_id}"),
            Some(json!({"body": "x"})),
        ),
        (
            Method::DELETE,
            format!("/s/{id}/~api/drafts/{draft_id}"),
            None,
        ),
        (
            Method::POST,
            format!("/s/{id}/~api/review"),
            Some(json!({"verdict": "approve"})),
        ),
    ] {
        let reply = call(
            &app,
            method.clone(),
            &path,
            HOST,
            as_share(&app.owner),
            body,
        )
        .await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{method} {path}");
    }
    assert_eq!(app.store.share(&id).unwrap().unwrap().expires_at, before);
    assert_eq!(app.store.share_drafts(&id).unwrap().len(), 1);
}

#[tokio::test]
async fn the_reviewer_keeps_drafts_apart_from_the_owner() {
    let app = app();
    let id = app.share_id.clone();
    let drafts = format!("/s/{id}/~api/drafts");
    let post = |body: Value| {
        call(
            &app,
            Method::POST,
            &drafts,
            HOST,
            as_share(ALICE),
            Some(body),
        )
    };
    let made =
        post(json!({"sha": commit('a'), "line": 2, "quote": "Para one.", "body": " First "})).await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.text());
    assert_eq!(made.header(CACHE_CONTROL), "private, no-store");
    let draft = made.json();
    assert_eq!(draft["body"], "First");
    assert_eq!(draft["commit_sha"], commit('a'));
    let draft_id = draft["id"].as_str().unwrap().to_owned();

    // Refusals: another revision, too long, bad line.
    let stale = post(json!({"sha": commit('b'), "body": "x"})).await;
    assert_eq!(stale.status, StatusCode::CONFLICT);
    let long =
        post(json!({"sha": commit('a'), "body": "x".repeat(MAX_SHARE_DRAFT_BODY + 1)})).await;
    assert_eq!(long.status, StatusCode::BAD_REQUEST);
    let line = post(json!({"sha": commit('a'), "line": 0, "body": "x"})).await;
    assert_eq!(line.status, StatusCode::BAD_REQUEST);

    let listed = get_as(&app, &drafts, ALICE).await.json();
    assert_eq!(listed["drafts"].as_array().unwrap().len(), 1);
    // The owner's drafts never include it.
    assert!(app.store.drafts(&app.doc_id).unwrap().is_empty());

    let item = format!("{drafts}/{draft_id}");
    let edited = call(
        &app,
        Method::PUT,
        &item,
        HOST,
        as_share(ALICE),
        Some(json!({"body": "Edited"})),
    )
    .await;
    assert_eq!(edited.status, StatusCode::OK, "{}", edited.text());
    assert_eq!(edited.json()["body"], "Edited");
    let head = get_as(&app, &format!("/s/{id}/~api/head"), ALICE)
        .await
        .json();
    assert_eq!(head["drafts"][0]["body"], "Edited");

    // After a re-share the old draft survives, read-only, and can be deleted.
    share(&app.store, &app.doc_id, &commit('b'), ALICE, 0);
    let frozen = call(
        &app,
        Method::PUT,
        &item,
        HOST,
        as_share(ALICE),
        Some(json!({"body": "Again"})),
    )
    .await;
    assert_eq!(frozen.status, StatusCode::CONFLICT);
    let other = format!(
        "/s/{}/~api/drafts/{draft_id}",
        share(&app.store, &app.doc_id, &commit('a'), "eve@example.com", 0)
    );
    let foreign = call(
        &app,
        Method::DELETE,
        &other,
        HOST,
        as_share("eve@example.com"),
        None,
    )
    .await;
    assert_eq!(
        foreign.status,
        StatusCode::NOT_FOUND,
        "another share's draft"
    );
    let deleted = call(&app, Method::DELETE, &item, HOST, as_share(ALICE), None).await;
    assert_eq!(deleted.status, StatusCode::OK);
    assert_eq!(deleted.json(), json!({"deleted": true, "id": draft_id}));
    assert!(app.store.share_drafts(&id).unwrap().is_empty());

    // Sending a review is the next ticket's.
    let review = call(
        &app,
        Method::POST,
        &format!("/s/{id}/~api/review"),
        HOST,
        as_share(ALICE),
        Some(json!({})),
    )
    .await;
    assert_eq!(review.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_visit_moves_the_end_date_but_a_preview_does_not() {
    let app = app();
    let old = share(
        &app.store,
        &app.doc_id,
        &commit('a'),
        "frank@example.com",
        2,
    );
    let before = app.store.share(&old).unwrap().unwrap().expires_at;
    get_as(&app, &page(&old), &app.owner).await;
    assert_eq!(app.store.share(&old).unwrap().unwrap().expires_at, before);
    let reply = get_as(&app, &page(&old), "frank@example.com").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(app.store.share(&old).unwrap().unwrap().expires_at > before);
}

#[tokio::test]
async fn the_reviewer_assets_are_a_fixed_pair() {
    let app = app();
    let js = get_as(&app, "/~share-assets/reviewer.js", ALICE).await;
    assert_eq!(js.status, StatusCode::OK);
    assert_eq!(js.header(CONTENT_TYPE), "text/javascript; charset=utf-8");
    assert!(js.text().contains("sm-share-config"));
    assert!(js.text().contains("S.config.mode !== 'share'"));
    assert_share_headers(&js);
    let css = get_as(&app, "/~share-assets/reviewer.css", ALICE).await;
    assert_eq!(css.status, StatusCode::OK);
    assert_eq!(css.header(CONTENT_TYPE), "text/css; charset=utf-8");
    let unsigned = call(
        &app,
        Method::GET,
        "/~share-assets/reviewer.js",
        HOST,
        None,
        None,
    )
    .await;
    assert_eq!(unsigned.status, StatusCode::FORBIDDEN);
}

#[test]
fn routes_classify_as_the_allowlist_says() {
    let get = |path: &str| classify(&Method::GET, path);
    assert_eq!(
        get("/s/shr_x/docs/a%20b.png"),
        Some(Route::Share {
            share_id: "shr_x".into(),
            target: Target::Path("docs/a b.png".into())
        })
    );
    assert_eq!(get("/s/shr_x/docs/../a.png"), None);
    assert_eq!(get("/s/shr_x/docs//a.png"), None);
    assert_eq!(get("/s/shr_x/docs/a%2Fb.png"), None);
    assert!(matches!(
        classify(&Method::PUT, "/s/shr_x/~api/drafts/abc"),
        Some(Route::Share { target: Target::Draft(id), .. }) if id == "abc"
    ));
    assert_eq!(classify(&Method::PUT, "/s/shr_x/~api/drafts/a/b"), None);
    assert_eq!(classify(&Method::PATCH, "/s/shr_x/~api/drafts/abc"), None);
}

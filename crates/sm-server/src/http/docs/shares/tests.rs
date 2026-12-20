//! Owner share API over HTTP (sm#2865 appendix D): owner origin only, D2
//! validation, all-or-nothing, and revoke.

use super::*;
use crate::doc_shares::tests::FakeAccess;
use crate::http::tests::{
    cloudflare_access_config, google_auth_config, seed_cloudflare_access_jwks,
    test_browser_access_assertion, test_mobile_access_assertion,
};
use crate::owner_docs::{OwnerDocStore, PublishOwnerDoc};
use axum::body::{to_bytes, Body};
use axum::http::Method;
use std::sync::atomic::Ordering;
use tower::ServiceExt;

const OWNER: &str = "rajeshgoli@gmail.com";

struct App {
    router: Router,
    api: Arc<FakeAccess>,
    doc_id: String,
    commit: String,
    dir: std::path::PathBuf,
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn app_with(adjust: impl FnOnce(&mut AppConfig)) -> App {
    let mut config = google_auth_config();
    config.cloudflare_access = cloudflare_access_config().cloudflare_access;
    config.cloudflare_access.share.enabled = true;
    config.cloudflare_access.share.hostname = Some("share.example.com".into());
    config.cloudflare_access.share.jwt_audience = Some("sm-share-aud".into());
    config.rust_core.fixture_writes_enabled = true;
    let dir = std::env::temp_dir().join(format!(
        "sm-share-http-{}-{}",
        std::process::id(),
        rand_core::RngCore::next_u64(&mut rand_core::OsRng)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("message_queue.db");
    config.sm_send.db_path = db.to_string_lossy().into_owned();
    adjust(&mut config);
    let doc = OwnerDocStore::new(db)
        .publish(
            PublishOwnerDoc {
                repo: "acme/widgets".into(),
                path: "docs/working/board letter.html".into(),
                pr_number: Some(7),
                session_id: "agent001".into(),
                session_name: None,
                title: "Board letter".into(),
                note: None,
                commit_sha: "a".repeat(40),
                blob_sha: "1".repeat(40),
                review_requested: false,
                checkout_root: None,
            },
            |_| true,
        )
        .unwrap()
        .doc;
    let api = FakeAccess::with_emails(&[OWNER]);
    let state = AppState::new(config).with_share_api(api.clone());
    seed_cloudflare_access_jwks(&state);
    App {
        router: router(state),
        api,
        doc_id: doc.id,
        commit: "a".repeat(40),
        dir,
    }
}

fn app() -> App {
    app_with(|_| {})
}

fn owner() -> String {
    test_browser_access_assertion("sm-browser-aud", OWNER, 4_102_444_800)
}

fn request(
    method: Method,
    uri: &str,
    host: &str,
    loopback: bool,
    headers: &[(&str, &str)],
    body: Option<&Value>,
) -> axum::http::Request<Body> {
    let mut request = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header("host", host)
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
        .unwrap();
    for (name, value) in headers {
        request.headers_mut().insert(
            axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            value.parse().unwrap(),
        );
    }
    let peer = if loopback {
        SocketAddr::from(([127, 0, 0, 1], 4200))
    } else {
        SocketAddr::from(([203, 0, 113, 10], 4200))
    };
    request.extensions_mut().insert(ConnectInfo(peer));
    request
}

async fn send(app: &App, request: axum::http::Request<Body>) -> (StatusCode, Value) {
    let response = app.router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

/// The owner's browser on `sm.example.com`.
async fn browser(
    app: &App,
    method: Method,
    uri: &str,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let assertion = owner();
    let headers = [
        ("cf-access-jwt-assertion", assertion.as_str()),
        ("origin", "https://sm.example.com"),
    ];
    send(
        app,
        request(method, uri, "sm.example.com", false, &headers, body),
    )
    .await
}

fn share_body(commit: &str, recipients: Value) -> Value {
    json!({"commit_sha": commit, "note": "Please read section 3", "recipients": recipients})
}

#[tokio::test]
async fn owner_browser_lists_shares_and_revokes() {
    let app = app();
    let uri = format!("/docs/{}/shares", app.doc_id);
    let (status, body) = browser(&app, Method::GET, &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"enabled": true, "shares": []}));

    let (status, body) = browser(
        &app,
        Method::POST,
        &uri,
        Some(&share_body(
            &app.commit,
            json!([{"name": " Alice Chen ", "email": "Alice@Example.com"}]),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let share = &body["shares"][0];
    let id = share["id"].as_str().unwrap().to_owned();
    assert_eq!(share["name"], "Alice Chen");
    assert_eq!(share["email"], "alice@example.com");
    assert_eq!(share["commit_sha"], app.commit);
    assert_eq!(share["active"], true);
    assert_eq!(share["revoked_at"], Value::Null);
    assert_eq!(share["last_review"], Value::Null);
    assert_eq!(
        share["link"],
        format!("https://share.example.com/s/{id}/docs/working/board%20letter.html")
    );
    assert!(app.api.emails().contains("alice@example.com"));

    // D4: the doc list counts active shares.
    let (status, list) = send(
        &app,
        request(Method::GET, "/docs", "localhost", true, &[], None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let entry = list["docs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|doc| doc["id"] == app.doc_id.as_str())
        .unwrap();
    assert_eq!(entry["shared_with"], 1);

    let revoke = format!("/docs/{}/shares/{id}/revoke", app.doc_id);
    let (status, body) = browser(&app, Method::POST, &revoke, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["shares"], json!([]));
    assert_eq!(body["cloudflare_pending"], false);
    assert!(!app.api.emails().contains("alice@example.com"));
    // Again: no change.
    let (status, body) = browser(&app, Method::POST, &revoke, None).await;
    assert_eq!(
        (status, body["cloudflare_pending"].clone()),
        (StatusCode::OK, json!(false))
    );
    let unknown = format!(
        "/docs/{}/shares/shr_00000000000000000000000000/revoke",
        app.doc_id
    );
    let (status, _) = browser(&app, Method::POST, &unknown, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_revoke_whose_cloudflare_write_fails_reports_pending() {
    let app = app();
    let uri = format!("/docs/{}/shares", app.doc_id);
    let (_, body) = browser(
        &app,
        Method::POST,
        &uri,
        Some(&share_body(
            &app.commit,
            json!([{"name": "A", "email": "a@example.com"}]),
        )),
    )
    .await;
    let id = body["shares"][0]["id"].as_str().unwrap().to_owned();
    app.api.fail_put.store(true, Ordering::SeqCst);
    let (status, body) = browser(
        &app,
        Method::POST,
        &format!("/docs/{}/shares/{id}/revoke", app.doc_id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cloudflare_pending"], true);
    assert_eq!(
        body["shares"],
        json!([]),
        "revoked at the origin regardless"
    );
}

#[tokio::test]
async fn only_owner_origin_reaches_the_share_routes() {
    let app = app();
    let uri = format!("/docs/{}/shares", app.doc_id);
    let owner = owner();
    let stranger = test_browser_access_assertion("sm-browser-aud", "x@example.com", 4_102_444_800);
    let body = share_body(
        &app.commit,
        json!([{"name": "A", "email": "a@example.com"}]),
    );
    let doc_token = issue_doc_token(&app_config_for_token(), &app.doc_id).unwrap();
    for method in [Method::GET, Method::POST] {
        let body = (method == Method::POST).then_some(&body);
        let cases: Vec<(&str, axum::http::Request<Body>)> = vec![
            (
                "loopback",
                request(method.clone(), &uri, "localhost", true, &[], body),
            ),
            (
                "agent session",
                request(
                    method.clone(),
                    &uri,
                    "sm.example.com",
                    false,
                    &[
                        ("cf-access-jwt-assertion", &owner),
                        ("origin", "https://sm.example.com"),
                        ("x-sm-session", "agent001"),
                    ],
                    body,
                ),
            ),
            (
                "loopback agent",
                request(
                    method.clone(),
                    &uri,
                    "localhost",
                    true,
                    &[("x-sm-session-id", "agent001")],
                    body,
                ),
            ),
            (
                "doc page token",
                request(
                    method.clone(),
                    &uri,
                    "sm.example.com",
                    false,
                    &[
                        ("cf-access-jwt-assertion", &owner),
                        ("origin", "https://sm.example.com"),
                        ("x-sm-doc-token", &doc_token),
                    ],
                    body,
                ),
            ),
            (
                "doc page token alone",
                request(
                    method.clone(),
                    &uri,
                    "localhost",
                    true,
                    &[("x-sm-doc-token", &doc_token)],
                    body,
                ),
            ),
        ];
        for (label, request) in cases {
            let (status, detail) = send(&app, request).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {label}: {detail}");
        }
        // Not the owner, or no login at all.
        for assertion in [Some(stranger.as_str()), None] {
            let mut headers = vec![("origin", "https://sm.example.com")];
            if let Some(assertion) = assertion {
                headers.push(("cf-access-jwt-assertion", assertion));
            }
            let (status, detail) = send(
                &app,
                request(
                    method.clone(),
                    &uri,
                    "sm.example.com",
                    false,
                    &headers,
                    body,
                ),
            )
            .await;
            assert!(
                is_auth_denial_status(status.as_u16()),
                "{method} {assertion:?}: {status} {detail}"
            );
        }
        // The browser login on the phone app's host is not owner origin.
        let (status, _) = send(
            &app,
            request(
                method.clone(),
                &uri,
                "sm-app.example.com",
                false,
                &[
                    ("cf-access-jwt-assertion", &owner),
                    ("origin", "https://sm-app.example.com"),
                ],
                body,
            ),
        )
        .await;
        assert!(is_auth_denial_status(status.as_u16()), "{method} app host");
    }
    // A browser write must come from the page's own origin.
    for headers in [
        vec![("cf-access-jwt-assertion", owner.as_str())],
        vec![
            ("cf-access-jwt-assertion", owner.as_str()),
            ("origin", "https://other.example.com"),
        ],
    ] {
        let (status, _) = send(
            &app,
            request(
                Method::POST,
                &uri,
                "sm.example.com",
                false,
                &headers,
                Some(&body),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    assert!(app.api.emails().len() == 1, "nothing was shared");
}

fn app_config_for_token() -> AppConfig {
    google_auth_config()
}

#[tokio::test]
async fn the_owners_enrolled_phone_may_manage_shares() {
    let key = p256::ecdsa::SigningKey::random(&mut rand_core::OsRng);
    let app = app_with(|config| {
        config.mobile_terminal = crate::http::tests::mobile_ticket_config(&key).mobile_terminal;
        let mut user = config
            .mobile_terminal
            .allowed_users
            .remove("local_bypass")
            .unwrap();
        user.email = Some(OWNER.into());
        user.owner = true;
        config
            .mobile_terminal
            .allowed_users
            .insert("rajesh".into(), user);
    });
    let token = crate::http::issue_device_access_token(&google_auth_config(), OWNER, "Rajesh")
        .unwrap()
        .access_token;
    let bearer = format!("Bearer {token}");
    let mobile = test_mobile_access_assertion("test-device");
    let (status, body) = send(
        &app,
        request(
            Method::GET,
            &format!("/docs/{}/shares", app.doc_id),
            "sm-app.example.com",
            false,
            &[
                ("cf-access-jwt-assertion", &mobile),
                ("authorization", &bearer),
            ],
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["enabled"], true);
}

#[tokio::test]
async fn share_requests_are_validated_and_all_or_nothing() {
    let app = app();
    let uri = format!("/docs/{}/shares", app.doc_id);
    let twenty_one: Vec<Value> = (0..21)
        .map(|i| json!({"name": "N", "email": format!("p{i}@example.com")}))
        .collect();
    let cases = [
        share_body(&app.commit, json!([])),
        share_body(&app.commit, json!(twenty_one)),
        share_body(
            &app.commit,
            json!([{"name": "A", "email": "a@example.com"}, {"name": "B", "email": "nope"}]),
        ),
        share_body(
            &app.commit,
            json!([{"name": "A", "email": "a@example.com"}, {"name": "A2", "email": "A@example.com"}]),
        ),
        share_body(
            &"b".repeat(40),
            json!([{"name": "A", "email": "a@example.com"}]),
        ),
        json!({"commit_sha": app.commit, "recipients": [{"name": "A", "email": "a@example.com"}],
               "extra": true}),
        json!({"recipients": [{"name": "A", "email": "a@example.com"}]}),
    ];
    for body in cases {
        let (status, detail) = browser(&app, Method::POST, &uri, Some(&body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {detail}");
    }
    let (_, listed) = browser(&app, Method::GET, &uri, None).await;
    assert_eq!(listed["shares"], json!([]), "nothing was half-shared");
    assert_eq!(app.api.puts.lock().unwrap().len(), 0, "no Cloudflare write");

    // Cloudflare refuses: 502, nothing shared.
    app.api.fail_put.store(true, Ordering::SeqCst);
    let (status, detail) = browser(
        &app,
        Method::POST,
        &uri,
        Some(&share_body(
            &app.commit,
            json!([{"name": "A", "email": "a@example.com"}, {"name": "B", "email": "b@example.com"}]),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(
        detail["detail"],
        "Cloudflare did not accept the new reviewer; nothing was shared"
    );
    let (_, listed) = browser(&app, Method::GET, &uri, None).await;
    assert_eq!(listed["shares"], json!([]));

    // Two recipients succeed together with one Cloudflare write.
    app.api.fail_put.store(false, Ordering::SeqCst);
    let (status, body) = browser(
        &app,
        Method::POST,
        &uri,
        Some(&share_body(
            &app.commit,
            json!([{"name": "A", "email": "a@example.com"}, {"name": "B", "email": "b@example.com"}]),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["shares"].as_array().unwrap().len(), 2);
    assert_eq!(app.api.puts.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn share_routes_answer_404_while_sharing_is_off() {
    let app = app_with(|config| config.cloudflare_access.share.enabled = false);
    let uri = format!("/docs/{}/shares", app.doc_id);
    let (status, _) = browser(&app, Method::GET, &uri, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = browser(
        &app,
        Method::POST,
        &uri,
        Some(&share_body(
            &app.commit,
            json!([{"name": "A", "email": "a@example.com"}]),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
/// The share host serves only reviewer routes (sm#2868): never the owner API.
async fn the_share_host_never_serves_owner_routes() {
    let app = app();
    for path in [
        "/",
        "/health",
        "/docs",
        &format!("/docs/{}/shares", app.doc_id),
    ] {
        let (status, body) = send(
            &app,
            request(Method::GET, path, "share.example.com", false, &[], None),
        )
        .await;
        assert_eq!(
            (status, body),
            (StatusCode::NOT_FOUND, Value::Null),
            "{path}"
        );
    }
}

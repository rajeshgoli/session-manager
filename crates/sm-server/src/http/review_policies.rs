//! Review policy reads and writes for owner clients and authenticated sessions.
use super::*;
use crate::review::policy;

#[derive(Deserialize)]
pub(super) struct QueryPolicy {
    repo: Option<String>,
    pr: Option<i64>,
    ticket: Option<i64>,
    lane: Option<i64>,
    agent: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct PutPolicy {
    scope: String,
    repo: Option<String>,
    number: Option<i64>,
    reviewer: Option<Value>,
    session_id: Option<String>,
    /// The agent an `agent` policy is for (#2672).
    agent: Option<String>,
}

fn bad(detail: impl Into<String>) -> ApiError {
    ApiError::Status {
        status: StatusCode::BAD_REQUEST,
        detail: detail.into(),
    }
}

/// C1: a reviewer that runs on Codex or Agy must name a model its live catalog
/// lists, the same list `GET /client/session-models?provider=...` gives the
/// pickers. Call after the shape check, before storing the reviewer.
pub(super) async fn check_reviewer_model(
    state: &AppState,
    reviewer: &Value,
) -> Result<(), ApiError> {
    if let Some(model) = crate::review::codex_model(reviewer).map(str::to_owned) {
        let runtime = TmuxRuntime::from_app_config(&state.config);
        return tokio::task::spawn_blocking(move || {
            runtime.validate_codex_fork_model(&model, &std::env::current_dir()?)
        })
        .await
        .map_err(|error| ApiError::from(anyhow::anyhow!(error)))?
        // 400 for a model the catalog does not list, 503 when it cannot be read.
        .map_err(core_session_create_api_error);
    }
    if let Some(model) = crate::review::agy_model(reviewer).map(str::to_owned) {
        let runtime = TmuxRuntime::from_app_config(&state.config);
        let supported = tokio::task::spawn_blocking(move || {
            runtime.session_models("agy", &std::env::current_dir()?)
        })
        .await
        .map_err(|error| ApiError::from(anyhow::anyhow!(error)))?
        // 503 when the live Agy catalog cannot be read.
        .map_err(core_session_create_api_error)?;
        if !supported.iter().any(|candidate| candidate == &model) {
            return Err(bad(format!(
                "Unsupported Agy model: {model}. Supported models: {}",
                supported.join(", ")
            )));
        }
    }
    if let Some(model) = crate::review::local_model(reviewer).map(str::to_owned) {
        let queue_dir = expand_home(&state.config.queue_runner_state_dir().to_string_lossy());
        let local_host = state.config.local_host.clone();
        let supported = tokio::task::spawn_blocking(move || {
            crate::local_model::available_models(&queue_dir, &local_host)
        })
        .await
        .map_err(|error| ApiError::from(anyhow::anyhow!(error)))??;
        if supported.is_empty() {
            return Err(bad("No local models are available on this host."));
        }
        if !supported.iter().any(|candidate| candidate == &model) {
            return Err(bad(format!(
                "Unsupported local model: {model}. Supported models: {}",
                supported.join(", ")
            )));
        }
    }
    Ok(())
}

fn forbidden(detail: impl Into<String>) -> ApiError {
    ApiError::Status {
        status: StatusCode::FORBIDDEN,
        detail: detail.into(),
    }
}

fn repo(value: Option<&str>) -> Result<String, ApiError> {
    let repo = value.ok_or_else(|| bad("repo is required"))?;
    let repo = crate::work_claims::canonical_repo(repo);
    crate::owner_docs::validate_repo_slug(&repo).map_err(|e| bad(e.to_string()))?;
    Ok(repo)
}

pub(super) async fn get_policy(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<QueryPolicy>,
) -> Result<Json<Value>, ApiError> {
    // The web app reads with the owner's browser login, as other owner reads do.
    if owner_web_guard(&state, &headers, Some(peer), "GET")?.is_none() {
        ensure_session_allowed_from_parts(&state.config, &headers, Some(peer), "/review-policies")?;
    }
    let db = expand_home(&state.config.sm_send.db_path);
    if let Some(agent) = query.agent.as_deref() {
        return Ok(Json(
            json!({"policy":policy::list_agents(&db)?.remove(agent)}),
        ));
    }
    let selected = [query.pr, query.ticket, query.lane]
        .into_iter()
        .flatten()
        .count();
    if selected > 1 {
        return Err(bad("choose one of pr, ticket or lane"));
    }
    if [query.pr, query.ticket, query.lane]
        .into_iter()
        .flatten()
        .any(|n| n <= 0)
    {
        return Err(bad("number must be positive"));
    }
    if selected == 0 && query.repo.is_none() {
        let default = state.session_store.owner_settings()?["reviews"]["reviewer"].clone();
        return Ok(Json(json!({"policies":policy::list(&db)?,
            "default":{"reviewer":default,"fallback":crate::review::chain(&default).into_iter().skip(1).collect::<Vec<_>>(),"source":"default"}})));
    }
    let repo = repo(query.repo.as_deref())?;
    let default = state.session_store.owner_settings()?["reviews"]["reviewer"].clone();
    Ok(Json(policy::resolve(
        &db,
        &repo,
        query.pr,
        query.ticket,
        query.lane,
        &default,
    )?))
}

fn session_family(
    state: &AppState,
    id: &str,
) -> Result<std::collections::BTreeSet<String>, ApiError> {
    let mut family = std::collections::BTreeSet::new();
    let mut pending = vec![id.to_owned()];
    while let Some(id) = pending.pop() {
        if !family.insert(id.clone()) {
            continue;
        }
        let session = state
            .session_store
            .get_session(&id)?
            .ok_or_else(|| bad(format!("Session {id} not found")))?;
        pending.extend(session.predecessor_session_id);
        pending.extend(session.successor_session_id);
    }
    Ok(family)
}

fn holds_ticket(
    db: &std::path::Path,
    family: &std::collections::BTreeSet<String>,
    repo: &str,
    number: i64,
) -> anyhow::Result<bool> {
    let conn = rusqlite::Connection::open(db)?;
    let mut stmt=conn.prepare("SELECT session_id FROM work_claims WHERE ended_at IS NULL AND \
        ((kind='ticket' AND repo=?1 AND number=?2) OR \
         (kind='pr' AND ((repo=?1 AND number IN \
            (SELECT pr_number FROM work_links WHERE repo=?1 AND ticket_number=?2)) OR \
            (repo,number) IN (SELECT pr_repo,pr_number FROM board_prs WHERE repo=?1 AND issue_number=?2))))")?;
    let ids = stmt.query_map(rusqlite::params![repo, number], |r| r.get::<_, String>(0))?;
    for id in ids {
        if family.contains(&id?) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) async fn put_policy(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    Json(body): Json<PutPolicy>,
) -> Result<Json<Value>, ApiError> {
    // A browser owner write passes here and is checked again by `owner_guard`.
    if owner_web_guard(&state, &headers, Some(peer), "PUT")?.is_none() {
        ensure_session_allowed_from_parts(&state.config, &headers, Some(peer), "/review-policies")?;
    }
    ensure_core_writes_enabled(&state)?;
    let caller = header_text(&headers, handoff::SESSION_HEADER);
    if caller.as_deref() != body.session_id.as_deref() {
        return Err(forbidden("Session identity does not match the request"));
    }
    if body.scope == "agent" {
        return put_agent_policy(&state, &headers, peer, &uri, caller.as_deref(), body).await;
    }
    let repo = if body.scope == "default" {
        body.repo
            .as_deref()
            .map(|value| repo(Some(value)))
            .transpose()?
            .unwrap_or_default()
    } else {
        repo(body.repo.as_deref())?
    };
    let number = match body.scope.as_str() {
        "repo" => 0,
        "lane" | "ticket" => body
            .number
            .filter(|n| *n > 0)
            .ok_or_else(|| bad("number must be positive"))?,
        "default" => 0,
        _ => return Err(bad("scope must be default, repo, lane, ticket or agent")),
    };
    if let Some(value) = &body.reviewer {
        policy::validate(&body.scope, value).map_err(bad)?;
        check_reviewer_model(&state, value).await?;
    }
    if let Some(id) = caller.as_deref() {
        let credential = reparent_session_credential(&headers)?;
        if !state
            .session_store
            .session_credential_matches(id, &credential)?
        {
            return Err(forbidden("Session credential does not match the caller"));
        }
        if body.scope != "ticket" {
            return Err(forbidden(format!(
                "Only {} sets default, repo and lane review policies.",
                state.config.owner_name
            )));
        }
        let family = session_family(&state, id)?;
        let db = expand_home(&state.config.sm_send.db_path);
        policy::ensure_schema(&db)?;
        if holds_ticket(&db, &family, &repo, number)? {
            return Err(forbidden(format!(
                "You hold #{number}; an author cannot choose its own reviewer."
            )));
        }
    } else {
        board::owner_guard(&state, &headers, peer, "PUT", &uri, true)?;
    }
    if body.scope == "default" {
        let reviewer = body
            .reviewer
            .unwrap_or_else(|| json!({"kind":"github_codex"}));
        let settings = state
            .session_store
            .update_owner_settings(&json!({"reviews":{"reviewer":reviewer}}), |_| Ok(Ok(())))?
            .map_err(bad)?;
        return Ok(Json(json!({"reviewer":settings["reviews"]["reviewer"],
            "fallback":crate::review::chain(&settings["reviews"]["reviewer"]).into_iter().skip(1).collect::<Vec<_>>(),"source":"default"})));
    }
    let name = match caller.as_deref() {
        Some(id) => state
            .session_store
            .get_session(id)?
            .map(|s| claims::session_info(&s).name)
            .unwrap_or_else(|| id.to_owned()),
        None => state.config.owner_name.clone(),
    };
    let db = expand_home(&state.config.sm_send.db_path);
    let now = now_rfc3339();
    let saved = policy::set(
        &db,
        policy::PolicyChange {
            scope: &body.scope,
            repo: &repo,
            number,
            reviewer: body.reviewer.as_ref(),
            session_id: caller.as_deref(),
            name: &name,
            now: &now,
        },
    )?;
    Ok(Json(json!({"policy":saved})))
}

/// An agent's own reviewer: the owner sets it, or another agent outside its
/// handoff family. An agent cannot choose its own reviewer.
async fn put_agent_policy(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    peer: SocketAddr,
    uri: &Uri,
    caller: Option<&str>,
    body: PutPolicy,
) -> Result<Json<Value>, ApiError> {
    let agent = body
        .agent
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .ok_or_else(|| bad("agent is required"))?;
    let target = state
        .session_store
        .get_session(agent)?
        .ok_or_else(|| bad(format!("Session {agent} not found")))?;
    if let Some(value) = &body.reviewer {
        policy::validate("agent", value).map_err(bad)?;
        check_reviewer_model(state, value).await?;
    }
    let name = if let Some(id) = caller {
        let credential = reparent_session_credential(headers)?;
        if !state
            .session_store
            .session_credential_matches(id, &credential)?
        {
            return Err(forbidden("Session credential does not match the caller"));
        }
        if session_family(state, &target.id)?.contains(id) {
            return Err(forbidden("An agent cannot choose its own reviewer."));
        }
        state
            .session_store
            .get_session(id)?
            .map(|s| claims::session_info(&s).name)
            .unwrap_or_else(|| id.to_owned())
    } else {
        board::owner_guard(state, headers, peer, "PUT", uri, true)?;
        state.config.owner_name.clone()
    };
    let db = expand_home(&state.config.sm_send.db_path);
    let saved = policy::set_agent(
        &db,
        policy::AgentPolicyChange {
            agent_session_id: &target.id,
            reviewer: body.reviewer.as_ref(),
            session_id: caller,
            name: &name,
            now: &now_rfc3339(),
        },
    )?;
    Ok(Json(json!({"policy":saved})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Method, Request},
    };
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;

    #[tokio::test]
    async fn author_and_agent_permissions_apply_to_ticket_and_pr_claims() {
        let dir = std::env::temp_dir().join(format!(
            "sm-policy-http-{}-{}",
            std::process::id(),
            random_urlsafe_token(8)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let state_file = dir.join("sessions.json");
        let author_hash = format!("{:x}", Sha256::digest(b"author-secret"));
        let planner_hash = format!("{:x}", Sha256::digest(b"planner-secret"));
        std::fs::write(&state_file,serde_json::to_vec(&json!({"sessions":[
            {"id":"author","name":"author","working_dir":"/repo","tmux_session":"author","provider":"codex-fork","status":"running","created_at":"2026-09-30T00:00:00","last_activity":"2026-09-30T00:00:00","session_credential_sha256":author_hash},
            {"id":"planner","name":"planner","working_dir":"/repo","tmux_session":"planner","provider":"codex-fork","status":"running","created_at":"2026-09-30T00:00:00","last_activity":"2026-09-30T00:00:00","session_credential_sha256":planner_hash}
        ]})).unwrap()).unwrap();
        let db = dir.join("queue.db");
        policy::ensure_schema(&db).unwrap();
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "INSERT INTO work_claims(id,repo,number,kind,session_id,source,claimed_at) VALUES
            ('c1','example/repo',7,'ticket','author','test','now'),
            ('c2','example/repo',13,'pr','author','test','now');
            INSERT INTO work_links(repo,pr_number,ticket_number,source,created_at) VALUES
            ('example/repo',13,8,'test','now');",
        )
        .unwrap();
        let mut config = AppConfig::default();
        config.paths.state_file = state_file.display().to_string();
        config.sm_send.db_path = db.display().to_string();
        config.rust_core.fixture_writes_enabled = true;
        let app = router(AppState::new(config));
        let send = |session: Option<&str>, credential: Option<&str>, scope: &str, number: i64| {
            let mut builder = Request::builder()
                .method(Method::PUT)
                .uri("/review-policies")
                .header("host", "testserver")
                .header("content-type", "application/json");
            if let Some(session) = session {
                builder = builder.header("x-sm-session", session);
            }
            if let Some(credential) = credential {
                builder = builder.header("x-sm-session-credential", credential);
            }
            let body = json!({"scope":scope,"repo":"example/repo","number":number,
                "reviewer":{"kind":"github_codex"},"session_id":session});
            let mut request = builder.body(Body::from(body.to_string())).unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 4200))));
            request
        };
        assert_eq!(
            app.clone()
                .oneshot(send(Some("author"), Some("author-secret"), "ticket", 7))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.clone()
                .oneshot(send(Some("author"), Some("author-secret"), "ticket", 8))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.clone()
                .oneshot(send(Some("planner"), Some("planner-secret"), "repo", 0))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.clone()
                .oneshot(send(Some("planner"), Some("planner-secret"), "ticket", 8))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            app.clone()
                .oneshot(send(Some("planner"), Some("author-secret"), "ticket", 8))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.clone()
                .oneshot(send(None, None, "repo", 0))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        // #2672: an agent policy is set by another agent, never by the agent itself.
        let agent_put = |session: &str, credential: &str, agent: &str| {
            let body = json!({"scope":"agent","agent":agent,"session_id":session,
                "reviewer":{"kind":"paired","provider":"claude","model":"opus","effort":"high"}});
            let mut request = Request::builder()
                .method(Method::PUT)
                .uri("/review-policies")
                .header("host", "testserver")
                .header("content-type", "application/json")
                .header("x-sm-session", session)
                .header("x-sm-session-credential", credential)
                .body(Body::from(body.to_string()))
                .unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 4200))));
            request
        };
        assert_eq!(
            app.clone()
                .oneshot(agent_put("author", "author-secret", "author"))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.clone()
                .oneshot(agent_put("planner", "planner-secret", "missing"))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            app.clone()
                .oneshot(agent_put("planner", "planner-secret", "author"))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        let saved = policy::list_agents(&db).unwrap();
        assert_eq!(saved["author"]["reviewer"]["kind"], "paired");
        assert_eq!(saved["author"]["set_by_name"], "planner");
        let mut read = Request::builder()
            .uri("/review-policies?agent=author")
            .header("host", "testserver")
            .header("x-sm-session", "planner")
            .body(Body::empty())
            .unwrap();
        read.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 4200))));
        let response = app.oneshot(read).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn agy_review_policy_validates_model_against_live_catalog() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "sm-policy-agy-{}-{}",
            std::process::id(),
            random_urlsafe_token(8)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let fake_agy = dir.join("fake-agy");
        std::fs::write(
            &fake_agy,
            "#!/bin/sh\nif [ \"$1\" = \"models\" ]; then\n  printf 'gemini-4-neon-high\\tGemini 4 Neon (High)\\ngemini-4-hydrogen-high\\tGemini 4 Hydrogen (High)\\n'\n  exit 0\nfi\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o700)).unwrap();

        let state_file = dir.join("sessions.json");
        let planner_hash = format!("{:x}", Sha256::digest(b"planner-secret"));
        std::fs::write(&state_file, serde_json::to_vec(&json!({"sessions":[
            {"id":"author","name":"author","working_dir":"/repo","tmux_session":"author","provider":"agy","status":"running","created_at":"2026-12-06T00:00:00","last_activity":"2026-12-06T00:00:00"},
            {"id":"planner","name":"planner","working_dir":"/repo","tmux_session":"planner","provider":"agy","status":"running","created_at":"2026-12-06T00:00:00","last_activity":"2026-12-06T00:00:00","session_credential_sha256":planner_hash}
        ]})).unwrap()).unwrap();
        let db = dir.join("queue.db");
        policy::ensure_schema(&db).unwrap();

        let mut config = AppConfig::default();
        config.paths.state_file = state_file.display().to_string();
        config.sm_send.db_path = db.display().to_string();
        config.rust_core.fixture_writes_enabled = true;
        config.agy.command = fake_agy.display().to_string();
        config.agy.model_cache_ttl_seconds = 0;
        let app = router(AppState::new(config.clone()));

        let put = |body: Value| {
            let mut request = Request::builder()
                .method(Method::PUT)
                .uri("/review-policies")
                .header("host", "testserver")
                .header("content-type", "application/json")
                .header("x-sm-session", "planner")
                .header("x-sm-session-credential", "planner-secret")
                .body(Body::from(body.to_string()))
                .unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 4200))));
            request
        };

        // Listed agy run model passes.
        assert_eq!(
            app.clone()
                .oneshot(put(json!({
                    "scope": "ticket",
                    "repo": "example/repo",
                    "number": 7,
                    "session_id": "planner",
                    "reviewer": {"kind": "agy", "model": "gemini-4-neon-high", "effort": "high"}
                })))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        // Listed paired agy model passes on agent scope.
        assert_eq!(
            app.clone()
                .oneshot(put(json!({
                    "scope": "agent",
                    "agent": "author",
                    "session_id": "planner",
                    "reviewer": {"kind": "paired", "provider": "agy", "model": "gemini-4-hydrogen-high", "effort": "xhigh"}
                })))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        // Unlisted agy model fails with 400.
        let bad_resp = app
            .clone()
            .oneshot(put(json!({
                "scope": "ticket",
                "repo": "example/repo",
                "number": 7,
                "session_id": "planner",
                "reviewer": {"kind": "agy", "model": "gemini-nonexistent", "effort": "high"}
            })))
            .await
            .unwrap();
        assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(bad_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            body["detail"]
                .as_str()
                .unwrap_or_default()
                .contains("Unsupported Agy model: gemini-nonexistent"),
            "{body}"
        );

        // Unavailable catalog returns 503.
        let mut broken = config;
        broken.agy.command = dir.join("missing-agy").display().to_string();
        let broken_app = router(AppState::new(broken));
        assert_eq!(
            broken_app
                .oneshot(put(json!({
                    "scope": "ticket",
                    "repo": "example/repo",
                    "number": 7,
                    "session_id": "planner",
                    "reviewer": {"kind": "agy", "model": "gemini-4-neon-high", "effort": "high"}
                })))
                .await
                .unwrap()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn local_paired_review_policy_validates_model_against_local_catalog() {
        let dir = std::env::temp_dir().join(format!(
            "sm-policy-local-{}-{}",
            std::process::id(),
            random_urlsafe_token(8)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let state_file = dir.join("sessions.json");
        let planner_hash = format!("{:x}", Sha256::digest(b"planner-secret"));
        std::fs::write(&state_file, serde_json::to_vec(&json!({"sessions":[
            {"id":"author","name":"aldebaran","working_dir":"/repo","tmux_session":"author","provider":"opencode","status":"running","created_at":"2026-12-18T00:00:00","last_activity":"2026-12-18T00:00:00"},
            {"id":"planner","name":"planner","working_dir":"/repo","tmux_session":"planner","provider":"claude","status":"running","created_at":"2026-12-18T00:00:00","last_activity":"2026-12-18T00:00:00","session_credential_sha256":planner_hash}
        ]})).unwrap()).unwrap();
        let db = dir.join("queue.db");
        policy::ensure_schema(&db).unwrap();

        let mut config = AppConfig::default();
        config.paths.state_file = state_file.display().to_string();
        config.sm_send.db_path = db.display().to_string();
        config.queue_runner.state_dir = dir.join("queue-runner").display().to_string();
        config.rust_core.fixture_writes_enabled = true;
        config.local_host.server = "lmstudio".into();
        let host = crate::local_model::register_live(&config).unwrap();
        let app = router(AppState::new(config.clone()));

        let put = |body: Value| {
            let mut request = Request::builder()
                .method(Method::PUT)
                .uri("/review-policies")
                .header("host", "testserver")
                .header("content-type", "application/json")
                .header("x-sm-session", "planner")
                .header("x-sm-session-credential", "planner-secret")
                .body(Body::from(body.to_string()))
                .unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 4200))));
            request
        };

        // With lmstudio and no recorded local model, local paired reviewer fails clearly.
        let empty_resp = app
            .clone()
            .oneshot(put(json!({
                "scope": "agent",
                "agent": "author",
                "session_id": "planner",
                "reviewer": {"kind": "paired", "provider": "local", "model": "deepseek-v4.1-flash-e312"}
            })))
            .await
            .unwrap();
        assert_eq!(empty_resp.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(empty_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            body["detail"]
                .as_str()
                .unwrap_or_default()
                .contains("No local models are available"),
            "{body}"
        );

        // Once a local model is recorded (even when yielded/unloaded), it is accepted on ticket and agent scopes.
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "INSERT INTO local_model (singleton,key,server,identifier,seats,context,reservation_bytes,measured_peak_bytes,state,desired,state_since,endpoint) \
             VALUES (1,'deepseek-v4.1-flash-e312','lmstudio','deepseek-v4.1-flash-e312',1,262144,0,0,'yielded',1,'now','http://127.0.0.1:8000')",
            [],
        )
        .unwrap();
        assert!(host.record().unwrap().is_some());

        for req in [
            json!({
                "scope": "ticket",
                "repo": "example/repo",
                "number": 2850,
                "session_id": "planner",
                "reviewer": {"kind": "paired", "provider": "local", "model": "deepseek-v4.1-flash-e312"}
            }),
            json!({
                "scope": "agent",
                "agent": "author",
                "session_id": "planner",
                "reviewer": {"kind": "paired", "provider": "local", "model": "deepseek-v4.1-flash-e312"}
            }),
        ] {
            let resp = app.clone().oneshot(put(req)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["policy"]["reviewer"]["provider"], "local");
            assert_eq!(body["policy"]["fallback"][0]["kind"], "codex");
            assert_eq!(body["policy"]["fallback"][1]["kind"], "claude");
        }

        // Unlisted local model is rejected with 400.
        let bad_resp = app
            .clone()
            .oneshot(put(json!({
                "scope": "agent",
                "agent": "author",
                "session_id": "planner",
                "reviewer": {"kind": "paired", "provider": "local", "model": "missing-local-model"}
            })))
            .await
            .unwrap();
        assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(bad_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            body["detail"]
                .as_str()
                .unwrap_or_default()
                .contains("Unsupported local model: missing-local-model"),
            "{body}"
        );

        // Effort is rejected for local paired reviewers.
        let effort_resp = app
            .clone()
            .oneshot(put(json!({
                "scope": "agent",
                "agent": "author",
                "session_id": "planner",
                "reviewer": {"kind": "paired", "provider": "local", "model": "deepseek-v4.1-flash-e312", "effort": "high"}
            })))
            .await
            .unwrap();
        assert_eq!(effort_resp.status(), StatusCode::BAD_REQUEST);
        let _ = std::fs::remove_dir_all(dir);
    }
}

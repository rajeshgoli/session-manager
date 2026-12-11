//! `POST /usage/headless-runs` (sm#2799, sm#2806): `sm run` reports a
//! headless `claude -p`, `codex exec` or `agy -p` run's rate-limit readings
//! and its conversation id, so the meters and the usage ledger see it.
//!
//! An agy report carries no readings: every agy report keeps the `agy usage`
//! poll running for the next hour, and the one naming the finished run's
//! conversation also starts a poll at once, without holding the response.

use super::*;

#[derive(Debug, Deserialize)]
pub(super) struct HeadlessRunReport {
    provider: String,
    /// A Claude `rate_limit_event`'s `rate_limit_info`, sent as it streams.
    #[serde(default)]
    rate_limit_info: Option<Value>,
    /// The finished run's session (Claude), thread (Codex) or conversation
    /// (agy) id.
    #[serde(default)]
    provider_session_id: Option<String>,
    /// Where the run ran: Claude files its transcript by this directory.
    #[serde(default)]
    cwd: Option<String>,
}

pub(super) async fn post_headless_run(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(report): Json<HeadlessRunReport>,
) -> Result<Json<Value>, ApiError> {
    ensure_session_allowed_from_parts(
        &state.config,
        &headers,
        Some(peer_addr),
        "/usage/headless-runs",
    )?;
    if !state.config.usage.enabled {
        return Err(ApiError::Status {
            status: StatusCode::SERVICE_UNAVAILABLE,
            detail: "Usage reporting is disabled".to_owned(),
        });
    }
    if !matches!(report.provider.as_str(), "claude" | "codex" | "agy") {
        return Err(ApiError::Status {
            status: StatusCode::BAD_REQUEST,
            detail: format!(
                "unknown provider {:?}; use claude, codex or agy",
                report.provider
            ),
        });
    }
    if report.provider == "agy" {
        return record_agy_report(state, report).await;
    }
    let body = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let mut windows_recorded = 0;
        if let (Some(info), "claude") = (&report.rate_limit_info, report.provider.as_str()) {
            windows_recorded += state
                .session_store
                .record_headless_claude_rate_limits(info, OffsetDateTime::now_utc())?;
        }
        let mut artifact_path = None;
        if let Some(id) = report.provider_session_id.as_deref() {
            let outcome = state.session_store.record_headless_run(
                &report.provider,
                id,
                report.cwd.as_deref().unwrap_or_default(),
            )?;
            windows_recorded += outcome.windows_recorded;
            artifact_path = outcome.artifact_path;
        }
        Ok(json!({
            "windows_recorded": windows_recorded,
            "artifact_path": artifact_path,
        }))
    })
    .await
    .map_err(|error| ApiError::Internal(anyhow::anyhow!("headless run task failed: {error}")))?
    .map_err(|error| ApiError::Status {
        status: StatusCode::BAD_REQUEST,
        detail: format!("{error:#}"),
    })?;
    Ok(Json(body))
}

async fn record_agy_report(
    state: Arc<AppState>,
    report: HeadlessRunReport,
) -> Result<Json<Value>, ApiError> {
    let now = OffsetDateTime::now_utc();
    state.session_store.record_headless_agy_activity(now);
    let Some(conversation_id) = report.provider_session_id else {
        return Ok(Json(
            json!({ "windows_recorded": 0, "artifact_path": null }),
        ));
    };
    let app_data_dir = state.runtime().agy_app_data_dir().to_path_buf();
    let store = state.session_store.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        store.record_headless_agy_run(&conversation_id, &app_data_dir)
    })
    .await
    .map_err(|error| ApiError::Internal(anyhow::anyhow!("headless run task failed: {error}")))?
    .map_err(|error| ApiError::Status {
        status: StatusCode::BAD_REQUEST,
        detail: format!("{error:#}"),
    })?;
    // `agy usage` takes seconds; the caller's report must not wait on it.
    let store = state.session_store.clone();
    let command = state.config.agy.command.clone();
    tokio::task::spawn_blocking(move || {
        if let Err(error) = store.refresh_agy_usage(&command, now) {
            eprintln!("headless agy run: agy usage refresh failed: {error:#}");
        }
    });
    Ok(Json(json!({
        "windows_recorded": outcome.windows_recorded,
        "artifact_path": outcome.artifact_path,
        "usage_refresh": "started",
    })))
}

//! The web app (spec 1710 D1, D2): on the browser hostname, every page path
//! serves one HTML shell that loads the app's ES modules from `/assets/`,
//! and the app routes on the client. Every other hostname keeps today's
//! page at each path, and JSON responses are unchanged everywhere.
//!
//! `/` (Agents), `/inbox`, `/history…` and `/guestbook` also have a server
//! page, which the phone's reader shows; their handlers call [`shell_page`]
//! first. `/board`, `/queue`, `/analytics…`, `/settings` and `/terminal/{id}`
//! are the web app's alone and answer 404 on every other hostname.

use super::*;
use crate::owner_doc_render::inline_json;
use sha2::{Digest, Sha256};
use std::sync::OnceLock;

struct Asset {
    name: &'static str,
    body: &'static str,
    content_type: &'static str,
}

macro_rules! asset {
    ($name:literal, $content_type:expr) => {
        Asset {
            name: $name,
            body: include_str!(concat!("../web/", $name)),
            content_type: $content_type,
        }
    };
}

const JS: &str = "text/javascript; charset=utf-8";

/// The web app's files, served at `/assets/{name}`.
const ASSETS: &[Asset] = &[
    asset!("app.css", "text/css; charset=utf-8"),
    asset!("app.js", JS),
    asset!("ui.js", JS),
    asset!("start.js", JS),
    asset!("notes.js", JS),
    asset!("notes-activity.js", JS),
    asset!("notes-activity.css", "text/css; charset=utf-8"),
    asset!("agents.js", JS),
    asset!("shell.js", JS),
    asset!("queue.js", JS),
    asset!("artifacts.js", JS),
    asset!("artifacts-model.js", JS),
    asset!("artifacts.css", "text/css; charset=utf-8"),
    asset!("queue-model.js", JS),
    asset!("meters.js", JS),
    asset!("queue-start.js", JS),
    asset!("analytics.js", JS),
    asset!("queue.css", "text/css; charset=utf-8"),
    asset!("settings.js", JS),
    asset!("autopm.js", JS),
    asset!("handoff.js", JS),
    asset!("devices.js", JS),
    asset!("worktrees.js", JS),
    asset!("devices.css", "text/css; charset=utf-8"),
    asset!("terminal.js", JS),
    asset!("waiting.js", JS),
    asset!("terminal-images.js", JS),
    asset!("terminal-mouse.js", JS),
    asset!("terminal-files.js", JS),
    asset!("terminal-route.js", JS),
    asset!("terminal-theme.js", JS),
    asset!("vendor/xterm.js", JS),
    asset!("vendor/addon-fit.js", JS),
    asset!("vendor/addon-unicode-graphemes.js", JS),
    asset!("vendor/xterm.css", "text/css; charset=utf-8"),
    asset!("board.js", JS),
    asset!("board-start.js", JS),
    asset!("launch-fields.js", JS),
    asset!("launch-setup.js", JS),
    asset!("bug.js", JS),
    asset!("reviews.js", JS),
    asset!("inbox.js", JS),
    asset!("reader.js", JS),
    asset!("doc-share.js", JS),
    asset!("doc-share-model.js", JS),
    asset!("reader-theme.js", JS),
    asset!("history.js", JS),
    asset!("guestbook.js", JS),
    asset!("reader-bar.js", JS),
    asset!("vendor/preact.module.js", JS),
    asset!("vendor/hooks.module.js", JS),
    asset!("vendor/htm.module.js", JS),
    asset!("vendor/html-to-image.js", JS),
];

/// Bare module names the app imports, mapped to their vendored files.
const VENDOR_IMPORTS: &[(&str, &str)] = &[
    ("preact", "vendor/preact.module.js"),
    ("preact/hooks", "vendor/hooks.module.js"),
    ("htm", "vendor/htm.module.js"),
    ("html-to-image", "vendor/html-to-image.js"),
];

/// When this process built its router, the server's start for About.
pub(super) fn server_started_at() -> &'static str {
    static STARTED_AT: OnceLock<String> = OnceLock::new();
    STARTED_AT.get_or_init(|| {
        OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .unwrap_or_default()
    })
}

/// A hash of every embedded file. Asset URLs carry it as `?v=`, so a new
/// build is a new URL and the year-long cache never serves stale code.
pub(super) fn build_id() -> &'static str {
    static BUILD_ID: OnceLock<String> = OnceLock::new();
    BUILD_ID.get_or_init(|| {
        let mut hasher = Sha256::new();
        for asset in ASSETS {
            hasher.update(asset.name.as_bytes());
            hasher.update([0]);
            hasher.update(asset.body.as_bytes());
            hasher.update([0]);
        }
        hasher
            .finalize()
            .iter()
            .take(6)
            .map(|byte| format!("{byte:02x}"))
            .collect()
    })
}

pub(super) fn wants_json(request: &Request) -> bool {
    request
        .uri()
        .query()
        .is_some_and(|query| query.split('&').any(|pair| pair == "format=json"))
        || request
            .headers()
            .get("accept")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("application/json"))
}

/// D1's hostname rule: the browser hostname, or a loopback request with no
/// Access headers, gets the shell. JSON requests never do.
pub(super) fn wants_shell(state: &AppState, request: &Request) -> bool {
    if wants_json(request) {
        return false;
    }
    request_cloudflare_access_application(state, request)
        == Some(CloudflareAccessApplication::Browser)
        || (is_request_local_bypass(state, request)
            && header_text(request.headers(), "cf-access-jwt-assertion").is_none())
}

/// The shell document, when this request should get it. Callers run the
/// page's read guard first.
pub(super) fn shell_page(state: &AppState, request: &Request) -> Option<Response> {
    wants_shell(state, request).then(|| shell_response(state))
}

fn shell_response(state: &AppState) -> Response {
    let id = build_id();
    let mut imports = serde_json::Map::new();
    for (name, file) in VENDOR_IMPORTS {
        imports.insert((*name).to_owned(), json!(format!("/assets/{file}?v={id}")));
    }
    // Relative imports between the app's own modules resolve to
    // `/assets/{name}`; mapping those URLs adds the version.
    for asset in ASSETS.iter().filter(|asset| asset.content_type == JS) {
        imports.insert(
            format!("/assets/{}", asset.name),
            json!(format!("/assets/{}?v={id}", asset.name)),
        );
    }
    let config = json!({
        "build_id": id,
        "server_version": env!("CARGO_PKG_VERSION"),
        "server_started_at": server_started_at(),
        "queue_config_limits": {
            "max_running": state.config.queue_admission_policy().max_running_jobs,
            "tests": state.config.queue_admission_policy().tests_max_concurrent,
            "perf": state.config.queue_admission_policy().perf_max_concurrent,
            "background": state.config.queue_admission_policy().background_max_concurrent,
            "service": state.config.queue_admission_policy().service_max_concurrent,
        },
        "refresh_seconds": state.config.web_watch.refresh_seconds(),
        "stall_minutes": state.config.board.stall_minutes,
        "owner_name": state.config.owner_name,
        // Owner messages from the agent panel use the inbox's page token.
        "inbox_token": docs::issue_doc_token(&state.config, "inbox"),
    });
    let html = format!(
        r#"<!doctype html>
<html lang="en" data-theme="system">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>sm</title>
<script>try{{var t=localStorage.getItem("sm-theme");if(t==="light"||t==="dark")document.documentElement.dataset.theme=t}}catch(e){{}}</script>
<script>try{{var s=Number(localStorage.getItem("sm-text-size"));document.documentElement.style.fontSize=(Number.isInteger(s)&&s>=13&&s<=19?s:15)+"px"}}catch(e){{document.documentElement.style.fontSize="15px"}}</script>
<link rel="stylesheet" href="/assets/vendor/xterm.css?v={id}">
<link rel="stylesheet" href="/assets/app.css?v={id}">
<link rel="stylesheet" href="/assets/queue.css?v={id}">
<script type="importmap">{imports}</script>
<script type="application/json" id="sm-config">{config}</script>
<script type="module" src="/assets/app.js?v={id}"></script>
</head>
<body><div id="app"></div></body>
</html>
"#,
        imports = inline_json(&json!({ "imports": imports })),
        config = inline_json(&config),
    );
    super::history::html_response(StatusCode::OK, html)
}

/// `GET /queue`, `/analytics…`, `/settings`, `/terminal/{id}`: shell-only
/// paths, with no page on any other hostname.
pub(super) async fn get_shell_only_page(
    State(state): State<Arc<AppState>>,
    request: Request,
) -> Result<Response, ApiError> {
    ensure_owner_page_read_allowed(&state, &request)?;
    shell_page(&state, &request).ok_or(ApiError::NotFound("Not found"))
}

/// `GET /assets/{name}`: a web app file, cached for a year because its URL
/// carries the build id.
pub(super) async fn get_asset(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    ensure_owner_page_read_allowed(&state, &request)?;
    let asset = ASSETS
        .iter()
        .find(|asset| asset.name == name)
        .ok_or(ApiError::NotFound("Not found"))?;
    Ok((
        StatusCode::OK,
        [
            (CONTENT_TYPE, asset.content_type.to_owned()),
            (
                CACHE_CONTROL,
                "public, max-age=31536000, immutable".to_owned(),
            ),
        ],
        asset.body,
    )
        .into_response())
}

/// Browser-only navigation for standalone docs, messages and ticket timelines.
pub(super) fn reader_injection(browser: bool) -> String {
    if !browser {
        return String::new();
    }
    format!(
        r#"<script defer src="/assets/reader-bar.js?v={}"></script>"#,
        build_id()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_navigation_is_injected_only_for_browser_pages() {
        assert!(reader_injection(false).is_empty());
        assert!(reader_injection(true).contains("/assets/reader-bar.js?v="));
    }

    #[test]
    fn own_javascript_stays_under_the_size_budget() {
        let assets: Vec<_> = ASSETS
            .iter()
            .filter(|asset| asset.content_type == JS && !asset.name.starts_with("vendor/"))
            .collect();
        let own: usize = assets.iter().map(|asset| asset.body.len()).sum();
        // Raw source bytes, excluding vendors. main at dd80ebfc totals
        // 472,236 bytes after Notes activity (#2390), Studio terminal recovery
        // (#2389), and queue Start now (#2396). 476 KiB leaves ~3% headroom
        // for these shipped features while continuing to bound source growth.
        // The Queue page's per-job usage and pins (#2475) add ~10 KiB.
        // Overnight mode's moon, banner and settings (#2494) add ~4 KiB.
        // Clickable terminal file paths (#2502) add ~3 KiB.
        // Web-page mouse and Copy in the terminal (#2540) add ~5 KiB.
        // One sidebar on every page (#2550) adds ~3 KiB; compact meters (#2551) ~2 KiB.
        // main at 4483745 had reached 514 KiB unbudgeted; links Claude Code or Codex
        // split across rows (#2580) add ~3 KiB.
        // Queue review rows with Next reviewer (#2586) add ~4 KiB.
        // main had since reached 524 KiB; the terminal's needs-you pill (#2591) adds ~2 KiB.
        // main at 9a327f4 had reached 528.3 KiB unbudgeted; review tiers by
        // model name (#2674) add under 0.1 KiB.
        // An agent's own review policy in its ⋯ menu (#2672) adds ~2 KiB.
        // main had since reached 532.2 KiB; web activity for the push hold,
        // the named doc pill and the terminal bar's Docs menu (#2697) add ~3.3 KiB.
        // The top-right badge of what waits on you (#2699) adds ~6 KiB.
        // main at 417b985 totals 546.3 KiB. Direct badge navigation and its
        // per-notification read state (#2717) add under 2 KiB.
        // main at f327ed9 had reached 551.6 KiB unbudgeted; the restart
        // banner's tmux headline (#2735) adds under 0.1 KiB.
        // Bootstrap agy provider UI (provider picker, defaults, badges,
        // handoff) adds ~1 KiB.
        // Agy Quick Start preset cards, board lane ConfigFields, and notes
        // provider option (#2745) add ~1.1 KiB.
        // main at 7f702448 had reached 562.5 KiB unbudgeted after terminal bar
        // folding (#2756); disabling xterm normal reflow on scrollback: 0 (#2758)
        // adds ~0.2 KiB.
        // main at c8e0fb8 had reached 564.5 KiB unbudgeted; compact paired
        // Claude Week/Fable and collapsible warnings & Agy Claude (#2820)
        // add ~4.6 KiB.
        // Installed local model picker and on-demand switching (#2831).
        // Main at c64b182 uses 587,061 bytes. Muse (#2852) adds 36 bytes.
        // The owner Share panel on the Document page (#2870) adds ~16.3 KiB.
        const BUDGET: usize = 590 * 1024;
        assert!(
            own <= BUDGET,
            "own JS is {own} bytes (budget {BUDGET}); assets: {:?}",
            assets
                .iter()
                .map(|asset| (asset.name, asset.body.len()))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn every_vendor_import_is_served() {
        for (_, file) in VENDOR_IMPORTS {
            assert!(ASSETS.iter().any(|asset| asset.name == *file), "{file}");
        }
    }

    #[test]
    fn modules_import_only_mapped_names() {
        for asset in ASSETS.iter().filter(|asset| asset.content_type == JS) {
            for line in asset.body.lines() {
                let Some(rest) = line.split(" from ").nth(1) else {
                    continue;
                };
                let Some(spec) = rest.trim().trim_end_matches(';').strip_prefix('\'') else {
                    continue;
                };
                let spec = spec.trim_end_matches('\'');
                let known = VENDOR_IMPORTS.iter().any(|(name, _)| *name == spec)
                    || spec
                        .strip_prefix("./")
                        .is_some_and(|file| ASSETS.iter().any(|asset| asset.name == file));
                assert!(known, "{}: {spec}", asset.name);
            }
        }
    }
}

//! Local review policy, provider output and GitHub review rendering (#1777).
use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use std::path::{Component, Path};

pub mod findings;
pub mod paired;
pub mod policy;

pub const RUBRIC: &str = include_str!("rubric.md");
pub const SCHEMA: &str = include_str!("schema.json");

/// The shape check of C1. Codex and Agy models only have to look like a model
/// name here: whether the live catalog lists them is checked where a reviewer
/// is written ([`codex_model`], [`agy_model`]), because the catalog comes from
/// a subprocess.
pub fn validate_reviewer(v: &Value) -> Result<(), String> {
    let kind = v["kind"].as_str().unwrap_or("");
    if kind == "github_codex" && v == &json!({"kind":"github_codex"}) {
        return Ok(());
    }
    let model = v["model"].as_str().unwrap_or("");
    let supported = match kind {
        "codex" | "agy" => {
            (1..=64).contains(&model.len())
                && model
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        }
        "claude" => ["fable", "opus", "opus[1m]", "sonnet", "haiku"].contains(&model),
        _ => return Err("reviews.reviewer.kind must be github_codex, codex, claude or agy".into()),
    };
    if !supported {
        return Err("reviews.reviewer.model is not supported for this provider".into());
    }
    let efforts: &[&str] = if kind == "codex" {
        &["medium", "high", "xhigh"]
    } else {
        &["low", "medium", "high", "xhigh", "max"]
    };
    if !v["effort"].as_str().is_some_and(|e| efforts.contains(&e)) {
        return Err("reviews.reviewer.effort is not supported for this provider".into());
    }
    if v.as_object().is_none_or(|o| o.len() != 3) {
        return Err("reviews.reviewer has unknown fields".into());
    }
    Ok(())
}

/// Shape check for a paired local reviewer (`{"kind":"paired","provider":"local","model":"..."}`).
/// Local agents do not take a reasoning effort.
pub(crate) fn validate_local_paired_reviewer(v: &Value) -> Result<(), String> {
    let model = v["model"].as_str().unwrap_or("");
    let valid_model = (1..=128).contains(&model.len())
        && !model.starts_with('-')
        && !model.contains("..")
        && model
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-@:+".contains(c));
    if !valid_model {
        return Err("reviews.reviewer.model is not supported for this provider".into());
    }
    let Some(obj) = v.as_object() else {
        return Err("reviews.reviewer has unknown fields".into());
    };
    if obj.contains_key("effort") {
        return Err("reviews.reviewer.effort is not supported for this provider".into());
    }
    if obj.len() != 3 {
        return Err("reviews.reviewer has unknown fields".into());
    }
    Ok(())
}

/// A reviewer's Codex model, when it runs on Codex (a Codex run or a paired
/// Codex reviewer). Writers check it against the live Codex catalog.
pub fn codex_model(reviewer: &Value) -> Option<&str> {
    let provider = match reviewer["kind"].as_str() {
        Some("paired") => reviewer["provider"].as_str(),
        kind => kind,
    };
    (provider == Some("codex"))
        .then(|| reviewer["model"].as_str())
        .flatten()
}

/// A reviewer's Agy model, when it runs on Agy (an Agy run or a paired
/// Agy reviewer). Writers check it against the live Agy catalog.
pub fn agy_model(reviewer: &Value) -> Option<&str> {
    let provider = match reviewer["kind"].as_str() {
        Some("paired") => reviewer["provider"].as_str(),
        kind => kind,
    };
    (provider == Some("agy"))
        .then(|| reviewer["model"].as_str())
        .flatten()
}

/// A paired local reviewer's model. Writers check it against the host's known
/// local models.
pub fn local_model(reviewer: &Value) -> Option<&str> {
    (reviewer["kind"].as_str() == Some("paired") && reviewer["provider"].as_str() == Some("local"))
        .then(|| reviewer["model"].as_str())
        .flatten()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tier {
    Top,
    Mid,
    Low,
}

/// The CLAUDE.md tier of a model. Codex models name their tier last
/// (`gpt-6.3-astra`), so a new version keeps its tier without a code change.
fn tier(model: &str) -> Tier {
    match model {
        "fable" => Tier::Top,
        "sonnet" | "haiku" => Tier::Low,
        m if m.ends_with("-astra") => Tier::Top,
        m if m.ends_with("-luna") => Tier::Low,
        _ => Tier::Mid,
    }
}

pub fn chain(chosen: &Value) -> Vec<Value> {
    let run = |kind, model, effort| json!({"kind":kind,"model":model,"effort":effort});
    let mut result = vec![chosen.clone()];
    let model = chosen["model"].as_str().unwrap_or("");
    match chosen["kind"].as_str() {
        Some("github_codex") => {
            result.push(run("codex", "gpt-6-sol", "medium"));
            result.push(run("claude", "opus", "high"));
        }
        Some("codex") => result.push(match tier(model) {
            Tier::Top => run("claude", "fable", "xhigh"),
            Tier::Low => run("claude", "sonnet", "high"),
            Tier::Mid => run("claude", "opus", "high"),
        }),
        Some("claude") => result.push(match tier(model) {
            Tier::Top => run("codex", "gpt-6-astra", "high"),
            Tier::Low => run("codex", "gpt-6-luna", "high"),
            Tier::Mid => run("codex", "gpt-6-sol", "medium"),
        }),
        Some("agy") => result.push(run("claude", "opus", "high")),
        Some("paired") => match chosen["provider"].as_str() {
            Some("local") => {
                // Local agents have no headless review run; fall back to the
                // standard two-provider chain.
                result.push(run("codex", "gpt-6-sol", "medium"));
                result.push(run("claude", "opus", "high"));
            }
            provider => {
                // A run of the same model takes over, then that run's own fallback.
                result.extend(chain(&run(
                    provider.unwrap_or("codex"),
                    model,
                    chosen["effort"].as_str().unwrap_or(""),
                )));
            }
        },
        _ => {}
    }
    result
}

pub fn label(step: &Value) -> String {
    match step["kind"].as_str() {
        Some("github_codex") => "GitHub Codex".into(),
        Some("paired") => {
            let provider = match step["provider"].as_str() {
                Some("claude") => "Claude",
                Some("agy") => "Agy",
                Some("local") => "Local",
                _ => "Codex",
            };
            let model = step["model"].as_str().unwrap_or("?");
            match step["effort"].as_str().filter(|e| !e.is_empty()) {
                Some(effort) => format!("Paired {provider} reviewer ({model}, {effort})"),
                None => format!("Paired {provider} reviewer ({model})"),
            }
        }
        kind => format!(
            "{} run ({}, {})",
            match kind {
                Some("codex") => "Codex",
                Some("agy") => "Agy",
                _ => "Claude",
            },
            step["model"].as_str().unwrap_or("?"),
            step["effort"].as_str().unwrap_or("?")
        ),
    }
}

pub fn meter(db: &Path, provider: &str) -> Result<Option<f64>> {
    if provider == "local" || !db.exists() {
        return Ok(None);
    }
    let c = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    // Choose the account from its latest observation across all windows,
    // then that account's weekly sample. A different account's older weekly
    // sample must not make us skip the account in use now.
    let window = match provider {
        "codex" => "codex_10080",
        "agy" => "agy_gemini_weekly",
        _ => "weekly_all",
    };
    let value=c.query_row("SELECT percent FROM burn_samples WHERE window_kind=?1 AND account_key=(SELECT account_key FROM accounts WHERE provider=?2 ORDER BY last_seen DESC,account_key LIMIT 1) ORDER BY observed_at DESC,id DESC LIMIT 1",rusqlite::params![window,provider],|r| r.get(0)).optional();
    match value {
        Ok(v) => Ok(v),
        Err(rusqlite::Error::SqliteFailure(_, Some(e))) if e.contains("no such table") => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The active Codex account's weekly reset, using the same sample as Analytics.
/// This is separate from the review channel's two-hour retry timer.
pub fn codex_weekly_reset(db: &Path) -> Result<Option<String>> {
    if !db.exists() {
        return Ok(None);
    }
    let c = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let value = c
        .query_row(
            "SELECT resets_at FROM burn_samples WHERE window_kind='codex_10080'
         AND window_scope IS NULL
         AND account_key=(SELECT account_key FROM accounts WHERE provider='codex'
           ORDER BY last_seen DESC,account_key LIMIT 1)
         ORDER BY observed_at DESC,id DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional();
    match value {
        Ok(v) => Ok(v),
        Err(rusqlite::Error::SqliteFailure(_, Some(e))) if e.contains("no such table") => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn should_skip(percent: Option<f64>, limit: i64) -> bool {
    limit < 100 && percent.is_some_and(|p| p >= limit as f64)
}

/// B4's check 2: the first reason a submitted review is not valid.
pub fn submission_problem(v: &Value) -> Option<&'static str> {
    if !v.is_object() {
        Some("the review must be a JSON object")
    } else if !v["findings"].is_array() {
        Some("findings must be an array")
    } else if v["overall_correctness"]
        .as_str()
        .is_none_or(|s| s.trim().is_empty())
    {
        Some("overall_correctness must be a non-empty string")
    } else {
        None
    }
}

/// `1 P1 · 2 P2`, or `0 findings`, as on the posted review's Findings line.
pub fn counts_text(counts: &Value) -> String {
    let parts: Vec<String> = ["p0", "p1", "p2", "p3", "unrated"]
        .iter()
        .filter_map(|key| {
            let n = counts[*key].as_i64().unwrap_or(0);
            (n > 0).then(|| {
                if *key == "unrated" {
                    format!("{n} unrated")
                } else {
                    format!("{n} {}", key.to_uppercase())
                }
            })
        })
        .collect();
    if parts.is_empty() {
        "0 findings".into()
    } else {
        parts.join(" · ")
    }
}

pub fn valid_output(v: &Value) -> bool {
    v["findings"].is_array()
        && v["overall_correctness"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
}

/// The actual review event is in the rollout, not the exec assistant message.
pub fn rollout_output(text: &str) -> Option<Value> {
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|v| {
            let payload = &v["payload"];
            if payload["type"] == "exited_review_mode" {
                Some(payload["review_output"].clone())
            } else if payload["type"] == "item_completed"
                && payload["item"]["type"] == "ExitedReviewMode"
            {
                Some(payload["item"]["review_output"].clone())
            } else {
                None
            }
        })
        .next_back()
        .filter(valid_output)
}

pub fn codex_output(events: &str, sessions: &Path) -> Result<Value> {
    let thread = events
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["type"] == "thread.started")
        .and_then(|v| v["thread_id"].as_str().map(str::to_owned))
        .context("no thread.started event")?;
    anyhow::ensure!(
        !thread.is_empty()
            && thread
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-'),
        "invalid review thread id"
    );
    fn find(dir: &Path, suffix: &str) -> Result<Option<String>> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                if let Some(v) = find(&entry.path(), suffix)? {
                    return Ok(Some(v));
                }
            } else if entry.file_name().to_string_lossy().ends_with(suffix) {
                return Ok(Some(std::fs::read_to_string(entry.path())?));
            }
        }
        Ok(None)
    }
    let text = find(sessions, &format!("{thread}.jsonl"))?.context("review rollout missing")?;
    rollout_output(&text).context("no valid exited_review_mode output")
}

pub fn claude_output(text: &str) -> Result<Value> {
    let v: Value = serde_json::from_str(text)?;
    anyhow::ensure!(v["is_error"] != true, "Claude reported an error");
    let output = v.get("structured_output").context("no structured output")?;
    anyhow::ensure!(valid_output(output), "invalid review output");
    Ok(output.clone())
}

pub fn agy_output(text: &str) -> Result<Value> {
    let v: Value = serde_json::from_str(text)?;
    anyhow::ensure!(v["is_error"] != true, "Agy reported an error");
    if let Some(status) = v["status"].as_str() {
        anyhow::ensure!(
            status.eq_ignore_ascii_case("SUCCESS"),
            "Agy reported status {status}"
        );
    }
    if let Some(error) = v["error"].as_str().filter(|s| !s.trim().is_empty()) {
        anyhow::bail!("Agy reported an error: {error}");
    }
    let output = v.get("structured_output").context("no structured output")?;
    anyhow::ensure!(valid_output(output), "invalid review output");
    Ok(output.clone())
}

pub fn counts(output: &Value) -> Value {
    let mut c =
        json!({"p0":0,"p1":0,"p2":0,"p3":0,"unrated":0,"verdict":output["overall_correctness"]});
    for f in output["findings"].as_array().into_iter().flatten() {
        let key = match f["priority"].as_i64() {
            Some(0) => "p0",
            Some(1) => "p1",
            Some(2) => "p2",
            Some(3) => "p3",
            _ => "unrated",
        };
        c[key] = json!(c[key].as_i64().unwrap_or(0) + 1);
    }
    c
}

fn relative_path<'a>(checkout: &Path, path: &'a str) -> Option<&'a Path> {
    let p = Path::new(path);
    if !p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    let rel = p.strip_prefix(checkout).ok()?;
    // Check symlinks as well as lexical containment, when the file exists.
    if let Ok(real) = p.canonicalize() {
        if !real.starts_with(checkout.canonicalize().ok()?) {
            return None;
        }
    }
    Some(rel)
}

/// New-side hunk ranges include context, as GitHub line comments do.
pub fn diff_ranges(diff: &str) -> Vec<(i64, i64)> {
    diff.lines()
        .filter(|l| l.starts_with("@@ "))
        .filter_map(|line| {
            let range = line.split_whitespace().nth(2)?.strip_prefix('+')?;
            let mut parts = range.split(',');
            let start = parts.next()?.parse::<i64>().ok()?;
            let count = parts.next().unwrap_or("1").parse::<i64>().ok()?;
            (count > 0).then_some((start, start + count - 1))
        })
        .collect()
}

pub fn payload(
    request: &crate::queue::CodexReviewRequestRegistration,
    checkout: &Path,
    output: &Value,
    diffs: &std::collections::BTreeMap<String, String>,
    inline: bool,
) -> Value {
    let summary = counts_text(&counts(output));
    let sha = request.requested_head_sha.as_deref().unwrap_or("");
    let steps: Vec<Value> =
        serde_json::from_str(request.chain_json.as_deref().unwrap_or("[]")).unwrap_or_default();
    let fallback = if request.step_index > 0 {
        steps
            .first()
            .map(|s| format!(", fallback from {}", label(s)))
            .unwrap_or_default()
    } else {
        String::new()
    };
    let mut body=format!("<!-- sm-review-request:{} -->\n**sm review** · {} · round {} · {}{}\n\n**Reviewed commit:** `{}` · **Findings:** {} · **Verdict:** {}\n\n{}",request.id,request.reviewer_label.as_deref().unwrap_or("Review run"),request.round,request.policy_source.as_deref().unwrap_or("default"),fallback,&sha[..sha.len().min(10)],summary,output["overall_correctness"].as_str().unwrap_or(""),output["overall_explanation"].as_str().unwrap_or(""));
    let mut comments = Vec::new();
    let mut unplaced = Vec::new();
    for f in output["findings"].as_array().into_iter().flatten() {
        let priority = f["priority"].as_i64().filter(|p| (0..=3).contains(p));
        let mut title = f["title"].as_str().unwrap_or("Finding");
        if title.starts_with("[P") {
            if let Some((_, rest)) = title.split_once(']') {
                title = rest.trim_start();
            }
        }
        let tag = priority.map(|p| format!("[P{p}] ")).unwrap_or_default();
        let content = format!("**{tag}{title}**\n\n{}", f["body"].as_str().unwrap_or(""));
        let path = f["code_location"]["absolute_file_path"]
            .as_str()
            .unwrap_or("");
        let start = f["code_location"]["line_range"]["start"]
            .as_i64()
            .unwrap_or(0);
        let end = f["code_location"]["line_range"]["end"]
            .as_i64()
            .unwrap_or(0);
        let relative = relative_path(checkout, path).and_then(Path::to_str);
        let valid_priority = f["priority"].is_null() || priority.is_some();
        let on_hunk = relative
            .and_then(|p| diffs.get(p))
            .is_some_and(|d| diff_ranges(d).iter().any(|(a, b)| start >= *a && end <= *b));
        if inline && valid_priority && start >= 1 && start <= end && on_hunk {
            let mut comment = json!({"path":relative,"side":"RIGHT","line":end,"body":content});
            if start < end {
                comment["start_line"] = json!(start);
                comment["start_side"] = json!("RIGHT");
            }
            comments.push(comment);
        } else {
            unplaced.push(format!(
                "#### {tag}{title}\n`{path}:{start}-{end}`\n\n{}",
                f["body"].as_str().unwrap_or("")
            ));
        }
    }
    if !unplaced.is_empty() {
        body.push_str("\n\n### Findings not on a changed line\n\n");
        body.push_str(&unplaced.join("\n\n"));
    }
    json!({"commit_id":sha,"event":"COMMENT","body":body,"comments":comments})
}

/// GitHub rejects some valid diff anchors; preserve every finding in one body.
/// Other failures are retried by the durable watcher after checking its marker.
pub fn post_with_body_fallback(
    inline: &Value,
    body: &Value,
    mut post: impl FnMut(&Value) -> Result<Value>,
) -> Result<Value> {
    match post(inline) {
        Err(e) if e.to_string().contains("HTTP 422") => post(body),
        result => result,
    }
}

/// Queue jobs start from an empty environment. Carry only tool lookup,
/// identity, locale and provider config roots; never the author's session,
/// nesting guard, GitHub token or unrelated service credentials.
pub fn environment(
    vars: impl IntoIterator<Item = (String, String)>,
) -> std::collections::BTreeMap<String, String> {
    const KEYS: &[&str] = &[
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "TMPDIR",
        "TERM",
        "LANG",
        "CODEX_HOME",
        "CLAUDE_CONFIG_DIR",
    ];
    vars.into_iter()
        .filter(|(k, v)| !v.is_empty() && (KEYS.contains(&k.as_str()) || k.starts_with("LC_")))
        .collect()
}

pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}
pub fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// GitHub text as a reviewer needs it: without HTML comments, `<details>`
/// blocks (Codex's "About Codex in GitHub" footer), priority badge images
/// and Codex's "Useful?" line.
pub fn clean_github_text(text: &str) -> String {
    use regex::Regex;
    use std::sync::LazyLock;
    static COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<!--.*?-->").unwrap());
    static BADGE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"<sub><sub>!\[(P\d) Badge\]\([^)]*\)</sub></sub>\s*").unwrap()
    });
    static TAG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)<(/?)details\b[^>]*>").unwrap());
    static BLANKS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n[ \t]*(\n[ \t]*)+").unwrap());
    // Codex writes a no-break space before the slash.
    static USEFUL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)^Useful\? React with .*$").unwrap());
    let text = COMMENT.replace_all(text, "");
    let mut kept = String::new();
    let mut depth = 0usize;
    let mut at = 0;
    for tag in TAG.captures_iter(&text) {
        let whole = tag.get(0).unwrap();
        if depth == 0 {
            kept.push_str(&text[at..whole.start()]);
        }
        depth = if tag[1].is_empty() {
            depth + 1
        } else {
            depth.saturating_sub(1)
        };
        at = whole.end();
    }
    if depth == 0 {
        kept.push_str(&text[at..]);
    }
    let kept = BADGE.replace_all(&kept, "[$1] ");
    let kept = USEFUL.replace_all(&kept, "");
    BLANKS
        .replace_all(kept.trim(), "\n\n")
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
}

/// E1's "Earlier reviews" block: each review by a reviewer (GitHub Codex or
/// sm), newest first, with its line findings, the replies to each finding,
/// and the PR comments posted before the next review. Requests for a review
/// (`@codex review`) and comments by Codex itself are left out.
pub fn earlier_reviews(
    reviews: &[Value],
    lines: &[Value],
    replies: &[Value],
    by_reviewer: impl Fn(&Value) -> bool,
    limit: usize,
) -> String {
    let mut ours: Vec<&Value> = reviews
        .iter()
        .filter(|rev| {
            by_reviewer(rev)
                || rev["body"]
                    .as_str()
                    .unwrap_or("")
                    .contains("<!-- sm-review-request:")
        })
        .collect();
    ours.sort_by(|a, b| a["submitted_at"].as_str().cmp(&b["submitted_at"].as_str()));
    let text = |v: &Value| clean_github_text(v["body"].as_str().unwrap_or(""));
    let login = |v: &Value| v["user"]["login"].as_str().unwrap_or("").to_owned();
    let mut blocks = Vec::new();
    for (i, rev) in ours.iter().enumerate() {
        let mut block = format!("\n{}\n", rev["html_url"].as_str().unwrap_or(""));
        let body = text(rev);
        if !body.is_empty() {
            block.push_str(&body);
            block.push('\n');
        }
        for line in lines
            .iter()
            .filter(|l| l["pull_request_review_id"] == rev["id"] && l["in_reply_to_id"].is_null())
        {
            let at = match (line["line"].as_i64(), line["original_line"].as_i64()) {
                (Some(n), _) => format!(":{n}"),
                (None, Some(n)) => format!(":{n} (outdated)"),
                _ => String::new(),
            };
            block.push_str(&format!(
                "{}{at} {}\n",
                line["path"].as_str().unwrap_or(""),
                text(line)
            ));
            for reply in lines.iter().filter(|r| r["in_reply_to_id"] == line["id"]) {
                block.push_str(&format!("  reply from {}: {}\n", login(reply), text(reply)));
            }
        }
        let from = rev["submitted_at"].as_str();
        let until = ours
            .get(i + 1)
            .and_then(|next| next["submitted_at"].as_str());
        for reply in replies {
            let at = reply["created_at"].as_str();
            let body = text(reply);
            if at < from
                || until.is_some_and(|u| at >= Some(u))
                || by_reviewer(reply)
                || body.is_empty()
                || body.starts_with("@codex review")
            {
                continue;
            }
            block.push_str(&format!("{}: {body}\n", login(reply)));
        }
        blocks.push(block);
    }
    let mut out = String::new();
    for block in blocks.iter().rev() {
        out.push_str(block);
        if out.chars().count() >= limit {
            break;
        }
    }
    cut(&out, limit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::{CreateCodexReviewRequest, RetainedQueueStore};

    const CODEX_REVIEW: &str = "<!-- codex-review-receipt:v1 -->\n\n\n### 💡 Codex Review\n\nHere are some automated review suggestions for this pull request.\n\n**Reviewed commit:** `abc1234567`\n    \n\n<details> <summary>ℹ️ About Codex in GitHub</summary>\n<br/>\n\n[Your team has set up Codex](https://example.com). Reviews are triggered when you\n- Comment \"@codex review\".\n\n</details>";
    const CODEX_FINDING: &str = "**<sub><sub>![P2 Badge](https://img.shields.io/badge/P2-yellow?style=flat)</sub></sub>  Check the bound**\n\nThe index can pass the end.\n\nUseful? React with 👍\u{a0}/ 👎.\n\n<!-- codex-code-review-finding:v1 -->";

    #[test]
    fn clean_github_text_drops_codex_boilerplate() {
        assert_eq!(
            clean_github_text(CODEX_REVIEW),
            "### 💡 Codex Review\n\nHere are some automated review suggestions for this pull request.\n\n**Reviewed commit:** `abc1234567`"
        );
        assert_eq!(
            clean_github_text(CODEX_FINDING),
            "**[P2] Check the bound**\n\nThe index can pass the end."
        );
        // Nested blocks go whole; text after them stays.
        assert_eq!(
            clean_github_text("a\n<details><summary>x</summary><details>y</details>z</details>\nb"),
            "a\n\nb"
        );
    }

    #[test]
    fn earlier_reviews_places_each_reply_once_and_skips_requests() {
        let user = |login: &str| json!({"login": login});
        let reviews = vec![
            json!({"id": 1, "user": user("chatgpt-codex-connector[bot]"), "submitted_at": "2026-12-01T10:00:00Z", "html_url": "u1", "body": CODEX_REVIEW}),
            json!({"id": 2, "user": user("author"), "submitted_at": "2026-12-01T10:30:00Z", "html_url": "inline-reply", "body": ""}),
            json!({"id": 3, "user": user("chatgpt-codex-connector[bot]"), "submitted_at": "2026-12-01T11:00:00Z", "html_url": "u3", "body": CODEX_REVIEW}),
        ];
        let lines = vec![
            json!({"id": 10, "pull_request_review_id": 1, "in_reply_to_id": null, "path": "src/a.rs", "line": null, "original_line": 117, "user": user("chatgpt-codex-connector[bot]"), "body": CODEX_FINDING}),
            json!({"id": 11, "pull_request_review_id": 2, "in_reply_to_id": 10, "path": "src/a.rs", "line": null, "original_line": 117, "user": user("author"), "body": "Fixed in the next commit."}),
            json!({"id": 12, "pull_request_review_id": 3, "in_reply_to_id": null, "path": "src/b.rs", "line": 4, "original_line": 4, "user": user("chatgpt-codex-connector[bot]"), "body": "Second finding."}),
        ];
        let replies = vec![
            json!({"user": user("author"), "created_at": "2026-12-01T09:00:00Z", "body": "@codex review"}),
            json!({"user": user("author"), "created_at": "2026-12-01T10:40:00Z", "body": "Round 1 answered."}),
            json!({"user": user("author"), "created_at": "2026-12-01T10:41:00Z", "body": "@codex review\n\nSteer: look at a.rs"}),
            json!({"user": user("chatgpt-codex-connector[bot]"), "created_at": "2026-12-01T11:00:05Z", "body": "<details>summary</details>"}),
            json!({"user": user("author"), "created_at": "2026-12-01T11:10:00Z", "body": "Round 2 answered."}),
        ];
        let is_codex = |v: &Value| v["user"]["login"].as_str().unwrap_or("").contains("codex");
        let summary = "### 💡 Codex Review\n\nHere are some automated review suggestions for this pull request.\n\n**Reviewed commit:** `abc1234567`";
        assert_eq!(
            earlier_reviews(&reviews, &lines, &replies, is_codex, 20000),
            format!(
                "\nu3\n{summary}\nsrc/b.rs:4 Second finding.\nauthor: Round 2 answered.\n\nu1\n{summary}\nsrc/a.rs:117 (outdated) **[P2] Check the bound**\n\nThe index can pass the end.\n  reply from author: Fixed in the next commit.\nauthor: Round 1 answered.\n"
            )
        );
        // The newest review comes first, so a cut keeps it.
        assert!(earlier_reviews(&reviews, &lines, &replies, is_codex, 30).starts_with("\nu3\n"));
        assert_eq!(earlier_reviews(&[], &lines, &replies, is_codex, 20000), "");
    }

    fn request() -> (
        scratch::Scratch,
        crate::queue::CodexReviewRequestRegistration,
    ) {
        let dir = scratch::Scratch::new();
        let r = RetainedQueueStore::create_codex_review_request_in_path(
            &dir.0.join("messages.db"),
            CreateCodexReviewRequest {
                repo: "example/repo".into(),
                pr_number: 7,
                requester_session_id: Some("author".into()),
                notify_session_id: "author".into(),
                steer: None,
                requested_head_sha: "0123456789012345678901234567890123456789".into(),
                latest_request_comment_id: None,
                latest_request_comment_url: None,
                latest_request_posted_at: "2026-09-30T12:00:00Z".into(),
                poll_interval_seconds: 30,
                retry_interval_seconds: 120,
            },
        )
        .unwrap();
        (dir, r)
    }
    mod scratch {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        pub struct Scratch(pub std::path::PathBuf);
        impl Scratch {
            pub fn new() -> Self {
                let p = std::env::temp_dir().join(format!(
                    "sm-review-{}-{}-{}",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_nanos(),
                    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                ));
                std::fs::create_dir_all(&p).unwrap();
                Self(p)
            }
        }
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }
    #[test]
    fn provider_environment_keeps_auth_roots_without_agent_or_github_credentials() {
        let env = environment(
            [
                ("PATH", "/tools/bin"),
                ("HOME", "/home/owner"),
                ("CODEX_HOME", "/home/owner/.codex"),
                ("GH_TOKEN", "secret"),
                ("CLAUDECODE", "nested"),
                ("CLAUDE_SESSION_MANAGER_ID", "author"),
            ]
            .map(|(k, v)| (k.into(), v.into())),
        );
        assert_eq!(env.len(), 3);
        assert_eq!(env["PATH"], "/tools/bin");
        assert_eq!(env["HOME"], "/home/owner");
    }

    #[test]
    fn fallback_preserves_tier_and_never_loops() {
        for (kind, model, want) in [
            ("codex", "gpt-6-astra", "fable"),
            ("codex", "gpt-6-luna", "sonnet"),
            ("codex", "new-model", "opus"),
            // A newer version keeps its tier from the name (#2674).
            ("codex", "gpt-6.3-astra", "fable"),
            ("codex", "gpt-6.2-sol", "opus"),
            ("codex", "gpt-6.3-luna", "sonnet"),
            ("claude", "fable", "gpt-6-astra"),
            ("claude", "haiku", "gpt-6-luna"),
            ("claude", "opus[1m]", "gpt-6-sol"),
        ] {
            let c = chain(&json!({"kind":kind,"model":model,"effort":"high"}));
            assert_eq!(c.len(), 2);
            assert_eq!(c[1]["model"], want);
        }
        assert_eq!(chain(&json!({"kind":"github_codex"})).len(), 3);
        assert!(!should_skip(Some(100.0), 100));
        assert!(!should_skip(None, 95));
        assert!(should_skip(Some(95.0), 95));
    }

    #[test]
    fn shape_check_takes_any_codex_model_name_and_only_known_claude_models() {
        let codex = |model: &str| json!({"kind":"codex","model":model,"effort":"high"});
        assert_eq!(validate_reviewer(&codex("gpt-6.3-astra")), Ok(()));
        for bad in ["", "gpt 6", "gpt-6;rm"] {
            assert!(validate_reviewer(&codex(bad)).is_err(), "{bad}");
        }
        let claude = json!({"kind":"claude","model":"gpt-6-sol","effort":"high"});
        assert_eq!(
            validate_reviewer(&claude),
            Err("reviews.reviewer.model is not supported for this provider".into())
        );
        let paired =
            json!({"kind":"paired","provider":"codex","model":"gpt-6.3-astra","effort":"high"});
        assert_eq!(codex_model(&paired), Some("gpt-6.3-astra"));
        assert_eq!(codex_model(&codex("gpt-6-sol")), Some("gpt-6-sol"));
        let claude_paired =
            json!({"kind":"paired","provider":"claude","model":"fable","effort":"high"});
        assert_eq!(codex_model(&claude_paired), None);
        assert_eq!(codex_model(&json!({"kind":"github_codex"})), None);
    }

    #[test]
    fn submissions_name_their_first_problem_and_counts_read_like_the_review() {
        assert_eq!(
            submission_problem(&json!([])),
            Some("the review must be a JSON object")
        );
        assert_eq!(
            submission_problem(&json!({"overall_correctness":"patch is correct"})),
            Some("findings must be an array")
        );
        assert_eq!(
            submission_problem(&json!({"findings":[],"overall_correctness":" "})),
            Some("overall_correctness must be a non-empty string")
        );
        assert_eq!(
            submission_problem(&json!({"findings":[],"overall_correctness":"patch is correct"})),
            None
        );
        let output = json!({"findings":[{"priority":1},{"priority":2},{"priority":2},{"priority":null}],
            "overall_correctness":"patch is incorrect"});
        assert_eq!(counts_text(&counts(&output)), "1 P1 · 2 P2 · 1 unrated");
        assert_eq!(
            counts_text(&counts(&json!({"findings":[],"overall_correctness":"ok"}))),
            "0 findings"
        );
        let paired = json!({"kind":"paired","provider":"claude","model":"sonnet","effort":"high"});
        assert_eq!(label(&paired), "Paired Claude reviewer (sonnet, high)");
        let c = chain(&paired);
        assert_eq!(
            c[1],
            json!({"kind":"claude","model":"sonnet","effort":"high"})
        );
        assert_eq!(c[2]["model"], "gpt-6-luna");
    }

    #[test]
    fn weekly_reset_uses_latest_accounts_latest_week_not_the_retry_clock() {
        let dir = scratch::Scratch::new();
        let db = dir.0.join("usage.db");
        assert_eq!(codex_weekly_reset(&db).unwrap(), None);
        let c = Connection::open(&db).unwrap();
        c.execute_batch("CREATE TABLE accounts(account_key TEXT,provider TEXT,last_seen TEXT);
          INSERT INTO accounts VALUES('old','codex','2026-09-29'),('new','codex','2026-09-30');
          CREATE TABLE burn_samples(id INTEGER PRIMARY KEY,account_key TEXT,window_kind TEXT,window_scope TEXT,resets_at TEXT,observed_at TEXT);
          INSERT INTO burn_samples VALUES(1,'old','codex_10080',NULL,'2026-10-03T00:00:00Z','2026-09-29'),
          (2,'new','codex_300',NULL,'2026-10-01T02:00:00Z','2026-09-30');").unwrap();
        assert_eq!(codex_weekly_reset(&db).unwrap(), None);
        c.execute_batch("INSERT INTO burn_samples VALUES(3,'new','codex_10080',NULL,'2026-10-07T00:00:00Z','2026-10-01');").unwrap();
        assert_eq!(
            codex_weekly_reset(&db).unwrap().as_deref(),
            Some("2026-10-07T00:00:00Z")
        );
    }

    #[test]
    fn newest_account_does_not_inherit_previous_accounts_meter() {
        let dir = scratch::Scratch::new();
        let db = dir.0.join("usage.db");
        let c = Connection::open(&db).unwrap();
        c.execute_batch("CREATE TABLE accounts(account_key TEXT,provider TEXT,last_seen TEXT); INSERT INTO accounts VALUES('codex:old','codex','2026-09-29'),('codex:new','codex','2026-09-30'); CREATE TABLE burn_samples(id INTEGER PRIMARY KEY,account_key TEXT,window_kind TEXT,percent REAL,observed_at TEXT);INSERT INTO burn_samples VALUES(1,'codex:old','codex_10080',99,'2026-09-29'),(2,'codex:new','codex_300',20,'2026-09-30');").unwrap();
        assert_eq!(meter(&db, "codex").unwrap(), None);
        c.execute(
            "INSERT INTO burn_samples VALUES(3,'codex:new','codex_10080',42,'2026-09-30')",
            [],
        )
        .unwrap();
        assert_eq!(meter(&db, "codex").unwrap(), Some(42.0));
    }
    #[test]
    fn fallback_transaction_only_wakes_after_exhaustion() {
        let (dir, r) = request();
        let db = dir.0.join("messages.db");
        RetainedQueueStore::initialize_review_chain(
            &db,
            &r.id,
            &chain(&json!({"kind":"github_codex"})),
            "default",
        )
        .unwrap();
        for index in 0..3 {
            let finished = RetainedQueueStore::finish_github_review_step_in_path(
                &db,
                &r.id,
                "failed: no review output",
                "2026-09-30T12:01:00Z",
                "no reviewer",
            )
            .unwrap();
            assert_eq!(finished.is_some(), index == 2);
            let row = RetainedQueueStore::get_codex_review_request_from_path(&db, &r.id)
                .unwrap()
                .unwrap();
            let log: Vec<Value> =
                serde_json::from_str(row.steps_log_json.as_deref().unwrap()).unwrap();
            assert_eq!(log.len(), index + 1);
            assert_eq!(row.is_active, index != 2);
        }
        let c = Connection::open(db).unwrap();
        assert_eq!(
            c.query_row(
                "SELECT count(*) FROM message_queue WHERE text='no reviewer'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }
    #[test]
    fn findings_outside_checkout_or_hunks_stay_in_body() {
        let (_dir, r) = request();
        let finding = |path, priority, start, end| json!({"title":"[P0] Fix the bound","body":"Missing bound can panic.","priority":priority,"code_location":{"absolute_file_path":path,"line_range":{"start":start,"end":end}}});
        let output = json!({"findings":[finding("/checkout/src.rs",json!(1),12,13),finding("/checkout/../secret",json!(2),12,12),finding("/elsewhere/src.rs",json!(0),12,12),finding("/checkout/src.rs",json!(8),12,12),finding("/checkout/src.rs",Value::Null,0,4),finding("/checkout/src.rs",json!(3),30,31)],"overall_correctness":"patch is incorrect","overall_explanation":"Bounds missing"});
        let diffs = std::collections::BTreeMap::from([(
            "src.rs".into(),
            "@@ -10,5 +10,5 @@\n context\n-old\n+new\n".into(),
        )]);
        let p = payload(&r, Path::new("/checkout"), &output, &diffs, true);
        assert_eq!(p["event"], "COMMENT");
        assert_eq!(p["comments"].as_array().unwrap().len(), 1);
        assert_eq!(p["comments"][0]["line"], 13);
        assert_eq!(p["comments"][0]["start_line"], 12);
        assert!(p["comments"][0]["body"]
            .as_str()
            .unwrap()
            .starts_with("**[P1]"));
        assert!(p["body"].as_str().unwrap().contains("/elsewhere/src.rs"));
        let all_body = payload(&r, Path::new("/checkout"), &output, &diffs, false);
        assert!(all_body["comments"].as_array().unwrap().is_empty());
        assert!(all_body["body"]
            .as_str()
            .unwrap()
            .contains("/checkout/src.rs:12-13"));
    }
    #[test]
    fn github_422_retries_with_every_finding_in_the_body() {
        let inline = json!({"comments":[{"body":"finding"}],"body":"summary"});
        let body = json!({"comments":[],"body":"summary and finding"});
        let mut seen = Vec::new();
        let posted = post_with_body_fallback(&inline, &body, |value| {
            seen.push(value.clone());
            if seen.len() == 1 {
                anyhow::bail!("gh: Validation Failed (HTTP 422)")
            }
            Ok(json!({"id":99}))
        })
        .unwrap();
        assert_eq!(posted["id"], 99);
        assert_eq!(seen, vec![inline.clone(), body.clone()]);
        let mut attempts = 0;
        assert!(post_with_body_fallback(&inline, &body, |_| {
            attempts += 1;
            anyhow::bail!("HTTP 503")
        })
        .is_err());
        assert_eq!(attempts, 1);
    }

    #[test]
    fn recorded_native_provider_outputs_produce_inline_reviews() {
        let codex = rollout_output(include_str!("fixtures/codex-rollout.jsonl")).unwrap();
        let claude = claude_output(include_str!("fixtures/claude-result.json")).unwrap();
        let agy = agy_output(include_str!("fixtures/agy-result.json")).unwrap();
        let (_dir, r) = request();
        let diffs = std::collections::BTreeMap::from([(
            "review_smoke_1777.py".into(),
            "@@ -0,0 +1,5 @@\n".into(),
        )]);
        for output in [codex, claude, agy] {
            let p = payload(&r, Path::new("/fixture/checkout"), &output, &diffs, true);
            assert_eq!(p["comments"].as_array().unwrap().len(), 1);
            assert_eq!(p["comments"][0]["path"], "review_smoke_1777.py");
            assert_eq!(p["comments"][0]["line"], 5);
            assert!(p["body"].as_str().unwrap().contains("patch is incorrect"));
        }
    }

    #[test]
    fn agy_output_rejects_errors_missing_structured_output_and_malformed_json() {
        let valid = json!({"findings":[],"overall_correctness":"patch is correct"});
        assert_eq!(
            agy_output(&json!({"status":"SUCCESS","structured_output":valid}).to_string()).unwrap(),
            valid
        );
        assert!(agy_output(
            &json!({"status":"ERROR","error":"empty prompt","structured_output":valid}).to_string()
        )
        .is_err());
        assert!(agy_output(
            &json!({"status":"SUCCESS","is_error":true,"structured_output":valid}).to_string()
        )
        .is_err());
        assert!(agy_output(
            &json!({"status":"SUCCESS","error":"rate limited","structured_output":valid})
                .to_string()
        )
        .is_err());
        assert!(agy_output(
            &json!({"status":"SUCCESS","response":"","denied_actions":[{"action":"command"}]})
                .to_string()
        )
        .is_err());
        assert!(agy_output(
            &json!({"status":"SUCCESS","structured_output":{"findings":[],"overall_correctness":" "}})
                .to_string()
        )
        .is_err());
        assert!(agy_output("not-json{").is_err());
    }

    #[test]
    fn agy_reviewer_validation_fallback_chain_labels_and_meter() {
        for effort in ["low", "medium", "high", "xhigh", "max"] {
            let v = json!({"kind":"agy","model":"gemini-4-neon-high","effort":effort});
            assert_eq!(validate_reviewer(&v), Ok(()), "{effort}");
        }
        for bad_model in ["", "gemini 4", "gemini;rm", &"a".repeat(65)] {
            let v = json!({"kind":"agy","model":bad_model,"effort":"high"});
            assert!(validate_reviewer(&v).is_err(), "{bad_model}");
        }
        assert!(validate_reviewer(
            &json!({"kind":"agy","model":"gemini-4-neon-high","effort":"extreme"})
        )
        .is_err());
        assert!(validate_reviewer(
            &json!({"kind":"agy","model":"gemini-4-neon-high","effort":"high","extra":1})
        )
        .is_err());

        let agy_run = json!({"kind":"agy","model":"gemini-4-neon-high","effort":"high"});
        let agy_paired =
            json!({"kind":"paired","provider":"agy","model":"gemini-4-neon-high","effort":"high"});
        assert_eq!(agy_model(&agy_run), Some("gemini-4-neon-high"));
        assert_eq!(agy_model(&agy_paired), Some("gemini-4-neon-high"));
        assert_eq!(
            agy_model(&json!({"kind":"codex","model":"gpt-6-sol","effort":"medium"})),
            None
        );
        assert_eq!(
            agy_model(&json!({"kind":"paired","provider":"claude","model":"opus","effort":"high"})),
            None
        );
        assert_eq!(label(&agy_run), "Agy run (gemini-4-neon-high, high)");
        assert_eq!(
            label(&agy_paired),
            "Paired Agy reviewer (gemini-4-neon-high, high)"
        );

        // Opt-in fallback chain: [chosen_agy, claude(opus, high)].
        let agy_chain = chain(&agy_run);
        assert_eq!(
            agy_chain,
            vec![
                agy_run.clone(),
                json!({"kind":"claude","model":"opus","effort":"high"}),
            ]
        );
        let paired_chain = chain(&agy_paired);
        assert_eq!(
            paired_chain,
            vec![
                agy_paired,
                agy_run,
                json!({"kind":"claude","model":"opus","effort":"high"}),
            ]
        );
        // Existing default chains never add agy.
        for chosen in [
            json!({"kind":"github_codex"}),
            json!({"kind":"codex","model":"gpt-6-sol","effort":"medium"}),
            json!({"kind":"claude","model":"opus","effort":"high"}),
        ] {
            assert!(
                chain(&chosen)
                    .iter()
                    .all(|step| step["kind"].as_str() != Some("agy")),
                "default chain for {chosen} must not include agy"
            );
        }

        // Agy meter reads agy_gemini_weekly for the latest active agy account.
        let dir = scratch::Scratch::new();
        let db = dir.0.join("usage.db");
        let c = Connection::open(&db).unwrap();
        c.execute_batch(
            "CREATE TABLE accounts(account_key TEXT,provider TEXT,last_seen TEXT);
             INSERT INTO accounts VALUES('agy:old','agy','2026-12-01'),('agy:new','agy','2026-12-06');
             CREATE TABLE burn_samples(id INTEGER PRIMARY KEY,account_key TEXT,window_kind TEXT,percent REAL,observed_at TEXT);
             INSERT INTO burn_samples VALUES(1,'agy:old','agy_gemini_weekly',99,'2026-12-01'),(2,'agy:new','agy_gemini_5h',80,'2026-12-06');",
        )
        .unwrap();
        assert_eq!(meter(&db, "agy").unwrap(), None);
        c.execute(
            "INSERT INTO burn_samples VALUES(3,'agy:new','agy_gemini_weekly',37.5,'2026-12-06')",
            [],
        )
        .unwrap();
        assert_eq!(meter(&db, "agy").unwrap(), Some(37.5));
        assert_eq!(meter(&db, "local").unwrap(), None);
    }

    #[test]
    fn local_paired_reviewer_validation_fallback_chain_and_labels() {
        let local_paired =
            json!({"kind":"paired","provider":"local","model":"deepseek-v4.1-flash-e312"});
        assert_eq!(validate_local_paired_reviewer(&local_paired), Ok(()));
        assert_eq!(local_model(&local_paired), Some("deepseek-v4.1-flash-e312"));
        assert_eq!(
            local_model(
                &json!({"kind":"paired","provider":"codex","model":"gpt-6-sol","effort":"medium"})
            ),
            None
        );
        // Non-paired local review runs are rejected.
        assert!(
            validate_reviewer(&json!({"kind":"local","model":"deepseek-v4.1-flash-e312"})).is_err()
        );
        // Effort and unknown fields are rejected for local paired reviewers.
        assert_eq!(
            validate_local_paired_reviewer(
                &json!({"kind":"paired","provider":"local","model":"deepseek-v4.1-flash-e312","effort":"high"})
            ),
            Err("reviews.reviewer.effort is not supported for this provider".into())
        );
        assert_eq!(
            validate_local_paired_reviewer(
                &json!({"kind":"paired","provider":"local","model":"deepseek-v4.1-flash-e312","effort":null})
            ),
            Err("reviews.reviewer.effort is not supported for this provider".into())
        );
        assert_eq!(
            validate_local_paired_reviewer(
                &json!({"kind":"paired","provider":"local","model":"deepseek-v4.1-flash-e312","extra":1})
            ),
            Err("reviews.reviewer has unknown fields".into())
        );
        for bad_model in ["", "-flag", "bad model", "../escape", "a;rm"] {
            assert!(
                validate_local_paired_reviewer(
                    &json!({"kind":"paired","provider":"local","model":bad_model})
                )
                .is_err(),
                "{bad_model}"
            );
        }
        assert_eq!(
            label(&local_paired),
            "Paired Local reviewer (deepseek-v4.1-flash-e312)"
        );
        // Local has no headless review run; fall back to Codex Sol then Claude Opus.
        assert_eq!(
            chain(&local_paired),
            vec![
                local_paired,
                json!({"kind":"codex","model":"gpt-6-sol","effort":"medium"}),
                json!({"kind":"claude","model":"opus","effort":"high"}),
            ]
        );
    }

    #[test]
    fn output_requires_completed_review_not_final_assistant_prose() {
        let v = json!({"findings":[],"overall_correctness":"patch is correct"});
        let events = format!(
            "{}\n{}\n{}\n",
            json!({"type":"event_msg","payload":{"type":"exited_review_mode","review_output":v}}),
            json!({"type":"event_msg","payload":{"type":"agent_message","message":"all done"}}),
            "partial-json"
        );
        assert_eq!(rollout_output(&events), Some(v.clone()));
        assert_eq!(
            claude_output(&json!({"structured_output":v,"is_error":false}).to_string()).unwrap(),
            v
        );
        assert!(
            claude_output(&json!({"structured_output":v,"is_error":true}).to_string()).is_err()
        );
        assert!(!valid_output(
            &json!({"findings":[],"overall_correctness":" "})
        ));
    }
}

//! Explicit History searches scan a small batch of stopped agents per request.
use super::*;

pub(super) fn search(
    state: &AppState,
    records: Vec<SessionRecord>,
    pattern: &regex::Regex,
) -> anyhow::Result<(Vec<SessionRecord>, BTreeMap<String, String>)> {
    let mut matches = Vec::new();
    let mut snippets = BTreeMap::new();
    for record in records.into_iter().filter(|r| is_primary_node(&r.node)) {
        let mut paths: BTreeSet<_> = state
            .session_store
            .seat_session_store
            .transcript_paths(&record.id)?
            .iter()
            .map(|p| expand_home(p))
            .collect();
        paths.extend(record.transcript_path.as_deref().map(expand_home));
        if record.provider == "codex-fork" {
            paths.extend(codex_fork_event_stream_path_for_session(state, &record));
        }
        let snippet = paths
            .iter()
            .filter(|p| p.extension().is_some_and(|e| e == "jsonl") && p.is_file())
            .filter_map(|p| fs::File::open(p).ok())
            .find_map(|file| {
                search_lines(
                    BufReader::new(file),
                    pattern,
                    record.provider_resume_id.as_deref(),
                )
            });
        if let Some(snippet) = snippet {
            snippets.insert(record.id.clone(), snippet);
            matches.push(record);
        }
    }
    Ok((matches, snippets))
}

fn search_lines(
    reader: impl BufRead,
    pattern: &regex::Regex,
    thread: Option<&str>,
) -> Option<String> {
    for line in reader.lines().map_while(Result::ok) {
        let Ok(event) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let payload = &event["payload"];
        let content = match event["type"].as_str() {
            Some("user" | "assistant") => &event["message"]["content"],
            Some("response_item")
                if payload["type"] == "message"
                    && matches!(payload["role"].as_str(), Some("user" | "assistant")) =>
            {
                &payload["content"]
            }
            Some("event_msg")
                if matches!(
                    payload["type"].as_str(),
                    Some("user_message" | "agent_message")
                ) =>
            {
                &payload["message"]
            }
            _ => {
                if !matches!(
                    event["event_type"].as_str(),
                    Some("item/completed" | "item_completed")
                ) || !event.as_object().is_some_and(|e| {
                    crate::sessions::codex_fork_event_matches_root_thread(e, thread)
                }) {
                    continue;
                }
                match payload["item"]["type"].as_str() {
                    Some("userMessage") => &payload["item"]["content"],
                    Some("agentMessage") => &payload["item"]["text"],
                    _ => continue,
                }
            }
        };
        let snippet = |text: &str| {
            let hit = pattern.find(text)?;
            let start = text[..hit.start()]
                .char_indices()
                .rev()
                .nth(59)
                .map_or(0, |(i, _)| i);
            let end = text[hit.start()..]
                .char_indices()
                .nth(180)
                .map_or(text.len(), |(i, _)| hit.start() + i);
            Some(format!(
                "{}{}{}",
                if start > 0 { "…" } else { "" },
                &text[start..end],
                if end < text.len() { "…" } else { "" }
            ))
        };
        if let Some(found) = content.as_str().and_then(snippet).or_else(|| {
            content
                .as_array()?
                .iter()
                .filter(|part| {
                    matches!(
                        part["type"].as_str(),
                        Some("text" | "input_text" | "output_text")
                    )
                })
                .filter_map(|part| part["text"].as_str())
                .find_map(snippet)
        }) {
            return Some(found);
        }
    }
    None
}

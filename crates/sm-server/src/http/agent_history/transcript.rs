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
        let mut agy_user_input = false;
        let content = match event["type"].as_str() {
            Some("user" | "assistant") => &event["message"]["content"],
            Some("USER_INPUT") => {
                agy_user_input = true;
                &event["content"]
            }
            Some("PLANNER_RESPONSE") => &event["content"],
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
            let text = if agy_user_input {
                strip_agy_user_request(text)
            } else {
                text
            };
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

fn strip_agy_user_request(text: &str) -> &str {
    const OPEN: &str = "<USER_REQUEST>";
    const CLOSE: &str = "</USER_REQUEST>";
    if let Some(start) = text.find(OPEN) {
        let after_open = &text[start + OPEN.len()..];
        if let Some(end) = after_open.find(CLOSE) {
            return after_open[..end].trim();
        }
    }
    text.trim()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_lines_matches_agy_user_input_and_planner_response_and_ignores_generic() {
        let transcript = concat!(
            "{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-06T19:18:12Z\",\"content\":\"<USER_REQUEST>\\nFix the quota rail bug\\n</USER_REQUEST>\\n<ADDITIONAL_METADATA>\\nsecret-metadata-token\\n</ADDITIONAL_METADATA>\"}\n",
            "{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"DONE\",\"created_at\":\"2026-12-06T19:18:13Z\",\"content\":\"tool-stdout-noise\"}\n",
            "{\"step_index\":2,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-06T19:18:15Z\",\"content\":\"Updated meters.js and usage_burn.rs\"}\n"
        );

        let user_hit = search_lines(
            transcript.as_bytes(),
            &regex::Regex::new("quota rail").unwrap(),
            None,
        );
        assert_eq!(user_hit.as_deref(), Some("Fix the quota rail bug"));

        let planner_hit = search_lines(
            transcript.as_bytes(),
            &regex::Regex::new("meters\\.js").unwrap(),
            None,
        );
        assert_eq!(
            planner_hit.as_deref(),
            Some("Updated meters.js and usage_burn.rs")
        );

        // Trailing metadata outside <USER_REQUEST> and GENERIC tool blocks must not match.
        assert_eq!(
            search_lines(
                transcript.as_bytes(),
                &regex::Regex::new("secret-metadata-token").unwrap(),
                None,
            ),
            None
        );
        assert_eq!(
            search_lines(
                transcript.as_bytes(),
                &regex::Regex::new("tool-stdout-noise").unwrap(),
                None,
            ),
            None
        );
    }
}

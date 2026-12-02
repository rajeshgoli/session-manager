//! What waits on the owner (sm#2700 C.1): one list, computed here, that the
//! web badge, its menu and the Inbox all read. An item is one live agent's
//! ask (`facts.you` on `/watch/state`: blocked, a message to answer, an
//! unread ordinary message, a doc review, an Allow prompt) or one Open
//! Inbox row the agents' asks do not cover: an unseen pinged Board event,
//! a fired follow, an ask from a sender that is not a live agent. Blocked
//! items lead, then newest first. Spec: `docs/working/2700_web_inbox.html`.

use super::*;

/// One waiting item (C.2).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(super) struct WaitingItem {
    pub key: String,
    pub who: String,
    /// `blocked`, `ask`, `message`, `review`, `prompt`, `ready`,
    /// `lane_done`, `auto_start_failed`, `started` or `follow`.
    pub kind: &'static str,
    pub what: String,
    pub at: String,
    /// `red` for blocked, else `magenta`.
    pub tone: &'static str,
    /// The path opened from the Inbox.
    pub open: String,
    /// Direct destination from the web badge when it differs from the Inbox.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub badge_open: Option<String>,
    pub thread_key: Option<String>,
    pub session_id: Option<String>,
    /// What ✓ Clear calls: `answered` (`POST /sessions/<id>/needs-you/answered`),
    /// `done` (`POST /inbox/done` for `thread_key`) or `none`.
    pub clear: &'static str,
}

/// One readable line from a message's markdown: the first non-blank line,
/// link text kept, heading marks and `*`, `_`, `` ` `` dropped.
pub(super) fn plain_line(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(open) = rest.find('[') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let link = after.find(']').and_then(|close| {
            let label = &after[..close];
            let tail = after[close + 1..].strip_prefix('(')?;
            let end = tail.find(')')?;
            Some((label, &tail[end + 1..]))
        });
        match link {
            Some((label, tail)) if !label.contains('[') => {
                out.push_str(label);
                rest = tail;
            }
            _ => {
                out.push('[');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out.trim_start_matches('#')
        .trim_start()
        .chars()
        .filter(|c| !matches!(c, '*' | '_' | '`'))
        .collect::<String>()
        .trim()
        .to_owned()
}

/// JavaScript's `encodeURIComponent`.
fn encode_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `/inbox?open=<ref>`; ticket and PR keys hold `#`, which must not start
/// the fragment. `:` stays readable.
pub(super) fn inbox_path(reference: &str) -> String {
    format!(
        "/inbox?open={}",
        encode_component(reference).replace("%3A", ":")
    )
}

/// A Board notice's item kind. One notice kind covers every auto-start;
/// its title says whether it failed ("Could not start #n: …"). Successful
/// starts stopped pinging the phone in sm#2697, but pings from before
/// still sit in the week the Board row covers.
fn board_kind(notice: &crate::owner_push::Notice) -> &'static str {
    match notice.kind.as_str() {
        crate::board::NOTICE_BOARD_LANE_DONE => "lane_done",
        crate::board::NOTICE_BOARD_AUTO_START if notice.title.starts_with("Could not start") => {
            "auto_start_failed"
        }
        crate::board::NOTICE_BOARD_AUTO_START => "started",
        _ => "ready",
    }
}

fn at_key(at: &str) -> i128 {
    parse_ts(at).map_or(0, OffsetDateTime::unix_timestamp_nanos)
}

/// Blocked before the rest, then newest first (C.1 step 3).
fn sort(items: &mut [WaitingItem]) {
    items.sort_by(|a, b| {
        (a.tone != "red")
            .cmp(&(b.tone != "red"))
            .then_with(|| at_key(&b.at).cmp(&at_key(&a.at)))
    });
}

/// The waiting list (C.1). `sessions` is `/watch/state`'s list; `open` the
/// Open Inbox rows in Open order (group, then newest); `board` the unseen
/// pinged Board notices.
pub(super) fn waiting_items(
    sessions: &[Value],
    open: &[&InboxRow],
    board: &[crate::owner_push::Notice],
) -> Vec<WaitingItem> {
    let text = |value: &Value, key: &str| value[key].as_str().unwrap_or("").to_owned();
    let mut items = Vec::new();
    let mut asking = BTreeSet::new();
    for session in sessions {
        let you = &session["facts"]["you"];
        if session["kind"] == "shell" || session["state"] == "stopped" || !you.is_object() {
            continue;
        }
        // An ordinary message counts until it is read; an ask until answered.
        let ordinary = you.get("read").is_some();
        if you["kind"] == "message" && you["read"] == true {
            continue;
        }
        let id = text(session, "id");
        asking.insert(id.clone());
        let kind = match you["kind"].as_str().unwrap_or("") {
            "blocked" => "blocked",
            "message" if ordinary => "message",
            "doc_review" => "review",
            "prompt" => "prompt",
            _ => "ask",
        };
        let row = open
            .iter()
            .find(|row| row.session_id.as_deref() == Some(id.as_str()) && row.group != "folded");
        let more = you["more"].as_u64().unwrap_or(0);
        let more = if more > 0 {
            format!(" · +{more} more")
        } else {
            String::new()
        };
        let (open, thread_key) = if kind == "prompt" {
            // An Allow prompt is answered in the agent's terminal.
            (format!("/terminal/{}", encode_component(&id)), None)
        } else if let Some(row) = row {
            (
                inbox_path(&format!("work:{}", row.thread_key)),
                Some(row.thread_key.clone()),
            )
        } else {
            (inbox_path(&format!("thread:{id}")), None)
        };
        let terminal = format!("/terminal/{}", encode_component(&id));
        let badge_open = match kind {
            "review" => session["docs"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|doc| doc["id"] == you["doc_id"])
                .and_then(|doc| doc["reader_path"].as_str())
                .map(|path| format!("/read{path}"))
                .or_else(|| {
                    you["doc_id"]
                        .as_str()
                        .map(|id| format!("/read/docs/{}", encode_component(id)))
                }),
            "ask" | "blocked" | "message" => {
                let anchor = you["message_id"]
                    .as_str()
                    .map(|id| format!("&at={}", encode_component(id)))
                    .unwrap_or_default();
                Some(format!(
                    "{terminal}?open=thread:{}{anchor}",
                    encode_component(&id)
                ))
            }
            _ => None,
        };
        items.push(WaitingItem {
            badge_open,
            key: format!("agent:{id}"),
            who: text(session, "name"),
            kind,
            what: format!("{}{more}", plain_line(you["text"].as_str().unwrap_or(""))),
            at: norm(you["since"].as_str().unwrap_or("")),
            tone: if kind == "blocked" { "red" } else { "magenta" },
            open,
            thread_key,
            session_id: Some(id),
            clear: if you["dismissible"] == true {
                "answered"
            } else {
                "none"
            },
        });
    }
    for row in open {
        if row.done
            || row.group == "folded"
            || row
                .cause_session
                .as_deref()
                .is_some_and(|id| asking.contains(id))
        {
            continue;
        }
        if row.cause == "board" {
            // One line per unseen Board event, each opening its lane.
            items.extend(board.iter().map(|notice| WaitingItem {
                key: format!("board:{}", notice.id),
                who: "Board".to_owned(),
                kind: board_kind(notice),
                what: plain_line(&board_pings::line(notice)),
                at: norm(&notice.created_at),
                tone: "magenta",
                open: notice.reader_path.clone(),
                badge_open: None,
                thread_key: None,
                session_id: None,
                clear: "none",
            }));
            continue;
        }
        let kind = match (row.cause, row.group) {
            ("follow", "new") => "follow",
            ("message", "blocked") => "blocked",
            ("message", "needs_you") => "ask",
            _ => continue,
        };
        items.push(WaitingItem {
            badge_open: None,
            key: format!("row:{}", row.thread_key),
            who: row
                .agents
                .first()
                .cloned()
                .unwrap_or_else(|| row.title.clone()),
            kind,
            what: plain_line(&row.preview),
            at: row.newest_at.clone(),
            tone: if kind == "blocked" { "red" } else { "magenta" },
            open: inbox_path(&format!("work:{}", row.thread_key)),
            thread_key: Some(row.thread_key.clone()),
            session_id: row.cause_session.clone(),
            clear: "done",
        });
    }
    sort(&mut items);
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(key: &str, tone: &'static str, at: &str) -> WaitingItem {
        WaitingItem {
            key: key.to_owned(),
            who: key.to_owned(),
            kind: "ask",
            what: String::new(),
            at: at.to_owned(),
            tone,
            open: String::new(),
            badge_open: None,
            thread_key: None,
            session_id: None,
            clear: "none",
        }
    }

    #[test]
    fn blocked_leads_then_newest() {
        // The C.1 example: blocked 25 min ago, an ask 12 min ago, a Board
        // ping 40 min ago, a review 2 h ago.
        let mut items = vec![
            item("docs-88", "magenta", "2026-11-30T16:48:00Z"),
            item("board", "magenta", "2026-11-30T18:08:00Z"),
            item("sm-2711", "red", "2026-11-30T18:23:00Z"),
            item("shop-412", "magenta", "2026-11-30T18:36:00Z"),
        ];
        sort(&mut items);
        let order: Vec<_> = items.iter().map(|item| item.key.as_str()).collect();
        assert_eq!(order, ["sm-2711", "shop-412", "board", "docs-88"]);
    }

    #[test]
    fn plain_line_keeps_the_first_readable_line() {
        assert_eq!(plain_line("\n## Ready\nmore"), "Ready");
        assert_eq!(
            plain_line("See [#2838](https://x/2838) **now**"),
            "See #2838 now"
        );
        assert_eq!(plain_line("a [b] (c) `d`"), "a [b] (c) d");
    }

    #[test]
    fn inbox_paths_encode_like_the_web() {
        assert_eq!(
            inbox_path("work:ticket:acme/shop-app#412"),
            "/inbox?open=work:ticket:acme%2Fshop-app%23412"
        );
        assert_eq!(inbox_path("thread:5f2a91c0"), "/inbox?open=thread:5f2a91c0");
    }
}

//! Web watch (sm#1452, ticket #1489): `GET /` and `GET /watch`, the
//! browser version of `sm watch`, and `GET /watch/state`, the JSON it
//! renders. Read-only except handoff policy, behind the owner page gate. The page is painted
//! on the server, so it works with scripts off; an inline script
//! (`watch_client.js`) refetches the state and re-renders the cards with
//! the same markup as [`render_sessions`].

use super::history::html_response;
use super::*;
use crate::owner_docs::{escape_html, page_shell_with_status, repo_name};
use crate::queue::QueueJobRecord;
use crate::watch_view::{
    array, display_state, filter_sessions, lead_claim, name, repo, s, tree_order,
};
use crate::work_claims::{HolderState, SessionDirectory};

pub const WATCH_SCHEMA_VERSION: i64 = 1;

const CLIENT_JS: &str = include_str!("watch_client.js");

#[derive(Debug, Clone, Default, Deserialize)]
pub(super) struct WatchParams {
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    top_level: Option<String>,
    #[serde(default)]
    node: Option<String>,
    #[serde(default)]
    stopped: Option<String>,
    /// One session by id, stopped or not: the web's agent panel.
    #[serde(default)]
    session: Option<String>,
}

fn nonempty(value: &Option<String>) -> Option<&str> {
    value.as_deref().map(str::trim).filter(|v| !v.is_empty())
}

fn flag(value: &Option<String>) -> bool {
    matches!(nonempty(value), Some("1" | "true" | "yes"))
}

pub(super) async fn get_watch_page(
    State(state): State<Arc<AppState>>,
    Query(params): Query<WatchParams>,
    request: Request,
) -> Result<Response, ApiError> {
    ensure_owner_page_read_allowed(&state, &request)?;
    // The browser hostname gets the web app (spec 1710 D1); `/watch` there
    // moves to `/`, keeping any panel link.
    if super::web::wants_shell(&state, &request) {
        if request.uri().path() == "/watch" {
            let location = request
                .uri()
                .query()
                .map_or_else(|| "/".to_owned(), |query| format!("/?{query}"));
            return Ok((StatusCode::MOVED_PERMANENTLY, [(LOCATION, location)]).into_response());
        }
        if let Some(shell) = super::web::shell_page(&state, &request) {
            return Ok(shell);
        }
    }
    let work_state = state.clone();
    let work_params = params.clone();
    let doc = blocking_http(move || watch_state(&work_state, &work_params)).await?;
    let path = if request.uri().path() == "/watch" {
        "/watch"
    } else {
        "/"
    };
    let body = format!(
        r#"<style>{STYLE}</style>
{bar}<div id="handoff-defaults" hidden></div><div id="w" data-refresh="{refresh}">{cards}</div>
<script>{CLIENT_JS}</script>"#,
        bar = filter_bar(path, &params),
        refresh = state.config.web_watch.refresh_seconds(),
        cards = render_sessions(&doc),
    );
    Ok(html_response(
        StatusCode::OK,
        page_shell_with_status(
            "sm · Watch",
            "watch",
            &format!(
                r#"<button type="button" id="handoff-defaults-open">Handoff defaults</button> <span class="m" id="ws">{}</span>"#,
                summary(&doc)
            ),
            &body,
        ),
    ))
}

pub(super) async fn get_watch_state(
    State(state): State<Arc<AppState>>,
    Query(params): Query<WatchParams>,
    request: Request,
) -> Result<Response, ApiError> {
    ensure_owner_page_read_allowed(&state, &request)?;
    let doc = blocking_http(move || watch_state(&state, &params)).await?;
    Ok(([(CACHE_CONTROL, "private, no-cache".to_owned())], Json(doc)).into_response())
}

// ---- state -----------------------------------------------------------------

/// `now` to the millisecond, so the server's and the script's ages agree.
fn generated_at(now: OffsetDateTime) -> String {
    now.replace_nanosecond(now.nanosecond() / 1_000_000 * 1_000_000)
        .unwrap_or(now)
        .format(&Rfc3339)
        .unwrap_or_default()
}

/// Add publications from the handoff chain to the agent's existing document links.
fn line_docs(
    id: &str,
    mut docs: Vec<Value>,
    predecessors: &BTreeMap<&str, &str>,
    publications: &BTreeMap<&str, Vec<&Value>>,
) -> Vec<Value> {
    let mut seen_docs: BTreeSet<String> = docs.iter().map(|doc| s(doc, "id").to_owned()).collect();
    let mut visited = BTreeSet::new();
    let mut session = Some(id);
    while let Some(current) = session {
        if !visited.insert(current) {
            break;
        }
        for &doc in publications.get(current).into_iter().flatten() {
            if seen_docs.insert(s(doc, "id").to_owned()) {
                docs.push(doc.clone());
            }
        }
        session = predecessors.get(current).copied();
    }
    docs.sort_by(|a, b| s(b, "published_at").cmp(s(a, "published_at")));
    docs
}

/// The same sources `sm watch` polls (`/sessions`, `/queue-jobs`,
/// `/session-obligations`), read in-process, in `sm watch`'s tree order.
pub(super) fn watch_state(state: &AppState, params: &WatchParams) -> Result<Value, ApiError> {
    let include_stopped = flag(&params.stopped);
    let inputs = ObligationInputs::load(state)?;
    let records = &inputs.records;
    let directory = SessionDirectory::new(records.iter().map(claims::session_info));
    let context: BTreeMap<String, Option<f64>> = records
        .iter()
        .map(|record| (record.id.clone(), record.context_used_percentage))
        .collect();
    // Model, effort, folder and activity times for the web's agent panel,
    // Clone and ball line (spec 1710 D6.1, D6.2).
    let launch: BTreeMap<String, Launch> = records
        .iter()
        .map(|record| {
            (
                record.id.clone(),
                Launch {
                    model: record.model.clone(),
                    reasoning_effort: record.reasoning_effort.clone(),
                    working_dir: record.working_dir.clone(),
                    turn_start: record.activity_turn_start_hook_at.clone(),
                    turn_end: record.activity_hook_at.clone(),
                },
            )
        })
        .collect();
    // Same link and null rules as `/client/sessions`.
    let remote_control: BTreeMap<String, Value> = records
        .iter()
        .map(|record| (record.id.clone(), remote_control_payload(record)))
        .collect();
    let sessions: Vec<Value> = records
        .iter()
        .filter(|record| match nonempty(&params.session) {
            Some(id) => record.id == id,
            None => include_stopped || !record.is_stopped(),
        })
        .map(|record| {
            let mut value =
                serde_json::to_value(session_response_with_live_activity(state, record.clone()))?;
            value["subagents"] = json!(record.subagents);
            Ok::<Value, serde_json::Error>(value)
        })
        .collect::<Result<_, _>>()?;

    let last_tickets = claims::work_claim_store(state).latest_tickets()?;
    let feed = session_obligations_with_inputs(state, &inputs)?;
    let obligations: BTreeMap<String, Value> = array(&feed, "sessions")
        .into_iter()
        .map(|entry| (s(&entry, "session_id").to_owned(), entry))
        .collect();
    let predecessors = records
        .iter()
        .filter_map(|r| Some((r.id.as_str(), r.predecessor_session_id.as_deref()?)))
        .collect();
    let doc_entries: BTreeMap<_, _> = obligations
        .values()
        .flat_map(|entry| entry["docs"].as_array().into_iter().flatten())
        .filter(|doc| s(doc, "state") != "handoff")
        .map(|doc| (s(doc, "id"), doc))
        .collect();
    let mut publications = BTreeMap::<&str, Vec<&Value>>::new();
    for summary in &inputs.docs {
        if let Some(&entry) = doc_entries.get(summary.doc.id.as_str()) {
            for publisher in &summary.publisher_ids {
                publications.entry(publisher).or_default().push(entry);
            }
        }
    }

    let jobs = &inputs.jobs;
    let positions: BTreeMap<String, usize> = crate::queue::pending_queue_job_consideration_order(
        jobs,
        &crate::queue::queue_ticket_ranks(&expand_home(&state.config.sm_send.db_path)),
    )
    .into_iter()
    .enumerate()
    .map(|(index, id)| (id, index + 1))
    .collect();
    let messages: BTreeMap<String, crate::owner_messages::OwnerMessage> = inputs
        .messages
        .iter()
        .filter(|entry| entry.state == crate::owner_messages::OwnerMessageState::NeedsYou)
        .map(|entry| (entry.message.id.clone(), entry.message.clone()))
        .collect();
    let outstanding = outstanding_messages(state, &inputs.messages);
    let colliding = colliding_sessions(state, &directory)?;
    let notes = crate::agent_notes::AgentNoteStore::new(expand_home(&state.config.sm_send.db_path))
        .all()?;
    // 1768 I2: an author waiting on a review, and a paired reviewer's round.
    let reviews = super::review_paired::session_fields_with_requests(state, &inputs.reviews)
        .unwrap_or_else(|error| {
            eprintln!("review fields for watch state failed: {error:#}");
            BTreeMap::new()
        });
    let finished = state
        .session_store
        .turn_message_store()
        .map(|store| store.newest_finished())
        .transpose()?
        .unwrap_or_default();

    let repo_filter = nonempty(&params.repo).map(|value| {
        if value.starts_with('~') {
            expand_home(value).to_string_lossy().into_owned()
        } else {
            value.to_owned()
        }
    });
    let mut listed = filter_sessions(
        &sessions,
        repo_filter.as_deref(),
        nonempty(&params.role),
        "",
    );
    if let Some(node) = nonempty(&params.node) {
        listed.retain(|v| s(v, "node") == node);
    }
    let top_level = flag(&params.top_level);

    let mut out = Vec::new();
    let mut live = 0;
    let mut counts = BTreeMap::<String, usize>::new();
    let now = OffsetDateTime::now_utc();
    let config = &state.config;
    let fact_context = FactContext {
        messages: &messages,
        outstanding: &outstanding,
        finished: &finished,
        notes: &notes,
        config,
        now,
    };
    let starting_since: BTreeMap<&str, &str> = records
        .iter()
        .filter(|record| record.is_starting())
        .map(|record| (record.id.as_str(), record.created_at.as_str()))
        .collect();
    for entry in tree_order(&listed) {
        if top_level && entry.depth > 0 {
            continue;
        }
        let v = &listed[entry.index];
        let id = s(v, "id");
        let obligation = obligations.get(id);
        let is_starting = starting_since.contains_key(id);
        let state = if is_starting {
            "starting"
        } else {
            match display_state(v, obligation) {
                _ if s(v, "status") == "stopped" => "stopped",
                "working" | "thinking" => "working",
                "waiting" => "waiting",
                "stopped" => "stopped",
                _ => "idle",
            }
        };
        let field = |key: &str| obligation.map_or_else(|| json!([]), |o| o[key].clone());
        // Closed/released work remains useful context when deciding to retire an agent.
        // Keep it separate from active claims, which confer ownership.
        let last_ticket = last_tickets.get(id);
        let waiting_on = field("waiting_on");
        if state != "stopped" {
            live += 1;
        }
        let own_jobs: Vec<Value> = jobs
            .iter()
            .filter(|job| owns(job, id))
            .map(|job| {
                json!({"id": job.id, "type": job.job_type, "label": job.label,
                       "state": job.state, "started_at": job.started_at,
                       "queued_at": job.queued_at, "timeout_seconds": job.timeout_seconds,
                       "quiet_since": job.quiet_alerted_at,
                       "holding_reason": job.holding_reason,
                       "position": positions.get(&job.id)})
            })
            .collect();
        let optional = |key: &str| {
            let value = s(v, key);
            (!value.is_empty()).then(|| value.to_owned())
        };
        let activity_since = if let Some(&created) = starting_since.get(id) {
            Some(created.to_owned())
        } else {
            launch.get(id).and_then(|l| l.since(state)).or_else(|| {
                (state != "working")
                    .then(|| optional("last_activity"))
                    .flatten()
            })
        };
        // Commands the agent left running outside the queue (sm#2412);
        // a shell job is already among its jobs.
        let background: Vec<Value> =
            (state != "working" && state != "starting" && state != "stopped")
                .then(|| crate::agent_memory_guard::background_jobs(id))
                .flatten()
                .unwrap_or_default()
                .into_iter()
                .filter(|job| job.shell_job_id.is_none())
                .filter_map(|job| serde_json::to_value(job).ok())
                .collect();
        let background_agents = running_background_agents(v);
        let mut with_background = v.clone();
        with_background["starting"] = json!(is_starting);
        with_background["background_agents"] = json!(background_agents);
        with_background["background_jobs"] = json!(background);
        let (facts, attention) = agent_facts(
            &with_background,
            &waiting_on,
            &field("claims"),
            &own_jobs,
            activity_since.as_deref(),
            &fact_context,
        );
        if state != "stopped" {
            *counts
                .entry(s(&attention, "section").to_owned())
                .or_default() += 1;
        }
        out.push(json!({
            "id": id,
            "name": name(v),
            "provider": s(v, "provider"),
            "role": optional("role"),
            "state": state,
            "activity_state": s(v, "activity_state"),
            "status_text": optional("agent_status_text"),
            "status_at": optional("agent_status_at"),
            "last_activity": optional("last_activity"),
            "parent_session_id": optional("parent_session_id"),
            "depth": entry.depth,
            "group": entry.group,
            "repo": repo(v),
            "node": s(v, "node"),
            "context_percent": context.get(id).copied().flatten(),
            "model": launch.get(id).and_then(|l| l.model.clone()),
            "reasoning_effort": launch.get(id).and_then(|l| l.reasoning_effort.clone()),
            "working_dir": launch.get(id).map(|l| l.working_dir.clone()),
            // A working agent without a turn-start hook (Codex) has no known
            // start; its last activity is always now, so leave it unset.
            "activity_since": activity_since,
            "facts": facts,
            "attention": attention,
            "handoff": v["handoff"].clone(),
            "remote_control": remote_control.get(id).cloned().unwrap_or(Value::Null),
            "claims": field("claims"),
            "last_ticket": last_ticket,
            "docs": line_docs(id, obligation.map_or_else(Vec::new, |o| array(o, "docs")), &predecessors, &publications),
            "waiting_on": waiting_on,
            "waiting_on_review": reviews.get(id).map_or(Value::Null, |r| r["waiting_on_review"].clone()),
            "paired_reviewer": reviews.get(id).map_or(Value::Null, |r| r["paired_reviewer"].clone()),
            "review_policy": reviews.get(id).map_or(Value::Null, |r| r["review_policy"].clone()),
            "review_history": field("review_history"),
            "jobs": own_jobs,
            "background_jobs": background,
            "background_agents": background_agents,
            "collision": colliding.contains(id),
            "attach": format!("sm attach {}", name(v)),
        }));
    }
    for t in plain_terminals::store(state).list(include_stopped)? {
        if nonempty(&params.session).is_some_and(|id| id != t.id)
            || nonempty(&params.role).is_some()
        {
            continue;
        }
        if repo_filter.as_deref().is_some_and(|repo| {
            repo != t.cwd
                && !t
                    .cwd
                    .starts_with(&format!("{}/", repo.trim_end_matches('/')))
        }) || nonempty(&params.node).is_some_and(|node| node != state.config.nodes.default_node)
        {
            continue;
        }
        let stopped = t.state != "live";
        let busy = t.busy_since.is_some();
        let section = if stopped {
            "stopped"
        } else if busy {
            "moving"
        } else {
            "idle"
        };
        if !stopped {
            live += 1;
            *counts.entry(section.into()).or_default() += 1;
        }
        let command = state
            .plain_terminal_commands
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&t.id)
            .cloned()
            .unwrap_or_else(|| "command".into());
        let last = t.last_input_at.as_deref().unwrap_or(&t.created_at);
        let fact = if busy {
            format!("running · {command}")
        } else {
            format!("last input {}", facts_age(last, now))
        };
        out.push(json!({"id":t.id,"kind":"shell","provider":"shell","name":plain_terminals::display_name(&t),"mark":"▹",
            "named":t.name.is_some(),"hidden":t.hidden_at.is_some(),
            "state":if stopped {"stopped"} else if busy {"working"} else {"idle"},
            "working_dir":t.cwd,"repo":t.cwd,"node":state.config.nodes.default_node,"depth":0,"group":t.id,
            "last_activity":last,"activity_since":t.busy_since.as_deref().unwrap_or(last),
            "facts":{"text":fact,"tone":"neutral","agent":{"state":if busy {"working"} else {"idle"},"since":last,"text":fact},"jobs":{"running":0,"waiting":0,"text":"No jobs"},"you":null,"finished":null,"note":null},"attention":{"section":section,"tone":"neutral","reason":null,"sort_key":t.created_at},
            "claims":[],"docs":[],"waiting_on":[],"jobs":[],"attach":format!("sm shell {}",t.cwd)}));
    }
    Ok(json!({
        "schema_version": WATCH_SCHEMA_VERSION,
        "generated_at": generated_at(now),
        "sessions": out,
        "counts": {"live": live,
                   "waiting_on_owner": counts.get("you").copied().unwrap_or(0) + counts.get("blocked").copied().unwrap_or(0),
                   "needs_you": counts.get("you").copied().unwrap_or(0) + counts.get("blocked").copied().unwrap_or(0),
                   "blocked": counts.get("blocked").copied().unwrap_or(0),
                   "finished": counts.get("finished").copied().unwrap_or(0),
                   "waiting_long": counts.get("waiting_long").copied().unwrap_or(0),
                   "moving": counts.get("moving").copied().unwrap_or(0),
                   "waiting": counts.get("waiting").copied().unwrap_or(0),
                   "idle": counts.get("idle").copied().unwrap_or(0)},
    }))
}

pub(super) fn session_facts(state: &AppState, session_id: &str) -> Result<Value, ApiError> {
    let doc = watch_state(
        state,
        &WatchParams {
            session: Some(session_id.to_owned()),
            ..WatchParams::default()
        },
    )?;
    Ok(doc["sessions"]
        .as_array()
        .and_then(|items| items.first())
        .map(|item| item["facts"].clone())
        .unwrap_or(Value::Null))
}

struct Launch {
    model: Option<String>,
    reasoning_effort: Option<String>,
    working_dir: String,
    turn_start: Option<String>,
    turn_end: Option<String>,
}

impl Launch {
    /// When the agent's current working or idle stretch began: the turn's
    /// start hook while working, the Stop hook while idle. A start older
    /// than the last Stop belongs to an earlier turn.
    fn since(&self, state: &str) -> Option<String> {
        match state {
            "working" => self
                .turn_start
                .clone()
                .filter(|start| self.turn_end.as_ref().is_none_or(|end| start >= end)),
            "idle" | "waiting" => self.turn_end.clone(),
            _ => None,
        }
    }
}

/// `sm watch` lists a job under the agent that asked for it, or under the
/// agent it notifies when nobody is named.
fn owns(job: &QueueJobRecord, id: &str) -> bool {
    match job
        .requester_session_id
        .as_deref()
        .filter(|r| !r.is_empty())
    {
        Some(requester) => requester == id,
        None => job.notify_session_id.as_deref() == Some(id),
    }
}

fn facts_age(since: &str, now: OffsetDateTime) -> String {
    let minutes = OffsetDateTime::parse(since, &Rfc3339)
        .map(|at| ((now - at).whole_minutes()).max(0))
        .unwrap_or(0);
    if minutes < 60 {
        format!("{minutes}m")
    } else {
        format!("{}h {}m", minutes / 60, minutes % 60)
    }
}

fn old_enough(since: &str, now: OffsetDateTime, minutes: i64) -> bool {
    OffsetDateTime::parse(since, &Rfc3339)
        .is_ok_and(|at| now - at >= time::Duration::minutes(minutes))
}

fn inverse_time(since: &str) -> String {
    let seconds = OffsetDateTime::parse(since, &Rfc3339)
        .map(|at| at.unix_timestamp())
        .unwrap_or(0);
    format!("{:010}", (9_999_999_999_i64 - seconds).max(0))
}

fn ordinal(position: u64) -> String {
    let suffix = if (11..=13).contains(&(position % 100)) {
        "th"
    } else {
        match position % 10 {
            1 => "st",
            2 => "nd",
            3 => "rd",
            _ => "th",
        }
    };
    format!("{position}{suffix}")
}

/// Each sender's messages to the owner that are still unanswered: new or
/// read, not replied to or marked answered, and newer than the owner's last
/// input typed to that agent, which answers them in practice (sm#2697).
/// Blocking ones are already the agent's Needs-you asks.
fn outstanding_messages(
    state: &AppState,
    messages: &[super::messages::ObligationMessage],
) -> BTreeMap<String, Vec<crate::owner_messages::OwnerMessage>> {
    use crate::owner_messages::OwnerMessageState;
    let open: Vec<&crate::owner_messages::OwnerMessage> = messages
        .iter()
        .filter(|entry| {
            matches!(
                entry.state,
                OwnerMessageState::New | OwnerMessageState::Read
            )
        })
        .map(|entry| &entry.message)
        .collect();
    let Some(oldest) = open
        .iter()
        .filter_map(|message| crate::owner_push::parse_ts(&message.created_at))
        .min()
    else {
        return BTreeMap::new();
    };
    let since_ms = (oldest.unix_timestamp_nanos() / 1_000_000) as i64;
    let mut typed = super::owner_events::store(state)
        .last_input_by_session(since_ms)
        .unwrap_or_else(|error| {
            eprintln!("owner input times for watch state failed: {error:#}");
            BTreeMap::new()
        });
    match super::docs::owner_doc_store(state).last_delivered_review_by_session() {
        Ok(reviewed) => {
            for (session_id, at_ms) in reviewed {
                typed
                    .entry(session_id)
                    .and_modify(|existing| *existing = (*existing).max(at_ms))
                    .or_insert(at_ms);
            }
        }
        Err(error) => eprintln!("owner review times for watch state failed: {error:#}"),
    }
    let mut out: BTreeMap<String, Vec<crate::owner_messages::OwnerMessage>> = BTreeMap::new();
    for message in open {
        let created_ms = crate::owner_push::parse_ts(&message.created_at)
            .map(|at| (at.unix_timestamp_nanos() / 1_000_000) as i64);
        let answered = typed
            .get(&message.sender_session_id)
            .zip(created_ms)
            .is_some_and(|(typed, created)| *typed >= created);
        if !answered {
            out.entry(message.sender_session_id.clone())
                .or_default()
                .push(message.clone());
        }
    }
    for list in out.values_mut() {
        list.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    }
    out
}

struct FactContext<'a> {
    messages: &'a BTreeMap<String, crate::owner_messages::OwnerMessage>,
    /// Each agent's unanswered ordinary messages to the owner, oldest first
    /// (sm#2697).
    outstanding: &'a BTreeMap<String, Vec<crate::owner_messages::OwnerMessage>>,
    /// Each session's newest Finished row (spec 1782 D2).
    finished: &'a BTreeMap<String, crate::turn_messages::FinishedRow>,
    /// Notes the owner pinned to agents (sm#1851).
    notes: &'a BTreeMap<String, crate::agent_notes::AgentNote>,
    config: &'a AppConfig,
    now: OffsetDateTime,
}

/// `text` cut to `max` characters with "…".
fn facts_cut(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

/// Provider-native subagents are background work only while the parent is idle.
fn running_background_agents(session: &Value) -> Vec<Value> {
    if s(session, "status") == "stopped"
        || matches!(s(session, "activity_state"), "working" | "thinking")
        || s(session, "activity_state").starts_with("parked:")
    {
        return Vec::new();
    }
    array(session, "subagents")
        .into_iter()
        .filter(|agent| s(agent, "status") == "running" && !agent["stopped_at"].is_string())
        .collect()
}

fn agent_facts(
    session: &Value,
    waiting_on: &Value,
    claims: &Value,
    jobs: &[Value],
    activity_since: Option<&str>,
    context: &FactContext<'_>,
) -> (Value, Value) {
    let FactContext {
        messages,
        outstanding,
        finished,
        notes,
        config,
        now,
    } = context;
    let now = *now;
    let stopped = s(session, "status") == "stopped";
    let starting = !stopped && session["starting"].as_bool().unwrap_or(false);
    let working = matches!(s(session, "activity_state"), "working" | "thinking");
    let parked = s(session, "activity_state").starts_with("parked:");
    let agent_state = if stopped {
        "stopped"
    } else if starting {
        "starting"
    } else if working {
        "working"
    } else if parked {
        "parked"
    } else {
        "idle"
    };
    let running: Vec<&Value> = jobs
        .iter()
        .filter(|job| s(job, "state") == "running")
        .collect();
    let pending: Vec<&Value> = jobs
        .iter()
        .filter(|job| s(job, "state") == "pending")
        .collect();
    let earliest_start = running
        .iter()
        .map(|job| s(job, "started_at"))
        .filter(|at| !at.is_empty())
        .min();
    let oldest_wait = pending
        .iter()
        .map(|job| s(job, "queued_at"))
        .filter(|at| !at.is_empty())
        .min();
    let quiet: Vec<&Value> = running
        .iter()
        .copied()
        .filter(|job| !s(job, "quiet_since").is_empty())
        .collect();
    let review = waiting_on
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| s(item, "kind") == "review")
        .min_by_key(|item| s(item, "since"));
    let review_since = review
        .map(|item| s(item, "since"))
        .filter(|since| !since.is_empty());
    let delivery = waiting_on
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| s(item, "kind") == "queue_delivery")
        .min_by_key(|item| s(item, "since"));
    let delivery_since = delivery.map(|item| s(item, "since"));
    // An open `sm await` on another seat or ticket (sm#2477).
    let agent_wait = waiting_on
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| s(item, "kind") == "agent_wait")
        .min_by_key(|item| s(item, "since"));
    let agent_wait_since = agent_wait.map(|item| s(item, "since"));
    let mut tone = Value::Null;
    let mut job_text = if running.is_empty() && pending.is_empty() {
        "No jobs".to_owned()
    } else if !running.is_empty() && quiet.len() == running.len() && pending.is_empty() {
        tone = json!("red");
        let latest = quiet
            .iter()
            .max_by_key(|job| s(job, "quiet_since"))
            .unwrap();
        format!(
            "Quiet {}: {}",
            facts_age(s(latest, "quiet_since"), now),
            s(latest, "label")
        )
    } else if running.len() == 1 && pending.is_empty() {
        tone = json!("green");
        let job = running[0];
        let kind = s(job, "type");
        let mut chars = kind.chars();
        let title = chars.next().map_or_else(String::new, |first| {
            first.to_uppercase().collect::<String>() + chars.as_str()
        });
        let mut text = format!("{title} running {}", facts_age(s(job, "started_at"), now));
        if let Some(limit) = job["timeout_seconds"].as_i64().filter(|limit| *limit > 0) {
            text.push_str(&format!(
                " of {}",
                facts_age(&generated_at(now - time::Duration::seconds(limit)), now)
            ));
        }
        text
    } else if !running.is_empty() {
        tone = json!("green");
        let mut text = format!(
            "{} running · {}",
            running.len(),
            facts_age(earliest_start.unwrap_or(""), now)
        );
        if !pending.is_empty() {
            text.push_str(&format!(
                " · {} waiting {}",
                pending.len(),
                facts_age(oldest_wait.unwrap_or(""), now)
            ));
        }
        text
    } else if pending.len() == 1 {
        tone = json!("amber");
        let job = pending[0];
        let position = job["position"].as_u64().unwrap_or(1);
        format!(
            "Waiting {} · {} in line",
            facts_age(s(job, "queued_at"), now),
            ordinal(position)
        )
    } else {
        tone = json!("amber");
        let mut text = format!(
            "{} waiting {}",
            pending.len(),
            facts_age(oldest_wait.unwrap_or(""), now)
        );
        if pending
            .iter()
            .all(|job| s(job, "holding_reason") == "concurrency_cap")
        {
            text.push_str(" for a slot");
        }
        text
    };
    if let Some(since) = review_since {
        if running.is_empty() && pending.is_empty() {
            // 1768 I3: name the reviewer sm chose once it has one.
            job_text = match review.map(|item| s(item, "reviewer_label")) {
                Some(label) if !label.is_empty() => {
                    format!("Waiting on review by {label} · {}", facts_age(since, now))
                }
                _ => format!(
                    "Codex review on PR #{} · {}",
                    review
                        .and_then(|item| item["pr_number"].as_i64())
                        .unwrap_or(0),
                    facts_age(since, now)
                ),
            };
            tone = json!("amber");
        } else {
            job_text.push_str(&format!(" · review {}", facts_age(since, now)));
        }
    }
    if let Some(delivery) = delivery {
        if running.is_empty() && pending.is_empty() && review.is_none() {
            job_text = s(delivery, "label").to_owned();
            tone = json!("amber");
        } else {
            job_text.push_str(&format!(" · {}", s(delivery, "label")));
        }
    }
    if let Some(wait) = agent_wait {
        if running.is_empty() && pending.is_empty() && review.is_none() && delivery.is_none() {
            job_text = format!(
                "Waiting · {} · until {}",
                s(wait, "label"),
                s(wait, "until_text")
            );
            tone = json!("amber");
        } else {
            job_text.push_str(&format!(" · {}", s(wait, "label")));
        }
    }
    let background: Vec<&Value> = session["background_jobs"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    if !background.is_empty() {
        if running.is_empty()
            && pending.is_empty()
            && review_since.is_none()
            && delivery.is_none()
            && agent_wait.is_none()
        {
            tone = json!("background");
            job_text = match background.as_slice() {
                [only] => format!("◷ Watching: {}", facts_cut(s(only, "command"), 40)),
                many => format!("◷ {} in background", many.len()),
            };
        } else {
            job_text.push_str(&format!(" · {} in background", background.len()));
        }
    }
    let background_agents = array(session, "background_agents");
    if !background_agents.is_empty() {
        let text = match background_agents.as_slice() {
            [only] => format!(
                "Background agent working: {}",
                Some(s(only, "description"))
                    .filter(|text| !text.is_empty())
                    .unwrap_or_else(|| s(only, "agent_type"))
            ),
            many => format!("{} background agents working", many.len()),
        };
        if tone.is_null() {
            tone = json!("background");
            job_text = format!("◷ {text}");
        } else {
            job_text.push_str(&format!(" · {text}"));
        }
    }
    let review_fact =
        review.map(|item| json!({"pr_number": item["pr_number"], "since": item["since"]}));
    let job_facts = json!({"running": running.len(), "waiting": pending.len(),
        "quiet": !quiet.is_empty(), "review": review_fact,
        "earliest_start": earliest_start, "oldest_wait": oldest_wait,
        "tone": tone, "text": job_text});

    let obligations: Vec<&Value> = waiting_on.as_array().into_iter().flatten().collect();
    let open_messages: Vec<&crate::owner_messages::OwnerMessage> = obligations
        .iter()
        .filter(|item| s(item, "kind") == "owner_message")
        .filter_map(|item| messages.get(s(item, "id")))
        .collect();
    let doc_reviews: Vec<&&Value> = obligations
        .iter()
        .filter(|item| s(item, "kind") == "owner_review")
        .collect();
    let doc_review = doc_reviews.first().copied();
    let prompt = s(session, "activity_state") == "waiting_permission";
    // Unanswered ordinary messages from a live agent stay on its card, read
    // or not, until the owner replies, types to it, or marks them (sm#2697).
    let unanswered: &[crate::owner_messages::OwnerMessage] = if stopped {
        &[]
    } else {
        outstanding.get(s(session, "id")).map_or(&[], Vec::as_slice)
    };
    let you = if !open_messages.is_empty() {
        let oldest = open_messages
            .iter()
            .min_by_key(|message| &message.created_at)
            .unwrap();
        let newest = open_messages
            .iter()
            .max_by_key(|message| &message.created_at)
            .unwrap();
        // `sm blocked` (sm#2494) outranks any other ask from the agent.
        let blocked = open_messages.iter().find(|message| message.blocked);
        let shown = blocked.unwrap_or(newest);
        let preview: String = shown.body_markdown.chars().take(120).collect();
        json!({"kind": if blocked.is_some() { "blocked" } else { "message" },
            "since": blocked.map_or(&oldest.created_at, |message| &message.created_at), "text": preview,
            "message_id": shown.id, "more": open_messages.len() - 1 + doc_reviews.len() + usize::from(prompt) + unanswered.len(),
            "message_ids": open_messages.iter().map(|message| &message.id).collect::<Vec<_>>(),
            "dismissible": true})
    } else if let Some(doc) = doc_review {
        // ✓ answers it with "No review needed", as Inbox Done does (sm#1851).
        json!({"kind": "doc_review", "since": doc["since"],
            "text": format!("Review: {}", s(doc, "label").trim_start_matches("Owner review · ")),
            "more": doc_reviews.len() - 1 + usize::from(prompt) + unanswered.len(), "message_ids": [],
            "doc_id": doc["id"], "dismissible": true})
    } else if prompt {
        json!({"kind": "prompt", "since": activity_since,
            "text": "Allow prompt in its terminal", "more": unanswered.len(),
            "message_ids": [], "dismissible": false})
    } else if let Some(newest) = unanswered.last() {
        let preview: String = newest.body_markdown.chars().take(120).collect();
        json!({"kind": "message", "since": newest.created_at, "text": preview,
            "message_id": newest.id, "more": unanswered.len() - 1,
            "message_ids": unanswered.iter().map(|message| &message.id).collect::<Vec<_>>(),
            "read": newest.first_viewed_at.is_some(), "dismissible": true})
    } else {
        Value::Null
    };
    // Keep completion text until the next turn; Done only clears its unread attention.
    let finished = finished
        .get(s(session, "id"))
        .filter(|_| !s(session, "agent_task_completed_at").is_empty())
        .map_or(
            Value::Null,
            |row| json!({"at": row.completed_at, "text": row.text, "read": row.read_at.is_some()}),
        );
    let note = notes.get(s(session, "id"));
    let agent_text = if starting {
        Some("Starting…")
    } else if parked {
        Some(s(session, "activity_state"))
    } else {
        None
    };
    let facts = json!({"agent": {"state": agent_state, "since": activity_since, "text": agent_text},
        "jobs": job_facts, "background": background.len() + background_agents.len(), "you": you, "finished": finished,
        "note": note.map_or(Value::Null, |note| json!({"text": note.text, "at": note.at}))});
    let last = s(session, "last_activity");
    let has_claim = claims
        .as_array()
        .is_some_and(|items| items.iter().any(|item| s(item, "kind") == "ticket"));
    let threshold = i64::from(config.web_watch.waiting_long_minutes);
    let waiting_long = oldest_wait.is_some_and(|at| old_enough(at, now, threshold));
    let review_long = review_since.is_some_and(|at| old_enough(at, now, threshold));
    // A pinned note says why the agent waits, so it is not stalled.
    let idle_with_claim = !starting
        && !working
        && !parked
        && running.is_empty()
        && pending.is_empty()
        && review.is_none()
        && delivery.is_none()
        && agent_wait.is_none()
        && background.is_empty()
        && background_agents.is_empty()
        && has_claim
        && activity_since
            .is_some_and(|at| old_enough(at, now, i64::from(config.board.stall_minutes)));
    let stalled = idle_with_claim && note.is_none();
    let (section, reason, key) = if stopped {
        ("stopped", Value::Null, inverse_time(last))
    } else if s(&you, "kind") == "blocked" {
        ("blocked", json!("blocked"), s(&you, "since").to_owned())
    } else if !you.is_null() {
        ("you", json!(s(&you, "kind")), s(&you, "since").to_owned())
    } else if !finished.is_null() && finished["read"] != true {
        ("finished", Value::Null, inverse_time(s(&finished, "at")))
    } else if !quiet.is_empty() || waiting_long || review_long || stalled {
        let reason = if !quiet.is_empty() {
            "quiet"
        } else if waiting_long {
            "queue_wait"
        } else if review_long {
            "review_wait"
        } else {
            "stalled"
        };
        let earliest = quiet
            .iter()
            .map(|job| s(job, "quiet_since"))
            .chain(oldest_wait)
            .chain(review_since)
            .chain(activity_since.filter(|_| stalled))
            .filter(|at| !at.is_empty())
            .min()
            .unwrap_or("");
        ("waiting_long", json!(reason), earliest.to_owned())
    } else if starting
        || working
        || !running.is_empty()
        || !background.is_empty()
        || !background_agents.is_empty()
    {
        // Work running on the agent's behalf moves it, whoever runs it (sm#2544).
        let latest = running
            .iter()
            .copied()
            .chain(background.iter().copied())
            .chain(background_agents.iter())
            .map(|job| s(job, "started_at"))
            .chain(activity_since)
            .filter(|at| !at.is_empty())
            .max()
            .unwrap_or(last);
        ("moving", Value::Null, inverse_time(latest))
    } else if let Some(note) = note {
        ("waiting", json!("note"), note.at.clone())
    } else if !pending.is_empty() || review.is_some() || delivery.is_some() || agent_wait.is_some()
    {
        (
            "waiting",
            Value::Null,
            oldest_wait
                .into_iter()
                .chain(review_since)
                .chain(delivery_since)
                .chain(agent_wait_since)
                .min()
                .unwrap_or("")
                .to_owned(),
        )
    } else {
        (
            "idle",
            Value::Null,
            format!("{}{}", if has_claim { 0 } else { 1 }, inverse_time(last)),
        )
    };
    (
        facts,
        json!({"section": section, "reason": reason, "order_key": key}),
    )
}

/// Sessions holding an active claim that a live holder outside their line
/// also holds (the history page's "2 agents").
fn colliding_sessions(
    state: &AppState,
    directory: &SessionDirectory,
) -> Result<BTreeSet<String>, ApiError> {
    let live = |id: &str| {
        directory
            .get(id)
            .is_some_and(|info| matches!(info.state, HolderState::Working | HolderState::Idle))
    };
    let mut holders = BTreeMap::<(String, i64), Vec<String>>::new();
    for view in claims::work_claim_store(state).active_claims()? {
        if live(&view.claim.session_id) {
            holders
                .entry((view.claim.repo.clone(), view.claim.number))
                .or_default()
                .push(view.claim.session_id);
        }
    }
    let mut colliding = BTreeSet::new();
    for ids in holders.values() {
        for a in ids {
            if ids
                .iter()
                .any(|b| a != b && directory.relation(a, b).is_none())
            {
                colliding.insert(a.clone());
            }
        }
    }
    Ok(colliding)
}

// ---- page ------------------------------------------------------------------

const STYLE: &str = "\
details.card>summary{list-style:none;cursor:pointer}\
details.card>summary::-webkit-details-marker{display:none}\
.nm{font-weight:700}.st{display:block;margin-top:2px;color:var(--kt2)}\
.dot.waiting{background:var(--ka)}.amb{color:var(--ka)}\
.grp{font:11px var(--mono);color:var(--kt3);margin:14px 0 6px 2px}\
.cp{cursor:copy;background:var(--k2);border-radius:5px;padding:1px 6px}\
.cp.ok{color:var(--kg)}#ws.stale{color:var(--ka)}\
.handoff-panel,#handoff-defaults{padding:12px;margin:8px 0;border:1px solid var(--kt3);border-radius:8px}\
.handoff-panel input[type=number],#handoff-defaults input[type=number]{width:6em}\
.handoff-panel button,.handoff-panel label{margin:4px}\
button[data-handoff]{font:inherit;color:inherit;background:none;border:0;padding:3px 0;cursor:pointer;text-align:left}\
[role=status]{color:var(--kt2)}";

/// `6 live · 1 waiting on you`.
fn summary(doc: &Value) -> String {
    let live = doc["counts"]["live"].as_u64().unwrap_or(0);
    let waiting = doc["counts"]["waiting_on_owner"].as_u64().unwrap_or(0);
    if waiting > 0 {
        format!("{live} live · {waiting} waiting on you")
    } else {
        format!("{live} live")
    }
}

fn encode_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

/// `path` with the current filters, overridden by `changes`.
fn watch_href(path: &str, params: &WatchParams, changes: &[(&str, Option<&str>)]) -> String {
    let current = [
        ("repo", nonempty(&params.repo)),
        ("role", nonempty(&params.role)),
        ("node", nonempty(&params.node)),
        ("top_level", flag(&params.top_level).then_some("1")),
        ("stopped", flag(&params.stopped).then_some("1")),
    ];
    let query: Vec<String> = current
        .into_iter()
        .filter_map(|(key, value)| {
            let value = changes
                .iter()
                .find(|(k, _)| *k == key)
                .map_or(value, |(_, v)| *v)?;
            Some(format!("{key}={}", encode_component(value)))
        })
        .collect();
    if query.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{}", query.join("&"))
    }
}

/// Live / With stopped, and a chip per filter with a clear link.
fn filter_bar(path: &str, params: &WatchParams) -> String {
    let stopped = flag(&params.stopped);
    let mut html = format!(
        r#"<div class="bar"><a class="{}" href="{}">Live</a><a class="{}" href="{}">With stopped</a>"#,
        if stopped { "tab" } else { "tab on" },
        escape_html(&watch_href(path, params, &[("stopped", None)])),
        if stopped { "tab on" } else { "tab" },
        escape_html(&watch_href(path, params, &[("stopped", Some("1"))])),
    );
    for (key, value) in [
        ("repo", nonempty(&params.repo)),
        ("role", nonempty(&params.role)),
        ("node", nonempty(&params.node)),
        (
            "top_level",
            flag(&params.top_level).then_some("top level only"),
        ),
    ] {
        if let Some(value) = value {
            let label = if key == "top_level" {
                value.to_owned()
            } else {
                format!("{key}: {value}")
            };
            html.push_str(&format!(
                r#"<span class="chip">{} <a href="{}" title="clear">✕</a></span>"#,
                escape_html(&label),
                escape_html(&watch_href(path, params, &[(key, None)])),
            ));
        }
    }
    html.push_str("</div>\n");
    html
}

/// `45s`, `12m`, `3h`, `2d` from `at` to `now`, both taken to the
/// millisecond (as the script does).
fn age(at: &str, now: i128) -> String {
    let Some(at) = crate::work_history::parse_time(at) else {
        return "?".to_owned();
    };
    let seconds = ((now - at.unix_timestamp_nanos() / 1_000_000).max(0) / 1000) as i64;
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m", seconds / 60),
        3600..=86_399 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86_400),
    }
}

fn state_chip(state: &str) -> String {
    let tone = match state {
        "open" => "c",
        "merged" | "closed" => "g",
        _ => "",
    };
    format!(r#"<span class="chip {tone}">{}</span>"#, escape_html(state))
}

/// A link that leaves sm (`https://` only), marked ↗.
fn external(href: &str, label: &str) -> String {
    if href.starts_with("https://") {
        format!(
            r#"<a class="mt lk" href="{}">{} ↗</a>"#,
            escape_html(href),
            escape_html(label)
        )
    } else {
        format!(r#"<span class="mt">{}</span>"#, escape_html(label))
    }
}

fn sections(rows: &[(&str, String)]) -> String {
    let body: String = rows
        .iter()
        .filter(|(_, html)| !html.is_empty())
        .map(|(label, html)| format!(r#"<span class="lbl">{label}</span><span>{html}</span>"#))
        .collect();
    if body.is_empty() {
        String::new()
    } else {
        format!(r#"<div class="sec">{body}</div>"#)
    }
}

/// The cards, with a repo line before each repo's first top-level session.
/// `watch_client.js` renders the same markup from the same JSON.
pub(super) fn render_sessions(doc: &Value) -> String {
    let now = crate::work_history::parse_time(s(doc, "generated_at"))
        .map_or(0, |t| t.unix_timestamp_nanos() / 1_000_000);
    let sessions = array(doc, "sessions");
    if sessions.is_empty() {
        return r#"<p class="dim">No live sessions.</p>"#.to_owned();
    }
    let mut html = String::new();
    for v in &sessions {
        if let Some(group) = v["group"].as_str() {
            html.push_str(&format!(r#"<div class="grp">{}</div>"#, escape_html(group)));
        }
        html.push_str(&card(v, now));
    }
    html
}

fn card(v: &Value, now: i128) -> String {
    let waiting_on = array(v, "waiting_on");
    let owner = waiting_on
        .iter()
        .any(|item| s(item, "kind") == "owner_review");
    let collision = v["collision"].as_bool() == Some(true);
    let edge = if collision {
        "r"
    } else if owner {
        "a"
    } else {
        "c"
    };
    let mut chips = String::new();
    if let Some((lead, more)) = lead_claim(v) {
        let kind = if s(&lead, "kind") == "pr" { "PR " } else { "" };
        let more = if more > 0 {
            format!(" +{more}")
        } else {
            String::new()
        };
        chips.push_str(&format!(
            r#" <span class="chip c">{kind}#{}{more}</span>"#,
            lead["number"].as_i64().unwrap_or_default()
        ));
    }
    let docs = array(v, "docs");
    if !docs.is_empty() {
        let unread = crate::watch_view::unread_doc_count(v);
        let note = if docs.iter().any(|d| s(d, "state") == "review_requested") {
            " · review requested".to_owned()
        } else if unread > 0 {
            format!(" · {unread} new")
        } else {
            String::new()
        };
        chips.push_str(&format!(
            r#" <span class="chip v">docs {}{note}</span>"#,
            docs.len()
        ));
    }
    if owner {
        chips.push_str(r#" <span class="chip a">waiting on you</span>"#);
    }
    if collision {
        chips.push_str(r#" <span class="chip r">2 agents</span>"#);
    }
    let status = match s(v, "status_text") {
        "" => String::new(),
        text => format!(r#"<span class="st">{}</span>"#, escape_html(text)),
    };
    let depth = v["depth"].as_u64().unwrap_or(0).min(6);
    format!(
        r#"<details class="card {edge}" data-id="{id}" style="margin-left:{indent}px"><summary><span class="row"><span class="dot {state}"></span><span class="mt nm">{name}</span><span class="m">{provider} · {state} {age}</span>{chips}</span>{status}{handoff}</summary>{sections}</details>"#,
        handoff = handoff_line(v),
        id = escape_html(s(v, "id")),
        indent = depth * 14,
        state = escape_html(s(v, "state")),
        name = escape_html(s(v, "name")),
        provider = escape_html(s(v, "provider")),
        age = age(s(v, "last_activity"), now),
        sections = sections(&[
            ("Work", work_html(v)),
            ("Docs", docs_html(&docs, now)),
            ("Reviews", reviews_html(v, &waiting_on, now)),
            ("Jobs", jobs_html(v, now)),
            ("Attach", attach_html(v)),
        ]),
    )
}

fn handoff_line(v: &Value) -> String {
    if !v["handoff"].is_object() {
        return String::new();
    }
    let context = v["context_percent"]
        .as_f64()
        .map(|p| format!("ctx {p:.0}% · "))
        .unwrap_or_default();
    format!(
        r#"<span class="st"><button type="button" data-handoff="{}">{}{}</button></span>"#,
        escape_html(s(v, "id")),
        context,
        escape_html(s(&v["handoff"], "display"))
    )
}

fn work_html(v: &Value) -> String {
    let history = array(v, "review_history");
    let mut parts: Vec<String> = Vec::new();
    let mut worktrees: Vec<String> = Vec::new();
    for claim in array(v, "claims") {
        let number = claim["number"].as_i64().unwrap_or_default();
        if s(&claim, "kind") == "pr" {
            let requested = history
                .iter()
                .find(|h| {
                    s(h, "repo").eq_ignore_ascii_case(s(&claim, "repo"))
                        && h["pr_number"].as_i64() == Some(number)
                })
                .and_then(|h| h["request_count"].as_u64())
                .unwrap_or(0);
            let codex = if requested > 0 {
                format!(r#" <span class="m">{requested} Codex</span>"#)
            } else {
                String::new()
            };
            parts.push(format!(
                "{} {}{codex}{}",
                external(s(&claim, "url"), &format!("PR #{number}")),
                state_chip(s(&claim, "state")),
                if claim["merge_hold"].is_object() {
                    " ⏸"
                } else {
                    ""
                }
            ));
        } else {
            parts.push(format!(
                r#"<a class="mt lk" href="{}">ticket #{number}</a> {}"#,
                escape_html(s(&claim, "history_path")),
                state_chip(s(&claim, "state"))
            ));
        }
        let worktree = s(&claim, "worktree_path");
        if !worktree.is_empty() && !worktrees.iter().any(|w| w == worktree) {
            worktrees.push(worktree.to_owned());
        }
    }
    for worktree in worktrees {
        parts.push(format!(
            r#"<span class="m">worktree {}</span>"#,
            escape_html(&worktree)
        ));
    }
    parts.join(r#" <span class="m">·</span> "#)
}

fn docs_html(docs: &[Value], now: i128) -> String {
    docs.iter()
        .map(|doc| {
            let tone = if s(doc, "state") == "review_requested" {
                "a"
            } else {
                "v"
            };
            let undelivered = if doc["review_undelivered"].as_bool() == Some(true) {
                r#" <span class="chip r">review not delivered</span>"#
            } else {
                ""
            };
            format!(
                r#"<a class="lk" href="{}">{}</a> <span class="chip {tone}">{}</span> <span class="m">{}</span>{undelivered}"#,
                escape_html(s(doc, "reader_path")),
                escape_html(s(doc, "title")),
                escape_html(&s(doc, "state").replace('_', " ")),
                age(s(doc, "published_at"), now),
            )
        })
        .collect::<Vec<_>>()
        .join("<br>")
}

/// Waiting entries (a queue job already listed under Jobs is left out),
/// then the Codex review counts per PR.
fn reviews_html(v: &Value, waiting_on: &[Value], now: i128) -> String {
    let jobs = array(v, "jobs");
    let mut lines: Vec<String> = waiting_on
        .iter()
        .filter(|item| {
            !(s(item, "kind") == "queue_job" && jobs.iter().any(|j| s(j, "id") == s(item, "id")))
        })
        .map(|item| {
            format!(
                r#"<span class="{}">{}</span> <span class="m">waiting {}</span>"#,
                if s(item, "kind") == "owner_review" {
                    "amb"
                } else {
                    ""
                },
                escape_html(s(item, "label")),
                age(s(item, "since"), now),
            )
        })
        .collect();
    for history in array(v, "review_history") {
        lines.push(format!(
            r#"<span class="mt">{}#{}</span> <span class="m">{} landed · {} requested</span>"#,
            escape_html(repo_name(s(&history, "repo"))),
            history["pr_number"].as_i64().unwrap_or_default(),
            history["landed_count"].as_u64().unwrap_or(0),
            history["request_count"].as_u64().unwrap_or(0),
        ));
    }
    lines.join("<br>")
}

fn jobs_html(v: &Value, now: i128) -> String {
    array(v, "jobs")
        .iter()
        .map(|job| {
            let since = if s(job, "state") == "running" {
                s(job, "started_at")
            } else {
                s(job, "queued_at")
            };
            format!(
                r#"<span class="mt">[{}] {}</span> <span class="m">{} {}</span>"#,
                escape_html(s(job, "type")),
                escape_html(s(job, "label")),
                escape_html(s(job, "state")),
                age(since, now),
            )
        })
        .collect::<Vec<_>>()
        .join("<br>")
}

fn attach_html(v: &Value) -> String {
    match s(v, "attach") {
        "" => String::new(),
        command => format!(
            r#"<code class="cp mt" data-cp="{0}" title="Click to copy">$ {0} ⧉</code>"#,
            escape_html(command)
        ),
    }
}

#[cfg(test)]
mod facts_tests {
    use super::*;

    #[test]
    fn line_docs_include_each_publish_once_across_multiple_handoffs() {
        let old = json!({"id":"old","published_at":"01"});
        let own = json!({"id":"own","published_at":"03"});
        let note = json!({"id":"handoff-middle","published_at":"02"});
        let unrelated = json!({"id":"unrelated","published_at":"04"});
        let predecessors = [("current", "middle"), ("middle", "first")].into();
        let publications = [
            ("current", vec![&own]),
            ("middle", vec![&own]),
            ("first", vec![&old]),
            ("other", vec![&unrelated]),
        ]
        .into();
        assert_eq!(
            line_docs(
                "current",
                vec![own.clone(), note.clone()],
                &predecessors,
                &publications
            ),
            vec![own.clone(), note, old.clone()]
        );
        assert_eq!(
            line_docs("first", vec![], &predecessors, &publications),
            vec![old.clone()]
        );
    }

    #[test]
    fn queue_delivery_labels_the_web_summary_and_prevents_a_false_stall() {
        let config = AppConfig::default();
        let context = FactContext {
            messages: &BTreeMap::new(),
            outstanding: &BTreeMap::new(),
            finished: &BTreeMap::new(),
            notes: &BTreeMap::new(),
            config: &config,
            now: OffsetDateTime::parse("2026-09-30T19:47:00Z", &Rfc3339).unwrap(),
        };
        let session = json!({"status":"idle", "activity_state":"idle", "last_activity":"2026-09-30T10:00:00Z"});
        let wait = json!([{"kind":"queue_delivery", "label":"Waiting on queue delivery · tests", "since":"2026-09-30T19:46:00Z"}]);
        let claims = json!([{"kind":"ticket"}]);
        let (facts, group) = agent_facts(
            &session,
            &wait,
            &claims,
            &[],
            Some("2026-09-30T10:00:00Z"),
            &context,
        );
        assert_eq!(facts["jobs"]["text"], "Waiting on queue delivery · tests");
        assert_eq!(facts["jobs"]["tone"], "amber");
        assert_eq!(group["section"], "waiting");
        let (facts, group) = agent_facts(&session, &json!([]), &json!([]), &[], None, &context);
        assert_eq!(facts["jobs"]["text"], "No jobs");
        assert_eq!(group["section"], "idle");
    }

    #[test]
    fn agent_wait_puts_the_seat_in_waiting_and_prevents_a_false_stall() {
        let config = AppConfig::default();
        let context = FactContext {
            messages: &BTreeMap::new(),
            outstanding: &BTreeMap::new(),
            finished: &BTreeMap::new(),
            notes: &BTreeMap::new(),
            config: &config,
            now: OffsetDateTime::parse("2026-10-22T06:30:00Z", &Rfc3339).unwrap(),
        };
        let session = json!({"status":"idle", "activity_state":"idle", "last_activity":"2026-10-22T05:01:00Z"});
        let wait = json!([{"kind":"agent_wait", "label":"far-2171-h3 · #2171 hashes",
            "since":"2026-10-22T05:01:02Z", "until_text":"Thu 22 Oct 07:01 UTC"}]);
        let claims = json!([{"kind":"ticket"}]);
        // Idle 89 minutes with a ticket claim: past both the stall and waiting-long thresholds.
        let (facts, group) = agent_facts(
            &session,
            &wait,
            &claims,
            &[],
            Some("2026-10-22T05:01:00Z"),
            &context,
        );
        assert_eq!(
            facts["jobs"]["text"],
            "Waiting · far-2171-h3 · #2171 hashes · until Thu 22 Oct 07:01 UTC"
        );
        assert_eq!(facts["jobs"]["tone"], "amber");
        assert_eq!(group["section"], "waiting");
        assert_eq!(group["order_key"], "2026-10-22T05:01:02Z");
        let (_, group) = agent_facts(
            &session,
            &json!([]),
            &claims,
            &[],
            Some("2026-10-22T05:01:00Z"),
            &context,
        );
        assert_eq!(group["reason"], "stalled");
    }

    #[test]
    fn attention_examples_keep_agent_jobs_and_owner_question_separate() {
        let now = OffsetDateTime::parse("2026-09-30T19:47:00Z", &Rfc3339).unwrap();
        let config = AppConfig::default();
        let empty = json!([]);
        let messages = BTreeMap::new();
        let finished = BTreeMap::new();
        let context = FactContext {
            messages: &messages,
            outstanding: &BTreeMap::new(),
            finished: &finished,
            notes: &BTreeMap::new(),
            config: &config,
            now,
        };
        let session = |activity: &str| {
            json!({"status": "active", "activity_state": activity,
            "last_activity": "2026-09-30T19:42:00Z"})
        };
        let running = json!([{"state": "running", "type": "background", "label": "Run",
            "started_at": "2026-09-30T16:51:00Z", "timeout_seconds": 0}]);
        let pending = json!([{"state": "pending", "type": "tests", "label": "Test",
            "queued_at": "2026-09-30T18:45:00Z", "position": 3}]);
        let recent_pending = json!([{"state": "pending", "type": "tests", "label": "Test",
            "queued_at": "2026-09-30T19:39:00Z", "position": 1}]);
        let cases = [
            (
                session("idle"),
                empty.clone(),
                empty.clone(),
                running.clone(),
                "moving",
                "Background running 2h 56m",
            ),
            (
                session("idle"),
                empty.clone(),
                empty.clone(),
                pending,
                "waiting_long",
                "Waiting 1h 2m · 3rd in line",
            ),
            (
                session("working"),
                empty.clone(),
                empty.clone(),
                recent_pending,
                "moving",
                "Waiting 8m · 1st in line",
            ),
            (
                session("idle"),
                json!([{"kind": "review", "pr_number": 1790,
                "since": "2026-09-30T19:35:00Z"}]),
                empty.clone(),
                empty.clone(),
                "waiting",
                "Codex review on PR #1790 · 12m",
            ),
            (
                session("idle"),
                json!([{"kind": "review", "pr_number": 1851, "reviewer_label": "Codex run (gpt-6-sol, medium)",
                "since": "2026-09-30T19:35:00Z"}]),
                empty.clone(),
                empty.clone(),
                "waiting",
                "Waiting on review by Codex run (gpt-6-sol, medium) · 12m",
            ),
            (
                session("idle"),
                empty.clone(),
                json!([{"kind": "ticket"}]),
                empty.clone(),
                "waiting_long",
                "No jobs",
            ),
        ];
        for (session, obligations, claims, jobs, section, job_text) in cases {
            let (facts, attention) = agent_facts(
                &session,
                &obligations,
                &claims,
                jobs.as_array().unwrap(),
                Some("2026-09-30T19:13:00Z"),
                &context,
            );
            assert_eq!(attention["section"], section);
            assert_eq!(facts["jobs"]["text"], job_text);
        }
    }

    #[test]
    fn background_subagents_exclude_completed_and_busy_or_stopped_parents() {
        let running = json!({"agent_id": "one", "agent_type": "Explore", "status": "running", "stopped_at": null});
        let completed = json!({"agent_id": "two", "status": "completed"});
        let stopped =
            json!({"agent_id": "three", "status": "running", "stopped_at": "2026-10-22T01:00:00"});
        for (status, activity, expected) in [
            ("idle", "idle", json!([running.clone()])),
            ("idle", "waiting", json!([running.clone()])),
            ("active", "working", json!([])),
            ("active", "thinking", json!([])),
            ("stopped", "idle", json!([])),
            ("idle", "parked: model yielded", json!([])),
        ] {
            let session = json!({"status": status, "activity_state": activity,
                "subagents": [running, completed, stopped]});
            assert_eq!(json!(running_background_agents(&session)), expected);
        }
    }

    /// sm#2412: an idle agent says what it left running outside the queue.
    #[test]
    fn background_jobs_name_what_an_idle_agent_left_running() {
        let now = OffsetDateTime::parse("2026-10-19T16:20:00Z", &Rfc3339).unwrap();
        let config = AppConfig::default();
        let (messages, finished, notes) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
        let context = FactContext {
            messages: &messages,
            outstanding: &BTreeMap::new(),
            finished: &finished,
            notes: &notes,
            config: &config,
            now,
        };
        let watcher =
            json!({"pid": 7, "command": "until grep -q Ready /tmp/dev.log; do sleep 2; done"});
        let server = json!({"pid": 8, "command": "npm run dev"});
        let text = |background: Value, jobs: Value| {
            let session = json!({"status": "active", "activity_state": "idle", "background_jobs": background});
            let (facts, attention) = agent_facts(
                &session,
                &json!([]),
                &json!([]),
                jobs.as_array().unwrap(),
                None,
                &context,
            );
            (
                facts["jobs"]["text"].clone(),
                facts["jobs"]["tone"].clone(),
                facts["background"].clone(),
                attention["section"].clone(),
            )
        };
        assert_eq!(
            text(json!([watcher]), json!([])),
            (
                json!("◷ Watching: until grep -q Ready /tmp/dev.log; do sle…"),
                json!("background"),
                json!(1),
                json!("moving")
            )
        );
        assert_eq!(
            text(json!([watcher, server]), json!([])),
            (
                json!("◷ 2 in background"),
                json!("background"),
                json!(2),
                json!("moving")
            )
        );
        let running = json!([{"type": "shell", "state": "running", "started_at": "2026-10-19T16:16:00Z", "timeout_seconds": 0}]);
        assert_eq!(
            text(json!([server]), running),
            (
                json!("Shell running 4m · 1 in background"),
                json!("green"),
                json!(1),
                json!("moving")
            )
        );
        let nothing = text(json!([]), json!([]));
        assert_eq!((nothing.0, nothing.3), (json!("No jobs"), json!("idle")));
        // sm#2544: a background agent moves its idle parent, as a queue job does.
        let session = json!({"status": "active", "activity_state": "idle",
            "background_agents": [{"agent_type": "Explore", "description": "Find callers"}]});
        let (facts, attention) = agent_facts(&session, &json!([]), &json!([]), &[], None, &context);
        assert_eq!(
            facts["jobs"]["text"],
            "◷ Background agent working: Find callers"
        );
        assert_eq!(attention["section"], "moving");
    }

    #[test]
    fn blocking_message_wins_even_while_agent_works_and_doc_review_remains() {
        let now = OffsetDateTime::parse("2026-09-30T19:47:00Z", &Rfc3339).unwrap();
        let mut messages = BTreeMap::new();
        messages.insert(
            "msg_3f9a2c1d".to_owned(),
            crate::owner_messages::OwnerMessage {
                id: "msg_3f9a2c1d".to_owned(),
                human: "rajesh".to_owned(),
                sender_session_id: "agent".to_owned(),
                sender_session_name: "agent".to_owned(),
                title: "Check Chrome".to_owned(),
                body_markdown: "Please check Chrome".to_owned(),
                blocking: true,
                blocked: false,
                created_at: "2026-09-30T19:40:00Z".to_owned(),
                first_viewed_at: None,
                handled_at: None,
                handled_via: None,
            },
        );
        let session = json!({"status": "active", "activity_state": "working"});
        let config = AppConfig::default();
        let finished = BTreeMap::new();
        let context = FactContext {
            messages: &messages,
            outstanding: &BTreeMap::new(),
            finished: &finished,
            notes: &BTreeMap::new(),
            config: &config,
            now,
        };
        let obligations = json!([{"kind": "owner_message", "id": "msg_3f9a2c1d"},
            {"kind": "owner_review", "since": "2026-09-30T19:41:00Z",
             "label": "Owner review · Memo"}]);
        let (facts, attention) = agent_facts(
            &session,
            &obligations,
            &json!([]),
            &[],
            Some("2026-09-30T19:42:00Z"),
            &context,
        );
        assert_eq!(facts["agent"]["state"], "working");
        assert_eq!(facts["you"]["kind"], "message");
        assert_eq!(facts["you"]["more"], 1);
        assert_eq!(attention["section"], "you");
        let (facts, attention) = agent_facts(
            &session,
            &json!([obligations[1].clone()]),
            &json!([]),
            &[],
            None,
            &context,
        );
        assert_eq!(facts["you"]["kind"], "doc_review");
        assert_eq!(facts["you"]["dismissible"], true);
        assert_eq!(attention["section"], "you");
    }

    /// sm#2697: an ordinary message the owner opened but has not answered
    /// stays on a live agent's card, after its doc review, until it stops.
    #[test]
    fn unanswered_message_stays_on_a_live_agent_after_doc_review() {
        let now = OffsetDateTime::parse("2026-11-30T23:00:00Z", &Rfc3339).unwrap();
        let message =
            |id: &str, at: &str, viewed: Option<&str>| crate::owner_messages::OwnerMessage {
                id: id.to_owned(),
                human: "rajesh".to_owned(),
                sender_session_id: "flea".to_owned(),
                sender_session_name: "the-flea".to_owned(),
                title: "Trial done".to_owned(),
                body_markdown: format!("Body of {id}"),
                blocking: false,
                blocked: false,
                created_at: at.to_owned(),
                first_viewed_at: viewed.map(str::to_owned),
                handled_at: None,
                handled_via: None,
            };
        let outstanding = BTreeMap::from([(
            "flea".to_owned(),
            vec![
                message("msg_00000001", "2026-11-30T22:00:00Z", None),
                message(
                    "msg_00000002",
                    "2026-11-30T22:30:00Z",
                    Some("2026-11-30T22:31:00Z"),
                ),
            ],
        )]);
        let config = AppConfig::default();
        let context = FactContext {
            messages: &BTreeMap::new(),
            outstanding: &outstanding,
            finished: &BTreeMap::new(),
            notes: &BTreeMap::new(),
            config: &config,
            now,
        };
        let live = json!({"id": "flea", "status": "active", "activity_state": "idle"});
        let (facts, _) = agent_facts(&live, &json!([]), &json!([]), &[], None, &context);
        assert_eq!(facts["you"]["kind"], "message");
        assert_eq!(facts["you"]["text"], "Body of msg_00000002");
        assert_eq!(facts["you"]["read"], true);
        assert_eq!(facts["you"]["more"], 1);
        assert_eq!(
            facts["you"]["message_ids"],
            json!(["msg_00000001", "msg_00000002"])
        );
        assert_eq!(facts["you"]["dismissible"], true);
        let review = json!([{"kind": "owner_review", "id": "doc1", "since": "2026-11-30T21:35:00Z",
            "label": "Owner review · Memo"}]);
        let (facts, _) = agent_facts(&live, &review, &json!([]), &[], None, &context);
        assert_eq!(facts["you"]["kind"], "doc_review");
        assert_eq!(facts["you"]["more"], 2);
        let stopped = json!({"id": "flea", "status": "stopped", "activity_state": "idle"});
        let (facts, _) = agent_facts(&stopped, &json!([]), &json!([]), &[], None, &context);
        assert!(facts["you"].is_null());
    }

    /// sm-1784 waits for a clean midnight window: idle 34m with a ticket,
    /// nothing running. Stalled, until the owner pins a note (sm#1851).
    #[test]
    fn a_pinned_note_turns_stalled_into_waiting() {
        let now = OffsetDateTime::parse("2026-09-30T19:47:00Z", &Rfc3339).unwrap();
        let config = AppConfig::default();
        let messages = BTreeMap::new();
        let finished = BTreeMap::new();
        let session = json!({"id": "s1784", "status": "active", "activity_state": "idle",
            "last_activity": "2026-09-30T19:13:00Z"});
        let claims = json!([{"kind": "ticket"}]);
        let facts_with = |notes: &BTreeMap<String, crate::agent_notes::AgentNote>| {
            let context = FactContext {
                messages: &messages,
                outstanding: &BTreeMap::new(),
                finished: &finished,
                notes,
                config: &config,
                now,
            };
            agent_facts(
                &session,
                &json!([]),
                &claims,
                &[],
                Some("2026-09-30T19:13:00Z"),
                &context,
            )
        };
        let (facts, attention) = facts_with(&BTreeMap::new());
        assert_eq!(attention["section"], "waiting_long");
        assert_eq!(attention["reason"], "stalled");
        assert!(facts["note"].is_null());
        let notes = BTreeMap::from([(
            "s1784".to_owned(),
            crate::agent_notes::AgentNote {
                text: "Waiting for the midnight window".to_owned(),
                at: "2026-09-30T19:30:00Z".to_owned(),
            },
        )]);
        let (facts, attention) = facts_with(&notes);
        assert_eq!(attention["section"], "waiting");
        assert_eq!(attention["reason"], "note");
        assert_eq!(facts["note"]["text"], "Waiting for the midnight window");
    }

    /// far-1855: idle since 15:01:43, no claim, an unread Finished row at
    /// 15:01 (spec 1782 appendix B worked examples).
    #[test]
    fn finished_shows_until_the_next_turn_or_done() {
        let now = OffsetDateTime::parse("2026-09-30T19:47:00Z", &Rfc3339).unwrap();
        let config = AppConfig::default();
        let messages = BTreeMap::new();
        let row = crate::turn_messages::FinishedRow {
            session_id: "far1855".to_owned(),
            completed_at: "2026-09-30T15:01:00.000000Z".to_owned(),
            text: Some("1855 done and closed: 68 views built and gated".to_owned()),
            text_at: Some("2026-09-30T15:01:40.000000Z".to_owned()),
            read_at: None,
        };
        let mut finished = BTreeMap::from([("far1855".to_owned(), row.clone())]);
        let context = FactContext {
            messages: &messages,
            outstanding: &BTreeMap::new(),
            finished: &finished,
            notes: &BTreeMap::new(),
            config: &config,
            now,
        };
        let session = json!({"id": "far1855", "status": "active", "activity_state": "idle",
            "last_activity": "2026-09-30T15:01:43Z",
            "agent_task_completed_at": "2026-09-30T15:01:00Z"});
        let facts_of = |session: &Value, context: &FactContext<'_>| {
            agent_facts(
                session,
                &json!([]),
                &json!([]),
                &[],
                Some("2026-09-30T15:01:43Z"),
                context,
            )
        };
        let (facts, attention) = facts_of(&session, &context);
        assert_eq!(attention["section"], "finished");
        assert_eq!(attention["order_key"], inverse_time("2026-09-30T15:01:00Z"));
        assert_eq!(facts["finished"]["text"], row.text.clone().unwrap());
        assert_eq!(facts["finished"]["read"], false);

        // A new turn clears the completion, and with it the fact.
        let mut next_turn = session.clone();
        next_turn["agent_task_completed_at"] = Value::Null;
        let (facts, attention) = facts_of(&next_turn, &context);
        assert!(facts["finished"].is_null());
        assert_eq!(attention["section"], "idle");

        // Done on the Inbox thread marks the row read.
        finished.get_mut("far1855").unwrap().read_at = Some(row.completed_at.clone());
        let context = FactContext {
            messages: &messages,
            outstanding: &BTreeMap::new(),
            finished: &finished,
            notes: &BTreeMap::new(),
            config: &config,
            now,
        };
        let (facts, attention) = facts_of(&session, &context);
        assert_eq!(facts["finished"]["text"], row.text.clone().unwrap());
        assert_eq!(facts["finished"]["read"], true);
        assert_ne!(attention["section"], "finished");

        // Text still on its way reads as null ("Finishing…").
        finished.get_mut("far1855").unwrap().read_at = None;
        finished.get_mut("far1855").unwrap().text = None;
        let context = FactContext {
            messages: &messages,
            outstanding: &BTreeMap::new(),
            finished: &finished,
            notes: &BTreeMap::new(),
            config: &config,
            now,
        };
        let (facts, attention) = facts_of(&session, &context);
        assert!(facts["finished"]["text"].is_null());
        assert_eq!(attention["section"], "finished");
    }
}

//! Usage from headless `claude -p`, `codex exec` and `agy -p` runs that
//! `sm run` wraps (sm#2799, sm#2806). They never render a status line or own
//! an sm seat, so `sm run` reports to the server: Claude's rate-limit
//! readings as they stream, and each finished run's conversation id. The
//! server binds the run's transcript or rollout to the `unassigned` seat for
//! the usage ledger, and reads a Codex rollout's rate limits at once. agy
//! publishes its meters only through `agy usage`, which sm polls while agy is
//! active; a headless agy run counts as activity and refreshes the meters
//! when it ends.

use super::*;
use crate::usage_ledger::claude_transcripts_by_session;

/// What one headless report recorded.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HeadlessRunOutcome {
    /// Meter samples written (deduplicated readings are not counted).
    pub windows_recorded: usize,
    /// The transcript or rollout bound to the ledger, when found.
    pub artifact_path: Option<String>,
}

/// Days of Codex's dated rollout folders searched before a full walk.
const CODEX_ROLLOUT_DAYS: i64 = 3;

impl SessionStore {
    /// Records Claude rate-limit readings from a headless run's
    /// `rate_limit_event` against the active Claude account.
    pub fn record_headless_claude_rate_limits(
        &self,
        rate_limit_info: &Value,
        observed_at: OffsetDateTime,
    ) -> Result<usize> {
        let Some(store) = self.usage_burn_store.as_ref() else {
            return Ok(0);
        };
        store.record_claude_rate_limit_info(rate_limit_info, observed_at)
    }

    /// Books a finished headless run: binds its transcript (Claude) or
    /// rollout (Codex) to the `unassigned` seat so the ledger scan counts its
    /// tokens, and records a rollout's rate limits now.
    pub fn record_headless_run(
        &self,
        provider: &str,
        provider_session_id: &str,
        working_dir: &str,
    ) -> Result<HeadlessRunOutcome> {
        validate_provider_session_id(provider_session_id)?;
        let path = match provider {
            "claude" => self.headless_claude_transcript(provider_session_id, working_dir),
            "codex" => codex_rollout_path(
                &self.codex_sessions_root,
                provider_session_id,
                OffsetDateTime::now_utc(),
            ),
            other => anyhow::bail!("unknown provider {other:?}; use claude or codex"),
        };
        let mut outcome = HeadlessRunOutcome::default();
        let Some(path) = path else {
            return Ok(outcome);
        };
        if provider == "codex" {
            if let Some(store) = self.usage_burn_store.as_ref() {
                outcome.windows_recorded = record_rollout_rate_limits(store, &path)?;
            }
        }
        let path_text = path.display().to_string();
        self.seat_session_store.append(
            "unassigned",
            provider,
            provider_session_id,
            Some(&path_text),
        )?;
        outcome.artifact_path = Some(path_text);
        Ok(outcome)
    }

    /// Notes a headless agy run's report: for the next hour sm keeps polling
    /// `agy usage` as it does for an active agy seat.
    pub fn record_headless_agy_activity(&self, now: OffsetDateTime) {
        *self
            .last_headless_agy_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(now);
    }

    /// Books a finished headless agy run: binds its brain transcript under
    /// `app_data_dir` to the `unassigned` seat so the ledger scan counts its
    /// tokens.
    pub fn record_headless_agy_run(
        &self,
        conversation_id: &str,
        app_data_dir: &Path,
    ) -> Result<HeadlessRunOutcome> {
        validate_provider_session_id(conversation_id)?;
        let path =
            crate::runtime::agy_transcript_path_for_conversation(app_data_dir, conversation_id);
        if !path.is_file() {
            return Ok(HeadlessRunOutcome::default());
        }
        let path_text = path.display().to_string();
        self.seat_session_store
            .append("unassigned", "agy", conversation_id, Some(&path_text))?;
        Ok(HeadlessRunOutcome {
            windows_recorded: 0,
            artifact_path: Some(path_text),
        })
    }

    /// Polls `agy usage` now with `command` and records its meters.
    pub fn refresh_agy_usage(&self, command: &str, now: OffsetDateTime) -> Result<usize> {
        let Some(store) = self.usage_burn_store.as_ref() else {
            return Ok(0);
        };
        store.poll_agy_usage(command, now)
    }

    fn headless_claude_transcript(
        &self,
        provider_session_id: &str,
        working_dir: &str,
    ) -> Option<PathBuf> {
        let file_name = format!("{provider_session_id}.jsonl");
        self.claude_projects_roots
            .iter()
            .map(|root| {
                root.join(claude_project_dir_name(working_dir))
                    .join(&file_name)
            })
            .find(|path| path.is_file())
            .or_else(|| {
                self.claude_projects_roots.iter().find_map(|root| {
                    claude_transcripts_by_session(root)
                        .remove(provider_session_id)
                        .filter(|path| path.is_file())
                })
            })
    }
}

fn validate_provider_session_id(id: &str) -> Result<()> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        anyhow::bail!("provider session id must be letters, digits, '-' or '_'");
    }
    Ok(())
}

/// The rollout `codex exec` wrote for `thread_id`: Codex files it as
/// `<root>/YYYY/MM/DD/rollout-<time>-<thread_id>.jsonl` under its local
/// date, so the recent date folders are searched first.
pub(crate) fn codex_rollout_path(
    sessions_root: &Path,
    thread_id: &str,
    now: OffsetDateTime,
) -> Option<PathBuf> {
    let suffix = format!("-{thread_id}.jsonl");
    let matches = |path: &Path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("rollout-") && name.ends_with(&suffix))
    };
    for days_back in -1..CODEX_ROLLOUT_DAYS {
        let date = (now - time::Duration::days(days_back)).date();
        let folder = sessions_root
            .join(format!("{:04}", date.year()))
            .join(format!("{:02}", u8::from(date.month())))
            .join(format!("{:02}", date.day()));
        let Ok(entries) = fs::read_dir(folder) else {
            continue;
        };
        if let Some(path) = entries
            .flatten()
            .map(|entry| entry.path())
            .find(|path| matches(path))
        {
            return Some(path);
        }
    }
    jsonl_files_recursive(sessions_root)
        .into_iter()
        .find(|path| matches(path))
}

fn record_rollout_rate_limits(store: &UsageBurnStore, path: &Path) -> Result<usize> {
    let file = fs::File::open(path)
        .with_context(|| format!("failed to open Codex rollout {}", path.display()))?;
    let received_at = OffsetDateTime::now_utc();
    let mut recorded = 0;
    for line in BufReader::new(file).lines().map_while(|line| line.ok()) {
        let Ok(Value::Object(event)) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        recorded += store.record_codex_event(&event, received_at)?;
    }
    Ok(recorded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_headless_agy_run_binds_its_transcript_and_keeps_the_usage_poll_alive() {
        let root = std::env::temp_dir().join(format!(
            "sm-headless-agy-{}-{}",
            std::process::id(),
            OffsetDateTime::now_utc().unix_timestamp_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let state = root.join("sessions.json");
        fs::write(&state, r#"{"sessions":[]}"#).unwrap();
        let store = SessionStore::new(state);
        let app_data = root.join("agy-app");
        let conversation = "d9288624-2fc0-49fc-8e11-81f287e48cc5";
        let transcript =
            crate::runtime::agy_transcript_path_for_conversation(&app_data, conversation);

        // Before agy writes the transcript there is nothing to bind.
        let outcome = store
            .record_headless_agy_run(conversation, &app_data)
            .unwrap();
        assert_eq!(outcome, HeadlessRunOutcome::default());
        assert!(store
            .record_headless_agy_run("../escape", &app_data)
            .is_err());

        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(&transcript, "{}\n").unwrap();
        let outcome = store
            .record_headless_agy_run(conversation, &app_data)
            .unwrap();
        assert_eq!(
            outcome.artifact_path.as_deref(),
            Some(transcript.display().to_string().as_str())
        );

        let now = OffsetDateTime::parse("2026-12-11T12:00:00Z", &Rfc3339).unwrap();
        assert!(!store.has_recently_active_agy_seat(now, 3600));
        store.record_headless_agy_activity(now);
        assert!(store.has_recently_active_agy_seat(now + time::Duration::minutes(59), 3600));
        assert!(!store.has_recently_active_agy_seat(now + time::Duration::minutes(61), 3600));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn codex_rollout_is_found_in_its_dated_folder_or_by_a_full_walk() {
        let root = std::env::temp_dir().join(format!(
            "sm-headless-rollouts-{}-{}",
            std::process::id(),
            OffsetDateTime::now_utc().unix_timestamp_nanos()
        ));
        let thread = "01a25e8b-092b-7ee1-8295-309d8be03dc8";
        let dated = root.join("2026/12/09");
        fs::create_dir_all(&dated).unwrap();
        let rollout = dated.join(format!("rollout-2026-12-09T22-01-39-{thread}.jsonl"));
        fs::write(&rollout, "{}\n").unwrap();
        fs::write(
            dated.join("rollout-2026-12-09T22-00-00-other.jsonl"),
            "{}\n",
        )
        .unwrap();
        let now = OffsetDateTime::parse("2026-12-10T06:01:40Z", &Rfc3339).unwrap();
        assert_eq!(
            codex_rollout_path(&root, thread, now),
            Some(rollout.clone())
        );
        // Weeks later the dated search misses; the walk still finds it.
        let later = OffsetDateTime::parse("2027-01-10T00:00:00Z", &Rfc3339).unwrap();
        assert_eq!(codex_rollout_path(&root, thread, later), Some(rollout));
        assert_eq!(codex_rollout_path(&root, "missing", now), None);
        fs::remove_dir_all(root).unwrap();
    }
}

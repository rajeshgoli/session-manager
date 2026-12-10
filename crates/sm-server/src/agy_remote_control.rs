//! Resolves the Antigravity Remote Control link
//! (`https://antigravity.google.com/r/<instance-id>?p=c%2F<conversation-id>`)
//! for live `agy` sessions, so Web and Android can open the session in
//! Antigravity the same way Claude Remote Control opens Claude.
//!
//! Session Manager launches each interactive `agy` process with a dedicated
//! `--log-file` sibling (`<safe_session_id>.agy-cli.log`). When Remote Control
//! connects, `agy` logs:
//! `[remote-control-<instance-id>] Connection status: Connected`
//! and when toggled off it logs:
//! `[RemoteControl] Session toggle set to false` /
//! `Remote control disabled, stopping connection`.
//! Anything unexpected yields no link and the app falls back to the terminal.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use crate::sessions::{expand_home, SessionRecord};

const REMOTE_CONTROL_URL_PREFIX: &str = "https://antigravity.google.com/r/";
const MAX_CACHE_ENTRIES: usize = 512;

#[derive(Clone, Debug)]
struct CachedLogState {
    file_key: (u64, u64),
    committed_offset: u64,
    last_seen_len: u64,
    committed_instance_id: Option<String>,
    effective_instance_id: Option<String>,
}

static CACHE: Mutex<Option<HashMap<PathBuf, CachedLogState>>> = Mutex::new(None);

/// Antigravity Remote Control link for a live `agy` session, if connected.
pub fn remote_control_url(session: &SessionRecord) -> Option<String> {
    if session.provider != "agy" || session.is_stopped() {
        return None;
    }
    let log_file = session
        .log_file
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    let cli_log_path = crate::runtime::agy_cli_log_path(&expand_home(log_file), &session.id)?;
    let instance_id = active_instance_id_from_log(&cli_log_path)?;
    Some(build_remote_control_url(
        &instance_id,
        session.provider_resume_id.as_deref(),
    ))
}

/// Drops cached log states so tests observe newly written fixtures immediately.
#[cfg(test)]
pub(crate) fn clear_cache_for_test() {
    *CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

fn build_remote_control_url(instance_id: &str, conversation_id: Option<&str>) -> String {
    match conversation_id.map(str::trim).filter(|id| is_valid_id(id)) {
        Some(conv_id) => format!("{REMOTE_CONTROL_URL_PREFIX}{instance_id}?p=c%2F{conv_id}"),
        None => format!("{REMOTE_CONTROL_URL_PREFIX}{instance_id}"),
    }
}

fn is_valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

#[cfg(unix)]
fn file_identity(meta: &fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
fn file_identity(meta: &fs::Metadata) -> (u64, u64) {
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    (0, modified)
}

fn active_instance_id_from_log(path: &Path) -> Option<String> {
    let meta = match fs::metadata(path) {
        Ok(meta) if meta.is_file() => meta,
        _ => {
            if let Ok(mut guard) = CACHE.lock() {
                if let Some(map) = guard.as_mut() {
                    map.remove(path);
                }
            }
            return None;
        }
    };
    let file_key = file_identity(&meta);
    let len = meta.len();

    let prior = {
        let guard = CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.as_ref().and_then(|map| map.get(path).cloned())
    };

    if let Some(cached) = &prior {
        if cached.file_key == file_key && cached.last_seen_len == len {
            return cached.effective_instance_id.clone();
        }
    }

    let (start_offset, mut committed_state) = match &prior {
        Some(cached) if cached.file_key == file_key && len >= cached.committed_offset => (
            cached.committed_offset,
            cached.committed_instance_id.clone(),
        ),
        _ => (0, None),
    };

    let mut file = File::open(path).ok()?;
    if start_offset > 0 && file.seek(SeekFrom::Start(start_offset)).is_err() {
        return None;
    }
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return None;
    }
    let read_end = start_offset.saturating_add(bytes.len() as u64);

    let (complete_slice, trailing_slice) = match bytes.iter().rposition(|&b| b == b'\n') {
        Some(last_nl) => (&bytes[..=last_nl], &bytes[last_nl + 1..]),
        None => (&bytes[..0], &bytes[..]),
    };

    if !complete_slice.is_empty() {
        let text = String::from_utf8_lossy(complete_slice);
        for line in text.lines() {
            apply_log_line(&mut committed_state, line);
        }
    }
    let committed_offset = start_offset.saturating_add(complete_slice.len() as u64);

    let mut effective_state = committed_state.clone();
    if !trailing_slice.is_empty() {
        let trailing = String::from_utf8_lossy(trailing_slice);
        apply_log_line(&mut effective_state, &trailing);
    }

    let updated = CachedLogState {
        file_key,
        committed_offset,
        last_seen_len: read_end,
        committed_instance_id: committed_state,
        effective_instance_id: effective_state.clone(),
    };
    let mut guard = CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    if map.len() >= MAX_CACHE_ENTRIES && !map.contains_key(path) {
        map.clear();
    }
    map.insert(path.to_path_buf(), updated);

    effective_state
}

fn apply_log_line(active_instance_id: &mut Option<String>, line: &str) {
    if line.contains("[RemoteControl] Session toggle set to false")
        || line.contains("[RemoteControl] Session toggle is off, staying disconnected")
        || line.contains("Remote control disabled, stopping connection")
        || line.contains("[RemoteControl] No validated signed-in account, staying disconnected")
    {
        *active_instance_id = None;
        return;
    }
    if let Some((_, after_prefix)) = line.split_once("[remote-control-") {
        if let Some((instance_id, rest)) = after_prefix.split_once(']') {
            let rest = rest.trim();
            if rest.starts_with("Connection status: Connected") {
                let instance_id = instance_id.trim();
                if is_valid_id(instance_id) {
                    *active_instance_id = Some(instance_id.to_owned());
                }
            } else if rest.starts_with("Connection status: Disconnected") {
                *active_instance_id = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "sm-agy-rc-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn agy_session(dir: &Path, id: &str, resume_id: Option<&str>) -> SessionRecord {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "name": format!("agy-{id}"),
            "working_dir": dir.display().to_string(),
            "tmux_session": format!("sm-agy-{id}"),
            "provider": "agy",
            "status": "running",
            "created_at": "2026-12-09T00:00:00Z",
            "last_activity": "2026-12-09T00:00:00Z",
            "log_file": dir.join(format!("{id}.log")).display().to_string(),
            "provider_resume_id": resume_id,
        }))
        .expect("build SessionRecord")
    }

    #[test]
    fn resolves_connected_instance_with_and_without_conversation_id() {
        clear_cache_for_test();
        let dir = TempDir::new();
        let session = agy_session(
            dir.path(),
            "agy00001",
            Some("5a5ad5b6-fc7f-424e-81e1-22f9f789d3f9"),
        );
        let cli_log =
            crate::runtime::agy_cli_log_path(&dir.path().join("agy00001.log"), "agy00001").unwrap();
        fs::write(
            &cli_log,
            concat!(
                "I1209 21:54:21.152514 618 remote_control_v2.go:2141] [remote-control-9ed6a4ed-6049-40c9-8445-094a4b085cfc-v2] Starting V2 remote control connection\n",
                "I1209 21:54:21.316758 618 remote_control_v2.go:2292] [remote-control-9ed6a4ed-6049-40c9-8445-094a4b085cfc-v2] Connection status: Connected\n",
            ),
        )
        .unwrap();

        assert_eq!(
            remote_control_url(&session).as_deref(),
            Some("https://antigravity.google.com/r/9ed6a4ed-6049-40c9-8445-094a4b085cfc-v2?p=c%2F5a5ad5b6-fc7f-424e-81e1-22f9f789d3f9")
        );

        let mut without_conv = session.clone();
        without_conv.provider_resume_id = None;
        assert_eq!(
            remote_control_url(&without_conv).as_deref(),
            Some("https://antigravity.google.com/r/9ed6a4ed-6049-40c9-8445-094a4b085cfc-v2")
        );
    }

    #[test]
    fn tracks_toggle_off_and_on_incrementally() {
        clear_cache_for_test();
        let dir = TempDir::new();
        let session = agy_session(dir.path(), "agy00002", None);
        let cli_log =
            crate::runtime::agy_cli_log_path(&dir.path().join("agy00002.log"), "agy00002").unwrap();

        fs::write(
            &cli_log,
            "I1209 21:55:15 658 remote_control_v2.go:2292] [remote-control-0dd68b5e-e827-4e11-a62f-49018d53ee63-v2] Connection status: Connected\n",
        )
        .unwrap();
        assert_eq!(
            remote_control_url(&session).as_deref(),
            Some("https://antigravity.google.com/r/0dd68b5e-e827-4e11-a62f-49018d53ee63-v2")
        );

        // Toggling off clears the link.
        let mut f = fs::OpenOptions::new().append(true).open(&cli_log).unwrap();
        writeln!(
            f,
            "I1209 21:55:18 1085 server.go:7630] [RemoteControl] Session toggle set to false"
        )
        .unwrap();
        f.flush().unwrap();
        assert_eq!(remote_control_url(&session), None);

        // Toggling back on restores the link.
        writeln!(
            f,
            "I1209 21:55:20 1146 remote_control_v2.go:2292] [remote-control-0dd68b5e-e827-4e11-a62f-49018d53ee63-v2] Connection status: Connected"
        )
        .unwrap();
        f.flush().unwrap();
        assert_eq!(
            remote_control_url(&session).as_deref(),
            Some("https://antigravity.google.com/r/0dd68b5e-e827-4e11-a62f-49018d53ee63-v2")
        );
    }

    #[test]
    fn rejects_invalid_ids_stopped_sessions_and_handles_replaced_log() {
        clear_cache_for_test();
        let dir = TempDir::new();
        let mut session = agy_session(dir.path(), "agy00003", Some("bad/id?x=1"));
        let cli_log =
            crate::runtime::agy_cli_log_path(&dir.path().join("agy00003.log"), "agy00003").unwrap();

        // Invalid instance id yields None.
        fs::write(
            &cli_log,
            "I1209 21:55:15 1 remote_control_v2.go:2292] [remote-control-bad?x=1] Connection status: Connected\n",
        )
        .unwrap();
        assert_eq!(remote_control_url(&session), None);

        // Replaced file (new inode) with valid instance id and invalid conversation id omits query.
        let _ = fs::remove_file(&cli_log);
        fs::write(
            &cli_log,
            "I1209 21:55:15 1 remote_control_v2.go:2292] [remote-control-good-id-v2] Connection status: Connected",
        )
        .unwrap();
        assert_eq!(
            remote_control_url(&session).as_deref(),
            Some("https://antigravity.google.com/r/good-id-v2")
        );

        // Stopped session returns None.
        session.status = "stopped".to_owned();
        assert_eq!(remote_control_url(&session), None);
    }
}

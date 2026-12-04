//! A tmux server that dies while sm runs (sm#2735), against a real tmux on a
//! private socket: the watcher learns the server, the server is killed, and
//! the next pass stops the agent it took down, records the agent in a
//! `tmux` cohort `sm recover` lists, brings a server back, and messages the
//! owner.

use rusqlite::Connection;
use serde_json::{json, Value};
use sm_server::{
    config::{AppConfig, PathsConfig, SmSendConfig},
    host_restart::{HostRestartStore, KIND_TMUX},
    http::{AppState, TmuxServerWatch},
};
use std::{
    fs,
    path::PathBuf,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

fn tmux(socket: &str, args: &[&str]) -> std::process::Output {
    Command::new("tmux")
        .arg("-L")
        .arg(socket)
        .arg("-f")
        .arg("/dev/null")
        .args(args)
        .output()
        .unwrap()
}

struct KillServer(String);

impl Drop for KillServer {
    fn drop(&mut self) {
        let _ = tmux(&self.0, &["kill-server"]);
    }
}

#[test]
fn a_dead_tmux_server_stops_its_agents_into_a_recoverable_cohort() {
    if Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("tmux not installed; skipping");
        return;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir: PathBuf = std::env::temp_dir().join(format!("sm-tmux-loss-{nanos}"));
    fs::create_dir_all(&dir).unwrap();
    let socket = format!("sm-test-2735-{}", std::process::id());
    let _cleanup = KillServer(socket.clone());
    let created = tmux(
        &socket,
        &["new-session", "-d", "-s", "claude-dead1", "sleep 600"],
    );
    assert!(created.status.success(), "{created:?}");

    let state_file = dir.join("sessions.json");
    fs::write(
        &state_file,
        json!({
            "sessions": [{
                "id": "dead1", "name": "claude-dead1", "friendly_name": "dead-agent",
                "provider": "claude", "working_dir": "/repo",
                "tmux_session": "claude-dead1", "tmux_socket_name": socket,
                "provider_resume_id": "saved", "status": "idle",
                "log_file": dir.join("dead1.log").display().to_string(),
                "created_at": "2026-12-03T09:00:00Z", "last_activity": "2026-12-03T17:40:00Z"
            }],
            // Auto-restore would launch a real agent; the owner turned it off.
            "owner_settings": {"host_restart": {
                "value": {"restore_agents": false}, "updated_at": "2026-12-03T00:00:00Z"
            }}
        })
        .to_string(),
    )
    .unwrap();
    let mut config = AppConfig {
        paths: PathsConfig {
            state_file: state_file.display().to_string(),
            ..PathsConfig::default()
        },
        sm_send: SmSendConfig {
            db_path: dir.join("message_queue.db").display().to_string(),
        },
        ..AppConfig::default()
    };
    config.push.db_path = dir.join("owner_push.db").display().to_string();
    config.rust_core.runtime_enabled = true;
    config.rust_core.tmux_socket_name = Some(socket.clone());
    config.rust_core.log_dir = Some(dir.join("logs").display().to_string());
    config.queue_runner.state_dir = dir.join("queue-runner").display().to_string();
    config.utilization.db_path = dir.join("utilization.db").display().to_string();
    let state = AppState::new(config);
    let status = || -> Value {
        let saved: Value = serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
        saved["sessions"][0].clone()
    };
    assert_eq!(
        status()["status"],
        "idle",
        "startup left the live agent alone"
    );

    let mut watch = TmuxServerWatch::default();
    state.watch_tmux_servers(&mut watch).unwrap();
    assert_eq!(
        status()["status"],
        "idle",
        "the first pass only learns the server"
    );

    let killed = tmux(&socket, &["kill-server"]);
    assert!(killed.status.success(), "{killed:?}");
    state.watch_tmux_servers(&mut watch).unwrap();

    let session = status();
    assert_eq!(session["status"], "stopped");
    assert_eq!(session["provider_resume_id"], "saved");
    assert!(session["error_message"]
        .as_str()
        .unwrap()
        .contains("`sm recover` restores it"));
    let (restart, members) = HostRestartStore::beside_state_file(&state_file)
        .latest()
        .unwrap()
        .unwrap();
    assert_eq!(restart.kind, KIND_TMUX);
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].session_id, "dead1");
    assert_eq!(members[0].prior_status, "idle");
    assert!(members[0].is_open(), "auto-restore is off, so it waits");
    // A server is back under the neutral anchor for restores and spawns.
    let anchor = tmux(&socket, &["has-session", "-t", "=__sm_server_anchor"]);
    assert!(anchor.status.success(), "{anchor:?}");
    let titles: Vec<String> = Connection::open(dir.join("message_queue.db"))
        .unwrap()
        .prepare("SELECT title FROM owner_messages")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(titles, ["tmux stopped: 1 agent interrupted"]);

    // The new server is learned; a quiet pass changes nothing.
    state.watch_tmux_servers(&mut watch).unwrap();
    let (again, _) = HostRestartStore::beside_state_file(&state_file)
        .latest()
        .unwrap()
        .unwrap();
    assert_eq!(again.id, restart.id);
    fs::remove_dir_all(dir).ok();
}

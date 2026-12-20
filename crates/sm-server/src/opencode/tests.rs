use super::*;
pub(crate) struct ScratchDir(std::path::PathBuf);
impl ScratchDir {
    pub(crate) fn new() -> Self {
        Self::in_dir(&std::env::temp_dir())
    }
    fn in_dir(parent: &std::path::Path) -> Self {
        let path = parent.join(format!("oc-test-{:016x}", OsRng.next_u64()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    pub(crate) fn path(&self) -> &std::path::Path {
        &self.0
    }
}
impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(target_os = "macos")]
#[path = "test_ports.rs"]
mod test_ports;
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
#[cfg(target_os = "macos")]
pub(crate) use test_ports::{free_port_run, report_bind_failure, wait_until_port_free, PortRun};

#[derive(Default)]
struct StubState {
    authorization: Option<String>,
    messages: BTreeMap<String, String>,
    requests: Vec<(String, String, Value)>,
    lookup_error: Option<u16>,
    hidden: usize,
    lose_post_reply: bool,
    rename_error: bool,
    history_error: bool,
    before_lookup: Option<Box<dyn FnOnce() + Send>>,
    conversations: usize,
    idle: bool,
    abort_stays_busy: bool,
}

pub(crate) struct Stub {
    pub(crate) port: u16,
    state: Arc<Mutex<StubState>>,
    stopped: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
    fixed_port: bool,
}

impl Stub {
    pub(crate) fn set_password(&self, password: &str) {
        use base64::Engine;
        self.state.lock().unwrap().authorization = Some(format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("opencode:{password}"))
        ));
    }
    pub(crate) fn new() -> Self {
        Self::new_on_port(0)
    }

    pub(crate) fn new_on_port(port: u16) -> Self {
        let fixed_port = port != 0;
        if fixed_port {
            // Admission's own bind probe can also be inherited before exec.
            #[cfg(target_os = "macos")]
            wait_until_port_free(port);
        }
        let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(StubState::default()));
        let stopped = Arc::new(AtomicBool::new(false));
        let (worker_state, worker_stopped) = (state.clone(), stopped.clone());
        let worker = thread::spawn(move || {
            let mut handlers = Vec::new();
            for stream in listener.incoming() {
                if worker_stopped.load(Ordering::Acquire) {
                    // Consume the wake client's FIN before closing our side.
                    // Simultaneous close can leave the server port in TIME_WAIT.
                    let mut stream = stream.unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let _ = std::io::copy(&mut stream, &mut std::io::sink());
                    break;
                }
                // A readiness request can retain its health response while
                // asking for status on a second connection.
                let state = worker_state.clone();
                handlers.push(thread::spawn(move || handle(stream.unwrap(), &state)));
            }
            for handler in handlers {
                handler.join().unwrap();
            }
        });
        Self {
            port,
            state,
            stopped,
            worker: Some(worker),
            fixed_port,
        }
    }

    fn client(&self) -> Client {
        Client::new(self.port, "secret", Duration::from_secs(1)).unwrap()
    }

    pub(crate) fn posts(&self) -> usize {
        self.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|(verb, path, _)| verb == "POST" && path.ends_with("/prompt_async"))
            .count()
    }

    pub(crate) fn lose_post_reply(&self) {
        self.state.lock().unwrap().lose_post_reply = true;
    }
    pub(crate) fn fail_history(&self) {
        self.state.lock().unwrap().history_error = true;
    }
    pub(crate) fn lookup_error(&self, error: Option<u16>) {
        self.state.lock().unwrap().lookup_error = error;
    }
    pub(crate) fn rename_error(&self, error: bool) {
        self.state.lock().unwrap().rename_error = error;
    }
    pub(crate) fn request_log(&self) -> Vec<(String, String, Value)> {
        self.state.lock().unwrap().requests.clone()
    }

    pub(crate) fn before_lookup(&self, hook: Box<dyn FnOnce() + Send>) {
        self.state.lock().unwrap().before_lookup = Some(hook);
    }

    pub(crate) fn abort_stays_busy(&self) {
        self.state.lock().unwrap().abort_stays_busy = true;
    }

    pub(crate) fn set_idle(&self) {
        self.state.lock().unwrap().idle = true;
    }
    pub(crate) fn set_busy(&self) {
        self.state.lock().unwrap().idle = false;
    }

    pub(crate) fn conversation_creations(&self) -> usize {
        self.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|(verb, path, _)| verb == "POST" && path == "/session")
            .count()
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        // A failing test can poison the stub state, e.g. a hook that panics
        // while handle() holds it. Panicking again here would abort the whole
        // test binary and hide every other result, so stay best-effort then.
        let failing = thread::panicking();
        self.stopped.store(true, Ordering::Release);
        let woken = TcpStream::connect(("127.0.0.1", self.port))
            .and_then(|wake| wake.shutdown(std::net::Shutdown::Write));
        let joined = match (&woken, self.worker.take()) {
            (Ok(()), Some(worker)) => worker.join().map_err(|_| "stub worker panicked"),
            (Ok(()), None) => Ok(()),
            (Err(_), _) => Err("could not wake stub worker"),
        };
        if failing {
            return;
        }
        woken.unwrap();
        joined.unwrap();
        if self.fixed_port {
            #[cfg(target_os = "macos")]
            wait_until_port_free(self.port);
        }
    }
}

fn handle(mut stream: TcpStream, state: &Mutex<StubState>) {
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut bytes = Vec::new();
    let mut buf = [0u8; 4096];
    let (headers, offset, size) = loop {
        let n = stream.read(&mut buf).unwrap();
        if n == 0 {
            return;
        }
        bytes.extend_from_slice(&buf[..n]);
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = String::from_utf8(bytes[..end].to_vec()).unwrap();
            let size = headers
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            break (headers, end + 4, size);
        }
    };
    while bytes.len() < offset + size {
        let n = stream.read(&mut buf).unwrap();
        if n == 0 {
            return;
        }
        bytes.extend_from_slice(&buf[..n]);
    }
    let mut words = headers.lines().next().unwrap().split_whitespace();
    let method = words.next().unwrap();
    let path = words.next().unwrap();
    let body: Value = if size == 0 {
        Value::Null
    } else {
        serde_json::from_slice(&bytes[offset..offset + size]).unwrap()
    };
    let mut state = state.lock().unwrap();
    let authorized = headers.lines().any(|line| {
        line.split_once(':').is_some_and(|(key, value)| {
            key.eq_ignore_ascii_case("authorization")
                && value.trim()
                    == state
                        .authorization
                        .as_deref()
                        .unwrap_or("Basic b3BlbmNvZGU6c2VjcmV0")
        })
    });
    state
        .requests
        .push((method.into(), path.into(), body.clone()));
    let (status, reply) = if !authorized {
        (401, json!({"error": "unauthorized"}))
    } else if method == "GET" && path.contains("/message/") {
        if let Some(hook) = state.before_lookup.take() {
            hook();
        }
        if let Some(error) = state.lookup_error {
            (error, json!({"error": "unavailable"}))
        } else if state.hidden > 0 {
            state.hidden -= 1;
            (404, Value::Null)
        } else if let Some(text) = state.messages.get(path.rsplit('/').next().unwrap()) {
            (200, json!({"parts": [{"type": "text", "text": text}]}))
        } else {
            (404, Value::Null)
        }
    } else if method == "GET" && path.starts_with("/session/") && path.ends_with("/message") {
        if state.history_error {
            (503, Value::Null)
        } else {
            (200, json!([]))
        }
    } else if method == "POST" && path.ends_with("/prompt_async") {
        // Real opencode appends on duplicate message IDs. A naive retry fails.
        state
            .messages
            .entry(body["messageID"].as_str().unwrap().into())
            .or_default()
            .push_str(body["parts"][0]["text"].as_str().unwrap());
        if state.lose_post_reply {
            state.lose_post_reply = false;
            return;
        }
        (204, Value::Null)
    } else if method == "GET" && path == "/global/health" {
        (200, json!({"healthy": true}))
    } else if method == "GET" && path == "/session/status" {
        (
            200,
            if state.idle {
                json!({})
            } else {
                json!({"ses_test": {"type": "busy"}})
            },
        )
    } else if method == "POST" && path == "/session" {
        state.conversations += 1;
        (
            200,
            json!({"id": if state.conversations == 1 { "ses_test".into() } else { format!("ses_clear{}", state.conversations) }}),
        )
    } else if method == "PATCH" && state.rename_error {
        (503, Value::Null)
    } else if path.ends_with("/abort") {
        if !state.abort_stays_busy {
            state.idle = true;
        }
        (200, json!({}))
    } else if method == "PATCH" {
        (200, json!({}))
    } else {
        (404, Value::Null)
    };
    let reply = if status == 204 {
        String::new()
    } else {
        reply.to_string()
    };
    let output = format!("HTTP/1.1 {status} Stub\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len());
    let _ = stream.write_all(output.as_bytes());
    drop(state);
    // Let the HTTP client close first. An active server close can leave this
    // port in TIME_WAIT, making the launch fixture's immediate restore fail
    // the production bind probe even though the stub listener is gone.
    // The read timeout above still bounds cleanup for a misbehaving client.
    let _ = std::io::copy(&mut stream, &mut std::io::sink());
}

#[test]
fn stub_leaves_connection_close_to_client_and_port_is_rebindable() {
    // The OS can hand an assigned port to another test's outgoing connection,
    // which then blocks the rebind below. Use a locked fixture port below the
    // ephemeral range, and keep Drop's immediate release so the rebind still
    // proves the stub left the close to the client.
    #[cfg(target_os = "macos")]
    let (_lease, stub) = {
        let lease = free_port_run(1);
        let mut stub = Stub::new_on_port(lease.first);
        stub.fixed_port = false;
        (lease, stub)
    };
    #[cfg(not(target_os = "macos"))]
    let stub = Stub::new();
    let port = stub.port;
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    stream
        .write_all(b"GET /global/health HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic b3BlbmNvZGU6c2VjcmV0\r\n\r\n")
        .unwrap();
    // Read the complete response without waiting for EOF: the stub must keep
    // the connection open until the client closes it, even after replying.
    let body = b"{\"healthy\":true}";
    let mut response = Vec::new();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    while !response.ends_with(body) {
        let mut byte = [0];
        stream.read_exact(&mut byte).unwrap();
        response.push(byte[0]);
    }
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let error = stream.read(&mut [0]).unwrap_err();
    assert!(matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    ));
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    drop(stream);
    drop(stub);
    let _rebound = TcpListener::bind(("127.0.0.1", port)).unwrap();
}

#[test]
#[should_panic(expected = "test failed while its stub was poisoned")]
fn failing_test_with_poisoned_stub_fails_without_aborting_the_binary() {
    let stub = Stub::new();
    stub.before_lookup(Box::new(|| panic!("hook failed while holding stub state")));
    let binding = MessageBinding::new("ses_test").unwrap();
    assert!(stub
        .client()
        .attempt_delivery(&binding, "poison", Duration::from_secs(1))
        .is_err());
    // Before Drop stayed best-effort, this second panic aborted the process.
    panic!("test failed while its stub was poisoned");
}

#[test]
fn duplicate_append_provider_is_not_reposted_after_lost_acknowledgement() {
    let stub = Stub::new();
    let binding = MessageBinding::new("ses_test").unwrap();
    stub.state.lock().unwrap().lose_post_reply = true;
    assert!(stub
        .client()
        .attempt_delivery(&binding, "once", Duration::from_secs(1))
        .is_err());
    assert_eq!(
        stub.client()
            .attempt_delivery(&binding, "once", Duration::from_secs(1))
            .unwrap(),
        DeliveryOutcome::Accepted
    );
    assert_eq!(stub.posts(), 1);
    assert_eq!(
        stub.state.lock().unwrap().messages[&binding.message_id],
        "once"
    );
}

#[test]
fn unconfirmed_post_is_retained_and_later_lookup_accepts_without_resend() {
    let stub = Stub::new();
    let binding = MessageBinding::new("ses_test").unwrap();
    assert_eq!(
        stub.client()
            .attempt_delivery(&binding, "once", Duration::ZERO)
            .unwrap(),
        DeliveryOutcome::Unconfirmed
    );
    assert_eq!(
        stub.client()
            .attempt_delivery(&binding, "once", Duration::from_secs(1))
            .unwrap(),
        DeliveryOutcome::Accepted
    );
    assert_eq!(stub.posts(), 1);
}

#[test]
fn only_a_404_can_authorize_submission_and_busy_input_never_aborts() {
    let stub = Stub::new();
    let binding = MessageBinding::new("ses_test").unwrap();
    for status in [401, 403, 500, 503, 302] {
        stub.state.lock().unwrap().lookup_error = Some(status);
        assert!(stub
            .client()
            .attempt_delivery(&binding, "hello", Duration::from_secs(1))
            .is_err());
        assert_eq!(stub.posts(), 0);
    }
    stub.state.lock().unwrap().lookup_error = None;
    assert_eq!(stub.client().status().unwrap()["ses_test"]["type"], "busy");
    assert_eq!(
        stub.client()
            .attempt_delivery(&binding, "urgent", Duration::from_secs(1))
            .unwrap(),
        DeliveryOutcome::Accepted
    );
    assert!(!stub
        .state
        .lock()
        .unwrap()
        .requests
        .iter()
        .any(|(_, path, _)| path.ends_with("/abort")));
}

#[test]
fn readiness_create_rename_abort_and_every_request_require_authentication() {
    let stub = Stub::new();
    assert!(stub.client().ready().unwrap());
    assert_eq!(
        stub.client().create_conversation("local agent").unwrap(),
        "ses_test"
    );
    stub.state.lock().unwrap().rename_error = true;
    assert!(stub.client().rename("ses_test", "new title").is_err());
    stub.state.lock().unwrap().rename_error = false;
    stub.client().rename("ses_test", "new title").unwrap();
    stub.client().abort("ses_test").unwrap();
    let bad = Client::new(stub.port, "wrong", Duration::from_secs(1)).unwrap();
    assert!(!bad.ready().unwrap());
    assert!(bad.create_conversation("bad").is_err());
    assert!(bad.status().is_err());
    assert!(bad.rename("ses_test", "bad").is_err());
    assert!(bad.abort("ses_test").is_err());
    let binding = MessageBinding::new("ses_test").unwrap();
    assert!(bad.message_exists(&binding).is_err());
    assert!(bad
        .attempt_delivery(&binding, "bad", Duration::from_secs(1))
        .is_err());
    assert_eq!(stub.posts(), 0);
}

#[test]
fn unavailable_provider_and_malformed_identifiers_cannot_be_treated_as_absent() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let client = Client::new(port, "secret", Duration::from_millis(100)).unwrap();
    let binding = MessageBinding::new("ses_test").unwrap();
    assert!(client.message_exists(&binding).is_err());
    assert!(client
        .attempt_delivery(&binding, "hello", Duration::from_millis(100))
        .is_err());
    assert!(client.rename("ses_test/../../abort", "bad").is_err());
    assert!(MessageBinding::new("ses_test?x=bad").is_err());
}

#[test]
fn message_ids_sort_in_submission_order_and_have_native_shape() {
    let ids: Vec<_> = (0..5000)
        .map(|_| MessageBinding::new("ses_test").unwrap())
        .collect();
    for binding in &ids {
        for (id, prefix) in [(&binding.message_id, "msg_"), (&binding.part_id, "prt_")] {
            assert_eq!(id.len(), 30);
            assert!(id.starts_with(prefix));
            assert!(id[4..16]
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
            assert!(id[16..].bytes().all(|b| b.is_ascii_alphanumeric()));
        }
    }
    assert!(ids
        .windows(2)
        .all(|pair| pair[0].message_id < pair[1].message_id && pair[0].part_id < pair[1].part_id));
}

#[test]
fn approved_agent_config_matches_fixture_and_owner_web_ruling() {
    let config = OpencodeConfig::default();
    let rendered = config.render_agent_config().unwrap();
    let expected: Value = serde_json::from_str(include_str!("config.expected.json")).unwrap();
    assert_eq!(
        rendered,
        serde_json::to_string_pretty(&expected).unwrap() + "\n"
    );
    assert_eq!(expected["permission"]["websearch"], "allow");
    assert_eq!(expected["permission"]["webfetch"], "allow");
    assert!(expected["permission"]
        .as_object()
        .unwrap()
        .values()
        .all(|v| v == "allow" || v == "deny"));
    assert_eq!(config.version, "1.17.9");
    assert_eq!(config.port_range, [18500, 18599]);
    assert_eq!(config.max_agents, 1);
}

#[test]
fn llama_profiles_advertise_separate_reasoning_content() {
    for id in ["deepseek-v4.1-flash-e312", "muse-glimmer-1.5-30b"] {
        let config = OpencodeConfig {
            model_id: id.into(),
            ..OpencodeConfig::default()
        };
        let rendered: Value = serde_json::from_str(&config.render_agent_config().unwrap()).unwrap();
        let model = &rendered["provider"]["local"]["models"][&config.model_id];
        assert_eq!(model["reasoning"], true);
        assert_eq!(model["interleaved"]["field"], "reasoning_content");
    }
}

#[test]
fn rendered_limits_keep_pinned_compaction_above_the_reminder_threshold() {
    for (context, output, expected_trigger) in [
        (200_000, 32_000, 180_000),
        (262_144, 32_000, 235_930),
        (1_048_576, 1_048_576, 943_719),
        (20_000, 4_000, 18_000),
        (200_000, 8_000, 192_000),
    ] {
        let config = OpencodeConfig {
            context_window: context,
            output_limit: output,
            ..OpencodeConfig::default()
        };
        let rendered: Value = serde_json::from_str(&config.render_agent_config().unwrap()).unwrap();
        let limits = &rendered["provider"]["local"]["models"][&config.model_id]["limit"];
        assert_eq!(limits["context"], context);
        assert_eq!(limits["output"], output);
        // This is the pinned harness's input-limit branch, not sm's formula.
        // Without limit.input, Opencode ignores reserved and subtracts output.
        let input = limits["input"].as_u64().expect("explicit input limit");
        let reserved = rendered["compaction"]["reserved"].as_u64().unwrap();
        let trigger = input.saturating_sub(reserved);
        assert_eq!(trigger, expected_trigger);
        assert!(u128::from(trigger) * 100 > u128::from(context) * 85);
        assert!(trigger < context);
        assert!(reserved <= output);
    }
}

#[test]
fn app_config_loads_opencode_overrides_and_refuses_invalid_settings() {
    let tmp = ScratchDir::new();
    let path = tmp.path().join("config.yaml");
    std::fs::write(
        &path,
        "opencode:\n  model_id: test-model\n  confirm_timeout_secs: 3\n",
    )
    .unwrap();
    let config = crate::config::AppConfig::load_from_path(&path).unwrap();
    assert_eq!(config.opencode.model_id, "test-model");
    assert_eq!(config.opencode.confirm_timeout_secs, 3);
    assert_eq!(config.opencode.version, "1.17.9");
    for yaml in [
        "opencode:\n  port_range: [1, 0]\n",
        "opencode:\n  max_agents: 0\n",
        "opencode:\n  model_base_url: https://example.com/v1\n",
        "opencode:\n  confirm_timeout_secs: 0\n",
        "opencode:\n  typo_field: true\n",
    ] {
        std::fs::write(&path, yaml).unwrap();
        assert!(
            crate::config::AppConfig::load_from_path(&path).is_err(),
            "{yaml}"
        );
    }
}

#[test]
fn plugin_checks_relative_and_escaping_paths_against_production_judge() {
    use std::{
        io::{BufRead, BufReader},
        os::unix::{fs::symlink, net::UnixStream},
        process::{Command, Stdio},
    };
    let root = ScratchDir::in_dir(std::path::Path::new("/tmp"));
    let checkout = root.path().join("checkout");
    std::fs::create_dir_all(checkout.join("src")).unwrap();
    std::fs::create_dir_all(root.path().join("tmp")).unwrap();
    std::fs::create_dir_all(root.path().join("outside")).unwrap();
    symlink(root.path().join("outside"), checkout.join("escape-link")).unwrap();
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let child = Command::new("python3")
        .arg(repo.join("scripts/local-judge/service.py"))
        .arg("--root")
        .arg(root.path())
        .args(["--port", "0", "--no-model", "--policy"])
        .arg(repo.join("scripts/local-judge/policy.md"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    struct Cleanup(std::process::Child);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut child = Cleanup(child);
    let control = |body: Value| -> Result<Value> {
        let mut socket = UnixStream::connect(root.path().join("control.sock"))?;
        socket.set_read_timeout(Some(Duration::from_secs(1)))?;
        socket.set_write_timeout(Some(Duration::from_secs(1)))?;
        writeln!(socket, "{body}")?;
        let mut line = String::new();
        BufReader::new(socket).read_line(&mut line)?;
        let reply: Value = serde_json::from_str(&line)?;
        reply
            .get("result")
            .cloned()
            .with_context(|| format!("judge control rejected request: {reply}"))
    };
    let start = Instant::now();
    loop {
        if control(json!({"op": "health"})).is_ok() {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "judge did not start"
        );
        assert!(child.0.try_wait().unwrap().is_none(), "judge exited");
        thread::sleep(Duration::from_millis(20));
    }
    let endpoint = control(
        json!({"op": "register", "session_id": "plugin-test", "agent": {
            "name": "plugin-test", "ticket": 2043, "title": "plugin", "branch": "2043-plugin",
            "checkout": checkout, "tmp": root.path().join("tmp"), "parent": "parent",
            "sm_url": "http://127.0.0.1:8420", "proxy_port": 18700
        }}),
    )
    .unwrap();
    let output = Command::new("node")
        .arg(repo.join("scripts/opencode/judge-rules.acceptance.mjs"))
        .env("OPENCODE_TEST_CHECKOUT", &checkout)
        .env("LOCAL_AGENT_ID", "plugin-test")
        .env("LOCAL_JUDGE_URL", endpoint["url"].as_str().unwrap())
        .env("LOCAL_JUDGE_TOKEN", endpoint["token"].as_str().unwrap())
        .env_remove("SM_JUDGE_PLUGIN_LOG")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn quiet_event_stream_outlives_the_request_timeout() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        let mut buf = [0u8; 1024];
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = socket.read(&mut buf).unwrap();
            request.extend_from_slice(&buf[..n]);
        }
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
            )
            .unwrap();
        // A busy local model can go quiet for longer than any single request.
        thread::sleep(Duration::from_millis(1500));
        socket
            .write_all(b"data: {\"type\":\"session.status\"}\n\n")
            .unwrap();
    });
    let client = Client::new(port, "secret", Duration::from_secs(1)).unwrap();
    let mut stream = client.event_stream().unwrap();
    let event = events::read_event(&mut stream).unwrap().unwrap();
    assert_eq!(event["type"], "session.status");
    server.join().unwrap();
}

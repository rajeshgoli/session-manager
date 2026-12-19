#[cfg(target_os = "macos")]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
#[cfg(unix)]
use std::os::unix::{fs::PermissionsExt, process::CommandExt};
use std::{
    borrow::Cow,
    collections::HashMap,
    env, fs,
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, Condvar, Mutex, OnceLock, Weak,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::{test_isolation_active, AppConfig, RustCoreConfig};

const DEFAULT_SEND_KEYS_SETTLE_MS: f64 = 300.0;
const DEFAULT_SEND_KEYS_SETTLE_MAX_MS: f64 = 900.0;
const DEFAULT_SEND_KEYS_SETTLE_PER_KI_MS: f64 = 60.0;
const DEFAULT_SEND_KEYS_SETTLE_PER_EXTRA_LINE_MS: f64 = 15.0;
// Claude Code treats a large unbracketed input burst as a paste, collapses the
// first terminal read into a "[Pasted text]" placeholder, and on an idle
// session drops that placeholder at submit. Typing in small, spaced chunks
// keeps every read below its paste threshold. The threshold is on terminal
// reads, so the limit counts UTF-8 bytes; `send_keys_max_chunk_chars` keeps
// its historical name.
const DEFAULT_SEND_KEYS_MAX_CHUNK_BYTES: usize = 512;
const DEFAULT_SEND_KEYS_CHUNK_GAP_MS: f64 = 20.0;
// A Claude still starting up can read the typed text and its Enter as one
// paste. It then keeps the Enter as an invisible character, and the next
// Enter only strips it ("review and press Enter to send"). sm waits up to
// the echo window for Claude to show the typed text before pressing Enter.
// After each Enter, sm waits the check window for the composer to let go of
// the text, and presses Enter again at most this many times.
const CLAUDE_TEXT_ECHO_WINDOW: Duration = Duration::from_millis(3000);
const CLAUDE_SUBMIT_CHECK_WINDOW: Duration = Duration::from_millis(1000);
const CLAUDE_SUBMIT_CHECK_POLL: Duration = Duration::from_millis(50);
const CLAUDE_SUBMIT_MAX_RETRIES: usize = 3;
const CODEX_MODEL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_INITIAL_BRIEF_READY_TIMEOUT: Duration = Duration::from_secs(10);
// A resumed provider reloads its whole conversation before it takes input.
const RESTORE_READY_TIMEOUT: Duration = Duration::from_secs(30);
/// `agy` logs this when its composer attaches to a conversation.
const AGY_CONVERSATION_OPEN_LOG_MARKER: &str = "Streaming conversation ";

struct AgyStartupGate {
    cli_log: PathBuf,
    opens_at: Instant,
}

static AGY_STARTUP_GATES: OnceLock<Mutex<HashMap<String, AgyStartupGate>>> = OnceLock::new();
const DEFAULT_INITIAL_BRIEF_ACK_TIMEOUT: Duration = Duration::from_secs(30);
const SERVER_ANCHOR_SESSION: &str = "__sm_server_anchor";
const DEFAULT_TMUX_BINARY: &str = "tmux";
pub(crate) const SM_PASTE_BUFFER_PREFIX: &str = "sm-paste-";
static PASTE_BUFFER_COUNTER: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
#[path = "runtime_opencode_tests.rs"]
mod opencode_tests;
const SERVER_ANCHOR_COMMAND: &str = "sleep 315360000";
static SESSION_INPUT_LOCKS: OnceLock<Mutex<HashMap<String, Weak<SessionInputLock>>>> =
    OnceLock::new();

#[derive(Debug)]
struct SessionInputLock {
    held: Mutex<bool>,
    available: Condvar,
}

#[derive(Debug)]
pub struct SessionInputGuard {
    lock: Arc<SessionInputLock>,
}

impl Drop for SessionInputGuard {
    fn drop(&mut self) {
        if let Ok(mut held) = self.lock.held.lock() {
            *held = false;
            self.lock.available.notify_one();
        }
    }
}

#[derive(Debug, Clone)]
pub struct TmuxRuntime {
    opencode: Option<OpencodeRuntime>,
    /// Stable directory whose `sm` links to the serving install (sm#2523).
    client_shim_dir: Option<PathBuf>,
    socket_name: Option<String>,
    tmux_binary: String,
    custom_runtime_command: bool,
    claude_command: String,
    claude_args: Vec<String>,
    codex_command: String,
    codex_args: Vec<String>,
    codex_default_model: Option<String>,
    codex_fork_command: String,
    codex_fork_args: Vec<String>,
    codex_fork_default_model: Option<String>,
    codex_fork_event_schema_version: u32,
    codex_fork_control_tmux_fallback_enabled: bool,
    agy_command: String,
    agy_args: Vec<String>,
    agy_default_model: Option<String>,
    agy_default_effort: Option<String>,
    agy_app_data_dir: PathBuf,
    agy_hooks_dir: PathBuf,
    agy_model_cache_ttl_seconds: u64,
    agy_fallback_models: Vec<String>,
    tmux_native_scrollback: bool,
    tmux_history_limit: Option<u64>,
    prompt_mode: String,
    start_settle_ms: u64,
    initial_brief_ready_timeout: Duration,
    initial_brief_ack_timeout: Duration,
    send_keys_settle_ms: f64,
    send_keys_settle_max_ms: f64,
    send_keys_settle_per_ki_ms: f64,
    send_keys_settle_per_extra_line_ms: f64,
    send_keys_max_chunk_bytes: usize,
    send_keys_chunk_gap_ms: f64,
    claude_projects_roots: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
struct OpencodeRuntime {
    config: crate::opencode::OpencodeConfig,
    state_file: PathBuf,
    queue_dir: PathBuf,
}

/// Result of the conservative tmux teardown used by Codex-fork restore.
///
/// This is intentionally separate from `kill_session`: generic runtime callers
/// retain their existing behavior, while restore can distinguish authoritative
/// absence from a transport failure that leaves runtime liveness unknown.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // Introduced as the isolated prerequisite consumed by #1362.
pub(crate) enum RestoreTmuxTeardownOutcome {
    Killed,
    AlreadyAbsent,
    Inconclusive { reason: String },
}

/// Restore-only tmux liveness proof with transport ambiguity preserved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RestoreTmuxLivenessOutcome {
    Live,
    Absent,
    Inconclusive { reason: String },
}

/// The tmux server on one socket, as `list-sessions` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TmuxServerState {
    /// `<pid> <start_time>`: a different value is a different server.
    Up(String),
    /// Nothing listens on the socket.
    Down,
    Unknown(String),
}

#[derive(Clone)]
pub struct TmuxSessionSpec {
    pub session_id: String,
    pub session_credential: Option<String>,
    pub tmux_session: String,
    pub working_dir: String,
    pub log_file: PathBuf,
    pub provider: String,
    pub initial_message: Option<String>,
    /// Bypass argv prompt mode to deliver an already-verified spawn brief via
    /// tmux stdin, avoiding both command-line size limits and path races.
    pub force_initial_prompt_stdin: bool,
    /// A caller-generated Claude provider session UUID for a verified spawn
    /// brief.  It correlates the initial PTY submission with one transcript.
    pub claude_session_id: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CodexForkRuntimeArtifacts {
    pub event_stream_path: PathBuf,
    pub control_socket_path: PathBuf,
}

#[derive(Debug)]
pub enum CodexModelValidationError {
    Unsupported {
        requested: String,
        supported: Vec<String>,
    },
    DiscoveryUnavailable(String),
}

/// A verified initial-brief runtime launch failed strictly before any byte of
/// the brief was sent to the provider. When `teardown_confirmed` is true, no
/// successor runtime exists, so a deferred handoff can safely roll back
/// transferred work.
#[derive(Debug)]
pub struct PreSubmissionLaunchError {
    pub teardown_confirmed: bool,
    message: Option<String>,
    source: anyhow::Error,
}

impl PreSubmissionLaunchError {
    fn wrap(
        teardown_confirmed: bool,
        message: Option<String>,
        source: anyhow::Error,
    ) -> anyhow::Error {
        anyhow::Error::new(Self {
            teardown_confirmed,
            message,
            source,
        })
    }
}

impl std::fmt::Display for PreSubmissionLaunchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.message {
            Some(message) => formatter.write_str(message),
            None => write!(formatter, "{}", self.source),
        }
    }
}

impl std::error::Error for PreSubmissionLaunchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

/// A spawn brief reached the runtime but could not be proved accepted by its
/// provider. The immutable artifact remains recorded for recovery.
#[derive(Debug)]
pub enum InitialBriefDeliveryError {
    ProviderAcknowledgementUnavailable { provider: String },
    ProviderReadinessTimedOut { provider: String },
    DirectoryTrustBlocked { provider: String },
    ProviderAcceptanceTimedOut { provider: String },
    SessionExited { provider: String },
}

impl std::fmt::Display for InitialBriefDeliveryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ProviderAcknowledgementUnavailable { provider } => write!(
                formatter,
                "initial spawn brief delivery is unverified for {provider}: this provider has no equivalent provider-originated acknowledgement"
            ),
            Self::ProviderReadinessTimedOut { provider } => write!(
                formatter,
                "timed out waiting for {provider} to become ready for the initial spawn brief"
            ),
            Self::DirectoryTrustBlocked { provider } => write!(
                formatter,
                "{provider} is blocked on its folder-trust prompt; could not confirm 'Yes, I trust this folder' before the readiness timeout"
            ),
            Self::ProviderAcceptanceTimedOut { provider } => write!(
                formatter,
                "timed out waiting for {provider} to acknowledge the initial spawn brief; it was not resent to avoid duplicate work"
            ),
            Self::SessionExited { provider } => write!(
                formatter,
                "{provider} exited before the initial spawn brief could be delivered"
            ),
        }
    }
}

impl std::error::Error for InitialBriefDeliveryError {}

impl std::fmt::Display for CodexModelValidationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported {
                requested,
                supported,
            } => write!(
                formatter,
                "Unsupported Codex model: {requested}. Supported models: {}",
                supported.join(", ")
            ),
            Self::DiscoveryUnavailable(detail) => write!(
                formatter,
                "Could not validate the requested Codex model because model discovery failed: {detail}"
            ),
        }
    }
}

impl std::error::Error for CodexModelValidationError {}

/// A tmux client that starts a server daemonizes into that long-lived server.
/// macOS has no `pipe2`, so a pipe another thread is creating can be inherited
/// before it is marked close-on-exec; the server would then hold its write end
/// forever and that thread would wait for EOF indefinitely (sm#1432). Close
/// every inherited non-close-on-exec descriptor above stdio in the child.
/// Close-on-exec descriptors, including std's exec-error pipe, stay open.
fn close_inherited_descriptors_before_exec(command: &mut Command) {
    const MAX_SCANNED_DESCRIPTORS: u64 = 65_536;
    let scan_limit = nix::sys::resource::getrlimit(nix::sys::resource::Resource::RLIMIT_NOFILE)
        .map(|(soft, _)| soft)
        .unwrap_or(4_096)
        .min(MAX_SCANNED_DESCRIPTORS) as i32;
    // SAFETY: the hook runs between fork and exec and calls only fcntl and
    // close, which are async-signal-safe; it allocates nothing.
    unsafe {
        command.pre_exec(move || {
            for descriptor in 3..scan_limit {
                if let Ok(flags) = nix::fcntl::fcntl(descriptor, nix::fcntl::FcntlArg::F_GETFD) {
                    if flags & nix::libc::FD_CLOEXEC == 0 {
                        let _ = nix::unistd::close(descriptor);
                    }
                }
            }
            Ok(())
        });
    }
}

/// Production agents run on the default tmux socket, so a test that reaches it
/// could probe, anchor, type into, or kill a live agent. Under test isolation
/// the real tmux binary must be given a private socket. A fake tmux binary has
/// no server to protect.
pub(crate) fn refuse_default_tmux_socket_under_test_isolation(
    tmux_binary: &str,
    socket_name: Option<&str>,
) -> Result<()> {
    let has_private_socket = socket_name.is_some_and(|name| !name.trim().is_empty());
    if !has_private_socket && tmux_binary == DEFAULT_TMUX_BINARY && test_isolation_active() {
        bail!(
            "test isolation refuses the default tmux socket; give the test session \
             or rust_core config a tmux_socket_name"
        );
    }
    Ok(())
}

impl TmuxRuntime {
    pub fn from_config(config: &RustCoreConfig) -> Self {
        let test_isolation_root = crate::config::test_isolation_root_from_environment()
            .ok()
            .flatten();
        let agy_app_data_dir = test_isolation_root
            .as_ref()
            .map(|root| root.join("agy-app-data"))
            .unwrap_or_else(|| crate::sessions::expand_home("~/.gemini/antigravity-cli"));
        let agy_hooks_dir = test_isolation_root
            .as_ref()
            .map(|root| root.join("agy-hooks"))
            .unwrap_or_else(|| {
                crate::sessions::expand_home("~/.local/share/claude-sessions/agy-hooks")
            });
        Self {
            socket_name: config
                .tmux_socket_name
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned),
            tmux_binary: DEFAULT_TMUX_BINARY.to_owned(),
            custom_runtime_command: config
                .runtime_command
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .is_some(),
            claude_command: config
                .runtime_command
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("claude")
                .to_owned(),
            claude_args: Vec::new(),
            codex_command: "codex".to_owned(),
            codex_args: Vec::new(),
            codex_default_model: None,
            codex_fork_command: "codex".to_owned(),
            codex_fork_args: vec![
                "-c".to_owned(),
                "check_for_update_on_startup=false".to_owned(),
            ],
            codex_fork_default_model: None,
            codex_fork_event_schema_version: 2,
            codex_fork_control_tmux_fallback_enabled: true,
            agy_command: "agy".to_owned(),
            agy_args: vec![
                "--dangerously-skip-permissions".to_owned(),
                "--remote-control".to_owned(),
            ],
            agy_default_model: None,
            agy_default_effort: None,
            agy_app_data_dir,
            agy_hooks_dir,
            agy_model_cache_ttl_seconds: 60,
            agy_fallback_models: Vec::new(),
            tmux_native_scrollback: config.tmux_native_scrollback.unwrap_or(false),
            tmux_history_limit: config.tmux_history_limit.filter(|value| *value > 0),
            prompt_mode: config
                .runtime_prompt_mode
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("argv")
                .to_owned(),
            start_settle_ms: config.runtime_start_settle_ms.unwrap_or(300),
            initial_brief_ready_timeout: config
                .runtime_initial_brief_ready_timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(DEFAULT_INITIAL_BRIEF_READY_TIMEOUT),
            initial_brief_ack_timeout: config
                .runtime_initial_brief_ack_timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(DEFAULT_INITIAL_BRIEF_ACK_TIMEOUT),
            send_keys_settle_ms: finite_nonnegative_or_default(
                config.send_keys_settle_ms,
                DEFAULT_SEND_KEYS_SETTLE_MS,
            ),
            send_keys_settle_max_ms: finite_nonnegative_or_default(
                config.send_keys_settle_max_ms,
                DEFAULT_SEND_KEYS_SETTLE_MAX_MS,
            ),
            send_keys_settle_per_ki_ms: finite_nonnegative_or_default(
                config.send_keys_settle_per_ki_ms,
                DEFAULT_SEND_KEYS_SETTLE_PER_KI_MS,
            ),
            send_keys_settle_per_extra_line_ms: finite_nonnegative_or_default(
                config.send_keys_settle_per_extra_line_ms,
                DEFAULT_SEND_KEYS_SETTLE_PER_EXTRA_LINE_MS,
            ),
            send_keys_max_chunk_bytes: config
                .send_keys_max_chunk_chars
                .unwrap_or(DEFAULT_SEND_KEYS_MAX_CHUNK_BYTES)
                .max(1),
            send_keys_chunk_gap_ms: finite_nonnegative_or_default(
                config.send_keys_chunk_gap_ms,
                DEFAULT_SEND_KEYS_CHUNK_GAP_MS,
            ),
            claude_projects_roots: Vec::new(),
            opencode: None,
            client_shim_dir: None,
        }
    }

    pub fn from_app_config(config: &AppConfig) -> Self {
        let mut runtime = Self::from_config(&config.rust_core);
        // Absolute, because sessions run elsewhere and export it on PATH.
        runtime.client_shim_dir = crate::sessions::expand_home(&config.paths.state_file)
            .parent()
            .map(|state_dir| state_dir.join("bin"))
            .and_then(|shim_dir| std::path::absolute(shim_dir).ok());
        runtime.opencode = Some(OpencodeRuntime {
            config: config.opencode.clone(),
            state_file: crate::sessions::expand_home(&config.paths.state_file),
            queue_dir: crate::sessions::expand_home(
                &config.queue_runner_state_dir().to_string_lossy(),
            ),
        });
        if config.rust_core.tmux_native_scrollback.is_none() {
            runtime.tmux_native_scrollback = config.tmux.native_scrollback;
        }
        if config.rust_core.tmux_history_limit.is_none() {
            runtime.tmux_history_limit = config.tmux.history_limit.filter(|value| *value > 0);
        }
        if config
            .rust_core
            .runtime_command
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .is_none()
        {
            runtime.claude_command = config.claude.command.clone();
            runtime.claude_args = config.claude.args.clone();
        }
        runtime.codex_command = config.codex.command.clone();
        runtime.codex_args = config.codex.args.clone();
        runtime.codex_default_model = config.codex.default_model.clone();
        runtime.codex_fork_command = config.codex_fork.command.clone();
        runtime.codex_fork_args = config.codex_fork.args.clone();
        runtime.codex_fork_default_model = config.codex_fork.default_model.clone();
        runtime.codex_fork_event_schema_version = config.codex_fork.event_schema_version;
        runtime.codex_fork_control_tmux_fallback_enabled =
            config.codex_fork.control_tmux_fallback_enabled;
        runtime.agy_command = config.agy.command.clone();
        runtime.agy_args = config.agy.args.clone();
        runtime.agy_default_model = config.agy.default_model.clone();
        runtime.agy_default_effort = config.agy.default_effort.clone();
        runtime.agy_app_data_dir = crate::sessions::expand_home(&config.agy.app_data_dir);
        runtime.agy_hooks_dir = crate::sessions::expand_home(&config.agy.hooks_dir);
        runtime.agy_model_cache_ttl_seconds = config.agy.model_cache_ttl_seconds;
        runtime.agy_fallback_models = config.agy.fallback_models.clone();
        runtime
    }

    #[cfg(test)]
    pub(crate) fn with_tmux_binary_for_test(mut self, tmux_binary: impl Into<String>) -> Self {
        self.tmux_binary = tmux_binary.into();
        self
    }

    pub fn with_claude_transcript_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.claude_projects_roots = roots;
        self
    }

    /// The directory a managed session puts first on PATH to find `sm`.
    ///
    /// A session keeps its PATH for life, but the serving install moves: an
    /// agent restarting from its ticket worktree installs there, and that
    /// worktree is deleted when the ticket closes. The shim directory is stable
    /// and every server repoints its `sm` at its own install, so a session
    /// spawned during that window follows the service home (sm#2523). Falls back
    /// to the install directory when the shim cannot be written.
    pub fn session_client_dir(&self) -> Option<PathBuf> {
        let install_dir = env::current_exe()
            .ok()
            .and_then(|server| managed_client_dir(&server))?;
        let Some(shim_dir) = self.client_shim_dir.as_deref() else {
            return Some(install_dir);
        };
        match point_client_shim(shim_dir, &install_dir) {
            Ok(()) => Some(shim_dir.to_path_buf()),
            Err(error) => {
                eprintln!(
                    "could not point sm shim {} at {}: {error:#}",
                    shim_dir.display(),
                    install_dir.display()
                );
                Some(install_dir)
            }
        }
    }

    /// Point the shim at this server's install once its `sm` exists.
    ///
    /// The restart script installs `sm` beside the server only after the new
    /// server passes its health checks, so on a fresh checkout there is
    /// nothing to point at during startup. Wait for it in the background, once
    /// per process, rather than leave the shim on the previous install until
    /// something spawns.
    pub fn point_client_shim_when_installed(&self) {
        static STARTED: OnceLock<()> = OnceLock::new();
        if self.client_shim_dir.is_none() || STARTED.set(()).is_err() {
            return;
        }
        let runtime = self.clone();
        thread::spawn(move || {
            let deadline = Instant::now() + CLIENT_SHIM_INSTALL_WAIT;
            while runtime.session_client_dir().as_deref() != runtime.client_shim_dir.as_deref() {
                if Instant::now() >= deadline {
                    return;
                }
                thread::sleep(Duration::from_secs(5));
            }
        });
    }

    pub fn socket_name(&self) -> Option<&str> {
        self.socket_name.as_deref()
    }

    pub fn codex_fork_control_tmux_fallback_enabled(&self) -> bool {
        self.codex_fork_control_tmux_fallback_enabled
    }

    pub fn validate_codex_fork_model(&self, requested: &str, working_dir: &Path) -> Result<()> {
        self.validate_codex_fork_model_with_timeout(
            requested,
            working_dir,
            CODEX_MODEL_DISCOVERY_TIMEOUT,
        )
    }

    fn validate_codex_fork_model_with_timeout(
        &self,
        requested: &str,
        working_dir: &Path,
        timeout: Duration,
    ) -> Result<()> {
        let supported = self.session_models_with_timeout("codex-fork", working_dir, timeout)?;
        if supported.iter().any(|model| model == requested) {
            return Ok(());
        }
        Err(CodexModelValidationError::Unsupported {
            requested: requested.to_owned(),
            supported,
        }
        .into())
    }

    /// Offer current model choices while keeping prior saved launches valid on supported providers.
    pub fn session_models(&self, provider: &str, working_dir: &Path) -> Result<Vec<String>> {
        let mut models =
            self.session_models_with_timeout(provider, working_dir, CODEX_MODEL_DISCOVERY_TIMEOUT)?;
        if matches!(provider, "codex" | "codex-fork")
            && models.iter().any(|model| model == "gpt-6.3-astra")
        {
            models.retain(|model| model != "gpt-6.2-astra");
        }
        Ok(models)
    }

    fn session_models_with_timeout(
        &self,
        provider: &str,
        working_dir: &Path,
        timeout: Duration,
    ) -> Result<Vec<String>> {
        if provider == "opencode" {
            let record = self
                .opencode
                .as_ref()
                .and_then(|config| crate::local_model::live(&config.queue_dir))
                .map(|host| host.record())
                .transpose()?
                .flatten();
            return Ok(record
                .filter(|record| record.state == "ready")
                .map(|record| vec![record.identifier])
                .unwrap_or_default());
        }
        if provider == "claude" {
            return Ok(vec![
                "fable".into(),
                "sonnet".into(),
                "opus".into(),
                "opus[1m]".into(),
                "haiku".into(),
            ]);
        }
        if provider == "agy" {
            return self.agy_session_models(working_dir, timeout);
        }
        let (executable_name, arguments) = match provider {
            "codex" => (&self.codex_command, &self.codex_args),
            "codex-fork" => (&self.codex_fork_command, &self.codex_fork_args),
            _ => anyhow::bail!("Unsupported provider"),
        };
        let executable = resolve_launch_command(executable_name, working_dir)
            .map_err(|error| CodexModelValidationError::DiscoveryUnavailable(error.to_string()))?;
        let mut command = Command::new(executable);
        command
            .args(arguments)
            .args(["debug", "models"])
            .current_dir(working_dir);
        let output = command_output_with_timeout(command, timeout)
            .map_err(|error| CodexModelValidationError::DiscoveryUnavailable(error.to_string()))?;
        if !output.status.success() {
            let detail = String::from_utf8_lossy(&output.stderr);
            let detail = truncate_for_error(detail.trim(), 500);
            let detail = if detail.is_empty() {
                format!("model catalog command exited with {}", output.status)
            } else {
                format!(
                    "model catalog command exited with {}: {detail}",
                    output.status
                )
            };
            return Err(CodexModelValidationError::DiscoveryUnavailable(detail).into());
        }

        let catalog: Value = serde_json::from_slice(&output.stdout).map_err(|error| {
            CodexModelValidationError::DiscoveryUnavailable(format!(
                "model catalog returned invalid JSON: {error}"
            ))
        })?;
        let supported = catalog
            .get("models")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                CodexModelValidationError::DiscoveryUnavailable(
                    "model catalog response is missing the models array".to_owned(),
                )
            })?
            .iter()
            .filter(|model| model.get("visibility").and_then(Value::as_str) == Some("list"))
            .filter_map(|model| model.get("slug").and_then(Value::as_str))
            .fold(Vec::new(), |mut models, slug| {
                if !models.iter().any(|model| model == slug) {
                    models.push(slug.to_owned());
                }
                models
            });
        if supported.is_empty() {
            return Err(CodexModelValidationError::DiscoveryUnavailable(
                "model catalog returned no selectable models".to_owned(),
            )
            .into());
        }
        Ok(supported)
    }

    pub fn allows_restore_without_resume_id(&self, provider: &str) -> bool {
        provider == "claude" && self.custom_runtime_command
    }

    pub fn startup_settle_duration(&self) -> Duration {
        Duration::from_millis(self.start_settle_ms)
    }

    pub fn agy_app_data_dir(&self) -> &Path {
        &self.agy_app_data_dir
    }

    #[cfg(test)]
    pub(crate) fn with_agy_app_data_dir(mut self, dir: PathBuf) -> Self {
        self.agy_app_data_dir = dir;
        self
    }

    pub fn for_socket_name(&self, socket_name: Option<&str>) -> Self {
        let mut runtime = self.clone();
        runtime.socket_name = socket_name
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned);
        runtime
    }

    pub fn codex_fork_runtime_artifacts(
        &self,
        spec: &TmuxSessionSpec,
    ) -> Result<Option<CodexForkRuntimeArtifacts>> {
        if spec.provider != "codex-fork" {
            return Ok(None);
        }
        let (event_stream_path, control_socket_path) = codex_fork_artifact_paths(spec)?;
        Ok(Some(CodexForkRuntimeArtifacts {
            event_stream_path,
            control_socket_path,
        }))
    }

    /// Host launcher only: the command owns the wall and must never be replaced
    /// with a provider command executed directly by tmux.
    #[cfg(target_os = "macos")]
    pub(crate) fn create_opencode_serve_window(
        &self,
        spec: &TmuxSessionSpec,
        script: &Path,
        log: &Path,
    ) -> Result<()> {
        if spec.provider != "opencode" || self.session_exists(&spec.tmux_session)? {
            bail!("opencode host launch needs an absent opencode tmux session");
        }
        if !Path::new(&spec.working_dir).is_dir() {
            bail!("working dir does not exist: {}", spec.working_dir);
        }
        self.ensure_server_anchor()?;
        let command = format!("exec /bin/bash {}", shell_quote_path(script));
        self.create_session_with_bootstrap(spec, &command)
            .map_err(|(error, _)| error)?;
        let main = format!("{}:main", spec.tmux_session);
        let result = (|| {
            self.run_tmux(["rename-window", "-t", &main, "serve"])?;
            self.pipe_host_window(&format!("{}:serve", spec.tmux_session), log)
        })();
        if result.is_err() {
            let _ = self.kill_session(&spec.tmux_session);
        }
        result
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn create_opencode_attach_window(
        &self,
        spec: &TmuxSessionSpec,
        script: &Path,
    ) -> Result<()> {
        self.opencode_attach_window(spec, script, false)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn replace_opencode_attach_window(
        &self,
        spec: &TmuxSessionSpec,
        script: &Path,
    ) -> Result<()> {
        self.opencode_attach_window(spec, script, true)
    }

    #[cfg(target_os = "macos")]
    fn opencode_attach_window(
        &self,
        spec: &TmuxSessionSpec,
        script: &Path,
        replace: bool,
    ) -> Result<()> {
        let target = format!("{}:agent", spec.tmux_session);
        let command = format!("exec /bin/bash {}", shell_quote_path(script));
        match self.opencode_window_alive(&spec.tmux_session, "agent")? {
            Some(true) if !replace => return Ok(()),
            Some(_) => self.run_tmux([
                "respawn-window",
                "-k",
                "-t",
                &target,
                "-c",
                &spec.working_dir,
                &command,
            ])?,
            None => self.run_tmux([
                "new-window",
                "-d",
                "-t",
                &spec.tmux_session,
                "-n",
                "agent",
                "-c",
                &spec.working_dir,
                &command,
            ])?,
        }
        self.pipe_host_window(&target, &spec.log_file)?;
        self.run_tmux(["select-window", "-t", &target])
    }

    /// Replace only the human viewer; the provider server remains alive.
    #[cfg(target_os = "macos")]
    pub(crate) fn pause_opencode_attach_window(&self, spec: &TmuxSessionSpec) -> Result<()> {
        let target = format!("{}:agent", spec.tmux_session);
        self.run_tmux([
            "respawn-window",
            "-k",
            "-t",
            &target,
            "-c",
            &spec.working_dir,
            "exec /bin/sleep 86400",
        ])
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn opencode_serve_alive(&self, session: &str) -> Result<bool> {
        Ok(self.opencode_window_alive(session, "serve")? == Some(true))
    }

    #[cfg(target_os = "macos")]
    fn opencode_window_alive(&self, session: &str, window: &str) -> Result<Option<bool>> {
        let output = self
            .tmux_command([
                "list-panes",
                "-s",
                "-t",
                session,
                "-F",
                "#{window_name}:#{pane_dead}",
            ])?
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()?;
        if !output.status.success() {
            bail!(
                "opencode window probe failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )
        }
        for line in String::from_utf8(output.stdout)?.lines() {
            if let Some((name, dead)) = line.split_once(':') {
                if name == window {
                    return match dead {
                        "0" => Ok(Some(true)),
                        "1" => Ok(Some(false)),
                        _ => bail!("invalid tmux pane liveness"),
                    };
                }
            }
        }
        Ok(None)
    }

    #[cfg(target_os = "macos")]
    fn pipe_host_window(&self, target: &str, log: &Path) -> Result<()> {
        if let Some(parent) = log.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(log)?;
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.nlink() != 1
            || metadata.uid() != unsafe { libc::geteuid() }
        {
            bail!("opencode window log must be an independent host file");
        }
        let command = format!("cat >> {}", shell_quote_path(log));
        self.run_tmux(["pipe-pane", "-t", target, &command])
    }

    pub fn create_session(&self, spec: &TmuxSessionSpec) -> Result<()> {
        let target_absent_before_launch = if spec.force_initial_prompt_stdin {
            match self.probe_session_for_restore(&spec.tmux_session) {
                RestoreTmuxLivenessOutcome::Live => {
                    return Err(PreSubmissionLaunchError::wrap(
                        false,
                        None,
                        anyhow::anyhow!("tmux session already exists: {}", spec.tmux_session),
                    ));
                }
                RestoreTmuxLivenessOutcome::Absent => true,
                RestoreTmuxLivenessOutcome::Inconclusive { .. } => {
                    if self
                        .session_exists(&spec.tmux_session)
                        .map_err(|error| PreSubmissionLaunchError::wrap(false, None, error))?
                    {
                        return Err(PreSubmissionLaunchError::wrap(
                            false,
                            None,
                            anyhow::anyhow!("tmux session already exists: {}", spec.tmux_session),
                        ));
                    }
                    false
                }
            }
        } else {
            if self.session_exists(&spec.tmux_session)? {
                bail!("tmux session already exists: {}", spec.tmux_session);
            }
            false
        };
        let pre_submit_never_started = |error: anyhow::Error| {
            if spec.force_initial_prompt_stdin {
                PreSubmissionLaunchError::wrap(target_absent_before_launch, None, error)
            } else {
                error
            }
        };
        if !Path::new(&spec.working_dir).is_dir() {
            return Err(pre_submit_never_started(anyhow::anyhow!(
                "working dir does not exist: {}",
                spec.working_dir
            )));
        }
        if let Some(parent) = spec.log_file.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create log dir {}", parent.display()))
                .map_err(pre_submit_never_started)?;
        }
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&spec.log_file)
            .with_context(|| format!("failed to prepare log file {}", spec.log_file.display()))
            .map_err(pre_submit_never_started)?;

        let agy_remote_control_stdin_prompt = spec.provider == "agy"
            && !spec.force_initial_prompt_stdin
            && agy_args_enable_remote_control(&self.agy_args)
            && spec
                .initial_message
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty());
        let prompt_mode = if spec.force_initial_prompt_stdin || agy_remote_control_stdin_prompt {
            "stdin".to_owned()
        } else {
            self.prompt_mode.to_ascii_lowercase()
        };
        if prompt_mode != "argv" && prompt_mode != "stdin" {
            return Err(pre_submit_never_started(anyhow::anyhow!(
                "unsupported runtime prompt mode: {}",
                self.prompt_mode
            )));
        }
        let has_initial_stdin_prompt = initial_stdin_prompt(spec, &prompt_mode).is_some();

        let mut command = self
            .launch_command(spec, &prompt_mode)
            .map_err(pre_submit_never_started)?;
        let client_dir = self.session_client_dir();
        if spec.provider != "shell" {
            command = managed_session_command(
                &command,
                &spec.session_id,
                spec.session_credential.as_deref(),
                client_dir.as_deref(),
            );
        }

        self.ensure_server_anchor()
            .map_err(pre_submit_never_started)?;
        self.register_agy_startup_gate(spec);

        let create_result = if self.tmux_history_limit.is_some()
            || (self.socket_name.is_some() && self.tmux_native_scrollback)
        {
            self.create_session_with_bootstrap(spec, &command)
        } else {
            let result = self.run_tmux([
                "new-session",
                "-d",
                "-s",
                spec.tmux_session.as_str(),
                "-c",
                spec.working_dir.as_str(),
                command.as_str(),
            ]);
            if result.is_ok() {
                self.ensure_server_options();
            }
            result.map_err(|error| {
                let confirmed_absent = matches!(
                    self.probe_session_for_restore(&spec.tmux_session),
                    RestoreTmuxLivenessOutcome::Absent
                );
                (error, confirmed_absent)
            })
        };
        if let Err((error, teardown_confirmed)) = create_result {
            let error = if has_initial_stdin_prompt && is_tmux_session_gone_error(&error) {
                anyhow::anyhow!("tmux session exited before initial prompt could be delivered")
            } else {
                error
            };
            return Err(if spec.force_initial_prompt_stdin {
                PreSubmissionLaunchError::wrap(teardown_confirmed, None, error)
            } else {
                error
            });
        }

        if let Err((error, pre_submission)) = self.attach_session_log(spec, &prompt_mode) {
            // Capture the rendered provider state before teardown; the pipe-pane
            // log alone is a stream of terminal repaint sequences.
            let snapshot = spec.log_file.with_extension("failed-spawn.txt");
            let snapshot_saved = spec.force_initial_prompt_stdin
                && self
                    .capture_pane_text(&spec.tmux_session)
                    .is_some_and(|pane| {
                        fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(&snapshot)
                            .and_then(|mut file| {
                                std::io::Write::write_all(&mut file, pane.as_bytes())
                            })
                            .is_ok()
                    });
            let acceptance_unknown = error.chain().any(|cause| {
                matches!(
                    cause.downcast_ref::<InitialBriefDeliveryError>(),
                    Some(InitialBriefDeliveryError::ProviderAcceptanceTimedOut { .. })
                )
            });
            let teardown_confirmed = if !acceptance_unknown {
                matches!(
                    self.teardown_session_for_restore(&spec.tmux_session),
                    RestoreTmuxTeardownOutcome::Killed | RestoreTmuxTeardownOutcome::AlreadyAbsent
                )
            } else {
                false
            };
            return Err(
                if spec.force_initial_prompt_stdin && pre_submission && !acceptance_unknown {
                    let message = snapshot_saved.then(|| {
                        format!(
                            "initial brief launch failed; provider pane retained at {}",
                            snapshot.display()
                        )
                    });
                    PreSubmissionLaunchError::wrap(teardown_confirmed, message, error)
                } else if snapshot_saved {
                    error.context(format!(
                        "initial brief launch failed; provider pane retained at {}",
                        snapshot.display()
                    ))
                } else {
                    error
                },
            );
        }
        Ok(())
    }

    /// This runtime, launching Claude under `name` (`claude --name`). A name
    /// set at launch spares the session a `/rename` later, which would make
    /// Claude re-cache the whole conversation.
    pub fn with_claude_display_name(&self, name: &str) -> Self {
        let mut runtime = self.clone();
        runtime.claude_args.push("--name".to_owned());
        runtime.claude_args.push(name.to_owned());
        runtime
    }

    pub fn restore_session(
        &self,
        spec: &TmuxSessionSpec,
        provider: &str,
        resume_id: Option<&str>,
    ) -> Result<()> {
        let mut runtime = self.clone();
        if let Some(resume_id) = resume_id.map(str::trim).filter(|value| !value.is_empty()) {
            match provider {
                "claude" => {
                    runtime.claude_args.push("--resume".to_owned());
                    runtime.claude_args.push(resume_id.to_owned());
                }
                "codex-fork" => {
                    runtime.codex_fork_args =
                        prepend_arg_pair("resume", resume_id, &runtime.codex_fork_args);
                }
                "codex" => {
                    runtime.codex_args = prepend_arg_pair("resume", resume_id, &runtime.codex_args);
                }
                "agy" => {
                    runtime.agy_args.push("--conversation".to_owned());
                    runtime.agy_args.push(resume_id.to_owned());
                }
                _ => {}
            };
        }
        let mut spec = spec.clone();
        spec.initial_message = None;
        runtime.create_session(&spec)
    }

    pub fn send_input(&self, tmux_session: &str, text: &str) -> Result<bool> {
        self.send_input_for_provider(tmux_session, "", text)
    }

    pub fn send_input_for_provider(
        &self,
        tmux_session: &str,
        provider: &str,
        text: &str,
    ) -> Result<bool> {
        let _guard = self.lock_session_input(tmux_session)?;
        self.send_input_while_locked_for_provider(tmux_session, provider, text)
    }

    pub fn send_input_while_locked(&self, tmux_session: &str, text: &str) -> Result<bool> {
        self.send_input_while_locked_for_provider(tmux_session, "", text)
    }

    pub fn send_input_while_locked_for_provider(
        &self,
        tmux_session: &str,
        provider: &str,
        text: &str,
    ) -> Result<bool> {
        if !self.session_exists(tmux_session)? {
            return Ok(false);
        }
        self.send_text_then_enter_for_provider(tmux_session, provider, text)?;
        Ok(true)
    }

    pub fn send_urgent_input(
        &self,
        tmux_session: &str,
        text: &str,
        background_claude_task: bool,
    ) -> Result<bool> {
        self.send_urgent_input_for_provider(tmux_session, "", text, background_claude_task)
    }

    pub fn send_urgent_input_for_provider(
        &self,
        tmux_session: &str,
        provider: &str,
        text: &str,
        background_claude_task: bool,
    ) -> Result<bool> {
        let _guard = self.lock_session_input(tmux_session)?;
        self.send_urgent_input_while_locked(tmux_session, provider, text, background_claude_task)
    }

    fn send_urgent_input_while_locked(
        &self,
        tmux_session: &str,
        provider: &str,
        text: &str,
        background_claude_task: bool,
    ) -> Result<bool> {
        if !self.session_exists(tmux_session)? {
            return Ok(false);
        }
        if background_claude_task {
            self.send_key(tmux_session, "C-b")?;
            let _ = self.wait_for_prompt(tmux_session, Duration::from_millis(300));
        }
        self.send_key(tmux_session, "Escape")?;
        let _ = self.wait_for_prompt(tmux_session, Duration::from_millis(300));
        self.send_text_then_enter_for_provider(tmux_session, provider, text)?;
        Ok(true)
    }

    /// Process-wide registry key for one tmux session on this runtime's socket.
    fn session_registry_key(&self, tmux_session: &str) -> String {
        format!(
            "{}:{tmux_session}",
            self.socket_name.as_deref().unwrap_or("default")
        )
    }

    pub fn lock_session_input(&self, tmux_session: &str) -> Result<SessionInputGuard> {
        let key = self.session_registry_key(tmux_session);
        let lock = {
            let mut locks = SESSION_INPUT_LOCKS
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .map_err(|_| anyhow::anyhow!("session input lock registry poisoned"))?;
            locks.retain(|_, lock| lock.strong_count() > 0);
            if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
                lock
            } else {
                let lock = Arc::new(SessionInputLock {
                    held: Mutex::new(false),
                    available: Condvar::new(),
                });
                locks.insert(key, Arc::downgrade(&lock));
                lock
            }
        };
        let mut held = lock
            .held
            .lock()
            .map_err(|_| anyhow::anyhow!("session input lock poisoned"))?;
        while *held {
            held = lock
                .available
                .wait(held)
                .map_err(|_| anyhow::anyhow!("session input lock poisoned"))?;
        }
        *held = true;
        drop(held);
        Ok(SessionInputGuard { lock })
    }

    pub fn clear_session(
        &self,
        tmux_session: &str,
        clear_command: &str,
        prompt: Option<&str>,
        wake_completed: bool,
    ) -> Result<bool> {
        self.clear_session_for_provider(tmux_session, "", clear_command, prompt, wake_completed)
    }

    pub fn clear_session_for_provider(
        &self,
        tmux_session: &str,
        provider: &str,
        clear_command: &str,
        prompt: Option<&str>,
        wake_completed: bool,
    ) -> Result<bool> {
        let _guard = self.lock_session_input(tmux_session)?;
        if !self.session_exists(tmux_session)? {
            return Ok(false);
        }
        if wake_completed {
            self.send_key(tmux_session, "Enter")?;
            let _ = self.wait_for_prompt(tmux_session, Duration::from_secs_f64(3.0));
        }

        self.send_key(tmux_session, "Escape")?;
        let _ = self.wait_for_prompt(tmux_session, Duration::from_secs_f64(3.0));

        let pre_reset_pane = (clear_command == "/new")
            .then(|| self.capture_pane_text(tmux_session))
            .flatten();
        self.send_text_then_enter_for_provider(tmux_session, provider, clear_command)?;
        if clear_command == "/new" {
            // Codex redraws and reinitializes its composer after `/new`. Its
            // full-screen prompt is not the bare `>` recognized by Claude's
            // prompt waiter. Require both a changed frame and a composer at the
            // live cursor row so transcript prompts cannot satisfy readiness.
            while !self.wait_for_codex_composer(
                tmux_session,
                pre_reset_pane.as_deref(),
                Duration::from_secs(10),
            ) {
                // `/new` has already destroyed the prior turn. Keep the input
                // lock and retry readiness until the new composer appears,
                // unless the tmux session itself has gone away.
                if !self.session_exists(tmux_session)? {
                    return Ok(false);
                }
            }
        } else {
            let _ = self.wait_for_prompt(tmux_session, Duration::from_secs_f64(5.0));
        }

        if let Some(prompt) = prompt.map(str::trim).filter(|value| !value.is_empty()) {
            self.send_text_then_enter_for_provider(tmux_session, provider, prompt)?;
        }
        Ok(true)
    }

    pub fn kill_session(&self, tmux_session: &str) -> Result<bool> {
        if !self.session_exists(tmux_session)? {
            return Ok(false);
        }
        self.run_tmux(["kill-session", "-t", tmux_session])?;
        Ok(true)
    }

    /// Tear down a restore target without a racy existence preflight.
    ///
    /// Only tmux's explicit absent-target responses establish absence. A
    /// missing socket is inconclusive: it is emitted for both a cold named
    /// server and a live server whose socket pathname was accidentally
    /// removed.
    #[allow(dead_code)] // Introduced as the isolated prerequisite consumed by #1362.
    pub(crate) fn teardown_session_for_restore(
        &self,
        tmux_session: &str,
    ) -> RestoreTmuxTeardownOutcome {
        // tmux otherwise accepts a unique prefix or pattern. A destructive
        // restore teardown must act only on the exact durable target.
        let exact_target = format!("={tmux_session}");
        match self.run_tmux(["kill-session", "-t", exact_target.as_str()]) {
            Ok(()) => RestoreTmuxTeardownOutcome::Killed,
            Err(error) if is_tmux_restore_target_absent_error(&error) => {
                RestoreTmuxTeardownOutcome::AlreadyAbsent
            }
            Err(error) => RestoreTmuxTeardownOutcome::Inconclusive {
                reason: error.to_string(),
            },
        }
    }

    /// Probe only the exact restore target without collapsing transport errors
    /// into absence. Generic `session_exists` behavior remains unchanged.
    pub(crate) fn probe_session_for_restore(
        &self,
        tmux_session: &str,
    ) -> RestoreTmuxLivenessOutcome {
        let exact_target = format!("={tmux_session}");
        let output = match self
            .tmux_command(["has-session", "-t", exact_target.as_str()])
            .and_then(|mut command| Ok(command.stderr(Stdio::piped()).output()?))
        {
            Ok(output) => output,
            Err(error) => {
                return RestoreTmuxLivenessOutcome::Inconclusive {
                    reason: format!("failed to run tmux has-session: {error}"),
                };
            }
        };
        if output.status.success() {
            return RestoreTmuxLivenessOutcome::Live;
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("can't find session") {
            RestoreTmuxLivenessOutcome::Absent
        } else {
            RestoreTmuxLivenessOutcome::Inconclusive {
                reason: format!("tmux has-session failed: {}", stderr.trim()),
            }
        }
    }

    /// Which tmux server answers on this socket (sm#2735): its pid and start
    /// time, so a server that crashed and came back reads as a new one.
    pub fn tmux_server_state(&self) -> TmuxServerState {
        let output = match self
            .tmux_command(["list-sessions", "-F", "#{pid} #{start_time}"])
            .and_then(|mut command| Ok(command.stderr(Stdio::piped()).output()?))
        {
            Ok(output) => output,
            Err(error) => return TmuxServerState::Unknown(format!("{error:#}")),
        };
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            return match stdout.lines().map(str::trim).find(|line| !line.is_empty()) {
                Some(identity) => TmuxServerState::Up(identity.to_owned()),
                None => TmuxServerState::Unknown("tmux listed no sessions".to_owned()),
            };
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("no server running") || stderr.contains("error connecting to") {
            TmuxServerState::Down
        } else {
            TmuxServerState::Unknown(stderr.trim().to_owned())
        }
    }

    /// Keep a configured shared tmux server under an SM-owned neutral argv.
    ///
    /// tmux retains the argv of the command that first created its server. If
    /// that command names an agent session, process cleanup can mistake the
    /// server itself for that agent and kill every session on the socket. The
    /// anchor also keeps the server reachable after the last agent exits.
    pub(crate) fn ensure_server_anchor(&self) -> Result<()> {
        if self.socket_name.is_none() {
            return Ok(());
        }
        self.ensure_recovery_server_anchor()
    }

    /// After a proven reboot, prepare even the default socket for an exact probe.
    pub(crate) fn ensure_recovery_server_anchor(&self) -> Result<()> {
        let exact_anchor = format!("={SERVER_ANCHOR_SESSION}");
        if self
            .tmux_command(["has-session", "-t", exact_anchor.as_str()])?
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .with_context(|| "failed to check tmux server anchor")?
            .success()
        {
            return Ok(());
        }

        let anchor_cwd = env::temp_dir();
        let create_result = self.run_tmux([
            "new-session",
            "-d",
            "-s",
            SERVER_ANCHOR_SESSION,
            "-n",
            "anchor",
            "-c",
            anchor_cwd.to_string_lossy().as_ref(),
            SERVER_ANCHOR_COMMAND,
        ]);
        if create_result.is_ok() {
            return Ok(());
        }

        // Another concurrent creator may have won between the exact check and
        // `new-session`. Verify the invariant instead of parsing localized
        // duplicate-session stderr.
        if self
            .tmux_command(["has-session", "-t", exact_anchor.as_str()])?
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .with_context(|| "failed to verify tmux server anchor after create race")?
            .success()
        {
            return Ok(());
        }
        create_result
    }

    pub fn set_status_bar(&self, tmux_session: &str, friendly_name: &str) -> Result<bool> {
        if !self.session_exists(tmux_session)? {
            return Ok(false);
        }
        let status_left = format!("[{friendly_name}] ");
        self.run_tmux([
            "set-option",
            "-t",
            tmux_session,
            "status-left",
            status_left.as_str(),
        ])?;
        Ok(true)
    }

    pub fn session_exists(&self, tmux_session: &str) -> Result<bool> {
        let output = self
            .tmux_command(["has-session", "-t", tmux_session])?
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .with_context(|| "failed to run tmux has-session")?;
        Ok(output.status.success())
    }

    fn create_session_with_bootstrap(
        &self,
        spec: &TmuxSessionSpec,
        command: &str,
    ) -> std::result::Result<(), (anyhow::Error, bool)> {
        self.run_tmux([
            "new-session",
            "-d",
            "-s",
            spec.tmux_session.as_str(),
            "-c",
            spec.working_dir.as_str(),
            "-n",
            "__sm_bootstrap",
        ])
        .map_err(|error| {
            let confirmed_absent = matches!(
                self.probe_session_for_restore(&spec.tmux_session),
                RestoreTmuxLivenessOutcome::Absent
            );
            (error, confirmed_absent)
        })?;

        let result = (|| {
            self.ensure_server_options();
            if let Some(history_limit) = self.tmux_history_limit {
                let history_limit = history_limit.to_string();
                self.run_tmux([
                    "set-option",
                    "-t",
                    spec.tmux_session.as_str(),
                    "history-limit",
                    history_limit.as_str(),
                ])?;
            }
            self.run_tmux([
                "new-window",
                "-d",
                "-t",
                spec.tmux_session.as_str(),
                "-n",
                "main",
                "-c",
                spec.working_dir.as_str(),
                command,
            ])?;
            let bootstrap_window = format!("{}:__sm_bootstrap", spec.tmux_session);
            self.run_tmux(["kill-window", "-t", bootstrap_window.as_str()])?;
            let main_window = format!("{}:main", spec.tmux_session);
            self.run_tmux(["select-window", "-t", main_window.as_str()])?;
            Ok(())
        })();

        if let Err(error) = result {
            let teardown_confirmed = matches!(
                self.teardown_session_for_restore(&spec.tmux_session),
                RestoreTmuxTeardownOutcome::Killed | RestoreTmuxTeardownOutcome::AlreadyAbsent
            );
            return Err((error, teardown_confirmed));
        }
        Ok(())
    }

    fn ensure_server_options(&self) {
        if self.socket_name.is_none() {
            return;
        }
        let _ = self.run_tmux(["set-option", "-g", "focus-events", "on"]);
        // sm names the agent in its own chrome and gives it one window, so tmux's
        // status line only repeats ids and costs a row (#2577).
        let _ = self.run_tmux(["set-option", "-g", "status", "off"]);
        // Claude Code and Codex label links with OSC 8; tmux forwards those only to
        // clients whose terminal has the hyperlinks feature, and the web terminal does (#2592).
        // Only our own wildcard entry covers the web terminal; another terminal's
        // hyperlinks entry does not.
        if !self
            .server_option("terminal-features")
            .lines()
            .any(|entry| entry.trim() == "*:hyperlinks")
        {
            let _ = self.run_tmux(["set-option", "-as", "terminal-features", ",*:hyperlinks"]);
        }
        if !self.tmux_native_scrollback {
            return;
        }
        if self
            .server_option("terminal-overrides")
            .contains("smcup@:rmcup@")
        {
            return;
        }
        let _ = self.run_tmux([
            "set-option",
            "-as",
            "terminal-overrides",
            ",*:smcup@:rmcup@",
        ]);
    }

    /// A global server option's value, or empty when tmux cannot say.
    fn server_option(&self, name: &str) -> String {
        self.tmux_command(["show-options", "-gqv", name])
            .ok()
            .and_then(|mut command| {
                command
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .output()
                    .ok()
            })
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).to_string())
            .unwrap_or_default()
    }

    fn pane_in_mode(&self, tmux_session: &str) -> Option<i32> {
        let output = self
            .tmux_command([
                "display-message",
                "-p",
                "-t",
                tmux_session,
                "#{pane_in_mode}",
            ])
            .ok()?
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        match String::from_utf8_lossy(&output.stdout).trim() {
            "0" => Some(0),
            "1" => Some(1),
            _ => None,
        }
    }

    pub fn pane_title(&self, tmux_session: &str) -> Option<String> {
        let output = self
            .tmux_command(["display-message", "-p", "-t", tmux_session, "#{pane_title}"])
            .ok()?
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    fn exit_copy_mode_if_needed(&self, tmux_session: &str) {
        if self.pane_in_mode(tmux_session) == Some(1) {
            let _ = self.run_tmux(["send-keys", "-t", tmux_session, "-X", "cancel"]);
        }
    }

    fn send_text_then_enter_for_provider(
        &self,
        tmux_session: &str,
        provider: &str,
        text: &str,
    ) -> Result<()> {
        // Spawn briefs go byte-for-byte inside a bracketed paste, where a CR
        // cannot submit; typed/queued messages go through `typeable_text`,
        // which also strips raw ESC so untrusted text cannot close a bracketed
        // paste early.
        let text = typeable_text(text);
        let text = text.as_ref();
        if provider.eq_ignore_ascii_case("agy") {
            while self.agy_startup_conversation_pending(tmux_session) {
                thread::sleep(Duration::from_millis(50));
            }
            self.paste_bracketed_text(tmux_session, text)?;
        } else {
            self.send_text(tmux_session, text)?;
        }
        let echoed = self.wait_for_claude_text_echo(tmux_session, text);
        thread::sleep(self.compute_settle_delay(text));
        self.send_key(tmux_session, "Enter")?;
        for _ in 0..CLAUDE_SUBMIT_MAX_RETRIES {
            if !self.claude_composer_keeps_text(tmux_session, text, echoed) {
                break;
            }
            self.send_key(tmux_session, "Enter")?;
        }
        Ok(())
    }

    /// On a Claude composer, wait until it shows `text`: Claude has then read
    /// the text, so the Enter that follows arrives as its own keypress.
    /// Returns whether it did. A frame whose cursor is outside the composer
    /// is Claude mid-redraw, so the wait goes on; a pane with no Claude
    /// composer at all, including Codex, returns false at once.
    fn wait_for_claude_text_echo(&self, tmux_session: &str, text: &str) -> bool {
        let deadline = Instant::now() + CLAUDE_TEXT_ECHO_WINDOW;
        loop {
            let Some((pane, (_, cursor_y))) = self
                .capture_pane_text(tmux_session)
                .zip(self.pane_cursor_position(tmux_session))
            else {
                return false;
            };
            let pane = claude_pane_without_side_art(&pane);
            if claude_composer_rows(&pane).is_none() {
                return false;
            }
            if claude_composer_holds_text(&pane, cursor_y, text) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(CLAUDE_SUBMIT_CHECK_POLL);
        }
    }

    /// True when Claude's live composer still ends with `text` once the
    /// check window has passed. Any other pane, including Codex, is false.
    ///
    /// After Claude has echoed the text (`echoed`), only a composer seen
    /// without it twice in a row means the Enter landed. A capture taken
    /// while Claude redraws, with the cursor parked outside the composer,
    /// proves nothing; treating it as a submit left a handoff brief unsent
    /// (#2013). A frame with no composer at all counts as empty: Claude has
    /// replaced it, as with the `/btw` side panel, where another Enter
    /// closes the panel before it answers (#2143). Another Enter on an empty
    /// Claude composer does nothing.
    fn claude_composer_keeps_text(&self, tmux_session: &str, text: &str, echoed: bool) -> bool {
        let deadline = Instant::now() + CLAUDE_SUBMIT_CHECK_WINDOW;
        let mut cleared_frames = 0;
        loop {
            let held = self
                .capture_pane_text(tmux_session)
                .zip(self.pane_cursor_position(tmux_session))
                .and_then(|(pane, (_, cursor_y))| {
                    let pane = claude_pane_without_side_art(&pane);
                    if claude_composer_rows(&pane).is_none() {
                        return Some(false);
                    }
                    claude_live_composer(&pane, cursor_y)
                        .map(|composer| composer_holds_text(&composer, text))
                });
            match held {
                Some(true) => cleared_frames = 0,
                Some(false) => {
                    cleared_frames += 1;
                    if !echoed || cleared_frames >= 2 {
                        return false;
                    }
                }
                None if !echoed => return false,
                None => cleared_frames = 0,
            }
            if Instant::now() >= deadline {
                return true;
            }
            thread::sleep(CLAUDE_SUBMIT_CHECK_POLL);
        }
    }

    fn send_text(&self, tmux_session: &str, text: &str) -> Result<()> {
        self.exit_copy_mode_if_needed(tmux_session);
        for (index, chunk) in split_send_text_chunks(text, self.send_keys_max_chunk_bytes)
            .into_iter()
            .enumerate()
        {
            if index > 0 {
                thread::sleep(duration_from_millis(self.send_keys_chunk_gap_ms));
            }
            self.run_tmux(["send-keys", "-t", tmux_session, "-l", "--", chunk])?;
        }
        Ok(())
    }

    /// Deliver `text` as one bracketed paste through a temporary named tmux
    /// buffer (`load-buffer` + `paste-buffer -p -r -d`).
    ///
    /// `-r` preserves LF verbatim instead of converting `\n` to `\r`, and `-p`
    /// wraps the buffer in `\x1b[200~`..`\x1b[201~` when the pane has enabled
    /// bracketed paste mode. `agy` enables bracketed paste at startup; sending
    /// unbracketed chunks both re-renders on every character (minutes for a
    /// long prompt) and lets Option-key Unicode like `≤` (`U+2264`) trigger
    /// composer cursor shortcuts (#2765).
    fn paste_bracketed_text(&self, tmux_session: &str, text: &str) -> Result<()> {
        self.exit_copy_mode_if_needed(tmux_session);
        if text.is_empty() {
            return Ok(());
        }
        let buffer_name = next_paste_buffer_name();
        self.load_buffer(&buffer_name, text.as_bytes())?;
        let paste_result = self.run_tmux([
            "paste-buffer",
            "-p",
            "-r",
            "-d",
            "-b",
            buffer_name.as_str(),
            "-t",
            tmux_session,
        ]);
        if paste_result.is_err() {
            let _ = self.delete_buffer(&buffer_name);
        }
        paste_result
    }

    fn load_buffer(&self, buffer_id: &str, bytes: &[u8]) -> Result<()> {
        let mut child = self
            .tmux_command(["load-buffer", "-b", buffer_id, "-"])?
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| "failed to spawn tmux load-buffer")?;
        let write_result = if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(bytes)
        } else {
            Ok(())
        };
        let output = child
            .wait_with_output()
            .with_context(|| "failed to wait for tmux load-buffer")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("tmux load-buffer failed: {}", stderr.trim());
        }
        write_result.with_context(|| "failed to write tmux load-buffer stdin")?;
        Ok(())
    }

    fn send_key(&self, tmux_session: &str, key: &str) -> Result<()> {
        self.run_tmux(["send-keys", "-t", tmux_session, key])
    }

    fn wait_for_prompt(&self, tmux_session: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.capture_pane_last_line(tmux_session).as_deref() == Some(">") {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn wait_for_codex_composer(
        &self,
        tmux_session: &str,
        pre_reset_pane: Option<&str>,
        timeout: Duration,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.codex_composer_is_ready(tmux_session, pre_reset_pane) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn codex_composer_is_ready(&self, tmux_session: &str, pre_reset_pane: Option<&str>) -> bool {
        let cursor = match self
            .tmux_command(["display-message", "-p", "-t", tmux_session, "#{cursor_y}"])
            .and_then(|mut command| {
                Ok(command
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .output()?)
            }) {
            Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout)
                .trim()
                .parse::<usize>()
                .ok(),
            _ => None,
        };
        let Some(cursor) = cursor else {
            return false;
        };
        self.capture_pane_text(tmux_session)
            .is_some_and(|text| codex_composer_after_reset(&text, cursor, pre_reset_pane))
    }

    pub fn capture_pane_text(&self, tmux_session: &str) -> Option<String> {
        let output = self
            .tmux_command(["capture-pane", "-p", "-t", tmux_session])
            .ok()?
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&output.stdout).to_string())
    }

    fn capture_pane_styled_text(&self, tmux_session: &str) -> Option<String> {
        let output = self
            .tmux_command(["capture-pane", "-p", "-e", "-t", tmux_session])
            .ok()?
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&output.stdout).to_string())
    }

    pub fn accept_codex_directory_trust_prompt(&self, tmux_session: &str) -> Result<bool> {
        let _guard = self.lock_session_input(tmux_session)?;
        if !self.session_exists(tmux_session)? {
            return Ok(false);
        }
        let Some(pane) = self.capture_pane_text(tmux_session) else {
            return Ok(false);
        };
        if !is_codex_directory_trust_prompt(&pane) {
            return Ok(false);
        }
        self.send_key(tmux_session, "Enter")?;
        Ok(true)
    }

    pub fn session_input_ready(&self, tmux_session: &str, provider: &str) -> bool {
        match provider {
            "codex" | "codex-fork" => self.codex_composer_is_ready(tmux_session, None),
            "claude" => self.claude_empty_composer_pane(tmux_session).is_some(),
            "opencode" => self.opencode_input_ready(tmux_session).unwrap_or(false),
            "agy" => self.agy_composer_is_ready(tmux_session),
            _ => false,
        }
    }

    fn opencode_input_ready(&self, tmux_session: &str) -> Result<bool> {
        let Some(config) = &self.opencode else {
            return Ok(false);
        };
        let sessions =
            crate::sessions::SessionStore::new(config.state_file.clone()).list_sessions(false)?;
        let mut matches = sessions.iter().filter(|record| {
            record.provider == "opencode"
                && record.tmux_session == tmux_session
                && record.tmux_socket_name == self.socket_name
                && record.provider_resume_id.is_some()
        });
        let Some(record) = matches.next() else {
            return Ok(false);
        };
        if matches.next().is_some() {
            return Ok(false);
        }
        crate::opencode::launch::LaunchFiles::reopen(
            &config.config,
            record
                .opencode
                .as_ref()
                .context("Opencode binding missing")?,
        )?
        .client(Duration::from_secs(5))?
        .ready()
    }

    pub fn session_has_attached_clients(&self, tmux_session: &str) -> Result<bool> {
        let output = self
            .tmux_command(["list-clients", "-t", tmux_session, "-F", "#{client_name}"])?
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .context("failed to list tmux clients")?;
        if !output.status.success() {
            return Ok(false);
        }
        Ok(!String::from_utf8_lossy(&output.stdout).trim().is_empty())
    }

    pub fn capture_pane_tail(&self, tmux_session: &str, lines: usize) -> Option<String> {
        if lines == 0 {
            return Some(String::new());
        }
        let start = format!("-{}", lines.min(500));
        let output = self
            .tmux_command([
                "capture-pane",
                "-p",
                "-S",
                start.as_str(),
                "-t",
                tmux_session,
            ])
            .ok()?
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        Some(tail_text_lines(
            &String::from_utf8_lossy(&output.stdout),
            lines,
        ))
    }

    pub fn send_key_input(&self, tmux_session: &str, key: &str) -> Result<bool> {
        let _guard = self.lock_session_input(tmux_session)?;
        self.send_key_input_while_locked(tmux_session, key)
    }

    pub fn send_key_input_while_locked(&self, tmux_session: &str, key: &str) -> Result<bool> {
        if !self.session_exists(tmux_session)? {
            return Ok(false);
        }
        self.send_key(tmux_session, key)?;
        Ok(true)
    }

    pub fn list_buffer_ids(&self) -> Result<Vec<String>> {
        let output = self
            .tmux_command(["list-buffers", "-F", "#{buffer_name}"])?
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .with_context(|| "failed to list tmux buffers")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("no buffers") {
                return Ok(Vec::new());
            }
            bail!("tmux list-buffers failed: {}", stderr.trim());
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(ToOwned::to_owned)
            .collect())
    }

    pub fn read_buffer(&self, buffer_id: &str) -> Result<String> {
        let output = self
            .tmux_command(["show-buffer", "-b", buffer_id])?
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .with_context(|| "failed to read tmux buffer")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("tmux show-buffer failed: {}", stderr.trim());
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    pub fn delete_buffer(&self, buffer_id: &str) -> Result<()> {
        self.run_tmux(["delete-buffer", "-b", buffer_id])
    }

    fn capture_pane_last_line(&self, tmux_session: &str) -> Option<String> {
        let text = self.capture_pane_text(tmux_session)?;
        pane_last_line(&text)
    }

    fn run_tmux<'a>(&self, args: impl IntoIterator<Item = &'a str>) -> Result<()> {
        let output = self
            .tmux_command(args)?
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .with_context(|| "failed to run tmux")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("tmux command failed: {}", stderr.trim());
        }
        Ok(())
    }

    pub(crate) fn tmux_command<'a>(
        &self,
        args: impl IntoIterator<Item = &'a str>,
    ) -> Result<Command> {
        refuse_default_tmux_socket_under_test_isolation(
            &self.tmux_binary,
            self.socket_name.as_deref(),
        )?;
        let args = args.into_iter().collect::<Vec<_>>();
        let mut command = Command::new(&self.tmux_binary);
        if let Some(socket_name) = &self.socket_name {
            command.arg("-L").arg(socket_name);
        }
        if args
            .first()
            .is_some_and(|verb| matches!(*verb, "new-session" | "start-server"))
        {
            close_inherited_descriptors_before_exec(&mut command);
        }
        command.args(args);
        Ok(command)
    }

    fn launch_command(&self, spec: &TmuxSessionSpec, prompt_mode: &str) -> Result<String> {
        if spec.provider == "shell" {
            return Ok("exec env -u SESSION_MANAGER_ID -u CLAUDE_SESSION_MANAGER_ID -u SM_SESSION_CREDENTIAL -u CLAUDECODE /bin/zsh -l".into());
        }
        let mut parts = match spec.provider.as_str() {
            "claude" => command_parts(&self.claude_command, &self.claude_args),
            "codex" => command_parts(&self.codex_command, &self.codex_args),
            "codex-fork" => self.codex_fork_command_parts(spec)?,
            "agy" => self.agy_command_parts(spec)?,
            provider => bail!("Rust runtime does not support provider {provider}"),
        };
        if spec.provider == "claude" {
            if let Some(provider_session_id) = spec
                .claude_session_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                parts.push("--session-id".to_owned());
                parts.push(shell_quote(provider_session_id));
            }
        }
        let model = spec
            .model
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| {
                if spec.provider == "codex" {
                    self.codex_default_model
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                } else if spec.provider == "codex-fork" {
                    self.codex_fork_default_model
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                } else if spec.provider == "agy" {
                    self.agy_default_model
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                } else {
                    None
                }
            });
        if let Some(model) = model {
            parts.push("--model".to_owned());
            parts.push(shell_quote(model));
        }
        let effort = spec
            .reasoning_effort
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| {
                if spec.provider == "agy" {
                    self.agy_default_effort
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                } else {
                    None
                }
            });
        if let Some(effort) = effort {
            if matches!(spec.provider.as_str(), "claude" | "agy") {
                parts.push("--effort".to_owned());
                parts.push(shell_quote(effort));
            } else {
                parts.push("-c".to_owned());
                parts.push(shell_quote(&format!("model_reasoning_effort={effort}")));
            }
        }
        if prompt_mode == "argv" {
            if let Some(initial_message) = spec
                .initial_message
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                if spec.provider == "agy" {
                    if !agy_args_enable_remote_control(&self.agy_args) {
                        parts.push("--prompt-interactive".to_owned());
                        parts.push(shell_quote(initial_message));
                    }
                } else {
                    parts.push("--".to_owned());
                    parts.push(shell_quote(initial_message));
                }
            }
        }
        Ok(parts.join(" "))
    }

    fn codex_fork_command_parts(&self, spec: &TmuxSessionSpec) -> Result<Vec<String>> {
        validate_launch_command(&self.codex_fork_command, Path::new(&spec.working_dir))?;
        let (event_stream_path, control_socket_path) = codex_fork_artifact_paths(spec)?;
        prepare_codex_fork_runtime_artifacts(&event_stream_path, &control_socket_path)?;
        let mut parts = executable_command_parts(&self.codex_fork_command, &self.codex_fork_args);
        parts.extend([
            "--event-stream".to_owned(),
            shell_quote_path(&event_stream_path),
            "--event-schema-version".to_owned(),
            shell_quote(&self.codex_fork_event_schema_version.to_string()),
            "--control-socket".to_owned(),
            shell_quote_path(&control_socket_path),
        ]);
        Ok(parts)
    }

    fn agy_command_parts(&self, spec: &TmuxSessionSpec) -> Result<Vec<String>> {
        let executable =
            resolve_agy_launch_command(&self.agy_command, Path::new(&spec.working_dir))?;
        let executable_str = executable.to_string_lossy().into_owned();
        let (filtered_args, merged_settings) =
            prepare_agy_settings_args(&self.agy_args, &spec.working_dir, &self.agy_hooks_dir)?;
        let mut parts = executable_command_parts(&executable_str, &filtered_args);
        if !agy_args_specify_log_file(&filtered_args) {
            if let Some(cli_log_path) = agy_cli_log_path(&spec.log_file, &spec.session_id) {
                prepare_agy_cli_log_artifact(&cli_log_path)?;
                parts.push("--log-file".to_owned());
                parts.push(shell_quote_path(&cli_log_path));
            }
        }
        if let Some(settings_json) = merged_settings {
            parts.push("--settings".to_owned());
            parts.push(shell_quote(&settings_json));
        }
        Ok(parts)
    }

    fn agy_session_models(&self, working_dir: &Path, timeout: Duration) -> Result<Vec<String>> {
        type AgyModelCache = Mutex<HashMap<String, (Instant, Vec<String>)>>;
        static CACHE: OnceLock<AgyModelCache> = OnceLock::new();
        let executable = resolve_agy_launch_command(&self.agy_command, working_dir)
            .map_err(|error| CodexModelValidationError::DiscoveryUnavailable(error.to_string()))?;
        let cache_key = executable.to_string_lossy().into_owned();
        let ttl = Duration::from_secs(self.agy_model_cache_ttl_seconds);
        if ttl > Duration::ZERO {
            if let Ok(cache) = CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock() {
                if let Some((captured_at, models)) = cache.get(&cache_key) {
                    if captured_at.elapsed() < ttl && !models.is_empty() {
                        return Ok(models.clone());
                    }
                }
            }
        }
        let mut command = Command::new(&executable);
        command.arg("models").current_dir(working_dir);
        let output = match command_output_with_timeout(command, timeout) {
            Ok(output) if output.status.success() => output,
            Ok(output) => {
                if !self.agy_fallback_models.is_empty() {
                    return Ok(self.agy_fallback_models.clone());
                }
                let detail = String::from_utf8_lossy(&output.stderr);
                let detail = truncate_for_error(detail.trim(), 500);
                return Err(CodexModelValidationError::DiscoveryUnavailable(format!(
                    "agy models exited with {}: {detail}",
                    output.status
                ))
                .into());
            }
            Err(error) => {
                if !self.agy_fallback_models.is_empty() {
                    return Ok(self.agy_fallback_models.clone());
                }
                return Err(
                    CodexModelValidationError::DiscoveryUnavailable(error.to_string()).into(),
                );
            }
        };
        let models = parse_agy_models_output(&String::from_utf8_lossy(&output.stdout));
        if models.is_empty() {
            if !self.agy_fallback_models.is_empty() {
                return Ok(self.agy_fallback_models.clone());
            }
            return Err(CodexModelValidationError::DiscoveryUnavailable(
                "agy models returned no selectable models".to_owned(),
            )
            .into());
        }
        if ttl > Duration::ZERO {
            if let Ok(mut cache) = CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock() {
                cache.insert(cache_key, (Instant::now(), models.clone()));
            }
        }
        Ok(models)
    }

    /// Remember that the `agy` about to launch discards input until its startup
    /// conversation opens.
    ///
    /// With `--remote-control`, `agy` draws a usable-looking composer, then
    /// about two seconds later opens a fresh conversation that silently drops
    /// any prompt submitted before it (sm#2821). The pane does not show the
    /// switch, but the per-launch CLI log does. An operator's own `--log-file`
    /// is not gated: it is not reset per launch, so old lines would match.
    fn register_agy_startup_gate(&self, spec: &TmuxSessionSpec) {
        if spec.provider != "agy" {
            return;
        }
        let cli_log = (agy_args_enable_remote_control(&self.agy_args)
            && !agy_args_specify_log_file(&self.agy_args))
        .then(|| agy_cli_log_path(&spec.log_file, &spec.session_id))
        .flatten();
        let Ok(mut gates) = AGY_STARTUP_GATES
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
        else {
            return;
        };
        let now = Instant::now();
        gates.retain(|_, gate| now < gate.opens_at);
        let key = self.session_registry_key(&spec.tmux_session);
        match cli_log {
            Some(cli_log) => {
                // Open before the readiness wait gives up, so an `agy` that
                // never opens a startup conversation still gets its prompt.
                let opens_at = now + self.initial_brief_ready_timeout.mul_f64(0.8);
                gates.insert(key, AgyStartupGate { cli_log, opens_at });
            }
            None => {
                gates.remove(&key);
            }
        }
    }

    /// Whether a just-launched `agy` would still discard submitted input.
    fn agy_startup_conversation_pending(&self, tmux_session: &str) -> bool {
        let Some(Ok(mut gates)) = AGY_STARTUP_GATES.get().map(|gates| gates.lock()) else {
            return false;
        };
        let key = self.session_registry_key(tmux_session);
        let Some(gate) = gates.get(&key) else {
            return false;
        };
        let pending = Instant::now() < gate.opens_at
            && !fs::read(&gate.cli_log).is_ok_and(|log| {
                String::from_utf8_lossy(&log).contains(AGY_CONVERSATION_OPEN_LOG_MARKER)
            });
        if !pending {
            gates.remove(&key);
        }
        pending
    }

    fn agy_composer_is_ready(&self, tmux_session: &str) -> bool {
        if self.agy_startup_conversation_pending(tmux_session) {
            return false;
        }
        let Some(pane) = self.capture_pane_text(tmux_session) else {
            return false;
        };
        if agy_pane_composer_needs_styled_check(&pane) {
            let Some(styled_pane) = self.capture_pane_styled_text(tmux_session) else {
                return false;
            };
            if !agy_pane_composer_is_ready(&pane, Some(&styled_pane)) {
                return false;
            }
        } else if !agy_pane_composer_is_ready(&pane, None) {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
        self.capture_pane_text(tmux_session)
            .is_some_and(|confirmed| confirmed == pane)
    }

    fn wait_for_agy_initial_brief_acceptance(
        &self,
        tmux_session: &str,
        monitor: &AgyInitialBriefMonitor,
        prompt: &str,
    ) -> Result<()> {
        let deadline = Instant::now() + self.initial_brief_ack_timeout;
        loop {
            if monitor.has_accepted(prompt) {
                return Ok(());
            }
            if !self.session_exists(tmux_session)? {
                return Err(InitialBriefDeliveryError::SessionExited {
                    provider: "agy".to_owned(),
                }
                .into());
            }
            if Instant::now() >= deadline {
                return Err(InitialBriefDeliveryError::ProviderAcceptanceTimedOut {
                    provider: "agy".to_owned(),
                }
                .into());
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn attach_session_log(
        &self,
        spec: &TmuxSessionSpec,
        prompt_mode: &str,
    ) -> std::result::Result<(), (anyhow::Error, bool)> {
        let initial_stdin_prompt = initial_stdin_prompt(spec, prompt_mode);
        let pipe_command = format!("cat >> {}", shell_quote_path(&spec.log_file));
        if let Err(error) = self.run_tmux([
            "pipe-pane",
            "-t",
            spec.tmux_session.as_str(),
            pipe_command.as_str(),
        ]) {
            if initial_stdin_prompt.is_some() && is_tmux_session_gone_error(&error) {
                return Err((
                    anyhow::anyhow!("tmux session exited before initial prompt could be delivered"),
                    true,
                ));
            }
            return Err((error, true));
        }

        if let Some(initial_message) = initial_stdin_prompt {
            if spec.force_initial_prompt_stdin {
                self.deliver_verified_initial_brief(spec, initial_message)?;
            } else {
                if spec.provider == "agy" {
                    self.wait_for_initial_brief_readiness(&spec.tmux_session, "agy")
                        .map_err(|error| (error, true))?;
                } else {
                    thread::sleep(Duration::from_millis(self.start_settle_ms));
                }
                match self.send_input_for_provider(
                    &spec.tmux_session,
                    &spec.provider,
                    initial_message,
                ) {
                    Ok(true) => {}
                    Ok(false) => {
                        return Err((
                            anyhow::anyhow!(
                                "tmux session exited before initial prompt could be delivered"
                            ),
                            false,
                        ));
                    }
                    Err(error) if is_tmux_session_gone_error(&error) => {
                        return Err((
                            anyhow::anyhow!(
                                "tmux session exited before initial prompt could be delivered"
                            ),
                            false,
                        ));
                    }
                    Err(error) => return Err((error, false)),
                }
            }
        }
        Ok(())
    }

    /// Deliver an immutable spawn brief only after the provider exposes a
    /// usable composer, and only report success after provider-side evidence.
    ///
    /// This deliberately does not retry after submission: a missing event can
    /// mean the first submission was accepted, so another paste could run the
    /// brief twice.
    ///
    /// The `bool` in `Err((error, pre_submission))` is `true` only when the
    /// failure occurred strictly before any byte of the brief was sent to tmux.
    fn deliver_verified_initial_brief(
        &self,
        spec: &TmuxSessionSpec,
        prompt: &str,
    ) -> std::result::Result<(), (anyhow::Error, bool)> {
        let _guard = self
            .lock_session_input(&spec.tmux_session)
            .map_err(|error| (error, true))?;

        match spec.provider.as_str() {
            "codex-fork" => {
                self.wait_for_initial_brief_readiness(&spec.tmux_session, &spec.provider)
                    .map_err(|error| (error, true))?;
                let artifacts = self
                    .codex_fork_runtime_artifacts(spec)
                    .map_err(|error| (error, true))?
                    .expect("codex-fork must have runtime artifacts");
                let initial_event_offset = fs::metadata(&artifacts.event_stream_path)
                    .map(|metadata| metadata.len())
                    .unwrap_or(0);
                if !self
                    .session_exists(&spec.tmux_session)
                    .map_err(|error| (error, true))?
                {
                    return Err((
                        InitialBriefDeliveryError::SessionExited {
                            provider: spec.provider.clone(),
                        }
                        .into(),
                        true,
                    ));
                }
                // An unframed burst lets Codex absorb Enter as a pasted newline.
                // Delimit the paste so submission is a separate input event.
                self.run_tmux([
                    "send-keys",
                    "-t",
                    &spec.tmux_session,
                    "-l",
                    "--",
                    "\x1b[200~",
                ])
                .map_err(|error| (error, false))?;
                // tmux parses a trailing semicolon in an argument as a command
                // separator even with send-keys -l. Hex input preserves every
                // byte, including semicolons at a chunk boundary.
                for chunk in prompt
                    .as_bytes()
                    .chunks(self.send_keys_max_chunk_bytes.max(1))
                {
                    let mut args = vec![
                        "send-keys".to_owned(),
                        "-t".to_owned(),
                        spec.tmux_session.clone(),
                        "-H".to_owned(),
                    ];
                    args.extend(chunk.iter().map(|byte| format!("{byte:02x}")));
                    self.run_tmux(args.iter().map(String::as_str))
                        .map_err(|error| (error, false))?;
                    thread::sleep(duration_from_millis(self.send_keys_chunk_gap_ms));
                }
                self.run_tmux([
                    "send-keys",
                    "-t",
                    &spec.tmux_session,
                    "-l",
                    "--",
                    "\x1b[201~",
                ])
                .map_err(|error| (error, false))?;
                thread::sleep(self.compute_settle_delay(prompt));
                self.run_tmux(["send-keys", "-t", &spec.tmux_session, "-H", "0d"])
                    .map_err(|error| (error, false))?;
                self.wait_for_codex_fork_initial_brief_acceptance(
                    &spec.tmux_session,
                    &artifacts.event_stream_path,
                    initial_event_offset,
                    prompt,
                )
                .map_err(|error| (error, false))
            }
            "claude" => {
                if self
                    .session_has_attached_clients(&spec.tmux_session)
                    .map_err(|error| (error, true))?
                {
                    return Err((
                        anyhow::anyhow!(
                            "refusing to submit the initial Claude spawn brief while a tmux client is attached"
                        ),
                        true,
                    ));
                }
                let provider_session_id = spec.claude_session_id.as_deref().ok_or_else(|| {
                    (
                        InitialBriefDeliveryError::ProviderAcknowledgementUnavailable {
                            provider: "claude".to_owned(),
                        }
                        .into(),
                        true,
                    )
                })?;
                if self.claude_projects_roots.is_empty() {
                    return Err((
                        InitialBriefDeliveryError::ProviderAcknowledgementUnavailable {
                            provider: "claude".to_owned(),
                        }
                        .into(),
                        true,
                    ));
                }
                self.wait_for_initial_brief_readiness(&spec.tmux_session, "claude")
                    .map_err(|error| (error, true))?;
                // Claude 2.1.280 creates its transcript only when the first
                // user turn is submitted, so the transcript cannot gate
                // readiness. Record any transcript an older Claude already
                // wrote so acceptance counts only turns appended after it.
                let transcript = ClaudeInitialBriefTranscript::before_submission(
                    &self.claude_projects_roots,
                    &spec.working_dir,
                    provider_session_id,
                );
                // The input lock coordinates session-manager writers, but a
                // human tmux client can attach while waiting for Claude to
                // finish startup. Check again at the send boundary so an
                // immutable brief is never pasted into an observed session.
                if self
                    .session_has_attached_clients(&spec.tmux_session)
                    .map_err(|error| (error, true))?
                {
                    return Err((
                        anyhow::anyhow!(
                            "refusing to submit the initial Claude spawn brief while a tmux client is attached"
                        ),
                        true,
                    ));
                }
                // Frame the entire brief as one paste. Unbracketed input can
                // be split/dropped by Claude's paste detection, especially for
                // long or multiline briefs (#1892).
                self.run_tmux([
                    "send-keys",
                    "-t",
                    &spec.tmux_session,
                    "-l",
                    "--",
                    "\u{1b}[200~",
                ])
                .map_err(|error| (error, false))?;
                self.send_text(&spec.tmux_session, prompt)
                    .map_err(|error| (error, false))?;
                self.run_tmux([
                    "send-keys",
                    "-t",
                    &spec.tmux_session,
                    "-l",
                    "--",
                    "\u{1b}[201~",
                ])
                .map_err(|error| (error, false))?;
                thread::sleep(self.compute_settle_delay(prompt));
                // Submit with a literal carriage return so this path does not
                // depend on tmux's negotiated encoding of the named Enter key.
                self.run_tmux(["send-keys", "-t", &spec.tmux_session, "-H", "0d"])
                    .map_err(|error| (error, false))?;
                self.wait_for_claude_initial_brief_acceptance(
                    &spec.tmux_session,
                    &transcript,
                    prompt,
                )
                .map_err(|error| (error, false))
            }
            "agy" => {
                if self
                    .session_has_attached_clients(&spec.tmux_session)
                    .map_err(|error| (error, true))?
                {
                    return Err((
                        anyhow::anyhow!(
                            "refusing to submit the initial agy spawn brief while a tmux client is attached"
                        ),
                        true,
                    ));
                }
                self.wait_for_initial_brief_readiness(&spec.tmux_session, "agy")
                    .map_err(|error| (error, true))?;
                if self
                    .session_has_attached_clients(&spec.tmux_session)
                    .map_err(|error| (error, true))?
                {
                    return Err((
                        anyhow::anyhow!(
                            "refusing to submit the initial agy spawn brief while a tmux client is attached"
                        ),
                        true,
                    ));
                }
                let monitor = AgyInitialBriefMonitor::before_submission(
                    &spec.session_id,
                    &self.agy_app_data_dir,
                    &spec.working_dir,
                );
                self.paste_bracketed_text(&spec.tmux_session, prompt)
                    .map_err(|error| (error, false))?;
                thread::sleep(self.compute_settle_delay(prompt));
                self.run_tmux(["send-keys", "-t", &spec.tmux_session, "-H", "0d"])
                    .map_err(|error| (error, false))?;
                self.wait_for_agy_initial_brief_acceptance(&spec.tmux_session, &monitor, prompt)
                    .map_err(|error| (error, false))
            }
            _ => Err((
                InitialBriefDeliveryError::ProviderAcknowledgementUnavailable {
                    provider: spec.provider.clone(),
                }
                .into(),
                true,
            )),
        }
    }

    fn claude_empty_composer_pane(&self, tmux_session: &str) -> Option<String> {
        let captured = self.capture_pane_text(tmux_session)?;
        let pane = claude_pane_without_side_art(&captured);
        if !claude_composer_layout_is_candidate(&pane) {
            return None;
        }
        let (cursor_x, cursor_y) = self.pane_cursor_position(tmux_session)?;
        if !claude_empty_composer_cursor(&pane, cursor_x, cursor_y) {
            return None;
        }
        let composer = pane.lines().nth(cursor_y)?.trim_start();
        if claude_composer_has_inline_text(composer) {
            let styled_pane = self.capture_pane_styled_text(tmux_session)?;
            if !claude_capture_frames_match(&captured, &styled_pane) {
                return None;
            }
            let styled_line = styled_pane.lines().nth(cursor_y)?;
            let plain_line = pane.lines().nth(cursor_y)?;
            if !claude_styled_composer_has_dim_suggestion(plain_line, styled_line) {
                return None;
            }
        }
        let confirmed_cursor = self.pane_cursor_position(tmux_session)?;
        let confirmed_pane = self.capture_pane_text(tmux_session)?;
        if confirmed_cursor != (cursor_x, cursor_y) || confirmed_pane != captured {
            return None;
        }
        Some(confirmed_pane)
    }

    fn pane_cursor_position(&self, tmux_session: &str) -> Option<(usize, usize)> {
        let output = self
            .tmux_command([
                "display-message",
                "-p",
                "-t",
                tmux_session,
                "#{cursor_x},#{cursor_y}",
            ])
            .ok()?
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let cursor = String::from_utf8_lossy(&output.stdout);
        let (x, y) = cursor.trim().split_once(',')?;
        Some((x.parse().ok()?, y.parse().ok()?))
    }

    /// Wait until a restored provider's composer accepts input, allowing at
    /// least `RESTORE_READY_TIMEOUT` for it to reload its conversation.
    pub fn wait_for_restore_readiness(&self, tmux_session: &str, provider: &str) -> Result<()> {
        let mut runtime = self.clone();
        runtime.initial_brief_ready_timeout = runtime
            .initial_brief_ready_timeout
            .max(RESTORE_READY_TIMEOUT);
        runtime.wait_for_initial_brief_readiness(tmux_session, provider)
    }

    /// Wait, up to the initial-brief readiness timeout, until the provider's
    /// composer accepts input. A handoff successor's brief waits on this too.
    pub fn wait_for_initial_brief_readiness(
        &self,
        tmux_session: &str,
        provider: &str,
    ) -> Result<()> {
        let deadline = Instant::now() + self.initial_brief_ready_timeout;
        let mut directory_trust_accepted = false;
        let mut trust_prompt_seen = false;
        let mut trust_last_action: Option<Instant> = None;
        loop {
            if provider != "opencode" && !self.session_exists(tmux_session)? {
                return Err(InitialBriefDeliveryError::SessionExited {
                    provider: provider.to_owned(),
                }
                .into());
            }
            if !directory_trust_accepted
                && matches!(provider, "codex" | "codex-fork")
                && self
                    .capture_pane_text(tmux_session)
                    .is_some_and(|pane| is_codex_directory_trust_prompt(&pane))
            {
                self.send_key(tmux_session, "Enter")?;
                directory_trust_accepted = true;
            }
            if matches!(provider, "claude" | "agy") {
                let selection = self.capture_pane_text(tmux_session).and_then(|pane| {
                    if provider == "claude" {
                        claude_directory_trust_selection(&pane)
                    } else {
                        agy_directory_trust_selection(&pane)
                    }
                });
                if let Some(trust_selected) = selection {
                    trust_prompt_seen = true;
                    if self.session_has_attached_clients(tmux_session)? {
                        let label = if provider == "claude" {
                            "Claude"
                        } else {
                            "agy"
                        };
                        bail!(
                            "refusing to answer the {label} folder-trust prompt while a tmux client is attached"
                        );
                    }
                    if trust_last_action
                        .is_none_or(|last| last.elapsed() >= Duration::from_millis(250))
                    {
                        if trust_selected {
                            // Use the same literal submit byte as the brief.
                            self.run_tmux(["send-keys", "-t", tmux_session, "-H", "0d"])?;
                        } else {
                            let move_key = if provider == "claude" { "Down" } else { "Up" };
                            self.send_key(tmux_session, move_key)?;
                        }
                        // Startup can repaint/reset this picker after input.
                        // Re-capture after settling and handle only a picker
                        // still present; confirming it is not proof of readiness.
                        trust_last_action = Some(Instant::now());
                    }
                }
            }
            if self.session_input_ready(tmux_session, provider) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                if trust_prompt_seen {
                    return Err(InitialBriefDeliveryError::DirectoryTrustBlocked {
                        provider: provider.to_owned(),
                    }
                    .into());
                }
                return Err(InitialBriefDeliveryError::ProviderReadinessTimedOut {
                    provider: provider.to_owned(),
                }
                .into());
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn wait_for_codex_fork_initial_brief_acceptance(
        &self,
        tmux_session: &str,
        event_stream_path: &Path,
        initial_event_offset: u64,
        prompt: &str,
    ) -> Result<()> {
        let deadline = Instant::now() + self.initial_brief_ack_timeout;
        loop {
            if codex_event_stream_has_user_turn(event_stream_path, initial_event_offset, prompt) {
                return Ok(());
            }
            if !self.session_exists(tmux_session)? {
                return Err(InitialBriefDeliveryError::SessionExited {
                    provider: "codex-fork".to_owned(),
                }
                .into());
            }
            if Instant::now() >= deadline {
                return Err(InitialBriefDeliveryError::ProviderAcceptanceTimedOut {
                    provider: "codex-fork".to_owned(),
                }
                .into());
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Claude has no structured event stream.  Its provider-originated
    /// acknowledgement is the user turn (allowing Claude's boundary whitespace
    /// trimming) it appends to the transcript for
    /// the generated provider session.  We do not resend if that turn is
    /// missing: the original Enter may already have been seen.
    fn wait_for_claude_initial_brief_acceptance(
        &self,
        tmux_session: &str,
        transcript: &ClaudeInitialBriefTranscript,
        prompt: &str,
    ) -> Result<()> {
        let deadline = Instant::now() + self.initial_brief_ack_timeout;
        let mut next_nested_scan = Instant::now();
        loop {
            let scan_nested = Instant::now() >= next_nested_scan;
            if scan_nested {
                next_nested_scan = Instant::now() + Duration::from_millis(250);
            }
            if transcript.has_accepted(prompt, scan_nested) {
                return Ok(());
            }
            if !self.session_exists(tmux_session)? {
                return Err(InitialBriefDeliveryError::SessionExited {
                    provider: "claude".to_owned(),
                }
                .into());
            }
            if Instant::now() >= deadline {
                return Err(InitialBriefDeliveryError::ProviderAcceptanceTimedOut {
                    provider: "claude".to_owned(),
                }
                .into());
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn compute_settle_delay(&self, text: &str) -> Duration {
        let base = self.send_keys_settle_ms;
        let max_delay = base.max(self.send_keys_settle_max_ms);
        let text_len = text.chars().count();
        let line_count = text.matches('\n').count() + 1;
        if text_len <= 512 && line_count <= 1 {
            return duration_from_millis(base);
        }

        let extra = ((text_len.saturating_sub(512) as f64) / 1024.0)
            * self.send_keys_settle_per_ki_ms
            + (line_count.saturating_sub(1) as f64) * self.send_keys_settle_per_extra_line_ms;
        duration_from_millis((base + extra).clamp(base, max_delay))
    }
}

fn codex_composer_after_reset(pane: &str, cursor_y: usize, pre_reset_pane: Option<&str>) -> bool {
    pre_reset_pane != Some(pane)
        && pane
            .lines()
            .nth(cursor_y)
            .is_some_and(|line| line.trim_start().starts_with('›'))
}

fn codex_event_stream_has_user_turn(path: &Path, initial_offset: u64, prompt: &str) -> bool {
    let Ok(mut file) = fs::OpenOptions::new().read(true).open(path) else {
        return false;
    };
    let read_offset = initial_offset.saturating_sub(1);
    if file.seek(SeekFrom::Start(read_offset)).is_err() {
        return false;
    }
    let mut content = Vec::new();
    if file.read_to_end(&mut content).is_err() {
        return false;
    }
    let start = if initial_offset == 0 {
        0
    } else if content.first() == Some(&b'\n') {
        1
    } else {
        let Some(relative_newline) = content.iter().position(|byte| *byte == b'\n') else {
            return false;
        };
        relative_newline + 1
    };
    let Ok(content) = std::str::from_utf8(&content[start..]) else {
        return false;
    };
    content.lines().any(|line| {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            return false;
        };
        let legacy_user_turn_matches = event
            .get("payload")
            .and_then(|payload| payload.get("UserTurn"))
            .and_then(codex_user_turn_text)
            .is_some_and(|text| codex_brief_text_matches(&text, prompt));
        let schema_v2_user_message_matches = event.get("schema_version").and_then(Value::as_u64)
            == Some(2)
            && event.get("event_type").and_then(Value::as_str) == Some("item/started")
            && event.pointer("/payload/item/type").and_then(Value::as_str) == Some("userMessage")
            && event
                .pointer("/payload/item/content")
                .and_then(codex_user_message_text)
                .is_some_and(|text| codex_brief_text_matches(&text, prompt));

        legacy_user_turn_matches || schema_v2_user_message_matches
    })
}

/// True when a dead `codex-fork` launch provably never started a user turn in
/// its event stream. Fails closed when the artifact directory or event stream
/// cannot be read, contains a truncated/unparseable line, or records any user
/// turn or turn-start event.
pub(crate) fn codex_fork_provider_brief_unwritten(session_id: &str, log_file: &Path) -> bool {
    let Some(artifact_dir) = log_file.parent().filter(|dir| !dir.as_os_str().is_empty()) else {
        return false;
    };
    match fs::read_dir(artifact_dir) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
        Err(_) => return false,
    }
    let mut candidates = vec![artifact_dir.join(format!(
        "{}.codex-fork.events.jsonl",
        safe_session_artifact_basename(session_id)
    ))];
    if let Some(legacy) =
        crate::sessions::codex_fork_legacy_event_stream_path_from_log_file(log_file)
    {
        if !candidates.contains(&legacy) {
            candidates.push(legacy);
        }
    }
    for path in candidates {
        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return false,
        };
        for line in content
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
        {
            let Ok(event) = serde_json::from_str::<Value>(line) else {
                return false;
            };
            let is_user_or_turn_start = event.get("payload").is_some_and(|payload| {
                payload.get("UserTurn").is_some() || payload.get("TurnStarted").is_some()
            }) || event.get("event_type").and_then(Value::as_str)
                == Some("turn/started")
                || (event.get("event_type").and_then(Value::as_str) == Some("item/started")
                    && event.pointer("/payload/item/type").and_then(Value::as_str)
                        == Some("userMessage"));
            if is_user_or_turn_start {
                return false;
            }
        }
    }
    true
}

/// Match a provider acknowledgement to the immutable submitted brief.
///
/// Codex currently normalizes one terminal line-feed out of initial prompts.
/// Accept that one observed normalization and nothing broader: a provider value
/// otherwise has to equal the entire submitted brief exactly.
fn codex_brief_text_matches(provider_text: &str, submitted_brief: &str) -> bool {
    provider_text == submitted_brief
        || submitted_brief
            .strip_suffix('\n')
            .is_some_and(|without_terminal_newline| provider_text == without_terminal_newline)
}

/// Return the complete textual content of a schema-v2 `userMessage` item.
///
/// Acknowledgement is deliberately strict: every content part must be a text
/// part, and their concatenation must equal the submitted brief. This prevents
/// a matching substring, an agent message, or mixed content from confirming a
/// different prompt.
fn codex_user_message_text(content: &Value) -> Option<String> {
    match content {
        Value::String(text) => Some(text.clone()),
        Value::Array(parts) => codex_text_parts(parts),
        _ => None,
    }
}

/// Return the complete text represented by a retained legacy `UserTurn`.
fn codex_user_turn_text(turn: &Value) -> Option<String> {
    turn.get("items")
        .and_then(Value::as_array)
        .and_then(|parts| codex_text_parts(parts))
}

/// Normalize text-only event parts without accepting a matching fragment.
fn codex_text_parts(parts: &[Value]) -> Option<String> {
    parts.iter().try_fold(String::new(), |mut text, part| {
        if part.get("type").and_then(Value::as_str) != Some("text") {
            return None;
        }
        text.push_str(part.get("text").and_then(Value::as_str)?);
        Some(text)
    })
}

/// Text typed with `send-keys -l` reaches the agent as keystrokes, so a
/// carriage return presses Enter and an ESC presses Escape. Message text must
/// never do either: a CR mid-message submitted screen fragments as phantom
/// user turns (#2140). CRs become newlines; other control characters except
/// newline and tab are dropped.
fn next_paste_buffer_name() -> String {
    let seq = PASTE_BUFFER_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{SM_PASTE_BUFFER_PREFIX}{}-{seq}", std::process::id())
}

fn typeable_text(text: &str) -> Cow<'_, str> {
    if !text
        .chars()
        .any(|ch| ch.is_control() && ch != '\n' && ch != '\t')
    {
        return Cow::Borrowed(text);
    }
    let text = text.replace("\r\n", "\n");
    Cow::Owned(
        text.chars()
            .filter_map(|ch| match ch {
                '\r' => Some('\n'),
                '\n' | '\t' => Some(ch),
                ch if ch.is_control() => None,
                ch => Some(ch),
            })
            .collect(),
    )
}

fn split_send_text_chunks(text: &str, max_chunk_bytes: usize) -> Vec<&str> {
    let max_chunk_bytes = max_chunk_bytes.max(1);
    let mut chunks = Vec::new();
    let mut remaining = text;
    while remaining.len() > max_chunk_bytes {
        let boundary = char_boundary_at_or_before(remaining, max_chunk_bytes);
        let newline_split = remaining[..boundary]
            .rfind('\n')
            .filter(|idx| *idx >= max_chunk_bytes / 2)
            .map(|idx| idx + '\n'.len_utf8());
        let split_at = newline_split.unwrap_or(boundary);
        chunks.push(&remaining[..split_at]);
        remaining = &remaining[split_at..];
    }
    if !remaining.is_empty() || chunks.is_empty() {
        chunks.push(remaining);
    }
    chunks
}

fn tail_text_lines(text: &str, lines: usize) -> String {
    if lines == 0 {
        return String::new();
    }
    let mut rows = text.lines().collect::<Vec<_>>();
    while rows.last().is_some_and(|row| row.trim().is_empty()) {
        rows.pop();
    }
    if rows.is_empty() {
        return String::new();
    }
    let start = rows.len().saturating_sub(lines);
    let mut output = rows[start..].join("\n");
    if !output.is_empty() {
        output.push('\n');
    }
    output
}

/// The last char boundary at or before `max_bytes`, but always past the first
/// char so a chunk limit smaller than one char still makes progress.
fn char_boundary_at_or_before(value: &str, max_bytes: usize) -> usize {
    let mut boundary = max_bytes.min(value.len());
    while !value.is_char_boundary(boundary) {
        boundary -= 1;
    }
    if boundary == 0 {
        boundary = value.chars().next().map_or(0, char::len_utf8);
    }
    boundary
}

fn finite_nonnegative_or_default(value: Option<f64>, default: f64) -> f64 {
    value
        .filter(|candidate| candidate.is_finite() && *candidate >= 0.0)
        .unwrap_or(default)
}

fn duration_from_millis(millis: f64) -> Duration {
    Duration::from_secs_f64((millis.max(0.0)) / 1000.0)
}

fn is_tmux_session_gone_error(error: &anyhow::Error) -> bool {
    let message = error.to_string();
    // The server anchor keeps tmux alive after the session exits, so targeting
    // the exited session's pane says "can't find pane" rather than "no server".
    message.contains("no server running")
        || message.contains("can't find session")
        || message.contains("can't find pane")
        || message.contains("no current target")
        || message.contains("server exited unexpectedly")
}

/// Return true only when tmux authoritatively rejected the requested target.
///
/// Connection-level failures are deliberately excluded. In particular, both
/// a cold default socket and an unlinked socket owned by a live server may say
/// `no server running`, so that message cannot authorize replacement work.
fn is_tmux_restore_target_absent_error(error: &anyhow::Error) -> bool {
    let message = error.to_string();
    message.contains("can't find session")
}

fn shell_quote_path(path: &Path) -> String {
    shell_quote(&path.display().to_string())
}

fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_owned();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn pane_last_line(text: &str) -> Option<String> {
    text.trim_end_matches('\n')
        .split('\n')
        .next_back()
        .map(str::trim)
        .map(ToOwned::to_owned)
}

/// The JSONL transcript Claude writes for a caller-provided provider session
/// UUID. Claude 2.1.280 creates it only when the first user turn is submitted;
/// older releases created it at startup. Files that already exist when the
/// brief is submitted are read only past their pre-submission length, so an
/// earlier identical turn can never acknowledge this submission.
struct ClaudeInitialBriefTranscript {
    provider_session_id: String,
    direct_candidates: Vec<PathBuf>,
    project_directories: Vec<PathBuf>,
    submission_offsets: HashMap<PathBuf, u64>,
}

impl ClaudeInitialBriefTranscript {
    fn before_submission(
        projects_roots: &[PathBuf],
        working_dir: &str,
        provider_session_id: &str,
    ) -> Self {
        let mut transcript = Self {
            provider_session_id: provider_session_id.to_owned(),
            direct_candidates: claude_transcript_candidates(
                projects_roots,
                working_dir,
                provider_session_id,
            ),
            project_directories: claude_transcript_project_directories(projects_roots, working_dir),
            submission_offsets: HashMap::new(),
        };
        transcript.submission_offsets = transcript
            .candidates(true)
            .into_iter()
            .filter_map(|path| {
                let length = fs::metadata(&path).ok()?.len();
                Some((path, length))
            })
            .collect();
        transcript
    }

    /// Claude normally writes `<project>/<session-id>.jsonl`; nested layouts
    /// are rescanned only when `include_nested` is set, to bound directory
    /// walks while polling.
    fn candidates(&self, include_nested: bool) -> Vec<PathBuf> {
        let mut candidates = self.direct_candidates.clone();
        if include_nested {
            candidates.extend(claude_nested_transcript_candidates(
                &self.project_directories,
            ));
        }
        candidates
    }

    fn has_accepted(&self, prompt: &str, include_nested: bool) -> bool {
        self.candidates(include_nested).iter().any(|path| {
            claude_transcript_has_matching_user_turn(
                path,
                self.submission_offsets.get(path).copied().unwrap_or(0),
                &self.provider_session_id,
                prompt,
            )
        })
    }
}

fn claude_transcript_candidates(
    projects_roots: &[PathBuf],
    working_dir: &str,
    provider_session_id: &str,
) -> Vec<PathBuf> {
    claude_transcript_project_directories(projects_roots, working_dir)
        .iter()
        .map(|project_dir| project_dir.join(format!("{provider_session_id}.jsonl")))
        .collect()
}

/// True when Claude never started a turn in this provider session: it writes
/// `<session>.jsonl`, and later `<session>/` for subagents, only once the first
/// user turn is submitted. Nested layouts are found by the session id inside
/// any transcript modified since `launched_at`. With no roots to look in, or a
/// candidate that cannot be read, nothing is proven.
pub(crate) fn claude_provider_session_unwritten(
    projects_roots: &[PathBuf],
    working_dir: &str,
    provider_session_id: &str,
    launched_at: Option<std::time::SystemTime>,
) -> bool {
    // Any answer but "not found" (a permission error, say) proves nothing.
    let absent = |path: PathBuf| {
        fs::symlink_metadata(path).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    };
    let project_directories = claude_transcript_project_directories(projects_roots, working_dir);
    !projects_roots.is_empty()
        && project_directories.iter().all(|project_dir| {
            absent(project_dir.join(format!("{provider_session_id}.jsonl")))
                && absent(project_dir.join(provider_session_id))
        })
        && claude_transcripts_below(&project_directories).is_some_and(|paths| {
            paths.iter().all(|path| {
                let modified = fs::metadata(path).and_then(|metadata| metadata.modified());
                match (modified, launched_at) {
                    (Ok(modified), Some(launched_at)) if modified < launched_at => true,
                    (Err(_), _) => false,
                    // The id is a generated UUID, so any mention counts.
                    _ => fs::read(path).is_ok_and(|bytes| {
                        !bytes
                            .windows(provider_session_id.len())
                            .any(|window| window == provider_session_id.as_bytes())
                    }),
                }
            })
        })
}

/// Every `.jsonl` below the project directories, or None when any directory
/// that exists cannot be fully listed, since an unlisted transcript could hold
/// the turn. A project directory Claude never created holds nothing.
fn claude_transcripts_below(project_directories: &[PathBuf]) -> Option<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut pending = project_directories.to_vec();
    while let Some(directory) = pending.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && project_directories.contains(&directory) =>
            {
                continue;
            }
            Err(_) => return None,
        };
        for entry in entries {
            let entry = entry.ok()?;
            let path = entry.path();
            if entry.file_type().ok()?.is_dir() {
                pending.push(path);
            } else if path.extension().and_then(|extension| extension.to_str()) == Some("jsonl") {
                files.push(path);
            }
        }
    }
    Some(files)
}

fn claude_transcript_project_directories(
    projects_roots: &[PathBuf],
    working_dir: &str,
) -> Vec<PathBuf> {
    let resolved_working_dir = PathBuf::from(working_dir)
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(working_dir));
    let project_dir = resolved_working_dir
        .to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "-");
    projects_roots
        .iter()
        .map(|root| root.join(&project_dir))
        .collect()
}

/// Claude normally writes `<project>/<session-id>.jsonl`, but older and
/// nested layouts may place the file below the project directory. The caller
/// binds every result to the generated session ID before accepting it.
fn claude_nested_transcript_candidates(project_directories: &[PathBuf]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = project_directories.to_vec();
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().and_then(|extension| extension.to_str()) == Some("jsonl") {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

/// A transcript is acknowledgement only if it appends a matching user turn for
/// this generated provider session after the startup boundary. Claude trims
/// boundary whitespace on submission and may add a whole-paste envelope;
/// interior text must still match exactly. Incomplete and malformed JSONL
/// records fail closed and are reconsidered on the next poll.
fn claude_transcript_has_matching_user_turn(
    path: &Path,
    offset: u64,
    provider_session_id: &str,
    prompt: &str,
) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    if file.seek(SeekFrom::Start(offset)).is_err() {
        return false;
    }
    BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str::<Value>(&line).ok())
        .any(|entry| {
            entry.get("type").and_then(Value::as_str) == Some("user")
                && entry.get("sessionId").and_then(Value::as_str) == Some(provider_session_id)
                && entry
                    .get("message")
                    .and_then(Value::as_object)
                    .and_then(|message| message.get("content"))
                    .and_then(Value::as_str)
                    .is_some_and(|content| claude_brief_text_matches(content, prompt))
        })
}

/// Claude wraps a long bracketed paste in one provider-generated envelope.
/// Accept only the entire envelope with matching hexadecimal IDs and exact body;
/// finding the brief as a substring of a different turn is not acknowledgement.
fn claude_brief_text_matches(content: &str, prompt: &str) -> bool {
    let matches =
        |text: &str| text == prompt || (!prompt.trim().is_empty() && text == prompt.trim());
    if matches(content) {
        return true;
    }
    let Some(envelope) = content.trim().strip_prefix("<pasted_content id=\"") else {
        return false;
    };
    let Some((id, body_and_end)) = envelope.split_once("\">\n") else {
        return false;
    };
    if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return false;
    }
    body_and_end
        .strip_suffix(format!("\n</pasted_content id=\"{id}\">").as_str())
        .is_some_and(|body| {
            matches(body)
                // Claude escapes nested opening and closing paste tags when
                // wrapping a long paste. Compare against that exact provider
                // transformation; never unescape arbitrary transcript text.
                || matches_claude_escaped_paste(body, prompt)
        })
}

fn matches_claude_escaped_paste(body: &str, prompt: &str) -> bool {
    let escaped = prompt
        .replace("<pasted_content", "<\\pasted_content")
        .replace("</pasted_content", "<\\/pasted_content");
    body == escaped || (!escaped.trim().is_empty() && body == escaped.trim())
}

/// Claude renders a status/footer block below its live composer. Looking only
/// at the final pane line therefore treats every normal idle Claude session as
/// busy. Claude 2.1.226 also displays dim inline contextual suggestions in a new
/// empty composer. A composer candidate must be immediately followed by Claude's
/// chrome divider. `claude_empty_composer_pane` additionally requires the live
/// cursor at the prompt prefix and, for inline text, the dim styling retained by
/// `tmux capture-pane -e`. An older prompt followed by a spinner or response row
/// is not a safe slash-command target.
fn claude_composer_layout_is_candidate(pane: &str) -> bool {
    let lines = pane.lines().map(str::trim).collect::<Vec<_>>();
    let Some(composer_index) = lines
        .iter()
        .rposition(|line| claude_composer_line_is_candidate(line))
    else {
        return false;
    };
    let trailing = lines[composer_index + 1..]
        .iter()
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    match trailing.first() {
        None => true,
        Some(line) => {
            claude_composer_footer_divider(line)
                && trailing
                    .iter()
                    .skip(1)
                    .all(|line| !claude_line_indicates_main_thread_activity(line))
        }
    }
}

fn claude_composer_line_is_candidate(line: &str) -> bool {
    matches!(line, ">" | "❯") || claude_composer_has_inline_text(line)
}

/// Match inline text after Claude's composer glyph. Styled capture, stable-frame,
/// and cursor checks prove that a matching user draft is not authorized.
fn claude_composer_has_inline_text(line: &str) -> bool {
    let Some(inline_text) = line.strip_prefix('❯').or_else(|| line.strip_prefix('>')) else {
        return false;
    };
    let inline_text = inline_text.trim_start();
    if inline_text.is_empty() {
        return false;
    }
    let lowered = inline_text.to_ascii_lowercase();
    !lowered.contains("queued message")
}

/// Prove that nonempty text after Claude's prompt is a dim UI suggestion, not a
/// user draft whose caret happens to be at the prompt prefix. The styled capture
/// must render exactly the same text as the plain capture, and every non-space
/// suggestion character must be under SGR 2 (dim) styling. `plain_line` may be
/// cut short by `claude_pane_without_side_art`; only that much is compared.
fn claude_styled_composer_has_dim_suggestion(plain_line: &str, styled_line: &str) -> bool {
    let Some(mut cells) = ansi_visible_cells(styled_line) else {
        return false;
    };
    cells.truncate(plain_line.chars().count());
    if cells.iter().map(|(ch, _)| ch).collect::<String>() != plain_line {
        return false;
    }
    let mut cells = cells.iter().skip_while(|(ch, _)| ch.is_whitespace());
    if !matches!(cells.next(), Some(('>' | '❯', _))) {
        return false;
    }
    let inline = cells
        .skip_while(|(ch, _)| ch.is_whitespace())
        .collect::<Vec<_>>();
    let content = inline
        .iter()
        .filter(|(ch, _)| !ch.is_whitespace())
        .collect::<Vec<_>>();
    !content.is_empty() && content.iter().all(|(_, dim)| *dim)
}

fn ansi_visible_text(text: &str) -> Option<String> {
    Some(
        ansi_visible_cells(text)?
            .into_iter()
            .map(|(ch, _)| ch)
            .collect(),
    )
}

/// Compare plain and styled tmux captures after removing the line-end spaces
/// that `capture-pane -e` can retain solely to carry terminal styling. Keep
/// every other visible character and every line boundary in the proof.
fn claude_capture_frames_match(plain_pane: &str, styled_pane: &str) -> bool {
    let Some(styled_visible) = ansi_visible_text(styled_pane) else {
        return false;
    };
    plain_pane
        .split('\n')
        .map(|line| line.trim_end_matches(' '))
        .eq(styled_visible
            .split('\n')
            .map(|line| line.trim_end_matches(' ')))
}

fn ansi_visible_cells(text: &str) -> Option<Vec<(char, bool)>> {
    let mut cells = Vec::new();
    let mut chars = text.chars().peekable();
    let mut dim = false;
    let mut hyperlink_open = false;
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            cells.push((ch, dim));
            continue;
        }
        if chars.peek() == Some(&']') {
            chars.next();
            let mut payload = String::new();
            let mut terminated = false;
            while let Some(next) = chars.next() {
                match next {
                    '\u{7}' => {
                        terminated = true;
                        break;
                    }
                    '\u{1b}' => {
                        if chars.next() != Some('\\') {
                            return None;
                        }
                        terminated = true;
                        break;
                    }
                    _ => payload.push(next),
                }
            }
            let (parameters, uri) = payload
                .strip_prefix("8;")
                .and_then(|hyperlink| hyperlink.split_once(';'))?;
            if !terminated
                || parameters.chars().any(char::is_control)
                || uri.chars().any(char::is_control)
            {
                return None;
            }
            if uri.is_empty() {
                if !hyperlink_open || !parameters.is_empty() {
                    return None;
                }
                hyperlink_open = false;
            } else {
                if hyperlink_open {
                    return None;
                }
                hyperlink_open = true;
            }
            continue;
        }
        if chars.peek() != Some(&'[') {
            return None;
        }
        chars.next();
        let mut parameters = String::new();
        let mut final_byte = None;
        for next in chars.by_ref() {
            if ('@'..='~').contains(&next) {
                final_byte = Some(next);
                break;
            }
            parameters.push(next);
        }
        let final_byte = final_byte?;
        if final_byte != 'm' {
            return None;
        }
        let codes = if parameters.is_empty() {
            vec![0]
        } else {
            parameters
                .split(';')
                .map(|value| {
                    if value.is_empty() {
                        Some(0)
                    } else if value.bytes().all(|byte| byte.is_ascii_digit()) {
                        value.parse::<u16>().ok()
                    } else {
                        None
                    }
                })
                .collect::<Option<Vec<_>>>()?
        };
        let mut index = 0;
        while index < codes.len() {
            match codes[index] {
                0 | 22 => {
                    dim = false;
                    index += 1;
                }
                2 => {
                    dim = true;
                    index += 1;
                }
                38 | 48 | 58 => {
                    let color_mode = *codes.get(index + 1)?;
                    let component_count = match color_mode {
                        5 => 1,
                        2 => 3,
                        _ => return None,
                    };
                    let components = codes.get(index + 2..index + 2 + component_count)?;
                    if components.iter().any(|component| *component > 255) {
                        return None;
                    }
                    index += 2 + component_count;
                }
                _ => index += 1,
            }
        }
    }
    (!hyperlink_open).then_some(cells)
}

/// Confirm that tmux's cursor is immediately after the visible composer
/// prefix. A user-typed string, including one that resembles a contextual
/// suggestion, places the cursor farther right and is rejected.
fn claude_empty_composer_cursor(pane: &str, cursor_x: usize, cursor_y: usize) -> bool {
    let Some(line) = pane.lines().nth(cursor_y) else {
        return false;
    };
    let leading = line.len() - line.trim_start().len();
    let composer = &line[leading..];
    let prefix_width = if composer.starts_with('>') {
        1
    } else if composer.starts_with("❯\u{a0}") {
        2
    } else if composer.starts_with('❯') {
        1
    } else {
        return false;
    };
    claude_composer_line_is_candidate(composer.trim()) && cursor_x == leading + prefix_width
}

/// Claude's live composer: the last prompt row through the divider below it,
/// with the cursor inside, whitespace removed because Claude wraps and
/// indents the draft. `None` when the pane shows no such composer.
fn claude_live_composer(pane: &str, cursor_y: usize) -> Option<String> {
    let rows = claude_composer_rows(pane)?;
    rows.contains(&cursor_y).then(|| {
        pane.lines()
            .skip(rows.start)
            .take(rows.len())
            .collect::<String>()
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect()
    })
}

/// The rows of Claude's composer: the last prompt row up to the divider
/// below it, wherever the cursor is.
fn claude_composer_rows(pane: &str) -> Option<std::ops::Range<usize>> {
    let lines = pane.lines().collect::<Vec<_>>();
    let start = lines.iter().rposition(|line| {
        let line = line.trim_start();
        line.starts_with('❯') || line.starts_with('>')
    })?;
    let end = lines[start + 1..]
        .iter()
        .position(|line| claude_composer_footer_divider(line))
        .map(|offset| start + 1 + offset)?;
    Some(start..end)
}

/// Whether Claude's live composer still holds `text` or a collapsed paste.
fn claude_composer_holds_text(pane: &str, cursor_y: usize, text: &str) -> bool {
    claude_live_composer(pane, cursor_y)
        .is_some_and(|composer| composer_holds_text(&composer, text))
}

fn composer_holds_text(composer: &str, text: &str) -> bool {
    if composer.contains("[Pastedtext#") {
        return true;
    }
    let wanted = text
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect::<Vec<_>>();
    if wanted.is_empty() {
        return false;
    }
    let tail = wanted[wanted.len().saturating_sub(40)..]
        .iter()
        .collect::<String>();
    composer.ends_with(&tail)
}

/// Claude draws the `/buddy` pet to the right of its composer, on the same
/// rows. Read as composer text, the pet makes an empty composer look typed in
/// and hides the divider, so nothing is ever delivered (#2823). The divider is
/// as wide as the composer: cut the composer rows and the divider there.
fn claude_pane_without_side_art(pane: &str) -> Cow<'_, str> {
    let lines = pane.split('\n').collect::<Vec<_>>();
    let Some(start) = lines.iter().rposition(|line| {
        let line = line.trim_start();
        line.starts_with('❯') || line.starts_with('>')
    }) else {
        return Cow::Borrowed(pane);
    };
    let Some((end, width)) = (start + 1..lines.len())
        .find(|index| {
            claude_composer_footer_divider(lines[*index])
                || claude_divider_width_beside_art(lines[*index]).is_some()
        })
        .and_then(|end| Some((end, claude_divider_width_beside_art(lines[end])?)))
    else {
        return Cow::Borrowed(pane);
    };
    Cow::Owned(
        lines
            .iter()
            .enumerate()
            .map(|(index, line)| {
                if !(start..=end).contains(&index) {
                    return (*line).to_owned();
                }
                let composer = line.chars().take(width).collect::<String>();
                // Keep the no-break space Claude puts after its prompt glyph.
                composer.trim_end_matches(' ').to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// The width of a composer divider that has art to its right: a long rule from
/// the first column, a gap, then anything. Claude indents drafts and output, so
/// neither can start a rule in the first column.
fn claude_divider_width_beside_art(line: &str) -> Option<usize> {
    let width = line.chars().take_while(|ch| is_claude_rule(*ch)).count();
    let beside = line.chars().skip(width).collect::<String>();
    (width >= 20 && beside.starts_with("  ") && !beside.trim().is_empty()).then_some(width)
}

fn is_claude_rule(ch: char) -> bool {
    matches!(ch, '-' | '─' | '━' | '═' | '╌' | '╍')
}

fn claude_composer_footer_divider(line: &str) -> bool {
    let non_whitespace = line
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect::<Vec<_>>();
    non_whitespace.len() >= 3 && non_whitespace.iter().all(|ch| is_claude_rule(*ch))
}

fn claude_line_indicates_main_thread_activity(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.contains("esc to interrupt")
        || trimmed.starts_with('⏺')
        || trimmed.starts_with('⎿')
        || trimmed.starts_with('·')
        || trimmed
            .chars()
            .next()
            .is_some_and(|ch| (0x2700..=0x27bf).contains(&(ch as u32)))
}

fn command_parts(command: &str, args: &[String]) -> Vec<String> {
    let mut parts = vec![command.to_owned()];
    parts.extend(args.iter().map(|arg| shell_quote(arg)));
    parts
}

fn executable_command_parts(command: &str, args: &[String]) -> Vec<String> {
    let mut parts = vec![shell_quote(command)];
    parts.extend(args.iter().map(|arg| shell_quote(arg)));
    parts
}

fn prepend_arg_pair(command: &str, value: &str, args: &[String]) -> Vec<String> {
    let mut prefixed = vec![command.to_owned(), value.to_owned()];
    prefixed.extend(args.iter().cloned());
    prefixed
}

fn codex_fork_artifact_paths(spec: &TmuxSessionSpec) -> Result<(PathBuf, PathBuf)> {
    let artifact_dir = spec
        .log_file
        .parent()
        .ok_or_else(|| anyhow::anyhow!("runtime session missing log directory"))?;
    let artifact_basename = safe_session_artifact_basename(&spec.session_id);
    Ok((
        artifact_dir.join(format!("{artifact_basename}.codex-fork.events.jsonl")),
        artifact_dir.join(format!("{artifact_basename}.codex-fork.control.sock")),
    ))
}

pub(crate) fn agy_cli_log_path(log_file: &Path, session_id: &str) -> Option<PathBuf> {
    let artifact_dir = log_file.parent()?;
    if artifact_dir.as_os_str().is_empty() {
        return None;
    }
    let artifact_basename = safe_session_artifact_basename(session_id);
    Some(artifact_dir.join(format!("{artifact_basename}.agy-cli.log")))
}

fn prepare_agy_cli_log_artifact(cli_log_path: &Path) -> Result<()> {
    let parent = cli_log_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("agy cli log path missing parent"))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create agy cli log dir {}", parent.display()))?;
    remove_file_if_exists(cli_log_path)?;
    Ok(())
}

fn agy_args_specify_log_file(args: &[String]) -> bool {
    for arg in args {
        if arg == "--" {
            break;
        }
        if arg == "--log-file" || arg.starts_with("--log-file=") {
            return true;
        }
    }
    false
}

fn agy_args_enable_remote_control(args: &[String]) -> bool {
    for arg in args {
        if arg == "--" {
            break;
        }
        if arg == "--remote-control" || arg == "--remote-control=true" {
            return true;
        }
    }
    false
}

fn prepare_codex_fork_runtime_artifacts(event_path: &Path, control_path: &Path) -> Result<()> {
    let parent = event_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("codex-fork event stream path missing parent"))?;
    fs::create_dir_all(parent).with_context(|| {
        format!(
            "failed to create codex-fork artifact dir {}",
            parent.display()
        )
    })?;
    remove_file_if_exists(event_path)?;
    remove_file_if_exists(control_path)?;
    Ok(())
}

fn remove_file_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("failed to remove {}", path.display())),
    }
}

fn validate_launch_command(command: &str, working_dir: &Path) -> Result<()> {
    resolve_launch_command(command, working_dir).map(|_| ())
}

fn resolve_launch_command(command: &str, working_dir: &Path) -> Result<PathBuf> {
    let command = command.trim();
    if command.is_empty() {
        bail!("Launch command is empty");
    }
    if command.starts_with('~') || command.contains('/') {
        let candidate = expand_launch_path(command, working_dir);
        if !candidate.exists() {
            bail!("Launch command does not exist: {}", candidate.display());
        }
        if !candidate.is_file() {
            bail!("Launch command is not a file: {}", candidate.display());
        }
        if !is_executable_file(&candidate) {
            bail!("Launch command is not executable: {}", candidate.display());
        }
        return fs::canonicalize(&candidate).with_context(|| {
            format!(
                "failed to resolve launch command to an absolute path: {}",
                candidate.display()
            )
        });
    }
    let candidate = find_in_path(command)
        .ok_or_else(|| anyhow::anyhow!("Launch command not found on PATH: {command}"))?;
    fs::canonicalize(&candidate).with_context(|| {
        format!(
            "failed to resolve launch command to an absolute path: {}",
            candidate.display()
        )
    })
}

pub(crate) fn command_output_with_timeout(
    mut command: Command,
    timeout: Duration,
) -> Result<std::process::Output> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command
        .spawn()
        .context("failed to start model catalog command")?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("model catalog stdout was not captured"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow::anyhow!("model catalog stderr was not captured"))?;
    let stdout_reader = spawn_stream_reader(stdout);
    let stderr_reader = spawn_stream_reader(stderr);
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .context("failed to inspect model catalog command")?
        {
            break status;
        }
        if started.elapsed() >= timeout {
            terminate_catalog_process(&mut child);
            bail!(
                "model catalog command timed out after {:.1}s",
                timeout.as_secs_f64()
            );
        }
        thread::sleep(Duration::from_millis(10));
    };
    let stdout = receive_stream_output(&stdout_reader, started, timeout, "stdout").inspect_err(
        |_error| {
            terminate_catalog_process(&mut child);
        },
    )?;
    let stderr = receive_stream_output(&stderr_reader, started, timeout, "stderr").inspect_err(
        |_error| {
            terminate_catalog_process(&mut child);
        },
    )?;
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

fn spawn_stream_reader(
    mut stream: impl Read + Send + 'static,
) -> mpsc::Receiver<std::io::Result<Vec<u8>>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = stream.read_to_end(&mut bytes).map(|_| bytes);
        let _ = sender.send(result);
    });
    receiver
}

fn receive_stream_output(
    receiver: &mpsc::Receiver<std::io::Result<Vec<u8>>>,
    started: Instant,
    timeout: Duration,
    name: &str,
) -> Result<Vec<u8>> {
    let remaining = timeout.saturating_sub(started.elapsed());
    receiver
        .recv_timeout(remaining)
        .map_err(|error| match error {
            mpsc::RecvTimeoutError::Timeout => anyhow::anyhow!(
                "model catalog command timed out after {:.1}s while draining {name}",
                timeout.as_secs_f64()
            ),
            mpsc::RecvTimeoutError::Disconnected => {
                anyhow::anyhow!("model catalog {name} reader stopped unexpectedly")
            }
        })?
        .with_context(|| format!("failed to read model catalog {name}"))
}

fn terminate_catalog_process(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let _ = Command::new("/bin/kill")
            .args(["-KILL", &format!("-{}", child.id())])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn truncate_for_error(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let prefix = chars.by_ref().take(max_chars).collect::<String>();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

fn expand_launch_path(command: &str, working_dir: &Path) -> PathBuf {
    let path = if command == "~" {
        env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(command))
    } else if let Some(rest) = command.strip_prefix("~/") {
        env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("~"))
            .join(rest)
    } else {
        PathBuf::from(command)
    };
    if path.is_absolute() {
        path
    } else {
        working_dir.join(path)
    }
}

fn find_in_path(command: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .map(|dir| dir.join(command))
        .find(|path| path.is_file() && is_executable_file(path))
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

fn safe_session_artifact_basename(session_id: &str) -> String {
    format!(
        "{}-{}",
        sanitize_path_component(session_id),
        stable_session_id_hash(session_id)
    )
}

fn sanitize_path_component(value: &str) -> String {
    let mut safe = value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
        .collect::<String>();
    if safe.is_empty() {
        safe = "session".to_owned();
    }
    safe
}

fn stable_session_id_hash(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    let mut hash = String::with_capacity(12);
    for byte in &digest[..6] {
        hash.push(hex_char(byte >> 4));
        hash.push(hex_char(byte & 0x0f));
    }
    hash
}

fn hex_char(value: u8) -> char {
    match value {
        0..=9 => char::from(b'0' + value),
        10..=15 => char::from(b'a' + (value - 10)),
        _ => unreachable!("hex nibble out of range"),
    }
}

/// The directory holding the `sm` client installed beside the running server.
///
/// tmux gives every session the PATH its server had when it first started, and
/// that server outlives sm-server restarts. A session spawned after the service
/// moved checkouts would otherwise inherit a PATH that may name a deleted
/// worktree and lose `sm` (sm#1414).
fn managed_client_dir(server_exe: &Path) -> Option<PathBuf> {
    let dir = server_exe.parent()?;
    is_executable_file(&dir.join("sm")).then(|| dir.to_path_buf())
}

/// How long a starting server waits for the restart script to install `sm`.
const CLIENT_SHIM_INSTALL_WAIT: Duration = Duration::from_secs(15 * 60);

/// Atomically make `shim_dir/sm` a symlink to `install_dir/sm`.
#[cfg(unix)]
fn point_client_shim(shim_dir: &Path, install_dir: &Path) -> Result<()> {
    let link = shim_dir.join("sm");
    let target = install_dir.join("sm");
    if fs::read_link(&link).is_ok_and(|current| current == target) {
        return Ok(());
    }
    fs::create_dir_all(shim_dir)?;
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let staged = shim_dir.join(format!(
        ".sm.{}.{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::os::unix::fs::symlink(&target, &staged)?;
    fs::rename(&staged, &link).inspect_err(|_| {
        let _ = fs::remove_file(&staged);
    })?;
    Ok(())
}

#[cfg(not(unix))]
fn point_client_shim(_shim_dir: &Path, _install_dir: &Path) -> Result<()> {
    bail!("sm shim needs symlinks")
}

fn managed_session_command(
    command: &str,
    session_id: &str,
    session_credential: Option<&str>,
    client_dir: Option<&Path>,
) -> String {
    let session_id = shell_quote(session_id);
    let credential_export = session_credential
        .map(shell_quote)
        .map(|credential| format!("export SM_SESSION_CREDENTIAL={credential}; "))
        .unwrap_or_default();
    let path_export = client_dir
        .map(shell_quote_path)
        .map(|dir| format!("export PATH={dir}:\"$PATH\"; "))
        .unwrap_or_default();
    format!(
        "export SESSION_MANAGER_ID={session_id}; \
         export CLAUDE_SESSION_MANAGER_ID={session_id}; \
         {credential_export}\
         {path_export}\
         unset CLAUDECODE; \
         export ENABLE_TOOL_SEARCH=false; \
         {command}"
    )
}

fn is_codex_directory_trust_prompt(pane: &str) -> bool {
    let legacy = pane.contains("Do you trust the contents of this directory?")
        && pane.contains("Yes, continue")
        && pane.contains("No, quit")
        && pane.contains("Press enter to continue");
    // Codex 0.160 uses a folder-access picker. Only submit when its trust
    // option is highlighted: Enter must never choose restricted access or quit.
    let folder_access = pane.contains("Trust this folder?")
        && pane
            .lines()
            .any(|line| line.trim() == "› 1. Trust and continue")
        && (pane.contains("Press Enter to continue")
            || pane.lines().any(|line| {
                let line = line.trim();
                line.starts_with("enter continue") && line.contains("esc")
            }));
    legacy || folder_access
}

/// Identify Claude's startup picker and its selected option. Checking the
/// complete picker avoids treating quoted trust questions as startup input.
fn claude_directory_trust_selection(pane: &str) -> Option<bool> {
    if !pane.contains("Accessing workspace:")
        || !pane.contains("Quick safety check: Is this a project you created or one you trust?")
        || !pane.contains("Enter to confirm")
        || !pane.contains("Esc to cancel")
    {
        return None;
    }
    let lines: Vec<_> = pane.lines().map(str::trim).collect();
    if lines.contains(&"❯ No, exit") && lines.contains(&"Yes, I trust this folder") {
        Some(false)
    } else if lines.contains(&"No, exit") && lines.contains(&"❯ Yes, I trust this folder") {
        Some(true)
    } else {
        None
    }
}

/// Identify Antigravity CLI's startup workspace trust picker and whether
/// `Yes, I trust this folder` is highlighted. Requires the live navigation
/// footer in the bottom lines and both options so quoted transcript text
/// cannot trigger startup input.
fn agy_directory_trust_selection(pane: &str) -> Option<bool> {
    let non_blank: Vec<&str> = pane
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if non_blank.is_empty() {
        return None;
    }
    let footer_start = non_blank.len().saturating_sub(3);
    let footer = &non_blank[footer_start..];
    let has_nav_footer = footer.iter().any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.contains("↑/↓ navigate") || (lower.contains("navigate") && lower.contains("confirm"))
    });
    if !has_nav_footer {
        return None;
    }
    let tail_start = non_blank.len().saturating_sub(16);
    let tail = &non_blank[tail_start..];
    let has_accessing = tail
        .iter()
        .any(|line| line.to_ascii_lowercase().contains("accessing workspace:"));
    let has_question = tail.iter().any(|line| {
        line.to_ascii_lowercase()
            .contains("do you trust the contents of this project?")
    });
    if !has_accessing || !has_question {
        return None;
    }

    let mut yes_selected = false;
    let mut yes_unselected = false;
    let mut no_selected = false;
    let mut no_unselected = false;
    for line in tail {
        let stripped = line.trim_start_matches(['>', '›', '❯']);
        let selected = stripped.len() != line.len();
        let label = stripped.trim().to_ascii_lowercase();
        if label == "yes, i trust this folder" {
            if selected {
                yes_selected = true;
            } else {
                yes_unselected = true;
            }
        } else if label == "no, exit" {
            if selected {
                no_selected = true;
            } else {
                no_unselected = true;
            }
        }
    }

    if yes_selected && !yes_unselected && no_unselected && !no_selected {
        Some(true)
    } else if no_selected && !no_unselected && yes_unselected && !yes_selected {
        Some(false)
    } else {
        None
    }
}

fn push_agy_trusted_workspace(target: &mut Vec<String>, raw_path: &str, base_dir: Option<&Path>) {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return;
    }
    let expanded = crate::sessions::expand_home(trimmed);
    let resolved = if expanded.is_relative() {
        base_dir.map(|dir| dir.join(&expanded)).unwrap_or(expanded)
    } else {
        expanded
    };
    if let Ok(canonical) = fs::canonicalize(&resolved) {
        let canonical_str = canonical.to_string_lossy().into_owned();
        if !target.contains(&canonical_str) {
            target.push(canonical_str);
        }
    }
    let resolved_str = resolved.to_string_lossy().into_owned();
    if !target.contains(&resolved_str) {
        target.push(resolved_str);
    }
}

fn parse_agy_settings_override(
    raw: &str,
    base_dir: &Path,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let text = if trimmed.starts_with('{') {
        trimmed.to_owned()
    } else {
        let expanded = crate::sessions::expand_home(trimmed);
        let path = if expanded.is_relative() {
            base_dir.join(expanded)
        } else {
            expanded
        };
        fs::read_to_string(path).ok()?
    };
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()?
        .as_object()
        .cloned()
}

/// Build session-only `--settings` JSON for `agy` without mutating global
/// `~/.gemini/antigravity-cli/settings.json`. Pre-trusts the session's working
/// directory (and any `--add-dir` workspaces) using canonicalized paths so
/// automated launches such as paired reviewers do not stall on the folder-trust
/// prompt, and injects the sm `statusLine` hook when installed.
fn prepare_agy_settings_args(
    raw_args: &[String],
    working_dir: &str,
    agy_hooks_dir: &Path,
) -> Result<(Vec<String>, Option<String>)> {
    let working_dir_path = crate::sessions::expand_home(working_dir.trim());
    let mut filtered_args = Vec::with_capacity(raw_args.len());
    let mut base_settings = serde_json::Map::new();
    let mut saw_unparseable_settings = false;
    let mut add_dirs = Vec::new();

    let mut idx = 0;
    while idx < raw_args.len() {
        let arg = &raw_args[idx];
        if arg == "--" {
            filtered_args.extend(raw_args[idx..].iter().cloned());
            break;
        }
        if arg == "--settings" {
            if let Some(value) = raw_args.get(idx + 1) {
                if let Some(parsed) = parse_agy_settings_override(value, &working_dir_path) {
                    for (k, v) in parsed {
                        base_settings.insert(k, v);
                    }
                    idx += 2;
                    continue;
                }
            }
            saw_unparseable_settings = true;
            filtered_args.push(arg.clone());
            if let Some(value) = raw_args.get(idx + 1) {
                filtered_args.push(value.clone());
                idx += 2;
            } else {
                idx += 1;
            }
            continue;
        }
        if let Some(value) = arg.strip_prefix("--settings=") {
            if let Some(parsed) = parse_agy_settings_override(value, &working_dir_path) {
                for (k, v) in parsed {
                    base_settings.insert(k, v);
                }
            } else {
                saw_unparseable_settings = true;
                filtered_args.push(arg.clone());
            }
            idx += 1;
            continue;
        }
        if arg == "--add-dir" {
            filtered_args.push(arg.clone());
            if let Some(value) = raw_args.get(idx + 1) {
                add_dirs.push(value.clone());
                filtered_args.push(value.clone());
                idx += 2;
            } else {
                idx += 1;
            }
            continue;
        }
        if let Some(value) = arg.strip_prefix("--add-dir=") {
            add_dirs.push(value.to_owned());
        }
        filtered_args.push(arg.clone());
        idx += 1;
    }

    if saw_unparseable_settings {
        return Ok((raw_args.to_vec(), None));
    }

    let mut trusted_workspaces: Vec<String> = base_settings
        .get("trustedWorkspaces")
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    push_agy_trusted_workspace(&mut trusted_workspaces, working_dir, None);
    for dir in &add_dirs {
        push_agy_trusted_workspace(&mut trusted_workspaces, dir, Some(&working_dir_path));
    }
    if !trusted_workspaces.is_empty() {
        base_settings.insert(
            "trustedWorkspaces".to_owned(),
            serde_json::Value::Array(
                trusted_workspaces
                    .into_iter()
                    .map(serde_json::Value::String)
                    .collect(),
            ),
        );
    }

    if !base_settings.contains_key("statusLine") {
        let monitor_script = agy_hooks_dir.join("agy_context_monitor.sh");
        if monitor_script.is_file() {
            base_settings.insert(
                "statusLine".to_owned(),
                serde_json::json!({
                    "type": "command",
                    "command": monitor_script.to_string_lossy(),
                    "enabled": true,
                }),
            );
        }
    }

    if base_settings.is_empty() {
        Ok((filtered_args, None))
    } else {
        Ok((
            filtered_args,
            Some(serde_json::to_string(&serde_json::Value::Object(
                base_settings,
            ))?),
        ))
    }
}

fn initial_stdin_prompt<'a>(spec: &'a TmuxSessionSpec, prompt_mode: &str) -> Option<&'a str> {
    if prompt_mode != "stdin" {
        return None;
    }
    let prompt = spec.initial_message.as_deref()?;
    if spec.force_initial_prompt_stdin {
        // Accepted briefs have already been validated as non-blank. Do not
        // trim them here: their recorded digest binds the exact UTF-8 bytes.
        (!prompt.is_empty()).then_some(prompt)
    } else {
        let trimmed = prompt.trim();
        (!trimmed.is_empty()).then_some(trimmed)
    }
}

fn strip_ansi_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if chars.peek() == Some(&'[') {
                let _ = chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

pub(crate) fn resolve_agy_launch_command(command: &str, working_dir: &Path) -> Result<PathBuf> {
    match resolve_launch_command(command, working_dir) {
        Ok(path) => Ok(path),
        Err(error) if command.trim() == "agy" => {
            resolve_launch_command("~/.local/bin/agy", working_dir).or(Err(error))
        }
        Err(error) => Err(error),
    }
}

pub(crate) fn parse_agy_models_output(raw: &str) -> Vec<String> {
    let mut models = Vec::new();
    for line in raw.lines() {
        let segment = line.rsplit('\r').next().unwrap_or(line);
        let clean = strip_ansi_escapes(segment);
        let trimmed = clean.trim();
        if trimmed.is_empty() || trimmed.contains("Fetching available models") {
            continue;
        }
        let Some(token) = trimmed.split_whitespace().next() else {
            continue;
        };
        let valid_slug = token.len() >= 3
            && token.chars().any(|c| c.is_ascii_alphabetic())
            && token
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'));
        if valid_slug && !models.iter().any(|existing| existing == token) {
            models.push(token.to_owned());
        }
    }
    models
}

fn agy_line_is_composer_rule(line: &str) -> bool {
    let mut count = 0usize;
    for ch in line.chars() {
        if ch == '─' {
            count += 1;
        } else {
            return false;
        }
    }
    count >= 10
}

#[derive(Debug, Clone)]
pub(crate) struct ProvisionalAgyPreInvocation {
    pub launch_id: String,
    pub emitted_at: Option<String>,
    pub observed_at: String,
}

#[derive(Debug, Clone, Default)]
struct AgyHookSignal {
    conversation_id: Option<String>,
    transcript_path: Option<PathBuf>,
    last_pre_invocation: Option<(Instant, String)>,
    provisional_pre_invocation: Option<ProvisionalAgyPreInvocation>,
}

fn agy_hook_signals() -> &'static Mutex<HashMap<String, AgyHookSignal>> {
    static SIGNALS: OnceLock<Mutex<HashMap<String, AgyHookSignal>>> = OnceLock::new();
    SIGNALS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Record the emission and observation timestamps of a root `PreInvocation`
/// seen while an `agy` runtime launch is still provisional (`status == "stopped"`).
/// Scoped to `launch_id` so signals never leak across retries or restores.
pub(crate) fn record_agy_provisional_pre_invocation(
    session_id: &str,
    launch_id: &str,
    emitted_at: Option<&str>,
    observed_at: &str,
) {
    let session_id = session_id.trim();
    let launch_id = launch_id.trim();
    if session_id.is_empty() || launch_id.is_empty() {
        return;
    }
    let Ok(mut map) = agy_hook_signals().lock() else {
        return;
    };
    if map.len() > 1024 && !map.contains_key(session_id) {
        map.clear();
    }
    let entry = map.entry(session_id.to_owned()).or_default();
    let incoming_emitted = emitted_at
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToOwned::to_owned);
    let keep_existing = entry
        .provisional_pre_invocation
        .as_ref()
        .is_some_and(|existing| {
            existing.launch_id == launch_id
                && match (existing.emitted_at.as_deref(), incoming_emitted.as_deref()) {
                    (Some(existing_at), Some(new_at)) => {
                        crate::sessions::timestamp_is_after(existing_at, new_at)
                    }
                    _ => false,
                }
        });
    if !keep_existing {
        entry.provisional_pre_invocation = Some(ProvisionalAgyPreInvocation {
            launch_id: launch_id.to_owned(),
            emitted_at: incoming_emitted,
            observed_at: observed_at.to_owned(),
        });
    }
}

/// Peek the provisional `PreInvocation` emission timestamp recorded for a given
/// active launch, if any.
pub(crate) fn agy_provisional_pre_invocation_emitted_at(
    session_id: &str,
    launch_id: &str,
) -> Option<String> {
    let map = agy_hook_signals().lock().ok()?;
    map.get(session_id.trim())
        .and_then(|entry| entry.provisional_pre_invocation.as_ref())
        .filter(|pre| pre.launch_id == launch_id)
        .and_then(|pre| pre.emitted_at.clone())
}

/// Consume the provisional `PreInvocation` metadata for `launch_id` when that
/// launch commits.
pub(crate) fn take_agy_provisional_pre_invocation(
    session_id: &str,
    launch_id: &str,
) -> Option<ProvisionalAgyPreInvocation> {
    let mut map = agy_hook_signals().lock().ok()?;
    let entry = map.get_mut(session_id.trim())?;
    if entry
        .provisional_pre_invocation
        .as_ref()
        .is_some_and(|pre| pre.launch_id == launch_id)
    {
        entry.provisional_pre_invocation.take()
    } else {
        None
    }
}

/// Record a root-conversation `SessionStart` hook so verified initial-brief
/// delivery can locate `transcript.jsonl` immediately without waiting on
/// `cache/last_conversations.json`.
pub(crate) fn record_agy_session_start_signal(
    session_id: &str,
    conversation_id: Option<&str>,
    transcript_path: Option<&str>,
) {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return;
    }
    let Ok(mut map) = agy_hook_signals().lock() else {
        return;
    };
    if map.len() > 1024 && !map.contains_key(session_id) {
        map.clear();
    }
    let entry = map.entry(session_id.to_owned()).or_default();
    if let Some(conv_id) = conversation_id.map(str::trim).filter(|v| !v.is_empty()) {
        entry.conversation_id = Some(conv_id.to_owned());
    }
    if let Some(path) = transcript_path.map(str::trim).filter(|v| !v.is_empty()) {
        entry.transcript_path = Some(PathBuf::from(path));
    }
}

/// Record a root-conversation `PreInvocation` hook carrying `lastUserInput` so
/// verified initial-brief delivery can confirm acceptance as soon as `agy`
/// starts the turn.
pub(crate) fn record_agy_pre_invocation_signal(
    session_id: &str,
    conversation_id: Option<&str>,
    last_user_input: Option<&str>,
) {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return;
    }
    let Ok(mut map) = agy_hook_signals().lock() else {
        return;
    };
    if map.len() > 1024 && !map.contains_key(session_id) {
        map.clear();
    }
    let entry = map.entry(session_id.to_owned()).or_default();
    if let Some(conv_id) = conversation_id.map(str::trim).filter(|v| !v.is_empty()) {
        if entry.conversation_id.is_none() {
            entry.conversation_id = Some(conv_id.to_owned());
        }
    }
    if let Some(input) = last_user_input.map(str::trim).filter(|v| !v.is_empty()) {
        entry.last_pre_invocation = Some((Instant::now(), input.to_owned()));
    }
}

pub(crate) fn agy_transcript_path_for_conversation(
    app_data_dir: &Path,
    conversation_id: &str,
) -> PathBuf {
    app_data_dir
        .join("brain")
        .join(conversation_id)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl")
}

fn normalize_dir_key(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Read `<app_data_dir>/cache/last_conversations.json` and return the latest
/// `agy` conversation UUID recorded for `working_dir` (never scanning `~`).
pub(crate) fn lookup_agy_last_conversation_id(
    app_data_dir: &Path,
    working_dir: &str,
) -> Option<String> {
    let cache_path = app_data_dir.join("cache").join("last_conversations.json");
    let contents = fs::read_to_string(cache_path).ok()?;
    let map = serde_json::from_str::<serde_json::Value>(&contents)
        .ok()?
        .as_object()?
        .clone();
    let expanded = crate::sessions::expand_home(working_dir);
    let canonical = fs::canonicalize(&expanded).ok();
    let mut keys = Vec::with_capacity(2);
    if let Some(canon) = canonical.as_ref() {
        keys.push(normalize_dir_key(canon));
    }
    let expanded_key = normalize_dir_key(&expanded);
    if !keys.contains(&expanded_key) {
        keys.push(expanded_key);
    }
    for key in &keys {
        if let Some(conv_id) = map
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return Some(conv_id.to_owned());
        }
    }
    if let Some(canon) = canonical.as_ref() {
        let canon_key = normalize_dir_key(canon);
        for (raw_key, value) in &map {
            let Some(conv_id) = value.as_str().map(str::trim).filter(|v| !v.is_empty()) else {
                continue;
            };
            if let Ok(key_canon) = fs::canonicalize(raw_key) {
                if normalize_dir_key(&key_canon) == canon_key {
                    return Some(conv_id.to_owned());
                }
            }
        }
    }
    None
}

fn extract_agy_user_request_text(raw: &str) -> &str {
    if let Some(start) = raw.find("<USER_REQUEST>") {
        let after_start = &raw[start + "<USER_REQUEST>".len()..];
        if let Some(end) = after_start.find("</USER_REQUEST>") {
            return &after_start[..end];
        }
    }
    raw
}

fn agy_normalize_brief_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn agy_text_matches_brief_prefix(candidate: &str, prompt: &str) -> bool {
    let expected = agy_normalize_brief_text(prompt);
    if expected.is_empty() {
        return false;
    }
    let actual = agy_normalize_brief_text(extract_agy_user_request_text(candidate));
    if actual.is_empty() {
        return false;
    }
    let prefix: String = expected.chars().take(120).collect();
    actual.starts_with(&prefix) || (actual.chars().count() >= 24 && expected.starts_with(&actual))
}

fn agy_transcript_has_matching_user_input(path: &Path, start_offset: u64, prompt: &str) -> bool {
    let Ok(mut file) = fs::OpenOptions::new().read(true).open(path) else {
        return false;
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return false;
    };
    if len <= start_offset {
        return false;
    }
    if file.seek(SeekFrom::Start(start_offset)).is_err() {
        return false;
    }
    let mut tail = String::new();
    if file.read_to_string(&mut tail).is_err() {
        return false;
    }
    for line in tail.lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if value.get("type").and_then(serde_json::Value::as_str) != Some("USER_INPUT") {
            continue;
        }
        if let Some(content) = value.get("content").and_then(serde_json::Value::as_str) {
            if agy_text_matches_brief_prefix(content, prompt) {
                return true;
            }
        }
    }
    false
}

/// True when a dead `agy` launch provably never accepted `prompt`: no in-memory
/// hook signal recorded it for `session_id` and no `agy` brain transcript
/// created or modified around/after `launched_at` contains a matching
/// `USER_INPUT`. Fails closed when `app_data_dir`, its `brain/` directory, or
/// any candidate transcript cannot be listed or read.
pub(crate) fn agy_provider_brief_unwritten(
    app_data_dir: &Path,
    session_id: &str,
    prompt: &str,
    launched_at: Option<std::time::SystemTime>,
) -> bool {
    if app_data_dir.as_os_str().is_empty() || prompt.trim().is_empty() {
        return false;
    }
    if let Ok(map) = agy_hook_signals().lock() {
        if let Some(signal) = map.get(session_id) {
            if signal.conversation_id.is_some()
                || signal.transcript_path.is_some()
                || signal
                    .last_pre_invocation
                    .as_ref()
                    .is_some_and(|(_, input)| agy_text_matches_brief_prefix(input, prompt))
            {
                return false;
            }
        }
    } else {
        return false;
    }
    let brain_dir = app_data_dir.join("brain");
    let entries = match fs::read_dir(&brain_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return match fs::metadata(app_data_dir) {
                Ok(_) => true,
                Err(meta_err) if meta_err.kind() == std::io::ErrorKind::NotFound => true,
                Err(_) => false,
            };
        }
        Err(_) => return false,
    };
    let expected_prefix: String = agy_normalize_brief_text(prompt).chars().take(64).collect();
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let Ok(file_type) = entry.file_type() else {
            return false;
        };
        if !file_type.is_dir() {
            continue;
        }
        let logs_dir = entry.path().join(".system_generated").join("logs");
        match fs::read_dir(&logs_dir) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return false,
        }
        for file_name in ["transcript.jsonl", "transcript_full.jsonl"] {
            let transcript_path = logs_dir.join(file_name);
            let meta = match fs::metadata(&transcript_path) {
                Ok(meta) => meta,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return false,
            };
            let Ok(modified) = meta.modified() else {
                return false;
            };
            if launched_at.is_some_and(|at| {
                modified
                    .checked_add(Duration::from_secs(2))
                    .is_some_and(|skewed| skewed < at)
            }) {
                continue;
            }
            let Ok(content) = fs::read_to_string(&transcript_path) else {
                return false;
            };
            let mut saw_valid_line = false;
            for line in content
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
            {
                match serde_json::from_str::<serde_json::Value>(line) {
                    Ok(value) => {
                        saw_valid_line = true;
                        if value.get("type").and_then(serde_json::Value::as_str)
                            == Some("USER_INPUT")
                            && value
                                .get("content")
                                .and_then(serde_json::Value::as_str)
                                .is_some_and(|text| agy_text_matches_brief_prefix(text, prompt))
                        {
                            return false;
                        }
                    }
                    Err(_) => {
                        // Fail closed if the initial line is truncated or a
                        // corrupt line mentions USER_INPUT or the brief prefix.
                        let normalized = agy_normalize_brief_text(line);
                        if !saw_valid_line
                            || line.contains("USER_INPUT")
                            || (!expected_prefix.is_empty()
                                && normalized.contains(&expected_prefix))
                        {
                            return false;
                        }
                    }
                }
            }
        }
    }
    true
}

struct AgyInitialBriefMonitor {
    session_id: String,
    app_data_dir: PathBuf,
    working_dir: String,
    submitted_at: Instant,
    submission_offsets: HashMap<PathBuf, u64>,
}

impl AgyInitialBriefMonitor {
    fn before_submission(session_id: &str, app_data_dir: &Path, working_dir: &str) -> Self {
        let mut monitor = Self {
            session_id: session_id.to_owned(),
            app_data_dir: app_data_dir.to_path_buf(),
            working_dir: working_dir.to_owned(),
            submitted_at: Instant::now(),
            submission_offsets: HashMap::new(),
        };
        for path in monitor.candidate_transcript_paths() {
            if let Ok(meta) = fs::metadata(&path) {
                monitor.submission_offsets.insert(path, meta.len());
            }
        }
        monitor
    }

    fn candidate_transcript_paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        if let Ok(map) = agy_hook_signals().lock() {
            if let Some(signal) = map.get(&self.session_id) {
                if let Some(path) = &signal.transcript_path {
                    paths.push(path.clone());
                }
                if let Some(conv_id) = &signal.conversation_id {
                    let derived = agy_transcript_path_for_conversation(&self.app_data_dir, conv_id);
                    if !paths.contains(&derived) {
                        paths.push(derived);
                    }
                }
            }
        }
        if let Some(conv_id) =
            lookup_agy_last_conversation_id(&self.app_data_dir, &self.working_dir)
        {
            let derived = agy_transcript_path_for_conversation(&self.app_data_dir, &conv_id);
            if !paths.contains(&derived) {
                paths.push(derived);
            }
        }
        paths
    }

    fn has_accepted(&self, prompt: &str) -> bool {
        if let Ok(map) = agy_hook_signals().lock() {
            if let Some((recorded_at, last_user_input)) = map
                .get(&self.session_id)
                .and_then(|signal| signal.last_pre_invocation.as_ref())
            {
                if *recorded_at >= self.submitted_at
                    && agy_text_matches_brief_prefix(last_user_input, prompt)
                {
                    return true;
                }
            }
        }
        self.candidate_transcript_paths().iter().any(|path| {
            let offset = self.submission_offsets.get(path).copied().unwrap_or(0);
            agy_transcript_has_matching_user_input(path, offset, prompt)
        })
    }
}

/// Detect a live `agy` interactive approval modal (tool permission prompt or
/// workspace trust prompt) at the bottom of the tmux pane.
///
/// Requires both the live navigation/cancel footer in the last few non-blank
/// lines AND an approval option so quoted transcript lines never match.
pub(crate) fn agy_pane_awaits_approval(pane: &str) -> bool {
    let non_blank: Vec<&str> = pane
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if non_blank.is_empty() {
        return false;
    }
    let footer_start = non_blank.len().saturating_sub(3);
    let footer = &non_blank[footer_start..];
    let has_nav_footer = footer.iter().any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.contains("↑/↓ navigate")
            || (lower.contains("navigate")
                && (lower.contains("amend") || lower.contains("confirm")))
    });
    let has_cancel_footer = footer
        .iter()
        .any(|line| line.to_ascii_lowercase().starts_with("esc to cancel"));
    if !has_nav_footer && !has_cancel_footer {
        return false;
    }

    let tail_start = non_blank.len().saturating_sub(16);
    let tail = &non_blank[tail_start..];
    let has_first_yes_option = tail.iter().any(|line| {
        line.trim_start_matches(['>', '›', '❯', ' '])
            .starts_with("1. Yes")
    });
    let has_permission_context = tail.iter().any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.starts_with("requesting permission for:")
            || lower.contains("no, cancel")
            || lower.contains("always allow")
    });
    if has_first_yes_option && (has_nav_footer || has_permission_context) {
        return true;
    }

    let has_trust_question = tail.iter().any(|line| {
        line.to_ascii_lowercase()
            .contains("do you trust the contents of this project")
    });
    let has_trust_option = tail.iter().any(|line| {
        line.trim_start_matches(['>', '›', '❯', ' '])
            .to_ascii_lowercase()
            .starts_with("yes, i trust this folder")
    });
    has_nav_footer && has_trust_question && has_trust_option
}

pub(crate) fn agy_pane_shows_active_work(pane: &str) -> bool {
    let non_blank: Vec<&str> = pane
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if non_blank.is_empty() {
        return false;
    }
    let tail_start = non_blank.len().saturating_sub(12);
    let tail = &non_blank[tail_start..];
    tail.iter().any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.contains("esc to cancel")
            || lower.contains("esc to interrupt")
            || lower.contains("fetching available models")
            || lower.contains("signing in...")
            || line.chars().any(|c| ('\u{2801}'..='\u{28ff}').contains(&c))
    })
}

fn agy_line_starts_with_prompt(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with('>') || trimmed.starts_with('›') || trimmed.starts_with('❯')
}

/// Locate the composer body line index (in `pane.lines()`) enclosed between
/// the bottom-most pair of horizontal `─` composer rules. Returns `None` if
/// no bottom composer box is present or if the box spans multiple non-empty
/// lines (e.g. a multi-line user draft).
///
/// While a timer, cron or other background task is armed, `agy` draws a task
/// tray box (`● [22:43:57] 12m timer running`) directly under the composer,
/// sharing its bottom rule. A bottom box with no prompt line is that tray, and
/// the composer is the box above it (#2855).
fn agy_composer_single_line_index(pane: &str) -> Option<(usize, &str)> {
    let lines: Vec<&str> = pane.lines().collect();
    let end = lines
        .iter()
        .rposition(|line| !line.trim().is_empty())
        .map(|idx| idx + 1)
        .unwrap_or(0);
    let tail_start = end.saturating_sub(32);
    let rule_indices: Vec<usize> = (tail_start..end)
        .filter(|&idx| agy_line_is_composer_rule(lines[idx].trim()))
        .collect();
    if rule_indices.len() < 2 {
        return None;
    }
    let mut bottom_pos = rule_indices.len() - 1;
    let bottom_box_has_prompt = (rule_indices[bottom_pos - 1] + 1..rule_indices[bottom_pos])
        .any(|idx| agy_line_starts_with_prompt(lines[idx]));
    if !bottom_box_has_prompt && rule_indices.len() >= 3 {
        bottom_pos -= 1;
    }
    let bottom_rule = rule_indices[bottom_pos];
    let top_rule = rule_indices[bottom_pos - 1];
    if bottom_rule <= top_rule + 1 || bottom_rule - top_rule > 8 {
        return None;
    }
    let body_indices: Vec<usize> = (top_rule + 1..bottom_rule)
        .filter(|&idx| !lines[idx].trim().is_empty())
        .collect();
    if body_indices.len() != 1 {
        return None;
    }
    let line_idx = body_indices[0];
    if !agy_line_starts_with_prompt(lines[line_idx]) {
        return None;
    }
    Some((line_idx, lines[line_idx]))
}

fn agy_composer_text_after_prompt(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    trimmed
        .strip_prefix('>')
        .or_else(|| trimmed.strip_prefix('›'))
        .or_else(|| trimmed.strip_prefix('❯'))
        .map(str::trim)
}

fn agy_pane_composer_needs_styled_check(pane: &str) -> bool {
    if agy_pane_awaits_approval(pane) || agy_pane_shows_active_work(pane) {
        return false;
    }
    agy_composer_single_line_index(pane)
        .and_then(|(_, line)| agy_composer_text_after_prompt(line))
        .is_some_and(|after| !after.is_empty())
}

/// Parse ANSI SGR styling on an `agy` composer line, marking each visible cell
/// as muted when SGR 2 (dim) OR SGR 90 (bright-black / gray, used by `agy` for
/// inline placeholder text such as `Auto mode: ...`) is active.
fn agy_ansi_muted_cells(text: &str) -> Option<Vec<(char, bool)>> {
    let mut cells = Vec::new();
    let mut chars = text.chars().peekable();
    let mut dim = false;
    let mut bright_black = false;
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            cells.push((ch, dim || bright_black));
            continue;
        }
        if chars.peek() != Some(&'[') {
            return None;
        }
        chars.next();
        let mut parameters = String::new();
        let mut final_byte = None;
        for next in chars.by_ref() {
            if ('@'..='~').contains(&next) {
                final_byte = Some(next);
                break;
            }
            parameters.push(next);
        }
        if final_byte? != 'm' {
            return None;
        }
        let codes = if parameters.is_empty() {
            vec![0]
        } else {
            parameters
                .split(';')
                .map(|value| {
                    if value.is_empty() {
                        Some(0)
                    } else if value.bytes().all(|byte| byte.is_ascii_digit()) {
                        value.parse::<u16>().ok()
                    } else {
                        None
                    }
                })
                .collect::<Option<Vec<_>>>()?
        };
        let mut index = 0;
        while index < codes.len() {
            match codes[index] {
                0 => {
                    dim = false;
                    bright_black = false;
                    index += 1;
                }
                2 => {
                    dim = true;
                    index += 1;
                }
                22 => {
                    dim = false;
                    index += 1;
                }
                90 => {
                    bright_black = true;
                    index += 1;
                }
                30..=37 | 39 | 91..=97 => {
                    bright_black = false;
                    index += 1;
                }
                38 | 48 | 58 => {
                    let color_mode = *codes.get(index + 1)?;
                    let component_count = match color_mode {
                        5 => 1,
                        2 => 3,
                        _ => return None,
                    };
                    let components = codes.get(index + 2..index + 2 + component_count)?;
                    if components.iter().any(|c| *c > 255) {
                        return None;
                    }
                    if codes[index] == 38 {
                        bright_black = false;
                    }
                    index += 2 + component_count;
                }
                _ => index += 1,
            }
        }
    }
    Some(cells)
}

fn agy_styled_composer_text_is_dim_placeholder(plain_line: &str, styled_line: &str) -> bool {
    let Some(cells) = agy_ansi_muted_cells(styled_line) else {
        return false;
    };
    let visible: String = cells.iter().map(|(ch, _)| *ch).collect();
    if visible.trim_end_matches(' ') != plain_line.trim_end_matches(' ') {
        return false;
    }
    let Some(prompt_pos) = cells
        .iter()
        .position(|(ch, _)| matches!(ch, '>' | '›' | '❯'))
    else {
        return false;
    };
    let content: Vec<&(char, bool)> = cells[prompt_pos + 1..]
        .iter()
        .filter(|(ch, _)| !ch.is_whitespace())
        .collect();
    !content.is_empty() && content.iter().all(|(_, muted)| *muted)
}

pub(crate) fn agy_pane_composer_is_ready(plain_pane: &str, styled_pane: Option<&str>) -> bool {
    let non_blank: Vec<&str> = plain_pane
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if non_blank.is_empty() {
        return false;
    }
    let tail_start = non_blank.len().saturating_sub(12);
    let tail = &non_blank[tail_start..];
    if agy_pane_awaits_approval(plain_pane)
        || agy_pane_shows_active_work(plain_pane)
        || tail
            .iter()
            .any(|line| line.to_ascii_lowercase().contains("not signed in"))
    {
        return false;
    }
    let Some((line_idx, plain_line)) = agy_composer_single_line_index(plain_pane) else {
        return false;
    };
    let Some(after) = agy_composer_text_after_prompt(plain_line) else {
        return false;
    };
    if after.is_empty() {
        return true;
    }
    let Some(styled_pane) = styled_pane else {
        return false;
    };
    let Some(styled_line) = styled_pane.lines().nth(line_idx) else {
        return false;
    };
    agy_styled_composer_text_is_dim_placeholder(plain_line, styled_line)
}

pub(crate) fn agy_pane_looks_idle_at_composer(pane: &str) -> bool {
    let non_blank: Vec<&str> = pane
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if non_blank.is_empty() {
        return false;
    }
    let tail_start = non_blank.len().saturating_sub(12);
    let tail = &non_blank[tail_start..];
    if agy_pane_awaits_approval(pane)
        || agy_pane_shows_active_work(pane)
        || tail
            .iter()
            .any(|line| line.to_ascii_lowercase().contains("not signed in"))
    {
        return false;
    }
    tail.windows(3).any(|window| {
        let prompt = window[1].trim_start();
        agy_line_is_composer_rule(window[0])
            && (prompt.starts_with('>') || prompt.starts_with('›') || prompt.starts_with('❯'))
            && agy_line_is_composer_rule(window[2])
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn tempfile_path(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "sm-runtime-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[cfg(unix)]
    struct RealTmuxServerGuard {
        runtime: TmuxRuntime,
        server_pid: String,
        temp_root: Option<PathBuf>,
    }

    #[cfg(unix)]
    impl Drop for RealTmuxServerGuard {
        fn drop(&mut self) {
            // SIGUSR1 recreates an accidentally unlinked server socket, which
            // makes the ordinary tmux cleanup command reachable again.
            let _ = Command::new("kill")
                .args(["-USR1", self.server_pid.as_str()])
                .status();
            let _ = self.runtime.run_tmux(["kill-server"]);
            if let Some(temp_root) = self.temp_root.as_ref() {
                let _ = fs::remove_dir_all(temp_root);
            }
        }
    }

    #[test]
    fn verified_spawn_stdin_prompt_preserves_outer_whitespace() {
        let prompt = "  # Exact brief\n\n  indented detail  \n";
        let spec = TmuxSessionSpec {
            session_id: "abc12345".to_owned(),
            session_credential: None,
            tmux_session: "sm-test".to_owned(),
            working_dir: "/tmp".to_owned(),
            log_file: PathBuf::from("/tmp/session.log"),
            provider: "claude".to_owned(),
            initial_message: Some(prompt.to_owned()),
            force_initial_prompt_stdin: true,
            claude_session_id: None,
            model: None,
            reasoning_effort: None,
        };

        assert_eq!(initial_stdin_prompt(&spec, "stdin"), Some(prompt));
    }

    #[test]
    fn codex_model_validation_uses_selectable_models_from_live_catalog() {
        let (command, working_dir) = fake_codex_model_command(
            r#"printf '%s' '{"models":[{"slug":"gpt-5.6-luna","visibility":"list"},{"slug":"hidden-review","visibility":"hide"},{"slug":"gpt-5.6-sol","visibility":"list"}]}'"#,
        );
        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
        runtime.codex_fork_command = command.display().to_string();
        runtime.codex_fork_args = vec!["--configured-arg".to_owned()];

        runtime.codex_command = command.display().to_string();
        assert_eq!(
            runtime.session_models("codex", &working_dir).unwrap(),
            vec!["gpt-5.6-luna", "gpt-5.6-sol"]
        );
        assert_eq!(
            runtime.session_models("codex-fork", &working_dir).unwrap(),
            vec!["gpt-5.6-luna", "gpt-5.6-sol"]
        );
        runtime
            .validate_codex_fork_model("gpt-5.6-luna", &working_dir)
            .unwrap();
        let error = runtime
            .validate_codex_fork_model("luna", &working_dir)
            .unwrap_err();
        let validation = error.downcast_ref::<CodexModelValidationError>().unwrap();
        assert!(matches!(
            validation,
            CodexModelValidationError::Unsupported { requested, supported }
                if requested == "luna"
                    && supported == &["gpt-5.6-luna".to_owned(), "gpt-5.6-sol".to_owned()]
        ));
        assert_eq!(
            error.to_string(),
            "Unsupported Codex model: luna. Supported models: gpt-5.6-luna, gpt-5.6-sol"
        );
    }

    #[test]
    fn codex_catalog_replaces_astra_only_when_its_successor_is_selectable() {
        for (visibility, expected) in [("list", "gpt-6.3-astra"), ("hide", "gpt-6.2-astra")] {
            let models = serde_json::json!({"models": [
                {"slug": "gpt-6.2-astra", "visibility": "list"},
                {"slug": "gpt-6.2-sol", "visibility": "list"},
                {"slug": "gpt-6.3-astra", "visibility": visibility}
            ]});
            let (command, working_dir) =
                fake_codex_model_command(&format!("printf '%s' '{models}'"));
            let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
            runtime.codex_fork_command = command.display().to_string();
            let choices = runtime.session_models("codex-fork", &working_dir).unwrap();
            runtime
                .validate_codex_fork_model("gpt-6.2-astra", &working_dir)
                .expect("saved launches still work if the provider lists their model");
            assert_eq!(choices.len(), 2);
            assert!(choices.iter().any(|model| model == expected));
            assert!(choices.iter().any(|model| model == "gpt-6.2-sol"));
        }
    }

    #[test]
    fn codex_model_validation_drains_large_catalog_output() {
        let padding = "x".repeat(128 * 1024);
        let script = format!(
            "printf '%s' '{}'",
            serde_json::json!({
                "padding": padding,
                "models": [{"slug": "gpt-5.6-terra", "visibility": "list"}],
            })
        );
        let (command, working_dir) = fake_codex_model_command(&script);
        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
        runtime.codex_fork_command = command.display().to_string();

        runtime
            .validate_codex_fork_model("gpt-5.6-terra", &working_dir)
            .unwrap();
    }

    #[test]
    fn codex_model_validation_resolves_relative_command_before_changing_directory() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let relative_working_dir = PathBuf::from(format!(
            "target/sm-relative-codex-models-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&relative_working_dir).unwrap();
        let command = relative_working_dir.join("codex");
        fs::write(
            &command,
            r#"#!/bin/sh
printf '%s' '{"models":[{"slug":"gpt-5.6-luna","visibility":"list"}]}'
"#,
        )
        .unwrap();
        let mut permissions = fs::metadata(&command).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&command, permissions).unwrap();
        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
        runtime.codex_fork_command = "./codex".to_owned();

        runtime
            .validate_codex_fork_model("gpt-5.6-luna", &relative_working_dir)
            .unwrap();

        fs::remove_dir_all(relative_working_dir).unwrap();
    }

    #[test]
    fn codex_model_validation_times_out() {
        let (command, working_dir) = fake_codex_model_command("sleep 1 & wait");
        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
        runtime.codex_fork_command = command.display().to_string();
        let started = Instant::now();

        let error = runtime
            .validate_codex_fork_model_with_timeout(
                "gpt-5.6-luna",
                &working_dir,
                Duration::from_millis(25),
            )
            .unwrap_err();

        assert!(matches!(
            error.downcast_ref::<CodexModelValidationError>(),
            Some(CodexModelValidationError::DiscoveryUnavailable(detail))
                if detail.contains("timed out")
        ));
        assert!(started.elapsed() < Duration::from_millis(250));
    }

    #[test]
    fn typeable_text_cannot_press_enter_or_escape() {
        assert!(matches!(typeable_text("plain\ttext\n"), Cow::Borrowed(_)));
        assert_eq!(
            typeable_text("a\r\nb\rc\u{1b}[21;3Hd\u{7f}"),
            "a\nb\nc[21;3Hd"
        );
    }

    #[test]
    fn split_send_text_chunks_prefers_newline_after_half_chunk() {
        let chunks = split_send_text_chunks("abcd\nefghij", 8);
        assert_eq!(chunks, vec!["abcd\n", "efghij"]);
    }

    #[test]
    fn split_send_text_chunks_preserves_utf8_boundaries() {
        let chunks = split_send_text_chunks("åßçdé", 4);
        assert_eq!(chunks, vec!["åß", "çd", "é"]);
        assert_eq!(split_send_text_chunks("åß", 1), vec!["å", "ß"]);
    }

    #[test]
    fn split_send_text_chunks_limits_encoded_bytes_not_chars() {
        let text = "漢".repeat(400);
        let chunks = split_send_text_chunks(&text, 512);
        assert!(chunks.iter().all(|chunk| chunk.len() <= 512));
        assert_eq!(chunks.concat(), text);
        assert_eq!(chunks.len(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn send_input_types_long_text_in_chunks_below_the_claude_paste_threshold() {
        let (tmux_binary, log_path, _temp_dir) = fake_tmux_binary();
        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
        runtime.tmux_binary = tmux_binary.display().to_string();
        let text = "x".repeat(1400);

        assert!(runtime.send_input("sm-test", &text).unwrap());

        let log = fs::read_to_string(log_path).unwrap();
        let chunks = log
            .lines()
            .filter_map(|line| line.strip_prefix("send-keys -t sm-test -l -- "))
            .collect::<Vec<_>>();
        assert_eq!(
            chunks.iter().map(|chunk| chunk.len()).collect::<Vec<_>>(),
            vec![512, 512, 376]
        );
        assert_eq!(chunks.concat(), text);
        assert_eq!(
            log.lines().rfind(|line| line.starts_with("send-keys")),
            Some("send-keys -t sm-test Enter")
        );
    }

    const HELD_HANDOFF_PANE: &str = "\
 Claude Code v2.1.285
                                Removed 1 invisible character · review and press Enter to send
──────────────────────────────────────────────────────────── sympathy-h4 ─
❯ [sm handoff] You are taking over from sympathy-h3 (3c9eb923).
  Read the handoff note first, then continue the
  work.
────────────────────────────────────────────────────────────────────────
  Opus 5.5 (1M context)
";
    const HANDOFF_TEXT: &str = "[sm handoff] You are taking over from sympathy-h3 (3c9eb923).\nRead the handoff note first, then continue the work.";

    #[test]
    fn claude_composer_holds_text_matches_a_wrapped_unsubmitted_draft() {
        assert!(claude_composer_holds_text(
            HELD_HANDOFF_PANE,
            5,
            HANDOFF_TEXT
        ));
        // The cursor must be inside the live composer.
        assert!(!claude_composer_holds_text(
            HELD_HANDOFF_PANE,
            1,
            HANDOFF_TEXT
        ));
        // Other text, or no Claude divider under the prompt, is not held.
        assert!(!claude_composer_holds_text(
            HELD_HANDOFF_PANE,
            5,
            "other text"
        ));
        assert!(!claude_composer_holds_text(
            "› [sm handoff] continue the work.\n",
            0,
            "continue the work."
        ));
    }

    #[test]
    fn claude_composer_holds_text_ignores_a_submitted_message_above_an_empty_composer() {
        let pane = "\
❯ [sm handoff] You are taking over from sympathy-h3 (3c9eb923).
  Read the handoff note first, then continue the work.
✽ Mulling… (3s · thinking with high effort)
──────────────────────────────────────────────────────────── sympathy-h4 ─
❯
────────────────────────────────────────────────────────────────────────
";
        assert!(!claude_composer_holds_text(pane, 4, HANDOFF_TEXT));
        let collapsed = "❯ [Pasted text #1 +12 lines]\n──────────\n";
        assert!(claude_composer_holds_text(collapsed, 0, HANDOFF_TEXT));
    }

    /// A runtime on a fake tmux whose `capture-pane` runs `capture` with
    /// `$held` (the handoff draft in the composer) and `$empty` (an empty
    /// composer) on the cursor row, and whose log is `$log`.
    #[cfg(unix)]
    fn fake_claude_composer_runtime(capture: &str) -> (TmuxRuntime, PathBuf, PathBuf) {
        let (tmux_binary, log_path, temp_dir) = fake_tmux_binary();
        let held_pane = temp_dir.join("held.txt");
        let empty_pane = temp_dir.join("empty.txt");
        fs::write(&held_pane, HELD_HANDOFF_PANE).unwrap();
        fs::write(&empty_pane, "\n\n\n\n\n❯ \n──────────\n").unwrap();
        fs::write(
            &tmux_binary,
            format!(
                r#"#!/bin/sh
log="{log}"; held="{held}"; empty="{empty}"
printf '%s\n' "$*" >> "$log"
case "$1" in
  has-session) exit 0 ;;
  display-message) echo 0,5; exit 0 ;;
  capture-pane) {capture}; exit 0 ;;
  *) exit 0 ;;
esac
"#,
                log = log_path.display(),
                held = held_pane.display(),
                empty = empty_pane.display(),
            ),
        )
        .unwrap();
        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
        runtime.tmux_binary = tmux_binary.display().to_string();
        runtime.send_keys_settle_ms = 0.0;
        (runtime, log_path, temp_dir)
    }

    fn enter_count(log_path: &Path) -> usize {
        fs::read_to_string(log_path)
            .unwrap()
            .lines()
            .filter(|line| *line == "send-keys -t sm-test Enter")
            .count()
    }

    /// Claude keeps the draft until the second Enter, as it does after
    /// reading text and Enter as one paste.
    #[cfg(unix)]
    #[test]
    fn send_input_presses_enter_again_while_claude_holds_the_draft() {
        let (runtime, log_path, _temp_dir) = fake_claude_composer_runtime(
            r#"if [ "$(grep -c ' Enter$' "$log")" -ge 2 ]; then cat "$empty"; else cat "$held"; fi"#,
        );

        assert!(runtime.send_input("sm-test", HANDOFF_TEXT).unwrap());

        assert_eq!(enter_count(&log_path), 2);
    }

    /// The first capture after Enter catches Claude mid-redraw, its cursor
    /// outside the composer. That is not a submit: Claude still holds the
    /// draft, so Enter goes again (#2013).
    #[cfg(unix)]
    #[test]
    fn send_input_does_not_take_a_redraw_frame_for_a_submit() {
        let (runtime, log_path, _temp_dir) = fake_claude_composer_runtime(
            r#"enters=$(grep -c ' Enter$' "$log")
    since=$(sed -n '/ Enter$/,$p' "$log" | grep -c '^capture-pane')
    if [ "$enters" -ge 2 ]; then cat "$empty"
    elif [ "$enters" -eq 1 ] && [ "$since" -le 1 ]; then printf '\n\n\n'; cat "$held"
    else cat "$held"; fi"#,
        );

        assert!(runtime.send_input("sm-test", HANDOFF_TEXT).unwrap());

        assert_eq!(enter_count(&log_path), 2);
    }

    /// Claude opens its `/btw` side panel in place of the composer. That is
    /// a submit, and a second Enter would close the panel unanswered (#2143).
    #[cfg(unix)]
    #[test]
    fn send_input_takes_a_side_panel_for_a_submit() {
        let (runtime, log_path, _temp_dir) = fake_claude_composer_runtime(
            r#"if [ "$(grep -c ' Enter$' "$log")" -ge 1 ]; then printf '%s\n' \
      '▔▔▔▔▔▔▔▔▔▔' '    /btw what are you doing?' '' '      ✶ Answering…' '' \
      '    ⇧←/→ to browse · x to clear history · Esc to close'
    else cat "$held"; fi"#,
        );

        assert!(runtime.send_input("sm-test", HANDOFF_TEXT).unwrap());

        assert_eq!(enter_count(&log_path), 1);
    }

    /// Two empty-composer frames split by a redraw frame are not two in a
    /// row, so they do not count as a submit.
    #[cfg(unix)]
    #[test]
    fn send_input_needs_consecutive_empty_frames_for_a_submit() {
        let (runtime, log_path, _temp_dir) = fake_claude_composer_runtime(
            r#"enters=$(grep -c ' Enter$' "$log")
    since=$(sed -n '/ Enter$/,$p' "$log" | grep -c '^capture-pane')
    if [ "$enters" -ge 2 ]; then cat "$empty"
    elif [ "$enters" -eq 1 ] && [ "$since" -eq 2 ]; then printf '\n\n\n'; cat "$held"
    elif [ "$enters" -eq 1 ] && [ "$since" -le 3 ]; then cat "$empty"
    else cat "$held"; fi"#,
        );

        assert!(runtime.send_input("sm-test", HANDOFF_TEXT).unwrap());

        assert_eq!(enter_count(&log_path), 2);
    }

    /// Claude shows the draft only from its fourth capture; Enter waits for
    /// it, and one Enter submits.
    #[cfg(unix)]
    #[test]
    fn send_input_presses_enter_only_once_claude_shows_the_draft() {
        let (runtime, log_path, _temp_dir) = fake_claude_composer_runtime(
            r#"if [ "$(grep -c ' Enter$' "$log")" -ge 1 ] || [ "$(grep -c '^capture-pane' "$log")" -lt 4 ]; then cat "$empty"; else cat "$held"; fi"#,
        );

        assert!(runtime.send_input("sm-test", HANDOFF_TEXT).unwrap());

        let log = fs::read_to_string(&log_path).unwrap();
        let lines = log.lines().collect::<Vec<_>>();
        let enter = position_after(&lines, " Enter", 0);
        assert!(
            lines[..enter]
                .iter()
                .filter(|line| line.starts_with("capture-pane"))
                .count()
                >= 4,
            "{log}"
        );
        assert_eq!(enter_count(&log_path), 1);
    }

    #[test]
    fn session_input_lock_serializes_the_same_tmux_target() {
        let runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
        let session = "lock-test".to_owned();
        let guard = runtime.lock_session_input(&session).unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let contender_runtime = runtime.clone();
        let contender_session = session.clone();
        let contender = thread::spawn(move || {
            let _guard = contender_runtime
                .lock_session_input(&contender_session)
                .unwrap();
            sender.send(()).unwrap();
        });

        assert!(receiver.recv_timeout(Duration::from_millis(50)).is_err());
        drop(guard);
        receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        contender.join().unwrap();
    }

    #[test]
    fn capture_pane_tail_requests_rendered_scrollback_and_bounds_rows() {
        let (tmux_binary, log_path, _temp_dir) = fake_tmux_binary();
        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
        runtime.tmux_binary = tmux_binary.display().to_string();

        let output = runtime.capture_pane_tail("sm-test", 1).unwrap();

        assert_eq!(output, ">\n");
        let log = fs::read_to_string(log_path).unwrap();
        assert!(log.contains("capture-pane -p -S -1 -t sm-test"));
    }

    /// A Claude 2.1.348 pane with the `/buddy` pet beside the composer, as tmux
    /// captures it. `composer` is the composer's rows as plain and styled text.
    fn buddy_panes(composer: &[(&str, &str)]) -> (String, String) {
        let rule = "─".repeat(60);
        let mut plain = format!(
            "✻ Churned for 4m 36s · done 9:53 PM{0}│ owl. │\n{0:64}|\\/*\\/|\n{1} sm-2821 ─   .-----.\n",
            "",
            "─".repeat(50),
        );
        let mut styled = format!(
            "✻ Churned for 4m 36s · done 9:53 PM\u{1b}[38;5;114m│\u{1b}[39m \u{1b}[3mowl.\u{1b}[0m \u{1b}[38;5;114m│\u{1b}[39m\n{0:64}\u{1b}[38;5;114m|\\/*\\/|\u{1b}[39m\n\u{1b}[38;5;244m{1} sm-2821 ─\u{1b}[39m   \u{1b}[38;5;114m.-----.\u{1b}[39m\n",
            "",
            "─".repeat(50),
        );
        for (text, text_styled) in composer {
            let pad = " ".repeat(62 - text.chars().count());
            plain.push_str(&format!("{text}{pad}((×)v(×))\n"));
            styled.push_str(&format!(
                "{text_styled}{pad}\u{1b}[38;5;114m((×)v(×))\u{1b}[39m\n"
            ));
        }
        plain.push_str(&format!(
            "{rule}  (\\\u{a0}'\u{a0}'\u{a0}/)\n  Opus 5.5  [███░░░] 22%{0:40}`-m-m-´\n  ⏵⏵ auto mode on (shift+tab to cycle){0:26}Greenhouse\n",
            ""
        ));
        styled.push_str(&format!(
            "\u{1b}[38;5;244m{rule}\u{1b}[39m  \u{1b}[38;5;114m(\\\u{a0}'\u{a0}'\u{a0}/)\u{1b}[39m\n  Opus 5.5  [███░░░] 22%{0:40}`-m-m-´\n  ⏵⏵ auto mode on (shift+tab to cycle){0:26}Greenhouse\n",
            ""
        ));
        (plain, styled)
    }

    /// #2823: the pet shares the composer's rows, so it read as typed text and
    /// held every wake and first brief.
    #[cfg(unix)]
    #[test]
    fn claude_input_readiness_ignores_the_buddy_beside_the_composer() {
        let (tmux_binary, _log_path, temp_dir) = fake_tmux_binary();
        let dir = temp_dir.display();
        fs::write(
            &tmux_binary,
            format!(
                r#"#!/bin/sh
if [ "$1" = "-L" ]; then shift 2; fi
case "$1 $*" in
  capture-pane*' -e '*) cat "{dir}/styled" ;;
  capture-pane*) cat "{dir}/plain" ;;
  display-message*) cat "{dir}/cursor" ;;
esac
"#
            ),
        )
        .unwrap();
        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
        runtime.tmux_binary = tmux_binary.display().to_string();
        let ready = |composer: &[(&str, &str)], cursor: &str| {
            let (plain, styled) = buddy_panes(composer);
            fs::write(temp_dir.join("plain"), plain).unwrap();
            fs::write(temp_dir.join("styled"), styled).unwrap();
            fs::write(temp_dir.join("cursor"), cursor).unwrap();
            runtime.session_input_ready("sm-test", "claude")
        };

        assert!(ready(&[("❯\u{a0}", "❯\u{a0}")], "2,3\n"));
        let suggestion = "❯\u{a0}Try \"fix typecheck errors\"";
        let dim = "❯\u{a0}\u{1b}[2mTry \"fix typecheck errors\"\u{1b}[0m";
        assert!(ready(&[(suggestion, dim)], "2,3\n"));

        // A real draft still holds delivery, even with the cursor moved home.
        assert!(!ready(&[(suggestion, suggestion)], "2,3\n"));
        assert!(!ready(&[(suggestion, dim)], "29,3\n"));
        assert!(!ready(
            &[("❯\u{a0}one", "❯\u{a0}one"), ("  two", "  two")],
            "5,4\n"
        ));
    }

    #[test]
    fn claude_composer_beside_the_buddy_still_shows_an_unsubmitted_draft() {
        let (pane, _) = buddy_panes(&[
            ("❯\u{a0}Read the handoff note first,", ""),
            ("  then continue the work.", ""),
        ]);
        assert!(claude_composer_rows(&pane).is_none());
        let pane = claude_pane_without_side_art(&pane);
        assert!(claude_composer_holds_text(
            &pane,
            4,
            "Read the handoff note first, then continue the work."
        ));

        // Without art, or with a short rule, the pane is left as it was.
        let dashes = "❯ list\n-----  two\n";
        for pane in [HELD_HANDOFF_PANE, dashes] {
            assert_eq!(claude_pane_without_side_art(pane), pane);
        }
    }

    #[test]
    fn claude_input_readiness_requires_the_live_composer_not_scrollback() {
        let (tmux_binary, _log_path, temp_dir) = fake_tmux_binary();
        let pane_path = temp_dir.join("pane");
        let styled_pane_path = temp_dir.join("styled-pane");
        let cursor_path = temp_dir.join("cursor");
        fs::write(&pane_path, "❯ prior prompt\n✽ Thinking through the task…\n").unwrap();
        fs::write(
            &styled_pane_path,
            "❯ prior prompt\n✽ Thinking through the task…\n",
        )
        .unwrap();
        fs::write(&cursor_path, "0,1\n").unwrap();
        fs::write(
            &tmux_binary,
            format!(
                r#"#!/bin/sh
if [ "$1" = "-L" ]; then
  shift 2
fi
case "$1" in
  capture-pane)
    case " $* " in
      *' -e '*) cat "{}" ;;
      *) cat "{}" ;;
    esac
    exit 0
    ;;
  display-message) cat "{}"; exit 0 ;;
  *) exit 0 ;;
esac
"#,
                styled_pane_path.display(),
                pane_path.display(),
                cursor_path.display(),
            ),
        )
        .unwrap();
        let mut permissions = fs::metadata(&tmux_binary).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&tmux_binary, permissions).unwrap();

        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
        runtime.tmux_binary = tmux_binary.display().to_string();
        assert!(!runtime.session_input_ready("sm-test", "claude"));

        fs::write(
            &pane_path,
            "✻ Finished\n────────────────────\n❯\u{a0}fix the horizon.rs comment too\n────────────────────\nFable 5\n⏵⏵ bypass permissions on\n",
        )
        .unwrap();
        fs::write(
            &styled_pane_path,
            "✻ Finished\n────────────────────\n\u{1b}[39m❯\u{a0}\u{1b}[2mfix the horizon.rs comment too\u{1b}[0m\n────────────────────\nFable 5\n⏵⏵ bypass permissions on\n",
        )
        .unwrap();
        fs::write(&cursor_path, "2,2\n").unwrap();
        assert!(runtime.session_input_ready("sm-test", "claude"));

        // Real tmux captures can retain a line-end space in styled mode on an
        // unrelated historical row. That representational difference must not
        // hide an otherwise verified empty contextual-suggestion composer.
        fs::write(
            &pane_path,
            "Ran 1 shell command\n────────────────────\n❯\u{a0}merge it and file the census ticket\n────────────────────\nFable 5\n⏵⏵ bypass permissions on\n",
        )
        .unwrap();
        fs::write(
            &styled_pane_path,
            "\u{1b}[38;5;246mRan 1 shell command \u{1b}[39m\n────────────────────\n\u{1b}[39m❯\u{a0}\u{1b}[2mmerge it and file the census ticket\u{1b}[0m\n────────────────────\nFable 5\n⏵⏵ bypass permissions on\n",
        )
        .unwrap();
        assert!(runtime.session_input_ready("sm-test", "claude"));

        // Styled tmux captures also retain OSC 8 hyperlinks that are absent
        // from plain captures. Ignore the hyperlink wrapper only; the visible
        // historical row and the dim composer must still match exactly.
        fs::write(
            &pane_path,
            "Commented on PR #1003, ran 2 shell commands\n────────────────────\n❯\u{a0}re-review it, then squash merge and clean up\n────────────────────\nOpus 5\n⏵⏵ bypass permissions on\n",
        )
        .unwrap();
        fs::write(
            &styled_pane_path,
            "Commented on PR \u{1b}]8;id=review;https://example.test/pull/1003\u{1b}\\#1003\u{1b}]8;;\u{1b}\\, ran 2 shell commands\n────────────────────\n\u{1b}[39m❯\u{a0}\u{1b}[2mre-review it, then squash merge and clean up\u{1b}[0m\n────────────────────\nOpus 5\n⏵⏵ bypass permissions on\n",
        )
        .unwrap();
        assert!(runtime.session_input_ready("sm-test", "claude"));

        fs::write(
            &pane_path,
            "✻ Finished\n────────────────────\n❯\u{a0}Press up to edit queued messages\n────────────────────\nFable 5\n⏵⏵ bypass permissions on\n",
        )
        .unwrap();
        fs::write(
            &styled_pane_path,
            "✻ Finished\n────────────────────\n\u{1b}[39m❯\u{a0}\u{1b}[2mPress up to edit queued messages\u{1b}[0m\n────────────────────\nFable 5\n⏵⏵ bypass permissions on\n",
        )
        .unwrap();
        assert!(!runtime.session_input_ready("sm-test", "claude"));

        fs::write(
            &pane_path,
            "✻ Finished\n────────────────────\n❯\u{a0}fix the horizon.rs comment too\n✽ Thinking through the task…\n────────────────────\nFable 5\n⏵⏵ bypass permissions on\n",
        )
        .unwrap();
        fs::write(
            &styled_pane_path,
            "✻ Finished\n────────────────────\n\u{1b}[39m❯\u{a0}\u{1b}[2mfix the horizon.rs comment too\u{1b}[0m\n✽ Thinking through the task…\n────────────────────\nFable 5\n⏵⏵ bypass permissions on\n",
        )
        .unwrap();
        assert!(!runtime.session_input_ready("sm-test", "claude"));

        fs::write(
            &pane_path,
            "✻ Finished\n────────────────────\n❯\u{a0}fix the horizon.rs comment too\n────────────────────\nFable 5\n⏵⏵ bypass permissions on\n",
        )
        .unwrap();
        fs::write(
            &styled_pane_path,
            "✻ Finished\n────────────────────\n❯\u{a0}fix the horizon.rs comment too\n────────────────────\nFable 5\n⏵⏵ bypass permissions on\n",
        )
        .unwrap();
        assert!(!runtime.session_input_ready("sm-test", "claude"));

        fs::write(
            &styled_pane_path,
            "✻ Finished\n────────────────────\n\u{1b}[39m❯\u{a0}\u{1b}[2mfix the horizon.rs comment too\u{1b}[0m\n────────────────────\nFable 5\n⏵⏵ bypass permissions on\n",
        )
        .unwrap();
        fs::write(&cursor_path, "32,2\n").unwrap();
        assert!(!runtime.session_input_ready("sm-test", "claude"));
    }

    #[test]
    fn restore_readiness_waits_for_the_resumed_claude_composer() {
        let (tmux_binary, _log_path, temp_dir) = fake_tmux_binary();
        let pane_path = temp_dir.join("pane");
        let styled_pane_path = temp_dir.join("styled-pane");
        let cursor_path = temp_dir.join("cursor");
        // Claude is still reloading the resumed conversation: no composer.
        fs::write(&pane_path, "Resuming conversation…\n").unwrap();
        fs::write(&styled_pane_path, "Resuming conversation…\n").unwrap();
        fs::write(&cursor_path, "0,0\n").unwrap();
        fs::write(
            &tmux_binary,
            format!(
                r#"#!/bin/sh
if [ "$1" = "-L" ]; then
  shift 2
fi
case "$1" in
  capture-pane)
    case " $* " in
      *' -e '*) cat "{}" ;;
      *) cat "{}" ;;
    esac
    exit 0
    ;;
  display-message) cat "{}"; exit 0 ;;
  *) exit 0 ;;
esac
"#,
                styled_pane_path.display(),
                pane_path.display(),
                cursor_path.display(),
            ),
        )
        .unwrap();
        let mut permissions = fs::metadata(&tmux_binary).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&tmux_binary, permissions).unwrap();
        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
        runtime.tmux_binary = tmux_binary.display().to_string();

        let delay = Duration::from_millis(400);
        let writer = thread::spawn(move || {
            thread::sleep(delay);
            fs::write(
                &pane_path,
                "✻ Finished\n────────────────────\n❯\u{a0}fix the horizon.rs comment too\n────────────────────\nFable 5\n⏵⏵ bypass permissions on\n",
            )
            .unwrap();
            fs::write(
                &styled_pane_path,
                "✻ Finished\n────────────────────\n\u{1b}[39m❯\u{a0}\u{1b}[2mfix the horizon.rs comment too\u{1b}[0m\n────────────────────\nFable 5\n⏵⏵ bypass permissions on\n",
            )
            .unwrap();
            fs::write(&cursor_path, "2,2\n").unwrap();
        });
        let started = Instant::now();
        runtime
            .wait_for_restore_readiness("sm-test", "claude")
            .unwrap();
        assert!(started.elapsed() >= delay);
        writer.join().unwrap();
    }

    #[test]
    fn claude_composer_readiness_rejects_a_stale_prompt_before_running_output() {
        let pane = "❯\n────────────────────\nFable 5\n✽ Thinking through the task…\n";
        assert!(!claude_composer_layout_is_candidate(pane));
    }

    #[test]
    fn claude_placeholder_style_proof_rejects_typed_and_malformed_lookalikes() {
        let pane = concat!(
            "○ low · /effort\n",
            "────────────────────\n",
            "❯\u{a0}Try \"how does this work?\"\n",
            "────────────────────\n",
            "Fable 5\n",
            "⏵⏵ bypass permissions on\n",
        );

        assert!(claude_composer_layout_is_candidate(pane));
        let contextual = pane.replace(
            "❯\u{a0}Try \"how does this work?\"",
            "❯\u{a0}fix the horizon.rs comment too",
        );
        assert!(claude_composer_layout_is_candidate(&contextual));
        assert!(claude_empty_composer_cursor(&contextual, 2, 2));
        assert!(claude_styled_composer_has_dim_suggestion(
            "❯\u{a0}fix the horizon.rs comment too",
            "\u{1b}[39m❯\u{a0}\u{1b}[2mfix the horizon.rs comment too\u{1b}[0m"
        ));
        assert!(claude_capture_frames_match(
            "Ran 1 shell command\n❯\u{a0}fix the horizon.rs comment too\n",
            "\u{1b}[38;5;246mRan 1 shell command \u{1b}[39m\n\u{1b}[39m❯\u{a0}\u{1b}[2mfix the horizon.rs comment too\u{1b}[0m\n",
        ));
        assert!(claude_capture_frames_match(
            "Commented on PR #1003\n❯\u{a0}re-review it\n",
            "Commented on PR \u{1b}]8;id=review;https://example.test/pull/1003\u{1b}\\#1003\u{1b}]8;;\u{1b}\\\n\u{1b}[39m❯\u{a0}\u{1b}[2mre-review it\u{1b}[0m\n",
        ));
        assert!(claude_capture_frames_match(
            "PR #1003\n",
            "PR \u{1b}]8;;https://example.test/pull/1003\u{7}#1003\u{1b}]8;;\u{7}\n",
        ));
        assert!(!claude_capture_frames_match(
            "PR #1003\n",
            "PR \u{1b}]8;;https://example.test/pull/1003\u{1b}\\#1003\n",
        ));
        assert!(!claude_capture_frames_match(
            "PR #1003\n",
            "PR \u{1b}]8;;\u{1b}\\#1003\n",
        ));
        assert!(claude_capture_frames_match(
            "PR #1003 and #1004\n",
            "PR \u{1b}]8;;https://example.test/pull/1003\u{1b}\\#1003\u{1b}]8;;\u{1b}\\ and \u{1b}]8;;https://example.test/pull/1004\u{1b}\\#1004\u{1b}]8;;\u{1b}\\\n",
        ));
        assert!(!claude_capture_frames_match(
            "PR #1003 and #1004\n",
            "PR \u{1b}]8;;https://example.test/pull/1003\u{1b}\\#1003 and \u{1b}]8;;https://example.test/pull/1004\u{1b}\\#1004\u{1b}]8;;\u{1b}\\\u{1b}]8;;\u{1b}\\\n",
        ));
        assert!(!claude_capture_frames_match(
            "Commented on PR #1003\n❯\u{a0}re-review it\n",
            "Commented on PR \u{1b}]0;forged title\u{7}#1003\n\u{1b}[39m❯\u{a0}\u{1b}[2mre-review it\u{1b}[0m\n",
        ));
        assert!(!claude_capture_frames_match(
            "Commented on PR #1003\n❯\u{a0}re-review it\n",
            "Commented on PR \u{1b}]8;id=review;https://example.test/pull/1003#1003\n\u{1b}[39m❯\u{a0}\u{1b}[2mre-review it\u{1b}[0m\n",
        ));
        assert!(!claude_capture_frames_match(
            "Ran 1 shell command\n❯\u{a0}fix the horizon.rs comment too\n",
            "Ran 2 shell commands\n\u{1b}[39m❯\u{a0}\u{1b}[2mfix the horizon.rs comment too\u{1b}[0m\n",
        ));
        assert!(!claude_capture_frames_match(
            "Ran 1 shell command\n❯\u{a0}fix the horizon.rs comment too\n",
            "Ran 1 shell command\n\u{1b}[39m❯\u{a0}\u{1b}[2mfix the horizon.rs comment too\u{1b}[0m",
        ));
        let queued = pane.replace(
            "❯\u{a0}Try \"how does this work?\"",
            "❯\u{a0}Press up to edit queued messages",
        );
        assert!(!claude_composer_layout_is_candidate(&queued));
        assert!(!claude_empty_composer_cursor(&queued, 2, 2));
        assert!(claude_empty_composer_cursor(pane, 2, 2));
        assert!(!claude_empty_composer_cursor(pane, 32, 2));
        assert!(claude_styled_composer_has_dim_suggestion(
            "❯\u{a0}Try \"how does this work?\"",
            "\u{1b}[39m❯\u{a0}\u{1b}[2mTry \"how does this work?\"\u{1b}[0m"
        ));
        assert!(!claude_styled_composer_has_dim_suggestion(
            "❯\u{a0}Try \"how does this work?\"",
            "❯\u{a0}Try \"how does this work?\""
        ));
        assert!(!claude_styled_composer_has_dim_suggestion(
            "❯\u{a0}Try \"how does this work?\"",
            "❯\u{a0}\u{1b}[2mTry\u{1b}[22m \"how does this work?\""
        ));
        assert!(!claude_styled_composer_has_dim_suggestion(
            "❯\u{a0}Try \"how does this work?\"",
            "❯\u{a0}\u{1b}[2mTry \"how does this work?\"\u{1b}["
        ));
        assert!(!claude_styled_composer_has_dim_suggestion(
            "❯\u{a0}Try \"how does this work?\"",
            "\u{1b}[38;5;2m❯\u{a0}Try \"how does this work?\"\u{1b}[39m"
        ));
        assert!(!claude_styled_composer_has_dim_suggestion(
            "❯\u{a0}Try \"how does this work?\"",
            "\u{1b}[38;2;10;20;30m❯\u{a0}Try \"how does this work?\"\u{1b}[39m"
        ));
        assert!(claude_styled_composer_has_dim_suggestion(
            "❯\u{a0}Try \"how does this work?\"",
            "\u{1b}[38;5;2m❯\u{a0}\u{1b}[2mTry \"how does this work?\"\u{1b}[0m"
        ));
        assert!(!claude_styled_composer_has_dim_suggestion(
            "❯\u{a0}Try \"how does this work?\"",
            "❯\u{a0}\u{1b}[38;2;10;20mTry \"how does this work?\"\u{1b}[0m"
        ));
        assert!(!claude_styled_composer_has_dim_suggestion(
            "❯\u{a0}Try \"how does this work?\"",
            "❯\u{a0}\u{1b}[+2mTry \"how does this work?\"\u{1b}[0m"
        ));
        assert!(!claude_styled_composer_has_dim_suggestion(
            "❯\u{a0}Try \"how does this work?\"",
            "❯\u{a0}\u{1b}[2mTry \u{1b}[ 1q\"how does this work?\"\u{1b}[0m"
        ));
    }

    #[test]
    fn claude_empty_composer_cursor_rejects_typed_or_stale_prompt_rows() {
        let pane = "Earlier output\n❯\n────────────────────\nFable 5\n";

        assert!(claude_empty_composer_cursor(pane, 1, 1));
        assert!(!claude_empty_composer_cursor(pane, 2, 1));
        assert!(!claude_empty_composer_cursor(pane, 1, 0));
    }

    #[test]
    fn claude_initial_brief_acceptance_requires_a_new_matching_user_turn() {
        let temp_dir = tempfile_path("claude-transcript-ack");
        fs::create_dir_all(&temp_dir).unwrap();
        let transcript = temp_dir.join("provider-session.jsonl");
        let provider_session_id = "11111111-1111-4111-8111-111111111111";
        let startup = serde_json::json!({"type":"mode", "sessionId": provider_session_id});
        let startup = format!("{startup}\n");
        fs::write(&transcript, &startup).unwrap();
        let offset = startup.len() as u64;

        assert!(!claude_transcript_has_matching_user_turn(
            &transcript,
            offset,
            provider_session_id,
            "exact immutable brief"
        ));

        let malformed = "{not-json}\n";
        let wrong_session = serde_json::json!({
            "type":"user", "sessionId":"22222222-2222-4222-8222-222222222222",
            "message":{"content":"exact immutable brief"}
        });
        let wrong_prompt = serde_json::json!({
            "type":"user", "sessionId":provider_session_id,
            "message":{"content":"different brief"}
        });
        fs::write(
            &transcript,
            format!("{startup}{malformed}{wrong_session}\n{wrong_prompt}\n"),
        )
        .unwrap();
        assert!(!claude_transcript_has_matching_user_turn(
            &transcript,
            offset,
            provider_session_id,
            "exact immutable brief"
        ));

        let accepted = serde_json::json!({
            "type":"user", "sessionId":provider_session_id,
            "message":{"content":"exact immutable brief"}
        });
        fs::write(
            &transcript,
            format!("{startup}{malformed}{wrong_session}\n{wrong_prompt}\n{accepted}\n"),
        )
        .unwrap();
        assert!(claude_transcript_has_matching_user_turn(
            &transcript,
            offset,
            provider_session_id,
            "exact immutable brief"
        ));
    }

    #[test]
    fn claude_brief_acceptance_requires_the_complete_paste_envelope() {
        let prompt = "Read this brief.\n\n  Preserve indentation and 漢字.\n";
        let wrapped =
            format!("\n\n<pasted_content id=\"c10a\">\n{prompt}\n</pasted_content id=\"c10a\">\n");
        assert!(claude_brief_text_matches(&wrapped, prompt));
        assert!(claude_brief_text_matches(
            &wrapped.replace(prompt, prompt.trim()),
            prompt
        ));
        for wrong in [
            wrapped.replace("Preserve", "Change"),
            wrapped.replace("  Preserve", " Preserve"),
            wrapped.replace(
                "</pasted_content id=\"c10a\">",
                "</pasted_content id=\"c10b\">",
            ),
            wrapped.replace("c10a", ""),
            wrapped.replace("c10a", "not-an-id"),
            format!("unrelated instructions{wrapped}"),
            format!("{wrapped}unrelated instructions"),
            format!("{wrapped}{wrapped}"),
            wrapped.replace("</pasted_content id=\"c10a\">", ""),
        ] {
            assert!(!claude_brief_text_matches(&wrong, prompt), "{wrong:?}");
        }
        // A brief that itself contains markup is still matched literally.
        assert!(claude_brief_text_matches(&wrapped, &wrapped));
        assert!(!claude_brief_text_matches(&wrapped, "Preserve indentation"));
    }

    #[test]
    fn claude_brief_acceptance_matches_escaped_nested_pastes_only_inside_an_envelope() {
        let prompt =
            "Handoff\n<pasted_content id=\"f5d5\">\nPrior brief\n</pasted_content id=\"f5d5\">\n";
        let escaped = prompt
            .replace("<pasted_content", "<\\pasted_content")
            .replace("</pasted_content", "<\\/pasted_content");
        let wrapped =
            format!("\n\n<pasted_content id=\"96a2\">\n{escaped}\n</pasted_content id=\"96a2\">");
        assert!(claude_brief_text_matches(&wrapped, prompt));
        assert!(claude_brief_text_matches(
            &wrapped.replace(&escaped, escaped.trim()),
            prompt
        ));
        for wrong in [
            escaped.clone(),
            wrapped.replace("Prior brief", "Changed brief"),
            wrapped.replace("f5d5", "f5d6"),
            wrapped.replace("<\\/pasted_content", "</pasted_content"),
            wrapped.replace(
                "</pasted_content id=\"96a2\">",
                "</pasted_content id=\"96a3\">",
            ),
            format!("extra instructions{wrapped}"),
            format!("{wrapped}extra instructions"),
        ] {
            assert!(!claude_brief_text_matches(&wrong, prompt), "{wrong:?}");
        }
    }

    #[test]
    fn claude_initial_brief_acceptance_allows_only_boundary_whitespace_trimming() {
        let root = tempfile_path("claude-trimmed-brief");
        fs::create_dir_all(&root).unwrap();
        let path = root.join("transcript.jsonl");
        let body = format!(
            "Read `the brief`.\n\n- {}\n1. Finish → report.",
            "detail ".repeat(350)
        );
        let prompt = format!("  \n{body}\n");
        let entry = serde_json::json!({
            "type": "user", "sessionId": "provider-id",
            "message": {"content": body}
        });
        fs::write(&path, format!("{entry}\n")).unwrap();
        assert!(claude_transcript_has_matching_user_turn(
            &path,
            0,
            "provider-id",
            &prompt
        ));
        for wrong in [
            prompt.replace("detail", "changed"),
            prompt.replace("\n\n", "\n"),
        ] {
            assert!(!claude_transcript_has_matching_user_turn(
                &path,
                0,
                "provider-id",
                &wrong
            ));
        }
        assert!(!claude_transcript_has_matching_user_turn(
            &path,
            0,
            "other-provider",
            &prompt
        ));
        assert!(!claude_transcript_has_matching_user_turn(
            &path,
            fs::metadata(&path).unwrap().len(),
            "provider-id",
            &prompt
        ));
    }

    #[test]
    fn claude_initial_brief_transcript_created_by_the_submission_is_acceptance() {
        let root = tempfile_path("claude-lazy-transcript-root");
        let working_dir = tempfile_path("claude-lazy-transcript-working-dir");
        fs::create_dir_all(&working_dir).unwrap();
        let provider_session_id = "11111111-1111-4111-8111-111111111111";
        let transcript = ClaudeInitialBriefTranscript::before_submission(
            std::slice::from_ref(&root),
            working_dir.to_str().unwrap(),
            provider_session_id,
        );
        assert!(!transcript.has_accepted("exact immutable brief", true));

        // Claude 2.1.280 writes no transcript until the first turn arrives.
        let path = transcript.direct_candidates[0].clone();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let startup = serde_json::json!({"type":"mode", "sessionId": provider_session_id});
        let accepted = serde_json::json!({
            "type":"user", "sessionId":provider_session_id,
            "message":{"content":"exact immutable brief"}
        });
        fs::write(&path, format!("{startup}\n{accepted}\n")).unwrap();
        assert!(transcript.has_accepted("exact immutable brief", false));
    }

    #[test]
    fn claude_initial_brief_transcript_ignores_turns_written_before_submission() {
        let root = tempfile_path("claude-eager-transcript-root");
        let working_dir = tempfile_path("claude-eager-transcript-working-dir");
        fs::create_dir_all(&working_dir).unwrap();
        let provider_session_id = "11111111-1111-4111-8111-111111111111";
        let path = claude_transcript_candidates(
            std::slice::from_ref(&root),
            working_dir.to_str().unwrap(),
            provider_session_id,
        )[0]
        .clone();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let earlier = serde_json::json!({
            "type":"user", "sessionId":provider_session_id,
            "message":{"content":"exact immutable brief"}
        });
        fs::write(&path, format!("{earlier}\n")).unwrap();

        let transcript = ClaudeInitialBriefTranscript::before_submission(
            std::slice::from_ref(&root),
            working_dir.to_str().unwrap(),
            provider_session_id,
        );
        assert!(!transcript.has_accepted("exact immutable brief", true));

        fs::write(&path, format!("{earlier}\n{earlier}\n")).unwrap();
        assert!(transcript.has_accepted("exact immutable brief", false));
    }

    /// A Claude 2.1.280 idle pane captured at tmux's detached 80x24 size.
    #[test]
    fn claude_2_1_280_idle_composer_is_an_empty_composer() {
        let divider = "─".repeat(80);
        let mut plain = vec![
            String::new(),
            " ▐▛███▛█   Claude Code v2.1.280".to_owned(),
            "▝▜██████▀  Opus 5.5 (1M context) with high effort · Claude Max".to_owned(),
            "  ▝▝ ▝▝    /…/probe".to_owned(),
        ];
        plain.extend(std::iter::repeat_n(String::new(), 15));
        plain.extend([
            divider.clone(),
            "❯\u{a0}Try \"fix typecheck errors\"".to_owned(),
            divider.clone(),
            "  Opus 5.5 (1M context)".to_owned(),
            "  ⏵⏵ auto mode on (shift+tab to cycle) · ← for agents".to_owned(),
        ]);
        let mut styled = plain[..19].to_vec();
        styled.extend([
            format!("\u{1b}[38;5;244m{divider}"),
            "\u{1b}[39m❯\u{a0}\u{1b}[2mTry \"fix typecheck errors\"\u{1b}[0m".to_owned(),
            format!("\u{1b}[38;5;244m{divider}"),
            "\u{1b}[39m  \u{1b}[38;5;246mOpus 5.5 (1M context)\u{1b}[39m".to_owned(),
            "  \u{1b}[38;5;220m⏵⏵ auto mode on\u{1b}[38;5;246m (shift+tab to cycle) · ← for agents\u{1b}[39m".to_owned(),
        ]);
        let plain = plain.join("\n");
        let styled = styled.join("\n");

        assert!(claude_composer_layout_is_candidate(&plain));
        assert!(claude_empty_composer_cursor(&plain, 2, 20));
        assert!(claude_capture_frames_match(&plain, &styled));
        assert!(claude_styled_composer_has_dim_suggestion(
            plain.lines().nth(20).unwrap(),
            styled.lines().nth(20).unwrap()
        ));
    }

    #[test]
    fn claude_initial_brief_transcript_candidate_uses_the_provider_uuid() {
        let root = tempfile_path("claude-transcript-root");
        let working_dir = tempfile_path("claude-transcript-working-dir");
        fs::create_dir_all(&working_dir).unwrap();
        let provider_session_id = "11111111-1111-4111-8111-111111111111";
        let candidates = claude_transcript_candidates(
            std::slice::from_ref(&root),
            working_dir.to_str().unwrap(),
            provider_session_id,
        );

        assert_eq!(candidates.len(), 1);
        assert_eq!(
            candidates[0].file_name().and_then(|name| name.to_str()),
            Some("11111111-1111-4111-8111-111111111111.jsonl")
        );
    }

    #[test]
    fn codex_directory_trust_prompt_is_accepted_without_matching_incidental_text() {
        let legacy = "> You are in /repo\nDo you trust the contents of this directory?\n1. Yes, continue\n2. No, quit\nPress enter to continue\n";
        let folder_access = include_str!("../tests/fixtures/codex_0160_directory_trust.txt");
        for pane in [legacy, folder_access] {
            let (tmux_binary, log_path, _temp_dir) = fake_tmux_binary();
            fs::write(
                &tmux_binary,
                format!(
                    r#"#!/bin/sh
printf '%s\n' "$*" >> "{}"
case "$1" in
  has-session) exit 0 ;;
  capture-pane)
    cat <<'PANE'
{pane}
PANE
    exit 0
    ;;
  *) exit 0 ;;
esac
"#,
                    log_path.display(),
                ),
            )
            .unwrap();
            let mut permissions = fs::metadata(&tmux_binary).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&tmux_binary, permissions).unwrap();
            let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
            runtime.tmux_binary = tmux_binary.display().to_string();

            assert!(runtime
                .accept_codex_directory_trust_prompt("sm-test")
                .unwrap());
            assert!(fs::read_to_string(&log_path)
                .unwrap()
                .contains("send-keys -t sm-test Enter"));
        }
    }

    #[test]
    fn incidental_trust_text_does_not_submit_input() {
        for pane in [
            "The docs ask: Do you trust the contents of this directory?",
            "The docs ask: Trust this folder? Trust and continue / Open restricted",
        ] {
            assert!(!is_codex_directory_trust_prompt(pane));
        }
    }

    #[test]
    fn claude_directory_trust_requires_the_complete_picker_and_selected_option() {
        let pane = include_str!("../tests/fixtures/claude_directory_trust.txt");
        assert_eq!(claude_directory_trust_selection(pane), Some(false));
        let yes_selected = pane
            .replace("❯ No, exit", "  No, exit")
            .replace("  Yes, I trust this folder", "❯ Yes, I trust this folder");
        assert_eq!(claude_directory_trust_selection(&yes_selected), Some(true));
        for changed in [
            pane.replace("Accessing workspace:", ""),
            pane.replace("Quick safety check:", ""),
            pane.replace("❯ No, exit", "No, exit"),
            pane.replace("Yes, I trust this folder", "Allow this action"),
            pane.replace("Enter to confirm", ""),
            pane.replace("Esc to cancel", ""),
            format!("The docs ask: {}", pane.replace('\n', " ")),
        ] {
            assert_eq!(
                claude_directory_trust_selection(&changed),
                None,
                "{changed}"
            );
        }
    }

    #[test]
    fn codex_folder_trust_requires_selected_trust_option_and_confirmation_hint() {
        let pane = include_str!("../tests/fixtures/codex_0160_directory_trust.txt");
        assert!(is_codex_directory_trust_prompt(pane));
        assert!(is_codex_directory_trust_prompt(&pane.replace(
            "enter continue · esc quit",
            "Press Enter to continue."
        )));
        for changed in [
            pane.replace("› 1. Trust and continue", "  1. Trust and continue")
                .replace("  2. Quit", "› 2. Quit"),
            pane.replace("Trust and continue", "Open restricted"),
            pane.replace("enter continue · esc quit", ""),
            pane.replace("Trust this folder?", ""),
        ] {
            assert!(!is_codex_directory_trust_prompt(&changed));
        }
    }

    #[test]
    fn settle_delay_grows_for_large_multiline_input() {
        let runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
        assert_eq!(
            runtime.compute_settle_delay("short"),
            Duration::from_millis(300)
        );
        assert!(runtime.compute_settle_delay(&"x".repeat(2048)) > Duration::from_millis(300));
        assert!(runtime.compute_settle_delay("one\ntwo\nthree") > Duration::from_millis(300));
    }

    #[test]
    fn managed_session_command_exports_canonical_and_legacy_session_ids() {
        let command = managed_session_command("claude", "session'42", Some("credential'42"), None);
        assert!(command.contains("export SESSION_MANAGER_ID='session'\\''42'"));
        assert!(command.contains("export CLAUDE_SESSION_MANAGER_ID='session'\\''42'"));
        assert!(command.contains("export SM_SESSION_CREDENTIAL='credential'\\''42'"));
        assert!(command.contains("unset CLAUDECODE"));
        assert!(command.contains("export ENABLE_TOOL_SEARCH=false"));
        assert!(command.ends_with("; claude"));
    }

    #[cfg(unix)]
    #[test]
    fn managed_session_resolves_the_client_installed_beside_the_server() {
        let install_dir = tempfile_path("managed-client-dir");
        fs::create_dir_all(&install_dir).unwrap();
        let server = install_dir.join("sm-server");
        assert_eq!(managed_client_dir(&server), None);

        let client = install_dir.join("sm");
        fs::write(&client, "#!/bin/sh\n").unwrap();
        assert_eq!(managed_client_dir(&server), None, "sm must be executable");
        fs::set_permissions(&client, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(managed_client_dir(&server), Some(install_dir.clone()));

        // The inherited PATH names a worktree that no longer exists; the
        // session must still resolve this server's client first.
        let command =
            managed_session_command("command -v sm", "session-1", None, Some(&install_dir));
        let output = Command::new("/bin/sh")
            .args(["-c", command.as_str()])
            .env("PATH", "/deleted-worktree/.local/bin:/usr/bin:/bin")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            client.display().to_string()
        );
        let _ = fs::remove_dir_all(install_dir);
    }

    #[cfg(unix)]
    #[test]
    fn session_spawned_from_a_deleted_install_follows_the_shim_home() {
        let root = tempfile_path("client-shim");
        let worktree = root.join("worktree/.local/bin");
        let prod = root.join("prod/.local/bin");
        let shim = root.join("state/bin");
        for (dir, name) in [(&worktree, "worktree"), (&prod, "prod")] {
            fs::create_dir_all(dir).unwrap();
            let client = dir.join("sm");
            fs::write(&client, format!("#!/bin/sh\necho {name}\n")).unwrap();
            fs::set_permissions(&client, fs::Permissions::from_mode(0o755)).unwrap();
        }

        // The worktree install serves when the session spawns.
        point_client_shim(&shim, &worktree).unwrap();
        point_client_shim(&shim, &worktree).unwrap();
        let command = managed_session_command("sm", "session-1", None, Some(&shim));
        let run = || {
            Command::new("/bin/sh")
                .args(["-c", command.as_str()])
                .env("PATH", "/usr/bin:/bin")
                .output()
                .unwrap()
        };
        assert_eq!(String::from_utf8_lossy(&run().stdout).trim(), "worktree");

        // The service moves home and the worktree is deleted.
        point_client_shim(&shim, &prod).unwrap();
        fs::remove_dir_all(root.join("worktree")).unwrap();
        let output = run();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "prod");
        assert_eq!(
            fs::read_dir(&shim).unwrap().count(),
            1,
            "no staged links left"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn tmux_no_current_target_counts_as_session_gone() {
        let error = anyhow::anyhow!("tmux command failed: no current target");
        assert!(is_tmux_session_gone_error(&error));
    }

    #[test]
    fn tmux_missing_pane_counts_as_session_gone() {
        let error = anyhow::anyhow!("tmux command failed: can't find pane: sm-rust-claude-x");
        assert!(is_tmux_session_gone_error(&error));
    }

    #[test]
    fn restore_teardown_kills_without_an_existence_preflight() {
        let (tmux_binary, log_path, _temp_dir) = fake_tmux_binary();
        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
        runtime.tmux_binary = tmux_binary.display().to_string();

        assert_eq!(
            runtime.teardown_session_for_restore("sm-test"),
            RestoreTmuxTeardownOutcome::Killed
        );
        let log = fs::read_to_string(log_path).unwrap();
        assert!(log.contains("kill-session -t =sm-test"));
        assert!(!log.contains("has-session"));
    }

    #[cfg(unix)]
    #[test]
    fn restore_teardown_treats_only_authoritative_absence_as_idempotent() {
        {
            let message = "can't find session: sm-test";
            let (tmux_binary, _log_path, _temp_dir) = fake_tmux_binary();
            fs::write(
                &tmux_binary,
                format!(
                    "#!/bin/sh\necho '{}' >&2\nexit 1\n",
                    message.replace('\'', "'\\''")
                ),
            )
            .unwrap();
            let mut permissions = fs::metadata(&tmux_binary).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&tmux_binary, permissions).unwrap();
            let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
            runtime.tmux_binary = tmux_binary.display().to_string();

            assert_eq!(
                runtime.teardown_session_for_restore("sm-test"),
                RestoreTmuxTeardownOutcome::AlreadyAbsent,
                "message: {message}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn restore_teardown_keeps_transport_failures_inconclusive() {
        for message in [
            "no current target",
            "no server running on /tmp/tmux-501/default",
            "error connecting to /tmp/tmux-501/session-manager (No such file or directory)",
            "error connecting to /tmp/tmux-501/session-manager (Connection refused)",
            "permission denied while contacting tmux server",
            "lost server connection",
            "server exited unexpectedly",
        ] {
            let (tmux_binary, _log_path, _temp_dir) = fake_tmux_binary();
            fs::write(
                &tmux_binary,
                format!(
                    "#!/bin/sh\necho '{}' >&2\nexit 1\n",
                    message.replace('\'', "'\\''")
                ),
            )
            .unwrap();
            let mut permissions = fs::metadata(&tmux_binary).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&tmux_binary, permissions).unwrap();
            let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
            runtime.tmux_binary = tmux_binary.display().to_string();

            assert!(matches!(
                runtime.teardown_session_for_restore("sm-test"),
                RestoreTmuxTeardownOutcome::Inconclusive { reason }
                    if reason.contains(message)
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn restore_liveness_probe_is_exact_and_tri_state() {
        for (label, status, message, expected) in [
            ("live", 0, "", RestoreTmuxLivenessOutcome::Live),
            (
                "absent",
                1,
                "can't find session: sm-test",
                RestoreTmuxLivenessOutcome::Absent,
            ),
            (
                "transport",
                1,
                "error connecting to /tmp/tmux-501/session-manager (No such file or directory)",
                RestoreTmuxLivenessOutcome::Inconclusive {
                    reason: "tmux has-session failed: error connecting to /tmp/tmux-501/session-manager (No such file or directory)".to_owned(),
                },
            ),
        ] {
            let (tmux_binary, log_path, _temp_dir) = fake_tmux_binary();
            fs::write(
                &tmux_binary,
                format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nprintf '%s\\n' '{}' >&2\nexit {status}\n",
                    log_path.display(),
                    message.replace('\'', "'\\''")
                ),
            )
            .unwrap();
            let mut permissions = fs::metadata(&tmux_binary).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&tmux_binary, permissions).unwrap();
            let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
            runtime.tmux_binary = tmux_binary.display().to_string();

            assert_eq!(
                runtime.probe_session_for_restore("sm-test"),
                expected,
                "{label}"
            );
            assert_eq!(
                fs::read_to_string(log_path).unwrap(),
                "has-session -t =sm-test\n"
            );
        }
    }

    #[test]
    fn test_isolation_refuses_the_default_tmux_socket() {
        let default_socket = TmuxRuntime::from_config(&RustCoreConfig::default());
        let error = default_socket.session_exists("sm-test").unwrap_err();
        assert!(error.to_string().contains("tmux_socket_name"), "{error}");
        assert!(default_socket.ensure_recovery_server_anchor().is_err());
        assert!(matches!(
            default_socket.probe_session_for_restore("sm-test"),
            RestoreTmuxLivenessOutcome::Inconclusive { reason }
                if reason.contains("tmux_socket_name")
        ));

        // A session record without its own socket clears the configured one.
        let configured = TmuxRuntime::from_config(&RustCoreConfig {
            tmux_socket_name: Some("sm-private".to_owned()),
            ..RustCoreConfig::default()
        });
        assert!(configured
            .for_socket_name(None)
            .session_exists("sm-test")
            .is_err());

        assert!(
            refuse_default_tmux_socket_under_test_isolation("tmux", Some("sm-private")).is_ok()
        );
        assert!(refuse_default_tmux_socket_under_test_isolation("tmux", Some(" ")).is_err());
        assert!(refuse_default_tmux_socket_under_test_isolation("/tmp/fake-tmux", None).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn real_tmux_missing_socket_is_inconclusive_both_cold_and_live() {
        if !Command::new("tmux")
            .arg("-V")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            return;
        }

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let socket_name = format!("sm-restore-teardown-{}-{unique}", std::process::id());
        let session_name = format!("sm-restore-{}", std::process::id());
        let runtime = TmuxRuntime::from_config(&RustCoreConfig {
            tmux_socket_name: Some(socket_name.clone()),
            ..RustCoreConfig::default()
        });

        assert!(matches!(
            runtime.teardown_session_for_restore(&session_name),
            RestoreTmuxTeardownOutcome::Inconclusive { reason }
                if reason.contains("No such file or directory")
        ));

        let created = runtime
            .tmux_command(["new-session", "-d", "-s", session_name.as_str(), "sleep 30"])
            .unwrap()
            .output()
            .unwrap();
        assert!(
            created.status.success(),
            "failed to create real tmux fixture: {}",
            String::from_utf8_lossy(&created.stderr)
        );
        let server_pid = runtime
            .tmux_command([
                "display-message",
                "-p",
                "-t",
                session_name.as_str(),
                "#{pid}",
            ])
            .unwrap()
            .output()
            .unwrap();
        let server_pid = String::from_utf8(server_pid.stdout).unwrap();
        let server_pid = server_pid.trim().to_owned();
        let _server_guard = RealTmuxServerGuard {
            runtime: runtime.clone(),
            server_pid: server_pid.clone(),
            temp_root: None,
        };
        let socket_path = runtime
            .tmux_command([
                "display-message",
                "-p",
                "-t",
                session_name.as_str(),
                "#{socket_path}",
            ])
            .unwrap()
            .output()
            .unwrap();
        let socket_path = PathBuf::from(String::from_utf8(socket_path.stdout).unwrap().trim());
        assert!(socket_path.ends_with(&socket_name));
        fs::remove_file(&socket_path).unwrap();

        let outcome = runtime.teardown_session_for_restore(&session_name);
        let liveness = runtime.probe_session_for_restore(&session_name);
        let server_still_live = Command::new("kill")
            .args(["-0", server_pid.as_str()])
            .status()
            .is_ok_and(|status| status.success());
        assert!(matches!(
            outcome,
            RestoreTmuxTeardownOutcome::Inconclusive { reason }
                if reason.contains("No such file or directory")
        ));
        assert!(matches!(
            liveness,
            RestoreTmuxLivenessOutcome::Inconclusive { reason }
                if reason.contains("No such file or directory")
        ));
        assert!(
            server_still_live,
            "tmux server exited after its socket was unlinked"
        );

        Command::new("kill")
            .args(["-USR1", server_pid.as_str()])
            .status()
            .unwrap();
        let recovered = runtime
            .tmux_command(["has-session", "-t", session_name.as_str()])
            .unwrap()
            .status()
            .unwrap();
        assert!(recovered.success());
    }

    #[cfg(unix)]
    #[test]
    fn real_tmux_default_socket_is_inconclusive_both_cold_and_unlinked_live() {
        if !Command::new("tmux")
            .arg("-V")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            return;
        }

        // Keep this path short enough for tmux's AF_UNIX socket limit on macOS.
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_root = PathBuf::from(format!("/tmp/sm-rtd-{}-{unique}", std::process::id()));
        fs::create_dir_all(&temp_root).unwrap();
        let canonical_temp_root = fs::canonicalize(&temp_root).unwrap();
        let tmux_wrapper = temp_root.join("tmux-isolated");
        fs::write(
            &tmux_wrapper,
            format!(
                "#!/bin/sh\nunset TMUX\nexport TMUX_TMPDIR={}\nexec tmux \"$@\"\n",
                shell_quote_path(&temp_root)
            ),
        )
        .unwrap();
        let mut permissions = fs::metadata(&tmux_wrapper).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&tmux_wrapper, permissions).unwrap();

        let session_name = format!("sm-restore-default-{}", std::process::id());
        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
        runtime.tmux_binary = tmux_wrapper.display().to_string();

        let cold_outcome = runtime.teardown_session_for_restore(&session_name);
        assert!(
            matches!(
                cold_outcome,
                RestoreTmuxTeardownOutcome::Inconclusive { .. }
            ),
            "cold default socket outcome: {cold_outcome:?}"
        );

        let created = runtime
            .tmux_command(["new-session", "-d", "-s", session_name.as_str(), "sleep 30"])
            .unwrap()
            .output()
            .unwrap();
        assert!(
            created.status.success(),
            "failed to create isolated default-socket fixture: {}",
            String::from_utf8_lossy(&created.stderr)
        );
        let server_pid = runtime
            .tmux_command([
                "display-message",
                "-p",
                "-t",
                session_name.as_str(),
                "#{pid}",
            ])
            .unwrap()
            .output()
            .unwrap();
        let server_pid = String::from_utf8(server_pid.stdout)
            .unwrap()
            .trim()
            .to_owned();
        let _server_guard = RealTmuxServerGuard {
            runtime: runtime.clone(),
            server_pid: server_pid.clone(),
            temp_root: Some(temp_root.clone()),
        };
        let socket_path = runtime
            .tmux_command([
                "display-message",
                "-p",
                "-t",
                session_name.as_str(),
                "#{socket_path}",
            ])
            .unwrap()
            .output()
            .unwrap();
        let socket_path = PathBuf::from(String::from_utf8(socket_path.stdout).unwrap().trim());
        assert!(socket_path.starts_with(&canonical_temp_root));
        fs::remove_file(&socket_path).unwrap();

        let outcome = runtime.teardown_session_for_restore(&session_name);
        let server_still_live = Command::new("kill")
            .args(["-0", server_pid.as_str()])
            .status()
            .is_ok_and(|status| status.success());
        assert!(matches!(
            outcome,
            RestoreTmuxTeardownOutcome::Inconclusive { .. }
        ));
        assert!(server_still_live);
    }

    #[cfg(unix)]
    #[test]
    fn real_tmux_restore_teardown_never_kills_a_prefix_match() {
        if !Command::new("tmux")
            .arg("-V")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            return;
        }

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let socket_name = format!("sm-restore-prefix-{}-{unique}", std::process::id());
        let requested_name = format!("sm-prefix-{}", std::process::id());
        let live_name = format!("{requested_name}-other");
        let runtime = TmuxRuntime::from_config(&RustCoreConfig {
            tmux_socket_name: Some(socket_name),
            ..RustCoreConfig::default()
        });
        let created = runtime
            .tmux_command(["new-session", "-d", "-s", live_name.as_str(), "sleep 30"])
            .unwrap()
            .output()
            .unwrap();
        assert!(created.status.success());
        let server_pid = runtime
            .tmux_command(["display-message", "-p", "-t", live_name.as_str(), "#{pid}"])
            .unwrap()
            .output()
            .unwrap();
        let server_pid = String::from_utf8(server_pid.stdout)
            .unwrap()
            .trim()
            .to_owned();
        let _server_guard = RealTmuxServerGuard {
            runtime: runtime.clone(),
            server_pid,
            temp_root: None,
        };

        assert_eq!(
            runtime.teardown_session_for_restore(&requested_name),
            RestoreTmuxTeardownOutcome::AlreadyAbsent
        );
        assert!(runtime
            .tmux_command(["has-session", "-t", format!("={live_name}").as_str()])
            .unwrap()
            .status()
            .unwrap()
            .success());
    }

    #[test]
    fn claude_display_name_is_a_launch_flag_ahead_of_the_prompt() {
        let runtime = TmuxRuntime::from_config(&RustCoreConfig::default())
            .with_claude_display_name("sm-1931");
        let spec = TmuxSessionSpec {
            session_id: "abc12345".to_owned(),
            session_credential: None,
            tmux_session: "sm-test".to_owned(),
            working_dir: "/tmp".to_owned(),
            log_file: PathBuf::from("/tmp/session.log"),
            provider: "claude".to_owned(),
            initial_message: Some("do the work".to_owned()),
            force_initial_prompt_stdin: false,
            claude_session_id: None,
            model: None,
            reasoning_effort: None,
        };

        let command = runtime.launch_command(&spec, "argv").unwrap();

        assert!(
            command.ends_with("'--name' 'sm-1931' -- 'do the work'"),
            "{command}"
        );
    }

    #[test]
    fn set_status_bar_updates_tmux_status_left() {
        let (tmux_binary, log_path, _temp_dir) = fake_tmux_binary();
        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
        runtime.tmux_binary = tmux_binary.display().to_string();

        assert!(runtime.set_status_bar("sm-test", "deskbar-name").unwrap());

        let log = fs::read_to_string(log_path).unwrap();
        assert!(log.contains("has-session -t sm-test"));
        assert!(log.contains("set-option -t sm-test status-left [deskbar-name]"));
    }

    #[test]
    fn create_session_applies_native_scrollback_and_history_before_provider_window() {
        let (tmux_binary, log_path, temp_dir) = fake_tmux_binary_with_has_session(false);
        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig {
            tmux_socket_name: Some("session-manager".to_owned()),
            tmux_native_scrollback: Some(true),
            tmux_history_limit: Some(100000),
            ..RustCoreConfig::default()
        });
        runtime.tmux_binary = tmux_binary.display().to_string();
        let working_dir = temp_dir.join("repo");
        fs::create_dir_all(&working_dir).unwrap();
        let spec = TmuxSessionSpec {
            session_id: "abc12345".to_owned(),
            session_credential: None,
            tmux_session: "sm-test".to_owned(),
            working_dir: working_dir.display().to_string(),
            log_file: temp_dir.join("session.log"),
            provider: "claude".to_owned(),
            initial_message: None,
            force_initial_prompt_stdin: false,
            claude_session_id: None,
            model: None,
            reasoning_effort: None,
        };

        runtime.create_session(&spec).unwrap();

        let log = fs::read_to_string(log_path).unwrap();
        let lines = log.lines().collect::<Vec<_>>();
        let anchor = position_after(
            &lines,
            "-L session-manager new-session -d -s __sm_server_anchor",
            0,
        );
        let bootstrap = position_after(
            &lines,
            "-L session-manager new-session -d -s sm-test",
            anchor + 1,
        );
        let focus_events = position_after(
            &lines,
            "-L session-manager set-option -g focus-events on",
            bootstrap + 1,
        );
        let status_off = position_after(
            &lines,
            "-L session-manager set-option -g status off",
            focus_events + 1,
        );
        let hyperlinks = position_after(
            &lines,
            "-L session-manager set-option -as terminal-features ,*:hyperlinks",
            status_off + 1,
        );
        let terminal_overrides = position_after(
            &lines,
            "-L session-manager set-option -as terminal-overrides ,*:smcup@:rmcup@",
            hyperlinks + 1,
        );
        let history_limit = position_after(
            &lines,
            "-L session-manager set-option -t sm-test history-limit 100000",
            terminal_overrides + 1,
        );
        let provider_window = position_after(
            &lines,
            "-L session-manager new-window -d -t sm-test -n main",
            history_limit + 1,
        );
        let pipe_pane = position_after(
            &lines,
            "-L session-manager pipe-pane -t sm-test",
            provider_window + 1,
        );

        assert!(anchor < bootstrap);
        assert!(bootstrap < focus_events);
        assert!(focus_events < terminal_overrides);
        assert!(terminal_overrides < history_limit);
        assert!(history_limit < provider_window);
        assert!(provider_window < pipe_pane);
    }

    #[test]
    fn runtime_from_default_app_config_uses_tmux_defaults() {
        let runtime = TmuxRuntime::from_app_config(&AppConfig::default());

        assert!(runtime.tmux_native_scrollback);
        assert_eq!(runtime.tmux_history_limit, Some(100000));
        assert_eq!(runtime.claude_args, vec!["--permission-mode", "auto"]);
        assert_eq!(runtime.codex_args, vec!["--approve-for-me"]);
        assert_eq!(
            runtime.codex_fork_args,
            vec![
                "--approve-for-me",
                "-c",
                "check_for_update_on_startup=false"
            ]
        );
    }

    #[test]
    fn create_session_initializes_socket_options_without_bootstrap() {
        let (tmux_binary, log_path, temp_dir) = fake_tmux_binary_with_has_session(false);
        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig {
            tmux_socket_name: Some("session-manager".to_owned()),
            tmux_native_scrollback: Some(false),
            tmux_history_limit: None,
            ..RustCoreConfig::default()
        });
        runtime.tmux_binary = tmux_binary.display().to_string();
        let working_dir = temp_dir.join("repo");
        fs::create_dir_all(&working_dir).unwrap();
        let spec = TmuxSessionSpec {
            session_id: "abc12345".to_owned(),
            session_credential: None,
            tmux_session: "sm-test".to_owned(),
            working_dir: working_dir.display().to_string(),
            log_file: temp_dir.join("session.log"),
            provider: "claude".to_owned(),
            initial_message: None,
            force_initial_prompt_stdin: false,
            claude_session_id: None,
            model: None,
            reasoning_effort: None,
        };

        runtime.create_session(&spec).unwrap();

        let log = fs::read_to_string(log_path).unwrap();
        let lines = log.lines().collect::<Vec<_>>();
        let direct_session =
            position_after(&lines, "-L session-manager new-session -d -s sm-test", 0);
        let focus_events = position_after(
            &lines,
            "-L session-manager set-option -g focus-events on",
            direct_session + 1,
        );

        assert!(direct_session < focus_events);
        assert!(!log.contains("__sm_bootstrap"));
        assert!(!log.contains("terminal-overrides ,*:smcup@:rmcup@"));
        assert!(!log.contains("history-limit"));
    }

    #[test]
    fn create_session_does_not_mutate_default_tmux_server_options() {
        let (tmux_binary, log_path, temp_dir) = fake_tmux_binary_with_has_session(false);
        let config = RustCoreConfig {
            tmux_native_scrollback: Some(true),
            ..RustCoreConfig::default()
        };
        let mut runtime = TmuxRuntime::from_config(&config);
        runtime.tmux_binary = tmux_binary.display().to_string();
        let working_dir = temp_dir.join("repo");
        fs::create_dir_all(&working_dir).unwrap();
        let spec = TmuxSessionSpec {
            session_id: "abc12345".to_owned(),
            session_credential: None,
            tmux_session: "sm-test".to_owned(),
            working_dir: working_dir.display().to_string(),
            log_file: temp_dir.join("session.log"),
            provider: "claude".to_owned(),
            initial_message: None,
            force_initial_prompt_stdin: false,
            claude_session_id: None,
            model: None,
            reasoning_effort: None,
        };

        runtime.create_session(&spec).unwrap();

        let log = fs::read_to_string(log_path).unwrap();

        assert!(log.contains("new-session -d -s sm-test"));
        assert!(!log.contains("set-option -g focus-events on"));
        assert!(!log.contains("set-option -g status off"));
        assert!(!log.contains("terminal-features ,*:hyperlinks"));
        assert!(!log.contains("terminal-overrides ,*:smcup@:rmcup@"));
        assert!(!log.contains("-L session-manager"));
        assert!(!log.contains(SERVER_ANCHOR_SESSION));
    }

    #[test]
    fn real_tmux_server_start_does_not_inherit_a_racing_threads_pipe() {
        // A pipe another thread has just created is not yet close-on-exec on
        // macOS. A tmux client that daemonizes into the server must not carry
        // it, or that thread waits for EOF forever (sm#1432).
        if !Command::new("tmux")
            .arg("-V")
            .output()
            .is_ok_and(|output| output.status.success())
            || !Command::new("lsof")
                .arg("-v")
                .output()
                .is_ok_and(|output| output.status.success() || !output.stderr.is_empty())
        {
            return;
        }
        let (read_end, write_end) = nix::unistd::pipe().unwrap();
        // A high descriptor number (below any soft limit) keeps tmux from reusing
        // it for its own pipes.
        let write_descriptor = nix::fcntl::fcntl(
            std::os::fd::AsRawFd::as_raw_fd(&write_end),
            nix::fcntl::FcntlArg::F_DUPFD(100),
        )
        .unwrap();
        let flags = nix::fcntl::fcntl(write_descriptor, nix::fcntl::FcntlArg::F_GETFD).unwrap();
        assert_eq!(flags & nix::libc::FD_CLOEXEC, 0);

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let runtime = TmuxRuntime::from_config(&RustCoreConfig {
            tmux_socket_name: Some(format!("sm-inherit-{}-{unique}", std::process::id())),
            ..RustCoreConfig::default()
        });
        struct ServerGuard(TmuxRuntime);
        impl Drop for ServerGuard {
            fn drop(&mut self) {
                let _ = self.0.run_tmux(["kill-server"]);
            }
        }
        let _server_guard = ServerGuard(runtime.clone());
        runtime.ensure_server_anchor().unwrap();
        let server_pid = runtime
            .tmux_command([
                "display-message",
                "-p",
                "-t",
                "=__sm_server_anchor",
                "#{pid}",
            ])
            .unwrap()
            .output()
            .unwrap();
        let server_pid = String::from_utf8(server_pid.stdout)
            .unwrap()
            .trim()
            .to_owned();
        assert!(!server_pid.is_empty());

        let held = Command::new("lsof")
            .args(["-a", "-p", &server_pid, "-d", &write_descriptor.to_string()])
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&held.stdout).trim().is_empty(),
            "tmux server {server_pid} inherited descriptor {write_descriptor}:\n{}",
            String::from_utf8_lossy(&held.stdout)
        );
        let _ = nix::unistd::close(write_descriptor);
        drop((read_end, write_end));
    }

    #[cfg(unix)]
    #[test]
    fn real_tmux_configured_socket_has_one_neutral_anchor_before_agents() {
        if !Command::new("tmux")
            .arg("-V")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            return;
        }

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let socket_name = format!("sm-anchor-{}-{unique}", std::process::id());
        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig {
            tmux_socket_name: Some(socket_name),
            tmux_native_scrollback: Some(false),
            tmux_history_limit: None,
            ..RustCoreConfig::default()
        });
        runtime.claude_command = "/bin/sleep".to_owned();
        runtime.claude_args = vec!["30".to_owned()];

        let barrier = Arc::new(std::sync::Barrier::new(8));
        let creators = (0..8)
            .map(|_| {
                let runtime = runtime.clone();
                let barrier = barrier.clone();
                thread::spawn(move || {
                    barrier.wait();
                    runtime.ensure_server_anchor()
                })
            })
            .collect::<Vec<_>>();
        for creator in creators {
            creator.join().unwrap().unwrap();
        }

        struct ServerGuard(TmuxRuntime);
        impl Drop for ServerGuard {
            fn drop(&mut self) {
                let _ = self.0.run_tmux(["kill-server"]);
            }
        }
        let _server_guard = ServerGuard(runtime.clone());
        let temp_dir = tempfile_path("anchor-real");
        fs::create_dir_all(&temp_dir).unwrap();
        let agent_name = format!("sm-anchor-agent-{}", std::process::id());
        let spec = TmuxSessionSpec {
            session_id: "anchor01".to_owned(),
            session_credential: None,
            tmux_session: agent_name.clone(),
            working_dir: temp_dir.display().to_string(),
            log_file: temp_dir.join("agent.log"),
            provider: "claude".to_owned(),
            initial_message: None,
            force_initial_prompt_stdin: false,
            claude_session_id: None,
            model: None,
            reasoning_effort: None,
        };
        runtime.create_session(&spec).unwrap();

        let exact_anchor = format!("={SERVER_ANCHOR_SESSION}");
        assert!(runtime
            .tmux_command(["has-session", "-t", exact_anchor.as_str()])
            .unwrap()
            .status()
            .unwrap()
            .success());
        let anchor_count = runtime
            .tmux_command(["list-sessions", "-F", "#{session_name}"])
            .unwrap()
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8(anchor_count.stdout)
                .unwrap()
                .lines()
                .filter(|name| *name == SERVER_ANCHOR_SESSION)
                .count(),
            1
        );
        let server_pid = runtime
            .tmux_command([
                "display-message",
                "-p",
                "-t",
                exact_anchor.as_str(),
                "#{pid}",
            ])
            .unwrap()
            .output()
            .unwrap();
        let server_pid = String::from_utf8(server_pid.stdout)
            .unwrap()
            .trim()
            .to_owned();
        let process = Command::new("ps")
            .args(["-p", server_pid.as_str(), "-o", "command="])
            .output()
            .unwrap();
        let process = String::from_utf8_lossy(&process.stdout);
        assert!(
            process.contains(SERVER_ANCHOR_SESSION),
            "server process was not neutral: {process}"
        );
        assert!(!process.contains(&agent_name));

        assert!(runtime.kill_session(&agent_name).unwrap());
        assert!(runtime
            .tmux_command(["has-session", "-t", exact_anchor.as_str()])
            .unwrap()
            .status()
            .unwrap()
            .success());
        assert!(Command::new("kill")
            .args(["-0", server_pid.as_str()])
            .status()
            .unwrap()
            .success());
        let _ = fs::remove_dir_all(temp_dir);
    }

    #[test]
    fn restore_claude_session_preserves_configured_args_before_resume() {
        let (tmux_binary, log_path, temp_dir) = fake_tmux_binary_with_has_session(false);
        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
        runtime.tmux_binary = tmux_binary.display().to_string();
        runtime.claude_command = "claude".to_owned();
        runtime.claude_args = vec![
            "--dangerously-skip-permissions".to_owned(),
            "--some flag".to_owned(),
        ];
        let working_dir = temp_dir.join("repo");
        fs::create_dir_all(&working_dir).unwrap();
        let spec = TmuxSessionSpec {
            session_id: "abc12345".to_owned(),
            session_credential: None,
            tmux_session: "sm-test".to_owned(),
            working_dir: working_dir.display().to_string(),
            log_file: temp_dir.join("session.log"),
            provider: "claude".to_owned(),
            initial_message: None,
            force_initial_prompt_stdin: false,
            claude_session_id: None,
            model: None,
            reasoning_effort: Some("high".to_owned()),
        };

        runtime
            .restore_session(&spec, "claude", Some("resume'id"))
            .unwrap();

        let log = fs::read_to_string(log_path).unwrap();
        let command_line = log
            .lines()
            .find(|line| line.contains("claude") && line.contains("SESSION_MANAGER_ID"))
            .unwrap_or_else(|| panic!("missing claude restore launch in log: {log}"));
        let dangerous = command_line
            .find("'--dangerously-skip-permissions'")
            .expect(command_line);
        let custom_arg = command_line.find("'--some flag'").expect(command_line);
        let effort_flag = command_line.find("--effort 'high'").expect(command_line);
        let resume_flag = command_line.find("'--resume'").expect(command_line);
        let resume_id = command_line.find("'resume'\\''id'").expect(command_line);

        assert!(dangerous < custom_arg);
        assert!(custom_arg < resume_flag);
        assert!(resume_flag < resume_id);
        assert!(resume_id < effort_flag);
    }

    #[test]
    fn clear_session_interrupts_waits_and_prompts_before_success() {
        let (tmux_binary, log_path, _temp_dir) = fake_tmux_binary();
        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig {
            send_keys_settle_ms: Some(0.0),
            send_keys_settle_max_ms: Some(0.0),
            ..RustCoreConfig::default()
        });
        runtime.tmux_binary = tmux_binary.display().to_string();

        assert!(runtime
            .clear_session("sm-test", "/clear", Some("fresh task"), true)
            .unwrap());

        let log = fs::read_to_string(log_path).unwrap();
        let lines = log.lines().collect::<Vec<_>>();
        let wake_enter = position_after(&lines, "send-keys -t sm-test Enter", 0);
        let escape = position_after(&lines, "send-keys -t sm-test Escape", wake_enter + 1);
        let clear_text = position_after(&lines, "send-keys -t sm-test -l -- /clear", escape + 1);
        let clear_enter = position_after(&lines, "send-keys -t sm-test Enter", clear_text + 1);
        let post_clear_wait = position_after(&lines, "capture-pane -p -t sm-test", clear_enter + 1);
        let prompt_text = position_after(
            &lines,
            "send-keys -t sm-test -l -- fresh task",
            post_clear_wait + 1,
        );
        let prompt_enter = position_after(&lines, "send-keys -t sm-test Enter", prompt_text + 1);

        assert!(wake_enter < escape);
        assert!(escape < clear_text);
        assert!(clear_text < clear_enter);
        assert!(clear_enter < post_clear_wait);
        assert!(post_clear_wait < prompt_text);
        assert!(prompt_text < prompt_enter);
    }

    #[test]
    fn codex_composer_readiness_requires_the_cursor_row() {
        let pane = "› stale transcript prompt\nWorking\n\n› live composer\n\nmodel status\n";

        assert!(!codex_composer_after_reset(pane, 1, None));
        assert!(codex_composer_after_reset(pane, 3, None));
        assert!(!codex_composer_after_reset(pane, 5, None));
        assert!(!codex_composer_after_reset(pane, 3, Some(pane)));
    }

    #[test]
    fn codex_prompt_confirmation_requires_exact_user_turn_after_offset() {
        let (_tmux_binary, _log_path, temp_dir) = fake_tmux_binary();
        let events = temp_dir.join("events.jsonl");
        let old = r#"{"event_type":"op_submitted","payload":{"UserTurn":{"items":[{"type":"text","text":"handoff prompt"}]}}}"#;
        fs::write(&events, format!("{old}\n")).unwrap();
        let offset = fs::metadata(&events).unwrap().len();
        fs::write(
            &events,
            format!(
                "{old}\n{}\n{}\n",
                r#"{"event_type":"op_submitted","payload":{"ListSkills":{}}}"#,
                r#"{"event_type":"op_submitted","payload":{"UserTurn":{"items":[{"type":"text","text":"handoff prompt"}]}}}"#
            ),
        )
        .unwrap();

        assert!(codex_event_stream_has_user_turn(
            &events,
            offset,
            "handoff prompt"
        ));
        assert!(!codex_event_stream_has_user_turn(
            &events,
            offset,
            "different prompt"
        ));
        assert!(codex_event_stream_has_user_turn(
            &events,
            offset - 3,
            "handoff prompt"
        ));
    }

    #[test]
    fn codex_prompt_confirmation_allows_only_one_terminal_newline_omission() {
        assert!(codex_brief_text_matches(
            "handoff prompt",
            "handoff prompt\n"
        ));
        assert!(!codex_brief_text_matches(
            "handoff prompt",
            "handoff prompt\n\n"
        ));
        assert!(!codex_brief_text_matches(
            "handoff prompt",
            "handoff prompt \n"
        ));
        let fragmented_legacy_turn = serde_json::json!({
            "items": [
                {"type": "text", "text": "handoff prompt"},
                {"type": "text", "text": " unexpected suffix"}
            ]
        });
        assert!(!codex_user_turn_text(&fragmented_legacy_turn)
            .is_some_and(|text| codex_brief_text_matches(&text, "handoff prompt\n")));

        let (_tmux_binary, _log_path, temp_dir) = fake_tmux_binary();
        let legacy_events = temp_dir.join("legacy-events.jsonl");
        let legacy_prefix = r#"{"event_type":"op_submitted","payload":{"ListSkills":{}}}"#;
        let legacy_acknowledgement = serde_json::json!({
            "event_type": "op_submitted",
            "payload": {"UserTurn": {"items": [{"type": "text", "text": "handoff prompt"}]}}
        });
        fs::write(
            &legacy_events,
            format!(
                "{legacy_prefix}\n{}\n",
                serde_json::to_string(&legacy_acknowledgement).unwrap()
            ),
        )
        .unwrap();
        assert!(codex_event_stream_has_user_turn(
            &legacy_events,
            legacy_prefix.len() as u64 + 1,
            "handoff prompt\n"
        ));

        let schema_v2_events = temp_dir.join("schema-v2-events.jsonl");
        let schema_v2_prefix = r#"{"schema_version":2,"event_type":"thread/started","payload":{}}"#;
        let schema_v2_acknowledgement = serde_json::json!({
            "schema_version": 2,
            "event_type": "item/started",
            "payload": {"item": {"type": "userMessage", "content": [{"type": "text", "text": "handoff prompt"}]}}
        });
        fs::write(
            &schema_v2_events,
            format!(
                "{schema_v2_prefix}\n{}\n",
                serde_json::to_string(&schema_v2_acknowledgement).unwrap()
            ),
        )
        .unwrap();
        assert!(codex_event_stream_has_user_turn(
            &schema_v2_events,
            schema_v2_prefix.len() as u64 + 1,
            "handoff prompt\n"
        ));
    }

    #[test]
    fn codex_prompt_confirmation_accepts_exact_schema_v2_large_user_message_after_offset() {
        let (_tmux_binary, _log_path, temp_dir) = fake_tmux_binary();
        let events = temp_dir.join("events.jsonl");
        let prompt = format!(
            "# Large immutable brief\n\n{}\n\nfinal acceptance sentinel\n",
            "multiline evidence paragraph\n".repeat(512)
        );
        let pre_offset = serde_json::json!({
            "event_type": "item/started",
            "payload": {"item": {"type": "userMessage", "content": [{"type": "text", "text": prompt}]}}
        });
        let pre_offset_line = serde_json::to_string(&pre_offset).unwrap();
        fs::write(&events, format!("{pre_offset_line}\n")).unwrap();
        let offset = fs::metadata(&events).unwrap().len();

        let agent_echo = serde_json::json!({
            "event_type": "item/started",
            "payload": {"item": {"type": "agentMessage", "content": [{"type": "text", "text": prompt}]}}
        });
        let partial_user_message = serde_json::json!({
            "event_type": "item/started",
            "payload": {"item": {"type": "userMessage", "content": [{"type": "text", "text": &prompt[..32]}]}}
        });
        let unversioned_full_user_message = serde_json::json!({
            "event_type": "item/started",
            "payload": {"item": {"type": "userMessage", "content": [{"type": "text", "text": prompt.strip_suffix('\n').unwrap()}]}}
        });
        let agent_echo_line = serde_json::to_string(&agent_echo).unwrap();
        let partial_user_message_line = serde_json::to_string(&partial_user_message).unwrap();
        let unversioned_full_user_message_line =
            serde_json::to_string(&unversioned_full_user_message).unwrap();
        fs::write(
            &events,
            format!(
                "{pre_offset_line}\n{agent_echo_line}\n{partial_user_message_line}\n{unversioned_full_user_message_line}\n",
            ),
        )
        .unwrap();
        assert!(!codex_event_stream_has_user_turn(&events, offset, &prompt));

        let exact_user_message = serde_json::json!({
            "schema_version": 2,
            "event_type": "item/started",
            "payload": {"item": {"type": "userMessage", "content": [{"type": "text", "text": prompt.strip_suffix('\n').unwrap()}]}}
        });
        let exact_user_message_line = serde_json::to_string(&exact_user_message).unwrap();
        fs::write(
            &events,
            format!(
                "{pre_offset_line}\n{agent_echo_line}\n{partial_user_message_line}\n{unversioned_full_user_message_line}\n{exact_user_message_line}\n"
            ),
        )
        .unwrap();

        assert!(codex_event_stream_has_user_turn(&events, offset, &prompt));
    }

    #[test]
    fn urgent_input_backgrounds_interrupts_and_sends_payload() {
        let (tmux_binary, log_path, _temp_dir) = fake_tmux_binary();
        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig {
            send_keys_settle_ms: Some(0.0),
            send_keys_settle_max_ms: Some(0.0),
            ..RustCoreConfig::default()
        });
        runtime.tmux_binary = tmux_binary.display().to_string();

        assert!(runtime
            .send_urgent_input("sm-test", "urgent task", true)
            .unwrap());

        let log = fs::read_to_string(log_path).unwrap();
        let lines = log.lines().collect::<Vec<_>>();
        let background = position_after(&lines, "send-keys -t sm-test C-b", 0);
        let background_wait = position_after(&lines, "capture-pane -p -t sm-test", background + 1);
        let escape = position_after(&lines, "send-keys -t sm-test Escape", background_wait + 1);
        let interrupt_wait = position_after(&lines, "capture-pane -p -t sm-test", escape + 1);
        let payload = position_after(
            &lines,
            "send-keys -t sm-test -l -- urgent task",
            interrupt_wait + 1,
        );
        let enter = position_after(&lines, "send-keys -t sm-test Enter", payload + 1);

        assert!(background < background_wait);
        assert!(background_wait < escape);
        assert!(escape < interrupt_wait);
        assert!(interrupt_wait < payload);
        assert!(payload < enter);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn opencode_host_windows_keep_server_and_view_logs_separate() {
        let (binary, log, directory) = fake_tmux_binary_with_has_session(false);
        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig {
            tmux_socket_name: Some("opencode-fixture".into()),
            ..RustCoreConfig::default()
        });
        runtime.tmux_binary = binary.display().to_string();
        let spec = TmuxSessionSpec {
            session_id: "fixture".into(),
            session_credential: None,
            tmux_session: "sm-opencode-test".into(),
            working_dir: directory.display().to_string(),
            log_file: directory.join("view.log"),
            provider: "opencode".into(),
            initial_message: None,
            force_initial_prompt_stdin: false,
            claude_session_id: None,
            model: None,
            reasoning_effort: None,
        };
        let serve = directory.join("launch-serve.sh");
        let attach = directory.join("launch-attach.sh");
        runtime
            .create_opencode_serve_window(&spec, &serve, &directory.join("serve.log"))
            .unwrap();
        runtime
            .create_opencode_attach_window(&spec, &attach)
            .unwrap();
        let commands = fs::read_to_string(&log).unwrap();
        assert!(commands.contains("rename-window -t sm-opencode-test:main serve"));
        assert!(commands.contains("pipe-pane -t sm-opencode-test:serve cat >>"));
        assert!(commands.contains("new-window -d -t sm-opencode-test -n agent"));
        assert!(commands.contains("pipe-pane -t sm-opencode-test:agent cat >>"));
        assert!(commands.contains("select-window -t sm-opencode-test:agent"));
        assert!(!commands.contains("SM_SESSION_CREDENTIAL="));
        assert!(!commands.contains("opencode serve"));
        let _ = fs::remove_dir_all(directory);
    }

    fn fake_tmux_binary() -> (PathBuf, PathBuf, PathBuf) {
        fake_tmux_binary_with_has_session(true)
    }

    fn fake_codex_model_command(script_body: &str) -> (PathBuf, PathBuf) {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!(
            "sm-runtime-fake-codex-models-{}-{:?}-{unique}",
            std::process::id(),
            std::thread::current().id(),
        ));
        fs::create_dir_all(&temp_dir).unwrap();
        let command = temp_dir.join("codex");
        fs::write(&command, format!("#!/bin/sh\n{script_body}\n")).unwrap();
        let mut permissions = fs::metadata(&command).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&command, permissions).unwrap();
        (command, temp_dir)
    }

    fn fake_tmux_binary_with_has_session(has_session: bool) -> (PathBuf, PathBuf, PathBuf) {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!(
            "sm-runtime-fake-tmux-{}-{:?}-{unique}",
            std::process::id(),
            std::thread::current().id(),
        ));
        fs::create_dir_all(&temp_dir).unwrap();
        let tmux_binary = temp_dir.join("tmux");
        let log_path = temp_dir.join("tmux.log");
        fs::write(
            &tmux_binary,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> "{}"
if [ "$1" = "-L" ]; then
  shift 2
fi
case "$1" in
  has-session) exit {} ;;
  display-message) echo 0; exit 0 ;;
  capture-pane) printf 'ready\n>\n'; exit 0 ;;
  show-options) exit 0 ;;
  *) exit 0 ;;
esac
"#,
                log_path.display(),
                if has_session { 0 } else { 1 }
            ),
        )
        .unwrap();
        let mut permissions = fs::metadata(&tmux_binary).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&tmux_binary, permissions).unwrap();
        (tmux_binary, log_path, temp_dir)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn opencode_attach_reuses_live_view_respawns_dead_view_and_preserves_probe_errors() {
        let (binary, log, directory) = fake_tmux_binary_with_has_session(true);
        let windows = directory.join("windows");
        fs::write(
            &binary,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> '{}'
if [ "$1" = '-L' ]; then shift 2; fi
if [ "$1" = 'list-panes' ]; then cat '{}'; else exit 0; fi
"#,
                log.display(),
                windows.display()
            ),
        )
        .unwrap();
        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig {
            tmux_socket_name: Some("opencode-view-test".into()),
            ..RustCoreConfig::default()
        });
        runtime.tmux_binary = binary.display().to_string();
        let spec = TmuxSessionSpec {
            session_id: "view".into(),
            session_credential: None,
            tmux_session: "sm-view".into(),
            working_dir: directory.display().to_string(),
            log_file: directory.join("view.log"),
            provider: "opencode".into(),
            initial_message: None,
            force_initial_prompt_stdin: false,
            claude_session_id: None,
            model: None,
            reasoning_effort: None,
        };
        fs::write(&windows, "serve:0\nagent:0\n").unwrap();
        assert!(runtime.opencode_serve_alive(&spec.tmux_session).unwrap());
        runtime
            .create_opencode_attach_window(&spec, &directory.join("attach.sh"))
            .unwrap();
        assert!(!fs::read_to_string(&log).unwrap().contains("new-window"));
        runtime.pause_opencode_attach_window(&spec).unwrap();
        assert!(fs::read_to_string(&log)
            .unwrap()
            .contains("respawn-window -k -t sm-view:agent -c"));
        assert!(fs::read_to_string(&log)
            .unwrap()
            .contains("exec /bin/sleep 86400"));
        runtime
            .replace_opencode_attach_window(&spec, &directory.join("attach.sh"))
            .unwrap();
        assert!(fs::read_to_string(&log)
            .unwrap()
            .contains("respawn-window -k -t sm-view:agent"));
        fs::write(&windows, "serve:0\nagent:1\n").unwrap();
        runtime
            .create_opencode_attach_window(&spec, &directory.join("attach.sh"))
            .unwrap();
        assert!(fs::read_to_string(&log)
            .unwrap()
            .contains("respawn-window -k -t sm-view:agent"));
        fs::write(&windows, "serve:1\nagent:0\n").unwrap();
        assert!(!runtime.opencode_serve_alive(&spec.tmux_session).unwrap());
        fs::remove_file(&windows).unwrap();
        assert!(runtime.opencode_serve_alive(&spec.tmux_session).is_err());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn parse_agy_models_strips_spinner_and_keeps_slugs() {
        let raw = "\r⠋ Fetching available models...\r⠙ Fetching available models...\rgemini-4-neon-high             Gemini 4 Neon (High)\ngemini-4-neon-xhigh            Gemini 4 Neon (XHigh)\nclaude-sonnet-5-5-high         Claude Sonnet 5.5 (High)\ngemini-4-neon-high             Duplicate\n";
        assert_eq!(
            parse_agy_models_output(raw),
            vec![
                "gemini-4-neon-high".to_owned(),
                "gemini-4-neon-xhigh".to_owned(),
                "claude-sonnet-5-5-high".to_owned(),
            ]
        );
    }

    #[test]
    fn agy_launch_command_uses_prompt_interactive_and_effort() {
        let dir = tempfile_path("agy-launch");
        fs::create_dir_all(&dir).unwrap();
        let fake_agy = dir.join("agy");
        fs::write(&fake_agy, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&fake_agy, fs::Permissions::from_mode(0o755)).unwrap();

        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
        runtime.agy_command = fake_agy.to_string_lossy().into_owned();
        runtime.agy_args = vec!["--dangerously-skip-permissions".to_owned()];

        let spec = TmuxSessionSpec {
            session_id: "agy00001".to_owned(),
            session_credential: None,
            tmux_session: "sm-rust-agy-agy00001".to_owned(),
            working_dir: dir.to_string_lossy().into_owned(),
            log_file: dir.join("agy.log"),
            provider: "agy".to_owned(),
            initial_message: Some("Publish the doc".to_owned()),
            force_initial_prompt_stdin: false,
            claude_session_id: None,
            model: Some("gemini-4-neon-high".to_owned()),
            reasoning_effort: Some("high".to_owned()),
        };
        let cmd = runtime.launch_command(&spec, "argv").unwrap();
        assert!(cmd.contains("--dangerously-skip-permissions"));
        assert!(cmd.contains("--model 'gemini-4-neon-high'"));
        assert!(cmd.contains("--effort 'high'"));
        assert!(cmd.contains("--prompt-interactive 'Publish the doc'"));
        let expected_cli_log = agy_cli_log_path(&spec.log_file, &spec.session_id).unwrap();
        assert!(cmd.contains("--log-file"));
        assert!(cmd.contains(expected_cli_log.to_string_lossy().as_ref()));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn agy_input_waits_for_the_startup_conversation_to_open() {
        let (tmux_binary, log_path, temp_dir) = fake_tmux_binary();
        fs::write(
            &tmux_binary,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> "{log}"
case "$1" in
  display-message) echo 0 ;;
  capture-pane) printf '────────────────────\n>\n────────────────────\n? for shortcuts\n' ;;
  load-buffer) cat > /dev/null ;;
esac
exit 0
"#,
                log = log_path.display(),
            ),
        )
        .unwrap();
        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
        runtime.tmux_binary = tmux_binary.display().to_string();
        runtime.agy_args = vec!["--remote-control".to_owned()];
        runtime.initial_brief_ready_timeout = Duration::from_secs(20);
        let spec = |id: &str| TmuxSessionSpec {
            session_id: id.to_owned(),
            session_credential: None,
            tmux_session: format!("sm-{id}"),
            working_dir: temp_dir.to_string_lossy().into_owned(),
            log_file: temp_dir.join(format!("{id}.log")),
            provider: "agy".to_owned(),
            initial_message: None,
            force_initial_prompt_stdin: false,
            claude_session_id: None,
            model: None,
            reasoning_effort: None,
        };

        // The composer is on screen, but agy has not opened its conversation.
        let gated = spec("agygate1");
        let cli_log = agy_cli_log_path(&gated.log_file, "agygate1").unwrap();
        fs::write(&cli_log, "CLI ready for user input\n").unwrap();
        runtime.register_agy_startup_gate(&gated);
        assert!(!runtime.session_input_ready("sm-agygate1", "agy"));

        let sender = {
            let runtime = runtime.clone();
            thread::spawn(move || runtime.send_input_for_provider("sm-agygate1", "agy", "Begin"))
        };
        thread::sleep(Duration::from_millis(300));
        assert!(!fs::read_to_string(&log_path)
            .unwrap()
            .contains("paste-buffer"));
        fs::write(&cli_log, "] Streaming conversation cefdd691\n").unwrap();
        assert!(sender.join().unwrap().unwrap());
        assert!(fs::read_to_string(&log_path)
            .unwrap()
            .contains("paste-buffer"));
        assert!(runtime.session_input_ready("sm-agygate1", "agy"));

        // Without the log line the gate opens before readiness times out.
        runtime.initial_brief_ready_timeout = Duration::from_secs(2);
        runtime.register_agy_startup_gate(&spec("agygate2"));
        assert!(!runtime.session_input_ready("sm-agygate2", "agy"));
        runtime
            .wait_for_initial_brief_readiness("sm-agygate2", "agy")
            .unwrap();

        // Without remote control agy keeps early input, so nothing waits.
        runtime.agy_args.clear();
        runtime.register_agy_startup_gate(&spec("agygate3"));
        assert!(runtime.session_input_ready("sm-agygate3", "agy"));
        fs::remove_dir_all(&temp_dir).unwrap();
    }

    #[test]
    fn agy_default_launch_enables_remote_control_and_prepares_cli_log() {
        let dir = tempfile_path("agy-rc-default");
        fs::create_dir_all(&dir).unwrap();
        let fake_agy = dir.join("agy");
        fs::write(&fake_agy, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&fake_agy, fs::Permissions::from_mode(0o755)).unwrap();

        let log_file = dir.join("agy00002.log");
        let stale_cli_log = agy_cli_log_path(&log_file, "agy00002").unwrap();
        fs::write(&stale_cli_log, "stale connection line\n").unwrap();

        let mut runtime = TmuxRuntime::from_app_config(&crate::config::AppConfig::default());
        runtime.agy_command = fake_agy.to_string_lossy().into_owned();

        let spec = TmuxSessionSpec {
            session_id: "agy00002".to_owned(),
            session_credential: None,
            tmux_session: "sm-rust-agy-agy00002".to_owned(),
            working_dir: dir.to_string_lossy().into_owned(),
            log_file,
            provider: "agy".to_owned(),
            initial_message: Some("Deliver via stdin".to_owned()),
            force_initial_prompt_stdin: false,
            claude_session_id: None,
            model: None,
            reasoning_effort: None,
        };
        let cmd = runtime.launch_command(&spec, "argv").unwrap();
        assert!(cmd.contains("--dangerously-skip-permissions"));
        assert!(cmd.contains("--remote-control"));
        assert!(cmd.contains("--log-file"));
        assert!(cmd.contains(stale_cli_log.to_string_lossy().as_ref()));
        assert!(
            !cmd.contains("--prompt-interactive"),
            "agy --remote-control drops --prompt-interactive; initial prompt must use stdin: {cmd}"
        );
        assert!(
            !stale_cli_log.exists(),
            "stale cli log must be removed before launch/restore"
        );

        // Explicit --log-file in agy_args is preserved without duplicating the flag.
        runtime.agy_args.push("--log-file".to_owned());
        runtime
            .agy_args
            .push(dir.join("custom.log").to_string_lossy().into_owned());
        let custom_cmd = runtime.launch_command(&spec, "argv").unwrap();
        assert_eq!(custom_cmd.matches("--log-file").count(), 1);
        assert!(custom_cmd.contains("custom.log"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn agy_pane_composer_readiness_matches_real_frames() {
        let idle_frame = "\
▄▀▀▄ Antigravity CLI 1.5.25
▀▀▀▀▀▀ rajeshgoli@gmail.com
▀▀▀▀▀▀▀▀ ~/projects/session-manager
────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────
Gemini 4 Neon (High) · 0% ctx
";
        assert!(agy_pane_looks_idle_at_composer(idle_frame));

        let signing_in_frame = "\
 Welcome to the Antigravity CLI. You are currently not signed in.
 ⣷  Signing in...
0% ctx
";
        assert!(!agy_pane_looks_idle_at_composer(signing_in_frame));

        let busy_frame = "\
○ Running (curl -s localhost:8420/health) (ctrl+o to expand)
⢿  0/5 steps · Running command...
  ⎿  ● Claim PR and orient in worktree
────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────
Gemini 4 Neon (High) · 2.2% ctx
";
        assert!(!agy_pane_looks_idle_at_composer(busy_frame));

        let blockquote_without_composer = "\
> quoted text from markdown output
still loading...
";
        assert!(!agy_pane_looks_idle_at_composer(
            blockquote_without_composer
        ));

        // Real agy 1.5.25 tool approval modal captured without --dangerously-skip-permissions.
        let tool_approval_frame = "\
Command
────────────────────────────────────────────────────────────────────────────────────────────────────

Requesting permission for:
   ls /tmp

Run this command?
> 1. Yes, run command
  2. Yes, and always allow in this conversation for commands that start with 'ls'
  3. Yes, and always allow for commands that start with 'ls' (Persist to settings.json)
  4. No, cancel

  ↑/↓ Navigate · tab Amend · ctrl+g edit/expand command
esc to cancel                                                 accept-edits · Gemini 4 Hydrogen · low
";
        assert!(agy_pane_awaits_approval(tool_approval_frame));
        assert!(!agy_pane_looks_idle_at_composer(tool_approval_frame));
        assert!(!agy_pane_composer_is_ready(tool_approval_frame, None));

        // Real agy 1.5.25 workspace trust prompt frame.
        let trust_prompt_frame = "\
Accessing workspace:

/tmp/agy-perm-probe-2745

Do you trust the contents of this project?

Antigravity CLI requires permission to read, edit, and execute files here.

> Yes, I trust this folder
  No, exit

  ↑/↓ Navigate · enter Confirm
";
        assert!(agy_pane_awaits_approval(trust_prompt_frame));
        assert!(!agy_pane_composer_is_ready(trust_prompt_frame, None));

        // Quoted approval text above an idle composer must not false-positive.
        let quoted_approval_frame = "\
> 1. Yes, run command
  2. No, cancel
────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────
Gemini 4 Neon (High) · 3.1% ctx
";
        assert!(!agy_pane_awaits_approval(quoted_approval_frame));
        assert!(agy_pane_composer_is_ready(quoted_approval_frame, None));

        // Idle composer with SGR 90 placeholder text is ready when styled capture proves it is dim.
        let placeholder_plain = "\
────────────────────────────────────────────────────────────────────────────────
> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)
────────────────────────────────────────────────────────────────────────────────
Gemini 4 Neon (High) · 4.0% ctx
";
        let placeholder_styled = "\
\x1b[90m────────────────────────────────────────────────────────────────────────────────\x1b[39m
\x1b[94m>\x1b[39m \x1b[90mAuto mode: edits & safe commands auto-approved (shift+tab to cycle)\x1b[39m
\x1b[90m────────────────────────────────────────────────────────────────────────────────\x1b[39m
Gemini 4 Neon (High) · 4.0% ctx
";
        assert!(!agy_pane_composer_is_ready(placeholder_plain, None));
        assert!(agy_pane_composer_is_ready(
            placeholder_plain,
            Some(placeholder_styled)
        ));

        // User-typed draft text between composer rules must be rejected.
        let draft_plain = "\
────────────────────────────────────────────────────────────────────────────────
> check the failed test
────────────────────────────────────────────────────────────────────────────────
Gemini 4 Neon (High) · 4.0% ctx
";
        let draft_styled = "\
\x1b[90m────────────────────────────────────────────────────────────────────────────────\x1b[39m
\x1b[94m>\x1b[39m check the failed test
\x1b[90m────────────────────────────────────────────────────────────────────────────────\x1b[39m
Gemini 4 Neon (High) · 4.0% ctx
";
        assert!(!agy_pane_composer_is_ready(draft_plain, None));
        assert!(!agy_pane_composer_is_ready(draft_plain, Some(draft_styled)));

        // Multi-line user draft inside composer rules must be rejected.
        let multiline_draft = "\
────────────────────────────────────────────────────────────────────────────────
> line one
  line two
────────────────────────────────────────────────────────────────────────────────
Gemini 4 Neon (High) · 4.0% ctx
";
        assert!(!agy_pane_composer_is_ready(multiline_draft, None));

        // Tall viewport (e.g. 43–48 rows with 28+ trailing blank lines after
        // startup) must still find the composer box and match styled line_idx (#2761).
        let trailing_blanks = "\n".repeat(30);
        let tall_plain = format!(
            "\n\
      ▄▀▀▄        Antigravity CLI 1.5.25\n\
     ▀▀▀▀▀▀       rajeshgoli@gmail.com (Google AI Ultra)\n\
    ▀▀▀▀▀▀▀▀      Gemini 4 Carbon (High)\n\
   ▄▀▀    ▀▀▄     ~/projects/fractal-algo-rust\n\
  ▄▀▀      ▀▀▄\n\
\n\
\n\
 ┃ Auto is now the default agent mode\n\
 ┃ Press Shift+Tab to switch agent modes, or change Agent Mode in /config.\n\
 ┃ esc to dismiss\n\
────────────────────────────────────────────────────────────────────────────────\n\
> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)\n\
────────────────────────────────────────────────────────────────────────────────\n\
Gemini 4 Carbon (High) · 0% ctx\n\
{trailing_blanks}"
        );
        let tall_styled = format!(
            "\n\
      ▄▀▀▄        Antigravity CLI 1.5.25\n\
     ▀▀▀▀▀▀       rajeshgoli@gmail.com (Google AI Ultra)\n\
    ▀▀▀▀▀▀▀▀      Gemini 4 Carbon (High)\n\
   ▄▀▀    ▀▀▄     ~/projects/fractal-algo-rust\n\
  ▄▀▀      ▀▀▄\n\
\n\
\n\
 \x1b[33m┃\x1b[m \x1b[1mAuto is now the default agent mode\x1b[m\n\
 \x1b[33m┃\x1b[m Press Shift+Tab to switch agent modes, or change Agent Mode in /config.\n\
 \x1b[33m┃\x1b[m \x1b[90mesc to dismiss\x1b[m\n\
\x1b[90m────────────────────────────────────────────────────────────────────────────────\x1b[m\n\
\x1b[94m>\x1b[m \x1b[90mAuto mode: edits & safe commands auto-approved (shift+tab to cycle)\x1b[m\n\
\x1b[90m────────────────────────────────────────────────────────────────────────────────\x1b[m\n\
Gemini 4 Carbon (High) · 0% ctx\n\
{trailing_blanks}"
        );
        assert!(agy_pane_composer_needs_styled_check(&tall_plain));
        assert!(!agy_pane_composer_is_ready(&tall_plain, None));
        assert!(agy_pane_composer_is_ready(&tall_plain, Some(&tall_styled)));
    }

    #[test]
    fn agy_composer_above_background_task_tray_is_ready() {
        // Real agy frames from seats whose queue completions stalled while a
        // timer or cron was armed: the task tray box sits under the composer
        // and shares its bottom rule (#2855).
        let rule = "─".repeat(146);
        let timer_frame = format!(
            "  Rental confirmed. Armed a 12-minute watchdog timer and standing by.\n\
\n\
{rule}\n\
>\n\
{rule}\n\
  ● [22:43:57] 12m timer running\n\
{rule}\n\
Gemini Neon (High) · 36% ctx\n"
        );
        assert!(agy_pane_composer_is_ready(&timer_frame, None));
        assert!(!agy_pane_composer_needs_styled_check(&timer_frame));

        let two_task_frame = format!(
            "  Next check in 30 minutes.\n\
{rule}\n\
>\n\
{rule}\n\
  ● [21:27:03] cron (every 30 minutes) running\n\
  ● [22:43:57] 12m timer running\n\
{rule}\n\
Gemini Neon (High) · 36.1% ctx\n"
        );
        assert!(agy_pane_composer_is_ready(&two_task_frame, None));

        // A draft in the composer still blocks delivery with a tray below it.
        let draft_frame = format!(
            "{rule}\n\
> check the failed test\n\
{rule}\n\
  ● [22:43:57] 12m timer running\n\
{rule}\n\
Gemini Neon (High) · 36% ctx\n"
        );
        assert!(agy_pane_composer_needs_styled_check(&draft_frame));
        assert!(!agy_pane_composer_is_ready(&draft_frame, None));

        // Active work above the composer still blocks delivery.
        let working_frame = format!(
            "⣽  Running command... 9s\n\
{rule}\n\
>\n\
{rule}\n\
  ● [22:43:57] 12m timer running\n\
{rule}\n\
Gemini Neon (High) · 36% ctx\n"
        );
        assert!(!agy_pane_composer_is_ready(&working_frame, None));

        // A lone box with no prompt line is not a composer.
        let tray_only = format!(
            "{rule}\n\
  ● [22:43:57] 12m timer running\n\
{rule}\n\
Gemini Neon (High) · 36% ctx\n"
        );
        assert!(!agy_pane_composer_is_ready(&tray_only, None));
    }

    #[test]
    fn pre_submission_launch_requires_authoritative_absence_for_teardown_confirmed() {
        let root = tempfile_path("pre-submission-absence");
        fs::create_dir_all(&root).unwrap();
        let make_stub = |name: &str, body: &str| {
            let path = root.join(name);
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            TmuxRuntime::from_config(&crate::config::RustCoreConfig::default())
                .with_tmux_binary_for_test(path.display().to_string())
        };
        let spec = TmuxSessionSpec {
            session_id: "sess2761".into(),
            session_credential: None,
            tmux_session: "sm-rust-agy-sess2761".into(),
            working_dir: root.join("missing").display().to_string(),
            log_file: root.join("sess2761.log"),
            provider: "agy".into(),
            initial_message: Some("brief".into()),
            force_initial_prompt_stdin: true,
            claude_session_id: None,
            model: None,
            reasoning_effort: None,
        };
        // Live existing session must NEVER report teardown_confirmed = true.
        let live = make_stub("live-tmux", "exit 0");
        let err = live.create_session(&spec).unwrap_err();
        assert!(!err.chain().any(|cause| {
            cause
                .downcast_ref::<PreSubmissionLaunchError>()
                .is_some_and(|pre| pre.teardown_confirmed)
        }));
        // Inconclusive / missing socket probe must NEVER report teardown_confirmed = true.
        let no_socket = make_stub(
            "no-socket-tmux",
            "echo 'error connecting to socket (No such file or directory)' >&2; exit 1",
        );
        let err = no_socket.create_session(&spec).unwrap_err();
        assert!(!err.chain().any(|cause| {
            cause
                .downcast_ref::<PreSubmissionLaunchError>()
                .is_some_and(|pre| pre.teardown_confirmed)
        }));
        // Authoritative absence ("can't find session") confirms teardown_confirmed = true.
        let absent = make_stub("absent-tmux", "echo \"can't find session: x\" >&2; exit 1");
        let err = absent.create_session(&spec).unwrap_err();
        assert!(err.chain().any(|cause| {
            cause
                .downcast_ref::<PreSubmissionLaunchError>()
                .is_some_and(|pre| pre.teardown_confirmed)
        }));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn agy_initial_brief_monitor_verifies_transcript_and_pre_invocation() {
        use std::io::Write;
        let root = tempfile_path("agy-brief-ack");
        let app_data_dir = root.join("app-data");
        let repo_dir = root.join("repo");
        fs::create_dir_all(&repo_dir).unwrap();
        let canonical_repo = fs::canonicalize(&repo_dir).unwrap();

        // 1. Transcript discovered via SessionStart ignores pre-submission lines and accepts new USER_INPUT.
        let conv_1 = "11111111-1111-1111-1111-111111111111";
        let transcript_1 = agy_transcript_path_for_conversation(&app_data_dir, conv_1);
        fs::create_dir_all(transcript_1.parent().unwrap()).unwrap();
        fs::write(
            &transcript_1,
            "{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"content\":\"<USER_REQUEST>\\nFix #2745 now\\n</USER_REQUEST>\"}\n",
        )
        .unwrap();
        let session_1 = format!("agy-brief-1-{}", std::process::id());
        record_agy_session_start_signal(&session_1, Some(conv_1), transcript_1.to_str());
        let monitor_1 = AgyInitialBriefMonitor::before_submission(
            &session_1,
            &app_data_dir,
            &repo_dir.display().to_string(),
        );
        // Existing pre-submission line must NOT satisfy acceptance.
        assert!(!monitor_1.has_accepted("Fix #2745 now"));
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(&transcript_1)
            .unwrap();
        writeln!(
            file,
            "{{\"step_index\":1,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"content\":\"<USER_REQUEST>\\nFix #2745 now\\n</USER_REQUEST>\"}}"
        )
        .unwrap();
        assert!(monitor_1.has_accepted("Fix #2745 now"));

        // 2. Transcript discovered via cache/last_conversations.json without SessionStart.
        let conv_2 = "22222222-2222-2222-2222-222222222222";
        let cache_dir = app_data_dir.join("cache");
        fs::create_dir_all(&cache_dir).unwrap();
        let session_2 = format!("agy-brief-2-{}", std::process::id());
        let monitor_2 = AgyInitialBriefMonitor::before_submission(
            &session_2,
            &app_data_dir,
            &repo_dir.display().to_string(),
        );
        fs::write(
            cache_dir.join("last_conversations.json"),
            serde_json::to_string(&serde_json::json!({
                canonical_repo.display().to_string(): conv_2
            }))
            .unwrap(),
        )
        .unwrap();
        let transcript_2 = agy_transcript_path_for_conversation(&app_data_dir, conv_2);
        fs::create_dir_all(transcript_2.parent().unwrap()).unwrap();
        fs::write(
            &transcript_2,
            "{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"content\":\"<USER_REQUEST>\\nShip Follow-up 2\\n</USER_REQUEST>\"}\n",
        )
        .unwrap();
        assert!(monitor_2.has_accepted("Ship Follow-up 2"));
        assert!(!monitor_2.has_accepted("Unrelated brief"));

        // 3. PreInvocation signal arriving after submission confirms matching lastUserInput prefix.
        let session_3 = format!("agy-brief-3-{}", std::process::id());
        record_agy_pre_invocation_signal(&session_3, None, Some("Verify pre-invocation brief"));
        let monitor_3 = AgyInitialBriefMonitor::before_submission(
            &session_3,
            &app_data_dir,
            &root.join("other-repo").display().to_string(),
        );
        // Pre-submission PreInvocation must not satisfy acceptance.
        assert!(!monitor_3.has_accepted("Verify pre-invocation brief"));
        record_agy_pre_invocation_signal(&session_3, None, Some("Different prompt"));
        assert!(!monitor_3.has_accepted("Verify pre-invocation brief"));
        record_agy_pre_invocation_signal(&session_3, None, Some("Verify pre-invocation brief"));
        assert!(monitor_3.has_accepted("Verify pre-invocation brief"));

        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn agy_session_models_uses_cache_and_falls_back_on_timeout() {
        let root = tempfile_path("agy-models-cache");
        fs::create_dir_all(&root).unwrap();

        // 1. Cache hit test: stub increments counter on each invocation.
        let counter_file = root.join("count.txt");
        let cached_stub = root.join("agy-cached-stub.sh");
        fs::write(
            &cached_stub,
            format!(
                "#!/bin/sh\necho x >> '{}'\nprintf 'Fetching available models...\\n' >&2\nprintf 'gemini-4-neon-high\\tGemini 4 Neon (High)\\ngemini-4-hydrogen-high\\tGemini 4 Hydrogen (High)\\n'\n",
                counter_file.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&cached_stub, fs::Permissions::from_mode(0o755)).unwrap();

        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
        runtime.agy_command = cached_stub.display().to_string();
        runtime.agy_model_cache_ttl_seconds = 60;
        let first = runtime
            .agy_session_models(&root, Duration::from_secs(5))
            .unwrap();
        let second = runtime
            .agy_session_models(&root, Duration::from_secs(5))
            .unwrap();
        assert_eq!(first, vec!["gemini-4-neon-high", "gemini-4-hydrogen-high"]);
        assert_eq!(second, first);
        let invocations = fs::read_to_string(&counter_file).unwrap().lines().count();
        assert_eq!(invocations, 1, "second call must hit the in-memory cache");

        // 2. Timeout fallback test: slow stub exceeds timeout.
        let slow_stub = root.join("agy-slow-stub.sh");
        fs::write(&slow_stub, "#!/bin/sh\nsleep 2\n").unwrap();
        fs::set_permissions(&slow_stub, fs::Permissions::from_mode(0o755)).unwrap();

        runtime.agy_command = slow_stub.display().to_string();
        runtime.agy_model_cache_ttl_seconds = 0;
        runtime.agy_fallback_models = vec!["gemini-4-neon-high".to_owned()];
        let fallback = runtime
            .agy_session_models(&root, Duration::from_millis(120))
            .unwrap();
        assert_eq!(fallback, vec!["gemini-4-neon-high"]);

        runtime.agy_fallback_models.clear();
        let err = runtime
            .agy_session_models(&root, Duration::from_millis(120))
            .unwrap_err();
        assert!(
            err.downcast_ref::<CodexModelValidationError>().is_some(),
            "timeout without fallback must return DiscoveryUnavailable, got: {err:#}"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn send_input_for_provider_pastes_agy_text_via_bracketed_buffer() {
        let (tmux_binary, log_path, temp_dir) = fake_tmux_binary();
        let stdin_path = temp_dir.join("loaded.txt");
        fs::write(
            &tmux_binary,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> "{log}"
case "$1" in
  has-session) exit 0 ;;
  display-message) echo 0; exit 0 ;;
  capture-pane) printf 'ready\n'; exit 0 ;;
  load-buffer) cat > "{stdin}"; exit 0 ;;
  paste-buffer) exit 0 ;;
  *) exit 0 ;;
esac
"#,
                log = log_path.display(),
                stdin = stdin_path.display(),
            ),
        )
        .unwrap();
        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
        runtime.tmux_binary = tmux_binary.display().to_string();
        runtime.send_keys_settle_ms = 0.0;
        runtime.send_keys_settle_max_ms = 0.0;

        let text = format!(
            "You are reviewer.\r\nTitle <≤ 80 chars>\nBad esc: \x1b[201~end\n{}",
            "x".repeat(1400)
        );
        assert!(runtime
            .send_input_for_provider("sm-agy", "agy", &text)
            .unwrap());

        let log = fs::read_to_string(&log_path).unwrap();
        let lines = log.lines().collect::<Vec<_>>();
        let load_line = lines
            .iter()
            .find(|line| line.starts_with("load-buffer -b sm-paste-"))
            .expect("agy must load text into a temporary named tmux buffer");
        let buffer_name = load_line
            .strip_prefix("load-buffer -b ")
            .and_then(|rest| rest.strip_suffix(" -"))
            .expect("load-buffer must pass a unique buffer name and read stdin");
        assert!(
            lines.iter().any(|line| {
                *line == format!("paste-buffer -p -r -d -b {buffer_name} -t sm-agy")
            }),
            "agy must paste with -p -r -d; log: {lines:?}"
        );
        assert!(
            !lines
                .iter()
                .any(|line| line.starts_with("send-keys -t sm-agy -l")),
            "agy must not use unbracketed send-keys -l; log: {lines:?}"
        );
        assert_eq!(
            lines.iter().rfind(|line| line.starts_with("send-keys")),
            Some(&"send-keys -t sm-agy Enter")
        );

        let loaded = fs::read_to_string(&stdin_path).unwrap();
        assert!(loaded.contains("Title <≤ 80 chars>"));
        assert!(!loaded.contains('\r'));
        assert!(!loaded.contains('\x1b'));
        assert_eq!(
            loaded,
            format!(
                "You are reviewer.\nTitle <≤ 80 chars>\nBad esc: [201~end\n{}",
                "x".repeat(1400)
            )
        );
        fs::remove_dir_all(&temp_dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn agy_launch_command_pretrusts_workspace_and_merges_settings() {
        let root = tempfile_path("agy-pretrust");
        let real_worktree = root.join("real-wt");
        let symlink_worktree = root.join("link-wt");
        let extra_dir = root.join("extra-dir");
        let hooks_dir = root.join("hooks");
        fs::create_dir_all(&real_worktree).unwrap();
        fs::create_dir_all(&extra_dir).unwrap();
        fs::create_dir_all(&hooks_dir).unwrap();
        std::os::unix::fs::symlink(&real_worktree, &symlink_worktree).unwrap();
        let monitor_script = hooks_dir.join("agy_context_monitor.sh");
        fs::write(&monitor_script, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&monitor_script, fs::Permissions::from_mode(0o755)).unwrap();

        let fake_agy = root.join("agy");
        fs::write(&fake_agy, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&fake_agy, fs::Permissions::from_mode(0o755)).unwrap();

        let canon_wt = fs::canonicalize(&real_worktree)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let canon_extra = fs::canonicalize(&extra_dir)
            .unwrap()
            .to_string_lossy()
            .into_owned();

        // 1. Default args: pre-trusts canonical + raw symlink path and includes statusLine.
        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
        runtime.agy_command = fake_agy.to_string_lossy().into_owned();
        runtime.agy_args = vec![
            "--dangerously-skip-permissions".to_owned(),
            "--add-dir".to_owned(),
            extra_dir.to_string_lossy().into_owned(),
        ];
        runtime.agy_hooks_dir = hooks_dir.clone();

        let spec = TmuxSessionSpec {
            session_id: "agy-trust-1".to_owned(),
            session_credential: None,
            tmux_session: "sm-rust-agy-trust-1".to_owned(),
            working_dir: symlink_worktree.to_string_lossy().into_owned(),
            log_file: root.join("agy.log"),
            provider: "agy".to_owned(),
            initial_message: None,
            force_initial_prompt_stdin: false,
            claude_session_id: None,
            model: Some("gemini-4-neon-high".to_owned()),
            reasoning_effort: Some("high".to_owned()),
        };
        let cmd = runtime.launch_command(&spec, "argv").unwrap();
        let settings_marker = "--settings '";
        let settings_start = cmd
            .find(settings_marker)
            .expect("launch command must pass --settings")
            + settings_marker.len();
        let settings_end = cmd[settings_start..]
            .find('\'')
            .expect("settings arg must be quoted")
            + settings_start;
        let parsed: serde_json::Value =
            serde_json::from_str(&cmd[settings_start..settings_end]).unwrap();
        let trusted: Vec<&str> = parsed["trustedWorkspaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(trusted.contains(&canon_wt.as_str()), "{trusted:?}");
        assert!(
            trusted.contains(&symlink_worktree.to_string_lossy().as_ref()),
            "{trusted:?}"
        );
        assert!(trusted.contains(&canon_extra.as_str()), "{trusted:?}");
        assert_eq!(parsed["statusLine"]["type"], "command");
        assert_eq!(
            parsed["statusLine"]["command"],
            monitor_script.to_string_lossy().as_ref()
        );
        assert_eq!(parsed["statusLine"]["enabled"], true);

        // 2. Existing inline --settings is preserved and merged without clobbering user keys.
        let (filtered, merged) = prepare_agy_settings_args(
            &[
                "--dangerously-skip-permissions".to_owned(),
                "--settings".to_owned(),
                r#"{"colorScheme":"dark","trustedWorkspaces":["/already/trusted"],"statusLine":{"type":"command","command":"/custom/sl","enabled":true}}"#.to_owned(),
            ],
            &canon_wt,
            &hooks_dir,
        )
        .unwrap();
        assert_eq!(filtered, vec!["--dangerously-skip-permissions"]);
        let merged_json: serde_json::Value = serde_json::from_str(&merged.unwrap()).unwrap();
        assert_eq!(merged_json["colorScheme"], "dark");
        assert_eq!(merged_json["statusLine"]["command"], "/custom/sl");
        let merged_trusted: Vec<&str> = merged_json["trustedWorkspaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(merged_trusted, vec!["/already/trusted", canon_wt.as_str()]);

        // 3. Unparseable operator --settings is kept intact without emitting a duplicate flag.
        let raw_bad = vec![
            "--dangerously-skip-permissions".to_owned(),
            "--settings".to_owned(),
            "/nonexistent/agy-settings.json".to_owned(),
        ];
        let (kept, none_merged) =
            prepare_agy_settings_args(&raw_bad, &real_worktree.to_string_lossy(), &hooks_dir)
                .unwrap();
        assert_eq!(kept, raw_bad);
        assert!(none_merged.is_none());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn agy_directory_trust_requires_complete_picker_and_selected_option() {
        let yes_selected = "\
Accessing workspace:

/Users/rajesh/worktrees/2965-readout

Do you trust the contents of this project?

Antigravity CLI requires permission to read, edit, and execute files here.

> Yes, I trust this folder
  No, exit

  ↑/↓ Navigate · enter Confirm
Gemini 4 Carbon (High) · 0% ctx
";
        assert_eq!(agy_directory_trust_selection(yes_selected), Some(true));

        let with_spinner = yes_selected.replace("Accessing workspace:", "⣻ Accessing workspace:");
        assert_eq!(agy_directory_trust_selection(&with_spinner), Some(true));

        let no_selected = yes_selected
            .replace("> Yes, I trust this folder", "  Yes, I trust this folder")
            .replace("  No, exit", "> No, exit");
        assert_eq!(agy_directory_trust_selection(&no_selected), Some(false));

        for changed in [
            yes_selected.replace("Accessing workspace:", ""),
            yes_selected.replace("Do you trust the contents of this project?", ""),
            yes_selected.replace("> Yes, I trust this folder", "  Yes, I trust this folder"),
            yes_selected.replace("No, exit", "Cancel"),
            yes_selected.replace("↑/↓ Navigate · enter Confirm", ""),
            format!(
                "{yes_selected}\n────────────────────────────────────────────────────────────\n>\n────────────────────────────────────────────────────────────\nGemini 4 Neon (High) · 1.0% ctx\n"
            ),
        ] {
            assert_eq!(
                agy_directory_trust_selection(&changed),
                None,
                "{changed}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn send_input_for_provider_cleans_up_paste_buffer_on_paste_failure() {
        let (tmux_binary, log_path, temp_dir) = fake_tmux_binary();
        fs::write(
            &tmux_binary,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> "{log}"
case "$1" in
  has-session) exit 0 ;;
  display-message) echo 0; exit 0 ;;
  load-buffer) cat > /dev/null; exit 0 ;;
  paste-buffer) echo "can't find pane" >&2; exit 1 ;;
  delete-buffer) exit 0 ;;
  *) exit 0 ;;
esac
"#,
                log = log_path.display(),
            ),
        )
        .unwrap();
        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default());
        runtime.tmux_binary = tmux_binary.display().to_string();

        let err = runtime
            .send_input_for_provider("sm-agy", "agy", "hello ≤ world")
            .unwrap_err();
        assert!(err.to_string().contains("can't find pane"), "{err:#}");

        let log = fs::read_to_string(&log_path).unwrap();
        let lines = log.lines().collect::<Vec<_>>();
        let buffer_name = lines
            .iter()
            .find_map(|line| {
                line.strip_prefix("load-buffer -b ")
                    .and_then(|rest| rest.strip_suffix(" -"))
            })
            .expect("load-buffer line missing");
        assert!(
            lines
                .iter()
                .any(|line| *line == format!("delete-buffer -b {buffer_name}")),
            "failed paste-buffer must delete temporary buffer; log: {lines:?}"
        );
        fs::remove_dir_all(&temp_dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn agy_wait_for_initial_brief_readiness_answers_workspace_trust_prompt() {
        let root = tempfile_path("agy-trust-ready");
        fs::create_dir_all(&root).unwrap();
        let state_path = root.join("pane-state.txt");
        let keys_log = root.join("keys.log");
        let fake_tmux = root.join("fake-tmux.sh");

        let trust_no = "\
Accessing workspace:

/Users/rajesh/worktrees/2965-readout

Do you trust the contents of this project?

Antigravity CLI requires permission to read, edit, and execute files here.

  Yes, I trust this folder
> No, exit

  ↑/↓ Navigate · enter Confirm
";
        let trust_yes = trust_no
            .replace("  Yes, I trust this folder", "> Yes, I trust this folder")
            .replace("> No, exit", "  No, exit");
        let ready_pane = "\
────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────
Gemini 4 Neon (High) · 0% ctx
";
        fs::write(root.join("pane_no.txt"), trust_no).unwrap();
        fs::write(root.join("pane_yes.txt"), trust_yes).unwrap();
        fs::write(root.join("pane_ready.txt"), ready_pane).unwrap();

        let script = format!(
            r#"#!/bin/sh
STATE="{state}"
KEYS="{keys}"
ROOT="{root}"
case "$1" in
  has-session) exit 0 ;;
  list-clients) exit 0 ;;
  capture-pane)
    s=$(cat "$STATE")
    cat "$ROOT/pane_${{s}}.txt"
    exit 0
    ;;
  send-keys)
    shift
    echo "$@" >> "$KEYS"
    s=$(cat "$STATE")
    case "$*" in
      *" Up"*)
        if [ "$s" = "no" ]; then echo "yes" > "$STATE"; fi
        ;;
      *" -H 0d"*)
        if [ "$s" = "yes" ]; then echo "ready" > "$STATE"; fi
        ;;
    esac
    exit 0
    ;;
esac
exit 0
"#,
            state = state_path.display(),
            keys = keys_log.display(),
            root = root.display(),
        );
        fs::write(&fake_tmux, script).unwrap();
        fs::set_permissions(&fake_tmux, fs::Permissions::from_mode(0o755)).unwrap();

        let mut runtime = TmuxRuntime::from_config(&RustCoreConfig::default())
            .with_tmux_binary_for_test(fake_tmux.display().to_string());
        runtime.initial_brief_ready_timeout = Duration::from_secs(3);

        // Starts on "No, exit": must press Up, then CR (0d), then observe ready composer.
        fs::write(&state_path, "no").unwrap();
        runtime
            .wait_for_initial_brief_readiness("sm-agy-trust", "agy")
            .unwrap();
        let logged = fs::read_to_string(&keys_log).unwrap();
        let up_pos = logged.find("Up").expect("expected Up keystroke");
        let cr_pos = logged.find("-H 0d").expect("expected CR submit");
        assert!(
            up_pos < cr_pos,
            "must select Yes before confirming: {logged}"
        );

        // Stuck trust prompt times out with DirectoryTrustBlocked.
        let stuck_tmux = root.join("stuck-tmux.sh");
        fs::write(
            &stuck_tmux,
            format!(
                "#!/bin/sh\ncase \"$1\" in\n  has-session|list-clients|send-keys) exit 0 ;;\n  capture-pane) cat \"{root}/pane_yes.txt\"; exit 0 ;;\nesac\nexit 0\n",
                root = root.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&stuck_tmux, fs::Permissions::from_mode(0o755)).unwrap();
        let mut stuck_runtime = TmuxRuntime::from_config(&RustCoreConfig::default())
            .with_tmux_binary_for_test(stuck_tmux.display().to_string());
        stuck_runtime.initial_brief_ready_timeout = Duration::from_millis(200);
        let err = stuck_runtime
            .wait_for_initial_brief_readiness("sm-agy-stuck", "agy")
            .unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<InitialBriefDeliveryError>(),
                Some(InitialBriefDeliveryError::DirectoryTrustBlocked { provider }) if provider == "agy"
            ),
            "expected DirectoryTrustBlocked(agy), got: {err:#}"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    fn position_after(lines: &[&str], needle: &str, start: usize) -> usize {
        lines
            .iter()
            .enumerate()
            .skip(start)
            .find_map(|(index, line)| line.contains(needle).then_some(index))
            .unwrap_or_else(|| panic!("missing {needle:?} after line {start}; log: {lines:?}"))
    }

    #[test]
    fn agy_provider_brief_unwritten_proves_absence_and_fails_closed() {
        let root = env::temp_dir().join(format!(
            "sm-agy-unwritten-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let brain = root.join("brain");
        fs::create_dir_all(&brain).unwrap();
        let brief = "[sm handoff] You are taking over from tsurugi-h2 (a2f9d4c1), which stopped at 40% context.";
        let launched_at = Some(std::time::SystemTime::now() - Duration::from_secs(5));

        // Empty brain dir -> unwritten.
        assert!(agy_provider_brief_unwritten(
            &root,
            "succ-agy-1",
            brief,
            launched_at
        ));

        // Unrelated conversation transcript -> still unwritten.
        let other_logs = brain
            .join("conv-other")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&other_logs).unwrap();
        fs::write(
            other_logs.join("transcript.jsonl"),
            "{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>\\nUnrelated task\\n</USER_REQUEST>\"}\n",
        )
        .unwrap();
        assert!(agy_provider_brief_unwritten(
            &root,
            "succ-agy-1",
            brief,
            launched_at
        ));

        // Matching USER_INPUT in brain transcript -> written (must return false).
        let match_logs = brain
            .join("conv-match")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&match_logs).unwrap();
        let match_transcript = match_logs.join("transcript.jsonl");
        fs::write(
            &match_transcript,
            format!(
                "{{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>\\n{brief}\\n</USER_REQUEST>\"}}\n"
            ),
        )
        .unwrap();
        assert!(!agy_provider_brief_unwritten(
            &root,
            "succ-agy-1",
            brief,
            launched_at
        ));
        fs::remove_file(&match_transcript).unwrap();

        // Corrupt first line -> fail closed.
        fs::write(&match_transcript, "{truncated").unwrap();
        assert!(!agy_provider_brief_unwritten(
            &root,
            "succ-agy-1",
            brief,
            launched_at
        ));
        fs::remove_file(&match_transcript).unwrap();

        // Unreadable logs dir -> fail closed.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&match_logs, fs::Permissions::from_mode(0o000)).unwrap();
            assert!(!agy_provider_brief_unwritten(
                &root,
                "succ-agy-1",
                brief,
                launched_at
            ));
            fs::set_permissions(&match_logs, fs::Permissions::from_mode(0o755)).unwrap();
        }

        // In-memory hook signal for this session -> fail closed.
        record_agy_pre_invocation_signal("succ-agy-hook", Some("conv-99"), Some(brief));
        assert!(!agy_provider_brief_unwritten(
            &root,
            "succ-agy-hook",
            brief,
            launched_at
        ));

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn codex_fork_provider_brief_unwritten_proves_absence_and_fails_closed() {
        let root = env::temp_dir().join(format!(
            "sm-codex-fork-unwritten-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let log_file = root.join("cf2775-1234.log");
        let events = root.join(format!(
            "{}.codex-fork.events.jsonl",
            safe_session_artifact_basename("cf2775")
        ));

        // No event stream yet -> unwritten.
        assert!(codex_fork_provider_brief_unwritten("cf2775", &log_file));

        // Only session_configured (no user turn) -> unwritten.
        fs::write(
            &events,
            "{\"schema_version\":2,\"event_type\":\"session/configured\",\"payload\":{}}\n",
        )
        .unwrap();
        assert!(codex_fork_provider_brief_unwritten("cf2775", &log_file));

        // Schema-v2 userMessage -> written (fail closed).
        fs::write(
            &events,
            "{\"schema_version\":2,\"event_type\":\"item/started\",\"payload\":{\"item\":{\"type\":\"userMessage\",\"content\":\"hi\"}}}\n",
        )
        .unwrap();
        assert!(!codex_fork_provider_brief_unwritten("cf2775", &log_file));

        // Legacy UserTurn -> written (fail closed).
        fs::write(&events, "{\"payload\":{\"UserTurn\":{\"items\":[]}}}\n").unwrap();
        assert!(!codex_fork_provider_brief_unwritten("cf2775", &log_file));

        // Truncated/corrupt line -> fail closed.
        fs::write(&events, "{\"payload\":").unwrap();
        assert!(!codex_fork_provider_brief_unwritten("cf2775", &log_file));

        // Unreadable event stream -> fail closed.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::write(&events, "").unwrap();
            fs::set_permissions(&events, fs::Permissions::from_mode(0o000)).unwrap();
            assert!(!codex_fork_provider_brief_unwritten("cf2775", &log_file));
            fs::set_permissions(&events, fs::Permissions::from_mode(0o644)).unwrap();
        }

        fs::remove_dir_all(&root).unwrap();
    }
}

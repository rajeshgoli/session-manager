use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        OnceLock,
    },
};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Deserializer, Serialize};
use serde_yaml::{Mapping as YamlMapping, Value as YamlValue};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

/// Required by the Rust test launcher. When present, every default-shaped
/// durable path is redirected below this root before an `AppState` starts.
pub const TEST_ISOLATION_ROOT_ENV: &str = "SM_TEST_ISOLATION_ROOT";

static TEST_ISOLATION_INSTANCE: AtomicU64 = AtomicU64::new(0);
static DIRECT_TEST_ISOLATION_ROOT: OnceLock<PathBuf> = OnceLock::new();
const MAX_CODEX_FORK_CREATE_STARTUP_TIMEOUT_SECONDS: u64 = 300;

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub paths: PathsConfig,
    pub human_recipient_reserved_names: Vec<String>,
    pub email: EmailConfig,
    pub mobile_analytics: MobileAnalyticsConfig,
    pub app_artifacts: AppArtifactsConfig,
    pub managed_artifacts: crate::managed_artifacts::config::ManagedArtifactsConfig,
    pub bug_reports: BugReportsConfig,
    pub google_auth: GoogleAuthConfig,
    pub external_access: ExternalAccessConfig,
    pub cloudflare_access: CloudflareAccessConfig,
    pub partner_access_audiences: Vec<String>,
    pub public_edge: PublicEdgeConfig,
    pub android_app_links: AndroidAppLinksConfig,
    pub mobile_terminal: MobileTerminalConfig,
    pub terminal_direct: TerminalDirectConfig,
    pub terminal_limits: crate::plain_terminals::Limits,
    pub tmux: TmuxConfig,
    pub sm_send: SmSendConfig,
    pub tool_logging: ToolLoggingConfig,
    pub context_monitor: ContextMonitorConfig,
    pub usage: UsageConfig,
    pub codex_rollout: CodexRolloutConfig,
    pub codex_requests: CodexRequestsConfig,
    pub codex_events: CodexEventsConfig,
    pub codex_observability: CodexObservabilityConfig,
    pub claude: ProviderLaunchConfig,
    pub codex: ProviderLaunchConfig,
    pub codex_fork: CodexForkLaunchConfig,
    pub agy: AgyLaunchConfig,
    pub nodes: NodesConfig,
    pub queue_runner: QueueRunnerConfig,
    pub rust_shadow: RustShadowConfig,
    pub rust_core: RustCoreConfig,
    pub work_claims: WorkClaimsConfig,
    pub board: BoardConfig,
    pub web_watch: WebWatchConfig,
    pub push: PushConfig,
    pub utilization: UtilizationConfig,
    pub local_host: crate::local_model::LocalHostConfig,
    pub local_judge: crate::local_judge::LocalJudgeConfig,
    pub opencode: crate::opencode::OpencodeConfig,
    pub activity: ActivityConfig,
    /// How sm names the owner in text it writes to agents (sm#1580): the
    /// reply header, `[sm review]`, the waiting label. Trimmed, 1-40
    /// characters; [`DEFAULT_OWNER_NAME`] when absent or blank.
    pub owner_name: String,
}

/// `owner_name` when the config leaves it out.
pub const DEFAULT_OWNER_NAME: &str = "Owner";
const MAX_OWNER_NAME_CHARS: usize = 40;

/// The configured owner name: trimmed, [`DEFAULT_OWNER_NAME`] when absent or
/// blank, refused past 40 characters.
pub fn normalize_owner_name(raw: Option<&str>) -> Result<String> {
    let name = raw.map(str::trim).unwrap_or_default();
    if name.is_empty() {
        return Ok(DEFAULT_OWNER_NAME.to_owned());
    }
    if name.chars().count() > MAX_OWNER_NAME_CHARS {
        bail!("owner_name must be at most {MAX_OWNER_NAME_CHARS} characters");
    }
    Ok(name.to_owned())
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            paths: PathsConfig::default(),
            human_recipient_reserved_names: Vec::new(),
            email: EmailConfig::default(),
            mobile_analytics: MobileAnalyticsConfig::default(),
            app_artifacts: AppArtifactsConfig::default(),
            managed_artifacts: Default::default(),
            bug_reports: BugReportsConfig::default(),
            google_auth: GoogleAuthConfig::default(),
            external_access: ExternalAccessConfig::default(),
            cloudflare_access: CloudflareAccessConfig::default(),
            partner_access_audiences: Vec::new(),
            public_edge: PublicEdgeConfig::default(),
            android_app_links: AndroidAppLinksConfig::default(),
            mobile_terminal: MobileTerminalConfig::default(),
            terminal_direct: TerminalDirectConfig::default(),
            terminal_limits: Default::default(),
            tmux: TmuxConfig::default(),
            sm_send: SmSendConfig::default(),
            tool_logging: ToolLoggingConfig::default(),
            context_monitor: ContextMonitorConfig::default(),
            usage: UsageConfig::default(),
            codex_rollout: CodexRolloutConfig::default(),
            codex_requests: CodexRequestsConfig::default(),
            codex_events: CodexEventsConfig::default(),
            codex_observability: CodexObservabilityConfig::default(),
            claude: ProviderLaunchConfig::new(
                "claude".to_owned(),
                vec!["--permission-mode".to_owned(), "auto".to_owned()],
                Some("sonnet".to_owned()),
                None,
                None,
            ),
            codex: ProviderLaunchConfig::new(
                "codex".to_owned(),
                vec!["--approve-for-me".to_owned()],
                None,
                Some("~/.codex/session_index.jsonl".to_owned()),
                None,
            ),
            codex_fork: CodexForkLaunchConfig::default(),
            agy: AgyLaunchConfig::default(),
            nodes: NodesConfig::default(),
            queue_runner: QueueRunnerConfig::default(),
            rust_shadow: RustShadowConfig::default(),
            rust_core: RustCoreConfig::default(),
            work_claims: WorkClaimsConfig::default(),
            board: BoardConfig::default(),
            web_watch: WebWatchConfig::default(),
            push: PushConfig::default(),
            utilization: UtilizationConfig::default(),
            local_host: crate::local_model::LocalHostConfig::default(),
            local_judge: crate::local_judge::LocalJudgeConfig::default(),
            opencode: crate::opencode::OpencodeConfig::default(),
            activity: ActivityConfig::default(),
            owner_name: DEFAULT_OWNER_NAME.to_owned(),
        }
    }
}

/// The local env overlay supplying Google auth credentials and external-access
/// hosts. Addressed relative to the config file when not given explicitly, so
/// relocating the config relocates this too - callers report it rather than
/// leave the resolution invisible.
pub fn local_env_overlay_path(config_path: &Path, explicit: Option<&Path>) -> PathBuf {
    explicit.map(Path::to_path_buf).unwrap_or_else(|| {
        config_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(".local/android-parity/values.env")
    })
}

impl AppConfig {
    pub fn load_from_path(path: impl AsRef<Path>) -> Result<Self> {
        Self::load_from_path_with_local_env(path, Option::<&Path>::None)
    }

    pub fn load_from_path_with_local_env(
        path: impl AsRef<Path>,
        local_env_path: Option<impl AsRef<Path>>,
    ) -> Result<Self> {
        let path = path.as_ref();
        let mut config = if !path.exists() {
            Self::default()
        } else {
            let content = fs::read_to_string(path)
                .with_context(|| format!("failed to read config {}", path.display()))?;
            let raw: RawConfig = serde_yaml::from_str(&content)
                .with_context(|| format!("failed to parse config {}", path.display()))?;
            let owner_name = normalize_owner_name(raw.owner_name.as_deref())?;
            let mut config: Self = raw.into();
            config.owner_name = owner_name;
            config
        };

        let env_path = local_env_overlay_path(path, local_env_path.as_ref().map(AsRef::as_ref));
        if env_path.exists() {
            let env_values = load_env_file(&env_path)
                .with_context(|| format!("failed to read local env {}", env_path.display()))?;
            apply_local_auth_overrides(&mut config, &env_values);
        } else {
            // The overlay is the only source of Google auth credentials, and it
            // is addressed relative to the config file. Moving config.yaml
            // therefore moves this path too, and a silent skip here leaves the
            // server healthy on every check while sign-in returns 503 - which is
            // exactly how a config relocation broke mobile sign-in on
            // 2026-09-06. Say so instead of skipping quietly.
            eprintln!(
                "local env overlay not found at {}; auth overrides were not applied \
                 (Google sign-in will report \"Google auth is not configured\")",
                env_path.display()
            );
        }

        let config_path_for_relative_resolution =
            fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        config.email.bridge_config = resolve_config_relative_path(
            &config_path_for_relative_resolution,
            &config.email.bridge_config,
        );

        config.validate_queue_runner_capacity()?;
        config.validate_codex_fork_create_startup_timeout()?;
        config.utilization.validate()?;
        config.managed_artifacts.validate()?;
        config.opencode.validate()?;
        crate::sessions::validate_session_state_path(&crate::sessions::expand_home(
            &config.paths.state_file,
        ))?;

        Ok(config)
    }

    fn validate_queue_runner_capacity(&self) -> Result<()> {
        self.queue_runner.near_idle.validate()?;
        if self.queue_runner.memory.min_free_bytes <= 0 {
            bail!("queue_runner.memory.min_free_bytes must be greater than zero");
        }
        if self.queue_runner.memory.retry_interval_seconds == 0 {
            bail!("queue_runner.memory.retry_interval_seconds must be greater than zero");
        }
        let Some(service) = self.queue_runner.types.service.as_ref() else {
            return Ok(());
        };
        if self.queue_runner.max_running_jobs <= 1 {
            bail!(
                "queue_runner.max_running_jobs must be greater than 1 when queue_runner.types.service is configured"
            );
        }
        if service.max_concurrent == 0 {
            bail!(
                "queue_runner.types.service.max_concurrent must be greater than zero when service is configured"
            );
        }
        if (service.max_concurrent as u128) >= (self.queue_runner.max_running_jobs as u128) {
            bail!(
                "queue_runner.types.service.max_concurrent must be less than queue_runner.max_running_jobs so service jobs cannot consume the entire global queue capacity"
            );
        }
        Ok(())
    }

    fn validate_codex_fork_create_startup_timeout(&self) -> Result<()> {
        let timeout = self.codex_fork.create_startup_timeout_seconds;
        if timeout == 0 || timeout > MAX_CODEX_FORK_CREATE_STARTUP_TIMEOUT_SECONDS {
            bail!(
                "codex_fork.create_startup_timeout_seconds must be between 1 and {MAX_CODEX_FORK_CREATE_STARTUP_TIMEOUT_SECONDS}"
            );
        }
        Ok(())
    }

    pub fn queue_runner_state_dir(&self) -> PathBuf {
        if !self.queue_runner.configured && self.paths.state_file != default_state_file() {
            return queue_runner_state_dir_for_state_file(&self.paths.state_file);
        }
        PathBuf::from(&self.queue_runner.state_dir)
    }

    /// Queue admission as config sets it. Owner settings may lower or raise
    /// the slot limits (`owner_settings::queue_admission_policy`).
    pub fn queue_admission_policy(&self) -> crate::queue::QueueAdmissionPolicy {
        let runner = &self.queue_runner;
        crate::queue::QueueAdmissionPolicy {
            max_running_jobs: runner.max_running_jobs,
            perf_cooldown_seconds: runner.perf_cooldown_seconds,
            tests_max_concurrent: runner.types.tests.max_concurrent,
            review_max_concurrent: 4,
            perf_max_concurrent: runner.types.perf.max_concurrent,
            background_max_concurrent: runner.types.background.max_concurrent,
            service_max_concurrent: runner
                .types
                .service
                .as_ref()
                .map_or(0, |service| service.max_concurrent),
            memory_min_free_bytes: runner.memory.min_free_bytes,
            resource_retry_interval_seconds: runner.memory.retry_interval_seconds,
            process_reserve: runner.processes.reserve,
            job_process_limit: runner.processes.job_max,
        }
    }

    /// Redirect production-shaped durable paths below `root`. Explicit fixture
    /// paths outside the production state directory are retained, while every
    /// default AppState receives a unique state-file sibling and therefore a
    /// unique reparent lock and queue database.
    pub fn isolate_test_paths(&mut self, root: &Path) -> Result<()> {
        if !root.is_absolute() {
            anyhow::bail!("test isolation root must be absolute: {}", root.display());
        }
        fs::create_dir_all(root)
            .with_context(|| format!("failed to create test isolation root {}", root.display()))?;
        let instance = root.join(format!(
            "appstate-{}-{}",
            std::process::id(),
            TEST_ISOLATION_INSTANCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&instance).with_context(|| {
            format!(
                "failed to create isolated AppState root {}",
                instance.display()
            )
        })?;

        let custom_state_file = self.paths.state_file != default_state_file();
        self.paths.state_file =
            isolate_default_data_path(&self.paths.state_file, &default_state_file(), &instance)?;
        self.sm_send.db_path = isolate_default_data_path(
            &self.sm_send.db_path,
            &default_message_queue_db_path(),
            &instance,
        )?;
        self.mobile_analytics.message_queue_db = isolate_default_data_path(
            &self.mobile_analytics.message_queue_db,
            &default_message_queue_db_path(),
            &instance,
        )?;
        // The default log is the live server's, so analytics read from it would
        // vary with production dispatch and restart events.
        self.mobile_analytics.server_log_file = isolate_path_from_protected_root(
            &self.mobile_analytics.server_log_file,
            &default_server_log_file(),
            &instance,
            Path::new("session-manager.log"),
            Path::new(&default_server_log_file()),
        )?;
        self.tool_logging.db_path = isolate_default_data_path(
            &self.tool_logging.db_path,
            &default_tool_usage_db_path(),
            &instance,
        )?;
        self.usage.db_path = if custom_state_file && self.usage.db_path == default_usage_db_path() {
            Path::new(&self.paths.state_file)
                .with_extension("usage.db")
                .to_string_lossy()
                .into_owned()
        } else {
            isolate_default_data_path(&self.usage.db_path, &default_usage_db_path(), &instance)?
        };
        self.codex_events.db_path = isolate_default_data_path(
            &self.codex_events.db_path,
            &default_codex_events_db_path(),
            &instance,
        )?;
        self.codex_requests.db_path = isolate_default_data_path(
            &self.codex_requests.db_path,
            &default_codex_requests_db_path(),
            &instance,
        )?;
        self.codex_observability.db_path = isolate_default_data_path(
            &self.codex_observability.db_path,
            &default_codex_observability_db_path(),
            &instance,
        )?;
        self.queue_runner.state_dir = isolate_default_data_path(
            &self.queue_runner.state_dir,
            &default_queue_runner_state_dir(),
            &instance,
        )?;
        self.mobile_terminal.device_enrollment_db_path = isolate_default_data_path(
            &self.mobile_terminal.device_enrollment_db_path,
            &default_mobile_terminal_device_enrollment_db_path(),
            &instance,
        )?;
        self.push.db_path =
            isolate_default_data_path(&self.push.db_path, &default_push_db_path(), &instance)?;
        self.utilization.db_path = isolate_default_data_path(
            &self.utilization.db_path,
            &default_utilization_db_path(),
            &instance,
        )?;
        self.activity.db_path = isolate_default_data_path(
            &self.activity.db_path,
            &default_activity_db_path(),
            &instance,
        )?;
        let ssh = &mut self.external_access.studio_ssh;
        ssh.assets_dir = isolate_path_from_protected_root(
            &ssh.assets_dir,
            &default_studio_ssh_assets_dir(),
            &instance,
            Path::new("studio-ssh"),
            &expand_home_for_path_match(&default_studio_ssh_assets_dir()),
        )?;
        ssh.device_keys_file = isolate_path_from_protected_root(
            &ssh.device_keys_file,
            &default_studio_ssh_device_keys_file(),
            &instance,
            Path::new("ssh/device_keys"),
            &expand_home_for_path_match(&default_studio_ssh_device_keys_file()),
        )?;
        ssh.legacy_authorized_keys_file = isolate_path_from_protected_root(
            &ssh.legacy_authorized_keys_file,
            &default_studio_ssh_legacy_keys_file(),
            &instance,
            Path::new("ssh/authorized_keys"),
            &expand_home_for_path_match(&default_studio_ssh_legacy_keys_file()),
        )?;
        // Tests never send real pushes with the live key.
        self.push.fcm.service_account_path = None;
        self.bug_reports.db_path = isolate_path_from_protected_root(
            &self.bug_reports.db_path,
            &default_bug_reports_db_path(),
            &instance,
            Path::new("bug_reports.db"),
            &expand_home_for_path_match(&default_bug_reports_db_path()),
        )?;
        self.paths.notes_db = isolate_path_from_protected_root(
            &self.paths.notes_db,
            &default_notes_db_path(),
            &instance,
            Path::new("notes.db"),
            &expand_home_for_path_match(&default_notes_db_path()),
        )?;
        self.app_artifacts.root_dir = isolate_path_from_protected_root(
            &self.app_artifacts.root_dir,
            &default_app_artifacts_dir(),
            &instance,
            Path::new("apps"),
            &expand_home_for_path_match(&default_app_artifacts_dir()),
        )?;

        let defaults = crate::managed_artifacts::config::ManagedArtifactsConfig::default();
        self.managed_artifacts.db_path = isolate_path_from_protected_root(
            &self.managed_artifacts.db_path,
            &defaults.db_path,
            &instance,
            Path::new("artifacts.db"),
            &expand_home_for_path_match(&defaults.db_path),
        )?;
        self.managed_artifacts.mirror_dir = isolate_path_from_protected_root(
            &self.managed_artifacts.mirror_dir,
            &defaults.mirror_dir,
            &instance,
            Path::new("artifact-mirrors"),
            &expand_home_for_path_match(&defaults.mirror_dir),
        )?;
        if self.managed_artifacts.backup.enabled {
            for path in self
                .managed_artifacts
                .backup
                .static_paths
                .iter()
                .chain(std::iter::once(&self.managed_artifacts.backup.outbox))
            {
                if path_is_under_home(path)?
                    || expand_home_for_path_match(path).starts_with("/Volumes")
                {
                    anyhow::bail!("test isolation refuses production backup path {}", path);
                }
            }
        }
        for (index, root) in self.managed_artifacts.roots.iter_mut().enumerate() {
            root.path = isolate_path_from_protected_root(
                &root.path,
                "~/artifacts",
                &instance,
                Path::new(&format!("artifact-roots/{index}")),
                &expand_home_for_path_match("~/artifacts"),
            )?;
            if path_is_under_home(&root.cold_store)?
                || Path::new(&root.cold_store).starts_with("/Volumes")
            {
                anyhow::bail!(
                    "test isolation refuses production cold store {}",
                    root.cold_store
                );
            }
            root.repo_checkout = instance
                .join(format!("artifact-checkouts/{index}"))
                .display()
                .to_string();
        }

        // Default production indexes can make a test AppState scan live agent
        // artifacts during startup. Fixtures that explicitly point elsewhere
        // remain available, but home-relative defaults are never consulted.
        if let Some(path) = self.codex.session_index_path.as_deref() {
            if path == "~/.codex/session_index.jsonl" {
                self.codex.session_index_path = None;
            } else if path_is_under_home(path)? {
                anyhow::bail!("test isolation refuses production Codex index path {path}");
            }
        }
        if let Some(path) = self.claude.transcript_root.as_deref() {
            if path_is_under_home(path)? {
                anyhow::bail!("test isolation refuses production Claude transcript root {path}");
            }
        }
        Ok(())
    }
}

fn resolve_config_relative_path(config_path: &Path, configured_path: &str) -> String {
    let configured = Path::new(configured_path);
    if configured.is_absolute() || configured_path == "~" || configured_path.starts_with("~/") {
        return configured_path.to_owned();
    }
    config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(configured)
        .to_string_lossy()
        .into_owned()
}

/// Return the configured test-isolation root, creating it before any durable
/// store can be opened. The supported launcher supplies a cleanable root. As
/// a fail-safe, a Cargo test binary that bypasses that launcher gets its own
/// temporary root instead of falling through to production defaults.
pub fn test_isolation_root_from_environment() -> Result<Option<PathBuf>> {
    let root = if let Some(root) = env::var_os(TEST_ISOLATION_ROOT_ENV) {
        PathBuf::from(root)
    } else if running_rust_test_binary() {
        direct_test_isolation_root()?
    } else {
        return Ok(None);
    };
    if !root.is_absolute() {
        anyhow::bail!("{TEST_ISOLATION_ROOT_ENV} must be an absolute path");
    }
    fs::create_dir_all(&root)
        .with_context(|| format!("failed to create test isolation root {}", root.display()))?;
    Ok(Some(root))
}

/// True when this process runs under Rust test isolation: the launcher set
/// the isolation root, or a Cargo test binary bypassed the launcher. Unlike
/// `test_isolation_root_from_environment`, this never creates a directory.
pub fn test_isolation_active() -> bool {
    static ACTIVE: OnceLock<bool> = OnceLock::new();
    *ACTIVE.get_or_init(|| {
        env::var_os(TEST_ISOLATION_ROOT_ENV).is_some() || running_rust_test_binary()
    })
}

fn running_rust_test_binary() -> bool {
    let Ok(executable) = env::current_exe() else {
        return false;
    };
    let in_cargo_deps = executable
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "deps");
    let has_cargo_hash = executable
        .file_stem()
        .and_then(|name| name.to_str())
        .and_then(|name| name.rsplit_once('-'))
        .is_some_and(|(_, hash)| {
            hash.len() >= 8 && hash.chars().all(|character| character.is_ascii_hexdigit())
        });
    in_cargo_deps && has_cargo_hash
}

fn production_data_root() -> Option<PathBuf> {
    env::var_os("HOME").map(|home| Path::new(&home).join(".local/share/claude-sessions"))
}

fn expand_home_for_path_match(path: &str) -> PathBuf {
    if path == "~" {
        return env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(path));
    }
    path.strip_prefix("~/")
        .and_then(|rest| env::var_os("HOME").map(|home| Path::new(&home).join(rest)))
        .unwrap_or_else(|| PathBuf::from(path))
}

fn isolate_default_data_path(path: &str, default: &str, root: &Path) -> Result<String> {
    let Some(production_root) = production_data_root() else {
        return Ok(path.to_owned());
    };
    let canonical_production_root = canonicalize_path_for_containment(&production_root)?;
    let canonical_default =
        canonicalize_path_for_containment(&expand_home_for_path_match(default))?;
    let relative = canonical_default
        .strip_prefix(&canonical_production_root)
        .with_context(|| {
            format!(
                "default test path {default} is not under {}",
                canonical_production_root.display()
            )
        })?;
    isolate_path_from_protected_root(path, default, root, relative, &canonical_production_root)
}

fn isolate_path_from_protected_root(
    path: &str,
    default: &str,
    root: &Path,
    replacement: &Path,
    protected_root: &Path,
) -> Result<String> {
    if path == default {
        return Ok(root.join(replacement).to_string_lossy().into_owned());
    }
    if path_resolves_under_root(path, protected_root)? {
        anyhow::bail!("test isolation refuses explicit production path {path}");
    }
    Ok(path.to_owned())
}

pub(crate) fn path_is_under_home(path: &str) -> Result<bool> {
    let Some(home) = env::var_os("HOME") else {
        return Ok(false);
    };
    path_resolves_under_root(path, Path::new(&home))
}

fn direct_test_isolation_root() -> Result<PathBuf> {
    if let Some(root) = DIRECT_TEST_ISOLATION_ROOT.get() {
        return Ok(root.clone());
    }
    for _ in 0..128 {
        let candidate = env::temp_dir().join(format!(
            "sm-rust-test-{}-{}-{}",
            std::process::id(),
            OffsetDateTime::now_utc().unix_timestamp_nanos(),
            TEST_ISOLATION_INSTANCE.fetch_add(1, Ordering::Relaxed)
        ));
        match fs::create_dir(&candidate) {
            Ok(()) => {
                let _ = DIRECT_TEST_ISOLATION_ROOT.set(candidate.clone());
                return Ok(DIRECT_TEST_ISOLATION_ROOT
                    .get()
                    .expect("direct test isolation root was set")
                    .clone());
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error).context("failed to create direct test isolation root"),
        }
    }
    anyhow::bail!("failed to create a unique direct test isolation root")
}

fn path_resolves_under_root(path: &str, root: &Path) -> Result<bool> {
    let candidate = canonicalize_path_for_containment(&expand_home_for_path_match(path))?;
    let root = canonicalize_path_for_containment(root)?;
    Ok(candidate.starts_with(root))
}

/// Canonicalize the longest existing prefix, then append unresolved trailing
/// components. This catches `..` and symlink aliases even when a prospective
/// store file has not been created yet. Any unreadable or dangling prefix is
/// rejected rather than accepted as a fixture.
fn canonicalize_path_for_containment(path: &Path) -> Result<PathBuf> {
    let mut existing = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .context("failed to determine current directory for test path isolation")?
            .join(path)
    };
    let mut unresolved = Vec::<OsString>::new();
    loop {
        match fs::symlink_metadata(&existing) {
            Ok(_) => break,
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                let component = existing.file_name().map(OsString::from).with_context(|| {
                    format!(
                        "test isolation could not find an existing ancestor for {}",
                        path.display()
                    )
                })?;
                unresolved.push(component);
                if !existing.pop() {
                    anyhow::bail!(
                        "test isolation could not find an existing ancestor for {}",
                        path.display()
                    );
                }
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "test isolation could not inspect explicit path {}",
                        path.display()
                    )
                });
            }
        }
    }
    let mut canonical = fs::canonicalize(&existing).with_context(|| {
        format!(
            "test isolation could not canonicalize explicit path prefix {}",
            existing.display()
        )
    })?;
    for component in unresolved.iter().rev() {
        canonical.push(component);
    }
    Ok(canonical)
}

#[derive(Debug, Clone, Deserialize)]
pub struct PathsConfig {
    #[serde(default = "default_state_file")]
    pub state_file: String,
    #[serde(default = "default_notes_db_path")]
    pub notes_db: String,
}

impl Default for PathsConfig {
    fn default() -> Self {
        Self {
            state_file: default_state_file(),
            notes_db: default_notes_db_path(),
        }
    }
}

fn default_state_file() -> String {
    "~/.local/share/claude-sessions/sessions.json".to_owned()
}

fn default_notes_db_path() -> String {
    "~/.local/share/claude-sessions/notes.db".to_owned()
}

fn default_app_artifacts_dir() -> String {
    repo_data_path("apps")
}

fn default_bug_reports_db_path() -> String {
    repo_data_path("bug_reports.db")
}

fn repo_data_path(name: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new("."))
        .join("data")
        .join(name)
        .display()
        .to_string()
}

fn default_true() -> bool {
    true
}

fn default_mobile_terminal_ticket_ttl_seconds() -> u64 {
    30
}

fn default_mobile_terminal_device_signature_max_skew_seconds() -> u64 {
    60
}

fn default_mobile_terminal_max_attaches_per_user() -> usize {
    100
}

fn default_mobile_terminal_max_attaches_per_session() -> usize {
    4
}

fn default_mobile_terminal_max_attaches_global() -> usize {
    100
}

fn default_mobile_terminal_initial_resize_wait_seconds() -> f64 {
    2.0
}

fn default_mobile_terminal_history_preload_lines() -> usize {
    4000
}

fn default_mobile_terminal_max_attach_seconds() -> u64 {
    86_400
}

fn default_mobile_terminal_device_enrollment_db_path() -> String {
    "~/.local/share/claude-sessions/mobile_devices.db".to_owned()
}

fn default_mobile_terminal_device_ca_cert_path() -> String {
    "certs/sm-mobile-device-ca.pem".to_owned()
}

fn default_mobile_terminal_device_ca_key_path() -> String {
    "certs/sm-mobile-device-ca.key".to_owned()
}

fn default_mobile_terminal_device_enrollment_ttl_minutes() -> u64 {
    15
}

fn default_public_edge_assertion_max_skew_seconds() -> u64 {
    60
}

#[derive(Debug, Clone, Deserialize)]
pub struct EmailConfig {
    #[serde(default = "default_email_bridge_config")]
    pub bridge_config: String,
}

impl Default for EmailConfig {
    fn default() -> Self {
        Self {
            bridge_config: default_email_bridge_config(),
        }
    }
}

fn default_email_bridge_config() -> String {
    "config/email_send.yaml".to_owned()
}

#[derive(Debug, Clone, Deserialize)]
pub struct AppArtifactsConfig {
    #[serde(default = "default_app_artifacts_dir")]
    pub root_dir: String,
}

impl Default for AppArtifactsConfig {
    fn default() -> Self {
        Self {
            root_dir: default_app_artifacts_dir(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct BugReportsConfig {
    #[serde(default = "default_bug_reports_db_path")]
    pub db_path: String,
    #[serde(default = "default_bug_reports_max_reports")]
    pub max_reports: usize,
    /// Where the app's bug button files issues (spec 1859 A1).
    #[serde(default = "default_bug_reports_repo")]
    pub repo: String,
}

impl Default for BugReportsConfig {
    fn default() -> Self {
        Self {
            db_path: default_bug_reports_db_path(),
            max_reports: default_bug_reports_max_reports(),
            repo: default_bug_reports_repo(),
        }
    }
}

fn default_bug_reports_repo() -> String {
    "rajeshgoli/session-manager".to_owned()
}

fn default_bug_reports_max_reports() -> usize {
    30
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GoogleAuthConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub public_host: Option<String>,
    #[serde(default)]
    pub public_path_prefix: Option<String>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub android_client_id: Option<String>,
    #[serde(default)]
    pub client_secret: Option<String>,
    #[serde(default)]
    pub redirect_uri: Option<String>,
    #[serde(default)]
    pub allowlist_emails: Vec<String>,
    #[serde(default)]
    pub session_cookie_secret: Option<String>,
}

impl GoogleAuthConfig {
    pub fn requested(&self) -> bool {
        self.enabled
    }

    pub fn ready(&self) -> bool {
        self.enabled
            && has_text(&self.client_id)
            && has_text(&self.client_secret)
            && has_text(&self.session_cookie_secret)
            && has_text(&self.public_host)
            && has_text(&self.redirect_uri)
            && self
                .allowlist_emails
                .iter()
                .any(|value| !value.trim().is_empty())
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ExternalAccessConfig {
    #[serde(default)]
    pub public_http_host: Option<String>,
    #[serde(default)]
    pub public_http_path_prefix: Option<String>,
    #[serde(default)]
    pub public_ssh_host: Option<String>,
    #[serde(default)]
    pub http_origin_url: Option<String>,
    #[serde(default)]
    pub ssh_username: Option<String>,
    #[serde(default)]
    pub ssh_proxy_command: Option<String>,
    #[serde(default)]
    pub studio_ssh: StudioSshConfig,
}

/// Configuration for the on-demand "Studio SSH" toggle. The public toggle drives
/// two per-user LaunchAgents (a dedicated loopback sshd and a cloudflared tunnel)
/// via `launchctl`. Plist paths derive from `~/Library/LaunchAgents/<label>.plist`
/// at runtime.
#[derive(Debug, Clone, Deserialize)]
pub struct StudioSshConfig {
    #[serde(default = "default_studio_ssh_assets_dir")]
    pub assets_dir: String,
    #[serde(default = "default_studio_ssh_device_keys_file")]
    pub device_keys_file: String,
    #[serde(default = "default_studio_ssh_legacy_keys_file")]
    pub legacy_authorized_keys_file: String,
    #[serde(default = "default_studio_ssh_hostname")]
    pub hostname: String,
    #[serde(default = "default_studio_ssh_local_sshd_port")]
    pub local_sshd_port: u16,
    #[serde(default = "default_studio_ssh_sshd_launch_agent_label")]
    pub sshd_launch_agent_label: String,
    #[serde(default = "default_studio_ssh_tunnel_launch_agent_label")]
    pub tunnel_launch_agent_label: String,
}

impl Default for StudioSshConfig {
    fn default() -> Self {
        Self {
            assets_dir: default_studio_ssh_assets_dir(),
            device_keys_file: default_studio_ssh_device_keys_file(),
            legacy_authorized_keys_file: default_studio_ssh_legacy_keys_file(),
            hostname: default_studio_ssh_hostname(),
            local_sshd_port: default_studio_ssh_local_sshd_port(),
            sshd_launch_agent_label: default_studio_ssh_sshd_launch_agent_label(),
            tunnel_launch_agent_label: default_studio_ssh_tunnel_launch_agent_label(),
        }
    }
}

fn default_studio_ssh_assets_dir() -> String {
    "~/.local/share/session-manager/studio-ssh".into()
}
fn default_studio_ssh_device_keys_file() -> String {
    "~/.config/session-manager/ssh/device_keys".into()
}
fn default_studio_ssh_legacy_keys_file() -> String {
    "~/.ssh/authorized_keys".into()
}

fn default_studio_ssh_hostname() -> String {
    "studio-ssh.rajeshgo.li".to_owned()
}

fn default_studio_ssh_local_sshd_port() -> u16 {
    22222
}

fn default_studio_ssh_sshd_launch_agent_label() -> String {
    "com.rajesh.sm-studio-ssh-sshd".to_owned()
}

fn default_studio_ssh_tunnel_launch_agent_label() -> String {
    "com.rajesh.sm-studio-ssh-tunnel".to_owned()
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CloudflareAccessConfig {
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub zone_id: Option<String>,
    #[serde(default)]
    pub api_token: Option<String>,
    #[serde(default)]
    pub team_domain: Option<String>,
    #[serde(default)]
    pub browser: CloudflareAccessApplicationConfig,
    #[serde(default)]
    pub mobile_app: CloudflareAccessApplicationConfig,
    #[serde(default)]
    pub node_fallback: CloudflareAccessApplicationConfig,
    #[serde(default)]
    pub email_worker: CloudflareAccessApplicationConfig,
    /// The `sm-share` app in front of the share host, e.g. `review.<domain>` (sm#2865): outside
    /// reviewers sign in with a one-time PIN. `enabled: false` (the default)
    /// turns doc sharing off: every share route answers 404.
    #[serde(default)]
    pub share: CloudflareAccessApplicationConfig,
    /// The `sm-share reviewers` Allow policy whose email include list sm
    /// keeps equal to the active shares' emails plus the owner's.
    #[serde(default)]
    pub share_policy_id: Option<String>,
    #[serde(default)]
    pub mobile_device_policy_id: Option<String>,
    #[serde(default)]
    pub mobile_device_ca_certificate_id: Option<String>,
    #[serde(default)]
    pub node_policy_id: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CloudflareAccessApplicationConfig {
    /// Attach the enrolled-device Service Auth policy to the browser app.
    #[serde(default)]
    pub device_policy: bool,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub app_id: Option<String>,
    #[serde(default)]
    pub hostname: Option<String>,
    #[serde(default)]
    pub jwt_audience: Option<String>,
}

impl CloudflareAccessApplicationConfig {
    pub fn expected_audience(&self) -> Option<&str> {
        self.jwt_audience
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }
}

impl CloudflareAccessConfig {
    pub fn expected_issuer(&self) -> Option<String> {
        let value = trimmed(&self.team_domain)?;
        if value.starts_with("https://") {
            Some(value.trim_end_matches('/').to_owned())
        } else {
            Some(format!("https://{}", value.trim_end_matches('/')))
        }
    }
}

/// The sm Android app's claim on the owner's browser host (#2594): Android opens
/// that host's /docs/, /t/ and other reader links in the app only after it reads
/// `/.well-known/assetlinks.json` naming this package and its signing certificate.
/// Empty serves no file.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AndroidAppLinksConfig {
    #[serde(default)]
    pub package_name: String,
    /// SHA-256 digests of the APK signing certificate, hex with or without colons.
    #[serde(default)]
    pub sha256_cert_fingerprints: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PublicEdgeConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub assertion_secret: Option<String>,
    #[serde(default = "default_public_edge_assertion_max_skew_seconds")]
    pub assertion_max_skew_seconds: u64,
}

impl Default for PublicEdgeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            assertion_secret: None,
            assertion_max_skew_seconds: default_public_edge_assertion_max_skew_seconds(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct MobileTerminalConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub ws_url: Option<String>,
    #[serde(default)]
    pub public_path_prefix: Option<String>,
    #[serde(default = "default_true")]
    pub require_tls: bool,
    #[serde(default)]
    pub allowed_users: BTreeMap<String, MobileTerminalUserConfig>,
    #[serde(default = "default_mobile_terminal_ticket_ttl_seconds")]
    pub ticket_ttl_seconds: u64,
    #[serde(default = "default_mobile_terminal_device_signature_max_skew_seconds")]
    pub device_signature_max_skew_seconds: u64,
    #[serde(default = "default_mobile_terminal_max_attaches_per_user")]
    pub max_concurrent_attaches_per_user: usize,
    #[serde(default = "default_mobile_terminal_max_attaches_per_session")]
    pub max_concurrent_attaches_per_session: usize,
    #[serde(default = "default_mobile_terminal_max_attaches_global")]
    pub max_concurrent_attaches_global: usize,
    #[serde(default = "default_mobile_terminal_initial_resize_wait_seconds")]
    pub initial_resize_wait_seconds: f64,
    #[serde(default = "default_mobile_terminal_history_preload_lines")]
    pub history_preload_lines: usize,
    #[serde(default = "default_mobile_terminal_max_attach_seconds")]
    pub max_attach_seconds: u64,
    #[serde(default = "default_mobile_terminal_device_enrollment_db_path")]
    pub device_enrollment_db_path: String,
    #[serde(default = "default_mobile_terminal_device_ca_cert_path")]
    pub device_ca_cert_path: String,
    #[serde(default = "default_mobile_terminal_device_ca_key_path")]
    pub device_ca_key_path: String,
    #[serde(default = "default_mobile_terminal_device_enrollment_ttl_minutes")]
    pub device_enrollment_ttl_minutes: u64,
}

impl Default for MobileTerminalConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            ws_url: None,
            public_path_prefix: None,
            require_tls: true,
            allowed_users: BTreeMap::new(),
            ticket_ttl_seconds: default_mobile_terminal_ticket_ttl_seconds(),
            device_signature_max_skew_seconds:
                default_mobile_terminal_device_signature_max_skew_seconds(),
            max_concurrent_attaches_per_user: default_mobile_terminal_max_attaches_per_user(),
            max_concurrent_attaches_per_session: default_mobile_terminal_max_attaches_per_session(),
            max_concurrent_attaches_global: default_mobile_terminal_max_attaches_global(),
            initial_resize_wait_seconds: default_mobile_terminal_initial_resize_wait_seconds(),
            history_preload_lines: default_mobile_terminal_history_preload_lines(),
            max_attach_seconds: default_mobile_terminal_max_attach_seconds(),
            device_enrollment_db_path: default_mobile_terminal_device_enrollment_db_path(),
            device_ca_cert_path: default_mobile_terminal_device_ca_cert_path(),
            device_ca_key_path: default_mobile_terminal_device_ca_key_path(),
            device_enrollment_ttl_minutes: default_mobile_terminal_device_enrollment_ttl_minutes(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TerminalDirectConfig {
    #[serde(default)]
    pub lan: TerminalDirectLanConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TerminalDirectLanConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_terminal_direct_lan_hostname")]
    pub hostname: String,
    #[serde(default = "default_terminal_direct_lan_port")]
    pub port: u16,
    #[serde(default = "default_terminal_direct_lan_cert_dir")]
    pub cert_dir: String,
}

impl Default for TerminalDirectLanConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            hostname: default_terminal_direct_lan_hostname(),
            port: default_terminal_direct_lan_port(),
            cert_dir: default_terminal_direct_lan_cert_dir(),
        }
    }
}

fn default_terminal_direct_lan_hostname() -> String {
    "studio-lan.rajeshgo.li".to_owned()
}

fn default_terminal_direct_lan_port() -> u16 {
    8443
}

fn default_terminal_direct_lan_cert_dir() -> String {
    "~/.config/session-manager/certs/lan".to_owned()
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MobileTerminalUserConfig {
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub interactive_shell_access: bool,
    #[serde(default)]
    pub mobile_terminal_owner: bool,
    #[serde(default)]
    pub can_disable_mobile_terminal: bool,
    #[serde(default)]
    pub owner: bool,
    #[serde(default)]
    pub registered_device_keys: Vec<MobileTerminalDeviceKeyConfig>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MobileTerminalDeviceKeyConfig {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub public_key: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TmuxConfig {
    #[serde(default)]
    pub socket_name: Option<String>,
    #[serde(default = "default_true")]
    pub native_scrollback: bool,
    #[serde(default = "default_tmux_history_limit")]
    pub history_limit: Option<u64>,
}

fn default_tmux_history_limit() -> Option<u64> {
    Some(100000)
}

impl Default for TmuxConfig {
    fn default() -> Self {
        Self {
            socket_name: None,
            native_scrollback: default_true(),
            history_limit: default_tmux_history_limit(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct SmSendConfig {
    #[serde(default = "default_message_queue_db_path")]
    pub db_path: String,
}

impl Default for SmSendConfig {
    fn default() -> Self {
        Self {
            db_path: default_message_queue_db_path(),
        }
    }
}

const PRIMARY_NODE: &str = "primary";

#[derive(Debug, Clone)]
pub struct NodesConfig {
    pub default_node: String,
    pub registry: BTreeMap<String, NodeConfig>,
    pub restore_inventory_cache_seconds: f64,
}

impl Default for NodesConfig {
    fn default() -> Self {
        let mut registry = BTreeMap::new();
        registry.insert(
            PRIMARY_NODE.to_owned(),
            NodeConfig::new(PRIMARY_NODE.to_owned()),
        );
        Self {
            default_node: PRIMARY_NODE.to_owned(),
            registry,
            restore_inventory_cache_seconds: 10.0,
        }
    }
}

impl NodesConfig {
    pub fn redacted_nodes(&self) -> Vec<PublicNodeConfig> {
        self.registry
            .values()
            .map(|node| PublicNodeConfig {
                id: node.id.clone(),
                primary: node.id == PRIMARY_NODE,
                ssh: node.ssh.clone(),
                api_url: node.api_url.clone(),
                hook_base_url: node.hook_base_url.clone(),
                projects_root: node.projects_root.clone(),
                log_dir: node.log_dir.clone(),
                codex_fork_node_agent: false,
            })
            .collect()
    }
}

#[derive(Debug, Clone, Default)]
pub struct NodeConfig {
    pub id: String,
    pub ssh: Option<String>,
    pub ssh_proxy_command: Option<String>,
    pub control_path: Option<String>,
    pub api_url: Option<String>,
    pub hook_base_url: Option<String>,
    pub hook_secret: Option<String>,
    pub node_token: Option<String>,
    pub projects_root: Option<String>,
    pub log_dir: Option<String>,
}

impl NodeConfig {
    fn new(id: String) -> Self {
        Self {
            id,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicNodeConfig {
    pub id: String,
    pub primary: bool,
    pub ssh: Option<String>,
    pub api_url: Option<String>,
    pub hook_base_url: Option<String>,
    pub projects_root: Option<String>,
    pub log_dir: Option<String>,
    pub codex_fork_node_agent: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderLaunchConfig {
    pub command: String,
    pub args: Vec<String>,
    pub default_model: Option<String>,
    pub session_index_path: Option<String>,
    pub transcript_root: Option<String>,
}

impl ProviderLaunchConfig {
    fn new(
        command: String,
        args: Vec<String>,
        default_model: Option<String>,
        session_index_path: Option<String>,
        transcript_root: Option<String>,
    ) -> Self {
        Self {
            command,
            args,
            default_model,
            session_index_path,
            transcript_root,
        }
    }
}

impl Default for ProviderLaunchConfig {
    fn default() -> Self {
        Self::new(
            "claude".to_owned(),
            Vec::new(),
            Some("sonnet".to_owned()),
            None,
            None,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexForkLaunchConfig {
    pub command: String,
    pub args: Vec<String>,
    pub default_model: Option<String>,
    pub event_schema_version: u32,
    pub control_tmux_fallback_enabled: bool,
    /// Bounded time that a newly-created provider can spend initializing
    /// before it has published the root thread identity.
    pub create_startup_timeout_seconds: u64,
}

impl Default for CodexForkLaunchConfig {
    fn default() -> Self {
        Self {
            command: "codex".to_owned(),
            args: codex_fork_managed_args(vec!["--approve-for-me".to_owned()]),
            default_model: None,
            event_schema_version: 2,
            control_tmux_fallback_enabled: true,
            create_startup_timeout_seconds: default_codex_fork_create_startup_timeout_seconds(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct AgyLaunchConfig {
    pub command: String,
    pub args: Vec<String>,
    pub default_model: Option<String>,
    pub default_effort: Option<String>,
    pub app_data_dir: String,
    pub hooks_dir: String,
    pub model_cache_ttl_seconds: u64,
    pub fallback_models: Vec<String>,
    pub usage_poll_interval_seconds: u64,
}

impl Default for AgyLaunchConfig {
    fn default() -> Self {
        Self {
            command: "agy".to_owned(),
            args: vec![
                "--dangerously-skip-permissions".to_owned(),
                "--remote-control".to_owned(),
            ],
            default_model: None,
            default_effort: None,
            app_data_dir: "~/.gemini/antigravity-cli".to_owned(),
            hooks_dir: "~/.local/share/claude-sessions/agy-hooks".to_owned(),
            model_cache_ttl_seconds: 60,
            fallback_models: Vec::new(),
            usage_poll_interval_seconds: 300,
        }
    }
}

fn default_message_queue_db_path() -> String {
    "~/.local/share/claude-sessions/message_queue.db".to_owned()
}

#[derive(Debug, Clone, Deserialize)]
pub struct MobileAnalyticsConfig {
    #[serde(default = "default_message_queue_db_path")]
    pub message_queue_db: String,
    #[serde(default = "default_server_log_file")]
    pub server_log_file: String,
}

impl Default for MobileAnalyticsConfig {
    fn default() -> Self {
        Self {
            message_queue_db: default_message_queue_db_path(),
            server_log_file: default_server_log_file(),
        }
    }
}

fn default_server_log_file() -> String {
    "/tmp/session-manager.log".to_owned()
}

#[derive(Debug, Clone, Deserialize)]
pub struct ToolLoggingConfig {
    #[serde(default = "default_tool_usage_db_path")]
    pub db_path: String,
}

impl Default for ToolLoggingConfig {
    fn default() -> Self {
        Self {
            db_path: default_tool_usage_db_path(),
        }
    }
}

fn default_tool_usage_db_path() -> String {
    "~/.local/share/claude-sessions/tool_usage.db".to_owned()
}

/// Thresholds for the context monitor (sm#203/#206). Percentages are of the
/// model's context window, matching what Claude reports as
/// `context_window.used_percentage`.
#[derive(Debug, Clone, Deserialize)]
pub struct ContextMonitorConfig {
    /// Ordered notification milestones. When omitted, the legacy warning and
    /// critical values below remain the two default milestones.
    #[serde(default)]
    pub threshold_percentages: Vec<f64>,
    #[serde(default = "default_context_warning_percentage")]
    pub warning_percentage: f64,
    #[serde(default = "default_context_critical_percentage")]
    pub critical_percentage: f64,
}

impl Default for ContextMonitorConfig {
    fn default() -> Self {
        Self {
            threshold_percentages: Vec::new(),
            warning_percentage: default_context_warning_percentage(),
            critical_percentage: default_context_critical_percentage(),
        }
    }
}

fn default_context_warning_percentage() -> f64 {
    50.0
}

fn default_context_critical_percentage() -> f64 {
    65.0
}

/// Phase-one account identity polling. The feature stays disabled unless the
/// owner opts in through config; later usage phases extend this same section.
#[derive(Debug, Clone, Deserialize)]
pub struct UsageConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_usage_poll_interval_secs")]
    pub poll_interval_secs: u64,
    #[serde(default = "default_usage_scan_interval_secs")]
    pub scan_interval_secs: u64,
    #[serde(default = "default_usage_premium_cap_ratio")]
    pub premium_cap_ratio: f64,
    #[serde(default = "default_usage_db_path")]
    pub db_path: String,
    #[serde(default)]
    pub accounts: Vec<UsageAccountConfig>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct UsageAccountConfig {
    pub key: String,
    pub label: String,
}

impl Default for UsageConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            poll_interval_secs: default_usage_poll_interval_secs(),
            scan_interval_secs: default_usage_scan_interval_secs(),
            premium_cap_ratio: default_usage_premium_cap_ratio(),
            db_path: default_usage_db_path(),
            accounts: Vec::new(),
        }
    }
}

fn default_usage_poll_interval_secs() -> u64 {
    30
}

fn default_usage_scan_interval_secs() -> u64 {
    60
}

fn default_usage_premium_cap_ratio() -> f64 {
    0.5
}

fn default_usage_db_path() -> String {
    "~/.local/share/claude-sessions/usage.db".to_owned()
}

#[derive(Debug, Clone, Deserialize)]
pub struct CodexRolloutConfig {
    #[serde(
        default = "default_true",
        deserialize_with = "deserialize_rollout_bool"
    )]
    pub enable_durable_events: bool,
    #[serde(
        default = "default_true",
        deserialize_with = "deserialize_rollout_bool"
    )]
    pub enable_structured_requests: bool,
    #[serde(
        default = "default_true",
        deserialize_with = "deserialize_rollout_bool"
    )]
    pub enable_observability_projection: bool,
    #[serde(
        default = "default_true",
        deserialize_with = "deserialize_rollout_bool"
    )]
    pub enable_codex_tui: bool,
}

impl Default for CodexRolloutConfig {
    fn default() -> Self {
        Self {
            enable_durable_events: true,
            enable_structured_requests: true,
            enable_observability_projection: true,
            enable_codex_tui: true,
        }
    }
}

fn deserialize_rollout_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = YamlValue::deserialize(deserializer)?;
    Ok(coerce_rollout_flag(Some(&value), true))
}

fn coerce_rollout_flag(value: Option<&YamlValue>, default: bool) -> bool {
    match value {
        None | Some(YamlValue::Null) => default,
        Some(YamlValue::Bool(value)) => *value,
        Some(YamlValue::Number(value)) => value
            .as_i64()
            .map(|value| value != 0)
            .or_else(|| value.as_u64().map(|value| value != 0))
            .or_else(|| value.as_f64().map(|value| value != 0.0))
            .unwrap_or(default),
        Some(YamlValue::String(value)) => match value.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => default,
        },
        Some(_) => default,
    }
}

#[derive(Debug, Clone)]
pub struct CodexEventsConfig {
    pub db_path: String,
}

impl Default for CodexEventsConfig {
    fn default() -> Self {
        Self {
            db_path: default_codex_events_db_path(),
        }
    }
}

fn default_codex_events_db_path() -> String {
    "~/.local/share/claude-sessions/codex_events.db".to_owned()
}

#[derive(Debug, Clone)]
pub struct CodexRequestsConfig {
    pub db_path: String,
}

impl Default for CodexRequestsConfig {
    fn default() -> Self {
        Self {
            db_path: default_codex_requests_db_path(),
        }
    }
}

fn default_codex_requests_db_path() -> String {
    "~/.local/share/claude-sessions/codex_requests.db".to_owned()
}

#[derive(Debug, Clone)]
pub struct CodexObservabilityConfig {
    pub db_path: String,
}

impl Default for CodexObservabilityConfig {
    fn default() -> Self {
        Self {
            db_path: default_codex_observability_db_path(),
        }
    }
}

fn default_codex_observability_db_path() -> String {
    "~/.local/share/claude-sessions/codex_observability.db".to_owned()
}

#[derive(Debug, Clone, Deserialize)]
pub struct QueueRunnerConfig {
    #[serde(default)]
    pub near_idle: QueueNearIdleConfig,
    #[serde(default = "default_quiet_minutes")]
    pub quiet_minutes: u64,
    #[serde(default = "default_quiet_alert_repeat_minutes")]
    pub quiet_alert_repeat_minutes: u64,
    #[serde(default = "default_queue_runner_state_dir")]
    pub state_dir: String,
    #[serde(default = "default_queue_runner_cancel_grace_seconds")]
    pub cancel_grace_seconds: u64,
    #[serde(default = "default_queue_runner_max_running_jobs")]
    pub max_running_jobs: i64,
    #[serde(default = "default_queue_runner_perf_cooldown_seconds")]
    pub perf_cooldown_seconds: i64,
    #[serde(default)]
    pub memory: QueueRunnerMemoryConfig,
    #[serde(default)]
    pub processes: QueueRunnerProcessesConfig,
    #[serde(default)]
    pub types: QueueRunnerTypesConfig,
    #[serde(skip)]
    pub configured: bool,
}

/// Sample-based release of job-count capacity; resource guards stay in force.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct QueueNearIdleConfig {
    pub enabled: bool,
    pub minutes: u64,
    pub cpu_percent: f64,
    pub gpu_percent: f64,
    pub memory_gib: f64,
    pub wake_minutes: u64,
    pub wake_cpu_percent: f64,
    pub wake_gpu_percent: f64,
    pub wake_memory_gib: f64,
}

impl Default for QueueNearIdleConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            minutes: 30,
            cpu_percent: 50.0,
            gpu_percent: 10.0,
            memory_gib: 5.0,
            wake_minutes: 5,
            wake_cpu_percent: 100.0,
            wake_gpu_percent: 20.0,
            wake_memory_gib: 10.0,
        }
    }
}

impl QueueNearIdleConfig {
    fn validate(&self) -> Result<()> {
        if self.wake_minutes < 1 || self.minutes < self.wake_minutes {
            bail!("queue_runner.near_idle.minutes must be >= wake_minutes >= 1");
        }
        for (key, entry, wake) in [
            ("cpu_percent", self.cpu_percent, self.wake_cpu_percent),
            ("gpu_percent", self.gpu_percent, self.wake_gpu_percent),
            ("memory_gib", self.memory_gib, self.wake_memory_gib),
        ] {
            if !entry.is_finite() || !wake.is_finite() || entry < 0.0 || entry >= wake {
                bail!("queue_runner.near_idle.{key} must be finite, non-negative and below wake_{key}");
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct QueueRunnerTypesConfig {
    #[serde(
        default = "default_queue_runner_tests_config",
        deserialize_with = "deserialize_queue_runner_tests_config"
    )]
    pub tests: QueueRunnerTypeConfig,
    #[serde(
        default = "default_queue_runner_perf_config",
        deserialize_with = "deserialize_queue_runner_perf_config"
    )]
    pub perf: QueueRunnerTypeConfig,
    #[serde(
        default = "default_queue_runner_background_config",
        deserialize_with = "deserialize_queue_runner_background_config"
    )]
    pub background: QueueRunnerTypeConfig,
    #[serde(default, deserialize_with = "deserialize_queue_runner_service_config")]
    pub service: Option<QueueRunnerTypeConfig>,
}

impl Default for QueueRunnerTypesConfig {
    fn default() -> Self {
        Self {
            tests: default_queue_runner_tests_config(),
            perf: default_queue_runner_perf_config(),
            background: default_queue_runner_background_config(),
            service: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct QueueRunnerTypeConfig {
    pub max_concurrent: usize,
    pub default_timeout_seconds: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct QueueRunnerMemoryConfig {
    #[serde(default = "default_queue_runner_memory_min_free_bytes")]
    pub min_free_bytes: i64,
    #[serde(default = "default_queue_runner_memory_retry_interval_seconds")]
    pub retry_interval_seconds: u64,
    /// Memory one process an agent runs from its own shell may use before sm
    /// kills it and tells the agent to use the queue (#2137). 0 disables.
    #[serde(default = "default_agent_process_max_bytes")]
    pub agent_process_max_bytes: i64,
    /// Executable names that limit never applies to, besides agent harnesses.
    #[serde(default)]
    pub agent_process_exempt_commands: Vec<String>,
    /// Executable names never shown as an idle agent's background jobs
    /// (sm#2412), besides the built-in helpers.
    #[serde(default)]
    pub background_ignore_commands: Vec<String>,
}

fn default_agent_process_max_bytes() -> i64 {
    1024 * 1024 * 1024
}

impl Default for QueueRunnerMemoryConfig {
    fn default() -> Self {
        Self {
            min_free_bytes: default_queue_runner_memory_min_free_bytes(),
            retry_interval_seconds: default_queue_runner_memory_retry_interval_seconds(),
            agent_process_max_bytes: default_agent_process_max_bytes(),
            agent_process_exempt_commands: Vec::new(),
            background_ignore_commands: Vec::new(),
        }
    }
}

/// Process-slot protection for queue jobs (#1516). 0 disables either guard.
#[derive(Debug, Clone, Deserialize)]
pub struct QueueRunnerProcessesConfig {
    /// Process slots below the user's ceiling that queue jobs can never take,
    /// so agents and sm-server can still start processes when a job runs away.
    #[serde(default = "default_queue_runner_processes_reserve")]
    pub reserve: i64,
    /// Processes one job's process group may hold before the queue stops it.
    #[serde(default = "default_queue_runner_processes_job_max")]
    pub job_max: i64,
}

impl Default for QueueRunnerProcessesConfig {
    fn default() -> Self {
        Self {
            reserve: default_queue_runner_processes_reserve(),
            job_max: default_queue_runner_processes_job_max(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct QueueRunnerTypeConfigOverrides {
    max_concurrent: Option<usize>,
    default_timeout_seconds: Option<i64>,
}

fn deserialize_queue_runner_type_config<'de, D>(
    deserializer: D,
    defaults: QueueRunnerTypeConfig,
) -> Result<QueueRunnerTypeConfig, D::Error>
where
    D: Deserializer<'de>,
{
    let overrides = QueueRunnerTypeConfigOverrides::deserialize(deserializer)?;
    Ok(QueueRunnerTypeConfig {
        max_concurrent: overrides.max_concurrent.unwrap_or(defaults.max_concurrent),
        default_timeout_seconds: overrides
            .default_timeout_seconds
            .unwrap_or(defaults.default_timeout_seconds),
    })
}

fn deserialize_queue_runner_tests_config<'de, D>(
    deserializer: D,
) -> Result<QueueRunnerTypeConfig, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_queue_runner_type_config(deserializer, default_queue_runner_tests_config())
}

fn deserialize_queue_runner_perf_config<'de, D>(
    deserializer: D,
) -> Result<QueueRunnerTypeConfig, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_queue_runner_type_config(deserializer, default_queue_runner_perf_config())
}

fn deserialize_queue_runner_background_config<'de, D>(
    deserializer: D,
) -> Result<QueueRunnerTypeConfig, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_queue_runner_type_config(deserializer, default_queue_runner_background_config())
}

fn deserialize_queue_runner_service_config<'de, D>(
    deserializer: D,
) -> Result<Option<QueueRunnerTypeConfig>, D::Error>
where
    D: Deserializer<'de>,
{
    let overrides = Option::<QueueRunnerTypeConfigOverrides>::deserialize(deserializer)?;
    Ok(overrides.map(|overrides| QueueRunnerTypeConfig {
        max_concurrent: overrides
            .max_concurrent
            .unwrap_or(default_queue_runner_service_config().max_concurrent),
        default_timeout_seconds: overrides
            .default_timeout_seconds
            .unwrap_or(default_queue_runner_service_config().default_timeout_seconds),
    }))
}

fn default_quiet_minutes() -> u64 {
    10
}
fn default_quiet_alert_repeat_minutes() -> u64 {
    120
}

impl Default for QueueRunnerConfig {
    fn default() -> Self {
        Self {
            near_idle: QueueNearIdleConfig::default(),
            state_dir: default_queue_runner_state_dir(),
            quiet_minutes: default_quiet_minutes(),
            quiet_alert_repeat_minutes: default_quiet_alert_repeat_minutes(),
            cancel_grace_seconds: default_queue_runner_cancel_grace_seconds(),
            max_running_jobs: default_queue_runner_max_running_jobs(),
            perf_cooldown_seconds: default_queue_runner_perf_cooldown_seconds(),
            memory: QueueRunnerMemoryConfig::default(),
            processes: QueueRunnerProcessesConfig::default(),
            types: QueueRunnerTypesConfig::default(),
            configured: false,
        }
    }
}

fn default_queue_runner_state_dir() -> String {
    "~/.local/share/claude-sessions/queue-runner".to_owned()
}

fn default_queue_runner_cancel_grace_seconds() -> u64 {
    10
}

fn default_queue_runner_max_running_jobs() -> i64 {
    2
}

fn default_queue_runner_perf_cooldown_seconds() -> i64 {
    30
}

fn default_queue_runner_memory_min_free_bytes() -> i64 {
    8 * 1024 * 1024 * 1024
}

fn default_queue_runner_processes_reserve() -> i64 {
    1024
}

fn default_queue_runner_processes_job_max() -> i64 {
    2048
}

fn default_queue_runner_memory_retry_interval_seconds() -> u64 {
    10
}

fn default_queue_runner_tests_config() -> QueueRunnerTypeConfig {
    QueueRunnerTypeConfig {
        max_concurrent: 2,
        default_timeout_seconds: 900,
    }
}

fn default_queue_runner_perf_config() -> QueueRunnerTypeConfig {
    QueueRunnerTypeConfig {
        max_concurrent: 1,
        default_timeout_seconds: 2700,
    }
}

fn default_queue_runner_background_config() -> QueueRunnerTypeConfig {
    QueueRunnerTypeConfig {
        max_concurrent: 2,
        default_timeout_seconds: 3600,
    }
}

fn default_queue_runner_service_config() -> QueueRunnerTypeConfig {
    QueueRunnerTypeConfig {
        max_concurrent: 1,
        default_timeout_seconds: 86400,
    }
}

fn queue_runner_config_for_state_file(state_file: &str) -> QueueRunnerConfig {
    if state_file == default_state_file() {
        return QueueRunnerConfig::default();
    }
    QueueRunnerConfig {
        near_idle: QueueNearIdleConfig::default(),
        state_dir: queue_runner_state_dir_for_state_file(state_file)
            .to_string_lossy()
            .into_owned(),
        cancel_grace_seconds: default_queue_runner_cancel_grace_seconds(),
        quiet_minutes: default_quiet_minutes(),
        quiet_alert_repeat_minutes: default_quiet_alert_repeat_minutes(),
        max_running_jobs: default_queue_runner_max_running_jobs(),
        perf_cooldown_seconds: default_queue_runner_perf_cooldown_seconds(),
        memory: QueueRunnerMemoryConfig::default(),
        processes: QueueRunnerProcessesConfig::default(),
        types: QueueRunnerTypesConfig::default(),
        configured: false,
    }
}

fn queue_runner_state_dir_for_state_file(state_file: &str) -> PathBuf {
    let state_file = Path::new(state_file);
    let parent = state_file.parent().unwrap_or_else(|| Path::new("."));
    parent.join("queue-runner")
}

fn codex_observability_config_for_state_file(state_file: &str) -> CodexObservabilityConfig {
    if state_file == default_state_file() {
        return CodexObservabilityConfig::default();
    }
    let state_file = Path::new(state_file);
    let parent = state_file.parent().unwrap_or_else(|| Path::new("."));
    CodexObservabilityConfig {
        db_path: parent
            .join("codex_observability.db")
            .to_string_lossy()
            .into_owned(),
    }
}

fn codex_events_config_for_state_file(state_file: &str) -> CodexEventsConfig {
    if state_file == default_state_file() {
        return CodexEventsConfig::default();
    }
    let state_file = Path::new(state_file);
    let parent = state_file.parent().unwrap_or_else(|| Path::new("."));
    CodexEventsConfig {
        db_path: parent
            .join("codex_events.db")
            .to_string_lossy()
            .into_owned(),
    }
}

fn codex_requests_config_for_state_file(state_file: &str) -> CodexRequestsConfig {
    if state_file == default_state_file() {
        return CodexRequestsConfig::default();
    }
    let state_file = Path::new(state_file);
    let parent = state_file.parent().unwrap_or_else(|| Path::new("."));
    CodexRequestsConfig {
        db_path: parent
            .join("codex_requests.db")
            .to_string_lossy()
            .into_owned(),
    }
}

/// `work_claims`: ticket and PR claims (sm#1452).
#[derive(Debug, Clone, Deserialize)]
pub struct WorkClaimsConfig {
    /// Seconds between GitHub syncs of tracked tickets and PRs; at least 60.
    #[serde(default = "default_work_claims_sync_interval_seconds")]
    pub sync_interval_seconds: u64,
    /// Check C: minutes idle, waiting on nothing, before an agent holding
    /// open work is told so; also the re-arm gap. At least 1.
    #[serde(default = "default_work_claims_idle_nudge_minutes")]
    pub idle_nudge_minutes: u64,
    /// Where `sm ticket --setup-worktree` creates worktrees.
    #[serde(default = "default_work_claims_worktree_root")]
    pub worktree_root: String,
    /// Worktree name prefix per `owner/name`; the repo name when absent.
    #[serde(default)]
    pub worktree_prefixes: BTreeMap<String, String>,
}

impl Default for WorkClaimsConfig {
    fn default() -> Self {
        Self {
            sync_interval_seconds: default_work_claims_sync_interval_seconds(),
            idle_nudge_minutes: default_work_claims_idle_nudge_minutes(),
            worktree_root: default_work_claims_worktree_root(),
            worktree_prefixes: BTreeMap::new(),
        }
    }
}

impl WorkClaimsConfig {
    pub fn sync_interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.sync_interval_seconds.max(60))
    }

    pub fn idle_nudge(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.idle_nudge_minutes.max(1) * 60)
    }

    /// The worktree name prefix for `repo` (`owner/name`, any case).
    pub fn worktree_prefix(&self, repo: &str) -> String {
        self.worktree_prefixes
            .iter()
            .find(|(key, _)| key.trim().eq_ignore_ascii_case(repo.trim()))
            .map(|(_, prefix)| prefix.trim().to_owned())
            .filter(|prefix| !prefix.is_empty())
            .unwrap_or_else(|| repo.rsplit('/').next().unwrap_or(repo).to_owned())
    }

    /// `worktree_root` with `~` expanded.
    pub fn worktree_root_path(&self) -> PathBuf {
        expand_home_for_path_match(self.worktree_root.trim())
    }
}

fn default_work_claims_worktree_root() -> String {
    "~/worktrees".to_owned()
}

fn default_work_claims_sync_interval_seconds() -> u64 {
    300
}

fn default_work_claims_idle_nudge_minutes() -> u64 {
    30
}

/// `board`: ticket order, lanes and states (sm#1665).
#[derive(Debug, Clone, Deserialize)]
pub struct BoardConfig {
    /// Repos the board reads besides those of its lanes (`owner/name`). A
    /// loaded config without the key reads the owner's two repos; a bare
    /// `AppConfig::default()` (tests) reads none, so nothing calls GitHub.
    #[serde(default = "default_board_repos")]
    pub repos: Vec<String>,
    /// Seconds between GitHub reads; at least 30.
    #[serde(default = "default_board_sync_interval_seconds")]
    pub sync_interval_seconds: u64,
    /// Where Start runs a new agent, per `owner/name`.
    #[serde(default)]
    pub checkouts: BTreeMap<String, String>,
    /// Minutes a live holder idles, with nothing running or waited on,
    /// before its ticket's clock turns stalled (sm#1710, D7).
    #[serde(default = "default_board_stall_minutes")]
    pub stall_minutes: u32,
}

impl Default for BoardConfig {
    fn default() -> Self {
        Self {
            repos: Vec::new(),
            sync_interval_seconds: default_board_sync_interval_seconds(),
            checkouts: BTreeMap::new(),
            stall_minutes: default_board_stall_minutes(),
        }
    }
}

impl BoardConfig {
    /// `board` absent from a loaded config file.
    fn loaded_default() -> Self {
        Self {
            repos: default_board_repos(),
            ..Self::default()
        }
    }

    pub fn sync_interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.sync_interval_seconds.max(30))
    }

    pub fn stall(&self) -> time::Duration {
        time::Duration::minutes(i64::from(self.stall_minutes))
    }
}

fn default_board_repos() -> Vec<String> {
    vec![
        "rajeshgoli/session-manager".to_owned(),
        "rajeshgoli/fractal-algo-rust".to_owned(),
    ]
}

fn default_board_sync_interval_seconds() -> u64 {
    60
}

fn default_board_stall_minutes() -> u32 {
    15
}

/// `web_watch`: the browser watch at `/` and `/watch` (sm#1452).
#[derive(Debug, Clone, Deserialize)]
pub struct WebWatchConfig {
    /// Seconds between the page's refreshes of `/watch/state`; at least 2.
    #[serde(default = "default_web_watch_refresh_seconds")]
    pub refresh_seconds: u64,
    /// Minutes before a pending job or review moves into the attention group.
    #[serde(default = "default_web_watch_waiting_long_minutes")]
    pub waiting_long_minutes: u32,
}

impl Default for WebWatchConfig {
    fn default() -> Self {
        Self {
            refresh_seconds: default_web_watch_refresh_seconds(),
            waiting_long_minutes: default_web_watch_waiting_long_minutes(),
        }
    }
}

impl WebWatchConfig {
    pub fn refresh_seconds(&self) -> u64 {
        self.refresh_seconds.max(2)
    }
}

fn default_web_watch_refresh_seconds() -> u64 {
    3
}

fn default_web_watch_waiting_long_minutes() -> u32 {
    30
}

/// `utilization`: the host and queue-job sampler behind the Queue page's
/// "Held back?" card and the Mac usage charts (sm#1609).
#[derive(Debug, Clone, Deserialize)]
pub struct UtilizationConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_utilization_db_path")]
    pub db_path: String,
    /// Seconds between samples, 1-60.
    #[serde(default = "default_utilization_sample_interval_seconds")]
    pub sample_interval_seconds: u64,
    /// Days of samples kept, 1-3650.
    #[serde(default = "default_utilization_retention_days")]
    pub retention_days: i64,
}

impl Default for UtilizationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            db_path: default_utilization_db_path(),
            sample_interval_seconds: default_utilization_sample_interval_seconds(),
            retention_days: default_utilization_retention_days(),
        }
    }
}

impl UtilizationConfig {
    fn validate(&self) -> Result<()> {
        if !(1..=60).contains(&self.sample_interval_seconds) {
            bail!("utilization.sample_interval_seconds must be between 1 and 60");
        }
        if !(1..=3650).contains(&self.retention_days) {
            bail!("utilization.retention_days must be between 1 and 3650");
        }
        Ok(())
    }
}

fn default_utilization_db_path() -> String {
    "~/.local/share/claude-sessions/utilization.db".to_owned()
}

fn default_utilization_sample_interval_seconds() -> u64 {
    5
}

fn default_utilization_retention_days() -> i64 {
    90
}

/// `activity`: turns and tool spans read from agent transcripts (sm#1676).
#[derive(Debug, Clone, Deserialize)]
pub struct ActivityConfig {
    #[serde(default = "default_activity_db_path")]
    pub db_path: String,
}

impl Default for ActivityConfig {
    fn default() -> Self {
        Self {
            db_path: default_activity_db_path(),
        }
    }
}

fn default_activity_db_path() -> String {
    "~/.local/share/claude-sessions/activity.db".to_owned()
}

/// `push`: owner follows and phone notifications (sm#1569).
#[derive(Debug, Clone, Deserialize)]
pub struct PushConfig {
    /// Follows and push tokens.
    #[serde(default = "default_push_db_path")]
    pub db_path: String,
    #[serde(default)]
    pub fcm: FcmConfig,
}

impl Default for PushConfig {
    fn default() -> Self {
        Self {
            db_path: default_push_db_path(),
            fcm: FcmConfig::default(),
        }
    }
}

/// Firebase Cloud Messaging sender credentials. Push is off without them;
/// follows then notify by email.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct FcmConfig {
    /// Google service account key JSON allowed to send FCM messages.
    #[serde(default)]
    pub service_account_path: Option<String>,
}

fn default_push_db_path() -> String {
    "~/.local/share/claude-sessions/owner_push.db".to_owned()
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RustShadowConfig {
    #[serde(default)]
    pub secret: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RustCoreConfig {
    #[serde(default)]
    pub fixture_writes_enabled: bool,
    #[serde(default)]
    pub runtime_enabled: bool,
    #[serde(default)]
    pub log_dir: Option<String>,
    #[serde(default)]
    pub tmux_socket_name: Option<String>,
    #[serde(default)]
    pub tmux_native_scrollback: Option<bool>,
    #[serde(default)]
    pub tmux_history_limit: Option<u64>,
    #[serde(default)]
    pub runtime_command: Option<String>,
    #[serde(default)]
    pub runtime_prompt_mode: Option<String>,
    #[serde(default)]
    pub runtime_start_settle_ms: Option<u64>,
    #[serde(default)]
    pub runtime_initial_brief_ready_timeout_ms: Option<u64>,
    #[serde(default)]
    pub runtime_initial_brief_ack_timeout_ms: Option<u64>,
    #[serde(default)]
    pub send_keys_settle_ms: Option<f64>,
    #[serde(default)]
    pub send_keys_settle_max_ms: Option<f64>,
    #[serde(default)]
    pub send_keys_settle_per_ki_ms: Option<f64>,
    #[serde(default)]
    pub send_keys_settle_per_extra_line_ms: Option<f64>,
    #[serde(default)]
    pub send_keys_max_chunk_chars: Option<usize>,
    #[serde(default)]
    pub send_keys_chunk_gap_ms: Option<f64>,
}

#[derive(Debug, Default, Deserialize)]
struct RawConfig {
    #[serde(default)]
    managed_artifacts: crate::managed_artifacts::config::ManagedArtifactsConfig,
    #[serde(default)]
    paths: RawPathsConfig,
    #[serde(default)]
    humans: YamlValue,
    #[serde(default)]
    email: EmailConfig,
    #[serde(default)]
    auth: RawAuthConfig,
    #[serde(default)]
    external_access: ExternalAccessConfig,
    #[serde(default)]
    cloudflare_access: CloudflareAccessConfig,
    #[serde(default)]
    partner_access_audiences: Vec<String>,
    #[serde(default)]
    public_edge: PublicEdgeConfig,
    #[serde(default)]
    android_app_links: AndroidAppLinksConfig,
    #[serde(default)]
    mobile_terminal: MobileTerminalConfig,
    #[serde(default)]
    terminal_direct: TerminalDirectConfig,
    #[serde(default)]
    terminal_limits: crate::plain_terminals::Limits,
    #[serde(default)]
    bug_reports: RawBugReportsConfig,
    #[serde(default)]
    tmux: TmuxConfig,
    #[serde(default)]
    sm_send: SmSendConfig,
    #[serde(default)]
    tool_logging: ToolLoggingConfig,
    #[serde(default)]
    context_monitor: ContextMonitorConfig,
    #[serde(default)]
    usage: UsageConfig,
    #[serde(default)]
    codex_rollout: CodexRolloutConfig,
    #[serde(default)]
    codex_requests: Option<RawCodexRequestsConfig>,
    #[serde(default)]
    codex_events: Option<RawCodexEventsConfig>,
    #[serde(default)]
    codex_observability: Option<RawCodexObservabilityConfig>,
    #[serde(default)]
    claude: RawProviderLaunchConfig,
    #[serde(default)]
    codex: RawCodexConfig,
    #[serde(default)]
    codex_review: Option<YamlValue>,
    #[serde(default)]
    codex_fork: RawCodexForkLaunchConfig,
    #[serde(default)]
    agy: AgyLaunchConfig,
    #[serde(default)]
    nodes: YamlValue,
    #[serde(default)]
    queue_runner: Option<QueueRunnerConfig>,
    #[serde(default)]
    timeouts: RawTimeoutsConfig,
    #[serde(default)]
    rust_shadow: RustShadowConfig,
    #[serde(default)]
    rust_core: RustCoreConfig,
    #[serde(default)]
    work_claims: WorkClaimsConfig,
    #[serde(default = "BoardConfig::loaded_default")]
    board: BoardConfig,
    #[serde(default)]
    web_watch: WebWatchConfig,
    #[serde(default)]
    push: PushConfig,
    #[serde(default)]
    utilization: UtilizationConfig,
    #[serde(default)]
    local_host: crate::local_model::LocalHostConfig,
    #[serde(default)]
    local_judge: crate::local_judge::LocalJudgeConfig,
    #[serde(default)]
    opencode: crate::opencode::OpencodeConfig,
    #[serde(default)]
    activity: ActivityConfig,
    #[serde(default)]
    owner_name: Option<String>,
}

impl From<RawConfig> for AppConfig {
    fn from(raw: RawConfig) -> Self {
        let mut rust_core = raw.rust_core;
        let paths = raw.paths;
        let queue_runner = raw
            .queue_runner
            .map(|mut config| {
                config.configured = true;
                config
            })
            .unwrap_or_else(|| queue_runner_config_for_state_file(&paths.state_file));
        let codex_observability =
            codex_observability_config(raw.codex_observability, &paths.state_file);
        let codex_requests = codex_requests_config(raw.codex_requests, &paths.state_file);
        let codex_events = codex_events_config(raw.codex_events, &paths.state_file);
        let claude = provider_launch_config(
            raw.claude,
            "claude",
            Some("sonnet"),
            vec!["--permission-mode".to_owned(), "auto".to_owned()],
            None,
        );
        if raw.codex_review.is_some() || raw.codex.review.is_some() {
            static LEGACY_REVIEW_WARNING: OnceLock<()> = OnceLock::new();
            LEGACY_REVIEW_WARNING.get_or_init(|| {
                eprintln!("config: [codex_review] is no longer used and is ignored");
            });
        }
        let codex = provider_launch_config(
            raw.codex.provider,
            "codex",
            None,
            vec!["--approve-for-me".to_owned()],
            Some("~/.codex/session_index.jsonl"),
        );
        let codex_fork = codex_fork_launch_config(raw.codex_fork, &codex);
        if trimmed(&rust_core.tmux_socket_name).is_none() {
            rust_core.tmux_socket_name = trimmed(&raw.tmux.socket_name);
        }
        if rust_core.tmux_native_scrollback.is_none() {
            rust_core.tmux_native_scrollback = Some(raw.tmux.native_scrollback);
        }
        if rust_core.tmux_history_limit.is_none() {
            rust_core.tmux_history_limit = raw.tmux.history_limit.filter(|value| *value > 0);
        }
        let tmux_timeouts = raw.timeouts.tmux;
        if rust_core.send_keys_settle_ms.is_none() {
            rust_core.send_keys_settle_ms =
                seconds_to_millis(tmux_timeouts.send_keys_settle_seconds);
        }
        if rust_core.send_keys_settle_max_ms.is_none() {
            rust_core.send_keys_settle_max_ms =
                seconds_to_millis(tmux_timeouts.send_keys_settle_max_seconds);
        }
        if rust_core.send_keys_settle_per_ki_ms.is_none() {
            rust_core.send_keys_settle_per_ki_ms =
                seconds_to_millis(tmux_timeouts.send_keys_settle_per_ki_chars);
        }
        if rust_core.send_keys_settle_per_extra_line_ms.is_none() {
            rust_core.send_keys_settle_per_extra_line_ms =
                seconds_to_millis(tmux_timeouts.send_keys_settle_per_extra_line);
        }
        if rust_core.send_keys_max_chunk_chars.is_none() {
            rust_core.send_keys_max_chunk_chars = tmux_timeouts.send_keys_max_chunk_chars;
        }
        if rust_core.send_keys_chunk_gap_ms.is_none() {
            rust_core.send_keys_chunk_gap_ms =
                seconds_to_millis(tmux_timeouts.send_keys_chunk_gap_seconds);
        }
        Self {
            paths: PathsConfig {
                state_file: paths.state_file,
                notes_db: paths.notes_db,
            },
            human_recipient_reserved_names: human_reserved_names_from_yaml(&raw.humans),
            email: raw.email,
            mobile_analytics: MobileAnalyticsConfig {
                message_queue_db: paths.message_queue_db,
                server_log_file: paths.server_log_file,
            },
            app_artifacts: AppArtifactsConfig {
                root_dir: paths.app_artifacts_dir,
            },
            managed_artifacts: raw.managed_artifacts,
            bug_reports: BugReportsConfig {
                db_path: paths.bug_reports_db,
                max_reports: raw.bug_reports.max_reports,
                repo: raw.bug_reports.repo,
            },
            google_auth: raw.auth.google,
            external_access: raw.external_access,
            cloudflare_access: raw.cloudflare_access,
            partner_access_audiences: raw.partner_access_audiences,
            public_edge: raw.public_edge,
            android_app_links: raw.android_app_links,
            mobile_terminal: raw.mobile_terminal,
            terminal_direct: raw.terminal_direct,
            terminal_limits: raw.terminal_limits.clamped(),
            tmux: raw.tmux,
            sm_send: raw.sm_send,
            tool_logging: raw.tool_logging,
            context_monitor: raw.context_monitor,
            usage: raw.usage,
            codex_rollout: raw.codex_rollout,
            codex_requests,
            codex_events,
            codex_observability,
            claude,
            codex,
            codex_fork,
            agy: raw.agy,
            nodes: nodes_config_from_yaml(raw.nodes),
            queue_runner,
            rust_shadow: raw.rust_shadow,
            rust_core,
            work_claims: raw.work_claims,
            board: raw.board,
            web_watch: raw.web_watch,
            push: raw.push,
            utilization: raw.utilization,
            local_host: raw.local_host,
            local_judge: raw.local_judge,
            opencode: raw.opencode,
            activity: raw.activity,
            owner_name: normalize_owner_name(raw.owner_name.as_deref())
                .unwrap_or_else(|_| DEFAULT_OWNER_NAME.to_owned()),
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawPathsConfig {
    #[serde(default = "default_state_file")]
    state_file: String,
    #[serde(default = "default_notes_db_path")]
    notes_db: String,
    #[serde(default = "default_message_queue_db_path")]
    message_queue_db: String,
    #[serde(default = "default_server_log_file")]
    server_log_file: String,
    #[serde(default = "default_app_artifacts_dir")]
    app_artifacts_dir: String,
    #[serde(default = "default_bug_reports_db_path")]
    bug_reports_db: String,
}

impl Default for RawPathsConfig {
    fn default() -> Self {
        Self {
            state_file: default_state_file(),
            notes_db: default_notes_db_path(),
            message_queue_db: default_message_queue_db_path(),
            server_log_file: default_server_log_file(),
            app_artifacts_dir: default_app_artifacts_dir(),
            bug_reports_db: default_bug_reports_db_path(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawBugReportsConfig {
    #[serde(default = "default_bug_reports_max_reports")]
    max_reports: usize,
    #[serde(default = "default_bug_reports_repo")]
    repo: String,
}

impl Default for RawBugReportsConfig {
    fn default() -> Self {
        Self {
            max_reports: default_bug_reports_max_reports(),
            repo: default_bug_reports_repo(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct RawAuthConfig {
    #[serde(default)]
    google: GoogleAuthConfig,
}

#[derive(Debug, Default, Clone, Deserialize)]
struct RawProviderLaunchConfig {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Option<Vec<String>>,
    #[serde(default)]
    default_model: Option<String>,
    #[serde(default)]
    session_index_path: Option<String>,
    #[serde(default)]
    transcript_root: Option<String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
struct RawCodexConfig {
    #[serde(flatten)]
    provider: RawProviderLaunchConfig,
    #[serde(default)]
    review: Option<YamlValue>,
}

#[derive(Debug, Default, Clone, Deserialize)]
struct RawCodexForkLaunchConfig {
    #[serde(flatten)]
    provider: RawProviderLaunchConfig,
    #[serde(default)]
    event_schema_version: Option<u32>,
    #[serde(default)]
    control_tmux_fallback_enabled: Option<YamlValue>,
    #[serde(default)]
    create_startup_timeout_seconds: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
struct RawCodexObservabilityConfig {
    #[serde(default)]
    db_path: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RawCodexEventsConfig {
    #[serde(default)]
    db_path: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RawCodexRequestsConfig {
    #[serde(default)]
    db_path: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RawTimeoutsConfig {
    #[serde(default)]
    tmux: RawTmuxTimeoutsConfig,
}

#[derive(Debug, Default, Deserialize)]
struct RawTmuxTimeoutsConfig {
    #[serde(default)]
    send_keys_settle_seconds: Option<f64>,
    #[serde(default)]
    send_keys_settle_max_seconds: Option<f64>,
    #[serde(default)]
    send_keys_settle_per_ki_chars: Option<f64>,
    #[serde(default)]
    send_keys_settle_per_extra_line: Option<f64>,
    #[serde(default)]
    send_keys_max_chunk_chars: Option<usize>,
    #[serde(default)]
    send_keys_chunk_gap_seconds: Option<f64>,
}

fn provider_launch_config(
    raw: RawProviderLaunchConfig,
    default_command: &str,
    default_model: Option<&str>,
    default_args: Vec<String>,
    default_session_index_path: Option<&str>,
) -> ProviderLaunchConfig {
    ProviderLaunchConfig::new(
        raw.command
            .as_ref()
            .and_then(|value| trimmed(&Some(value.clone())))
            .unwrap_or_else(|| default_command.to_owned()),
        raw.args
            .unwrap_or(default_args)
            .into_iter()
            .map(|value| value.to_string())
            .collect(),
        raw.default_model
            .as_ref()
            .and_then(|value| trimmed(&Some(value.clone())))
            .or_else(|| default_model.map(ToOwned::to_owned)),
        raw.session_index_path
            .as_ref()
            .and_then(|value| trimmed(&Some(value.clone())))
            .or_else(|| default_session_index_path.map(ToOwned::to_owned)),
        raw.transcript_root
            .as_ref()
            .and_then(|value| trimmed(&Some(value.clone()))),
    )
}

fn codex_fork_launch_config(
    raw: RawCodexForkLaunchConfig,
    codex: &ProviderLaunchConfig,
) -> CodexForkLaunchConfig {
    let command = raw
        .provider
        .command
        .as_ref()
        .and_then(|value| trimmed(&Some(value.clone())))
        .unwrap_or_else(|| codex.command.clone());
    let args = raw.provider.args.unwrap_or_else(|| codex.args.clone());
    let default_model = raw
        .provider
        .default_model
        .as_ref()
        .and_then(|value| trimmed(&Some(value.clone())))
        .or_else(|| codex.default_model.clone());
    CodexForkLaunchConfig {
        command,
        args: codex_fork_managed_args(args),
        default_model,
        event_schema_version: raw.event_schema_version.unwrap_or(2),
        control_tmux_fallback_enabled: coerce_rollout_flag(
            raw.control_tmux_fallback_enabled.as_ref(),
            true,
        ),
        create_startup_timeout_seconds: raw
            .create_startup_timeout_seconds
            .unwrap_or_else(default_codex_fork_create_startup_timeout_seconds),
    }
}

fn default_codex_fork_create_startup_timeout_seconds() -> u64 {
    60
}

fn codex_observability_config(
    raw: Option<RawCodexObservabilityConfig>,
    state_file: &str,
) -> CodexObservabilityConfig {
    let mut config = codex_observability_config_for_state_file(state_file);
    if let Some(raw) = raw {
        if let Some(db_path) = raw.db_path {
            config.db_path = db_path;
        }
    }
    config
}

fn codex_events_config(raw: Option<RawCodexEventsConfig>, state_file: &str) -> CodexEventsConfig {
    let mut config = codex_events_config_for_state_file(state_file);
    if let Some(raw) = raw {
        if let Some(db_path) = raw.db_path {
            config.db_path = db_path;
        }
    }
    config
}

fn codex_requests_config(
    raw: Option<RawCodexRequestsConfig>,
    state_file: &str,
) -> CodexRequestsConfig {
    let mut config = codex_requests_config_for_state_file(state_file);
    if let Some(raw) = raw {
        if let Some(db_path) = raw.db_path {
            config.db_path = db_path;
        }
    }
    config
}

fn codex_fork_managed_args(args: Vec<String>) -> Vec<String> {
    let mut managed_args = args;
    if !managed_args.iter().any(|arg| {
        arg.replace(' ', "")
            .contains("check_for_update_on_startup=false")
    }) {
        managed_args.extend([
            "-c".to_owned(),
            "check_for_update_on_startup=false".to_owned(),
        ]);
    }
    managed_args
}

fn nodes_config_from_yaml(value: YamlValue) -> NodesConfig {
    let mut config = NodesConfig::default();
    let Some(root) = value.as_mapping() else {
        return config;
    };

    if let Some(seconds) = yaml_mapping_get(root, "restore_inventory_cache_seconds")
        .and_then(yaml_f64)
        .filter(|value| value.is_finite())
    {
        config.restore_inventory_cache_seconds = seconds;
    }

    if let Some(registry) = yaml_mapping_get(root, "registry").and_then(YamlValue::as_mapping) {
        for (raw_id, raw_value) in registry {
            let Some(node_id) = yaml_clean_optional(raw_id) else {
                continue;
            };
            let mut node = NodeConfig::new(node_id.clone());
            if let Some(value) = raw_value.as_mapping() {
                node.ssh = yaml_mapping_get(value, "ssh").and_then(yaml_clean_optional);
                node.ssh_proxy_command =
                    yaml_mapping_get(value, "ssh_proxy_command").and_then(yaml_clean_optional);
                node.control_path = yaml_mapping_get(value, "control_path")
                    .and_then(yaml_clean_optional)
                    .map(expand_user_path);
                node.api_url = yaml_mapping_get(value, "api_url").and_then(yaml_clean_optional);
                node.hook_base_url =
                    yaml_mapping_get(value, "hook_base_url").and_then(yaml_clean_optional);
                node.hook_secret =
                    yaml_mapping_get(value, "hook_secret").and_then(yaml_clean_optional);
                node.node_token =
                    yaml_mapping_get(value, "node_token").and_then(yaml_clean_optional);
                node.projects_root =
                    yaml_mapping_get(value, "projects_root").and_then(yaml_clean_optional);
                node.log_dir = yaml_mapping_get(value, "log_dir").and_then(yaml_clean_optional);
            }
            config.registry.insert(node_id, node);
        }
    }

    let requested_default = yaml_mapping_get(root, "default")
        .and_then(yaml_clean_optional)
        .unwrap_or_else(|| PRIMARY_NODE.to_owned());
    config.default_node = if config.registry.contains_key(&requested_default) {
        requested_default
    } else {
        PRIMARY_NODE.to_owned()
    };

    config
}

fn human_reserved_names_from_yaml(value: &YamlValue) -> Vec<String> {
    let Some(root) = value.as_mapping() else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for (raw_name, raw_spec) in root {
        if let Some(name) = yaml_clean_optional(raw_name) {
            names.push(name);
        }
        let Some(spec) = raw_spec.as_mapping() else {
            continue;
        };
        if let Some(aliases) = yaml_mapping_get(spec, "aliases") {
            names.extend(yaml_string_values(aliases));
        }
    }
    dedupe_strings(names)
}

fn yaml_string_values(value: &YamlValue) -> Vec<String> {
    match value {
        YamlValue::Sequence(values) => values.iter().filter_map(yaml_clean_optional).collect(),
        _ => yaml_clean_optional(value).into_iter().collect(),
    }
}

fn dedupe_strings(values: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut result = Vec::new();
    for value in values {
        let value = value.trim();
        if !value.is_empty() && seen.insert(value.to_ascii_lowercase()) {
            result.push(value.to_owned());
        }
    }
    result
}

fn yaml_mapping_get<'a>(mapping: &'a YamlMapping, key: &str) -> Option<&'a YamlValue> {
    mapping.get(YamlValue::String(key.to_owned()))
}

fn yaml_clean_optional(value: &YamlValue) -> Option<String> {
    let text = match value {
        YamlValue::Null => return None,
        YamlValue::Bool(value) => value.to_string(),
        YamlValue::Number(value) => value.to_string(),
        YamlValue::String(value) => value.clone(),
        _ => serde_yaml::to_string(value).ok()?,
    };
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn yaml_f64(value: &YamlValue) -> Option<f64> {
    match value {
        YamlValue::Number(value) => value.as_f64(),
        YamlValue::String(value) => value.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn expand_user_path(value: String) -> String {
    if value == "~" {
        return env::var("HOME").unwrap_or(value);
    }
    if let Some(rest) = value.strip_prefix("~/") {
        if let Ok(home) = env::var("HOME") {
            return format!("{home}/{rest}");
        }
    }
    value
}

pub fn trimmed(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn has_text(value: &Option<String>) -> bool {
    trimmed(value).is_some()
}

fn seconds_to_millis(value: Option<f64>) -> Option<f64> {
    value
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .map(|seconds| seconds * 1000.0)
}

fn load_env_file(path: &Path) -> Result<BTreeMap<String, String>> {
    let content = fs::read_to_string(path)?;
    let mut values = BTreeMap::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        values.insert(key.to_owned(), strip_env_quotes(value.trim()).to_owned());
    }
    Ok(values)
}

fn strip_env_quotes(value: &str) -> &str {
    if value.len() >= 2 {
        let bytes = value.as_bytes();
        if (bytes[0] == b'"' && bytes[value.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[value.len() - 1] == b'\'')
        {
            return &value[1..value.len() - 1];
        }
    }
    value
}

fn apply_local_auth_overrides(config: &mut AppConfig, values: &BTreeMap<String, String>) {
    let public_http_host = env_text(values, "PUBLIC_HTTP_HOST");
    let public_ssh_host = env_text(values, "PUBLIC_SSH_HOST");
    let http_origin_url = env_text(values, "HTTP_ORIGIN_URL");
    let ssh_username = env_text(values, "SSH_USERNAME");
    let ssh_proxy_command = env_text(values, "SSH_PROXY_COMMAND");
    let web_client_id = env_text(values, "GOOGLE_WEB_CLIENT_ID");
    let web_client_secret = env_text(values, "GOOGLE_WEB_CLIENT_SECRET");
    let android_client_id = env_text(values, "GOOGLE_ANDROID_CLIENT_ID");
    let allowlist = parse_allowlist(values.get("ALLOWLIST_EMAIL").map(String::as_str));
    let session_secret = env_text(values, "SESSION_COOKIE_SECRET").or_else(|| {
        derive_session_cookie_secret(public_http_host.as_deref(), web_client_secret.as_deref())
    });

    if let Some(value) = public_http_host.clone() {
        config.google_auth.public_host = Some(value.clone());
        config.google_auth.redirect_uri = Some(format!("https://{value}/auth/google/callback"));
        config.external_access.public_http_host = Some(value);
    }
    if let Some(value) = web_client_id {
        config.google_auth.client_id = Some(value);
    }
    if let Some(value) = android_client_id {
        config.google_auth.android_client_id = Some(value);
    }
    if let Some(value) = web_client_secret {
        config.google_auth.client_secret = Some(value);
    }
    if !allowlist.is_empty() {
        config.google_auth.allowlist_emails = allowlist;
    }
    if let Some(value) = session_secret {
        config.google_auth.session_cookie_secret = Some(value);
    }

    if let Some(value) = public_ssh_host {
        config.external_access.public_ssh_host = Some(value);
    }
    if let Some(value) = http_origin_url {
        config.external_access.http_origin_url = Some(value);
    }
    if let Some(value) = ssh_username {
        config.external_access.ssh_username = Some(value);
    }
    if let Some(value) = ssh_proxy_command {
        config.external_access.ssh_proxy_command = Some(value);
    }

    if has_text(&config.google_auth.public_host)
        && has_text(&config.google_auth.client_id)
        && has_text(&config.google_auth.client_secret)
        && has_text(&config.google_auth.session_cookie_secret)
        && !config.google_auth.allowlist_emails.is_empty()
    {
        config.google_auth.enabled = true;
    }
}

fn env_text(values: &BTreeMap<String, String>, key: &str) -> Option<String> {
    values
        .get(key)
        .map(String::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn parse_allowlist(value: Option<&str>) -> Vec<String> {
    value
        .unwrap_or("")
        .replace(';', ",")
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn derive_session_cookie_secret(
    public_http_host: Option<&str>,
    web_client_secret: Option<&str>,
) -> Option<String> {
    let public_http_host = public_http_host?.trim();
    let web_client_secret = web_client_secret?.trim();
    if web_client_secret.is_empty() {
        return None;
    }
    let digest = Sha256::digest(format!(
        "sm-google-session:{public_http_host}:{web_client_secret}"
    ));
    Some(format!("{digest:x}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn email_bridge_paths_are_resolved_relative_to_main_config() {
        let root = env::temp_dir().join(format!(
            "sm-config-email-path-{}-{}",
            std::process::id(),
            TEST_ISOLATION_INSTANCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        let resolved_root = fs::canonicalize(&root).unwrap();
        let config_path = root.join("config.yaml");
        fs::write(&config_path, "{}\n").unwrap();

        let default_config = AppConfig::load_from_path(&config_path).unwrap();

        assert_eq!(
            Path::new(&default_config.email.bridge_config),
            resolved_root.join("config/email_send.yaml")
        );

        fs::write(
            &config_path,
            "email:\n  bridge_config: secrets/email.yaml\n",
        )
        .unwrap();

        let config = AppConfig::load_from_path(&config_path).unwrap();

        assert_eq!(
            Path::new(&config.email.bridge_config),
            resolved_root.join("secrets/email.yaml")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn email_bridge_path_follows_symlinked_main_config_target() {
        let root = env::temp_dir().join(format!(
            "sm-config-email-symlink-{}-{}",
            std::process::id(),
            TEST_ISOLATION_INSTANCE.fetch_add(1, Ordering::Relaxed)
        ));
        let launcher_root = root.join("launcher");
        let config_root = root.join("config-owner");
        fs::create_dir_all(&launcher_root).unwrap();
        fs::create_dir_all(&config_root).unwrap();
        let resolved_config_root = fs::canonicalize(&config_root).unwrap();
        let target_config = config_root.join("config.yaml");
        fs::write(&target_config, "{}\n").unwrap();
        let linked_config = launcher_root.join("config.yaml");
        std::os::unix::fs::symlink(&target_config, &linked_config).unwrap();

        let config = AppConfig::load_from_path(&linked_config).unwrap();

        assert_eq!(
            Path::new(&config.email.bridge_config),
            resolved_config_root.join("config/email_send.yaml")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn test_isolation_rehomes_all_default_durable_paths() {
        let root = env::temp_dir().join(format!(
            "sm-config-test-isolation-{}-{}",
            std::process::id(),
            TEST_ISOLATION_INSTANCE.fetch_add(1, Ordering::Relaxed)
        ));
        let mut config = AppConfig::default();
        config.isolate_test_paths(&root).unwrap();

        let durable_paths = [
            &config.paths.state_file,
            &config.sm_send.db_path,
            &config.mobile_analytics.message_queue_db,
            &config.mobile_analytics.server_log_file,
            &config.tool_logging.db_path,
            &config.usage.db_path,
            &config.codex_events.db_path,
            &config.codex_requests.db_path,
            &config.codex_observability.db_path,
            &config.queue_runner.state_dir,
            &config.mobile_terminal.device_enrollment_db_path,
            &config.bug_reports.db_path,
            &config.app_artifacts.root_dir,
            &config.utilization.db_path,
            &config.activity.db_path,
            &config.external_access.studio_ssh.assets_dir,
            &config.external_access.studio_ssh.device_keys_file,
            &config
                .external_access
                .studio_ssh
                .legacy_authorized_keys_file,
        ];
        for path in durable_paths {
            assert!(
                Path::new(path).starts_with(&root),
                "expected {path} below {}",
                root.display()
            );
        }
        assert!(Path::new(&config.paths.state_file)
            .with_extension("reparent-apply.lock")
            .starts_with(&root));
        assert_eq!(config.codex.session_index_path, None);

        let first_state_file = config.paths.state_file.clone();
        let mut second_config = AppConfig::default();
        second_config.isolate_test_paths(&root).unwrap();
        assert_ne!(first_state_file, second_config.paths.state_file);

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn test_isolation_retains_safe_fixtures_and_rejects_production_paths() {
        let root = env::temp_dir().join(format!(
            "sm-config-test-isolation-explicit-{}-{}",
            std::process::id(),
            TEST_ISOLATION_INSTANCE.fetch_add(1, Ordering::Relaxed)
        ));
        let safe_state_file = env::temp_dir().join("sm-safe-fixture-sessions.json");
        let safe_codex_index = env::temp_dir().join("sm-safe-fixture-codex-index.jsonl");
        let safe_transcript_root = env::temp_dir().join("sm-safe-fixture-transcripts");
        let mut config = AppConfig::default();
        config.paths.state_file = safe_state_file.display().to_string();
        config.codex.session_index_path = Some(safe_codex_index.display().to_string());
        config.claude.transcript_root = Some(safe_transcript_root.display().to_string());
        config.isolate_test_paths(&root).unwrap();
        assert_eq!(
            config.paths.state_file,
            safe_state_file.display().to_string()
        );
        assert_eq!(
            config.codex.session_index_path.as_deref(),
            Some(safe_codex_index.to_str().unwrap())
        );
        assert_eq!(
            config.claude.transcript_root.as_deref(),
            Some(safe_transcript_root.to_str().unwrap())
        );

        let mut unsafe_config = AppConfig::default();
        unsafe_config.paths.state_file = production_data_root()
            .unwrap()
            .join("explicit-test-sessions.json")
            .display()
            .to_string();
        let error = unsafe_config.isolate_test_paths(&root).unwrap_err();
        assert!(error
            .to_string()
            .contains("refuses explicit production path"));

        let mut unsafe_queue_config = AppConfig::default();
        unsafe_queue_config.sm_send.db_path = production_data_root()
            .unwrap()
            .join("message_queue.db")
            .display()
            .to_string();
        let error = unsafe_queue_config.isolate_test_paths(&root).unwrap_err();
        assert!(error
            .to_string()
            .contains("refuses explicit production path"));

        let production_root = production_data_root().unwrap();
        let mut dot_alias_config = AppConfig::default();
        dot_alias_config.paths.state_file = production_root
            .parent()
            .unwrap()
            .join("claude-sessions")
            .join("..")
            .join("claude-sessions/alias-sessions.json")
            .display()
            .to_string();
        let error = dot_alias_config.isolate_test_paths(&root).unwrap_err();
        assert!(error
            .to_string()
            .contains("refuses explicit production path"));

        let symlink_root = root.join("production-alias");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&production_root, &symlink_root).unwrap();
        let mut symlink_alias_config = AppConfig::default();
        symlink_alias_config.paths.state_file = symlink_root
            .join("alias-sessions.json")
            .display()
            .to_string();
        let error = symlink_alias_config.isolate_test_paths(&root).unwrap_err();
        assert!(error
            .to_string()
            .contains("refuses explicit production path"));

        let mut unsafe_bug_report_config = AppConfig::default();
        let default_bug_report_path = PathBuf::from(default_bug_reports_db_path());
        unsafe_bug_report_config.bug_reports.db_path = default_bug_report_path
            .parent()
            .unwrap()
            .join(".")
            .join(default_bug_report_path.file_name().unwrap())
            .display()
            .to_string();
        let error = unsafe_bug_report_config
            .isolate_test_paths(&root)
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("refuses explicit production path"));

        let mut unsafe_app_artifact_config = AppConfig::default();
        let default_app_artifact_root = PathBuf::from(default_app_artifacts_dir());
        unsafe_app_artifact_config.app_artifacts.root_dir = default_app_artifact_root
            .parent()
            .unwrap()
            .join(".")
            .join(default_app_artifact_root.file_name().unwrap())
            .display()
            .to_string();
        let error = unsafe_app_artifact_config
            .isolate_test_paths(&root)
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("refuses explicit production path"));

        let mut unsafe_server_log_config = AppConfig::default();
        unsafe_server_log_config.mobile_analytics.server_log_file =
            "/tmp/./session-manager.log".to_owned();
        let error = unsafe_server_log_config
            .isolate_test_paths(&root)
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("refuses explicit production path"));

        let mut unsafe_index_config = AppConfig::default();
        unsafe_index_config.codex.session_index_path =
            Some("~/.codex/sessions/index.jsonl".to_owned());
        let error = unsafe_index_config.isolate_test_paths(&root).unwrap_err();
        assert!(error
            .to_string()
            .contains("refuses production Codex index path"));

        let mut unsafe_transcript_config = AppConfig::default();
        unsafe_transcript_config.claude.transcript_root = Some("~/.claude/projects".to_owned());
        let error = unsafe_transcript_config
            .isolate_test_paths(&root)
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("refuses production Claude transcript root"));

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn containment_canonicalizes_a_transcript_root_symlinked_into_home() {
        let root = env::temp_dir().join(format!(
            "sm-config-transcript-symlink-{}-{}",
            std::process::id(),
            TEST_ISOLATION_INSTANCE.fetch_add(1, Ordering::Relaxed)
        ));
        let home = root.join("home");
        let live_projects = home.join(".claude/projects");
        let alias = root.join("outside-home-alias");
        fs::create_dir_all(&live_projects).unwrap();
        std::os::unix::fs::symlink(&live_projects, &alias).unwrap();

        assert!(path_resolves_under_root(alias.to_str().unwrap(), &home).unwrap());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn test_isolation_preserves_custom_state_file_usage_db_lifecycle() {
        let root = env::temp_dir().join(format!(
            "sm-config-test-isolation-custom-state-{}-{}",
            std::process::id(),
            TEST_ISOLATION_INSTANCE.fetch_add(1, Ordering::Relaxed)
        ));
        let state_file = env::temp_dir().join("sm-isolated-custom-state.json");
        let mut config = AppConfig::default();
        config.paths.state_file = state_file.display().to_string();
        config.isolate_test_paths(&root).unwrap();

        assert_eq!(config.paths.state_file, state_file.display().to_string());
        assert_eq!(
            config.usage.db_path,
            state_file.with_extension("usage.db").display().to_string()
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn local_env_overlay_maps_mobile_auth_and_external_access() {
        let mut values = BTreeMap::new();
        values.insert("PUBLIC_HTTP_HOST".to_owned(), "sm.example.com".to_owned());
        values.insert(
            "PUBLIC_SSH_HOST".to_owned(),
            "ssh.sm.example.com".to_owned(),
        );
        values.insert(
            "HTTP_ORIGIN_URL".to_owned(),
            "http://127.0.0.1:8420".to_owned(),
        );
        values.insert("SSH_USERNAME".to_owned(), "rajesh".to_owned());
        values.insert(
            "SSH_PROXY_COMMAND".to_owned(),
            "cloudflared access ssh --hostname %h".to_owned(),
        );
        values.insert(
            "GOOGLE_WEB_CLIENT_ID".to_owned(),
            "web-client-id".to_owned(),
        );
        values.insert(
            "GOOGLE_WEB_CLIENT_SECRET".to_owned(),
            "web-client-secret".to_owned(),
        );
        values.insert(
            "GOOGLE_ANDROID_CLIENT_ID".to_owned(),
            "android-client-id".to_owned(),
        );
        values.insert(
            "ALLOWLIST_EMAIL".to_owned(),
            "rajesh@example.com;other@example.com".to_owned(),
        );

        let mut config = AppConfig::default();
        apply_local_auth_overrides(&mut config, &values);

        assert!(config.google_auth.enabled);
        assert!(config.google_auth.ready());
        assert_eq!(
            trimmed(&config.google_auth.public_host).as_deref(),
            Some("sm.example.com")
        );
        assert_eq!(
            trimmed(&config.google_auth.redirect_uri).as_deref(),
            Some("https://sm.example.com/auth/google/callback")
        );
        assert_eq!(
            config.google_auth.allowlist_emails,
            vec!["rajesh@example.com", "other@example.com"]
        );
        assert_eq!(
            config
                .google_auth
                .session_cookie_secret
                .as_ref()
                .unwrap()
                .len(),
            64
        );
        assert_eq!(
            trimmed(&config.external_access.ssh_proxy_command).as_deref(),
            Some("cloudflared access ssh --hostname %h")
        );
    }

    #[test]
    fn raw_config_reads_python_sm_send_db_path() {
        let raw: RawConfig = serde_yaml::from_str(
            r#"
sm_send:
  db_path: /tmp/custom-message-queue.db
"#,
        )
        .unwrap();
        let config = AppConfig::from(raw);

        assert_eq!(config.sm_send.db_path, "/tmp/custom-message-queue.db");
    }

    #[test]
    fn raw_config_reads_top_level_human_names_and_aliases() {
        let raw: RawConfig = serde_yaml::from_str(
            r#"
humans:
  rajesh:
    aliases:
      - rg
      - "Rajesh Goli"
  owner:
    aliases: rg
"#,
        )
        .unwrap();
        let config = AppConfig::from(raw);
        let names = config
            .human_recipient_reserved_names
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>();

        assert_eq!(
            names,
            std::collections::BTreeSet::from([
                "owner".to_owned(),
                "Rajesh Goli".to_owned(),
                "rajesh".to_owned(),
                "rg".to_owned()
            ])
        );
    }

    #[test]
    fn raw_config_reads_tool_logging_db_path() {
        let raw: RawConfig = serde_yaml::from_str(
            r#"
tool_logging:
  db_path: /tmp/custom-tool-usage.db
"#,
        )
        .unwrap();
        let config = AppConfig::from(raw);

        assert_eq!(config.tool_logging.db_path, "/tmp/custom-tool-usage.db");
    }

    #[test]
    fn raw_config_reads_usage_identity_settings() {
        let raw: RawConfig = serde_yaml::from_str(
            r#"
usage:
  enabled: true
  poll_interval_secs: 45
  scan_interval_secs: 75
  premium_cap_ratio: 0.4
  db_path: /tmp/custom-usage.db
  accounts:
    - key: claude:account-one
      label: primary
"#,
        )
        .unwrap();
        let config = AppConfig::from(raw);

        assert!(config.usage.enabled);
        assert_eq!(config.usage.poll_interval_secs, 45);
        assert_eq!(config.usage.scan_interval_secs, 75);
        assert_eq!(config.usage.premium_cap_ratio, 0.4);
        assert_eq!(config.usage.db_path, "/tmp/custom-usage.db");
        assert_eq!(
            config.usage.accounts,
            vec![UsageAccountConfig {
                key: "claude:account-one".to_owned(),
                label: "primary".to_owned(),
            }]
        );
    }

    #[test]
    fn usage_identity_is_disabled_by_default() {
        let config = AppConfig::from(RawConfig::default());

        assert!(!config.usage.enabled);
        assert_eq!(config.usage.poll_interval_secs, 30);
        assert_eq!(config.usage.scan_interval_secs, 60);
        assert_eq!(config.usage.premium_cap_ratio, 0.5);
        assert!(config.usage.accounts.is_empty());
        assert_eq!(
            config.usage.db_path,
            "~/.local/share/claude-sessions/usage.db"
        );
    }

    #[test]
    fn raw_config_reads_codex_observability_db_path() {
        let raw: RawConfig = serde_yaml::from_str(
            r#"
codex_observability:
  db_path: /tmp/custom-codex-observability.db
"#,
        )
        .unwrap();
        let config = AppConfig::from(raw);

        assert_eq!(
            config.codex_observability.db_path,
            "/tmp/custom-codex-observability.db"
        );
    }

    #[test]
    fn raw_config_reads_codex_events_db_path() {
        let raw: RawConfig = serde_yaml::from_str(
            r#"
codex_events:
  db_path: /tmp/custom-codex-events.db
"#,
        )
        .unwrap();
        let config = AppConfig::from(raw);

        assert_eq!(config.codex_events.db_path, "/tmp/custom-codex-events.db");
    }

    #[test]
    fn raw_config_reads_codex_requests_db_path() {
        let raw: RawConfig = serde_yaml::from_str(
            r#"
codex_requests:
  db_path: /tmp/custom-codex-requests.db
"#,
        )
        .unwrap();
        let config = AppConfig::from(raw);

        assert_eq!(
            config.codex_requests.db_path,
            "/tmp/custom-codex-requests.db"
        );
    }

    #[test]
    fn raw_config_reads_codex_rollout_flags() {
        let raw: RawConfig = serde_yaml::from_str(
            r#"
codex_rollout:
  enable_durable_events: "false"
  enable_structured_requests: "off"
  enable_observability_projection: 0
  enable_codex_tui: "yes"
"#,
        )
        .unwrap();
        let config = AppConfig::from(raw);

        assert!(!config.codex_rollout.enable_durable_events);
        assert!(!config.codex_rollout.enable_structured_requests);
        assert!(!config.codex_rollout.enable_observability_projection);
        assert!(config.codex_rollout.enable_codex_tui);
    }

    #[test]
    fn raw_config_derives_codex_events_db_path_from_custom_state_file() {
        let raw: RawConfig = serde_yaml::from_str(
            r#"
paths:
  state_file: /tmp/sm-fixture/sessions.json
codex_events:
  ring_size: 25
"#,
        )
        .unwrap();
        let config = AppConfig::from(raw);

        assert_eq!(
            config.codex_events.db_path,
            "/tmp/sm-fixture/codex_events.db"
        );
    }

    #[test]
    fn raw_config_derives_codex_requests_db_path_from_custom_state_file() {
        let raw: RawConfig = serde_yaml::from_str(
            r#"
paths:
  state_file: /tmp/sm-fixture/sessions.json
codex_requests:
  timeout_seconds: 60
"#,
        )
        .unwrap();
        let config = AppConfig::from(raw);

        assert_eq!(
            config.codex_requests.db_path,
            "/tmp/sm-fixture/codex_requests.db"
        );
    }

    #[test]
    fn raw_config_derives_codex_observability_db_path_from_custom_state_file() {
        let raw: RawConfig = serde_yaml::from_str(
            r#"
paths:
  state_file: /tmp/sm-fixture/sessions.json
"#,
        )
        .unwrap();
        let config = AppConfig::from(raw);

        assert_eq!(
            config.codex_observability.db_path,
            "/tmp/sm-fixture/codex_observability.db"
        );
    }

    #[test]
    fn raw_config_keeps_codex_observability_state_sibling_when_section_omits_db_path() {
        let raw: RawConfig = serde_yaml::from_str(
            r#"
paths:
  state_file: /tmp/sm-fixture/sessions.json
codex_observability:
  retention_max_age_days: 7
"#,
        )
        .unwrap();
        let config = AppConfig::from(raw);

        assert_eq!(
            config.codex_observability.db_path,
            "/tmp/sm-fixture/codex_observability.db"
        );
    }

    #[test]
    fn raw_config_reads_mobile_terminal_attach_contract_fields() {
        let raw: RawConfig = serde_yaml::from_str(
            r#"
external_access:
  public_http_host: sm.example.com
  public_http_path_prefix: /sm
auth:
  google:
    public_path_prefix: /google-sm
mobile_terminal:
  enabled: true
  require_tls: true
  ticket_ttl_seconds: 45
  device_signature_max_skew_seconds: 90
  max_concurrent_attaches_per_user: 2
  max_concurrent_attaches_per_session: 3
  max_concurrent_attaches_global: 8
  initial_resize_wait_seconds: 1.5
  history_preload_lines: 1234
  max_attach_seconds: 600
  device_enrollment_db_path: /tmp/sm-fixture/mobile_devices.db
  device_ca_cert_path: /tmp/sm-fixture/mobile-ca.pem
  device_ca_key_path: /tmp/sm-fixture/mobile-ca.key
  device_enrollment_ttl_minutes: 15
  allowed_users:
    local_bypass:
      email: local@example.com
      aliases:
        - local-alias@example.com
      interactive_shell_access: true
      registered_device_keys:
        - id: android-1
          public_key: "-----BEGIN PUBLIC KEY-----\\nTEST\\n-----END PUBLIC KEY-----"
"#,
        )
        .unwrap();
        let config = AppConfig::from(raw);

        assert!(config.mobile_terminal.enabled);
        assert_eq!(
            trimmed(&config.external_access.public_http_path_prefix).as_deref(),
            Some("/sm")
        );
        assert_eq!(
            trimmed(&config.google_auth.public_path_prefix).as_deref(),
            Some("/google-sm")
        );
        assert_eq!(config.mobile_terminal.ticket_ttl_seconds, 45);
        assert_eq!(config.mobile_terminal.device_signature_max_skew_seconds, 90);
        assert_eq!(config.mobile_terminal.max_concurrent_attaches_per_user, 2);
        assert_eq!(
            config.mobile_terminal.max_concurrent_attaches_per_session,
            3
        );
        assert_eq!(config.mobile_terminal.max_concurrent_attaches_global, 8);
        assert_eq!(config.mobile_terminal.initial_resize_wait_seconds, 1.5);
        assert_eq!(config.mobile_terminal.history_preload_lines, 1234);
        assert_eq!(config.mobile_terminal.max_attach_seconds, 600);
        assert_eq!(
            config.mobile_terminal.device_enrollment_db_path,
            "/tmp/sm-fixture/mobile_devices.db"
        );
        assert_eq!(
            config.mobile_terminal.device_ca_cert_path,
            "/tmp/sm-fixture/mobile-ca.pem"
        );
        assert_eq!(
            config.mobile_terminal.device_ca_key_path,
            "/tmp/sm-fixture/mobile-ca.key"
        );
        assert_eq!(config.mobile_terminal.device_enrollment_ttl_minutes, 15);
        let user = config
            .mobile_terminal
            .allowed_users
            .get("local_bypass")
            .unwrap();
        assert!(user.interactive_shell_access);
        assert_eq!(user.aliases, vec!["local-alias@example.com"]);
        assert_eq!(user.registered_device_keys[0].id, "android-1");
        assert!(user.registered_device_keys[0].enabled);
    }

    #[test]
    fn raw_config_reads_public_edge_assertion_contract_fields() {
        let raw: RawConfig = serde_yaml::from_str(
            r#"
public_edge:
  enabled: true
  assertion_secret: edge-secret
  assertion_max_skew_seconds: 120
"#,
        )
        .unwrap();
        let config = AppConfig::from(raw);

        assert!(config.public_edge.enabled);
        assert_eq!(
            trimmed(&config.public_edge.assertion_secret).as_deref(),
            Some("edge-secret")
        );
        assert_eq!(config.public_edge.assertion_max_skew_seconds, 120);
    }

    #[test]
    fn raw_config_reads_cloudflare_access_contract_fields() {
        let raw: RawConfig = serde_yaml::from_str(
            r#"
cloudflare_access:
  account_id: cf-account
  zone_id: cf-zone
  api_token: cf-token
  team_domain: team.cloudflareaccess.com
  mobile_device_policy_id: mobile-policy
  mobile_device_ca_certificate_id: mobile-ca
  node_policy_id: node-policy
  browser:
    enabled: true
    app_id: browser-app
    hostname: sm.rajeshgo.li
    jwt_audience: browser-aud
  mobile_app:
    enabled: true
    app_id: mobile-app
    hostname: sm-app.rajeshgo.li
    jwt_audience: mobile-aud
  node_fallback:
    enabled: true
    app_id: node-app
    hostname: sm-node.rajeshgo.li
    jwt_audience: node-aud
  email_worker:
    enabled: true
    app_id: email-app
    hostname: sm-email.rajeshgo.li
    jwt_audience: email-aud
"#,
        )
        .unwrap();
        let config = AppConfig::from(raw);

        assert_eq!(
            trimmed(&config.cloudflare_access.account_id).as_deref(),
            Some("cf-account")
        );
        assert_eq!(
            trimmed(&config.cloudflare_access.zone_id).as_deref(),
            Some("cf-zone")
        );
        assert_eq!(
            trimmed(&config.cloudflare_access.api_token).as_deref(),
            Some("cf-token")
        );
        assert_eq!(
            config.cloudflare_access.expected_issuer().as_deref(),
            Some("https://team.cloudflareaccess.com")
        );
        assert_eq!(
            trimmed(&config.cloudflare_access.mobile_device_policy_id).as_deref(),
            Some("mobile-policy")
        );
        assert_eq!(
            trimmed(&config.cloudflare_access.mobile_device_ca_certificate_id).as_deref(),
            Some("mobile-ca")
        );
        assert_eq!(
            trimmed(&config.cloudflare_access.node_policy_id).as_deref(),
            Some("node-policy")
        );
        assert!(config.cloudflare_access.browser.enabled);
        assert_eq!(
            config.cloudflare_access.browser.expected_audience(),
            Some("browser-aud")
        );
        assert_eq!(
            config.cloudflare_access.mobile_app.expected_audience(),
            Some("mobile-aud")
        );
        assert_eq!(
            config.cloudflare_access.node_fallback.expected_audience(),
            Some("node-aud")
        );
        assert_eq!(
            config.cloudflare_access.email_worker.expected_audience(),
            Some("email-aud")
        );
        assert_eq!(
            trimmed(&config.cloudflare_access.mobile_app.hostname).as_deref(),
            Some("sm-app.rajeshgo.li")
        );
    }

    #[test]
    fn raw_config_defaults_mobile_state_paths_to_repo_data_dir() {
        let config = AppConfig::from(RawConfig::default());
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .unwrap();

        assert_eq!(
            PathBuf::from(config.app_artifacts.root_dir),
            repo_root.join("data/apps")
        );
        assert_eq!(
            PathBuf::from(config.bug_reports.db_path),
            repo_root.join("data/bug_reports.db")
        );
    }

    #[test]
    fn raw_config_reads_queue_runner_state_dir() {
        let raw: RawConfig = serde_yaml::from_str(
            r#"
queue_runner:
  state_dir: /tmp/custom-queue-runner
  cancel_grace_seconds: 3
  max_running_jobs: 8
  perf_cooldown_seconds: 7
  memory:
    min_free_bytes: 8589934592
    retry_interval_seconds: 4
  types:
    tests:
      max_concurrent: 6
      default_timeout_seconds: 1800
    perf:
      max_concurrent: 1
      default_timeout_seconds: 7200
    background:
      max_concurrent: 3
      default_timeout_seconds: 0
"#,
        )
        .unwrap();
        let config = AppConfig::from(raw);

        assert_eq!(config.queue_runner.state_dir, "/tmp/custom-queue-runner");
        assert_eq!(config.queue_runner.cancel_grace_seconds, 3);
        assert_eq!(config.queue_runner.max_running_jobs, 8);
        assert_eq!(config.queue_runner.perf_cooldown_seconds, 7);
        assert_eq!(config.queue_runner.memory.min_free_bytes, 8_589_934_592);
        assert_eq!(config.queue_runner.memory.retry_interval_seconds, 4);
        assert_eq!(config.queue_runner.types.tests.max_concurrent, 6);
        assert_eq!(
            config.queue_runner.types.tests.default_timeout_seconds,
            1800
        );
        assert_eq!(config.queue_runner.types.perf.max_concurrent, 1);
        assert_eq!(config.queue_runner.types.perf.default_timeout_seconds, 7200);
        assert_eq!(config.queue_runner.types.background.max_concurrent, 3);
        assert_eq!(
            config.queue_runner.types.background.default_timeout_seconds,
            0
        );
    }

    #[test]
    fn raw_config_merges_partial_queue_type_overrides_into_type_defaults() {
        let raw: RawConfig = serde_yaml::from_str(
            r#"
queue_runner:
  types:
    tests:
      max_concurrent: 6
    perf:
      default_timeout_seconds: 7200
    background:
      max_concurrent: 3
"#,
        )
        .unwrap();
        let config = AppConfig::from(raw);

        assert_eq!(config.queue_runner.types.tests.max_concurrent, 6);
        assert_eq!(config.queue_runner.types.tests.default_timeout_seconds, 900);
        assert_eq!(config.queue_runner.types.perf.max_concurrent, 1);
        assert_eq!(config.queue_runner.types.perf.default_timeout_seconds, 7200);
        assert_eq!(config.queue_runner.types.background.max_concurrent, 3);
        assert_eq!(
            config.queue_runner.types.background.default_timeout_seconds,
            3600
        );
    }

    #[test]
    fn raw_config_derives_queue_runner_state_dir_from_custom_state_file() {
        let raw: RawConfig = serde_yaml::from_str(
            r#"
paths:
  state_file: /tmp/sm-fixture/sessions.json
"#,
        )
        .unwrap();
        let config = AppConfig::from(raw);

        assert_eq!(
            config.queue_runner.state_dir,
            "/tmp/sm-fixture/queue-runner"
        );
        assert_eq!(config.queue_runner.cancel_grace_seconds, 10);
        assert_eq!(config.queue_runner.max_running_jobs, 2);
        assert_eq!(config.queue_runner.perf_cooldown_seconds, 30);
    }

    #[test]
    fn raw_config_reads_codex_fork_launch_config_with_codex_fallbacks() {
        let raw: RawConfig = serde_yaml::from_str(
            r#"
codex:
  command: "/opt/bin/codex"
  args:
    - "--approve-for-me"
  default_model: "gpt-5"
codex_fork:
  event_schema_version: 7
  control_tmux_fallback_enabled: "off"
"#,
        )
        .unwrap();
        let config = AppConfig::from(raw);

        assert_eq!(config.codex_fork.command, "/opt/bin/codex");
        assert_eq!(
            config.codex_fork.args,
            vec![
                "--approve-for-me",
                "-c",
                "check_for_update_on_startup=false"
            ]
        );
        assert_eq!(config.codex_fork.default_model.as_deref(), Some("gpt-5"));
        assert_eq!(config.codex_fork.event_schema_version, 7);
        assert!(!config.codex_fork.control_tmux_fallback_enabled);
        assert_eq!(config.codex_fork.create_startup_timeout_seconds, 60);
    }

    #[test]
    fn default_provider_permission_modes_are_safe_for_unconfigured_launches() {
        let config = AppConfig::from(RawConfig::default());

        assert_eq!(config.claude.args, vec!["--permission-mode", "auto"]);
        assert_eq!(config.codex.args, vec!["--approve-for-me"]);
        assert_eq!(
            config.codex_fork.args,
            vec![
                "--approve-for-me",
                "-c",
                "check_for_update_on_startup=false"
            ]
        );
    }

    #[test]
    fn raw_config_defaults_codex_fork_control_tmux_fallback_enabled() {
        let raw: RawConfig = serde_yaml::from_str("codex_fork: {}\n").unwrap();
        let config = AppConfig::from(raw);

        assert!(config.codex_fork.control_tmux_fallback_enabled);
    }

    #[test]
    fn codex_fork_create_startup_timeout_is_configurable_and_bounded() {
        let raw: RawConfig =
            serde_yaml::from_str("codex_fork:\n  create_startup_timeout_seconds: 90\n").unwrap();
        let config = AppConfig::from(raw);
        assert_eq!(config.codex_fork.create_startup_timeout_seconds, 90);
        config.validate_codex_fork_create_startup_timeout().unwrap();

        let raw: RawConfig =
            serde_yaml::from_str("codex_fork:\n  create_startup_timeout_seconds: 0\n").unwrap();
        let error = AppConfig::from(raw)
            .validate_codex_fork_create_startup_timeout()
            .unwrap_err();
        assert!(error.to_string().contains("between 1 and 300"));

        let raw: RawConfig =
            serde_yaml::from_str("codex_fork:\n  create_startup_timeout_seconds: 301\n").unwrap();
        assert!(AppConfig::from(raw)
            .validate_codex_fork_create_startup_timeout()
            .is_err());
    }

    #[test]
    fn raw_config_reads_claude_transcript_root() {
        let raw: RawConfig = serde_yaml::from_str(
            r#"
claude:
  transcript_root: "/tmp/claude-projects"
"#,
        )
        .unwrap();
        let config = AppConfig::from(raw);

        assert_eq!(
            config.claude.transcript_root.as_deref(),
            Some("/tmp/claude-projects")
        );
    }

    #[test]
    fn raw_config_ignores_legacy_review_timing() {
        let raw: RawConfig = serde_yaml::from_str(
            r#"
codex:
  command: "/opt/bin/codex"
  args: ["--approve-for-me"]
  default_model: "gpt-5"
  session_index_path: "/tmp/codex/session_index.jsonl"
  review:
    default_wait: 42
    menu_settle_seconds: 0.25
    branch_settle_seconds: 0.5
    steer_delay_seconds: 0.75
"#,
        )
        .unwrap();
        let config = AppConfig::from(raw);

        assert_eq!(config.codex.command, "/opt/bin/codex");
        assert_eq!(config.codex.args, vec!["--approve-for-me"]);
        assert_eq!(config.codex.default_model.as_deref(), Some("gpt-5"));
        assert_eq!(
            config.codex.session_index_path.as_deref(),
            Some("/tmp/codex/session_index.jsonl")
        );
    }

    #[test]
    fn raw_config_does_not_duplicate_codex_fork_startup_update_disable_arg() {
        let raw: RawConfig = serde_yaml::from_str(
            r#"
codex:
  command: "codex"
  args:
    - "-c"
    - "check_for_update_on_startup=false"
codex_fork:
  command: "/opt/bin/codex-fork"
"#,
        )
        .unwrap();
        let config = AppConfig::from(raw);

        assert_eq!(config.codex_fork.command, "/opt/bin/codex-fork");
        assert_eq!(
            config.codex_fork.args,
            vec!["-c", "check_for_update_on_startup=false"]
        );
    }

    #[test]
    fn queue_service_config_is_explicit_and_cannot_consume_global_capacity() {
        let raw: RawConfig = serde_yaml::from_str(
            r#"
queue_runner:
  max_running_jobs: 4
  types:
    service:
      max_concurrent: 2
"#,
        )
        .unwrap();
        let config = AppConfig::from(raw);
        let service = config.queue_runner.types.service.as_ref().unwrap();
        assert_eq!(service.max_concurrent, 2);
        assert_eq!(service.default_timeout_seconds, 86400);
        assert!(config.validate_queue_runner_capacity().is_ok());

        let mut invalid = config.clone();
        invalid
            .queue_runner
            .types
            .service
            .as_mut()
            .unwrap()
            .max_concurrent = 4;
        assert!(invalid
            .validate_queue_runner_capacity()
            .unwrap_err()
            .to_string()
            .contains("cannot consume the entire global queue capacity"));
    }

    #[test]
    fn near_idle_defaults_partial_config_and_validation() {
        let config = AppConfig::default();
        assert_eq!(
            config.queue_runner.near_idle,
            QueueNearIdleConfig::default()
        );
        let raw: RawConfig =
            serde_yaml::from_str("queue_runner:\n  near_idle:\n    enabled: false\n").unwrap();
        let config = AppConfig::from(raw);
        assert!(!config.queue_runner.near_idle.enabled);
        assert_eq!(config.queue_runner.near_idle.minutes, 30);
        assert!(config.validate_queue_runner_capacity().is_ok());
        for (key, value) in [
            ("minutes", "4"),
            ("wake_minutes", "0"),
            ("cpu_percent", "100"),
            ("gpu_percent", "20"),
            ("memory_gib", "10"),
            ("wake_cpu_percent", "49"),
            ("wake_gpu_percent", "9"),
            ("wake_memory_gib", "4"),
            ("cpu_percent", ".nan"),
        ] {
            let raw: RawConfig = serde_yaml::from_str(&format!(
                "queue_runner:\n  near_idle:\n    {key}: {value}\n"
            ))
            .unwrap();
            let error = AppConfig::from(raw)
                .validate_queue_runner_capacity()
                .unwrap_err()
                .to_string();
            assert!(error.contains("queue_runner.near_idle"), "{key}: {error}");
            assert!(error.contains(key), "{key}: {error}");
        }
    }

    #[test]
    fn utilization_defaults_and_bounds() {
        let config = AppConfig::default();
        assert!(config.utilization.enabled);
        assert_eq!(config.utilization.sample_interval_seconds, 5);
        assert_eq!(config.utilization.retention_days, 90);
        assert!(config.utilization.validate().is_ok());
        let raw: RawConfig = serde_yaml::from_str(
            "utilization:\n  sample_interval_seconds: 10\n  db_path: /tmp/u.db\n",
        )
        .unwrap();
        let parsed = AppConfig::from(raw);
        assert_eq!(parsed.utilization.sample_interval_seconds, 10);
        assert_eq!(parsed.utilization.db_path, "/tmp/u.db");
        assert_eq!(parsed.utilization.retention_days, 90);
        for (interval, retention) in [(0, 90), (61, 90), (5, 0), (5, 3651)] {
            let mut invalid = config.utilization.clone();
            invalid.sample_interval_seconds = interval;
            invalid.retention_days = retention;
            assert!(invalid.validate().is_err(), "{interval} {retention}");
        }
    }

    #[test]
    fn owner_name_defaults_and_bounds() {
        assert_eq!(AppConfig::default().owner_name, "Owner");
        assert_eq!(normalize_owner_name(None).unwrap(), "Owner");
        assert_eq!(normalize_owner_name(Some("   ")).unwrap(), "Owner");
        assert_eq!(normalize_owner_name(Some("  Rajesh \n")).unwrap(), "Rajesh");
        assert_eq!(
            normalize_owner_name(Some(&"é".repeat(40))).unwrap(),
            "é".repeat(40)
        );
        assert!(normalize_owner_name(Some(&"a".repeat(41)))
            .unwrap_err()
            .to_string()
            .contains("at most 40 characters"));

        let root = env::temp_dir().join(format!(
            "sm-config-owner-name-{}-{}",
            std::process::id(),
            TEST_ISOLATION_INSTANCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        let config_path = root.join("config.yaml");
        fs::write(&config_path, "{}\n").unwrap();
        assert_eq!(
            AppConfig::load_from_path(&config_path).unwrap().owner_name,
            "Owner"
        );
        fs::write(&config_path, "owner_name: \"  Rajesh  \"\n").unwrap();
        assert_eq!(
            AppConfig::load_from_path(&config_path).unwrap().owner_name,
            "Rajesh"
        );
        fs::write(&config_path, format!("owner_name: {}\n", "x".repeat(41))).unwrap();
        assert!(AppConfig::load_from_path(&config_path).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn example_config_enables_service_without_raising_the_legacy_global_cap() {
        let raw: RawConfig = serde_yaml::from_str(include_str!("../../../config.yaml.example"))
            .expect("config.yaml.example must remain valid YAML");
        let config = AppConfig::from(raw);
        let service = config
            .queue_runner
            .types
            .service
            .as_ref()
            .expect("the installation example must configure service capacity");

        assert_eq!(config.queue_runner.max_running_jobs, 2);
        assert_eq!(service.max_concurrent, 1);
        assert_eq!(service.default_timeout_seconds, 86_400);
        assert!(service.max_concurrent < config.queue_runner.max_running_jobs as usize);
        assert!(config.validate_queue_runner_capacity().is_ok());
    }
}

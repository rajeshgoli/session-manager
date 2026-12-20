use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{Map, Value};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

use crate::{
    usage_db::{PooledConnection, UsageDbPool},
    usage_identity::{AccountIdentity, Provider, UsageIdentityStore},
};

const USAGE_DB_BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const AGY_USAGE_POLL_TIMEOUT: Duration = Duration::from_secs(10);
const SESSION_WINDOW_MINUTES: i64 = 300;
const WEEKLY_WINDOW_MINUTES: i64 = 10_080;
/// An unchanged reading is stored again once the newest sample is this old, so
/// a flat meter still shows when it was last confirmed. Well inside the usage
/// report's ten-minute staleness limit.
const UNCHANGED_SAMPLE_REFRESH: time::Duration = time::Duration::seconds(300);
const DB_TIMESTAMP_FORMAT: &[time::format_description::FormatItem<'static>] = time::macros::format_description!(
    "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:9]Z"
);

#[derive(Debug, Clone, PartialEq)]
pub struct AgyUsageBucket {
    pub id: String,
    pub window_kind: String,
    pub window_scope: Option<String>,
    pub duration_minutes: i64,
    pub used_percent: f64,
    pub reset_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BurnWindowSample {
    pub window_kind: String,
    pub window_scope: Option<String>,
    pub duration_minutes: i64,
    pub percent: f64,
    pub resets_at: OffsetDateTime,
    pub severity: Option<String>,
    pub is_active: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct UsageBurnStore {
    db: UsageDbPool,
    identity_store: UsageIdentityStore,
}

impl UsageBurnStore {
    pub fn new(db_path: impl Into<PathBuf>) -> Result<Self> {
        let db_path = db_path.into();
        let store = Self {
            identity_store: UsageIdentityStore::new(&db_path)?,
            db: UsageDbPool::new(db_path, USAGE_DB_BUSY_TIMEOUT),
        };
        store.initialize()?;
        Ok(store)
    }

    fn initialize(&self) -> Result<()> {
        self.open()?
            .execute_batch(
                r#"
                BEGIN IMMEDIATE;
                CREATE TABLE IF NOT EXISTS burn_samples (
                  id           INTEGER PRIMARY KEY AUTOINCREMENT,
                  account_key  TEXT NOT NULL REFERENCES accounts(account_key),
                  window_kind  TEXT NOT NULL,
                  window_scope TEXT,
                  window_start TEXT NOT NULL,
                  percent      REAL NOT NULL,
                  resets_at    TEXT NOT NULL,
                  severity     TEXT,
                  is_active    INTEGER,
                  source       TEXT NOT NULL,
                  observed_at  TEXT NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_burn_window
                  ON burn_samples(account_key, window_kind, observed_at);
                CREATE INDEX IF NOT EXISTS idx_burn_window_scope_latest
                  ON burn_samples(
                    account_key, window_kind, window_scope, observed_at DESC, id DESC
                  );
                CREATE INDEX IF NOT EXISTS idx_burn_active_at
                  ON burn_samples(account_key, observed_at, window_start, resets_at);
                -- Each session's last status-line reading per window (sm#2858).
                CREATE TABLE IF NOT EXISTS burn_reporter_readings (
                  reporter     TEXT NOT NULL,
                  account_key  TEXT NOT NULL,
                  window_kind  TEXT NOT NULL,
                  window_scope TEXT NOT NULL,
                  resets_at    TEXT NOT NULL,
                  percent      REAL NOT NULL,
                  observed_at  TEXT NOT NULL,
                  PRIMARY KEY (reporter, account_key, window_kind, window_scope, resets_at)
                );
                -- Keep count(*) and mutation detection constant-time for per-message reads.
                CREATE TABLE IF NOT EXISTS burn_sample_scan_state (
                  singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                  sample_count INTEGER NOT NULL,
                  rewrite_version INTEGER NOT NULL
                );
                INSERT INTO burn_sample_scan_state
                  SELECT 1, (SELECT COUNT(*) FROM burn_samples), 0
                  WHERE NOT EXISTS (SELECT 1 FROM burn_sample_scan_state);
                CREATE TRIGGER IF NOT EXISTS burn_sample_insert AFTER INSERT ON burn_samples
                BEGIN
                  UPDATE burn_sample_scan_state SET sample_count = sample_count + 1;
                END;
                CREATE TRIGGER IF NOT EXISTS burn_sample_delete AFTER DELETE ON burn_samples
                BEGIN
                  UPDATE burn_sample_scan_state SET sample_count = sample_count - 1,
                    rewrite_version = rewrite_version + 1;
                END;
                CREATE TRIGGER IF NOT EXISTS burn_sample_update AFTER UPDATE ON burn_samples
                BEGIN
                  UPDATE burn_sample_scan_state SET rewrite_version = rewrite_version + 1;
                END;
                COMMIT;
                "#,
            )
            .context("failed to initialize usage burn schema")?;
        Ok(())
    }

    fn open(&self) -> Result<PooledConnection> {
        self.db.get()
    }

    pub fn record_for_provider(
        &self,
        provider: Provider,
        windows: &[BurnWindowSample],
        source: &str,
        observed_at: OffsetDateTime,
    ) -> Result<usize> {
        self.record_provider_windows(provider, windows, source, None, observed_at)
    }

    fn record_provider_windows(
        &self,
        provider: Provider,
        windows: &[BurnWindowSample],
        source: &str,
        reporter: Option<&str>,
        observed_at: OffsetDateTime,
    ) -> Result<usize> {
        let Some(attribution) = self.identity_store.account_at(provider, observed_at)? else {
            return Ok(0);
        };
        self.record_account_windows(
            &attribution.account_key,
            windows,
            source,
            reporter,
            observed_at,
        )
    }

    pub fn record_for_account(
        &self,
        account_key: &str,
        windows: &[BurnWindowSample],
        source: &str,
        observed_at: OffsetDateTime,
    ) -> Result<usize> {
        self.record_account_windows(account_key, windows, source, None, observed_at)
    }

    fn record_account_windows(
        &self,
        account_key: &str,
        windows: &[BurnWindowSample],
        source: &str,
        reporter: Option<&str>,
        observed_at: OffsetDateTime,
    ) -> Result<usize> {
        if account_key.trim().is_empty() || source.trim().is_empty() {
            bail!("burn sample account and source must not be empty");
        }
        for window in windows {
            validate_window(window)?;
        }
        let observed_at = format_timestamp(observed_at)?;
        let mut connection = self.open()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let inserted = insert_windows(
            &transaction,
            account_key,
            windows,
            source,
            reporter,
            &observed_at,
        )?;
        transaction.commit()?;
        Ok(inserted)
    }

    /// Records the meters one session's status line shows. `reporter` names
    /// the session: a status line repeats the reading of its session's last
    /// API call, so a reading the account has since been seen past is
    /// dropped (sm#2858).
    pub fn record_claude_statusline(
        &self,
        reporter: Option<&str>,
        observed_at: OffsetDateTime,
        five_hour_percent: Option<f64>,
        five_hour_resets_at: Option<&str>,
        seven_day_percent: Option<f64>,
        seven_day_resets_at: Option<&str>,
    ) -> Result<usize> {
        let mut windows = Vec::new();
        if let Some(window) = paired_claude_window(
            "session_5h",
            SESSION_WINDOW_MINUTES,
            five_hour_percent,
            five_hour_resets_at,
        )? {
            windows.push(window);
        }
        if let Some(window) = paired_claude_window(
            "weekly_all",
            WEEKLY_WINDOW_MINUTES,
            seven_day_percent,
            seven_day_resets_at,
        )? {
            windows.push(window);
        }
        self.record_provider_windows(
            Provider::Claude,
            &windows,
            "statusline",
            reporter,
            observed_at,
        )
    }

    /// Records the 5-hour and weekly meters from the `rate_limit_info` of a
    /// headless `claude -p --output-format stream-json` run's
    /// `rate_limit_event` (sm#2799), which never renders a status line.
    pub fn record_claude_rate_limit_info(
        &self,
        info: &Value,
        observed_at: OffsetDateTime,
    ) -> Result<usize> {
        let windows = claude_rate_limit_windows(info);
        if windows.is_empty() {
            return Ok(0);
        }
        self.record_for_provider(Provider::Claude, &windows, "claude_headless", observed_at)
    }

    pub fn record_claude_json_file(&self, path: &Path) -> Result<usize> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read Claude usage cache {}", path.display()))?;
        let value: Value = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse Claude usage cache {}", path.display()))?;
        let Some(snapshot) = parse_claude_cached_usage(&value)? else {
            return Ok(0);
        };
        self.identity_store
            .ensure_account(&snapshot.identity, snapshot.observed_at)?;
        self.record_for_account(
            &snapshot.identity.account_key(),
            &snapshot.windows,
            "claude_json",
            snapshot.observed_at,
        )
    }

    pub fn record_codex_event(
        &self,
        event: &Map<String, Value>,
        received_at: OffsetDateTime,
    ) -> Result<usize> {
        if !is_codex_rate_limit_event(event) {
            return Ok(0);
        }
        let observed_at = json_string(event, "ts")
            .or_else(|| json_string(event, "timestamp"))
            .as_deref()
            .and_then(|value| OffsetDateTime::parse(value, &Rfc3339).ok())
            .unwrap_or(received_at);
        let attribution = match self
            .identity_store
            .account_at(Provider::Codex, observed_at)?
        {
            Some(attribution) => attribution,
            None => {
                self.identity_store
                    .ensure_bootstrap_interval(Provider::Codex, observed_at)?;
                let Some(attribution) = self
                    .identity_store
                    .account_at(Provider::Codex, observed_at)?
                else {
                    return Ok(0);
                };
                attribution
            }
        };
        let rate_limits = codex_rate_limits(event);
        let Some(rate_limits) = rate_limits else {
            return Ok(0);
        };
        let limit_id = json_string(rate_limits, "limitId")
            .or_else(|| json_string(rate_limits, "limit_id"))
            .unwrap_or_else(|| "codex".to_owned());
        let scope = (limit_id != "codex").then_some(limit_id);
        let severity = json_string(rate_limits, "rateLimitReachedType")
            .or_else(|| json_string(rate_limits, "rate_limit_reached_type"))
            .map(|_| "critical".to_owned());
        let observed_at_text = format_timestamp(observed_at)?;
        let changed_windows = |connection: &Connection| -> Result<Vec<BurnWindowSample>> {
            let mut windows = Vec::new();
            for slot in ["primary", "secondary"] {
                let Some(update) = rate_limits.get(slot).and_then(Value::as_object) else {
                    continue;
                };
                let Some(duration_minutes) = json_i64(
                    update
                        .get("windowDurationMins")
                        .or_else(|| update.get("window_minutes")),
                ) else {
                    continue;
                };
                let percent_update = json_f64(
                    update
                        .get("usedPercent")
                        .or_else(|| update.get("used_percent")),
                );
                let reset_update = codex_reset_at(update, observed_at);
                if percent_update.is_none() && reset_update.is_none() {
                    continue;
                }
                let window_kind = format!("codex_{duration_minutes}");
                let previous = latest_window(
                    connection,
                    &attribution.account_key,
                    &window_kind,
                    scope.as_deref(),
                    &observed_at_text,
                )?;
                let percent =
                    percent_update.or_else(|| previous.as_ref().map(|window| window.percent));
                let resets_at =
                    reset_update.or_else(|| previous.as_ref().map(|window| window.resets_at));
                let (Some(percent), Some(resets_at)) = (percent, resets_at) else {
                    continue;
                };
                if let Some(previous) = previous.as_ref().filter(|window| {
                    window.percent == percent
                        && window.resets_at == resets_at
                        && window.severity == severity
                }) {
                    // An unchanged reading only refreshes the newest sample's
                    // time, and only once that sample is old enough. A replayed
                    // older event never refreshes the meter.
                    if observed_at - previous.observed_at < UNCHANGED_SAMPLE_REFRESH
                        || has_later_window(
                            connection,
                            &attribution.account_key,
                            &window_kind,
                            scope.as_deref(),
                            &observed_at_text,
                        )?
                    {
                        continue;
                    }
                }
                let window = BurnWindowSample {
                    window_kind,
                    window_scope: scope.clone(),
                    duration_minutes,
                    percent,
                    resets_at,
                    severity: severity.clone(),
                    is_active: None,
                };
                validate_window(&window)?;
                windows.push(window);
            }
            Ok(windows)
        };

        let mut connection = self.open()?;
        // Most Codex events repeat the current rate-limit snapshot. Read before
        // requesting SQLite's single writer lock so duplicate telemetry cannot
        // queue behind unrelated usage ingestion and starve request workers.
        if changed_windows(&connection)?.is_empty() {
            return Ok(0);
        }

        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // A writer may have committed the same snapshot between the preflight
        // read and acquiring the lock. Recheck while serialized to preserve
        // deduplication under concurrent monitors.
        let windows = changed_windows(&transaction)?;
        if windows.is_empty() {
            transaction.commit()?;
            return Ok(0);
        }
        let inserted = insert_windows(
            &transaction,
            &attribution.account_key,
            &windows,
            "codex_event",
            None,
            &observed_at_text,
        )?;
        transaction.commit()?;
        Ok(inserted)
    }

    pub fn record_agy_usage_json(
        &self,
        value: &Value,
        observed_at: OffsetDateTime,
    ) -> Result<usize> {
        let buckets = parse_agy_usage_json(value)?;
        let windows = buckets
            .into_iter()
            .filter_map(|bucket| {
                let resets_at = match bucket.reset_at {
                    Some(resets_at) => resets_at,
                    // Untouched 0% weekly 3P (Claude/GPT) buckets omit reset_time until first use;
                    // record a 7-day rolling horizon from observed_at so the sidebar displays the
                    // separate Claude/Opus quota pool alongside Gemini.
                    None if bucket.window_kind == "agy_3p_weekly" && bucket.used_percent <= 0.0 => {
                        observed_at + time::Duration::minutes(bucket.duration_minutes)
                    }
                    None => return None,
                };
                Some(BurnWindowSample {
                    window_kind: bucket.window_kind,
                    window_scope: bucket.window_scope,
                    duration_minutes: bucket.duration_minutes,
                    percent: bucket.used_percent,
                    resets_at,
                    severity: None,
                    is_active: None,
                })
            })
            .collect::<Vec<_>>();
        if windows.is_empty() {
            return Ok(0);
        }
        self.record_for_provider(Provider::Agy, &windows, "agy_usage", observed_at)
    }

    pub fn poll_agy_usage(&self, command: &str, observed_at: OffsetDateTime) -> Result<usize> {
        let executable = crate::runtime::resolve_agy_launch_command(command, Path::new("."))
            .with_context(|| format!("failed to resolve agy command {command:?}"))?;
        let mut process = Command::new(&executable);
        process.args(["usage", "--json"]);
        let output = crate::child_output::output_with_timeout(process, AGY_USAGE_POLL_TIMEOUT)
            .map_err(|error| {
                anyhow::anyhow!(
                    "failed to execute {} usage --json: {error}",
                    executable.display()
                )
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "{} usage --json exited with {}: {}",
                executable.display(),
                output.status,
                stderr.trim()
            );
        }
        let value: Value = serde_json::from_slice(&output.stdout).with_context(|| {
            format!(
                "failed to parse JSON from {} usage --json",
                executable.display()
            )
        })?;
        self.record_agy_usage_json(&value, observed_at)
    }
}

pub fn parse_agy_usage_json(value: &Value) -> Result<Vec<AgyUsageBucket>> {
    if value.get("status").and_then(Value::as_str) != Some("SUCCESS") {
        bail!("agy usage response status was not SUCCESS");
    }
    let command = value
        .get("command")
        .and_then(Value::as_object)
        .context("agy usage response missing command object")?;
    if command.get("name").and_then(Value::as_str) != Some("usage") {
        bail!("agy usage response command.name was not usage");
    }
    let groups = command
        .get("data")
        .and_then(Value::as_object)
        .and_then(|data| data.get("groups"))
        .and_then(Value::as_array)
        .context("agy usage response missing command.data.groups array")?;
    let mut buckets = Vec::new();
    for group in groups {
        let Some(group_buckets) = group.get("buckets").and_then(Value::as_array) else {
            continue;
        };
        for bucket in group_buckets {
            let Some(bucket) = bucket.as_object() else {
                continue;
            };
            let Some(id) = json_string(bucket, "id") else {
                continue;
            };
            let Some((window_kind, window_scope, duration_minutes)) = (match id.as_str() {
                "gemini-weekly" => Some(("agy_gemini_weekly", None, WEEKLY_WINDOW_MINUTES)),
                "gemini-5h" => Some(("agy_gemini_5h", None, SESSION_WINDOW_MINUTES)),
                "3p-weekly" => Some(("agy_3p_weekly", Some("3P"), WEEKLY_WINDOW_MINUTES)),
                "3p-5h" => Some(("agy_3p_5h", Some("3P"), SESSION_WINDOW_MINUTES)),
                _ => None,
            }) else {
                continue;
            };
            let Some(remaining_fraction) =
                json_f64(bucket.get("remaining_fraction")).filter(|value| value.is_finite())
            else {
                continue;
            };
            let used_percent = ((1.0 - remaining_fraction).clamp(0.0, 1.0)) * 100.0;
            let reset_at = json_string(bucket, "reset_time")
                .as_deref()
                .and_then(|raw| OffsetDateTime::parse(raw, &Rfc3339).ok())
                .filter(|timestamp| timestamp.unix_timestamp() > 0);
            buckets.push(AgyUsageBucket {
                id,
                window_kind: window_kind.to_owned(),
                window_scope: window_scope.map(str::to_owned),
                duration_minutes,
                used_percent,
                reset_at,
            });
        }
    }
    Ok(buckets)
}

struct StoredWindow {
    percent: f64,
    resets_at: OffsetDateTime,
    severity: Option<String>,
    observed_at: OffsetDateTime,
}

fn latest_window(
    connection: &Connection,
    account_key: &str,
    window_kind: &str,
    window_scope: Option<&str>,
    observed_at: &str,
) -> Result<Option<StoredWindow>> {
    let row = connection
        .query_row(
            r#"
            SELECT percent, resets_at, severity, observed_at
            FROM burn_samples
            WHERE account_key = ?1
              AND window_kind = ?2
              AND window_scope IS ?3
              AND observed_at <= ?4
            ORDER BY observed_at DESC, id DESC
            LIMIT 1
            "#,
            params![account_key, window_kind, window_scope, observed_at],
            |row| {
                Ok((
                    row.get::<_, f64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?;
    row.map(|(percent, resets_at, severity, observed)| {
        Ok(StoredWindow {
            percent,
            resets_at: OffsetDateTime::parse(&resets_at, &Rfc3339)?,
            severity,
            observed_at: OffsetDateTime::parse(&observed, &Rfc3339)?,
        })
    })
    .transpose()
}

fn has_later_window(
    connection: &Connection,
    account_key: &str,
    window_kind: &str,
    window_scope: Option<&str>,
    observed_at: &str,
) -> Result<bool> {
    Ok(connection.query_row(
        r#"
        SELECT EXISTS (
          SELECT 1 FROM burn_samples
          WHERE account_key = ?1
            AND window_kind = ?2
            AND window_scope IS ?3
            AND observed_at > ?4
        )
        "#,
        params![account_key, window_kind, window_scope, observed_at],
        |row| row.get(0),
    )?)
}

fn insert_windows(
    transaction: &Transaction<'_>,
    account_key: &str,
    windows: &[BurnWindowSample],
    source: &str,
    reporter: Option<&str>,
    observed_at: &str,
) -> Result<usize> {
    let mut inserted = 0;
    if let Some(reporter) = reporter {
        // A reporter's readings of windows that have reset are no longer
        // compared with anything.
        transaction.execute(
            "DELETE FROM burn_reporter_readings WHERE reporter = ?1 AND resets_at < ?2",
            params![reporter, observed_at],
        )?;
    }
    for window in windows {
        let resets_at = format_timestamp(window.resets_at)?;
        if let Some(reporter) = reporter {
            if replays_passed_reading(
                transaction,
                reporter,
                account_key,
                window,
                &resets_at,
                observed_at,
            )? {
                continue;
            }
        }
        if source == "statusline" {
            let latest = transaction
                .query_row(
                    "SELECT percent, resets_at, observed_at FROM burn_samples \
                 WHERE account_key = ?1 AND window_kind = ?2 AND window_scope IS ?3 \
                   AND observed_at <= ?4 \
                 ORDER BY observed_at DESC, id DESC LIMIT 1",
                    params![
                        account_key,
                        window.window_kind,
                        window.window_scope,
                        observed_at
                    ],
                    |row| {
                        Ok((
                            row.get::<_, f64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()?;
            if let Some((percent, reset, observed)) = latest {
                let age = OffsetDateTime::parse(observed_at, &Rfc3339)?
                    - OffsetDateTime::parse(&observed, &Rfc3339)?;
                if percent == window.percent
                    && reset == resets_at
                    && age < time::Duration::seconds(300)
                {
                    continue;
                }
            }
        }
        let window_start =
            format_timestamp(window.resets_at - time::Duration::minutes(window.duration_minutes))?;
        inserted += transaction.execute(
            r#"
            INSERT INTO burn_samples (
              account_key, window_kind, window_scope, window_start, percent,
              resets_at, severity, is_active, source, observed_at
            )
            SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10
            WHERE NOT EXISTS (
              SELECT 1 FROM burn_samples
              WHERE account_key = ?1
                AND window_kind = ?2
                AND window_scope IS ?3
                AND source = ?9
                AND observed_at = ?10
            )
            "#,
            params![
                account_key,
                window.window_kind,
                window.window_scope,
                window_start,
                window.percent,
                resets_at,
                window.severity,
                window.is_active,
                source,
                observed_at,
            ],
        )?;
    }
    Ok(inserted)
}

/// Whether `reporter` is repeating, for `window`, a reading the account has
/// since been seen past (sm#2858). A Claude status line shows the meters from
/// its own session's last API call, so an idle session keeps showing an old,
/// lower percent with a fresh timestamp. Use never falls inside a window, so
/// once any later sample of the window reads higher, that repeat is stale.
/// A reading the reporter has not shown before is fresh: it came from a new
/// call, which is also how an early reset that keeps the window's due time
/// still lowers the meter. Records the reporter's reading when it changes.
fn replays_passed_reading(
    transaction: &Transaction<'_>,
    reporter: &str,
    account_key: &str,
    window: &BurnWindowSample,
    resets_at: &str,
    observed_at: &str,
) -> Result<bool> {
    let scope = window.window_scope.as_deref().unwrap_or_default();
    let previous = transaction
        .query_row(
            "SELECT percent, observed_at FROM burn_reporter_readings \
             WHERE reporter = ?1 AND account_key = ?2 AND window_kind = ?3 \
               AND window_scope = ?4 AND resets_at = ?5",
            params![reporter, account_key, window.window_kind, scope, resets_at],
            |row| Ok((row.get::<_, f64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    if let Some((percent, since)) = &previous {
        if *percent == window.percent {
            let window_start = format_timestamp(
                window.resets_at - time::Duration::minutes(window.duration_minutes),
            )?;
            let passed = transaction.query_row(
                "SELECT EXISTS (SELECT 1 FROM burn_samples \
                     WHERE account_key = ?1 AND window_kind = ?2 AND window_scope IS ?3 \
                       AND window_start = ?4 AND resets_at = ?5 \
                       AND observed_at > ?6 AND observed_at <= ?7 AND percent > ?8)",
                params![
                    account_key,
                    window.window_kind,
                    window.window_scope,
                    window_start,
                    resets_at,
                    since,
                    observed_at,
                    window.percent,
                ],
                |row| row.get::<_, bool>(0),
            )?;
            return Ok(passed);
        }
    }
    transaction.execute(
        "INSERT INTO burn_reporter_readings \
           (reporter, account_key, window_kind, window_scope, resets_at, percent, observed_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
         ON CONFLICT (reporter, account_key, window_kind, window_scope, resets_at) \
         DO UPDATE SET percent = excluded.percent, observed_at = excluded.observed_at",
        params![
            reporter,
            account_key,
            window.window_kind,
            scope,
            resets_at,
            window.percent,
            observed_at,
        ],
    )?;
    Ok(false)
}

#[derive(Debug, Clone)]
struct ClaudeCachedUsage {
    identity: AccountIdentity,
    observed_at: OffsetDateTime,
    windows: Vec<BurnWindowSample>,
}

fn parse_claude_cached_usage(value: &Value) -> Result<Option<ClaudeCachedUsage>> {
    let Some(cached) = value
        .get("cachedUsageUtilization")
        .and_then(Value::as_object)
    else {
        return Ok(None);
    };
    let account_id = json_string(cached, "accountUuid")
        .or_else(|| {
            value
                .get("oauthAccount")
                .and_then(Value::as_object)
                .and_then(|account| json_string(account, "accountUuid"))
        })
        .context("Claude usage cache is missing accountUuid")?;
    let fetched_at_ms =
        json_i64(cached.get("fetchedAtMs")).context("Claude usage cache is missing fetchedAtMs")?;
    let observed_at =
        OffsetDateTime::from_unix_timestamp_nanos(i128::from(fetched_at_ms) * 1_000_000)
            .context("Claude usage fetchedAtMs is out of range")?;
    let utilization = cached
        .get("utilization")
        .and_then(Value::as_object)
        .context("Claude usage cache is missing utilization")?;
    let mut windows = Vec::new();
    if let Some(limits) = utilization.get("limits").and_then(Value::as_array) {
        for limit in limits.iter().filter_map(Value::as_object) {
            let Some(kind) = json_string(limit, "kind") else {
                continue;
            };
            let (window_kind, duration_minutes) = match kind.as_str() {
                "session" => ("session_5h", SESSION_WINDOW_MINUTES),
                "weekly_all" => ("weekly_all", WEEKLY_WINDOW_MINUTES),
                "weekly_scoped" => ("weekly_scoped", WEEKLY_WINDOW_MINUTES),
                _ => continue,
            };
            let (Some(percent), Some(resets_at)) = (
                json_f64(limit.get("percent")),
                json_string(limit, "resets_at")
                    .as_deref()
                    .and_then(|value| OffsetDateTime::parse(value, &Rfc3339).ok()),
            ) else {
                continue;
            };
            let window_scope = limit
                .get("scope")
                .and_then(Value::as_object)
                .and_then(|scope| scope.get("model"))
                .and_then(Value::as_object)
                .and_then(|model| json_string(model, "display_name"));
            windows.push(BurnWindowSample {
                window_kind: window_kind.to_owned(),
                window_scope,
                duration_minutes,
                percent,
                resets_at,
                severity: json_string(limit, "severity"),
                is_active: limit.get("is_active").and_then(Value::as_bool),
            });
        }
    }
    if windows.is_empty() {
        for (key, kind, duration) in [
            ("five_hour", "session_5h", SESSION_WINDOW_MINUTES),
            ("seven_day", "weekly_all", WEEKLY_WINDOW_MINUTES),
        ] {
            let Some(window) = utilization.get(key).and_then(Value::as_object) else {
                continue;
            };
            let (Some(percent), Some(resets_at)) = (
                json_f64(window.get("utilization")),
                json_string(window, "resets_at")
                    .as_deref()
                    .and_then(|value| OffsetDateTime::parse(value, &Rfc3339).ok()),
            ) else {
                continue;
            };
            windows.push(BurnWindowSample {
                window_kind: kind.to_owned(),
                window_scope: None,
                duration_minutes: duration,
                percent,
                resets_at,
                severity: None,
                is_active: None,
            });
        }
    }
    Ok(Some(ClaudeCachedUsage {
        identity: AccountIdentity {
            provider: Provider::Claude,
            external_id: account_id,
            label: None,
            plan_tier: None,
            extra_usage_enabled: None,
        },
        observed_at,
        windows,
    }))
}

fn paired_claude_window(
    kind: &str,
    duration_minutes: i64,
    percent: Option<f64>,
    resets_at: Option<&str>,
) -> Result<Option<BurnWindowSample>> {
    let (Some(percent), Some(resets_at)) = (percent, resets_at) else {
        return Ok(None);
    };
    Ok(Some(BurnWindowSample {
        window_kind: kind.to_owned(),
        window_scope: None,
        duration_minutes,
        percent,
        resets_at: OffsetDateTime::parse(resets_at, &Rfc3339)
            .with_context(|| format!("invalid {kind} reset timestamp"))?,
        severity: None,
        is_active: None,
    }))
}

/// The meters in a Claude `rate_limit_info`: `unifiedWindows.five_hour` and
/// `.seven_day`, each a utilization fraction and a reset in epoch seconds.
/// Windows whose reset has passed or that do not parse are left out.
pub fn claude_rate_limit_windows(info: &Value) -> Vec<BurnWindowSample> {
    let Some(windows) = info.get("unifiedWindows").and_then(Value::as_object) else {
        return Vec::new();
    };
    [
        ("five_hour", "session_5h", SESSION_WINDOW_MINUTES),
        ("seven_day", "weekly_all", WEEKLY_WINDOW_MINUTES),
    ]
    .into_iter()
    .filter_map(|(key, kind, duration_minutes)| {
        let window = windows.get(key)?;
        let utilization = window.get("utilization").and_then(Value::as_f64)?;
        let resets_at = window.get("resetsAt").and_then(Value::as_i64)?;
        if !utilization.is_finite() {
            return None;
        }
        Some(BurnWindowSample {
            window_kind: kind.to_owned(),
            window_scope: None,
            duration_minutes,
            percent: (utilization * 100.0).clamp(0.0, 100.0),
            resets_at: OffsetDateTime::from_unix_timestamp(resets_at).ok()?,
            severity: None,
            is_active: None,
        })
    })
    .collect()
}

fn validate_window(window: &BurnWindowSample) -> Result<()> {
    if window.window_kind.trim().is_empty() || window.duration_minutes <= 0 {
        bail!("burn sample window kind and duration must be valid");
    }
    if !window.percent.is_finite() || !(0.0..=100.0).contains(&window.percent) {
        bail!("burn sample percent must be finite and between 0 and 100");
    }
    Ok(())
}

fn is_codex_rate_limit_event(event: &Map<String, Value>) -> bool {
    if codex_rate_limits(event).is_none() {
        return false;
    }
    let event_type = json_string(event, "event_type")
        .or_else(|| json_string(event, "type"))
        .unwrap_or_default();
    matches!(
        event_type.as_str(),
        "account/rateLimits/updated" | "account_rate_limits_updated"
    ) || (event_type == "event_msg"
        && event
            .get("payload")
            .and_then(Value::as_object)
            .and_then(|payload| json_string(payload, "type"))
            .as_deref()
            == Some("token_count"))
}

fn codex_rate_limits(event: &Map<String, Value>) -> Option<&Map<String, Value>> {
    let payload = event.get("payload").and_then(Value::as_object);
    payload
        .and_then(|payload| {
            payload
                .get("rateLimits")
                .or_else(|| payload.get("rate_limits"))
        })
        .and_then(Value::as_object)
        .or_else(|| {
            payload
                .and_then(|payload| payload.get("info"))
                .and_then(Value::as_object)
                .and_then(|info| info.get("rate_limits"))
                .and_then(Value::as_object)
        })
        .or_else(|| event.get("rate_limits").and_then(Value::as_object))
}

fn codex_reset_at(
    update: &Map<String, Value>,
    observed_at: OffsetDateTime,
) -> Option<OffsetDateTime> {
    if let Some(timestamp) = json_i64(update.get("resetsAt").or_else(|| update.get("resets_at"))) {
        return OffsetDateTime::from_unix_timestamp(timestamp).ok();
    }
    let observed_second = observed_at.replace_nanosecond(0).ok()?;
    json_i64(update.get("resets_in_seconds"))
        .map(|seconds| observed_second + time::Duration::seconds(seconds))
}

fn json_string(value: &Map<String, Value>, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn json_i64(value: Option<&Value>) -> Option<i64> {
    value.and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_u64().and_then(|value| i64::try_from(value).ok()))
    })
}

fn json_f64(value: Option<&Value>) -> Option<f64> {
    value.and_then(|value| value.as_f64().or_else(|| value.as_i64().map(|v| v as f64)))
}

fn format_timestamp(value: OffsetDateTime) -> Result<String> {
    value
        .to_offset(time::UtcOffset::UTC)
        .format(DB_TIMESTAMP_FORMAT)
        .context("failed to format timestamp")
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            atomic::{AtomicU64, Ordering},
            mpsc,
        },
        thread,
        time::Duration as StdDuration,
    };

    use rusqlite::Connection;
    use serde_json::json;

    use super::*;
    use crate::usage_identity::AccountIdentity;

    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn statusline_dedupe_waits_for_concurrent_writer_before_reading() {
        let db_path = temp_db("statusline-concurrent");
        seed_account(&db_path, Provider::Claude, "one", "2026-08-10T12:00:00Z");
        let store = UsageBurnStore::new(&db_path).unwrap();
        let start = at("2026-08-10T12:00:00Z");
        let window = BurnWindowSample {
            window_kind: "session_5h".into(),
            window_scope: None,
            duration_minutes: 300,
            percent: 10.0,
            resets_at: start + time::Duration::hours(5),
            severity: None,
            is_active: None,
        };
        let mut connection = store.open().unwrap();
        let blocker = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        insert_windows(
            &blocker,
            "claude:one",
            std::slice::from_ref(&window),
            "statusline",
            None,
            &format_timestamp(start).unwrap(),
        )
        .unwrap();
        let concurrent = store.clone();
        let (sent, received) = mpsc::channel();
        let writer = thread::spawn(move || {
            sent.send(concurrent.record_for_account(
                "claude:one",
                &[window],
                "statusline",
                start + time::Duration::seconds(5),
            ))
            .unwrap();
        });
        assert!(received.recv_timeout(StdDuration::from_millis(50)).is_err());
        blocker.commit().unwrap();
        assert_eq!(
            received
                .recv_timeout(StdDuration::from_secs(2))
                .unwrap()
                .unwrap(),
            0
        );
        writer.join().unwrap();
    }

    #[test]
    fn statusline_repeat_of_a_passed_reading_is_dropped_but_a_new_reading_is_kept() {
        let db_path = temp_db("statusline-stale");
        seed_account(&db_path, Provider::Claude, "one", "2026-12-20T07:00:00Z");
        let store = UsageBurnStore::new(&db_path).unwrap();
        let start = at("2026-12-20T07:00:00Z");
        let weekly = |percent: f64| BurnWindowSample {
            window_kind: "weekly_all".into(),
            window_scope: None,
            duration_minutes: WEEKLY_WINDOW_MINUTES,
            percent,
            resets_at: at("2026-12-20T16:00:00Z"),
            severity: None,
            is_active: None,
        };
        let minutes = |m: i64| start + time::Duration::minutes(m);
        let statusline = |reporter: &str, percent: f64, at: OffsetDateTime| {
            store
                .record_account_windows(
                    "claude:one",
                    &[weekly(percent)],
                    "statusline",
                    Some(reporter),
                    at,
                )
                .unwrap()
        };
        let headless = |percent: f64, at: OffsetDateTime| {
            store
                .record_for_account("claude:one", &[weekly(percent)], "claude_headless", at)
                .unwrap()
        };
        let latest = || {
            Connection::open(&db_path)
                .unwrap()
                .query_row(
                    "SELECT percent FROM burn_samples ORDER BY observed_at DESC, id DESC LIMIT 1",
                    [],
                    |row| row.get::<_, f64>(0),
                )
                .unwrap()
        };

        // An idle session's status line keeps showing 71% after headless
        // runs read 100%: the repeat is dropped, so 100% stays newest.
        assert_eq!(statusline("idle", 71.0, minutes(0)), 1);
        assert_eq!(headless(100.0, minutes(60)), 1);
        assert_eq!(statusline("idle", 71.0, minutes(90)), 0);
        assert_eq!(statusline("idle", 71.0, minutes(150)), 0);
        assert_eq!(latest(), 100.0);

        // A session repeating a reading nothing has passed is kept.
        assert_eq!(statusline("busy", 100.0, minutes(160)), 1);
        assert_eq!(statusline("busy", 100.0, minutes(170)), 1);

        // An early reset that keeps the due time: the session's next call
        // shows a new, lower reading, which is kept.
        assert_eq!(statusline("idle", 2.0, minutes(200)), 1);
        assert_eq!(latest(), 2.0);
        // Its repeat is kept too while nothing reads higher.
        assert_eq!(statusline("idle", 2.0, minutes(210)), 1);
    }

    #[test]
    fn statusline_samples_keep_changes_and_five_minute_heartbeat() {
        let db_path = temp_db("statusline-dedupe");
        seed_account(&db_path, Provider::Claude, "one", "2026-08-10T12:00:00Z");
        let store = UsageBurnStore::new(&db_path).unwrap();
        let start = at("2026-08-10T12:00:00Z");
        let mut window = BurnWindowSample {
            window_kind: "session_5h".into(),
            window_scope: None,
            duration_minutes: 300,
            percent: 10.0,
            resets_at: start + time::Duration::hours(5),
            severity: None,
            is_active: None,
        };
        assert_eq!(
            store
                .record_for_account("claude:one", &[window.clone()], "statusline", start)
                .unwrap(),
            1
        );
        let mut inserted = 1;
        // Sixty unchanged polls over the next five minutes add only the heartbeat.
        for i in 1..=60 {
            inserted += store
                .record_for_account(
                    "claude:one",
                    &[window.clone()],
                    "statusline",
                    start + time::Duration::seconds(i * 5),
                )
                .unwrap();
        }
        assert_eq!(inserted, 2);
        window.percent = 11.0;
        assert_eq!(
            store
                .record_for_account(
                    "claude:one",
                    &[window.clone()],
                    "statusline",
                    start + time::Duration::seconds(301)
                )
                .unwrap(),
            1
        );
        window.resets_at += time::Duration::seconds(1);
        assert_eq!(
            store
                .record_for_account(
                    "claude:one",
                    &[window.clone()],
                    "statusline",
                    start + time::Duration::seconds(302)
                )
                .unwrap(),
            1
        );
        window.window_scope = Some("opus".into());
        assert_eq!(
            store
                .record_for_account(
                    "claude:one",
                    &[window],
                    "statusline",
                    start + time::Duration::seconds(303)
                )
                .unwrap(),
            1
        );
    }

    fn temp_db(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "sm-usage-burn-{label}-{}-{}.db",
            std::process::id(),
            NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn at(value: &str) -> OffsetDateTime {
        OffsetDateTime::parse(value, &Rfc3339).unwrap()
    }

    fn seed_account(db_path: &Path, provider: Provider, external_id: &str, observed_at: &str) {
        let identity = AccountIdentity {
            provider,
            external_id: external_id.to_owned(),
            label: None,
            plan_tier: None,
            extra_usage_enabled: None,
        };
        UsageIdentityStore::new(db_path)
            .unwrap()
            .record_observation(provider, Some(&identity), at(observed_at), None, None)
            .unwrap();
    }

    #[test]
    fn claude_cache_records_all_windows_at_fetch_time_once() {
        let db_path = temp_db("claude-cache");
        seed_account(
            &db_path,
            Provider::Claude,
            "claude-account",
            "2026-08-10T12:00:00Z",
        );
        let cache_path = db_path.with_extension("claude.json");
        fs::write(
            &cache_path,
            json!({
                "oauthAccount": {"accountUuid": "claude-account"},
                "cachedUsageUtilization": {
                    "fetchedAtMs": 1786365000000_i64,
                    "accountUuid": "claude-account",
                    "utilization": {
                        "limits": [
                            {"kind": "session", "percent": 9, "resets_at": "2026-08-10T20:00:00Z", "severity": "normal", "is_active": true},
                            {"kind": "weekly_all", "percent": 8, "resets_at": "2026-08-16T16:00:00Z", "severity": "warning", "is_active": false},
                            {"kind": "weekly_scoped", "percent": 7, "resets_at": "2026-08-16T16:00:00Z", "scope": {"model": {"display_name": "Fable"}}, "is_active": false}
                        ]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let store = UsageBurnStore::new(&db_path).unwrap();

        assert_eq!(store.record_claude_json_file(&cache_path).unwrap(), 3);
        assert_eq!(store.record_claude_json_file(&cache_path).unwrap(), 0);

        let connection = Connection::open(db_path).unwrap();
        let rows = connection
            .prepare(
                "SELECT window_kind, window_scope, percent, source, observed_at FROM burn_samples ORDER BY window_kind",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, f64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].0, "session_5h");
        assert_eq!(rows[1].0, "weekly_all");
        assert_eq!(rows[2].0, "weekly_scoped");
        assert_eq!(rows[2].1.as_deref(), Some("Fable"));
        assert!(rows.iter().all(|row| row.3 == "claude_json"));
        assert!(rows.iter().all(|row| row.4.starts_with("2026-08-10T")));
    }

    #[test]
    fn claude_cache_registers_its_stale_account_without_reopening_the_timeline() {
        let db_path = temp_db("claude-stale-account");
        seed_account(
            &db_path,
            Provider::Claude,
            "current-account",
            "2026-08-10T12:00:00Z",
        );
        let cache_path = db_path.with_extension("claude.json");
        fs::write(
            &cache_path,
            json!({
                "oauthAccount": {"accountUuid": "current-account"},
                "cachedUsageUtilization": {
                    "fetchedAtMs": 1786361400000_i64,
                    "accountUuid": "previous-account",
                    "utilization": {
                        "five_hour": {
                            "utilization": 23,
                            "resets_at": "2026-08-10T17:00:00Z"
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let store = UsageBurnStore::new(&db_path).unwrap();

        assert_eq!(store.record_claude_json_file(&cache_path).unwrap(), 1);

        let connection = Connection::open(db_path).unwrap();
        let burn_account: String = connection
            .query_row(
                "SELECT account_key FROM burn_samples WHERE source = 'claude_json'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(burn_account, "claude:previous-account");
        let timeline_accounts = connection
            .prepare("SELECT account_key FROM account_timeline ORDER BY from_ts")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(timeline_accounts, vec!["claude:current-account"]);
    }

    #[test]
    fn statusline_windows_resolve_the_half_open_claude_account() {
        let db_path = temp_db("statusline");
        seed_account(
            &db_path,
            Provider::Claude,
            "claude-account",
            "2026-08-10T12:00:00Z",
        );
        let store = UsageBurnStore::new(&db_path).unwrap();

        assert_eq!(
            store
                .record_claude_statusline(
                    Some("seat-one"),
                    at("2026-08-10T12:01:00Z"),
                    Some(12.0),
                    Some("2026-08-10T17:00:00Z"),
                    Some(34.0),
                    Some("2026-08-16T16:00:00Z"),
                )
                .unwrap(),
            2
        );
        let count: i64 = Connection::open(db_path)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM burn_samples WHERE account_key = 'claude:claude-account' AND source = 'statusline'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn headless_claude_rate_limit_event_records_the_session_and_weekly_meters() {
        let db_path = temp_db("claude-headless");
        seed_account(
            &db_path,
            Provider::Claude,
            "claude-account",
            "2026-08-10T12:00:00Z",
        );
        let store = UsageBurnStore::new(&db_path).unwrap();
        // As `claude -p --output-format stream-json --verbose` prints it.
        let info = json!({
            "status": "allowed",
            "resetsAt": 1786896000,
            "rateLimitType": "seven_day",
            "unifiedWindows": {
                "five_hour": {"utilization": 0.42, "resetsAt": 1786381200, "status": "allowed"},
                "seven_day": {"utilization": 0.17, "resetsAt": 1786896000, "status": "allowed"},
                "seven_day_overage_included": {"utilization": 0.0, "resetsAt": 1786896000},
            }
        });
        assert_eq!(
            store
                .record_claude_rate_limit_info(&info, at("2026-08-10T12:01:00Z"))
                .unwrap(),
            2
        );
        let rows = Connection::open(db_path)
            .unwrap()
            .prepare(
                "SELECT window_kind, percent, resets_at FROM burn_samples
                 WHERE account_key = 'claude:claude-account' AND source = 'claude_headless'
                 ORDER BY window_kind",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, f64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, "session_5h");
        assert!((rows[0].1 - 42.0).abs() < 1e-9);
        assert!(rows[0].2.starts_with("2026-08-10T17:00:00"));
        assert_eq!(rows[1].0, "weekly_all");
        assert!((rows[1].1 - 17.0).abs() < 1e-9);
        // Only the weekly window present (the 5-hour one already reset).
        assert_eq!(
            claude_rate_limit_windows(&json!({
                "unifiedWindows": {"seven_day": {"utilization": 0.5, "resetsAt": 1786896000}}
            }))
            .len(),
            1
        );
        assert!(claude_rate_limit_windows(&json!({"status": "allowed"})).is_empty());
    }

    #[test]
    fn codex_sparse_merge_keys_windows_by_duration_across_slot_swap() {
        let db_path = temp_db("codex-sparse");
        seed_account(
            &db_path,
            Provider::Codex,
            "codex-account",
            "2026-08-10T12:00:00Z",
        );
        let store = UsageBurnStore::new(&db_path).unwrap();
        let first = json!({
            "event_type": "account/rateLimits/updated",
            "ts": "2026-08-10T12:01:00Z",
            "payload": {"rateLimits": {
                "limitId": "codex",
                "primary": {"usedPercent": 10, "windowDurationMins": 300, "resetsAt": 1786381200_i64},
                "secondary": {"usedPercent": 30, "windowDurationMins": 10080, "resetsAt": 1786982400_i64}
            }}
        });
        assert_eq!(
            store
                .record_codex_event(first.as_object().unwrap(), at("2026-08-10T12:01:01Z"))
                .unwrap(),
            2
        );
        let swapped_sparse = json!({
            "event_type": "account/rateLimits/updated",
            "ts": "2026-08-10T12:02:00Z",
            "payload": {"rateLimits": {
                "limitId": "codex",
                "primary": {"usedPercent": 40, "windowDurationMins": 10080},
                "secondary": null
            }}
        });
        assert_eq!(
            store
                .record_codex_event(
                    swapped_sparse.as_object().unwrap(),
                    at("2026-08-10T12:02:01Z"),
                )
                .unwrap(),
            1
        );
        let no_update = json!({
            "event_type": "account/rateLimits/updated",
            "ts": "2026-08-10T12:03:00Z",
            "payload": {"rateLimits": {
                "limitId": "codex",
                "primary": {
                    "usedPercent": null,
                    "windowDurationMins": 10080,
                    "resetsAt": null
                }
            }}
        });
        assert_eq!(
            store
                .record_codex_event(no_update.as_object().unwrap(), at("2026-08-10T12:03:01Z"),)
                .unwrap(),
            0
        );

        let connection = Connection::open(db_path).unwrap();
        let latest: (f64, String) = connection
            .query_row(
                "SELECT percent, resets_at FROM burn_samples WHERE window_kind = 'codex_10080' ORDER BY observed_at DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(latest.0, 40.0);
        assert_eq!(latest.1, "2026-08-17T16:00:00.000000000Z");
    }

    #[test]
    fn codex_relative_reset_countdowns_share_a_canonical_window_boundary() {
        let db_path = temp_db("codex-relative-reset");
        seed_account(
            &db_path,
            Provider::Codex,
            "codex-account",
            "2026-08-10T12:00:00Z",
        );
        let store = UsageBurnStore::new(&db_path).unwrap();
        for (timestamp, seconds, percent) in [
            ("2026-08-10T12:01:00.155Z", 300, 10),
            ("2026-08-10T12:01:01.620Z", 299, 11),
        ] {
            let event = json!({
                "type": "event_msg",
                "timestamp": timestamp,
                "payload": {
                    "type": "token_count",
                    "rate_limits": {
                        "limit_id": "codex",
                        "primary": {
                            "used_percent": percent,
                            "window_minutes": 300,
                            "resets_in_seconds": seconds
                        }
                    }
                }
            });
            assert_eq!(
                store
                    .record_codex_event(event.as_object().unwrap(), at(timestamp))
                    .unwrap(),
                1
            );
        }

        let (reset_count, start_count, reset): (i64, i64, String) = Connection::open(db_path)
            .unwrap()
            .query_row(
                r#"
                SELECT COUNT(DISTINCT resets_at), COUNT(DISTINCT window_start), MAX(resets_at)
                FROM burn_samples WHERE source = 'codex_event'
                "#,
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!((reset_count, start_count), (1, 1));
        assert_eq!(reset, "2026-08-10T12:06:00.000000000Z");
    }

    #[test]
    fn codex_sparse_merge_orders_same_second_samples_chronologically() {
        let db_path = temp_db("codex-same-second");
        seed_account(
            &db_path,
            Provider::Codex,
            "codex-account",
            "2026-08-10T12:00:00Z",
        );
        let store = UsageBurnStore::new(&db_path).unwrap();
        for (timestamp, percent) in [
            ("2026-08-10T12:01:00Z", 10),
            ("2026-08-10T12:01:00.900Z", 20),
        ] {
            let event = json!({
                "event_type": "account/rateLimits/updated",
                "ts": timestamp,
                "payload": {"rateLimits": {
                    "limitId": "codex",
                    "primary": {
                        "usedPercent": percent,
                        "windowDurationMins": 300,
                        "resetsAt": 1786381200_i64
                    }
                }}
            });
            assert_eq!(
                store
                    .record_codex_event(event.as_object().unwrap(), at(timestamp))
                    .unwrap(),
                1
            );
        }
        let reset_only = json!({
            "event_type": "account/rateLimits/updated",
            "ts": "2026-08-10T12:01:00.950Z",
            "payload": {"rateLimits": {
                "limitId": "codex",
                "primary": {
                    "windowDurationMins": 300,
                    "resetsAt": 1786384800_i64
                }
            }}
        });
        assert_eq!(
            store
                .record_codex_event(
                    reset_only.as_object().unwrap(),
                    at("2026-08-10T12:01:00.950Z"),
                )
                .unwrap(),
            1
        );

        let latest: (f64, String) = Connection::open(db_path)
            .unwrap()
            .query_row(
                "SELECT percent, observed_at FROM burn_samples ORDER BY observed_at DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(latest.0, 20.0);
        assert_eq!(latest.1, "2026-08-10T12:01:00.950000000Z");
    }

    #[test]
    fn codex_sparse_merge_does_not_inherit_from_future_samples() {
        let db_path = temp_db("codex-out-of-order");
        seed_account(
            &db_path,
            Provider::Codex,
            "codex-account",
            "2026-08-10T12:00:00Z",
        );
        let store = UsageBurnStore::new(&db_path).unwrap();
        for (timestamp, percent, reset) in [
            ("2026-08-10T12:01:00Z", 10, 1786381200_i64),
            ("2026-08-10T12:03:00Z", 30, 1786384800_i64),
        ] {
            let event = json!({
                "event_type": "account/rateLimits/updated",
                "ts": timestamp,
                "payload": {"rateLimits": {
                    "limitId": "codex",
                    "primary": {
                        "usedPercent": percent,
                        "windowDurationMins": 300,
                        "resetsAt": reset
                    }
                }}
            });
            assert_eq!(
                store
                    .record_codex_event(event.as_object().unwrap(), at(timestamp))
                    .unwrap(),
                1
            );
        }
        let delayed = json!({
            "event_type": "account/rateLimits/updated",
            "ts": "2026-08-10T12:02:00Z",
            "payload": {"rateLimits": {
                "limitId": "codex",
                "primary": {
                    "windowDurationMins": 300,
                    "resetsAt": 1786383000_i64
                }
            }}
        });
        assert_eq!(
            store
                .record_codex_event(delayed.as_object().unwrap(), at("2026-08-10T12:04:00Z"))
                .unwrap(),
            1
        );

        let connection = Connection::open(db_path).unwrap();
        let delayed_percent: f64 = connection
            .query_row(
                "SELECT percent FROM burn_samples WHERE observed_at = '2026-08-10T12:02:00.000000000Z'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let latest_percent: f64 = connection
            .query_row(
                "SELECT percent FROM burn_samples ORDER BY observed_at DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(delayed_percent, 10.0);
        assert_eq!(latest_percent, 30.0);
    }

    #[test]
    fn codex_sparse_merge_waits_for_a_concurrent_writer_before_reading_history() {
        let db_path = temp_db("codex-concurrent");
        seed_account(
            &db_path,
            Provider::Codex,
            "codex-account",
            "2026-08-10T12:00:00Z",
        );
        let store = UsageBurnStore::new(&db_path).unwrap();
        let baseline = json!({
            "event_type": "account/rateLimits/updated",
            "ts": "2026-08-10T12:01:00Z",
            "payload": {"rateLimits": {
                "limitId": "codex",
                "primary": {
                    "usedPercent": 10,
                    "windowDurationMins": 300,
                    "resetsAt": 1786381200_i64
                }
            }}
        });
        store
            .record_codex_event(baseline.as_object().unwrap(), at("2026-08-10T12:01:00Z"))
            .unwrap();

        let mut blocker_connection = store.open().unwrap();
        let blocker = blocker_connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        insert_windows(
            &blocker,
            "codex:codex-account",
            &[BurnWindowSample {
                window_kind: "codex_300".to_owned(),
                window_scope: None,
                duration_minutes: 300,
                percent: 20.0,
                resets_at: OffsetDateTime::from_unix_timestamp(1786381200).unwrap(),
                severity: None,
                is_active: None,
            }],
            "codex_event",
            None,
            "2026-08-10T12:02:00.000000000Z",
        )
        .unwrap();

        let reset_only = json!({
            "event_type": "account/rateLimits/updated",
            "ts": "2026-08-10T12:03:00Z",
            "payload": {"rateLimits": {
                "limitId": "codex",
                "primary": {
                    "windowDurationMins": 300,
                    "resetsAt": 1786384800_i64
                }
            }}
        });
        let (sent, received) = mpsc::channel();
        let concurrent_store = store.clone();
        let writer =
            thread::spawn(move || {
                sent.send(concurrent_store.record_codex_event(
                    reset_only.as_object().unwrap(),
                    at("2026-08-10T12:03:00Z"),
                ))
                .unwrap();
            });
        assert!(received.recv_timeout(StdDuration::from_millis(50)).is_err());
        blocker.commit().unwrap();
        assert_eq!(
            received
                .recv_timeout(StdDuration::from_secs(2))
                .unwrap()
                .unwrap(),
            1
        );
        writer.join().unwrap();

        let merged_percent: f64 = Connection::open(db_path)
            .unwrap()
            .query_row(
                "SELECT percent FROM burn_samples WHERE observed_at = '2026-08-10T12:03:00.000000000Z'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(merged_percent, 20.0);
    }

    #[test]
    fn codex_duplicate_snapshot_skips_a_held_writer_lock() {
        let db_path = temp_db("codex-duplicate-writer-lock");
        seed_account(
            &db_path,
            Provider::Codex,
            "codex-account",
            "2026-08-10T12:00:00Z",
        );
        let store = UsageBurnStore::new(&db_path).unwrap();
        let baseline = json!({
            "event_type": "account/rateLimits/updated",
            "ts": "2026-08-10T12:01:00Z",
            "payload": {"rateLimits": {
                "limitId": "codex",
                "primary": {
                    "usedPercent": 10,
                    "windowDurationMins": 300,
                    "resetsAt": 1786381200_i64
                }
            }}
        });
        assert_eq!(
            store
                .record_codex_event(baseline.as_object().unwrap(), at("2026-08-10T12:01:00Z"))
                .unwrap(),
            1
        );

        let mut blocker_connection = store.open().unwrap();
        let blocker = blocker_connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let duplicate = json!({
            "event_type": "account/rateLimits/updated",
            "ts": "2026-08-10T12:02:00Z",
            "payload": {"rateLimits": {
                "limitId": "codex",
                "primary": {
                    "usedPercent": 10,
                    "windowDurationMins": 300,
                    "resetsAt": 1786381200_i64
                }
            }}
        });

        // A duplicate has no durable state to change. It must use the read
        // preflight and return while another usage writer owns SQLite's lock.
        assert_eq!(
            store
                .record_codex_event(duplicate.as_object().unwrap(), at("2026-08-10T12:02:00Z"))
                .unwrap(),
            0
        );
        blocker.commit().unwrap();

        let count: i64 = Connection::open(db_path)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM burn_samples WHERE source = 'codex_event'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn codex_duplicate_snapshot_burst_writes_no_extra_rows() {
        let db_path = temp_db("codex-duplicate-burst");
        seed_account(
            &db_path,
            Provider::Codex,
            "codex-account",
            "2026-08-10T12:00:00Z",
        );
        let store = UsageBurnStore::new(&db_path).unwrap();
        let snapshot = json!({
            "event_type": "account/rateLimits/updated",
            "ts": "2026-08-10T12:01:00Z",
            "payload": {"rateLimits": {
                "limitId": "codex",
                "primary": {
                    "usedPercent": 10,
                    "windowDurationMins": 300,
                    "resetsAt": 1786381200_i64
                }
            }}
        });
        assert_eq!(
            store
                .record_codex_event(snapshot.as_object().unwrap(), at("2026-08-10T12:01:00Z"))
                .unwrap(),
            1
        );

        for _ in 0..128 {
            assert_eq!(
                store
                    .record_codex_event(snapshot.as_object().unwrap(), at("2026-08-10T12:02:00Z"),)
                    .unwrap(),
                0
            );
        }

        let count: i64 = Connection::open(db_path)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM burn_samples WHERE source = 'codex_event'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn codex_unchanged_readings_refresh_the_sample_time_but_replays_do_not() {
        let db_path = temp_db("codex-unchanged-refresh");
        seed_account(
            &db_path,
            Provider::Codex,
            "codex-account",
            "2026-08-10T12:00:00Z",
        );
        let store = UsageBurnStore::new(&db_path).unwrap();
        let reading = |timestamp: &str| {
            json!({
                "type": "event_msg",
                "timestamp": timestamp,
                "payload": {
                    "type": "token_count",
                    "rate_limits": {
                        "limit_id": "codex",
                        "secondary": {
                            "used_percent": 1,
                            "window_minutes": 10080,
                            "resets_at": 1786982400_i64
                        }
                    }
                }
            })
        };
        let record = |timestamp: &str| {
            store
                .record_codex_event(reading(timestamp).as_object().unwrap(), at(timestamp))
                .unwrap()
        };
        let samples = || -> Vec<(String, f64)> {
            let connection = Connection::open(&db_path).unwrap();
            let mut statement = connection
                .prepare(
                    "SELECT observed_at, percent FROM burn_samples \
                     WHERE source = 'codex_event' ORDER BY observed_at, id",
                )
                .unwrap();
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };

        assert_eq!(record("2026-08-10T12:00:00Z"), 1);
        // A repeat inside five minutes adds nothing.
        assert_eq!(record("2026-08-10T12:03:00Z"), 0);
        // Repeats from fresh runs an hour later confirm the same 1%: the
        // newest sample moves to the latest of them, five minutes apart.
        assert_eq!(record("2026-08-10T13:00:00Z"), 1);
        assert_eq!(record("2026-08-10T13:04:00Z"), 0);
        assert_eq!(record("2026-08-10T13:07:30Z"), 1);
        // Re-reading an event already stored, or replaying an older one whose
        // previous sample is long past, does not move the meter.
        assert_eq!(record("2026-08-10T13:07:30Z"), 0);
        assert_eq!(record("2026-08-10T12:30:00Z"), 0);
        assert_eq!(record("2026-08-10T13:06:00Z"), 0);

        let expected = vec![
            ("2026-08-10T12:00:00.000000000Z".to_owned(), 1.0),
            ("2026-08-10T13:00:00.000000000Z".to_owned(), 1.0),
            ("2026-08-10T13:07:30.000000000Z".to_owned(), 1.0),
        ];
        assert_eq!(samples(), expected);

        // A later event that carries no reading leaves the newest sample at
        // its real time, so the meter ages into staleness.
        let no_reading = json!({
            "type": "event_msg",
            "timestamp": "2026-08-10T14:00:00Z",
            "payload": {"type": "token_count", "rate_limits": {
                "limit_id": "codex",
                "secondary": {"used_percent": null, "window_minutes": 10080, "resets_at": null}
            }}
        });
        assert_eq!(
            store
                .record_codex_event(no_reading.as_object().unwrap(), at("2026-08-10T14:00:00Z"))
                .unwrap(),
            0
        );
        assert_eq!(samples(), expected);
    }

    #[test]
    fn codex_non_default_windows_are_keyed_by_limit_id_not_name() {
        let db_path = temp_db("codex-limit-id");
        seed_account(
            &db_path,
            Provider::Codex,
            "codex-account",
            "2026-08-10T12:00:00Z",
        );
        let store = UsageBurnStore::new(&db_path).unwrap();
        for (timestamp, name, percent, reset) in [
            (
                "2026-08-10T12:01:00Z",
                "Fable",
                Some(10),
                Some(1786381200_i64),
            ),
            ("2026-08-10T12:02:00Z", "Sol", Some(20), None),
        ] {
            let event = json!({
                "event_type": "account/rateLimits/updated",
                "ts": timestamp,
                "payload": {"rateLimits": {
                    "limitId": "premium",
                    "limitName": name,
                    "primary": {
                        "usedPercent": percent,
                        "windowDurationMins": 300,
                        "resetsAt": reset
                    }
                }}
            });
            assert_eq!(
                store
                    .record_codex_event(event.as_object().unwrap(), at(timestamp))
                    .unwrap(),
                1
            );
        }

        let connection = Connection::open(db_path).unwrap();
        let count: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM burn_samples WHERE window_kind = 'codex_300'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let latest: (String, f64, String) = connection
            .query_row(
                "SELECT window_scope, percent, resets_at FROM burn_samples WHERE window_kind = 'codex_300' ORDER BY observed_at DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(count, 2);
        assert_eq!(latest.0, "premium");
        assert_eq!(latest.1, 20.0);
        assert_eq!(latest.2, "2026-08-10T17:00:00.000000000Z");
    }

    #[test]
    fn parses_agy_usage_json_and_maps_epoch_sentinel_to_none() {
        let envelope = json!({
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                {
                                    "id": "gemini-weekly",
                                    "name": "Weekly Limit Remaining",
                                    "window": "weekly",
                                    "remaining_fraction": 0.9673093557357788,
                                    "reset_time": "2026-12-13T19:18:12Z"
                                },
                                {
                                    "id": "gemini-5h",
                                    "name": "Five Hour Limit Remaining",
                                    "window": "5h",
                                    "remaining_fraction": 0.885122537612915,
                                    "reset_time": "2026-12-07T00:18:12Z"
                                }
                            ]
                        },
                        {
                            "name": "Claude and GPT models",
                            "buckets": [
                                {
                                    "id": "3p-weekly",
                                    "name": "Weekly Limit Remaining",
                                    "window": "weekly",
                                    "remaining_fraction": 1,
                                    "reset_time": "1970-01-01T00:00:00Z"
                                },
                                {
                                    "id": "3p-5h",
                                    "name": "Five Hour Limit Remaining",
                                    "window": "5h",
                                    "remaining_fraction": 1,
                                    "reset_time": "1970-01-01T00:00:00Z"
                                }
                            ]
                        }
                    ]
                }
            }
        });

        let buckets = parse_agy_usage_json(&envelope).unwrap();
        assert_eq!(buckets.len(), 4);

        assert_eq!(buckets[0].id, "gemini-weekly");
        assert_eq!(buckets[0].window_kind, "agy_gemini_weekly");
        assert_eq!(buckets[0].window_scope, None);
        assert_eq!(buckets[0].duration_minutes, 10_080);
        assert!((buckets[0].used_percent - 3.269064426422119).abs() < 1e-6);
        assert_eq!(buckets[0].reset_at, Some(at("2026-12-13T19:18:12Z")));

        assert_eq!(buckets[1].id, "gemini-5h");
        assert_eq!(buckets[1].window_kind, "agy_gemini_5h");
        assert_eq!(buckets[1].window_scope, None);
        assert_eq!(buckets[1].duration_minutes, 300);
        assert!((buckets[1].used_percent - 11.487746238708496).abs() < 1e-6);
        assert_eq!(buckets[1].reset_at, Some(at("2026-12-07T00:18:12Z")));

        assert_eq!(buckets[2].id, "3p-weekly");
        assert_eq!(buckets[2].window_kind, "agy_3p_weekly");
        assert_eq!(buckets[2].window_scope.as_deref(), Some("3P"));
        assert_eq!(buckets[2].used_percent, 0.0);
        assert_eq!(buckets[2].reset_at, None);

        assert_eq!(buckets[3].id, "3p-5h");
        assert_eq!(buckets[3].window_kind, "agy_3p_5h");
        assert_eq!(buckets[3].window_scope.as_deref(), Some("3P"));
        assert_eq!(buckets[3].used_percent, 0.0);
        assert_eq!(buckets[3].reset_at, None);

        let db_path = temp_db("agy-usage");
        seed_account(
            &db_path,
            Provider::Agy,
            "62400aa5-ee14-4219-94b4-4e6b32317133",
            "2026-12-06T19:00:00Z",
        );
        let store = UsageBurnStore::new(&db_path).unwrap();
        let inserted = store
            .record_agy_usage_json(&envelope, at("2026-12-06T19:20:00Z"))
            .unwrap();
        // Both Gemini buckets plus the untouched 0% weekly 3P bucket are stored;
        // the epoch-sentinel 3P 5-hour bucket is skipped until used.
        assert_eq!(inserted, 3);

        let connection = Connection::open(&db_path).unwrap();
        let rows = connection
            .prepare("SELECT account_key, window_kind, window_scope, percent, resets_at, source FROM burn_samples ORDER BY window_kind")
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, f64>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].0, "agy:62400aa5-ee14-4219-94b4-4e6b32317133");
        assert_eq!(rows[0].1, "agy_3p_weekly");
        assert_eq!(rows[0].2.as_deref(), Some("3P"));
        assert_eq!(rows[0].3, 0.0);
        assert_eq!(rows[0].4, "2026-12-13T19:20:00.000000000Z");
        assert_eq!(rows[0].5, "agy_usage");
        assert_eq!(rows[1].1, "agy_gemini_5h");
        assert_eq!(rows[1].2, None);
        assert_eq!(rows[1].5, "agy_usage");
        assert_eq!(rows[2].1, "agy_gemini_weekly");
        assert_eq!(rows[2].4, "2026-12-13T19:18:12.000000000Z");

        // Error envelope is rejected.
        assert!(parse_agy_usage_json(&json!({"status": "ERROR"})).is_err());
    }
}

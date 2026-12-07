use std::{
    collections::BTreeMap,
    fmt, fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::Value;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

use crate::{
    usage_burn::UsageBurnStore,
    usage_db::{PooledConnection, UsageDbPool},
};

const USAGE_DB_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

const DB_TIMESTAMP_FORMAT: &[time::format_description::FormatItem<'static>] = time::macros::format_description!(
    "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:9]Z"
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Provider {
    Claude,
    Codex,
    Agy,
    Local,
}

impl Provider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::Local => "local",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountIdentity {
    pub provider: Provider,
    pub external_id: String,
    pub label: Option<String>,
    pub plan_tier: Option<String>,
    pub extra_usage_enabled: Option<bool>,
}

impl AccountIdentity {
    pub fn account_key(&self) -> String {
        if self.provider == Provider::Local {
            return "local".to_owned();
        }
        format!("{}:{}", self.provider.as_str(), self.external_id)
    }

    fn validate(&self) -> Result<()> {
        if self.external_id.trim().is_empty() {
            bail!("{} account identity is empty", self.provider.as_str());
        }
        if self.provider == Provider::Local && self.external_id != "local" {
            bail!("local account identity must use the fixed key local");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelineAttribution {
    pub account_key: String,
    pub is_assumed: bool,
    pub is_uncertain: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObservationOutcome {
    Opened {
        account_key: String,
    },
    Unchanged {
        account_key: String,
    },
    Switched {
        previous_account_key: String,
        account_key: String,
        uncertainty_ms: i64,
    },
    LoggedOut {
        previous_account_key: String,
    },
    RemainedLoggedOut,
}

#[derive(Debug, Clone)]
pub struct UsageIdentityStore {
    db: UsageDbPool,
}

impl UsageIdentityStore {
    pub fn new(db_path: impl Into<PathBuf>) -> Result<Self> {
        let store = Self {
            db: UsageDbPool::new(db_path.into(), USAGE_DB_BUSY_TIMEOUT),
        };
        store.initialize()?;
        Ok(store)
    }

    pub fn db_path(&self) -> &Path {
        self.db.db_path()
    }

    fn initialize(&self) -> Result<()> {
        let conn = self.open()?;
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS accounts (
              account_key   TEXT PRIMARY KEY,
              provider      TEXT NOT NULL,
              external_id   TEXT NOT NULL,
              label         TEXT,
              plan_tier     TEXT,
              extra_usage_enabled INTEGER,
              first_seen    TEXT NOT NULL,
              last_seen     TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS account_timeline (
              provider          TEXT NOT NULL,
              account_key       TEXT NOT NULL REFERENCES accounts(account_key),
              from_ts           TEXT NOT NULL,
              to_ts             TEXT,
              from_uncertain_ms INTEGER NOT NULL DEFAULT 0,
              is_assumed        INTEGER NOT NULL DEFAULT 0,
              PRIMARY KEY (provider, from_ts)
            );
            CREATE UNIQUE INDEX IF NOT EXISTS idx_account_timeline_current
              ON account_timeline(provider) WHERE to_ts IS NULL;
            CREATE INDEX IF NOT EXISTS idx_account_timeline_lookup
              ON account_timeline(provider, from_ts, to_ts);

            CREATE TABLE IF NOT EXISTS account_metadata_history (
              account_key          TEXT NOT NULL REFERENCES accounts(account_key),
              observed_at          TEXT NOT NULL,
              plan_tier            TEXT,
              extra_usage_enabled  INTEGER,
              PRIMARY KEY (account_key, observed_at)
            );
            CREATE INDEX IF NOT EXISTS idx_account_metadata_lookup
              ON account_metadata_history(account_key, observed_at);
            CREATE TABLE IF NOT EXISTS account_metadata_observation_hours (
              account_key TEXT NOT NULL REFERENCES accounts(account_key),
              hour TEXT NOT NULL,
              observed_times TEXT NOT NULL,
              PRIMARY KEY (account_key, hour)
            );
            "#,
        )
        .context("failed to initialize usage identity schema")?;
        let account_columns = conn
            .prepare("PRAGMA table_info(accounts)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if !account_columns
            .iter()
            .any(|column| column == "extra_usage_enabled")
        {
            conn.execute(
                "ALTER TABLE accounts ADD COLUMN extra_usage_enabled INTEGER",
                [],
            )?;
        }
        Ok(())
    }

    fn open(&self) -> Result<PooledConnection> {
        self.db.get()
    }

    /// Persist one successful read of a provider's identity surface.
    ///
    /// `previous_poll_at` is the preceding successful read, including a logged-out
    /// read. On a direct account switch it bounds the uncertain interval. The
    /// switch itself is stored at `observed_at`, so the interval remains half-open
    /// and messages in `[previous_poll_at, observed_at)` stay with the earlier
    /// account.
    pub fn record_observation(
        &self,
        provider: Provider,
        identity: Option<&AccountIdentity>,
        observed_at: OffsetDateTime,
        previous_poll_at: Option<OffsetDateTime>,
        bootstrap_from: Option<OffsetDateTime>,
    ) -> Result<ObservationOutcome> {
        if let Some(identity) = identity {
            if identity.provider != provider {
                bail!(
                    "identity provider {} does not match observation provider {}",
                    identity.provider.as_str(),
                    provider.as_str()
                );
            }
            identity.validate()?;
        }

        if provider == Provider::Local {
            self.ensure_local_account(observed_at)?;
            return Ok(ObservationOutcome::Unchanged {
                account_key: "local".to_owned(),
            });
        }

        let mut conn = self.open()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let observed_ts = format_timestamp(observed_at)?;
        let current = current_account(&tx, provider)?;

        let outcome = match (current, identity) {
            (Some((current_key, _)), None) => {
                close_current(&tx, provider, &observed_ts)?;
                ObservationOutcome::LoggedOut {
                    previous_account_key: current_key,
                }
            }
            (None, None) => ObservationOutcome::RemainedLoggedOut,
            (Some((current_key, _)), Some(identity)) if current_key == identity.account_key() => {
                upsert_account(&tx, identity, &observed_ts)?;
                ObservationOutcome::Unchanged {
                    account_key: current_key,
                }
            }
            (Some((previous_key, previous_last_seen)), Some(identity)) => {
                upsert_account(&tx, identity, &observed_ts)?;
                close_current(&tx, provider, &observed_ts)?;
                let persisted_previous = if previous_poll_at.is_none() {
                    Some(parse_timestamp(&previous_last_seen)?)
                } else {
                    None
                };
                let uncertainty_ms =
                    uncertainty_width(previous_poll_at.or(persisted_previous), observed_at);
                insert_timeline_row(
                    &tx,
                    provider,
                    &identity.account_key(),
                    &observed_ts,
                    None,
                    uncertainty_ms,
                    false,
                )?;
                ObservationOutcome::Switched {
                    previous_account_key: previous_key,
                    account_key: identity.account_key(),
                    uncertainty_ms,
                }
            }
            (None, Some(identity)) => {
                upsert_account(&tx, identity, &observed_ts)?;
                let uncertainty_ms = uncertainty_width(previous_poll_at, observed_at);
                insert_timeline_row(
                    &tx,
                    provider,
                    &identity.account_key(),
                    &observed_ts,
                    None,
                    uncertainty_ms,
                    false,
                )?;
                ObservationOutcome::Opened {
                    account_key: identity.account_key(),
                }
            }
        };

        if let Some(earliest) = bootstrap_from {
            ensure_bootstrap_interval_tx(&tx, provider, earliest)?;
        }
        tx.commit()?;
        Ok(outcome)
    }

    /// Local usage has one fixed account and never opens an identity timeline.
    fn ensure_local_account(&self, observed_at: OffsetDateTime) -> Result<()> {
        self.ensure_account(
            &AccountIdentity {
                provider: Provider::Local,
                external_id: "local".to_owned(),
                label: Some("Local".to_owned()),
                plan_tier: None,
                extra_usage_enabled: None,
            },
            observed_at,
        )
    }

    /// Register account metadata without changing the provider's active timeline.
    ///
    /// Cached usage can carry the final sample for an account that was replaced
    /// before the cache was read. That account must exist for burn-sample foreign
    /// keys, but it must not become the current account again.
    pub fn ensure_account(
        &self,
        identity: &AccountIdentity,
        observed_at: OffsetDateTime,
    ) -> Result<()> {
        identity.validate()?;
        let mut conn = self.open()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let observed_ts = format_timestamp(observed_at)?;
        tx.execute(
            r#"
            INSERT INTO accounts (
              account_key, provider, external_id, label, plan_tier, extra_usage_enabled,
              first_seen, last_seen
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)
            ON CONFLICT(account_key) DO UPDATE SET
              label = COALESCE(excluded.label, accounts.label),
              plan_tier = COALESCE(excluded.plan_tier, accounts.plan_tier),
              extra_usage_enabled = COALESCE(excluded.extra_usage_enabled, accounts.extra_usage_enabled),
              last_seen = MAX(accounts.last_seen, excluded.last_seen)
            "#,
            params![
                identity.account_key(),
                identity.provider.as_str(),
                &identity.external_id,
                identity.label.as_deref(),
                identity.plan_tier.as_deref(),
                identity.extra_usage_enabled,
                observed_ts,
            ],
        )?;
        record_account_metadata(&tx, &identity.account_key(), &observed_ts)?;
        tx.commit()?;
        Ok(())
    }

    /// Backfill the assumed interval required when artifacts contain messages
    /// older than the first identity poll. The scanner prefers an open-window
    /// boundary when burn data exists and otherwise preserves all unscanned
    /// history; the account always comes from the first observed timeline row.
    pub fn ensure_bootstrap_interval(
        &self,
        provider: Provider,
        earliest_message_at: OffsetDateTime,
    ) -> Result<bool> {
        if provider == Provider::Local {
            self.ensure_local_account(OffsetDateTime::now_utc())?;
            return Ok(false);
        }
        let mut conn = self.open()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = ensure_bootstrap_interval_tx(&tx, provider, earliest_message_at)?;
        tx.commit()?;
        Ok(changed)
    }

    pub fn account_at(
        &self,
        provider: Provider,
        message_at: OffsetDateTime,
    ) -> Result<Option<TimelineAttribution>> {
        if provider == Provider::Local {
            self.ensure_local_account(OffsetDateTime::now_utc())?;
            return Ok(Some(TimelineAttribution {
                account_key: "local".to_owned(),
                is_assumed: false,
                is_uncertain: false,
            }));
        }
        let conn = self.open()?;
        let message_ts = format_timestamp(message_at)?;
        let covering = conn
            .prepare_cached(
                r#"
                SELECT account_key, is_assumed, from_ts, to_ts
                FROM account_timeline
                WHERE provider = ?1
                  AND from_ts <= ?2
                  AND (to_ts IS NULL OR ?2 < to_ts)
                ORDER BY from_ts DESC
                LIMIT 1
                "#,
            )?
            .query_row(params![provider.as_str(), message_ts], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })
            .optional()?;
        let Some((account_key, is_assumed, from_ts, to_ts)) = covering else {
            return Ok(None);
        };

        let uncertainty = if let Some(boundary) = to_ts.as_deref() {
            conn.prepare_cached(
                r#"
                SELECT from_uncertain_ms
                FROM account_timeline
                WHERE provider = ?1 AND from_ts = ?2
                "#,
            )?
            .query_row(params![provider.as_str(), boundary], |row| {
                row.get::<_, i64>(0)
            })
            .optional()?
            .unwrap_or(0)
        } else {
            0
        };
        let from = parse_timestamp(&from_ts)?;
        let is_uncertain = uncertainty > 0
            && message_at >= from
            && to_ts
                .as_deref()
                .map(parse_timestamp)
                .transpose()?
                .is_some_and(|boundary| {
                    message_at >= boundary - time::Duration::milliseconds(uncertainty)
                        && message_at < boundary
                });

        Ok(Some(TimelineAttribution {
            account_key,
            is_assumed,
            is_uncertain,
        }))
    }
}

fn current_account(tx: &Transaction<'_>, provider: Provider) -> Result<Option<(String, String)>> {
    tx.query_row(
        r#"
        SELECT timeline.account_key, accounts.last_seen
        FROM account_timeline AS timeline
        JOIN accounts ON accounts.account_key = timeline.account_key
        WHERE timeline.provider = ?1 AND timeline.to_ts IS NULL
        ORDER BY timeline.from_ts DESC
        LIMIT 1
        "#,
        [provider.as_str()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .map_err(Into::into)
}

fn close_current(tx: &Transaction<'_>, provider: Provider, to_ts: &str) -> Result<()> {
    tx.execute(
        "UPDATE account_timeline SET to_ts = ?2 WHERE provider = ?1 AND to_ts IS NULL",
        params![provider.as_str(), to_ts],
    )?;
    Ok(())
}

fn upsert_account(
    tx: &Transaction<'_>,
    identity: &AccountIdentity,
    observed_ts: &str,
) -> Result<()> {
    tx.execute(
        r#"
        INSERT INTO accounts (
          account_key, provider, external_id, label, plan_tier, extra_usage_enabled,
          first_seen, last_seen
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)
        ON CONFLICT(account_key) DO UPDATE SET
          label = COALESCE(excluded.label, accounts.label),
          plan_tier = COALESCE(excluded.plan_tier, accounts.plan_tier),
          extra_usage_enabled = COALESCE(excluded.extra_usage_enabled, accounts.extra_usage_enabled),
          last_seen = excluded.last_seen
        "#,
        params![
            identity.account_key(),
            identity.provider.as_str(),
            &identity.external_id,
            identity.label.as_deref(),
            identity.plan_tier.as_deref(),
            identity.extra_usage_enabled,
            observed_ts,
        ],
    )?;
    record_account_metadata(tx, &identity.account_key(), observed_ts)?;
    Ok(())
}

fn record_account_metadata(
    tx: &Transaction<'_>,
    account_key: &str,
    observed_ts: &str,
) -> Result<()> {
    // Retain observation times in bounded hourly arrays, rather than one metadata
    // row per poll. A delayed change needs the *first* later observation, including
    // an unchanged poll, to restore the value that was observed at that time.
    let hour = &observed_ts[..13];
    let encoded: Option<String> = tx.query_row(
        "SELECT observed_times FROM account_metadata_observation_hours WHERE account_key = ?1 AND hour = ?2",
        params![account_key, hour], |row| row.get(0),
    ).optional()?;
    let mut times: Vec<String> = encoded
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_default();
    let next_index = times.partition_point(|timestamp| timestamp.as_str() <= observed_ts);
    let next_observation = if let Some(timestamp) = times.get(next_index) {
        Some(timestamp.clone())
    } else {
        let next_hour: Option<String> = tx.query_row(
            "SELECT observed_times FROM account_metadata_observation_hours WHERE account_key = ?1 AND hour > ?2 ORDER BY hour LIMIT 1",
            params![account_key, hour], |row| row.get(0),
        ).optional()?;
        next_hour
            .map(|encoded| serde_json::from_str::<Vec<String>>(&encoded))
            .transpose()?
            .and_then(|times| times.into_iter().next())
    };
    let next_history: Option<String> = tx.query_row(
        "SELECT observed_at FROM account_metadata_history WHERE account_key = ?1 AND observed_at > ?2 ORDER BY observed_at LIMIT 1",
        params![account_key, observed_ts], |row| row.get(0),
    ).optional()?;
    let restoration = if let Some(next) =
        next_observation.filter(|next| next_history.as_ref().is_none_or(|history| next < history))
    {
        metadata_at_or_before(tx, account_key, &next)?.map(|metadata| (next, metadata))
    } else {
        None
    };
    let metadata = tx.query_row(
        "SELECT plan_tier, extra_usage_enabled FROM accounts WHERE account_key = ?1",
        [account_key],
        |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<bool>>(1)?,
            ))
        },
    )?;
    if metadata_at_or_before(tx, account_key, observed_ts)?.as_ref() != Some(&metadata) {
        write_account_metadata(tx, account_key, observed_ts, &metadata)?;
        if let Some((next, previous)) = restoration.filter(|(_, previous)| previous != &metadata) {
            write_account_metadata(tx, account_key, &next, &previous)?;
        }
    }
    if let Err(index) = times.binary_search_by(|timestamp| timestamp.as_str().cmp(observed_ts)) {
        times.insert(index, observed_ts.to_owned());
        tx.execute(
            "INSERT INTO account_metadata_observation_hours (account_key, hour, observed_times) VALUES (?1, ?2, ?3) \
             ON CONFLICT(account_key, hour) DO UPDATE SET observed_times = excluded.observed_times",
            params![account_key, hour, serde_json::to_string(&times)?],
        )?;
    }
    Ok(())
}

type AccountMetadata = (Option<String>, Option<bool>);

fn metadata_at_or_before(
    tx: &Transaction<'_>,
    account_key: &str,
    timestamp: &str,
) -> Result<Option<AccountMetadata>> {
    tx.query_row(
        "SELECT plan_tier, extra_usage_enabled FROM account_metadata_history \
         WHERE account_key = ?1 AND observed_at <= ?2 ORDER BY observed_at DESC LIMIT 1",
        params![account_key, timestamp],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .map_err(Into::into)
}

fn write_account_metadata(
    tx: &Transaction<'_>,
    account_key: &str,
    timestamp: &str,
    metadata: &AccountMetadata,
) -> Result<()> {
    tx.execute(
        r#"
        INSERT INTO account_metadata_history (
          account_key, observed_at, plan_tier, extra_usage_enabled
        )
        VALUES (?1, ?2, ?3, ?4)
        ON CONFLICT(account_key, observed_at) DO UPDATE SET
          plan_tier = excluded.plan_tier,
          extra_usage_enabled = excluded.extra_usage_enabled
        "#,
        params![account_key, timestamp, metadata.0, metadata.1],
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn insert_timeline_row(
    tx: &Transaction<'_>,
    provider: Provider,
    account_key: &str,
    from_ts: &str,
    to_ts: Option<&str>,
    uncertainty_ms: i64,
    is_assumed: bool,
) -> Result<()> {
    tx.execute(
        r#"
        INSERT INTO account_timeline (
          provider, account_key, from_ts, to_ts, from_uncertain_ms, is_assumed
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
        "#,
        params![
            provider.as_str(),
            account_key,
            from_ts,
            to_ts,
            uncertainty_ms,
            is_assumed,
        ],
    )?;
    Ok(())
}

fn ensure_bootstrap_interval_tx(
    tx: &Transaction<'_>,
    provider: Provider,
    earliest_open_message_at: OffsetDateTime,
) -> Result<bool> {
    let first_observed = tx
        .query_row(
            r#"
            SELECT account_key, from_ts
            FROM account_timeline
            WHERE provider = ?1 AND is_assumed = 0
            ORDER BY from_ts ASC
            LIMIT 1
            "#,
            [provider.as_str()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    let Some((account_key, first_observed_ts)) = first_observed else {
        return Ok(false);
    };
    let first_observed_at = parse_timestamp(&first_observed_ts)?;
    if earliest_open_message_at >= first_observed_at {
        return Ok(false);
    }
    let bootstrap_ts = format_timestamp(earliest_open_message_at)?;
    let existing = tx
        .query_row(
            r#"
            SELECT from_ts
            FROM account_timeline
            WHERE provider = ?1 AND is_assumed = 1 AND to_ts = ?2
            ORDER BY from_ts ASC
            LIMIT 1
            "#,
            params![provider.as_str(), first_observed_ts],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    if let Some(existing_from) = existing {
        if bootstrap_ts < existing_from {
            tx.execute(
                r#"
                UPDATE account_timeline
                SET from_ts = ?3
                WHERE provider = ?1 AND from_ts = ?2
                "#,
                params![provider.as_str(), existing_from, bootstrap_ts],
            )?;
            return Ok(true);
        }
        return Ok(false);
    }
    insert_timeline_row(
        tx,
        provider,
        &account_key,
        &bootstrap_ts,
        Some(&first_observed_ts),
        0,
        true,
    )?;
    Ok(true)
}

fn uncertainty_width(previous_poll_at: Option<OffsetDateTime>, observed_at: OffsetDateTime) -> i64 {
    previous_poll_at
        .filter(|previous| *previous <= observed_at)
        .map(|previous| (observed_at - previous).whole_milliseconds())
        .and_then(|milliseconds| i64::try_from(milliseconds).ok())
        .unwrap_or(0)
}

fn format_timestamp(timestamp: OffsetDateTime) -> Result<String> {
    timestamp
        .to_offset(time::UtcOffset::UTC)
        .format(DB_TIMESTAMP_FORMAT)
        .context("failed to format usage timestamp")
}

fn parse_timestamp(timestamp: &str) -> Result<OffsetDateTime> {
    OffsetDateTime::parse(timestamp, &Rfc3339)
        .with_context(|| format!("invalid usage timestamp {timestamp:?}"))
}

pub fn read_claude_identity(path: &Path) -> Result<Option<AccountIdentity>> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()))
        }
    };
    let root: Value = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    let Some(account) = root.get("oauthAccount") else {
        return Ok(None);
    };
    let external_id = required_json_string(account, "accountUuid", path)?;
    Ok(Some(AccountIdentity {
        provider: Provider::Claude,
        external_id,
        label: json_string(account, "emailAddress"),
        plan_tier: json_string(account, "organizationRateLimitTier"),
        extra_usage_enabled: account.get("hasExtraUsageEnabled").and_then(Value::as_bool),
    }))
}

pub fn read_codex_identity(path: &Path) -> Result<Option<AccountIdentity>> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()))
        }
    };
    let root: Value = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    if root.get("auth_mode").and_then(Value::as_str) != Some("chatgpt") {
        return Ok(None);
    }
    let tokens = root
        .get("tokens")
        .and_then(Value::as_object)
        .with_context(|| format!("{} has chatgpt auth without tokens", path.display()))?;
    let external_id = tokens
        .get("account_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .with_context(|| format!("{} has chatgpt auth without account_id", path.display()))?;
    let claims = tokens
        .get("id_token")
        .and_then(Value::as_str)
        .and_then(decode_jwt_claims);
    Ok(Some(AccountIdentity {
        provider: Provider::Codex,
        external_id,
        label: claims
            .as_ref()
            .and_then(|claims| json_string(claims, "email")),
        plan_tier: claims.as_ref().and_then(|claims| {
            claims
                .get("https://api.openai.com/auth")
                .and_then(|auth| json_string(auth, "chatgpt_plan_type"))
                .or_else(|| json_string(claims, "https://api.openai.com/auth.chatgpt_plan_type"))
        }),
        extra_usage_enabled: None,
    }))
}

pub fn read_agy_identity(app_data_dir: &Path) -> Result<Option<AccountIdentity>> {
    let id_path = app_data_dir.join("installation_id");
    let external_id = match fs::read_to_string(&id_path) {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                "default".to_owned()
            } else {
                trimmed.to_owned()
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if app_data_dir.is_dir() {
                "default".to_owned()
            } else {
                return Ok(None);
            }
        }
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", id_path.display()))
        }
    };
    Ok(Some(AccountIdentity {
        provider: Provider::Agy,
        external_id,
        label: None,
        plan_tier: None,
        extra_usage_enabled: None,
    }))
}

fn decode_jwt_claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let decoded = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice(&decoded).ok()
}

fn json_string(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn required_json_string(value: &Value, key: &str, path: &Path) -> Result<String> {
    json_string(value, key)
        .with_context(|| format!("{} is missing non-empty {key}", path.display()))
}

pub struct AgyPollConfig {
    pub app_data_dir: PathBuf,
    pub command: String,
    pub poll_interval: Duration,
    pub active_check: Arc<dyn Fn(OffsetDateTime) -> bool + Send + Sync>,
}

impl fmt::Debug for AgyPollConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgyPollConfig")
            .field("app_data_dir", &self.app_data_dir)
            .field("command", &self.command)
            .field("poll_interval", &self.poll_interval)
            .finish()
    }
}

#[derive(Debug)]
pub struct IdentityPoller {
    store: UsageIdentityStore,
    burn_store: UsageBurnStore,
    claude_identity_path: PathBuf,
    codex_identity_path: PathBuf,
    agy_config: Option<AgyPollConfig>,
    last_successful_poll: Mutex<BTreeMap<Provider, OffsetDateTime>>,
    last_agy_usage_poll: Mutex<Option<OffsetDateTime>>,
}

impl IdentityPoller {
    pub fn new(
        db_path: impl Into<PathBuf>,
        claude_identity_path: impl Into<PathBuf>,
        codex_identity_path: impl Into<PathBuf>,
    ) -> Result<Self> {
        let db_path = db_path.into();
        Ok(Self {
            store: UsageIdentityStore::new(&db_path)?,
            burn_store: UsageBurnStore::new(&db_path)?,
            claude_identity_path: claude_identity_path.into(),
            codex_identity_path: codex_identity_path.into(),
            agy_config: None,
            last_successful_poll: Mutex::new(BTreeMap::new()),
            last_agy_usage_poll: Mutex::new(None),
        })
    }

    pub fn with_agy(mut self, config: AgyPollConfig) -> Self {
        self.agy_config = Some(config);
        self
    }

    pub fn store(&self) -> &UsageIdentityStore {
        &self.store
    }

    /// Poll identity files at one shared observation instant. Provider
    /// failures are returned independently so one malformed file cannot prevent
    /// the other providers' timelines from advancing.
    pub fn poll_once(&self, observed_at: OffsetDateTime) -> Vec<(Provider, anyhow::Error)> {
        let mut errors = Vec::new();
        let claude_polled = self.poll_provider(
            Provider::Claude,
            observed_at,
            read_claude_identity(&self.claude_identity_path),
            &mut errors,
        );
        self.poll_provider(
            Provider::Codex,
            observed_at,
            read_codex_identity(&self.codex_identity_path),
            &mut errors,
        );
        if claude_polled && self.claude_identity_path.exists() {
            if let Err(error) = self
                .burn_store
                .record_claude_json_file(&self.claude_identity_path)
            {
                errors.push((Provider::Claude, error));
            }
        }
        if let Some(agy) = self.agy_config.as_ref() {
            let agy_identity = read_agy_identity(&agy.app_data_dir);
            let has_identity = agy_identity.as_ref().is_ok_and(Option::is_some);
            self.poll_provider(Provider::Agy, observed_at, agy_identity, &mut errors);
            let should_poll_usage = {
                let mut last = self
                    .last_agy_usage_poll
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let interval = time::Duration::seconds(agy.poll_interval.as_secs() as i64);
                let due = last.is_none_or(|previous| observed_at - previous >= interval);
                if due && (agy.active_check)(observed_at) {
                    *last = Some(observed_at);
                    true
                } else {
                    false
                }
            };
            if should_poll_usage {
                if !has_identity {
                    self.poll_provider(
                        Provider::Agy,
                        observed_at,
                        Ok(Some(AccountIdentity {
                            provider: Provider::Agy,
                            external_id: "default".to_owned(),
                            label: None,
                            plan_tier: None,
                            extra_usage_enabled: None,
                        })),
                        &mut errors,
                    );
                }
                if let Err(error) = self.burn_store.poll_agy_usage(&agy.command, observed_at) {
                    errors.push((Provider::Agy, error));
                }
            }
        }
        errors
    }

    fn poll_provider(
        &self,
        provider: Provider,
        observed_at: OffsetDateTime,
        identity: Result<Option<AccountIdentity>>,
        errors: &mut Vec<(Provider, anyhow::Error)>,
    ) -> bool {
        let identity = match identity {
            Ok(identity) => identity,
            Err(error) => {
                errors.push((provider, error));
                return false;
            }
        };
        let previous = self
            .last_successful_poll
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&provider)
            .copied();
        match self.store.record_observation(
            provider,
            identity.as_ref(),
            observed_at,
            previous,
            None,
        ) {
            Ok(_) => {
                self.last_successful_poll
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(provider, observed_at);
                true
            }
            Err(error) => {
                errors.push((provider, error));
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use rusqlite::Connection;

    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(name: &str) -> Self {
            let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "sm-usage-identity-{name}-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn at(value: &str) -> OffsetDateTime {
        OffsetDateTime::parse(value, &Rfc3339).unwrap()
    }

    fn identity(provider: Provider, external_id: &str) -> AccountIdentity {
        AccountIdentity {
            provider,
            external_id: external_id.to_owned(),
            label: None,
            plan_tier: None,
            extra_usage_enabled: None,
        }
    }

    #[test]
    fn delayed_metadata_restores_the_first_later_observation_across_restarts() {
        let dir = TestDir::new("metadata-delayed");
        let path = dir.0.join("usage.db");
        UsageIdentityStore::new(&path).unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE expected_metadata (observed_at TEXT PRIMARY KEY, plan_tier TEXT, extra_usage_enabled INTEGER)").unwrap();
        let start = at("2026-08-10T12:00:00Z");
        // Include repeated polls within an hour, across hours, overwrites at an
        // existing timestamp, and a backfill before the earliest observation.
        for (seconds, tier, enabled) in [
            (0, "max", false),
            (60, "max", false),
            (120, "max", false),
            (3600, "max", false),
            (7200, "max", false),
            (30, "max", true),
            (1800, "pro", true),
            (5400, "pro", true),
            (60, "pro", false),
            (-30, "pro", true),
            (7200, "max", true),
            (3600, "max", true),
        ] {
            let store = UsageIdentityStore::new(&path).unwrap();
            let mut account = identity(Provider::Claude, "one");
            account.plan_tier = Some(tier.into());
            account.extra_usage_enabled = Some(enabled);
            let timestamp = format_timestamp(start + time::Duration::seconds(seconds)).unwrap();
            store
                .ensure_account(&account, start + time::Duration::seconds(seconds))
                .unwrap();
            conn.execute("INSERT INTO expected_metadata VALUES (?1, ?2, ?3) ON CONFLICT(observed_at) DO UPDATE SET plan_tier = excluded.plan_tier, extra_usage_enabled = excluded.extra_usage_enabled", params![timestamp, tier, enabled]).unwrap();
            for probe in [
                -60, -30, 0, 29, 30, 59, 60, 61, 119, 120, 121, 1799, 1800, 3599, 3600, 5400, 7199,
                7200, 8000,
            ] {
                let timestamp = format_timestamp(start + time::Duration::seconds(probe)).unwrap();
                let read = |table: &str| {
                    conn.query_row(&format!(
                    "SELECT plan_tier, extra_usage_enabled FROM {table} WHERE observed_at = COALESCE((SELECT MAX(observed_at) FROM {table} WHERE observed_at <= ?1), (SELECT MIN(observed_at) FROM {table}))"
                ), [&timestamp], |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))).unwrap()
                };
                assert_eq!(
                    read("account_metadata_history"),
                    read("expected_metadata"),
                    "after observation at {seconds}, reading at {probe}"
                );
            }
        }
    }

    #[test]
    fn identical_polls_and_ensures_keep_one_metadata_row() {
        let dir = TestDir::new("metadata-dedupe");
        let store = UsageIdentityStore::new(dir.0.join("usage.db")).unwrap();
        let mut account = identity(Provider::Claude, "one");
        account.plan_tier = Some("max".into());
        account.extra_usage_enabled = Some(false);
        let start = at("2026-08-10T12:00:00Z");
        for i in 0..100 {
            let observed = start + time::Duration::seconds(i);
            store
                .record_observation(Provider::Claude, Some(&account), observed, None, None)
                .unwrap();
            store.ensure_account(&account, observed).unwrap();
            store.ensure_local_account(observed).unwrap();
        }
        let conn = store.open().unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM account_metadata_history", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 2); // One Claude row and one local row.
        account.extra_usage_enabled = Some(true);
        store
            .ensure_account(&account, start + time::Duration::seconds(100))
            .unwrap();
        let rows = conn.prepare("SELECT observed_at, extra_usage_enabled FROM account_metadata_history WHERE account_key = 'claude:one' ORDER BY observed_at").unwrap()
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))).unwrap()
            .collect::<rusqlite::Result<Vec<_>>>().unwrap();
        assert_eq!(
            rows,
            vec![
                (format_timestamp(start).unwrap(), false),
                (
                    format_timestamp(start + time::Duration::seconds(100)).unwrap(),
                    true
                )
            ]
        );
    }

    #[test]
    fn usage_db_uses_wal_and_creates_identity_schema() {
        let dir = TestDir::new("schema");
        let db_path = dir.0.join("usage.db");
        UsageIdentityStore::new(&db_path).unwrap();
        let conn = Connection::open(db_path).unwrap();
        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(journal_mode, "wal");
        let tables = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            tables,
            vec![
                "account_metadata_history",
                "account_metadata_observation_hours",
                "account_timeline",
                "accounts"
            ]
        );
    }

    #[test]
    fn existing_accounts_schema_adds_extra_usage_without_losing_rows() {
        let dir = TestDir::new("extra-usage-migration");
        let db_path = dir.0.join("usage.db");
        let connection = Connection::open(&db_path).unwrap();
        connection
            .execute_batch(
                r#"
                CREATE TABLE accounts (
                  account_key TEXT PRIMARY KEY,
                  provider TEXT NOT NULL,
                  external_id TEXT NOT NULL,
                  label TEXT,
                  plan_tier TEXT,
                  first_seen TEXT NOT NULL,
                  last_seen TEXT NOT NULL
                );
                INSERT INTO accounts VALUES (
                  'claude:existing', 'claude', 'existing', NULL, 'max',
                  '2026-08-10T00:00:00Z', '2026-08-10T00:00:00Z'
                );
                "#,
            )
            .unwrap();
        drop(connection);

        UsageIdentityStore::new(&db_path).unwrap();

        let connection = Connection::open(db_path).unwrap();
        let columns = connection
            .prepare("PRAGMA table_info(accounts)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(columns.iter().any(|column| column == "extra_usage_enabled"));
        let rows: i64 = connection
            .query_row("SELECT COUNT(*) FROM accounts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[test]
    fn parses_claude_and_codex_stable_identity_surfaces() {
        let dir = TestDir::new("parse");
        let claude_path = dir.0.join("claude.json");
        fs::write(
            &claude_path,
            r#"{"oauthAccount":{"accountUuid":"claude-uuid","emailAddress":"c@example.com","organizationUuid":"org-uuid","organizationRateLimitTier":"default_claude_max_20x","hasExtraUsageEnabled":true}}"#,
        )
        .unwrap();
        let claude = read_claude_identity(&claude_path).unwrap().unwrap();
        assert_eq!(claude.account_key(), "claude:claude-uuid");
        assert_eq!(claude.label.as_deref(), Some("c@example.com"));
        assert_eq!(claude.plan_tier.as_deref(), Some("default_claude_max_20x"));
        assert_eq!(claude.extra_usage_enabled, Some(true));

        let claims = URL_SAFE_NO_PAD.encode(
            br#"{"email":"x@example.com","https://api.openai.com/auth":{"chatgpt_plan_type":"pro"}}"#,
        );
        let codex_path = dir.0.join("auth.json");
        fs::write(
            &codex_path,
            format!(
                r#"{{"auth_mode":"chatgpt","tokens":{{"account_id":"codex-account","id_token":"e30.{claims}.sig","access_token":"not-read","refresh_token":"not-read"}}}}"#
            ),
        )
        .unwrap();
        let codex = read_codex_identity(&codex_path).unwrap().unwrap();
        assert_eq!(codex.account_key(), "codex:codex-account");
        assert_eq!(codex.label.as_deref(), Some("x@example.com"));
        assert_eq!(codex.plan_tier.as_deref(), Some("pro"));
    }

    #[test]
    fn timeline_join_is_half_open_and_marks_the_earlier_side_uncertain() {
        let dir = TestDir::new("switch");
        let store = UsageIdentityStore::new(dir.0.join("usage.db")).unwrap();
        let account_a = identity(Provider::Claude, "a");
        let account_b = identity(Provider::Claude, "b");
        let first = at("2026-08-10T09:59:30Z");
        let previous_poll = at("2026-08-10T10:00:00Z");
        let switch_observed = at("2026-08-10T10:00:30Z");
        store
            .record_observation(Provider::Claude, Some(&account_a), first, None, None)
            .unwrap();
        store
            .record_observation(
                Provider::Claude,
                Some(&account_a),
                previous_poll,
                Some(first),
                None,
            )
            .unwrap();
        let outcome = store
            .record_observation(
                Provider::Claude,
                Some(&account_b),
                switch_observed,
                Some(previous_poll),
                None,
            )
            .unwrap();
        assert_eq!(
            outcome,
            ObservationOutcome::Switched {
                previous_account_key: "claude:a".to_owned(),
                account_key: "claude:b".to_owned(),
                uncertainty_ms: 30_000,
            }
        );

        let before = store
            .account_at(Provider::Claude, at("2026-08-10T09:59:59Z"))
            .unwrap()
            .unwrap();
        assert_eq!(before.account_key, "claude:a");
        assert!(!before.is_uncertain);

        let inside = store
            .account_at(Provider::Claude, at("2026-08-10T10:00:15Z"))
            .unwrap()
            .unwrap();
        assert_eq!(inside.account_key, "claude:a");
        assert!(inside.is_uncertain);

        let boundary = store
            .account_at(Provider::Claude, switch_observed)
            .unwrap()
            .unwrap();
        assert_eq!(boundary.account_key, "claude:b");
        assert!(!boundary.is_uncertain);
    }

    #[test]
    fn switch_uncertainty_uses_persisted_last_seen_after_restart() {
        let dir = TestDir::new("restart-switch");
        let db_path = dir.0.join("usage.db");
        UsageIdentityStore::new(&db_path)
            .unwrap()
            .record_observation(
                Provider::Codex,
                Some(&identity(Provider::Codex, "a")),
                at("2026-08-10T10:00:00Z"),
                None,
                None,
            )
            .unwrap();

        let reopened = UsageIdentityStore::new(&db_path).unwrap();
        let outcome = reopened
            .record_observation(
                Provider::Codex,
                Some(&identity(Provider::Codex, "b")),
                at("2026-08-10T10:00:30Z"),
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            outcome,
            ObservationOutcome::Switched {
                previous_account_key: "codex:a".to_owned(),
                account_key: "codex:b".to_owned(),
                uncertainty_ms: 30_000,
            }
        );
    }

    #[test]
    fn bootstrap_is_assumed_until_the_first_observed_poll() {
        let dir = TestDir::new("bootstrap");
        let store = UsageIdentityStore::new(dir.0.join("usage.db")).unwrap();
        let observed = at("2026-08-10T12:00:00Z");
        let earliest = at("2026-08-04T12:00:00Z");
        store
            .record_observation(
                Provider::Codex,
                Some(&identity(Provider::Codex, "a")),
                observed,
                None,
                Some(earliest),
            )
            .unwrap();

        let assumed = store
            .account_at(Provider::Codex, at("2026-08-06T12:00:00Z"))
            .unwrap()
            .unwrap();
        assert_eq!(assumed.account_key, "codex:a");
        assert!(assumed.is_assumed);
        let real = store
            .account_at(Provider::Codex, observed)
            .unwrap()
            .unwrap();
        assert_eq!(real.account_key, "codex:a");
        assert!(!real.is_assumed);
    }

    #[test]
    fn bootstrap_can_be_added_and_extended_after_the_first_poll() {
        let dir = TestDir::new("late-bootstrap");
        let store = UsageIdentityStore::new(dir.0.join("usage.db")).unwrap();
        let observed = at("2026-08-10T12:00:00Z");
        store
            .record_observation(
                Provider::Claude,
                Some(&identity(Provider::Claude, "a")),
                observed,
                None,
                None,
            )
            .unwrap();
        assert!(store
            .ensure_bootstrap_interval(Provider::Claude, at("2026-08-09T12:00:00Z"))
            .unwrap());
        assert!(store
            .ensure_bootstrap_interval(Provider::Claude, at("2026-08-08T12:00:00Z"))
            .unwrap());
        assert!(!store
            .ensure_bootstrap_interval(Provider::Claude, at("2026-08-09T00:00:00Z"))
            .unwrap());
        assert!(
            store
                .account_at(Provider::Claude, at("2026-08-08T12:00:00Z"))
                .unwrap()
                .unwrap()
                .is_assumed
        );
    }

    #[test]
    fn codex_file_absence_closes_the_current_half_open_interval() {
        let dir = TestDir::new("logout");
        let store = UsageIdentityStore::new(dir.0.join("usage.db")).unwrap();
        let logged_in = at("2026-08-10T12:00:00Z");
        let logged_out = at("2026-08-10T12:00:30Z");
        store
            .record_observation(
                Provider::Codex,
                Some(&identity(Provider::Codex, "a")),
                logged_in,
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            store
                .record_observation(Provider::Codex, None, logged_out, Some(logged_in), None,)
                .unwrap(),
            ObservationOutcome::LoggedOut {
                previous_account_key: "codex:a".to_owned()
            }
        );
        assert!(store
            .account_at(Provider::Codex, logged_out)
            .unwrap()
            .is_none());
    }

    #[test]
    fn poller_ingests_both_providers_and_keeps_failures_independent() {
        let dir = TestDir::new("poller");
        let claude_path = dir.0.join("claude.json");
        let codex_path = dir.0.join("auth.json");
        fs::write(
            &claude_path,
            r#"{"oauthAccount":{"accountUuid":"claude-a"}}"#,
        )
        .unwrap();
        fs::write(
            &codex_path,
            r#"{"auth_mode":"chatgpt","tokens":{"account_id":"codex-a"}}"#,
        )
        .unwrap();
        let poller = IdentityPoller::new(
            dir.0.join("usage.db"),
            claude_path.clone(),
            codex_path.clone(),
        )
        .unwrap();
        assert!(poller.poll_once(at("2026-08-10T12:00:00Z")).is_empty());
        assert_eq!(
            poller
                .store()
                .account_at(Provider::Claude, at("2026-08-10T12:00:00Z"))
                .unwrap()
                .unwrap()
                .account_key,
            "claude:claude-a"
        );
        assert_eq!(
            poller
                .store()
                .account_at(Provider::Codex, at("2026-08-10T12:00:00Z"))
                .unwrap()
                .unwrap()
                .account_key,
            "codex:codex-a"
        );

        fs::write(&claude_path, "not-json").unwrap();
        fs::write(
            &codex_path,
            r#"{"auth_mode":"chatgpt","tokens":{"account_id":"codex-b"}}"#,
        )
        .unwrap();
        let errors = poller.poll_once(at("2026-08-10T12:00:30Z"));
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].0, Provider::Claude);
        assert_eq!(
            poller
                .store()
                .account_at(Provider::Claude, at("2026-08-10T12:00:30Z"))
                .unwrap()
                .unwrap()
                .account_key,
            "claude:claude-a"
        );
        assert_eq!(
            poller
                .store()
                .account_at(Provider::Codex, at("2026-08-10T12:00:30Z"))
                .unwrap()
                .unwrap()
                .account_key,
            "codex:codex-b"
        );
    }

    #[test]
    fn reads_agy_installation_id_with_default_fallback() {
        let dir = TestDir::new("agy-id");
        let missing = dir.0.join("missing");
        assert!(read_agy_identity(&missing).unwrap().is_none());

        let app_dir = dir.0.join("antigravity-cli");
        fs::create_dir_all(&app_dir).unwrap();
        let fallback = read_agy_identity(&app_dir).unwrap().unwrap();
        assert_eq!(fallback.account_key(), "agy:default");

        fs::write(
            app_dir.join("installation_id"),
            "  62400aa5-ee14-4219-94b4-4e6b32317133 \n",
        )
        .unwrap();
        let uuid = read_agy_identity(&app_dir).unwrap().unwrap();
        assert_eq!(
            uuid.account_key(),
            "agy:62400aa5-ee14-4219-94b4-4e6b32317133"
        );

        fs::write(app_dir.join("installation_id"), "   \n").unwrap();
        let empty_fallback = read_agy_identity(&app_dir).unwrap().unwrap();
        assert_eq!(empty_fallback.account_key(), "agy:default");
    }

    #[test]
    fn poller_throttles_agy_usage_poll_and_requires_active_seat() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicBool;

        let dir = TestDir::new("agy-poll");
        let claude_path = dir.0.join("claude.json");
        let codex_path = dir.0.join("auth.json");
        fs::write(&claude_path, "{}").unwrap();
        let agy_dir = dir.0.join("agy");
        fs::create_dir_all(&agy_dir).unwrap();
        fs::write(
            agy_dir.join("installation_id"),
            "62400aa5-ee14-4219-94b4-4e6b32317133\n",
        )
        .unwrap();

        let count_file = dir.0.join("invocations.txt");
        let stub = dir.0.join("agy-stub");
        fs::write(
            &stub,
            format!(
                r#"#!/bin/sh
echo "1" >> "{}"
cat <<'JSON'
{{"status":"SUCCESS","command":{{"name":"usage","data":{{"groups":[{{"name":"Gemini Models","buckets":[{{"id":"gemini-weekly","window":"weekly","remaining_fraction":0.9,"reset_time":"2026-12-13T19:18:12Z"}}]}}]}}}}}}
JSON
"#,
                count_file.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();

        let active = Arc::new(AtomicBool::new(false));
        let active_flag = active.clone();
        let db_path = dir.0.join("usage.db");
        let poller = IdentityPoller::new(&db_path, claude_path, codex_path)
            .unwrap()
            .with_agy(AgyPollConfig {
                app_data_dir: agy_dir,
                command: stub.to_string_lossy().into_owned(),
                poll_interval: Duration::from_secs(300),
                active_check: Arc::new(move |_| active_flag.load(Ordering::Relaxed)),
            });

        // Inactive: identity is recorded, but `agy usage --json` is not called.
        assert!(poller.poll_once(at("2026-12-06T19:00:00Z")).is_empty());
        assert!(!count_file.exists());
        assert_eq!(
            poller
                .store()
                .account_at(Provider::Agy, at("2026-12-06T19:00:00Z"))
                .unwrap()
                .unwrap()
                .account_key,
            "agy:62400aa5-ee14-4219-94b4-4e6b32317133"
        );

        // Active: first poll executes `agy usage --json`.
        active.store(true, Ordering::Relaxed);
        assert!(poller.poll_once(at("2026-12-06T19:01:00Z")).is_empty());
        assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);

        // Within 300s cadence: skipped.
        assert!(poller.poll_once(at("2026-12-06T19:04:00Z")).is_empty());
        assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);

        // After 300s cadence: polls again.
        assert!(poller.poll_once(at("2026-12-06T19:06:00Z")).is_empty());
        assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 2);
    }
}

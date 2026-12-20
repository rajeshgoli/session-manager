//! Cloudflare side of doc sharing (sm#2865, appendix C): keeps the
//! `sm-share reviewers` Access policy's include list equal to the owner's
//! email plus the emails of every active share, and frees a reviewer's Zero
//! Trust seat once their last share ends.
//!
//! sm's own per-request check is authoritative; Cloudflare is the outer
//! wall. So a new email enters the policy *before* its share row commits
//! (fail closed), and a revoke commits first and cleans Cloudflare up after
//! (retrying until it succeeds).
//!
//! One background loop owns the timing: it wakes at the earliest share end
//! date (re-reading it whenever a share changes), runs a drift check once a
//! day and at start, and retries failed writes with backoff (1, 5, 15, 60
//! minutes, then hourly). Every run is the same reconcile: read the policy,
//! write the desired set if it differs, release seats.

use std::{
    collections::BTreeSet,
    sync::{
        atomic::{AtomicBool, AtomicI64, Ordering},
        Arc, Mutex,
    },
};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use time::{Duration, OffsetDateTime};
use tokio::sync::Notify;

use crate::config::AppConfig;
use crate::owner_docs::{OwnerDocShare, OwnerDocStore, ShareRecipient};

/// Serializes every write of the share policy in this process, and keeps a
/// share's Cloudflare write and its row commit together.
static POLICY_LOCK: Mutex<()> = Mutex::new(());

/// Retry delays after a failed write: 1, 5, 15, 60 minutes, then hourly.
pub fn retry_delay(attempt: u32) -> Duration {
    const MINUTES: [i64; 4] = [1, 5, 15, 60];
    Duration::minutes(MINUTES[(attempt as usize).min(MINUTES.len() - 1)])
}

pub const DRIFT_CHECK_EVERY: Duration = Duration::days(1);

/// A refused or failed Cloudflare call. `unauthorized` marks a token that
/// lacks the permission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessApiError {
    pub unauthorized: bool,
    pub message: String,
}

impl std::fmt::Display for AccessApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AccessApiError {}

/// The Cloudflare calls sharing makes. The live implementation is
/// [`CloudflareShareApi`]; tests use an in-memory fake.
pub trait ShareAccessApi: Send + Sync {
    /// The `sm-share reviewers` policy object (the API's `result`).
    fn get_policy(&self) -> Result<Value, AccessApiError>;
    /// Replace the policy with `payload` (an update body).
    fn put_policy(&self, payload: Value) -> Result<(), AccessApiError>;
    /// The Zero Trust seat of the Access user with this email; `None` when
    /// no such user exists or they hold no seat.
    fn find_seat(&self, email: &str) -> Result<Option<String>, AccessApiError>;
    fn release_seat(&self, seat_uid: &str) -> Result<(), AccessApiError>;
}

/// The live Cloudflare API, from `cloudflare_access` in the installed config.
///
/// Endpoints, checked against developers.cloudflare.com/api on 2026-12-20:
/// - policy: `GET`/`PUT /accounts/{account_id}/access/policies/{policy_id}`
///   (a reusable policy, as the owner's other Access policies are);
/// - seats (appendix C4): `GET /accounts/{account_id}/access/users?email=`
///   gives each user's `seat_uid`, and
///   `PATCH /accounts/{account_id}/access/seats` with
///   `[{"seat_uid", "access_seat": false, "gateway_seat": false}]` removes
///   the user from their seat. Both need *Access: Users Write* (or *Zero
///   Trust: Seats Write* plus a users read permission).
pub struct CloudflareShareApi {
    pub account_id: String,
    pub policy_id: String,
    pub api_token: String,
}

impl CloudflareShareApi {
    pub fn from_config(config: &AppConfig) -> Option<Self> {
        let access = &config.cloudflare_access;
        let field = |value: &Option<String>| {
            value
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        Some(Self {
            account_id: field(&access.account_id)?,
            policy_id: field(&access.share_policy_id)?,
            api_token: field(&access.api_token)?,
        })
    }

    fn agent() -> ureq::Agent {
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(std::time::Duration::from_secs(20)))
            .build()
            .into()
    }

    fn account_url(&self, path: &str) -> String {
        format!(
            "https://api.cloudflare.com/client/v4/accounts/{}{path}",
            self.account_id
        )
    }

    fn call(&self, method: &str, url: &str, body: Option<Value>) -> Result<Value, AccessApiError> {
        let agent = Self::agent();
        let auth = format!("Bearer {}", self.api_token);
        let response = match (method, body) {
            ("GET", _) => agent.get(url).header("Authorization", &auth).call(),
            (method, Some(body)) => {
                let request = match method {
                    "PUT" => agent.put(url),
                    "PATCH" => agent.patch(url),
                    _ => agent.post(url),
                };
                request
                    .header("Authorization", &auth)
                    .header("Content-Type", "application/json")
                    .send(body.to_string().as_bytes())
            }
            (method, None) => {
                return Err(AccessApiError {
                    unauthorized: false,
                    message: format!("{method} {url} needs a body"),
                })
            }
        };
        let mut response = response.map_err(|error| AccessApiError {
            unauthorized: false,
            message: format!("Cloudflare API request failed: {error}"),
        })?;
        let status = response.status().as_u16();
        let text = response.body_mut().read_to_string().unwrap_or_default();
        let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status < 400 && value.get("success").and_then(Value::as_bool) == Some(true) {
            return Ok(value);
        }
        let auth_code = value["errors"].as_array().is_some_and(|errors| {
            errors.iter().any(|error| {
                matches!(error["code"].as_i64(), Some(10000 | 1010))
                    || error["error"].as_str() == Some("auth.forbidden")
            })
        });
        Err(AccessApiError {
            unauthorized: matches!(status, 401 | 403) || auth_code,
            message: format!(
                "Cloudflare API {method} answered {status}: {}",
                value["errors"]
            ),
        })
    }
}

impl ShareAccessApi for CloudflareShareApi {
    fn get_policy(&self) -> Result<Value, AccessApiError> {
        let url = self.account_url(&format!("/access/policies/{}", self.policy_id));
        let value = self.call("GET", &url, None)?;
        Ok(value.get("result").cloned().unwrap_or(Value::Null))
    }

    fn put_policy(&self, payload: Value) -> Result<(), AccessApiError> {
        let url = self.account_url(&format!("/access/policies/{}", self.policy_id));
        self.call("PUT", &url, Some(payload)).map(|_| ())
    }

    fn find_seat(&self, email: &str) -> Result<Option<String>, AccessApiError> {
        let url = format!(
            "{}?email={}",
            self.account_url("/access/users"),
            query_escape(email)
        );
        let value = self.call("GET", &url, None)?;
        // The filter's matching rule is undocumented: keep exact matches.
        Ok(value["result"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|user| {
                user["email"]
                    .as_str()
                    .is_some_and(|found| found.eq_ignore_ascii_case(email))
            })
            .filter(|user| {
                user["access_seat"].as_bool() != Some(false)
                    || user["gateway_seat"].as_bool() == Some(true)
            })
            .find_map(|user| user["seat_uid"].as_str().map(str::to_owned))
            .filter(|seat| !seat.is_empty()))
    }

    fn release_seat(&self, seat_uid: &str) -> Result<(), AccessApiError> {
        let url = self.account_url("/access/seats");
        self.call(
            "PATCH",
            &url,
            Some(json!([{"seat_uid": seat_uid, "access_seat": false, "gateway_seat": false}])),
        )
        .map(|_| ())
    }
}

fn query_escape(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// Stands in when the config lacks the ids or token: every call fails, so
/// a share fails closed and a revoke reports `cloudflare_pending`.
pub struct UnconfiguredShareApi;

impl UnconfiguredShareApi {
    fn error() -> AccessApiError {
        AccessApiError {
            unauthorized: false,
            message: "cloudflare_access.account_id, share_policy_id or api_token is missing"
                .to_owned(),
        }
    }
}

impl ShareAccessApi for UnconfiguredShareApi {
    fn get_policy(&self) -> Result<Value, AccessApiError> {
        Err(Self::error())
    }
    fn put_policy(&self, _: Value) -> Result<(), AccessApiError> {
        Err(Self::error())
    }
    fn find_seat(&self, _: &str) -> Result<Option<String>, AccessApiError> {
        Err(Self::error())
    }
    fn release_seat(&self, _: &str) -> Result<(), AccessApiError> {
        Err(Self::error())
    }
}

pub fn share_api_from_config(config: &AppConfig) -> Arc<dyn ShareAccessApi> {
    match CloudflareShareApi::from_config(config) {
        Some(api) => Arc::new(api),
        None => Arc::new(UnconfiguredShareApi),
    }
}

/// Doc sharing is on: `cloudflare_access.share.enabled`.
pub fn sharing_enabled(config: &AppConfig) -> bool {
    config.cloudflare_access.share.enabled
}

/// The owner's email: the first entry of the Google owner allowlist.
pub fn owner_email(config: &AppConfig) -> Option<String> {
    config
        .google_auth
        .allowlist_emails
        .iter()
        .map(|email| email.trim().to_lowercase())
        .find(|email| !email.is_empty())
}

/// The include list the policy must hold now: the owner's email and the
/// emails of all active shares. The owner is always there, so the policy
/// is never empty and the owner can preview reviewer pages.
pub fn desired_emails(
    config: &AppConfig,
    store: &OwnerDocStore,
    now: OffsetDateTime,
) -> Result<BTreeSet<String>> {
    let owner = owner_email(config).context(
        "google_auth.allowlist_emails is empty: the share policy needs the owner's email",
    )?;
    let mut desired = store.active_share_emails(now)?;
    desired.insert(owner);
    Ok(desired)
}

/// The policy's include emails. Any include entry that is not an email is
/// an error: sm owns this policy and will not overwrite rules it did not
/// write.
pub fn policy_emails(policy: &Value) -> Result<BTreeSet<String>> {
    let include = policy
        .get("include")
        .and_then(Value::as_array)
        .context("Cloudflare share policy has no include list")?;
    let mut emails = BTreeSet::new();
    for rule in include {
        let email = rule
            .as_object()
            .filter(|rule| rule.len() == 1)
            .and_then(|rule| rule.get("email"))
            .and_then(|email| email.get("email"))
            .and_then(Value::as_str);
        match email {
            Some(email) => {
                emails.insert(email.trim().to_lowercase());
            }
            None => bail!(
                "Cloudflare share policy holds a non-email include rule {rule}; \
                 sm owns that policy and will not overwrite it"
            ),
        }
    }
    Ok(emails)
}

/// GET-modify-PUT the policy so its include list is exactly `desired`.
/// Writes only when the list differs. Caller holds `POLICY_LOCK`.
fn write_desired_locked(api: &dyn ShareAccessApi, desired: &BTreeSet<String>) -> Result<bool> {
    if desired.is_empty() {
        bail!("refusing to write an empty share policy");
    }
    let mut policy = api.get_policy()?;
    if policy_emails(&policy)? == *desired {
        return Ok(false);
    }
    let include: Vec<Value> = desired
        .iter()
        .map(|email| json!({"email": {"email": email}}))
        .collect();
    policy
        .as_object_mut()
        .context("Cloudflare share policy is not an object")?
        .insert("include".to_owned(), Value::Array(include));
    api.put_policy(crate::mobile_devices::policy_update_payload(policy)?)?;
    Ok(true)
}

fn lock_policy() -> std::sync::MutexGuard<'static, ()> {
    POLICY_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

/// What a reconcile did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileOutcome {
    pub policy_written: bool,
    pub seats_released: Vec<String>,
}

/// Writes the desired include list if the policy differs (a hand edit, an
/// expiry, a revoke whose write failed), then releases seats.
pub fn reconcile(
    config: &AppConfig,
    store: &OwnerDocStore,
    api: &dyn ShareAccessApi,
    now: OffsetDateTime,
) -> Result<ReconcileOutcome> {
    // Seat release stays under the lock: a share created or renewed in
    // between would otherwise lose its seat and get marked released.
    let _lock = lock_policy();
    let desired = desired_emails(config, store, now)?;
    let policy_written = write_desired_locked(api, &desired)?;
    let seats_released = release_seats(store, api, &desired, now);
    Ok(ReconcileOutcome {
        policy_written,
        seats_released,
    })
}

/// Last unix day a seat-scope refusal was logged; once a day is enough.
static SEAT_REFUSAL_LOGGED_DAY: AtomicI64 = AtomicI64::new(-1);

/// Appendix C4: for each email that left the desired set and still has a
/// share without `seat_released_at`, remove that Access user's seat. A
/// token without the permission is logged once a day and left; the share
/// is already dead at the origin. Returns the emails released. Caller
/// holds `POLICY_LOCK`.
pub fn release_seats(
    store: &OwnerDocStore,
    api: &dyn ShareAccessApi,
    desired: &BTreeSet<String>,
    now: OffsetDateTime,
) -> Vec<String> {
    let emails = match store.share_seats_to_release(desired) {
        Ok(emails) => emails,
        Err(error) => {
            eprintln!("Doc share seat release: listing shares failed: {error:#}");
            return Vec::new();
        }
    };
    let mut released = Vec::new();
    for email in emails {
        let result = api.find_seat(&email).and_then(|seat| match seat {
            Some(seat) => api.release_seat(&seat),
            None => Ok(()),
        });
        match result {
            Ok(()) => {
                if let Err(error) = store.mark_share_seat_released(&email, now) {
                    eprintln!("Doc share seat release: recording failed: {error:#}");
                    continue;
                }
                released.push(email);
            }
            Err(error) if error.unauthorized => {
                let day = now.unix_timestamp().div_euclid(86_400);
                if SEAT_REFUSAL_LOGGED_DAY.swap(day, Ordering::SeqCst) != day {
                    eprintln!(
                        "Doc share seat release refused; the Cloudflare token lacks Access users \
                         permission, so reviewer seats stay counted: {error}"
                    );
                }
                break;
            }
            Err(error) => eprintln!("Doc share seat release for a reviewer failed: {error}"),
        }
    }
    released
}

/// Why a share call failed.
#[derive(Debug)]
pub enum ShareError {
    /// The request is invalid (422).
    Rejected(String),
    /// Cloudflare did not accept the new reviewer; nothing was shared (502).
    Cloudflare(String),
    Other(anyhow::Error),
}

impl From<anyhow::Error> for ShareError {
    fn from(error: anyhow::Error) -> Self {
        match error.downcast::<crate::owner_docs::ShareRejected>() {
            Ok(rejected) => ShareError::Rejected(rejected.0),
            Err(error) => ShareError::Other(error),
        }
    }
}

/// Owner's share or re-share (D2): validates, adds any new email to the
/// Cloudflare policy first, then commits every recipient in one
/// transaction. A re-share to emails already in the policy makes no
/// Cloudflare call. A Cloudflare failure shares nothing.
#[allow(clippy::too_many_arguments)] // One D2 call's inputs plus its context.
pub fn share_doc(
    config: &AppConfig,
    store: &OwnerDocStore,
    api: &dyn ShareAccessApi,
    doc_id: &str,
    commit_sha: &str,
    note: Option<&str>,
    recipients: &[ShareRecipient],
    now: OffsetDateTime,
) -> Result<Vec<OwnerDocShare>, ShareError> {
    let recipients = crate::owner_docs::validate_share_recipients(recipients)?;
    let note = crate::owner_docs::validate_share_note(note)?;
    let _lock = lock_policy();
    store.check_share_upsert(doc_id, commit_sha, &recipients, now)?;
    let current = desired_emails(config, store, now)?;
    let mut desired = current.clone();
    desired.extend(recipients.iter().map(|recipient| recipient.email.clone()));
    if desired != current {
        if let Err(error) = write_desired_locked(api, &desired) {
            eprintln!("Doc share: Cloudflare refused the new reviewer: {error:#}");
            return Err(ShareError::Cloudflare(
                "Cloudflare did not accept the new reviewer; nothing was shared".to_owned(),
            ));
        }
    }
    Ok(store.upsert_shares(doc_id, commit_sha, note.as_deref(), &recipients, now)?)
}

/// When the background loop runs next, and what it owes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncSchedule {
    /// Expiry dates at or before this have been acted on. Starts at the
    /// epoch, so a date that passed while sm was down fires at once.
    pub expiry_checked: OffsetDateTime,
    pub next_drift: OffsetDateTime,
    /// The pending retry: when, and how many have failed before it.
    pub retry: Option<(OffsetDateTime, u32)>,
    /// A change outside the timers (a retraction) wants a run now.
    pub run_requested: bool,
}

impl SyncSchedule {
    /// At server start: the drift check is due now.
    pub fn at_start(now: OffsetDateTime) -> Self {
        Self {
            expiry_checked: OffsetDateTime::UNIX_EPOCH,
            next_drift: now,
            retry: None,
            run_requested: false,
        }
    }

    /// Whether a reconcile is due now, given the store's earliest end date
    /// after `expiry_checked`.
    pub fn due(&self, now: OffsetDateTime, next_expiry: Option<OffsetDateTime>) -> bool {
        self.run_requested
            || next_expiry.is_some_and(|at| at <= now)
            || self.next_drift <= now
            || self.retry.is_some_and(|(at, _)| at <= now)
    }

    /// Book a reconcile run at `now` and its result.
    pub fn ran(&mut self, now: OffsetDateTime, ok: bool) {
        self.expiry_checked = now;
        self.run_requested = false;
        if self.next_drift <= now {
            self.next_drift = now + DRIFT_CHECK_EVERY;
        }
        self.retry = if ok {
            None
        } else {
            let attempt = self.retry.map_or(0, |(_, attempt)| attempt + 1);
            Some((now + retry_delay(attempt), attempt))
        };
    }

    /// A write outside the loop (a revoke) failed: retry from the first
    /// delay unless a retry is already booked.
    pub fn request_retry(&mut self, now: OffsetDateTime) {
        if self.retry.is_none() {
            self.retry = Some((now + retry_delay(0), 0));
        }
    }

    /// When to wake: the earliest of the next end date, the drift check
    /// and the retry.
    pub fn wake_at(&self, next_expiry: Option<OffsetDateTime>) -> OffsetDateTime {
        [
            next_expiry,
            Some(self.next_drift),
            self.retry.map(|(at, _)| at),
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(self.next_drift)
    }
}

/// The sync service the HTTP layer and the loop share.
pub struct DocShareSync {
    api: Arc<dyn ShareAccessApi>,
    schedule: Mutex<SyncSchedule>,
    wake: Notify,
    pending: AtomicBool,
}

impl DocShareSync {
    pub fn new(api: Arc<dyn ShareAccessApi>) -> Self {
        Self {
            api,
            // The epoch, not the wall clock: the first step's drift check
            // is then due whatever clock the caller passes.
            schedule: Mutex::new(SyncSchedule::at_start(OffsetDateTime::UNIX_EPOCH)),
            wake: Notify::new(),
            pending: AtomicBool::new(false),
        }
    }

    pub fn api(&self) -> &dyn ShareAccessApi {
        self.api.as_ref()
    }

    /// A share changed (created, renewed, revoked, retracted, or activity
    /// moved its end date): the loop re-reads the earliest end date.
    pub fn kick(&self) {
        self.wake.notify_one();
    }

    /// A doc was retracted: its shares ended, so reconcile now.
    pub fn run_soon(&self) {
        self.schedule().run_requested = true;
        self.kick();
    }

    /// A Cloudflare write is still owed: the last one failed and a retry
    /// is booked.
    pub fn cloudflare_pending(&self) -> bool {
        self.pending.load(Ordering::SeqCst)
    }

    fn schedule(&self) -> std::sync::MutexGuard<'_, SyncSchedule> {
        self.schedule
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// After a revoke committed (D3): write Cloudflare now. Returns whether
    /// the write is still pending (failed and booked for retry).
    pub fn after_revoke(&self, config: &AppConfig, store: &OwnerDocStore) -> bool {
        let now = OffsetDateTime::now_utc();
        let ok = match reconcile(config, store, self.api.as_ref(), now) {
            Ok(_) => true,
            Err(error) => {
                eprintln!("Doc share revoke: Cloudflare cleanup failed, will retry: {error:#}");
                self.schedule().request_retry(now);
                false
            }
        };
        if ok && self.schedule().retry.is_none() {
            self.pending.store(false, Ordering::SeqCst);
        } else if !ok {
            self.pending.store(true, Ordering::SeqCst);
        }
        self.kick();
        !ok
    }

    /// One pass of the loop at `now`: reconcile if due, book the result,
    /// and return when to wake next.
    pub fn step(
        &self,
        config: &AppConfig,
        store: &OwnerDocStore,
        now: OffsetDateTime,
    ) -> OffsetDateTime {
        let after = self.schedule().expiry_checked;
        let next_expiry = store
            .next_share_expiry_after(after)
            .unwrap_or_else(|error| {
                eprintln!("Doc share sync: reading end dates failed: {error:#}");
                None
            });
        if self.schedule().due(now, next_expiry) {
            let ok = match reconcile(config, store, self.api.as_ref(), now) {
                Ok(_) => true,
                Err(error) => {
                    eprintln!("Doc share sync failed, will retry: {error:#}");
                    false
                }
            };
            self.schedule().ran(now, ok);
            self.pending.store(!ok, Ordering::SeqCst);
        }
        let after = self.schedule().expiry_checked;
        let next_expiry = store.next_share_expiry_after(after).unwrap_or(None);
        self.schedule().wake_at(next_expiry)
    }

    /// Runs the loop until shutdown. Started only when sharing is enabled
    /// and the runtime is on (a scratch server never touches Cloudflare).
    pub async fn run(
        self: Arc<Self>,
        config: Arc<AppConfig>,
        store: OwnerDocStore,
        stopped: impl Fn() -> bool + Send + 'static,
    ) {
        loop {
            if stopped() {
                return;
            }
            let this = self.clone();
            let (config_ref, store_ref) = (config.clone(), store.clone());
            let wake_at = tokio::task::spawn_blocking(move || {
                this.step(&config_ref, &store_ref, OffsetDateTime::now_utc())
            })
            .await
            .unwrap_or_else(|_| OffsetDateTime::now_utc() + Duration::minutes(1));
            let wait = (wake_at - OffsetDateTime::now_utc())
                .clamp(Duration::seconds(1), Duration::hours(1));
            let wait = std::time::Duration::from_secs(wait.whole_seconds().max(1) as u64);
            tokio::select! {
                _ = self.wake.notified() => {}
                _ = tokio::time::sleep(wait) => {}
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;

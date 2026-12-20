//! Store and Cloudflare-sync behaviour of doc shares (sm#2865 appendix J,
//! ticket 1), against an in-memory fake of the Cloudflare policy and seat
//! API.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;

use rand_core::{OsRng, RngCore};
use rusqlite::Connection;

use super::*;
use crate::owner_docs::{
    share_timestamp, validate_share_note, validate_share_recipients, PublishOwnerDoc,
    ShareRejected, SHARE_IDLE,
};

const OWNER: &str = "owner@example.com";

#[derive(Default)]
pub(crate) struct FakeAccess {
    pub(crate) policy: Mutex<Value>,
    pub(crate) puts: Mutex<Vec<Value>>,
    gets: AtomicUsize,
    pub(crate) fail_put: AtomicBool,
    seats: Mutex<BTreeMap<String, String>>,
    released: Mutex<Vec<String>>,
    seats_unauthorized: AtomicBool,
}

impl FakeAccess {
    pub(crate) fn with_emails(emails: &[&str]) -> Arc<Self> {
        let fake = Self::default();
        *fake.policy.lock().unwrap() = json!({
            "id": "pol", "name": "sm-share reviewers", "decision": "allow",
            "include": emails.iter().map(|e| json!({"email": {"email": e}})).collect::<Vec<_>>(),
            "exclude": [], "require": [], "reusable": true,
        });
        Arc::new(fake)
    }

    pub(crate) fn emails(&self) -> BTreeSet<String> {
        policy_emails(&self.policy.lock().unwrap()).unwrap()
    }

    fn put_count(&self) -> usize {
        self.puts.lock().unwrap().len()
    }
}

fn failure(unauthorized: bool) -> AccessApiError {
    AccessApiError {
        unauthorized,
        message: "fake Cloudflare failure".into(),
    }
}

impl ShareAccessApi for FakeAccess {
    fn get_policy(&self) -> Result<Value, AccessApiError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        Ok(self.policy.lock().unwrap().clone())
    }

    fn put_policy(&self, payload: Value) -> Result<(), AccessApiError> {
        if self.fail_put.load(Ordering::SeqCst) {
            return Err(failure(false));
        }
        self.puts.lock().unwrap().push(payload.clone());
        self.policy.lock().unwrap()["include"] = payload["include"].clone();
        Ok(())
    }

    fn find_seat(&self, email: &str) -> Result<Option<String>, AccessApiError> {
        if self.seats_unauthorized.load(Ordering::SeqCst) {
            return Err(failure(true));
        }
        Ok(self.seats.lock().unwrap().get(email).cloned())
    }

    fn release_seat(&self, seat_uid: &str) -> Result<(), AccessApiError> {
        self.released.lock().unwrap().push(seat_uid.to_owned());
        Ok(())
    }
}

struct Fixture {
    store: OwnerDocStore,
    db: PathBuf,
    config: AppConfig,
    doc_id: String,
    commit: String,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(dir) = self.db.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn publish(path: &str, commit: &str) -> PublishOwnerDoc {
    PublishOwnerDoc {
        repo: "acme/widgets".into(),
        path: path.into(),
        pr_number: Some(7),
        session_id: "agent001".into(),
        session_name: None,
        title: "Board letter".into(),
        note: None,
        commit_sha: commit.repeat(40),
        blob_sha: commit.repeat(40),
        review_requested: false,
        checkout_root: None,
    }
}

fn fixture() -> Fixture {
    let dir = std::env::temp_dir().join(format!(
        "sm-doc-shares-{}-{}",
        std::process::id(),
        OsRng.next_u64()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("message_queue.db");
    let store = OwnerDocStore::new(db.clone());
    let published = store
        .publish(publish("docs/working/board.html", "a"), |_| true)
        .unwrap();
    let mut config = AppConfig::default();
    config.google_auth.allowlist_emails = vec![OWNER.into()];
    Fixture {
        store,
        db,
        config,
        doc_id: published.doc.id,
        commit: "a".repeat(40),
    }
}

fn recipient(name: &str, email: &str) -> ShareRecipient {
    ShareRecipient {
        name: name.into(),
        email: email.into(),
    }
}

fn base() -> OffsetDateTime {
    OffsetDateTime::now_utc().replace_nanosecond(0).unwrap()
}

fn rejected_detail(error: anyhow::Error) -> String {
    error
        .downcast::<ShareRejected>()
        .expect("a ShareRejected")
        .0
}

/// Share through the sync path, as D2 does.
fn share(
    f: &Fixture,
    api: &FakeAccess,
    doc_id: &str,
    commit: &str,
    who: (&str, &str),
    at: OffsetDateTime,
) -> OwnerDocShare {
    share_doc(
        &f.config,
        &f.store,
        api,
        doc_id,
        commit,
        None,
        &[recipient(who.0, who.1)],
        at,
    )
    .unwrap()
    .remove(0)
}

// ---- Store ----

#[test]
fn upsert_creates_then_moves_the_same_share_with_a_round_each_time() {
    let f = fixture();
    let t0 = base();
    let alice = f
        .store
        .upsert_shares(
            &f.doc_id,
            &f.commit,
            Some("Section 3"),
            &[recipient("Alice Chen", "alice@example.com")],
            t0,
        )
        .unwrap()
        .remove(0);
    assert!(crate::owner_docs::is_share_id(&alice.id), "{}", alice.id);
    assert_eq!(alice.email, "alice@example.com");
    assert_eq!(alice.note.as_deref(), Some("Section 3"));
    assert_eq!(alice.expires_at, share_timestamp(t0 + SHARE_IDLE));

    let second_commit = "b".repeat(40);
    f.store
        .publish(publish("docs/working/board.html", "b"), |_| true)
        .unwrap();
    let t1 = t0 + Duration::days(6);
    let again = f
        .store
        .upsert_shares(
            &f.doc_id,
            &second_commit,
            None,
            &[recipient("Alice C.", "alice@example.com")],
            t1,
        )
        .unwrap()
        .remove(0);
    assert_eq!(again.id, alice.id, "a re-share moves the same row");
    assert_eq!(again.commit_sha, second_commit);
    assert_eq!(again.name, "Alice C.");
    assert_eq!(again.note, None, "an absent note clears it");
    assert_eq!(again.shared_at, share_timestamp(t1));
    assert_eq!(again.expires_at, share_timestamp(t1 + SHARE_IDLE));
    assert_eq!(again.created_at, alice.created_at);
    assert_eq!(
        f.store.share_round_commits(&alice.id).unwrap(),
        vec![f.commit.clone(), second_commit]
    );
}

#[test]
fn upsert_renews_an_expired_share_in_place() {
    let f = fixture();
    let old = f
        .store
        .upsert_shares(
            &f.doc_id,
            &f.commit,
            None,
            &[recipient("A", "a@example.com")],
            base() - Duration::days(40),
        )
        .unwrap()
        .remove(0);
    let now = base();
    assert!(!f.store.share_is_active(&old, now).unwrap());
    let renewed = f
        .store
        .upsert_shares(
            &f.doc_id,
            &f.commit,
            None,
            &[recipient("A", "a@example.com")],
            now,
        )
        .unwrap()
        .remove(0);
    assert_eq!(renewed.id, old.id);
    assert!(f.store.share_is_active(&renewed, now).unwrap());
}

#[test]
fn recipients_and_upserts_are_validated_and_all_or_nothing() {
    let f = fixture();
    let now = base();
    let many: Vec<_> = (0..21)
        .map(|i| recipient("N", &format!("p{i}@example.com")))
        .collect();
    let cases: Vec<(Vec<ShareRecipient>, &str)> = vec![
        (vec![], "at least one"),
        (many, "at most 20 people at a time"),
        (
            vec![
                recipient("A", "a@example.com"),
                recipient("B", "A@Example.com"),
            ],
            "listed twice",
        ),
        (vec![recipient("A", "not-an-email")], "not an email"),
        (vec![recipient("A", "a@localhost")], "not an email"),
        (vec![recipient("  ", "a@example.com")], "1–80"),
        (vec![recipient(&"x".repeat(81), "a@example.com")], "1–80"),
    ];
    for (recipients, expected) in cases {
        let detail = rejected_detail(validate_share_recipients(&recipients).unwrap_err());
        assert!(detail.contains(expected), "{detail}");
    }
    let valid = validate_share_recipients(&[recipient(" Alice ", " Alice@Example.COM ")]).unwrap();
    assert_eq!(valid, vec![recipient("Alice", "alice@example.com")]);
    let detail = rejected_detail(validate_share_note(Some(&"n".repeat(2001))).unwrap_err());
    assert!(detail.contains("2000"), "{detail}");

    let detail = rejected_detail(
        f.store
            .upsert_shares(
                &f.doc_id,
                &"f".repeat(40),
                None,
                &[recipient("A", "a@example.com")],
                now,
            )
            .unwrap_err(),
    );
    assert!(detail.contains("not a published revision"), "{detail}");

    let twenty: Vec<_> = (0..20)
        .map(|i| recipient("N", &format!("p{i}@example.com")))
        .collect();
    f.store
        .upsert_shares(&f.doc_id, &f.commit, None, &twenty, now)
        .unwrap();
    // A 21st active share is refused, and nothing of that call is written.
    let detail = rejected_detail(
        f.store
            .upsert_shares(
                &f.doc_id,
                &f.commit,
                None,
                &[
                    recipient("Again", "p0@example.com"),
                    recipient("New", "new@example.com"),
                ],
                now,
            )
            .unwrap_err(),
    );
    assert!(detail.contains("at most 20 people at once"), "{detail}");
    let shares = f.store.doc_shares(&f.doc_id).unwrap();
    assert_eq!(shares.len(), 20);
    assert!(shares.iter().all(|s| s.email != "new@example.com"));
    assert!(shares.iter().all(|s| s.name == "N"), "p0 was not renamed");
}

#[test]
fn activity_moves_expiry_hourly_for_the_reviewer_only_and_never_revives() {
    let f = fixture();
    let t0 = base() - Duration::days(2);
    let share = f
        .store
        .upsert_shares(
            &f.doc_id,
            &f.commit,
            None,
            &[recipient("A", "a@example.com")],
            t0,
        )
        .unwrap()
        .remove(0);
    let get = || f.store.share(&share.id).unwrap().unwrap();

    // Within the hour after the share: throttled.
    assert!(!f
        .store
        .record_reviewer_activity(&share.id, "a@example.com", t0 + Duration::minutes(30))
        .unwrap());
    // The owner previewing, or a request from another email, is not activity.
    let t1 = t0 + Duration::days(1);
    assert!(!f
        .store
        .record_reviewer_activity(&share.id, OWNER, t1)
        .unwrap());
    assert!(!f
        .store
        .record_reviewer_activity(&share.id, "mallory@example.com", t1)
        .unwrap());
    assert_eq!(get().expires_at, share_timestamp(t0 + SHARE_IDLE));
    // The reviewer, after the hour: moves.
    assert!(f
        .store
        .record_reviewer_activity(&share.id, "A@Example.com", t1)
        .unwrap());
    assert_eq!(get().last_activity_at, share_timestamp(t1));
    assert_eq!(get().expires_at, share_timestamp(t1 + SHARE_IDLE));
    assert!(!f
        .store
        .record_reviewer_activity(&share.id, "a@example.com", t1 + Duration::minutes(59))
        .unwrap());

    // An expired share is not revived by activity.
    let lapsed = f
        .store
        .upsert_shares(
            &f.doc_id,
            &f.commit,
            None,
            &[recipient("B", "b@example.com")],
            base() - Duration::days(31),
        )
        .unwrap()
        .remove(0);
    assert!(!f
        .store
        .record_reviewer_activity(&lapsed.id, "b@example.com", base())
        .unwrap());

    // Nor is a revoked one.
    f.store.revoke_share(&f.doc_id, &share.id, base()).unwrap();
    assert!(!f
        .store
        .record_reviewer_activity(&share.id, "a@example.com", base() + Duration::days(3))
        .unwrap());
}

#[test]
fn revoke_then_share_again_makes_a_new_row_and_drops_unsent_drafts() {
    let f = fixture();
    let now = base();
    let old = f
        .store
        .upsert_shares(
            &f.doc_id,
            &f.commit,
            None,
            &[recipient("A", "a@example.com")],
            now,
        )
        .unwrap()
        .remove(0);
    let conn = Connection::open(&f.db).unwrap();
    conn.execute(
        "INSERT INTO owner_doc_drafts (id, doc_id, commit_sha, line, quote, body, created_at,
         updated_at, share_id) VALUES ('d1', ?1, ?2, 1, 'q', 'b', 'x', 'x', ?3)",
        rusqlite::params![f.doc_id, f.commit, old.id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO owner_doc_reviews (id, status, doc_id, commit_sha, blob_sha, verdict,
         line_comment_count, file_comment_count, submitted_at, share_id)
         VALUES ('r1', 'posted', ?1, ?2, 'b', 'comment', 0, 0, 'x', ?3)",
        rusqlite::params![f.doc_id, f.commit, old.id],
    )
    .unwrap();

    assert_eq!(
        f.store.revoke_share(&f.doc_id, &old.id, now).unwrap(),
        Some(true)
    );
    assert_eq!(
        f.store.revoke_share(&f.doc_id, &old.id, now).unwrap(),
        Some(false)
    );
    assert_eq!(
        f.store.revoke_share("zzzzzzzz", &old.id, now).unwrap(),
        None
    );
    let count = |table: &str| -> i64 {
        conn.query_row(
            &format!("SELECT COUNT(*) FROM {table} WHERE share_id = ?1"),
            [&old.id],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(
        (count("owner_doc_drafts"), count("owner_doc_reviews")),
        (0, 1),
        "drafts go, sent reviews stay"
    );
    assert!(
        f.store.doc_shares(&f.doc_id).unwrap().is_empty(),
        "revoked is omitted"
    );

    let new = f
        .store
        .upsert_shares(
            &f.doc_id,
            &f.commit,
            None,
            &[recipient("A", "a@example.com")],
            now,
        )
        .unwrap()
        .remove(0);
    assert_ne!(new.id, old.id, "a revoked share is never revived");
    assert!(f
        .store
        .share(&old.id)
        .unwrap()
        .unwrap()
        .revoked_at
        .is_some());
}

#[test]
fn active_means_unrevoked_unexpired_and_doc_not_retracted() {
    let f = fixture();
    let now = base();
    let other = f
        .store
        .publish(publish("docs/working/other.html", "c"), |_| true)
        .unwrap()
        .doc;
    let c = "c".repeat(40);
    let up = |doc: &str, commit: &str, email: &str, at: OffsetDateTime| {
        f.store
            .upsert_shares(doc, commit, None, &[recipient("N", email)], at)
            .unwrap()
            .remove(0)
    };
    up(
        &f.doc_id,
        &f.commit,
        "old@example.com",
        now - Duration::days(31),
    );
    up(&f.doc_id, &f.commit, "a@example.com", now);
    let gone = up(&other.id, &c, "r@example.com", now);
    f.store.revoke_share(&other.id, &gone.id, now).unwrap();
    up(&other.id, &c, "z@example.com", now);

    assert_eq!(
        f.store.active_share_emails(now).unwrap(),
        BTreeSet::from(["a@example.com".to_owned(), "z@example.com".to_owned()])
    );
    let listed: Vec<_> = f
        .store
        .doc_shares(&f.doc_id)
        .unwrap()
        .into_iter()
        .map(|s| s.email)
        .collect();
    assert_eq!(
        listed,
        vec!["a@example.com", "old@example.com"],
        "newest first, expired kept"
    );
    assert_eq!(
        f.store.active_share_counts(now).unwrap(),
        BTreeMap::from([(f.doc_id.clone(), 1), (other.id.clone(), 1)])
    );
    assert_eq!(f.store.summary(&f.doc_id).unwrap().unwrap().shared_with, 1);

    // Retracting ends the doc's shares, and republishing does not bring
    // them back.
    f.store.retract(&other.id).unwrap();
    let later = OffsetDateTime::now_utc() + Duration::seconds(1);
    assert_eq!(
        f.store.active_share_emails(later).unwrap(),
        BTreeSet::from(["a@example.com".to_owned()])
    );
    f.store
        .publish(publish("docs/working/other.html", "d"), |_| true)
        .unwrap();
    let z = f.store.doc_shares(&other.id).unwrap().remove(0);
    assert!(!f.store.share_is_active(&z, later).unwrap());
}

#[test]
fn owner_queries_ignore_reviewer_rows() {
    let f = fixture();
    let share = f
        .store
        .upsert_shares(
            &f.doc_id,
            &f.commit,
            None,
            &[recipient("A", "a@example.com")],
            base(),
        )
        .unwrap()
        .remove(0);
    let state_before = f.store.summary(&f.doc_id).unwrap().unwrap().state;
    let conn = Connection::open(&f.db).unwrap();
    conn.execute(
        "INSERT INTO owner_doc_drafts (id, doc_id, commit_sha, line, quote, body, created_at,
         updated_at, share_id) VALUES ('rd', ?1, ?2, 1, 'q', 'b', 'x', 'x', ?3)",
        rusqlite::params![f.doc_id, f.commit, share.id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO owner_doc_reviews (id, status, doc_id, commit_sha, blob_sha, verdict,
         line_comment_count, file_comment_count, submitted_at, posted_at,
         delivered_to_session_id, share_id)
         VALUES ('rr', 'posted', ?1, ?2, ?3, 'approve', 0, 0, '2999-01-01T00:00:00Z',
                 '2999-01-01T00:00:00Z', 'agent001', ?4)",
        rusqlite::params![f.doc_id, f.commit, "a".repeat(40), share.id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO owner_doc_reviews (id, status, doc_id, commit_sha, blob_sha, verdict,
         line_comment_count, file_comment_count, submitted_at, share_id)
         VALUES ('rq', 'queued', ?1, ?2, '', 'comment', 0, 0, '2999-01-02T00:00:00Z', ?3)",
        rusqlite::params![f.doc_id, f.commit, share.id],
    )
    .unwrap();

    assert!(f.store.drafts(&f.doc_id).unwrap().is_empty());
    assert!(f.store.draft(&f.doc_id, "rd").unwrap().is_none());
    assert!(f
        .store
        .update_draft(&f.doc_id, "rd", "edited")
        .unwrap()
        .is_none());
    assert!(f
        .store
        .move_draft(&f.doc_id, "rd", &f.commit, Some(2))
        .unwrap()
        .is_none());
    assert!(!f.store.delete_draft(&f.doc_id, "rd").unwrap());
    let body: String = conn
        .query_row(
            "SELECT body FROM owner_doc_drafts WHERE id = 'rd'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(body, "b", "the owner's routes never touch a reviewer draft");

    assert!(f.store.reviews(&f.doc_id).unwrap().is_empty());
    assert!(f
        .store
        .reviews_for(std::slice::from_ref(&f.doc_id))
        .unwrap()
        .is_empty());
    assert!(f
        .store
        .unfinished_review(&f.doc_id, &f.commit)
        .unwrap()
        .is_none());
    assert!(f
        .store
        .inbox_facts()
        .unwrap()
        .get(&f.doc_id)
        .is_none_or(|facts| facts.review_count == 0));
    assert!(f
        .store
        .last_delivered_review_by_session()
        .unwrap()
        .is_empty());
    assert!(f.store.review_awaiting_agent(&f.doc_id).unwrap().is_none());
    assert_eq!(
        f.store.summary(&f.doc_id).unwrap().unwrap().state,
        state_before
    );
    assert_eq!(
        f.store
            .share_last_reviews(std::slice::from_ref(&share.id))
            .unwrap()[&share.id]
            .status,
        "queued",
        "the share's own view sees its newest review"
    );
}

// ---- Cloudflare sync ----

#[test]
fn share_writes_cloudflare_first_and_fails_closed() {
    let f = fixture();
    let api = FakeAccess::with_emails(&[OWNER]);
    api.fail_put.store(true, Ordering::SeqCst);
    let error = share_doc(
        &f.config,
        &f.store,
        api.as_ref(),
        &f.doc_id,
        &f.commit,
        None,
        &[recipient("A", "a@example.com")],
        base(),
    )
    .unwrap_err();
    assert!(
        matches!(&error, ShareError::Cloudflare(detail)
            if detail == "Cloudflare did not accept the new reviewer; nothing was shared"),
        "{error:?}"
    );
    assert!(f.store.doc_shares(&f.doc_id).unwrap().is_empty(), "no row");

    api.fail_put.store(false, Ordering::SeqCst);
    share(
        &f,
        &api,
        &f.doc_id,
        &f.commit,
        ("A", "a@example.com"),
        base(),
    );
    assert_eq!(
        api.emails(),
        BTreeSet::from([OWNER.to_owned(), "a@example.com".to_owned()])
    );
    assert_eq!(api.put_count(), 1);
    let put = api.puts.lock().unwrap()[0].clone();
    assert_eq!(put["name"], "sm-share reviewers");
    assert!(
        put.get("id").is_none() && put.get("reusable").is_none(),
        "{put}"
    );

    // A re-share to an email already in the policy calls Cloudflare not at
    // all, and nor does sharing to the owner's own email.
    let gets = api.gets.load(Ordering::SeqCst);
    share(
        &f,
        &api,
        &f.doc_id,
        &f.commit,
        ("A", "a@example.com"),
        base(),
    );
    share(&f, &api, &f.doc_id, &f.commit, ("Me", OWNER), base());
    assert_eq!(
        (api.put_count(), api.gets.load(Ordering::SeqCst)),
        (1, gets)
    );
    // Validation fails before any Cloudflare call.
    let error = share_doc(
        &f.config,
        &f.store,
        api.as_ref(),
        &f.doc_id,
        &"e".repeat(40),
        None,
        &[recipient("B", "b@example.com")],
        base(),
    )
    .unwrap_err();
    assert!(matches!(error, ShareError::Rejected(_)), "{error:?}");
    assert_eq!(api.gets.load(Ordering::SeqCst), gets);
}

#[test]
fn revoke_commits_first_then_retries_cloudflare_with_backoff() {
    let f = fixture();
    let api = FakeAccess::with_emails(&[OWNER]);
    let sync = DocShareSync::new(api.clone());
    let alice = share(
        &f,
        &api,
        &f.doc_id,
        &f.commit,
        ("A", "a@example.com"),
        base(),
    );
    api.fail_put.store(true, Ordering::SeqCst);
    let start = OffsetDateTime::now_utc();
    f.store.revoke_share(&f.doc_id, &alice.id, start).unwrap();
    assert!(sync.after_revoke(&f.config, &f.store), "pending");
    assert!(sync.cloudflare_pending());
    assert!(
        f.store
            .share(&alice.id)
            .unwrap()
            .unwrap()
            .revoked_at
            .is_some(),
        "committed first"
    );
    assert!(
        api.emails().contains("a@example.com"),
        "Cloudflare still lists them"
    );
    let (retry_at, attempt) = sync.schedule().retry.unwrap();
    assert_eq!(attempt, 0);
    let delay = retry_at - start;
    assert!(
        delay >= Duration::seconds(59) && delay <= Duration::seconds(61),
        "{delay}"
    );
    // Keep the drift check out of the way.
    sync.schedule().next_drift = start + Duration::days(7);

    // Each failed retry waits longer: 5, 15, 60, then 60 minutes.
    let mut now = retry_at;
    for expected in [5, 15, 60, 60, 60] {
        let wake = sync.step(&f.config, &f.store, now);
        assert_eq!(wake, now + Duration::minutes(expected), "after {now}");
        now = wake;
    }
    api.fail_put.store(false, Ordering::SeqCst);
    sync.step(&f.config, &f.store, now);
    assert!(!sync.cloudflare_pending());
    assert!(sync.schedule().retry.is_none());
    assert_eq!(api.emails(), BTreeSet::from([OWNER.to_owned()]));
}

#[test]
fn retry_delays_follow_the_schedule() {
    let delays: Vec<i64> = (0..6).map(|n| retry_delay(n).whole_minutes()).collect();
    assert_eq!(delays, vec![1, 5, 15, 60, 60, 60]);
    let now = base();
    let mut schedule = SyncSchedule::at_start(now);
    schedule.ran(now, false);
    assert_eq!(schedule.retry, Some((now + Duration::minutes(1), 0)));
    schedule.request_retry(now);
    assert_eq!(
        schedule.retry,
        Some((now + Duration::minutes(1), 0)),
        "an existing retry is kept"
    );
    schedule.ran(now, true);
    assert_eq!(schedule.retry, None);
}

#[test]
fn expiry_timer_fires_at_the_earliest_end_date_and_rearms() {
    let f = fixture();
    let api = FakeAccess::with_emails(&[OWNER]);
    let sync = DocShareSync::new(api.clone());
    let now = base();
    // Alice lapses in 6 hours, Bob in 10, both before the drift check a
    // day out (the loop wakes at whichever comes first).
    share(
        &f,
        &api,
        &f.doc_id,
        &f.commit,
        ("Alice", "alice@example.com"),
        now - SHARE_IDLE + Duration::hours(6),
    );
    share(
        &f,
        &api,
        &f.doc_id,
        &f.commit,
        ("Bob", "bob@example.com"),
        now - SHARE_IDLE + Duration::hours(10),
    );
    let alice_end = now + Duration::hours(6);
    let bob_end = now + Duration::hours(10);
    // At start the drift check runs and the timer arms for Alice.
    assert_eq!(sync.step(&f.config, &f.store, now), alice_end);
    // A new share that ends sooner re-arms the timer for it.
    let carol = share(
        &f,
        &api,
        &f.doc_id,
        &f.commit,
        ("Carol", "carol@example.com"),
        now - SHARE_IDLE + Duration::hours(3),
    );
    assert_eq!(
        sync.step(&f.config, &f.store, now + Duration::hours(1)),
        now + Duration::hours(3)
    );
    // Activity that moves Carol's end date re-arms for Alice again.
    assert!(f
        .store
        .record_reviewer_activity(&carol.id, "carol@example.com", now + Duration::hours(2))
        .unwrap());
    assert_eq!(
        sync.step(&f.config, &f.store, now + Duration::hours(2)),
        alice_end
    );
    // At Alice's end date the timer fires: she leaves the policy, and Bob's
    // date is next.
    assert!(api.emails().contains("alice@example.com"));
    assert_eq!(sync.step(&f.config, &f.store, alice_end), bob_end);
    assert_eq!(
        api.emails(),
        BTreeSet::from([
            OWNER.to_owned(),
            "bob@example.com".to_owned(),
            "carol@example.com".to_owned()
        ])
    );
}

#[test]
fn an_end_date_that_passed_while_sm_was_down_fires_at_start() {
    let f = fixture();
    let api = FakeAccess::with_emails(&[OWNER]);
    let now = base();
    share(
        &f,
        &api,
        &f.doc_id,
        &f.commit,
        ("A", "a@example.com"),
        now - Duration::days(31),
    );
    assert!(api.emails().contains("a@example.com"));
    let schedule = SyncSchedule {
        next_drift: now + Duration::days(1),
        ..SyncSchedule::at_start(now)
    };
    let past_end = f
        .store
        .next_share_expiry_after(schedule.expiry_checked)
        .unwrap();
    assert_eq!(past_end, Some(now - Duration::days(1)));
    assert!(schedule.due(now, past_end), "fires at once");
    let sync = DocShareSync::new(api.clone());
    *sync.schedule() = schedule;
    sync.step(&f.config, &f.store, now);
    assert_eq!(api.emails(), BTreeSet::from([OWNER.to_owned()]));
}

#[test]
fn drift_check_restores_a_hand_edited_policy() {
    let f = fixture();
    let api = FakeAccess::with_emails(&[OWNER]);
    let now = base();
    share(&f, &api, &f.doc_id, &f.commit, ("A", "a@example.com"), now);
    // Someone edits the policy in the dashboard.
    *api.policy.lock().unwrap() = json!({
        "name": "sm-share reviewers", "decision": "allow",
        "include": [{"email": {"email": "intruder@example.com"}}],
    });
    let sync = DocShareSync::new(api.clone());
    sync.schedule().next_drift = now;
    let wake = sync.step(&f.config, &f.store, now);
    assert_eq!(
        api.emails(),
        BTreeSet::from([OWNER.to_owned(), "a@example.com".to_owned()])
    );
    // The next drift check is a day later (no share ends sooner).
    assert_eq!(wake, now + Duration::days(1));
    // A matching policy is left alone.
    let puts = api.put_count();
    sync.step(&f.config, &f.store, wake);
    assert_eq!(api.put_count(), puts);
}

#[test]
fn owner_email_is_always_in_the_policy() {
    let f = fixture();
    let api = FakeAccess::with_emails(&["someone@example.com"]);
    let outcome = reconcile(&f.config, &f.store, api.as_ref(), base()).unwrap();
    assert!(outcome.policy_written);
    assert_eq!(api.emails(), BTreeSet::from([OWNER.to_owned()]));

    let mut no_owner = f.config.clone();
    no_owner.google_auth.allowlist_emails.clear();
    let error = reconcile(&no_owner, &f.store, api.as_ref(), base()).unwrap_err();
    assert!(error.to_string().contains("owner's email"), "{error}");
}

#[test]
fn a_non_email_include_rule_is_an_error() {
    let f = fixture();
    let api = FakeAccess::with_emails(&[OWNER]);
    api.policy.lock().unwrap()["include"] = json!([{"email": {"email": OWNER}}, {"everyone": {}}]);
    let error = reconcile(&f.config, &f.store, api.as_ref(), base()).unwrap_err();
    assert!(
        error.to_string().contains("non-email include rule"),
        "{error}"
    );
    assert_eq!(api.put_count(), 0);
    let error = share_doc(
        &f.config,
        &f.store,
        api.as_ref(),
        &f.doc_id,
        &f.commit,
        None,
        &[recipient("A", "a@example.com")],
        base(),
    )
    .unwrap_err();
    assert!(matches!(error, ShareError::Cloudflare(_)), "{error:?}");
    assert!(f.store.doc_shares(&f.doc_id).unwrap().is_empty());
}

#[test]
fn seats_are_released_when_the_last_share_of_an_email_ends() {
    let f = fixture();
    let api = FakeAccess::with_emails(&[OWNER]);
    let other = f
        .store
        .publish(publish("docs/working/other.html", "c"), |_| true)
        .unwrap()
        .doc;
    let now = base();
    let on_board = share(&f, &api, &f.doc_id, &f.commit, ("A", "a@example.com"), now);
    let on_other = share(
        &f,
        &api,
        &other.id,
        &"c".repeat(40),
        ("A", "a@example.com"),
        now,
    );
    api.seats
        .lock()
        .unwrap()
        .insert("a@example.com".into(), "seat-a".into());
    let sync = DocShareSync::new(api.clone());

    // One of two shares ends: the email stays, so the seat stays.
    f.store.revoke_share(&f.doc_id, &on_board.id, now).unwrap();
    assert!(!sync.after_revoke(&f.config, &f.store));
    assert!(api.released.lock().unwrap().is_empty());
    assert!(api.emails().contains("a@example.com"));

    // A token without the seat permission: logged and left for later.
    api.seats_unauthorized.store(true, Ordering::SeqCst);
    f.store.revoke_share(&other.id, &on_other.id, now).unwrap();
    assert!(
        !sync.after_revoke(&f.config, &f.store),
        "the policy write itself succeeded"
    );
    assert!(!api.emails().contains("a@example.com"));
    assert!(f
        .store
        .share(&on_other.id)
        .unwrap()
        .unwrap()
        .seat_released_at
        .is_none());

    // With the permission, the next pass frees it, once.
    api.seats_unauthorized.store(false, Ordering::SeqCst);
    let outcome = reconcile(&f.config, &f.store, api.as_ref(), now).unwrap();
    assert_eq!(outcome.seats_released, vec!["a@example.com".to_owned()]);
    assert_eq!(*api.released.lock().unwrap(), vec!["seat-a".to_owned()]);
    assert!(f
        .store
        .share(&on_board.id)
        .unwrap()
        .unwrap()
        .seat_released_at
        .is_some());
    assert!(reconcile(&f.config, &f.store, api.as_ref(), now)
        .unwrap()
        .seats_released
        .is_empty());
}

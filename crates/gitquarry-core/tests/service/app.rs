use gitquarry_core::app::*;
use gitquarry_core::storage::Backend;
use gitquarry_core::storage::Cas;
use std::sync::Arc;
use std::time::Duration;

/// `app::LOGIN_MAX_ATTEMPTS`: failures a username gets before any delay.
const LOGIN_MAX_ATTEMPTS: usize = 5;
/// `app::LOGIN_MAX_FAILURES_PER_CLIENT`: failed attempts per address and minute.
const LOGIN_MAX_FAILURES_PER_CLIENT: usize = 30;
/// `app::GIT_RATE_LIMIT_{ANONYMOUS,AUTHENTICATED}_MAX`: git requests per
/// window for an IP, and for a signed-in username.
const GIT_RATE_LIMIT_ANONYMOUS_MAX: usize = 30;
const GIT_RATE_LIMIT_AUTHENTICATED_MAX: usize = 120;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn penalises_after_max_attempts_and_success_resets_it() {
    let attempts = LoginAttempts::default();
    for _ in 0..LOGIN_MAX_ATTEMPTS {
        assert!(attempts.penalty("alice").is_zero());
        assert_eq!(attempts.begin(None, "alice"), Attempt::After(Duration::ZERO));
    }
    assert!(!attempts.penalty("alice").is_zero());
    // A different username is unaffected — the penalty is never a lockout
    // one account can inflict on another.
    assert!(attempts.penalty("bob").is_zero());

    attempts.succeeded(None, "alice");
    assert!(attempts.penalty("alice").is_zero());
}

#[test]
fn the_penalty_doubles_per_failure_past_the_cap() {
    let attempts = LoginAttempts::default();
    let mut penalties = Vec::with_capacity(9);
    for _ in 0..9 {
        let _ = attempts.begin(None, "alice");
        penalties.push(attempts.penalty("alice").as_secs());
    }
    // Free up to the cap, 1s at it, then doubling. The ninth attempt would
    // start past the 10s ceiling, so it is refused and not counted.
    assert_eq!(penalties, [0, 0, 0, 0, 1, 2, 4, 8, 8]);
}

/// Regression for #384: attempts admitted at the same moment, before any of
/// them has been checked, each see the ones before and queue behind them,
/// so a burst can't get every guess checked at the price of one penalty.
#[test]
fn simultaneous_attempts_queue_behind_each_other_and_the_overflow_is_refused() {
    let attempts = LoginAttempts::default();
    let waits: Vec<_> = (0..9)
        .map(|_| match attempts.begin(None, "alice") {
            Attempt::After(wait) => Some(wait.as_secs_f64().round() as u64),
            Attempt::Refused => None,
        })
        .collect();
    // Five free, then 1s, 1+2, 1+2+4 after the previous start; the next
    // would start 15s out, past the 10s ceiling.
    assert_eq!(
        waits,
        [
            Some(0),
            Some(0),
            Some(0),
            Some(0),
            Some(0),
            Some(1),
            Some(3),
            Some(7),
            None
        ]
    );
}

#[test]
fn one_client_is_capped_across_usernames_and_a_success_gives_its_attempt_back() {
    let attempts = LoginAttempts::default();
    for i in 0..LOGIN_MAX_FAILURES_PER_CLIENT {
        assert_eq!(
            attempts.begin(Some("10.0.0.1"), &format!("user{i}")),
            Attempt::After(Duration::ZERO)
        );
    }
    assert_eq!(attempts.begin(Some("10.0.0.1"), "someone-new"), Attempt::Refused);
    assert_eq!(
        attempts.begin(Some("10.0.0.2"), "someone-new"),
        Attempt::After(Duration::ZERO)
    );

    attempts.succeeded(Some("10.0.0.1"), "user0");
    assert_eq!(
        attempts.begin(Some("10.0.0.1"), "someone-new"),
        Attempt::After(Duration::ZERO)
    );
}

#[test]
fn locked_count_reflects_only_usernames_actually_over_the_cap() {
    let attempts = LoginAttempts::default();
    assert_eq!(attempts.locked_count(), 0);

    // One failure short of the cap: not locked yet, doesn't count.
    for _ in 0..LOGIN_MAX_ATTEMPTS - 1 {
        let _ = attempts.begin(None, "alice");
    }
    assert_eq!(attempts.locked_count(), 0);

    let _ = attempts.begin(None, "alice");
    assert_eq!(attempts.locked_count(), 1);

    for _ in 0..LOGIN_MAX_ATTEMPTS {
        let _ = attempts.begin(None, "bob");
    }
    assert_eq!(attempts.locked_count(), 2);

    attempts.succeeded(None, "alice");
    assert_eq!(attempts.locked_count(), 1);
}

#[test]
fn anonymous_bucket_locks_out_an_ip_after_the_cap_and_a_different_ip_is_unaffected() {
    let limiter = GitRateLimiter::default();
    for _ in 0..GIT_RATE_LIMIT_ANONYMOUS_MAX {
        assert!(limiter.check_anonymous("1.2.3.4"));
    }
    assert!(!limiter.check_anonymous("1.2.3.4"));
    assert!(limiter.check_anonymous("5.6.7.8"));
}

#[test]
fn authenticated_bucket_is_independent_of_the_anonymous_one_and_has_a_higher_cap() {
    let limiter = GitRateLimiter::default();
    for _ in 0..GIT_RATE_LIMIT_ANONYMOUS_MAX {
        assert!(limiter.check_anonymous("1.2.3.4"));
    }
    // Same key string reused as a username in the other bucket: still
    // fresh, since the two buckets never share state. One call already
    // used, so the loop only needs to spend the rest of the cap.
    assert!(limiter.check_authenticated("1.2.3.4"));
    for _ in 0..GIT_RATE_LIMIT_AUTHENTICATED_MAX - 1 {
        assert!(limiter.check_authenticated("1.2.3.4"));
    }
    assert!(!limiter.check_authenticated("1.2.3.4"));
}

#[test]
fn limited_count_reflects_only_keys_actually_over_their_cap() {
    let limiter = GitRateLimiter::default();
    assert_eq!(limiter.limited_count(), 0);

    for _ in 0..GIT_RATE_LIMIT_ANONYMOUS_MAX {
        limiter.check_anonymous("1.2.3.4");
    }
    assert_eq!(limiter.limited_count(), 1);

    for _ in 0..GIT_RATE_LIMIT_AUTHENTICATED_MAX {
        limiter.check_authenticated("alice");
    }
    assert_eq!(limiter.limited_count(), 2);
}

/// Counts real `get` calls that reach it — what proves a `RequestCache`
/// sitting in front actually shields it, the same role `s3db`'s own
/// `request_cache.rs` tests use one for.
#[derive(Debug)]
struct CountingBackend {
    inner: Arc<dyn Backend>,
    gets: AtomicUsize,
}

#[async_trait::async_trait]
impl Backend for CountingBackend {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.inner.get(key).await
    }
    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        self.inner.put_cas(key, body, expected_etag).await
    }
    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }
    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete_many(keys).await
    }
    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }
    async fn put_stream(&self, key: &str, source: &std::path::Path) -> anyhow::Result<()> {
        self.inner.put_stream(key, source).await
    }
    async fn get_stream(&self, key: &str, dest: &std::path::Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }
    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// The shared fixture with its backend wrapped, so the test can count the
/// reads that reach the bucket.
fn test_ctx(root: &std::path::Path) -> (AppContext, Arc<CountingBackend>) {
    let base = gitquarry_test_support::ctx(root);
    let counting = Arc::new(CountingBackend {
        inner: Arc::clone(&base.backend),
        gets: AtomicUsize::new(0),
    });
    let ctx = AppContext {
        backend: Arc::clone(&counting) as Arc<dyn Backend>,
        ..base
    };
    (ctx, counting)
}

#[tokio::test]
async fn backend_falls_back_to_the_shared_one_outside_any_request_scope() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, counting) = test_ctx(dir.path());
    let _ = counting.put_cas("k", b"v".to_vec(), None).await.unwrap();

    ctx.backend().get("k").await.unwrap();
    ctx.backend().get("k").await.unwrap();

    // No `REQUEST_BACKEND` scope active (e.g. ssh://, a background
    // sweep): every call reaches the real backend, same as before this
    // method existed.
    assert_eq!(counting.gets.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn backend_dedupes_repeat_reads_inside_a_request_scope() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, counting) = test_ctx(dir.path());
    let _ = counting.put_cas("k", b"v".to_vec(), None).await.unwrap();

    let cached: Arc<dyn Backend> = Arc::new(s3db::RequestCache::new(Arc::clone(&ctx.backend)));
    REQUEST_BACKEND
        .scope(cached, async {
            // Three independent call sites reading the same key within
            // one "request" -- exactly the `login::current_user`
            // pattern `webui::request_cache_middleware` exists to fix.
            ctx.backend().get("k").await.unwrap();
            ctx.backend().get("k").await.unwrap();
            ctx.backend().get("k").await.unwrap();
        })
        .await;

    assert_eq!(counting.gets.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_write_inside_the_scope_still_invalidates_the_cache() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, counting) = test_ctx(dir.path());
    let _ = counting.put_cas("k", b"v1".to_vec(), None).await.unwrap();

    let cached: Arc<dyn Backend> = Arc::new(s3db::RequestCache::new(Arc::clone(&ctx.backend)));
    REQUEST_BACKEND
        .scope(cached, async {
            let (_, etag) = ctx.backend().get("k").await.unwrap();
            let _ = ctx
                .backend()
                .put_cas("k", b"v2".to_vec(), etag.as_deref())
                .await
                .unwrap();
            let (body, _) = ctx.backend().get("k").await.unwrap();
            assert_eq!(body, b"v2");
        })
        .await;

    // Two real reads (before and after the write), not one stale hit.
    assert_eq!(counting.gets.load(Ordering::SeqCst), 2);
}

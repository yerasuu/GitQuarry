//! The password-login counter under concurrent changes, and what a wrong or
//! unreadable one makes of a configured instance.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user;
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_i18n::Locale;
use gitquarry_test_support::{PASSWORD, account, ctx};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Barrier;

const COUNTER: &str = ".conf/index/password-login-count.json";

/// The real backend, except that the first two reads of `key` only return once
/// both have happened, so two callers always decide on the same version.
#[derive(Debug)]
struct ReadTogether {
    inner: Arc<dyn Backend>,
    key: &'static str,
    reads: AtomicUsize,
    both: Barrier,
}

#[async_trait::async_trait]
impl Backend for ReadTogether {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        let read = self.inner.get(key).await;
        if key == self.key && self.reads.fetch_add(1, Ordering::SeqCst) < 2 {
            self.both.wait().await;
        }
        read
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        self.inner.put_cas(key, body, expected_etag).await
    }

    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }

    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        self.inner.delete_cas(key, expected_etag).await
    }

    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete_many(keys).await
    }

    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }

    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.inner.put_stream(key, source).await
    }

    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Another instance over `healthy`'s bucket whose first two reads of `key`
/// see the same version.
fn reading_together(healthy: &AppContext, root: &Path, key: &'static str) -> AppContext {
    AppContext {
        backend: Arc::new(ReadTogether {
            inner: Arc::clone(&healthy.backend),
            key,
            reads: AtomicUsize::new(0),
            both: Barrier::new(2),
        }),
        ..ctx(&root.join("other"))
    }
}

async fn count(ctx: &AppContext) -> Option<u32> {
    access::password_login_count(ctx.backend.as_ref(), &ctx.cipher)
        .await
        .unwrap()
}

async fn any_password_login(ctx: &AppContext) -> anyhow::Result<bool> {
    access::any_password_login(ctx.backend.as_ref(), &ctx.cipher).await
}

/// Leaves `username`'s stored record undecryptable.
async fn corrupt(ctx: &AppContext, username: &str) {
    let key = format!(".conf/users/{username}.json");
    let (_, etag) = ctx.backend.get(&key).await.unwrap();
    let written = ctx.backend.put_cas(&key, b"garbage".to_vec(), etag.as_deref()).await;
    assert_eq!(written.unwrap(), Cas::Ok);
}

#[tokio::test]
async fn deleting_a_user_twice_at_once_counts_one_deletion() {
    let dir = tempfile::tempdir().unwrap();
    let healthy = ctx(&dir.path().join("healthy"));
    gitquarry_test_support::user(&healthy, "admin", true).await;
    gitquarry_test_support::user(&healthy, "bob", false).await;
    assert_eq!(count(&healthy).await, Some(2));

    let racing = reading_together(&healthy, dir.path(), ".conf/users/bob.json");
    let (first, second) = tokio::join!(user::delete(&racing, "bob"), user::delete(&racing, "bob"));
    first.unwrap();
    second.unwrap();

    let (bob, _) = access::get_user(healthy.backend.as_ref(), &healthy.cipher, "bob")
        .await
        .unwrap();
    assert!(bob.is_none());
    assert_eq!(count(&healthy).await, Some(1));
}

/// The deletion lands on the record as the edit left it, so it doesn't take
/// the cleared password off the counter a second time.
#[tokio::test]
async fn deleting_a_user_while_their_password_is_cleared_counts_it_once() {
    let dir = tempfile::tempdir().unwrap();
    let healthy = ctx(&dir.path().join("healthy"));
    gitquarry_test_support::user(&healthy, "admin", true).await;
    gitquarry_test_support::user(&healthy, "bob", false).await;

    let racing = reading_together(&healthy, dir.path(), ".conf/users/bob.json");
    // Either may land first; the clearing loses with an error or a conflict
    // when the deletion does.
    let (deleted, _cleared) = tokio::join!(
        user::delete(&racing, "bob"),
        user::set_password(&racing, "bob", None, Locale::En)
    );
    deleted.unwrap();

    assert_eq!(count(&healthy).await, Some(1));
}

#[tokio::test]
async fn two_password_users_created_at_once_are_both_counted() {
    let dir = tempfile::tempdir().unwrap();
    let healthy = ctx(&dir.path().join("healthy"));
    let racing = reading_together(&healthy, dir.path(), COUNTER);

    tokio::join!(
        gitquarry_test_support::user(&racing, "alice", true),
        gitquarry_test_support::user(&racing, "bob", false)
    );

    assert_eq!(count(&healthy).await, Some(2));
}

#[tokio::test]
async fn a_zero_counter_is_checked_against_the_users() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    assert!(!any_password_login(&ctx).await.unwrap());
    account(&ctx, "keys-only", None).await;
    assert!(!any_password_login(&ctx).await.unwrap());

    gitquarry_test_support::user(&ctx, "alice", true).await;
    access::bump_password_login_count(ctx.backend.as_ref(), &ctx.cipher, -1).await;
    assert_eq!(count(&ctx).await, Some(0));
    assert!(any_password_login(&ctx).await.unwrap());

    let _ = user::set_password(&ctx, "alice", None, Locale::En).await.unwrap();
    assert!(!any_password_login(&ctx).await.unwrap());
    let _ = user::set_password(&ctx, "alice", Some(PASSWORD), Locale::En)
        .await
        .unwrap();
    assert!(any_password_login(&ctx).await.unwrap());
}

/// An unreadable record may be the one with the password: that is an error,
/// unless another record already answers the question.
#[tokio::test]
async fn an_unreadable_user_is_never_taken_for_no_password() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    account(&ctx, "broken", None).await;
    corrupt(&ctx, "broken").await;
    assert!(any_password_login(&ctx).await.is_err());

    gitquarry_test_support::user(&ctx, "alice", true).await;
    access::bump_password_login_count(ctx.backend.as_ref(), &ctx.cipher, -1).await;
    assert!(any_password_login(&ctx).await.unwrap());
}

//! The bucket lease two servers on one bucket take before work only one of
//! them may do (#316).

use gitquarry_core::crypto::Cipher;
use gitquarry_core::lease::Lease;
use gitquarry_core::storage::{Backend, Cas};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const TTL: Duration = Duration::from_secs(60);

fn bucket(root: &Path) -> (Arc<dyn Backend>, Arc<Cipher>) {
    (gitquarry_test_support::backend(root), gitquarry_test_support::cipher())
}

#[tokio::test]
async fn a_second_holder_is_refused_until_the_first_gives_the_lease_back() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = bucket(dir.path());

    let first = Lease::try_acquire(&backend, &cipher, "job", TTL).await.unwrap();
    let first = first.expect("a free lease was refused");
    let second = Lease::try_acquire(&backend, &cipher, "job", TTL).await.unwrap();
    assert!(second.is_none(), "two holders at once");
    let other = Lease::try_acquire(&backend, &cipher, "other-job", TTL).await.unwrap();
    assert!(other.is_some(), "a lease by another name was refused");

    first.release().await;
    let second = Lease::try_acquire(&backend, &cipher, "job", TTL).await.unwrap();
    assert!(second.is_some(), "a lease given back was refused");
}

#[tokio::test]
async fn of_many_asking_at_once_one_gets_the_lease() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = bucket(dir.path());

    let asked = (0..8).map(|_| Lease::try_acquire(&backend, &cipher, "job", TTL));
    let answers = futures::future::join_all(asked).await;

    // Losing the compare-and-swap is an error or a refusal, never a lease.
    let held = answers.iter().filter(|answer| matches!(answer, Ok(Some(_)))).count();
    assert_eq!(held, 1);
}

/// A holder that is killed: its runtime goes without the lease being dropped,
/// so nothing renews it and nothing gives it back.
fn lease_of_a_dead_holder(backend: &Arc<dyn Backend>, cipher: &Arc<Cipher>, name: &str, ttl: Duration) {
    let dead = tokio::runtime::Runtime::new().unwrap();
    let lease = dead.block_on(Lease::try_acquire(backend, cipher, name, ttl)).unwrap();
    std::mem::forget(lease.expect("a free lease was refused"));
    dead.shutdown_background();
}

#[test]
fn the_lease_of_a_holder_that_died_is_taken_over_once_it_expires() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = bucket(dir.path());
    let ttl = Duration::from_secs(2);
    lease_of_a_dead_holder(&backend, &cipher, "job", ttl);

    let alive = tokio::runtime::Runtime::new().unwrap();
    alive.block_on(async {
        let early = Lease::try_acquire(&backend, &cipher, "job", ttl).await.unwrap();
        assert!(early.is_none(), "taken over before it expired");

        tokio::time::sleep(ttl + Duration::from_secs(1)).await;
        let late = Lease::try_acquire(&backend, &cipher, "job", ttl).await.unwrap();
        assert!(late.is_some(), "an expired lease was not taken over");
    });
}

#[tokio::test]
async fn a_lease_is_renewed_for_as_long_as_it_is_held() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = bucket(dir.path());
    let ttl = Duration::from_secs(3);

    let held = Lease::try_acquire(&backend, &cipher, "job", ttl).await.unwrap();
    tokio::time::sleep(ttl * 2).await;

    let second = Lease::try_acquire(&backend, &cipher, "job", ttl).await.unwrap();
    assert!(second.is_none(), "a lease still held expired");
    drop(held);
}

/// Refuses every write once `down` is set.
#[derive(Debug)]
struct Cut {
    inner: Arc<dyn Backend>,
    down: AtomicBool,
}

#[async_trait::async_trait]
impl Backend for Cut {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.inner.get(key).await
    }
    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        if self.down.load(Ordering::Acquire) {
            anyhow::bail!("bucket unreachable");
        }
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
    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.inner.put_stream(key, source).await
    }
    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }
    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[tokio::test]
async fn work_under_a_lease_that_can_no_longer_be_renewed_is_cut() {
    let dir = tempfile::tempdir().unwrap();
    let (inner, cipher) = bucket(dir.path());
    let cut = Arc::new(Cut {
        inner,
        down: AtomicBool::new(false),
    });
    let backend: Arc<dyn Backend> = Arc::clone(&cut) as _;
    let ttl = Duration::from_secs(2);

    let finished = Lease::try_acquire(&backend, &cipher, "job", ttl)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(finished.run(async { 7 }).await, Some(7));

    let lost = Lease::try_acquire(&backend, &cipher, "job", ttl)
        .await
        .unwrap()
        .unwrap();
    cut.down.store(true, Ordering::Release);
    let endless = tokio::time::timeout(Duration::from_secs(60), lost.run(std::future::pending::<()>()));
    assert_eq!(endless.await.expect("the work outlived its lease"), None);

    // Refused without a lease, not answered "somebody else has it".
    assert!(Lease::try_acquire(&backend, &cipher, "new-job", ttl).await.is_err());
}

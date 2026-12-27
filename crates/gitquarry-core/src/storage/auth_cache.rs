//! The read caches under a bucket's resilience stack: authentication and
//! permission objects are cached for [`AUTH_TTL`], everything else for
//! `resilience.cache.ttl`.
//!
//! A write through a backend refreshes that backend's own cache only, and a
//! bucket has several writers: the CLI commands, the pre-receive hook, the
//! module binaries, another server. For as long as an entry lives here, this
//! process keeps honouring a grant, a session or an account one of them
//! already revoked.

use s3db::{AtomicBackend, Backend, CacheBacking, CacheConfig, CachedBackend, Cas, DeleteOutcome, ListPage};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWrite;

/// How long another process's change to who may do what can go unnoticed. Not
/// zero, because one page or push reads the same few objects many times over.
const AUTH_TTL: Duration = Duration::from_secs(2);

/// Collections holding identities, credentials and grants. `.index` is where
/// `#[derive(Entity)]` puts a collection's own indexes.
///
/// `.conf/index/` is here whole, although a few of its entries only list
/// things: nearly all of them resolve a credential or a repo name, and one
/// added later must not start out with the long TTL.
const AUTH_PREFIXES: [&str; 11] = [
    ".conf/users/",
    ".conf/users.index/",
    ".conf/groups/",
    ".conf/groups.index/",
    ".conf/pat/",
    ".conf/pat.index/",
    ".conf/passkeys/",
    ".conf/tokens/",
    ".conf/tokens.index/",
    ".conf/peer-tokens/",
    ".conf/index/",
];

/// A repo's config holds its owner, visibility, protections and deletion.
fn is_repo_config(key: &str) -> bool {
    key.strip_prefix(super::REPOS_PREFIX)
        .is_some_and(|rest| rest.starts_with('/') && rest.ends_with("/.conf/config.json"))
}

fn is_auth(key: &str) -> bool {
    AUTH_PREFIXES.iter().any(|prefix| key.starts_with(prefix)) || is_repo_config(key)
}

/// `driver` behind both caches.
pub(super) fn cached(driver: Arc<dyn Backend>, config: CacheConfig) -> Arc<dyn Backend> {
    let auth_config = config
        .clone()
        .with_ttl(config.ttl.min(AUTH_TTL))
        // `config`'s directory belongs to the other cache, which holds it alone.
        .with_backing(CacheBacking::Memory);
    let auth: Arc<dyn Backend> = Arc::new(CachedBackend::new(Arc::clone(&driver), auth_config));
    // The long cache wraps the short one so that an operation on several keys
    // at once, which enters through `whole`, passes and invalidates both.
    let below = Arc::new(ByKey {
        auth: Arc::clone(&auth),
        other: driver,
        whole: Arc::clone(&auth),
    });
    let long: Arc<dyn Backend> = Arc::new(CachedBackend::new(below, config));
    Arc::new(ByKey {
        auth,
        other: Arc::clone(&long),
        whole: long,
    })
}

/// Sends each single-key operation to `auth` or `other` by its key, and the
/// rest to `whole`.
#[derive(Debug)]
struct ByKey {
    auth: Arc<dyn Backend>,
    other: Arc<dyn Backend>,
    /// Must reach the driver through every cache that may hold one of the keys.
    whole: Arc<dyn Backend>,
}

impl ByKey {
    fn of(&self, key: &str) -> &dyn Backend {
        if is_auth(key) {
            self.auth.as_ref()
        } else {
            self.other.as_ref()
        }
    }
}

#[async_trait::async_trait]
impl Backend for ByKey {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_atomic(&self) -> Option<&dyn AtomicBackend> {
        self.whole.as_atomic()
    }

    fn as_range(&self) -> Option<&dyn s3db::RangeBackend> {
        self.whole.as_range()
    }

    fn as_spool(&self) -> Option<&s3db::SpooledBackend> {
        self.whole.as_spool()
    }

    fn evict(&self, key: &str) {
        self.of(key).evict(key);
    }

    async fn get_uncached(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.of(key).get_uncached(key).await
    }

    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.of(key).get(key).await
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        self.of(key).put_cas(key, body, expected_etag).await
    }

    async fn delete(&self, key: &str) -> anyhow::Result<DeleteOutcome> {
        self.of(key).delete(key).await
    }

    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<DeleteOutcome> {
        self.whole.delete_many(keys).await
    }

    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        self.of(key).delete_cas(key, expected_etag).await
    }

    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.whole.list_prefix(prefix).await
    }

    async fn list_page(&self, prefix: &str, after: Option<&str>, limit: usize) -> anyhow::Result<ListPage> {
        self.whole.list_page(prefix, after, limit).await
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.of(key).get_range(key, offset, len).await
    }

    async fn hides_nested_keys(&self) -> anyhow::Result<bool> {
        self.whole.hides_nested_keys().await
    }

    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.of(key).put_stream(key, source).await
    }

    async fn get_stream_to(&self, key: &str, dest: &mut (dyn AsyncWrite + Send + Unpin)) -> anyhow::Result<()> {
        self.of(key).get_stream_to(key, dest).await
    }

    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.of(key).get_stream(key, dest).await
    }
}

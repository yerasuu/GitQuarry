//! A server that counts what each request reads, for tests that a refusal says no more
//! by what it costs than by its words.

use crate::bucket_reads::{BucketCalls, Call};
use gitquarry_core::app::AppContext;
use gitquarry_core::storage::Backend;
use s3db::bootstrap::ENCRYPTION_META_KEY;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// An instance over the bucket of another, behind a cache as a server's is.
pub struct Counted {
    pub ctx: Arc<AppContext>,
    bucket: Arc<BucketCalls>,
    source: Arc<dyn Backend>,
}

impl Counted {
    /// `root` is its own directory.
    ///
    /// # Panics
    ///
    /// The bucket can't be written.
    pub async fn over(source: &AppContext, root: &Path) -> Counted {
        // Every bucket of a real server has it, but not one made by [`crate::ctx`].
        let _ = source
            .backend
            .put_cas(ENCRYPTION_META_KEY, b"{}".to_vec(), None)
            .await
            .expect("writing the encryption metadata");
        let bucket = BucketCalls::over(Arc::clone(&source.backend));
        let config = s3db::CacheConfig::default().with_ttl(Duration::from_secs(600));
        let ctx = AppContext {
            backend: Arc::new(s3db::CachedBackend::new(bucket.clone(), config)),
            cipher: Arc::clone(&source.cipher),
            push_create: source.push_create,
            ..crate::ctx(root)
        };
        Counted {
            ctx: Arc::new(ctx),
            bucket,
            source: Arc::clone(&source.backend),
        }
    }

    /// Forgets what was read until now.
    pub fn reset(&self) {
        self.bucket.take();
    }

    /// How many objects were read since the last [`Self::reset`] that are there, and how
    /// many that aren't.
    ///
    /// # Panics
    ///
    /// The bucket can't be read.
    pub async fn reads(&self) -> (usize, usize) {
        let (mut found, mut missing) = (0, 0);
        for call in self.bucket.take() {
            if let Call::Get(key) = call {
                match self.source.get(&key).await.expect("reading the bucket").1 {
                    Some(_) => found += 1,
                    None => missing += 1,
                }
            }
        }
        (found, missing)
    }
}

/// Stores something else than a record at `key`, which has one.
///
/// # Panics
///
/// There is nothing at `key`.
pub async fn damage(ctx: &AppContext, key: &str) {
    let (_, etag) = ctx.backend.get(key).await.expect("reading the record");
    let etag = etag.expect("a record to damage");
    let written = ctx.backend.put_cas(key, b"not a record".to_vec(), Some(&etag)).await;
    assert_eq!(written.expect("damaging the record"), s3db::Cas::Ok);
}

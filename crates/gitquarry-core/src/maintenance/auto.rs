//! Repacks a repo by itself once it has piled up enough packs, for `[maintenance] repack_at_packs`.
//!
//! The trigger counts what the bucket holds, not the pushes: a push whose hook failed after its upload
//! leaves packs that no ref needs and that `pack_bytes` never counted. They count here, and the repack
//! drops them and corrects the total.

use super::repack::{self, ReadKeptObjects, RepackOutcome};
use crate::app::AppContext;
use crate::events::{Consumer, RepoEvent};
use crate::git::DEFAULT_MAX_PACK_SIZE_BYTES;
use crate::storage::uid::Uid;
use anyhow::Result;
use gitquarry_wire::without_contents;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing::{info, warn};

/// How long a repo whose repack failed is left alone. Each attempt downloads the whole repo with its
/// lock held, which a damaged one would otherwise go through at every push or pull.
const RETRY_FAILED_AFTER: Duration = Duration::from_secs(60 * 60);

/// The bus consumer that, after a push, merge, API commit or pull of an external mirror, repacks the
/// repo if it has `at_packs` packs or more. One repack runs at a time in this process, each holding its
/// repo's exclusive lock, so clones and pushes of that repo wait for it.
///
/// `kept_objects` is handed to [`repack::repack_repo`] unchanged. A failure is only logged: the push
/// or sync is over already.
pub fn consumer(ctx: Arc<AppContext>, at_packs: usize, kept_objects: ReadKeptObjects) -> Consumer {
    let auto = Arc::new(AutoRepack {
        ctx,
        at_packs,
        kept_objects,
        failed: Mutex::default(),
    });
    Arc::new(move |event| {
        let (RepoEvent::Push { repo_uid, .. } | RepoEvent::PacksPulled { repo_uid }) = event else {
            return;
        };
        if auto.ctx.shutdown.is_draining() {
            return;
        }
        let task = Arc::clone(&auto);
        // Not `spawn`, which a drain waits for: a repack cut anywhere loses nothing, and the next push
        // or pull starts it again.
        auto.ctx.shutdown.spawn_periodic(async move {
            if let Err(e) = task.repack_if_due(&repo_uid).await {
                warn!(repo = %repo_uid, error = %without_contents(&e), "automatic repack failed");
            }
        });
    })
}

struct AutoRepack {
    ctx: Arc<AppContext>,
    at_packs: usize,
    kept_objects: ReadKeptObjects,
    /// When the last repack of a repo failed. Held for the whole of each repack, which is what makes
    /// them take turns.
    failed: Mutex<HashMap<Uid, Instant>>,
}

impl AutoRepack {
    async fn repack_if_due(&self, uid: &Uid) -> Result<()> {
        if !self.is_due(uid).await? {
            return Ok(());
        }
        let mut failed = self.failed.lock().await;
        failed.retain(|_, at| at.elapsed() < RETRY_FAILED_AFTER);
        // Again: every push made during a repack waits here for a turn it may no longer need.
        if failed.contains_key(uid) || self.ctx.shutdown.is_draining() || !self.is_due(uid).await? {
            return Ok(());
        }
        let outcome = repack::repack_repo_spawned(
            &self.ctx.backend,
            &self.ctx.cipher,
            uid,
            DEFAULT_MAX_PACK_SIZE_BYTES,
            &self.ctx.locks,
            self.kept_objects,
        )
        .await;
        match outcome {
            Ok(RepackOutcome::Repacked { before, after, .. }) => {
                info!(
                    repo = %uid,
                    packs_before = before.count,
                    packs_after = after.count,
                    bytes_before = before.bytes,
                    bytes_after = after.bytes,
                    "repacked automatically"
                );
                Ok(())
            }
            Ok(RepackOutcome::AlreadyPacked(_)) => Ok(()),
            Err(e) => {
                failed.insert(uid.clone(), Instant::now());
                Err(e)
            }
        }
    }

    /// Leaves out the packs a repack would write again as they are, near the size cap: a repo with
    /// `at_packs` of those would otherwise be repacked at every push.
    async fn is_due(&self, uid: &Uid) -> Result<bool> {
        let sizes = repack::pack_sizes(self.ctx.backend.as_ref(), uid).await?;
        let small = sizes.iter().filter(|size| **size < DEFAULT_MAX_PACK_SIZE_BYTES / 2);
        Ok(small.count() >= self.at_packs)
    }
}

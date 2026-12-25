//! Leases on the mirrors of repos that no longer exist: a server that was
//! killed during a sync leaves its lease behind, and once the repo is purged
//! nobody takes it over.

use anyhow::Result;
use gitquarry_core::backup::replica_mark;
use gitquarry_core::config::BucketConfig;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::lease::{self, OrphanLease};
use gitquarry_core::migrations;
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_wire::without_contents;
use tracing::{info, warn};

pub(super) struct OrphanLeases(Vec<OrphanLease>);

impl OrphanLeases {
    pub(super) async fn find(backend: &dyn Backend, bucket: &BucketConfig) -> Result<Self> {
        // The bucket's key is only needed, and may only exist, if there are any.
        if lease::repos_with_mirror_lease(backend).await?.is_empty() {
            return Ok(OrphanLeases(Vec::new()));
        }
        let cipher = bootstrap::open_cipher(backend, bucket.passphrase.expose()).await?;
        migrations::ensure_readable(backend, &cipher).await?;
        Ok(OrphanLeases(lease::orphan_mirror_leases(backend, &cipher).await?))
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn report(&self) {
        if self.is_empty() {
            return;
        }
        warn!("leases on the mirrors of repos that no longer exist:");
        for OrphanLease { uid, .. } in &self.0 {
            warn!("  - repo {uid}");
        }
    }

    /// Removes them, and returns how many are still there because they couldn't
    /// be removed or because the bucket is a backup's replica.
    ///
    /// # Errors
    ///
    /// It couldn't be told whether the bucket is a replica; nothing is removed.
    pub(super) async fn remove(&self, backend: &dyn Backend) -> Result<usize> {
        if self.is_empty() {
            return Ok(0);
        }
        if replica_mark::is_replica(backend).await? {
            warn!(
                "this bucket is a backup's replica ({} is there): no lease is removed from it",
                replica_mark::KEY
            );
            return Ok(self.0.len());
        }
        let mut removed = 0;
        let mut failed = 0;
        for orphan in &self.0 {
            let uid = &orphan.uid;
            match lease::remove_orphan(backend, orphan).await {
                Ok(Cas::Ok) => removed += 1,
                Ok(Cas::Conflict) => {
                    info!(
                        "the lease of repo {uid} changed just now, so it was left as it is; run fsck again to see it"
                    );
                }
                Err(e) => {
                    warn!("the lease of repo {uid} couldn't be removed: {}", without_contents(&e));
                    failed += 1;
                }
            }
        }
        if removed > 0 {
            info!("gitquarry: {removed} lease(s) removed.");
        }
        Ok(failed)
    }
}

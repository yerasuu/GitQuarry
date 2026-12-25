//! Redirects from a repo's former name that should have gone when the repo was
//! purged or something else took the name, and couldn't be removed then.

use anyhow::Result;
use gitquarry_core::backup::replica_mark;
use gitquarry_core::config::BucketConfig;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::domain::repo_redirect::{self, End, Ended};
use gitquarry_core::migrations;
use gitquarry_core::storage::{Backend, Cas, settings};
use gitquarry_wire::without_contents;
use tracing::{info, warn};

pub(super) struct EndedRedirects(Vec<Ended>);

impl EndedRedirects {
    pub(super) async fn find(backend: &dyn Backend, bucket: &BucketConfig) -> Result<Self> {
        // The bucket's key is only needed, and may only exist, if there are any.
        if settings::redirected_repo_names(backend).await?.is_empty() {
            return Ok(EndedRedirects(Vec::new()));
        }
        let cipher = bootstrap::open_cipher(backend, bucket.passphrase.expose()).await?;
        migrations::ensure_readable(backend, &cipher).await?;
        Ok(EndedRedirects(repo_redirect::ended(backend, &cipher).await?))
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn report(&self) {
        if self.is_empty() {
            return;
        }
        warn!("redirects from a former name that lead nowhere, or would again once the name is free:");
        for Ended { former, uid, end, .. } in &self.0 {
            match end {
                End::RepoGone => warn!("  - {former}: repo {uid} no longer exists"),
                End::NameTaken => warn!("  - {former}: left by repo {uid}, another repo or a group has the name now"),
            }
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
                "this bucket is a backup's replica ({} is there): no redirect is removed from it",
                replica_mark::KEY
            );
            return Ok(self.0.len());
        }
        let mut removed = 0;
        let mut failed = 0;
        for redirect in &self.0 {
            let former = &redirect.former;
            match repo_redirect::remove_ended(backend, redirect).await {
                Ok(Cas::Ok) => removed += 1,
                Ok(Cas::Conflict) => {
                    info!(
                        "the redirect from {former} changed just now, so it was left as it is; run fsck again to see it"
                    );
                }
                Err(e) => {
                    warn!(
                        "the redirect from {former} couldn't be removed: {}",
                        without_contents(&e)
                    );
                    failed += 1;
                }
            }
        }
        if removed > 0 {
            info!("gitquarry: {removed} redirect(s) removed.");
        }
        Ok(failed)
    }
}

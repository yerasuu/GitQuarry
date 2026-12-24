//! Names a repo no longer goes by and still holds, because the move away from
//! them couldn't release them. The server refuses such a name, but it stays
//! taken and nothing else tells an operator about it.

use anyhow::Result;
use gitquarry_core::config::BucketConfig;
use gitquarry_core::crypto::Cipher;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::migrations;
use gitquarry_core::storage::Backend;
use gitquarry_core::storage::settings::{self, FormerNameOutcome, FormerRepoName};
use tracing::{info, warn};

/// Every such name, with the bucket's key to release them.
pub(super) struct FormerNames {
    names: Vec<FormerRepoName>,
    /// `None` if no name is claimed at all, when it isn't needed.
    cipher: Option<Cipher>,
}

impl FormerNames {
    pub(super) async fn find(backend: &dyn Backend, bucket: &BucketConfig) -> Result<Self> {
        let claimed = settings::claimed_repo_names(backend).await?;
        if claimed.is_empty() {
            return Ok(FormerNames {
                names: Vec::new(),
                cipher: None,
            });
        }
        let cipher = bootstrap::open_cipher(backend, bucket.passphrase.expose()).await?;
        migrations::ensure_readable(backend, &cipher).await?;
        let mut names = Vec::new();
        for name in claimed {
            names.extend(settings::former_repo_name(backend, &cipher, name).await?);
        }
        Ok(FormerNames {
            names,
            cipher: Some(cipher),
        })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    pub(super) fn report(&self) {
        if self.is_empty() {
            return;
        }
        warn!("former names a move didn't release (they open nothing, but nobody else can take them):");
        for FormerRepoName { former, uid, now } in &self.names {
            warn!("  - {former}: repo {uid}, now {now}");
        }
    }

    /// Releases them, and returns how many couldn't be. One that its repo may
    /// still need is kept, which is no failure.
    pub(super) async fn release(&self, backend: &dyn Backend) -> usize {
        let Some(cipher) = &self.cipher else {
            return 0;
        };
        let mut released = 0;
        let mut failed = 0;
        for name in &self.names {
            let FormerRepoName { former, uid, now } = name;
            match settings::release_former_repo_name(backend, cipher, name).await {
                Ok(FormerNameOutcome::Released) => released += 1,
                Ok(FormerNameOutcome::NotFormer) => {
                    info!("{former} changed just now, so it was left as it is; run fsck again to see it");
                }
                Ok(FormerNameOutcome::OnlyClaim) => warn!(
                    "{former} was kept: it is the only name repo {uid} has left, because {now} doesn't lead to it; \
                     'gitquarry backfill-repo-index --apply' claims {now} for it if no other repo has it"
                ),
                Err(e) => {
                    warn!("{former} couldn't be released: {e:#}");
                    failed += 1;
                }
            }
        }
        if released > 0 {
            info!("gitquarry: {released} former name(s) released.");
        }
        failed
    }
}

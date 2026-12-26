//! Bytes of release assets that no release lists, which no page shows and no
//! quota counts: the front of `Remote::sweep_unlisted_assets`, which decides
//! what may be deleted.

use anyhow::{Context, Result};
use gitquarry_core::backup::replica_mark;
use gitquarry_core::config::BucketConfig;
use gitquarry_core::crypto::{Cipher, bootstrap};
use gitquarry_core::domain::unfinished_creation::Action;
use gitquarry_core::migrations;
use gitquarry_core::storage::remote::{Remote, UnlistedAsset, UnlistedNote, UnlistedState};
use gitquarry_core::storage::{Backend, REPOS_PREFIX};
use gitquarry_wire::time::unix_secs;
use gitquarry_wire::without_contents;
use s3db::Entity;
use std::collections::BTreeSet;
use std::sync::Arc;
use tracing::{info, warn};

#[derive(Default)]
pub(super) struct UnlistedAssets {
    /// `None` if no repo has any asset.
    cipher: Option<Arc<Cipher>>,
    repos: BTreeSet<String>,
    found: Vec<UnlistedAsset>,
    unchecked: Vec<String>,
}

fn remote(backend: &Arc<dyn Backend>, cipher: &Arc<Cipher>, repo: &str) -> Remote {
    Remote::new(
        Arc::clone(backend),
        format!("{REPOS_PREFIX}/{repo}"),
        Arc::clone(cipher),
    )
}

impl UnlistedAssets {
    /// Looks into `repos`, those with objects of releases.
    ///
    /// # Errors
    ///
    /// The bucket couldn't be opened. A repo whose assets can't be told is
    /// reported instead, and none of them is deleted.
    pub(super) async fn find(backend: &Arc<dyn Backend>, bucket: &BucketConfig, repos: &[&str]) -> Result<Self> {
        let mut assets = UnlistedAssets::default();
        if repos.is_empty() {
            return Ok(assets);
        }
        let cipher = Arc::new(bootstrap::open_cipher(backend.as_ref(), bucket.passphrase.expose()).await?);
        migrations::ensure_readable(backend.as_ref(), &cipher).await?;
        for repo in repos {
            let remote = remote(backend, &cipher, repo);
            match remote.sweep_unlisted_assets(Action::Report, unix_secs()).await {
                Ok(found) if found.is_empty() => {}
                Ok(found) => {
                    assets.repos.insert((*repo).to_string());
                    assets.found.extend(found);
                }
                Err(e) => assets
                    .unchecked
                    .push(format!("{REPOS_PREFIX}/{repo}: {}", without_contents(&e))),
            }
        }
        assets.cipher = Some(cipher);
        Ok(assets)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.found.is_empty() && self.unchecked.is_empty()
    }

    pub(super) fn none_unlisted(&self) -> bool {
        self.found.is_empty()
    }

    pub(super) fn report(&self) {
        if !self.found.is_empty() {
            warn!("release asset bytes that no release lists:");
            for UnlistedAsset { key, bytes, state } in &self.found {
                let when = match state {
                    UnlistedState::Waiting { secs } => format!(
                        "may be an upload under way, can be deleted in {} hour(s)",
                        secs.div_ceil(3600)
                    ),
                    UnlistedState::Removable => "unlisted for 24 hours, --apply deletes it".to_string(),
                    // The other states are what applying leaves.
                    _ => "not noted yet, the first --apply starts its 24 hours".to_string(),
                };
                warn!("  - {key}: {bytes} bytes, {when}");
            }
        }
        if !self.unchecked.is_empty() {
            warn!("repos whose release assets couldn't be checked, none of them deleted:");
            for repo in &self.unchecked {
                warn!("  - {repo}");
            }
        }
    }

    /// Notes them, or deletes those noted long enough ago, and returns how many
    /// couldn't be or are kept because the bucket is a backup's replica.
    ///
    /// # Errors
    ///
    /// It couldn't be told whether the bucket is a replica, or which repos have
    /// a note; nothing is deleted.
    pub(super) async fn delete(&self, backend: &Arc<dyn Backend>) -> Result<usize> {
        let Some(cipher) = self.cipher.as_ref().filter(|_| !self.found.is_empty()) else {
            return Ok(0);
        };
        if replica_mark::is_replica(backend.as_ref()).await? {
            warn!(
                "this bucket is a backup's replica ({} is there): no release asset is deleted from it",
                replica_mark::KEY
            );
            return Ok(self.found.len());
        }
        // Also those with a note and nothing unlisted any more, to drop it.
        let noted = UnlistedNote::list_keys(backend.as_ref())
            .await
            .context("listing the notes of unlisted assets")?;
        let (mut deleted, mut waiting, mut failed) = (0, 0, 0);
        for repo in self.repos.iter().cloned().chain(noted).collect::<BTreeSet<_>>() {
            let remote = remote(backend, cipher, &repo);
            let swept = match remote.sweep_unlisted_assets(Action::Apply, unix_secs()).await {
                Ok(swept) => swept,
                Err(e) => {
                    warn!("the release assets of {REPOS_PREFIX}/{repo}: {}", without_contents(&e));
                    failed += 1;
                    continue;
                }
            };
            for UnlistedAsset { key, state, .. } in swept {
                match state {
                    UnlistedState::Removed => deleted += 1,
                    UnlistedState::Failed(e) => {
                        warn!("{key} couldn't be deleted: {e}");
                        failed += 1;
                    }
                    _ => waiting += 1,
                }
            }
        }
        if deleted > 0 {
            info!("gitquarry: {deleted} unlisted release asset(s) deleted.");
        }
        if waiting > 0 {
            info!("gitquarry: {waiting} unlisted release asset(s) noted; --apply deletes them 24 hours after that.");
        }
        Ok(failed)
    }
}

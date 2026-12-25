//! Names a repo no longer goes by and still holds, because the move away from
//! them couldn't release them. The server refuses such a name, but it stays
//! taken and nothing else tells an operator about it. For a repo whose move lost
//! the new name to another one it is the way back, see
//! [`gitquarry_core::domain::repo_name_repair`].

use anyhow::Result;
use gitquarry_core::backup::replica_mark;
use gitquarry_core::config::BucketConfig;
use gitquarry_core::crypto::Cipher;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::domain::repo_name_repair::{self, PutBack};
use gitquarry_core::migrations;
use gitquarry_core::storage::Backend;
use gitquarry_core::storage::settings::{self, FormerNameOutcome, FormerRepoName};
use gitquarry_core::storage::uid::Uid;
use gitquarry_wire::without_contents;
use std::collections::HashMap;
use tracing::{info, warn};

/// Every such name, with the bucket's key to release them.
pub(super) struct FormerNames {
    names: Vec<FormerRepoName>,
    /// The only name left to a repo that opens under none, and that it can go
    /// back to. One that holds several stays in `names`: which of them was the
    /// last, and whose the repo was then, isn't known.
    stranded: Vec<FormerRepoName>,
    /// `None` if no name is claimed at all, when it isn't needed.
    cipher: Option<Cipher>,
}

impl FormerNames {
    pub(super) async fn find(backend: &dyn Backend, bucket: &BucketConfig) -> Result<Self> {
        let claimed = settings::claimed_repo_names(backend).await?;
        if claimed.is_empty() {
            return Ok(FormerNames {
                names: Vec::new(),
                stranded: Vec::new(),
                cipher: None,
            });
        }
        let cipher = bootstrap::open_cipher(backend, bucket.passphrase.expose()).await?;
        migrations::ensure_readable(backend, &cipher).await?;
        let mut found = Vec::new();
        for name in claimed {
            found.extend(settings::former_repo_name(backend, &cipher, name).await?);
        }
        let mut held: HashMap<Uid, usize> = HashMap::new();
        for name in &found {
            *held.entry(name.uid.clone()).or_default() += 1;
        }
        let (mut names, mut stranded) = (Vec::new(), Vec::new());
        for name in found {
            if held.get(&name.uid) == Some(&1) && repo_name_repair::is_stranded(backend, &cipher, &name).await? {
                stranded.push(name);
            } else {
                names.push(name);
            }
        }
        Ok(FormerNames {
            names,
            stranded,
            cipher: Some(cipher),
        })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.names.is_empty() && self.stranded.is_empty()
    }

    pub(super) fn report(&self) {
        if !self.stranded.is_empty() {
            warn!(
                "repos that open under no name, because another one took theirs during a move (--apply puts them back \
                 under the name before it):"
            );
            for FormerRepoName { former, uid, now } in &self.stranded {
                warn!("  - {former}: repo {uid}, calls itself {now}");
            }
        }
        if self.names.is_empty() {
            return;
        }
        warn!("former names a move didn't release (they open nothing, but nobody else can take them):");
        for FormerRepoName { former, uid, now } in &self.names {
            warn!("  - {former}: repo {uid}, now {now}");
        }
    }

    /// Puts the stranded repos back under the name they have left, and returns
    /// how many couldn't be, or weren't because the bucket is a backup's replica.
    ///
    /// # Errors
    ///
    /// It couldn't be told whether the bucket is a replica; nothing is written.
    pub(super) async fn put_back(&self, backend: &dyn Backend) -> Result<usize> {
        let Some(cipher) = self.cipher.as_ref().filter(|_| !self.stranded.is_empty()) else {
            return Ok(0);
        };
        if replica_mark::is_replica(backend).await? {
            warn!(
                "this bucket is a backup's replica ({} is there): no repo is put back in it",
                replica_mark::KEY
            );
            return Ok(self.stranded.len());
        }
        let mut done = 0;
        let mut failed = 0;
        for name in &self.stranded {
            let FormerRepoName { former, uid, .. } = name;
            match repo_name_repair::put_back(backend, cipher, name).await {
                Ok(PutBack::Done) => done += 1,
                Ok(PutBack::Changed) => {
                    info!("repo {uid} changed just now, so it was left as it is; run fsck again to see it");
                }
                Ok(PutBack::NoOwner) => {
                    warn!(
                        "repo {uid} wasn't put back under {former}: no user or group has that namespace any more; an \
                         admin's bulk move gives it another name"
                    );
                    failed += 1;
                }
                Err(e) => {
                    warn!(
                        "repo {uid} couldn't be put back under {former}: {}",
                        without_contents(&e)
                    );
                    failed += 1;
                }
            }
        }
        if done > 0 {
            info!("gitquarry: {done} repo(s) put back under their former name.");
        }
        Ok(failed)
    }

    /// Releases the others, and returns how many couldn't be. One that its repo may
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
                     'gitquarry backfill-repo-index --apply' claims {now} for it if no other repo has it, and an \
                     admin's bulk move gives it a new one if one does"
                ),
                Err(e) => {
                    warn!("{former} couldn't be released: {}", without_contents(&e));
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

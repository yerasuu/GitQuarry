//! Restores a repo's config without opening the repo to anybody it is closed to
//! now: an older backup may hold it from when it was public, or from another owner
//! ([`super::restore_guards`]). If the live config is gone, as after a purge, the replica's says what it was last.

use crate::backup::deletion::{self, DeletionOutcome, RestoredDeletion};
use crate::backup::never_back::Sealed;
use crate::backup::restore_guards::{self, Latest, RestoredGuards};
use crate::backup::restore_issues::decode_map;
use crate::crypto::CompressionStrategy;
use crate::storage::entities::{RepoConfig, Visibility};
use crate::storage::uid::Uid;
use crate::storage::{Cas, settings};
use anyhow::{Context, Result, bail};
use s3db::Entity;

/// A repo whose visibility in the backup a restore doesn't bring back, as the repo
/// is or may be more closed now.
#[derive(Debug, Clone, PartialEq)]
pub struct RestoredVisibility {
    pub repo: Uid,
    /// Its full name in the backup.
    pub name: String,
    pub backup: Visibility,
    /// Of the live repo, or of the replica's copy if the live bucket has none.
    /// `None` if that one can't be read, and then it is restored as private.
    pub now: Option<Visibility>,
    /// The most open one that shows the repo to nobody that either of them hides it
    /// from, so it may be neither.
    pub restored: Visibility,
}

/// What to do with a backup that holds the repo as deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Deletion {
    /// Settled against the live repo, see [`RestoredDeletion`].
    Settle,
    /// Restored as it is: the caller takes it off.
    Keep,
}

/// Which copy of a config to restore, and over what.
pub(super) struct ConfigRestore<'a> {
    pub(super) backup: Sealed<'a>,
    /// What the keys of `backup` have before the live ones: nothing for the
    /// replica's own copy.
    pub(super) prefix: &'a str,
    pub(super) live: Sealed<'a>,
    pub(super) deletion: Deletion,
    pub(super) dry_run: bool,
}

/// What the restore didn't simply write back.
pub(super) struct RestoredConfig {
    /// The repo's full name from now on.
    pub(super) full_name: String,
    pub(super) guards: Option<RestoredGuards>,
    pub(super) visibility: Option<RestoredVisibility>,
    pub(super) deletion: Option<RestoredDeletion>,
}

enum Stored {
    Missing,
    Unreadable,
    Config(Box<RepoConfig>),
}

/// `None` unless `plain` is a config. A list isn't, though serde would take it for
/// one: a public one, as that is what a config says that doesn't say.
fn decode(plain: &[u8]) -> Option<RepoConfig> {
    decode_map(plain)?;
    rmp_serde::from_slice(plain).ok()
}

/// The config at `key` and its etag. One that is there and doesn't open isn't an
/// error, but [`Stored::Unreadable`]: the restore is what mends it.
async fn stored(bucket: Sealed<'_>, key: &str) -> Result<(Stored, Option<String>)> {
    let (sealed, etag) = bucket.backend.get(key).await?;
    if etag.is_none() {
        return Ok((Stored::Missing, None));
    }
    let opened = bucket.cipher.open(key, &sealed).ok();
    let config = opened.and_then(|plain| decode(&plain)).map(Box::new);
    Ok((config.map_or(Stored::Unreadable, Stored::Config), etag))
}

impl ConfigRestore<'_> {
    /// Restores the config of repo `uid`, or under a dry run only says what would
    /// become of it.
    ///
    /// # Errors
    ///
    /// The backup's config can't be read, the bucket failed, the live one kept
    /// changing, or it can't be read and [`Deletion::Settle`] depends on it. Nothing
    /// was written then.
    pub(super) async fn restore(&self, uid: &Uid) -> Result<RestoredConfig> {
        let live_key = RepoConfig::COLLECTION.key(uid.as_str())?;
        let key = format!("{}{live_key}", self.prefix);
        let (sealed, etag) = self
            .backup
            .backend
            .get(&key)
            .await
            .context("reading the backup object")?;
        if etag.is_none() {
            bail!("vanished from the backup mid-restore");
        }
        let plain = self
            .backup
            .cipher
            .open(&key, &sealed)
            .context("opening the backup object")?;
        let held: RepoConfig = decode(&plain).context("the backup's repo config is invalid")?;
        for _ in 0..3 {
            // Judged again at each etag: the repo may be closed while this runs.
            let (live, etag) = stored(self.live, &live_key)
                .await
                .context("reading the live repo config")?;
            let replicated = match &live {
                Stored::Missing => self.replicated(&live_key).await?,
                Stored::Unreadable | Stored::Config(_) => Stored::Missing,
            };
            let latest = if matches!(live, Stored::Missing) {
                &replicated
            } else {
                &live
            };
            let (visibility, now, latest) = match latest {
                Stored::Missing => (held.visibility, None, Latest::Missing),
                Stored::Unreadable => (Visibility::Private, None, Latest::Unreadable),
                Stored::Config(latest) => (
                    held.visibility.strictest(latest.visibility),
                    Some(latest.visibility),
                    Latest::Config(latest),
                ),
            };
            let (mut config, guards) = restore_guards::settle(&held, &latest);
            config.visibility = visibility;
            let deletion = match (self.deletion, held.deleted_at) {
                (Deletion::Keep, _) | (Deletion::Settle, None) => None,
                (Deletion::Settle, Some(_)) => Some(match &live {
                    Stored::Unreadable => {
                        bail!("the live repo config can't be read, so the repo may not be deleted now")
                    }
                    Stored::Config(live) if live.deleted_at.is_none() => DeletionOutcome::KeptLive,
                    Stored::Config(_) | Stored::Missing => DeletionOutcome::GraceRestarted,
                }),
            };
            if !self.dry_run {
                let written = if deletion.is_none() && config == held {
                    let resealed = self
                        .live
                        .cipher
                        .seal(&live_key, &plain, CompressionStrategy::None)
                        .context("re-encrypting the repo config")?;
                    self.live.backend.put_cas(&live_key, resealed, etag.as_deref()).await
                } else {
                    let config = match deletion {
                        Some(outcome) => deletion::settled(config.clone(), outcome),
                        None => config.clone(),
                    };
                    let (backend, cipher) = (self.live.backend, self.live.cipher);
                    settings::put_repo_config(backend, uid.as_str(), &config, etag.as_deref(), cipher).await
                };
                if written.context("writing the live repo config")? == Cas::Conflict {
                    continue;
                }
                if deletion == Some(DeletionOutcome::GraceRestarted) {
                    settings::index_deleted(self.live.backend, self.live.cipher, uid)
                        .await
                        .context("listing the repo for its purge: it stays deleted, run the restore again")?;
                }
            }
            return Ok(RestoredConfig {
                full_name: config.full_name,
                guards: (!guards.is_empty()).then(|| RestoredGuards {
                    repo: uid.clone(),
                    name: held.full_name.clone(),
                    kept: guards,
                }),
                visibility: (visibility != held.visibility).then(|| RestoredVisibility {
                    repo: uid.clone(),
                    name: held.full_name.clone(),
                    backup: held.visibility,
                    now,
                    restored: visibility,
                }),
                deletion: deletion.map(|outcome| RestoredDeletion {
                    uid: uid.clone(),
                    name: held.full_name.clone(),
                    outcome,
                }),
            });
        }
        bail!("too many write conflicts restoring it (gave up after 3 attempts)")
    }

    /// The replica's config, for a repo that the live bucket has none of. Under the
    /// live cipher, as a replica holds the live bucket's own ciphertext.
    async fn replicated(&self, live_key: &str) -> Result<Stored> {
        let replica = Sealed {
            backend: self.backup.backend,
            cipher: self.live.cipher,
        };
        let (found, _etag) = stored(replica, live_key)
            .await
            .context("reading the replica's repo config")?;
        Ok(found)
    }
}

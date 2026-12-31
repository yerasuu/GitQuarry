//! Keeps [`super::snapshot::restore`] from undoing pushes nobody was told
//! about: a snapshot taken with `backup_snapshot_blobs` holds every repo's
//! `refs.json`, and writing them back takes the whole instance to the day of
//! the snapshot. The live refs are compared before anything is written, and
//! each is only replaced while it is still the one that was compared, the
//! same as [`super::restore_repo`] does for one repo.

use crate::backup::pager::KeyPages;
use crate::backup::restore_packs::Reuse;
use crate::backup::restore_repo::{decode_refs, differing, put_refs};
use crate::crypto::{Cipher, CompressionStrategy};
use crate::storage::remote::{MANIFEST_SUFFIX, Manifest};
use crate::storage::uid::Uid;
use crate::storage::{Backend, REPOS_PREFIX, settings};
use anyhow::{Context, Result, bail};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// A live repo whose refs aren't the snapshot's.
#[derive(Debug)]
pub struct ChangedRepo {
    pub uid: Uid,
    /// `None` when its live config is gone or can't be read.
    pub name: Option<String>,
    /// As [`super::restore_repo::RepoRestoreReport::refs_changed`].
    pub refs: Vec<String>,
}

impl std::fmt::Display for ChangedRepo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let refs = self.refs.join(", ");
        match &self.name {
            Some(name) => write!(f, "{name} ({}): {refs}", self.uid),
            None => write!(f, "{}: {refs}", self.uid),
        }
    }
}

/// [`Mode::Apply`](super::restore_repo::Mode::Apply) refused, with nothing
/// written, because the snapshot would undo what these repos hold.
#[derive(Debug)]
pub struct ReposDiffer(pub Vec<ChangedRepo>);

impl std::fmt::Display for ReposDiffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the live refs of {} repo(s) differ from the snapshot's",
            self.0.len()
        )
    }
}

impl std::error::Error for ReposDiffer {}

/// The live refs as they were before the restore wrote anything.
pub(super) struct LiveRefs {
    /// By uid, for each repo whose `refs.json` the snapshot holds; `None` if
    /// there is no live one.
    etags: HashMap<String, Option<String>>,
    /// The uids of those whose live refs are the snapshot's.
    same: HashSet<String>,
    pub(super) changed: Vec<ChangedRepo>,
}

impl LiveRefs {
    /// Compares each `refs.json` under `prefix`, the snapshot's own, with the
    /// live one. A live one that is missing or damaged is a reason to restore
    /// it, so it never counts as changed.
    ///
    /// # Errors
    ///
    /// The snapshot can't be listed, or a `refs.json` of either side can't be
    /// downloaded.
    pub(super) async fn compare(
        snapshot: &Arc<dyn Backend>,
        snapshot_cipher: &Cipher,
        prefix: &str,
        live: &dyn Backend,
        live_cipher: &Cipher,
    ) -> Result<Self> {
        let mut found = LiveRefs {
            etags: HashMap::new(),
            same: HashSet::new(),
            changed: Vec::new(),
        };
        let mut keys = KeyPages::new(Arc::clone(snapshot), &format!("{prefix}{REPOS_PREFIX}/"));
        while let Some((snapshot_key, _size)) = keys.next().await? {
            let Some(live_key) = snapshot_key.strip_prefix(prefix) else {
                continue;
            };
            let Some((uid, MANIFEST_SUFFIX)) = repo_key(live_key) else {
                continue;
            };
            let (sealed, etag) = live
                .get(live_key)
                .await
                .with_context(|| format!("reading the live {live_key}"))?;
            let exists = etag.is_some();
            found.etags.insert(uid.to_string(), etag);
            if !exists {
                continue;
            }
            let current = match decode_refs(live_cipher, live_key, &sealed) {
                Ok(current) => current,
                Err(e) => {
                    tracing::warn!(target: "gitquarry_core::backup", %uid, error = %e, "the live refs.json is damaged");
                    continue;
                }
            };
            let (sealed, _etag) = snapshot
                .get(&snapshot_key)
                .await
                .with_context(|| format!("reading the snapshot's {live_key}"))?;
            // A copy that doesn't open is never written: the restore reports it
            // and leaves the live refs alone.
            let Ok(plain) = snapshot_cipher.open(&snapshot_key, &sealed) else {
                continue;
            };
            // One that opens is, whatever it holds, so refs this binary can't
            // read count as undoing all the live ones.
            let held = rmp_serde::from_slice::<Manifest>(&plain).unwrap_or_default();
            let refs = differing(&current, &held);
            if refs.is_empty() {
                found.same.insert(uid.to_string());
            } else {
                // Only a label for the operator: the uid is enough without it.
                let config = settings::find_repo_config(live, uid, live_cipher).await.ok().flatten();
                found.changed.push(ChangedRepo {
                    uid: Uid::from(uid.to_string()),
                    name: config.map(|(config, _etag)| config.full_name),
                    refs,
                });
            }
        }
        Ok(found)
    }

    /// Which live packs of repo `uid` can stay for the snapshot's refs. Without
    /// any refs in the snapshot the live ones stay, and with them their packs.
    pub(super) fn reusable_packs(&self, uid: &str) -> Reuse {
        match self.etags.get(uid) {
            Some(Some(etag)) if !self.same.contains(uid) => Reuse::SinceRefs(etag.clone()),
            _ => Reuse::Any,
        }
    }

    /// Whether `live_key`, of repo `uid`, still is the `refs.json` that was
    /// compared. Always so for a repo without one in the snapshot.
    pub(super) async fn unchanged(&self, live: &dyn Backend, uid: &str) -> Result<bool> {
        let Some(compared) = self.etags.get(uid) else {
            return Ok(true);
        };
        let key = format!("{REPOS_PREFIX}/{uid}/{MANIFEST_SUFFIX}");
        let (_, etag) = live.get(&key).await.context("reading the live refs.json")?;
        Ok(etag == *compared)
    }

    /// Writes the snapshot's `refs.json` of repo `uid` over the one that was
    /// compared, and returns the bytes written.
    ///
    /// # Errors
    ///
    /// The snapshot's doesn't open, or the live one isn't the compared one any
    /// more; it is left as it is then.
    pub(super) async fn restore(
        &self,
        snapshot: &dyn Backend,
        snapshot_cipher: &Cipher,
        snapshot_key: &str,
        live: &dyn Backend,
        live_cipher: &Cipher,
        uid: &str,
    ) -> Result<u64> {
        let (sealed, etag) = snapshot
            .get(snapshot_key)
            .await
            .context("reading the snapshot object")?;
        if etag.is_none() {
            bail!("vanished from the snapshot mid-restore");
        }
        let plain = snapshot_cipher
            .open(snapshot_key, &sealed)
            .context("opening the snapshot object")?;
        let key = format!("{REPOS_PREFIX}/{uid}/{MANIFEST_SUFFIX}");
        let resealed = live_cipher
            .seal(&key, &plain, CompressionStrategy::None)
            .context("re-sealing the snapshot object for the live key")?;
        let written = resealed.len() as u64;
        let compared = self.etags.get(uid).and_then(Option::as_deref);
        put_refs(live, &key, resealed, compared).await?;
        Ok(written)
    }
}

/// `repos/<uid>/<tail>` as `(uid, tail)`.
pub(super) fn repo_key(live_key: &str) -> Option<(&str, &str)> {
    live_key.strip_prefix(REPOS_PREFIX)?.strip_prefix('/')?.split_once('/')
}

//! A repo's git data in the bucket: the pack set under `objects/pack/`, the manifest `refs.json` and
//! the pack catalog `packs.json` (read only in this release, see [`super::pack_catalog`]).
//!
//! Every read and write of them goes through [`RepoStore`]; [`Remote`]'s methods of the same names
//! are its public face. The exceptions work on whole prefixes, not on packs or the manifest as such:
//! [`Remote::copy_contents_to`], [`Remote::delete_all`], and the key classifiers of backup, fsck and
//! `maintenance::repack::pack_stats`, which must follow any layout change made here.
//! Invariants other code relies on (decision #588):
//!
//! - **Pack before manifest.** A pack is fully uploaded (`.pack`, then `.idx`) before any manifest CAS
//!   that names its objects is attempted. The mirror sync's etag marker (`mirror::sync_bare_repo_from_s3`)
//!   depends on it: an unchanged manifest etag means the mirror already holds every pack the refs need.
//! - **The manifest is the only mutable object of a repo's git data**, written only by compare-and-swap
//!   on its etag. A conflict is
//!   handed back to the caller and never retried here: each writer has its own merge rule (the push hook
//!   merges disjoint refs, others re-read and re-check).
//! - **The live pack set is a LIST** of `objects/pack/`: the catalog is advisory and nothing writes it yet,
//!   so a pack becomes live as soon as its `.pack` lands. Packs are immutable, and no name is ever uploaded
//!   twice (`git::unique_pack_name`), or an upload could land under a name a repack is about to delete.
//!   A restore from a backup names its packs by a rule of its own to the same end (`backup::restore_packs`).
//!   Its `.idx` may be missing, before the upload ends or when the bucket kept only the `.pack` of a deleted
//!   pack: [`RepoStore::download_pack`] then makes it. Leaving such a pack out of the list instead would let a
//!   repack drop objects that no ref reaches but a mirror's record still needs.
//! - **A pack belongs to the manifest version it was built against.** It leaves out what that version's refs
//!   reach, and only a CAS on that version's etag may rely on it. A writer whose CAS conflicts packs again
//!   against the fresh manifest and uploads again: a repack may have deleted the pack, or what it left out.
//! - **A copy pairs refs and packs of the same moment**, which no manifest read next to a listing are by
//!   themselves: see [`RepoStore::settled_packs`].
//! - **Deletion.** A pack is deleted only once every object it holds is in another listed pack (the repack
//!   confirms its new packs in a fresh listing first), or once no ref can come to need it: the repack lists
//!   the packs, then [`RepoStore::fence_writers`], then reads the refs. There is no retired prefix yet: the grace period
//!   before a physical delete is the catalog's job (#588, phase 3) and belongs in this module.
//!   The bucket may delete a `.pack` and keep its `.idx`, which is in no list of packs then: see
//!   [`RepoStore::delete_lone_indexes`].
//! - **AAD is the object's own key.** Moving a pack to another key is a decrypt and re-seal, never a byte
//!   copy, so a retirement by key prefix would cost a full rewrite.

use super::pack_catalog::{PACK_CATALOG_SUFFIX, PackCatalog};
use super::{REPO_CONFIG_SUFFIX, Remote, list_all_keys};
use crate::git::{self, ObjectFormat};
use crate::storage::entities::RepoConfig;
use crate::storage::uncached::Uncached;
use crate::storage::{Backend, Cas, all_deleted, cas_retry_backoff, get_json, put_json};
use anyhow::{Context, Result, bail};
use futures::stream::{self, TryStreamExt};
use gitquarry_wire::without_contents;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;
use std::sync::Arc;
use tracing::warn;

/// Name of the object that acts as a repo's source of truth: refs + HEAD.
/// Always updated via compare-and-swap on its etag.
pub const MANIFEST_SUFFIX: &str = "refs.json";
pub(super) const PACK_PREFIX: &str = "objects/pack";
/// How many packs [`RepoStore::download_missing_packs`] downloads at once.
/// Bounded, not all-at-once: a repo with hundreds of small packs
/// (pre-`repack`) shouldn't open hundreds of simultaneous connections to the
/// storage backend.
const DOWNLOAD_CONCURRENCY: usize = 8;
/// Each one past the first follows a repack that ended during the one before.
const DOWNLOAD_MAX_ATTEMPTS: u32 = 4;
const FENCE_MAX_ATTEMPTS: u32 = 8;
/// Over a minute: a repack deletes the packs it replaced one after the other, and
/// the listing doesn't stand still until it is done.
const SETTLE_MAX_ATTEMPTS: u32 = 200;

#[derive(Debug, Default, Serialize, Deserialize, Clone, PartialEq)]
pub struct Manifest {
    #[serde(default)]
    pub refs: BTreeMap<String, String>,
    #[serde(default)]
    pub head: Option<String>,
}

/// The packs and manifest of the repo under one [`Remote`]'s prefix.
pub(crate) struct RepoStore<'a> {
    remote: &'a Remote,
}

impl<'a> RepoStore<'a> {
    pub(super) fn new(remote: &'a Remote) -> Self {
        RepoStore { remote }
    }

    /// Current manifest and its etag. The etag is `None` if the repo
    /// doesn't exist in the bucket yet.
    pub(crate) async fn get_manifest(&self) -> Result<(Manifest, Option<String>)> {
        let remote = self.remote;
        get_json(remote.backend.as_ref(), &remote.key(MANIFEST_SUFFIX), &remote.cipher).await
    }

    /// The manifest as the bucket holds it now, past the backend's read cache,
    /// which can still answer with the one from before a push: that push's
    /// hook wrote it from another process.
    ///
    /// The cache keeps the one it had, which is what the served mirror was
    /// synced to: given a newer one while the mirror's refs are being moved, a
    /// later sync that goes by the cache would take the mirror back to it.
    ///
    /// # Errors
    ///
    /// The repo has no manifest, or it can't be read.
    pub(crate) async fn get_manifest_uncached(&self) -> Result<Manifest> {
        self.get_uncached(MANIFEST_SUFFIX).await
    }

    /// The manifest as the bucket holds it now, with its etag, or `None` for a
    /// repo that has none. The backend's caches take it in.
    pub(crate) async fn find_latest_manifest(&self) -> Result<Option<(Manifest, String)>> {
        let key = self.remote.key(MANIFEST_SUFFIX);
        let (sealed, Some(etag)) = self.remote.backend.get_uncached(&key).await? else {
            return Ok(None);
        };
        Ok(Some((self.open(&key, &sealed)?, etag)))
    }

    async fn get_uncached<T: DeserializeOwned>(&self, suffix: &str) -> Result<T> {
        let key = self.remote.key(suffix);
        let sealed = self.get_sealed_uncached(&key).await?;
        self.open(&key, &sealed)
    }

    async fn get_sealed_uncached(&self, key: &str) -> Result<Vec<u8>> {
        let (sealed, etag) = Uncached(Arc::clone(&self.remote.backend)).get(key).await?;
        if etag.is_none() {
            bail!("{key} doesn't exist");
        }
        Ok(sealed)
    }

    fn open<T: DeserializeOwned>(&self, key: &str, sealed: &[u8]) -> Result<T> {
        let plain = self
            .remote
            .cipher
            .open(key, sealed)
            .with_context(|| format!("decrypting {key}"))?;
        rmp_serde::from_slice(&plain).with_context(|| format!("{key} is invalid"))
    }

    /// The manifest's etag alone, without decrypting or decoding it: one raw
    /// `get`, which the s3db cache usually answers from memory.
    pub(crate) async fn get_manifest_etag(&self) -> Result<Option<String>> {
        let (_, etag) = self.remote.backend.get(&self.remote.key(MANIFEST_SUFFIX)).await?;
        Ok(etag)
    }

    /// Compare-and-swap of the manifest. `expected_etag = None` means "must
    /// not exist yet". Every ref of a repo is published here, and so this is
    /// where the remote's [`super::WriteGuard`] is asked.
    pub(crate) async fn put_manifest(&self, manifest: &Manifest, expected_etag: Option<&str>) -> Result<Cas> {
        let remote = self.remote;
        remote.check_guard().await?;
        put_json(
            remote.backend.as_ref(),
            &remote.key(MANIFEST_SUFFIX),
            manifest,
            expected_etag,
            &remote.cipher,
        )
        .await
    }

    /// Rewrites the manifest unchanged for the sake of its new etag. Every write based on an earlier
    /// read of it then conflicts, including one queued in a spool to be replayed later, so whoever
    /// uploaded a pack before this call either has its refs in the manifest now or has to upload again.
    ///
    /// # Errors
    ///
    /// The repo has no manifest, or other writers won every attempt.
    pub(crate) async fn fence_writers(&self) -> Result<()> {
        self.fence_writers_if(|_| true).await.map(|_| ())
    }

    /// The manifest as the bucket holds it once no write tried before this call can land any more.
    /// One that failed may still be in a spool, which would deliver it later.
    ///
    /// # Errors
    ///
    /// As [`Self::fence_writers`]: such a write may then still land.
    pub(crate) async fn settle_manifest(&self) -> Result<Manifest> {
        self.fence_writers().await?;
        self.get_manifest_uncached().await
    }

    /// [`Self::fence_writers`] while the repo has `tag`; `false`, writing nothing, once it doesn't.
    /// For whoever has just stored something that a delete of the tag looks for: a delete that
    /// looked too early conflicts with this write and looks again.
    ///
    /// # Errors
    ///
    /// As [`Self::fence_writers`].
    pub(crate) async fn fence_tag(&self, tag: &str) -> Result<bool> {
        let name = format!("refs/tags/{tag}");
        self.fence_writers_if(|manifest| manifest.refs.contains_key(&name))
            .await
    }

    async fn fence_writers_if(&self, wanted: impl Fn(&Manifest) -> bool) -> Result<bool> {
        for attempt in 1..=FENCE_MAX_ATTEMPTS {
            let (manifest, etag) = self.get_manifest().await?;
            let Some(etag) = etag else {
                bail!("the repo has no {MANIFEST_SUFFIX}: it is damaged or still being created");
            };
            if !wanted(&manifest) {
                return Ok(false);
            }
            if self.put_manifest(&manifest, Some(&etag)).await? == Cas::Ok {
                return Ok(true);
            }
            cas_retry_backoff(attempt).await;
        }
        bail!("{MANIFEST_SUFFIX} kept changing for {FENCE_MAX_ATTEMPTS} attempts, retry when the repo is quieter")
    }

    /// The pack catalog and its etag, `None` when the repo has none (every repo written before the
    /// catalog existed). Not cached: the etag a later catalog CAS needs must be the stored one.
    ///
    /// # Errors
    ///
    /// The object exists but doesn't open under its own key, isn't a catalog, or is of a format this
    /// binary doesn't read (`UnsupportedPackCatalog`). None of these is ever read as "no catalog".
    pub(crate) async fn get_pack_catalog(&self) -> Result<Option<(PackCatalog, String)>> {
        let key = self.remote.key(PACK_CATALOG_SUFFIX);
        let (sealed, etag) = self.remote.backend.get(&key).await?;
        let Some(etag) = etag else {
            return Ok(None);
        };
        let plain = self
            .remote
            .cipher
            .open(&key, &sealed)
            .with_context(|| format!("decrypting {key}"))?;
        Ok(Some((PackCatalog::decode(&key, &plain)?, etag)))
    }

    /// `true` if the repo has a manifest. Never from the read cache, which
    /// remembers a missing one too: a create that was told so would take the
    /// name of a repo another process has finished since.
    pub(crate) async fn exists(&self) -> Result<bool> {
        self.is_stored(MANIFEST_SUFFIX).await
    }

    /// Base names (`pack-<sha>`) of the packs stored on the remote, sorted.
    pub(crate) async fn list_pack_names(&self) -> Result<Vec<String>> {
        let prefix = self.remote.key(&format!("{PACK_PREFIX}/"));
        let names: BTreeSet<String> = list_all_keys(self.remote.backend.as_ref(), &prefix)
            .await?
            .into_iter()
            .filter_map(|key| {
                let file_name = key.rsplit('/').next()?;
                file_name.strip_suffix(".pack").map(str::to_string)
            })
            .collect();
        Ok(names.into_iter().collect())
    }

    /// The manifest as the bucket holds it now, and the files of packs that hold
    /// all it names, as suffixes under the repo's prefix. A repack may delete
    /// them from then on.
    ///
    /// Neither a listing nor a manifest read beside it is a moment of the repo: a
    /// listing in pages can miss both a pack that is replaced and the one that
    /// replaces it, and a repack drops what a manifest just read no longer
    /// names. So the manifest has to be the same object before and after two
    /// listings, and the second has to have every pack of the first. Whichever
    /// repack deletes a pack meanwhile has then fenced the writers before the
    /// first read, so that pack was there already. Either the first listing has
    /// it, and the second tells that it went, or it went before the first was
    /// done, and the second has the packs that replaced it.
    ///
    /// # Errors
    ///
    /// The repo has no manifest, the bucket can't be read, or the repo never
    /// stood still.
    pub(super) async fn settled_packs(&self) -> Result<(Manifest, BTreeSet<String>)> {
        let key = self.remote.key(MANIFEST_SUFFIX);
        for attempt in 1..=SETTLE_MAX_ATTEMPTS {
            // Every write seals the manifest anew, one that leaves it as it was too.
            let sealed = self.get_sealed_uncached(&key).await?;
            let earlier = self.list_pack_files().await?;
            let files = self.list_pack_files().await?;
            let is_pack = |file: &&String| file.ends_with(".pack");
            if earlier.iter().filter(is_pack).all(|pack| files.contains(pack))
                && self.get_sealed_uncached(&key).await? == sealed
            {
                return Ok((self.open(&key, &sealed)?, files));
            }
            cas_retry_backoff(attempt).await;
        }
        bail!("the repo's refs and packs kept changing, retry when it is quieter")
    }

    /// The `.pack` files stored, and the `.idx` of those that have one.
    async fn list_pack_files(&self) -> Result<BTreeSet<String>> {
        let root = self.remote.key("");
        let prefix = self.remote.key(&format!("{PACK_PREFIX}/"));
        let mut files: BTreeSet<String> = list_all_keys(self.remote.backend.as_ref(), &prefix)
            .await?
            .into_iter()
            .filter_map(|key| key.strip_prefix(&root).map(str::to_string))
            .collect();
        let packs: HashSet<String> = files
            .iter()
            .filter_map(|file| file.strip_suffix(".pack").map(str::to_string))
            .collect();
        files.retain(|file| {
            file.rsplit_once('.')
                .is_some_and(|(base, ext)| matches!(ext, "pack" | "idx") && packs.contains(base))
        });
        Ok(files)
    }

    /// The keys of the `.idx` listed without their `.pack`.
    pub(crate) async fn list_lone_indexes(&self) -> Result<Vec<String>> {
        let prefix = self.remote.key(&format!("{PACK_PREFIX}/pack-"));
        let keys: HashSet<String> = list_all_keys(self.remote.backend.as_ref(), &prefix)
            .await?
            .into_iter()
            .collect();
        let is_lone = |key: &String| {
            key.strip_suffix(".idx")
                .is_some_and(|base| !keys.contains(&format!("{base}.pack")))
        };
        Ok(keys.iter().filter(|key| is_lone(key)).cloned().collect())
    }

    /// Deletes those of `found`, a [`Self::list_lone_indexes`] of before this
    /// call, that still have no `.pack`, and returns how many.
    ///
    /// One listing isn't enough: a page or a directory read while a pack is
    /// uploaded can have its `.idx` and not the `.pack` that landed before. Once
    /// an `.idx` was seen its `.pack` had landed, so a listing begun later that
    /// lacks it means that it was deleted. A copy of a whole repo, as a fork
    /// starts as, may write the `.idx` first; losing it then costs what
    /// [`Self::download_pack`] does without one.
    ///
    /// # Errors
    ///
    /// The bucket couldn't be listed, or it kept some of them.
    pub(crate) async fn delete_lone_indexes(&self, found: &[String]) -> Result<usize> {
        if found.is_empty() {
            return Ok(0);
        }
        let mut lone = self.list_lone_indexes().await?;
        lone.retain(|key| found.contains(key));
        if !lone.is_empty() {
            self.remote
                .backend
                .delete_many(&lone)
                .await
                .and_then(all_deleted)
                .context("deleting the .idx whose .pack is gone")?;
        }
        Ok(lone.len())
    }

    /// Uploads `.pack` then `.idx`. That order matters: git only considers a
    /// pack valid once it sees the `.idx`, so a concurrent reader that sees
    /// the `.idx` already has the `.pack` guaranteed complete.
    pub(crate) async fn upload_pack(&self, base_name: &str, pack_path: &Path, idx_path: &Path) -> Result<()> {
        self.remote
            .upload_file(&format!("{PACK_PREFIX}/{base_name}.pack"), pack_path)
            .await?;
        self.remote
            .upload_file(&format!("{PACK_PREFIX}/{base_name}.idx"), idx_path)
            .await?;
        Ok(())
    }

    /// Downloads `.idx` and `.pack` to `dest_dir`. `.pack` goes second for
    /// the same reason as [`Self::upload_pack`], but in reverse: both files
    /// land under their final name only once complete. An `.idx` that isn't in
    /// the bucket is made from the `.pack`.
    pub(crate) async fn download_pack(&self, base_name: &str, dest_dir: &Path) -> Result<()> {
        let idx = format!("{PACK_PREFIX}/{base_name}.idx");
        let idx_dest = dest_dir.join(format!("{base_name}.idx"));
        if self.remote.download_file(&idx, &idx_dest).await.is_err() {
            // It fails for a missing object too, without saying which it was.
            if !self.is_stored(&idx).await? {
                return self.download_unindexed_pack(base_name, dest_dir).await;
            }
            // The upload may have ended since.
            self.remote.download_file(&idx, &idx_dest).await?;
        }
        self.remote
            .download_file(
                &format!("{PACK_PREFIX}/{base_name}.pack"),
                &dest_dir.join(format!("{base_name}.pack")),
            )
            .await?;
        Ok(())
    }

    /// [`Self::download_pack`] of a pack without its `.idx` in the bucket.
    async fn download_unindexed_pack(&self, base_name: &str, dest_dir: &Path) -> Result<()> {
        let format = base_name
            .strip_prefix("pack-")
            .and_then(ObjectFormat::of_oid)
            .with_context(|| format!("stored pack {base_name} has no .idx and a name of unknown length"))?;
        // Where git doesn't look, but on the same filesystem, for the renames.
        let scratch = tempfile::Builder::new()
            .prefix(".gitquarry-dl-")
            .tempdir_in(dest_dir)
            .with_context(|| format!("creating temp directory in {}", dest_dir.display()))?;
        let [pack, idx] = ["pack", "idx"].map(|ext| scratch.path().join(format!("{base_name}.{ext}")));
        self.remote
            .download_file(&format!("{PACK_PREFIX}/{base_name}.pack"), &pack)
            .await?;
        git::index_pack(&pack, &idx, format)
            .await
            .with_context(|| format!("{base_name} has no .idx in the bucket"))?;
        for file in [idx, pack] {
            let dest = dest_dir.join(file.file_name().unwrap_or_default());
            tokio::fs::rename(&file, &dest)
                .await
                .with_context(|| format!("moving temp file -> {}", dest.display()))?;
        }
        warn!(repo = %self.remote.prefix, pack = base_name, "pack without its .idx in the bucket, indexed here; the next repack replaces it");
        Ok(())
    }

    /// Lists the bucket's packs and downloads into `bare_repo` every one it
    /// lacks. Returns that listing, so the caller can prune against exactly the
    /// set it synced to.
    ///
    /// A repack by another process may delete a listed pack before it is
    /// downloaded. What it held is in the packs of a new listing by then,
    /// except for objects that no ref of the manifest reaches any more.
    pub(crate) async fn download_missing_packs(&self, bare_repo: &Path) -> Result<Vec<String>> {
        let dest_dir = &git::objects_pack_dir(bare_repo);
        tokio::fs::create_dir_all(dest_dir)
            .await
            .with_context(|| format!("creating {}", dest_dir.display()))?;
        let mut have = git::local_pack_names(bare_repo).await?;
        let mut listed = self.list_pack_names().await?;
        let mut attempt = 1;
        loop {
            let missing = listed.iter().filter(|name| !have.contains(*name));
            let downloaded = stream::iter(missing.map(Ok::<_, anyhow::Error>))
                .try_for_each_concurrent(Some(DOWNLOAD_CONCURRENCY), |base_name| async move {
                    self.download_pack(base_name, dest_dir).await
                })
                .await;
            let Err(e) = downloaded else {
                return Ok(listed);
            };
            have = git::local_pack_names(bare_repo).await?;
            let now = self.list_pack_names().await?;
            let was_deleted = |name: &String| !have.contains(name) && !now.contains(name);
            if attempt == DOWNLOAD_MAX_ATTEMPTS || !listed.iter().any(was_deleted) {
                return Err(e);
            }
            attempt += 1;
            listed = now;
        }
    }

    /// Whether a purge has wiped this repo, or claimed it to, while a write to it was under way.
    /// Deletes `uploaded` then, the packs that writer put in the bucket, which no listing of repos
    /// would reach again.
    ///
    /// A purge claims the repo before it lists what to delete. So `false`, asked after an upload,
    /// says that a purge still to come finds that upload by itself.
    ///
    /// The packs stay when only the manifest or only the config is missing: that repo is damaged,
    /// not purged, and its packs are what it is recovered from.
    ///
    /// # Errors
    ///
    /// The bucket couldn't be asked, or the config is there and can't be read.
    pub(crate) async fn discard_if_purged(&self, uploaded: &BTreeSet<String>) -> Result<bool> {
        // Past the cache, which can hold the config from before another process claimed the repo.
        let purged = match self.get_uncached::<RepoConfig>(REPO_CONFIG_SUFFIX).await {
            Ok(config) => config.purge_started_at.is_some(),
            Err(e) => {
                if self.is_stored(REPO_CONFIG_SUFFIX).await? {
                    return Err(e);
                }
                !self.is_stored(MANIFEST_SUFFIX).await?
            }
        };
        if purged {
            for pack in uploaded {
                // The caller has to know of the purge whether its packs went or
                // not, and `delete_pack` logs the ones that stay.
                let _ = self.delete_pack(pack).await;
            }
        }
        Ok(purged)
    }

    /// [`Self::discard_if_purged`] for a writer that is done, whether its refs landed or not: a purge
    /// that listed the repo before `uploaded` got there deletes those refs and leaves the packs.
    ///
    /// `false` when it can't be told, which is logged: the caller already has an answer to give.
    pub(crate) async fn purged_meanwhile(&self, uploaded: &BTreeSet<String>) -> bool {
        if uploaded.is_empty() {
            return false;
        }
        match self.discard_if_purged(uploaded).await {
            Ok(purged) => purged,
            Err(e) => {
                warn!(repo = %self.remote.prefix, error = %without_contents(&e),
                    "couldn't tell whether the repo was purged during a write");
                false
            }
        }
    }

    /// By a listing, which no cache answers.
    async fn is_stored(&self, suffix: &str) -> Result<bool> {
        let key = self.remote.key(suffix);
        let listed = self.remote.backend.list_prefix(&key).await?;
        Ok(listed.iter().any(|(stored, _)| *stored == key))
    }

    /// Deletes one pack's `.pack` and `.idx` — used by `crate::maintenance::repack` to
    /// remove the packs a consolidation made redundant, once the new
    /// consolidated pack is confirmed uploaded. Unlike [`Remote::delete_all`]
    /// this doesn't touch anything else under the repo's prefix (`refs.json`,
    /// `.conf/config.json`, any other pack).
    ///
    /// # Errors
    ///
    /// Some of it is still in the bucket, which is also logged here.
    pub(crate) async fn delete_pack(&self, base_name: &str) -> Result<()> {
        let keys = [
            self.remote.key(&format!("{PACK_PREFIX}/{base_name}.pack")),
            self.remote.key(&format!("{PACK_PREFIX}/{base_name}.idx")),
        ];
        let deleted = self.remote.backend.delete_many(&keys).await.and_then(all_deleted);
        if let Err(e) = &deleted {
            warn!(repo = %self.remote.prefix, pack = base_name, error = %without_contents(e), "pack not deleted from the bucket");
        }
        deleted
    }
}

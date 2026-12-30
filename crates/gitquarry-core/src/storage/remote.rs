use super::uncached::Uncached;
use super::{Backend, Cas, all_deleted, get_json, list_all_keys, put_json};
use crate::crypto::Cipher;
use crate::maintenance::lfs::plaintext_len;
use crate::migrations;
use anyhow::{Context, Result};
use futures::stream::{self, StreamExt};
use gitquarry_wire::time::unix_secs;
use gitquarry_wire::without_contents;
use s3db::ErrorKind;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use tracing::warn;

mod pack_catalog;
mod release_trash;
mod repo_store;
mod unlisted_assets;
mod write_guard;

pub use pack_catalog::{
    CatalogPack, PACK_CATALOG_FORMAT, PACK_CATALOG_SUFFIX, PackCatalog, PackKind, PackTier, RetiredPack,
    UnsupportedPackCatalog,
};
use release_trash::WRITE_ATTEMPTS;
pub(crate) use release_trash::release_bytes;
pub use release_trash::{TrashCause, TrashEntry, TrashId, TrashKind, TrashRefusal, TrashStatus, TrashedRelease};
pub(crate) use repo_store::RepoStore;
pub use repo_store::{MANIFEST_SUFFIX, Manifest};
pub use unlisted_assets::{UnlistedAsset, UnlistedNote, UnlistedState};
pub use write_guard::{AccessLost, WriteGuard};

/// Where `RepoConfig` sits under a repo prefix; the entity's own suffix
/// without its leading `/`.
const REPO_CONFIG_SUFFIX: &str = ".conf/config.json";
const LFS_PREFIX: &str = "lfs";
const RELEASES_PREFIX: &str = "releases";
/// A release is `releases/<tag>/meta.json` plus `releases/<tag>/assets/<object>`.
/// The trailing `/` keeps `v1` apart from `v1.0`, but tags may contain `/`,
/// so `releases/v1/` also holds the releases of `v1/rc1` and `v1/assets`:
/// see [`Remote::delete_release`] for how a delete stays within one tag.
const RELEASE_META_SUFFIX: &str = "meta.json";

#[derive(Debug, Serialize, Deserialize)]
pub struct AssetMeta {
    pub filename: String,
    pub size: u64,
    pub sha256: String,
    pub uploaded_at: String,
    pub uploaded_by: String,
    /// Ascii-armored detached OpenPGP signature over this asset's bytes,
    /// if the uploader attached one — `None` for an unsigned asset
    /// (including both source archives `domain::release::generate_source_archives`
    /// always creates, which are never signed). Verified exactly once,
    /// at upload time (`domain::release::add_asset`), against whichever of
    /// `uploaded_by`'s stored `User::gpg_keys` can verify it — never
    /// re-verified later, so a page render never has to shell out to `gpg`
    /// or re-download the asset just to show the badge.
    #[serde(default)]
    pub signature: Option<String>,
    /// `false` unless `signature` verified against one of `uploaded_by`'s
    /// stored keys at upload time — meaningless (always `false`) when
    /// `signature` is `None`.
    #[serde(default)]
    pub signature_verified: bool,
    /// Object name under `releases/<tag>/assets/` holding this asset's
    /// bytes, from [`unique_asset_object`] — unique per upload so two
    /// concurrent uploads of one filename can never overwrite each other's
    /// bytes after one of them already won the metadata CAS. `None` for an
    /// asset stored before this field existed, whose object is named after
    /// `filename` itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object: Option<String>,
}

impl AssetMeta {
    /// What [`Remote::download_asset`]/[`Remote::delete_asset`] must be
    /// given for this asset — never `filename` directly, which only names
    /// the object for assets uploaded before [`Self::object`] existed.
    pub fn object_name(&self) -> &str {
        self.object.as_deref().unwrap_or(&self.filename)
    }
}

/// The published releases of a repo, as one read of their metadata found them.
pub(crate) struct PublishedReleases {
    /// The asset objects, as suffixes under the repo's prefix.
    objects: BTreeSet<String>,
    metas: Vec<ReleaseMeta>,
    /// Plaintext bytes of the assets, what [`release_bytes`] will count of a
    /// copy that holds only these releases.
    pub(crate) bytes: u64,
}

impl PublishedReleases {
    /// Whether `suffix` is an asset of one of them. The metadata isn't
    /// counted: a copy gets it from [`Remote::put_copied_releases`].
    pub(crate) fn lists_asset(&self, suffix: &str) -> bool {
        self.objects.contains(suffix)
    }
}

/// A fresh object name for an upload of `filename`. Random rather than
/// content-addressed so the loser of a metadata CAS can delete its own
/// object without any chance of removing bytes another asset references.
pub fn unique_asset_object(filename: &str) -> String {
    format!("{:032x}-{filename}", rand::random::<u128>())
}

/// A fresh object name for an avatar of `username`, random for the same reason
/// as [`unique_asset_object`]. The name goes last and after a `/`, which no
/// username has: that tells it from the object of an earlier version, named
/// after the user alone, and the `files` engine couldn't keep a directory
/// named like that file.
pub fn unique_avatar_object(username: &str) -> String {
    format!("{:032x}/{username}", rand::random::<u128>())
}

/// [`Remote::list_release_tags`] over `prefix`, the repo's `releases/` with
/// its trailing `/`. Free of a [`Remote`] so the quota sum, which holds only
/// a borrowed backend, can list releases too.
async fn release_tags(backend: &dyn Backend, cipher: &Cipher, prefix: &str) -> Result<Vec<String>> {
    let suffix = format!("/{RELEASE_META_SUFFIX}");
    let mut tags: BTreeSet<String> = list_all_keys(backend, prefix)
        .await?
        .into_iter()
        .filter_map(|key| key.strip_prefix(prefix)?.strip_suffix(&suffix).map(str::to_string))
        .collect();
    let mut legacy_assets = Vec::new();
    for tag in &tags {
        let Some(parent) = tag.strip_suffix("/assets").filter(|parent| tags.contains(*parent)) else {
            continue;
        };
        let (release, _etag): (ReleaseMeta, _) =
            get_json(backend, &format!("{prefix}{parent}/{RELEASE_META_SUFFIX}"), cipher).await?;
        if release.assets.iter().any(|a| a.object_name() == RELEASE_META_SUFFIX) {
            legacy_assets.push(tag.clone());
        }
    }
    for tag in &legacy_assets {
        tags.remove(tag);
    }
    Ok(tags.into_iter().collect())
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ReleaseMeta {
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub title: String,
    /// Markdown, rendered the same way a repo's README is.
    #[serde(default)]
    pub notes: String,
    /// Upload order, not sorted — the only thing that gives a stable,
    /// meaningful order across the 5 different `Backend` drivers (a plain
    /// `list_prefix` scan gives no ordering guarantee at all).
    #[serde(default)]
    pub assets: Vec<AssetMeta>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub created_by: String,
    /// A cosmetic badge only — same "just a flag, no visibility logic"
    /// scope as GitHub's own prerelease checkbox (unlike a draft, a
    /// prerelease is still fully public/listed).
    #[serde(default)]
    pub is_prerelease: bool,
    /// Unlike [`Self::is_prerelease`], this one *does* gate visibility:
    /// `webui::repo::releases` hides a draft from the list and 404s its
    /// detail page for anyone without `Developer`+ on the repo — same
    /// "exists, but only to whoever could publish it" shape GitHub's own
    /// draft releases have.
    #[serde(default)]
    pub is_draft: bool,
    /// Unix seconds of the last write that changed the title, notes or a
    /// flag, `None` on a release no one has edited since this was recorded.
    /// Asset uploads leave it alone. Left out when `None`, so a release
    /// written before it existed reads and re-serializes byte for byte the
    /// same. Not part of what a mirror digests: it is when, not what.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<u64>,
}

impl ReleaseMeta {
    /// Records now as [`Self::updated_at`]; every write that changes a
    /// release's fields calls it.
    pub fn mark_edited(&mut self) {
        let now = unix_secs();
        self.updated_at = Some(now);
    }
}
/// How many objects [`Remote::copy_contents_to`] re-encrypts at once. Bounded,
/// not all-at-once: a repo with thousands of small objects (many old packs)
/// shouldn't open that many simultaneous connections to the backend.
const COPY_CONCURRENCY: usize = 8;

#[derive(Debug, Clone)]
pub struct Remote {
    backend: Arc<dyn Backend>,
    /// Key prefix, no leading or trailing `/`. Empty if the repo lives at
    /// the bucket root.
    prefix: String,
    cipher: Arc<Cipher>,
    /// `None` for this server's own work and an operator's commands.
    guard: Option<WriteGuard>,
}

impl Remote {
    pub fn new(backend: Arc<dyn Backend>, prefix: String, cipher: Arc<Cipher>) -> Self {
        Remote {
            backend,
            prefix,
            cipher,
            guard: None,
        }
    }

    /// This remote, whose every write that publishes refs, a release or an LFS
    /// object is only made if `guard` lets it right before. The uploads a write
    /// refers to go ahead: nothing sees them until then.
    #[must_use]
    pub fn guarded_by(self, guard: WriteGuard) -> Self {
        Remote {
            guard: Some(guard),
            ..self
        }
    }

    /// This remote for work that is the server's own, though a guarded request
    /// started it.
    #[must_use]
    pub fn unguarded(&self) -> Self {
        Remote {
            guard: None,
            ..self.clone()
        }
    }

    /// The guard of [`Self::guarded_by`], for a write about this repo that goes
    /// elsewhere ([`crate::app::AppContext::while_allowed`]).
    pub fn write_guard(&self) -> Option<&WriteGuard> {
        self.guard.as_ref()
    }

    /// # Errors
    ///
    /// As [`WriteGuard::check`].
    pub(crate) async fn check_guard(&self) -> Result<()> {
        match &self.guard {
            Some(guard) => guard.check().await,
            None => Ok(()),
        }
    }

    fn key(&self, suffix: &str) -> String {
        if self.prefix.is_empty() {
            suffix.to_string()
        } else {
            format!("{}/{suffix}", self.prefix)
        }
    }

    /// This repo's packs and manifest; see `RepoStore` for the invariants
    /// every write to them keeps.
    pub(crate) fn store(&self) -> RepoStore<'_> {
        RepoStore::new(self)
    }

    /// Current manifest and its etag. The etag is `None` if the repo
    /// doesn't exist in the bucket yet.
    pub async fn get_manifest(&self) -> Result<(Manifest, Option<String>)> {
        self.store().get_manifest().await
    }

    /// The manifest as the bucket holds it at this moment, past the backend's
    /// caches. [`Self::get_manifest`] can answer with one that another process,
    /// a push's hook included, replaced up to a cache TTL ago.
    ///
    /// Without an etag, so it can't be the base of a [`Self::put_manifest`].
    ///
    /// # Errors
    ///
    /// The repo has no manifest in the bucket, or it can't be read, doesn't
    /// open under its own key or isn't a manifest.
    pub async fn get_manifest_uncached(&self) -> Result<Manifest> {
        self.store().get_manifest_uncached().await
    }

    /// [`Self::get_manifest_uncached`] with its etag, for a caller that can't go
    /// on with what it read through the cache. Later reads through this cache
    /// don't answer with the outdated one any more either.
    ///
    /// # Errors
    ///
    /// As [`Self::get_manifest_uncached`].
    pub async fn reread_manifest(&self) -> Result<(Manifest, Option<String>)> {
        let Some((manifest, etag)) = self.store().find_latest_manifest().await? else {
            anyhow::bail!("{} doesn't exist", self.key(MANIFEST_SUFFIX));
        };
        Ok((manifest, Some(etag)))
    }

    /// [`Self::get_manifest`], but never without one of `refs` because of the
    /// cache alone: the hook of a push stores the refs from a process of its own,
    /// and this one's cache answers with those from before until it expires.
    ///
    /// # Errors
    ///
    /// As [`Self::get_manifest`] and [`Self::get_latest_manifest`]. A repo without a
    /// manifest is not one.
    pub(crate) async fn get_manifest_with<'a>(
        &self,
        refs: impl IntoIterator<Item = &'a String>,
    ) -> Result<(Manifest, Option<String>)> {
        let read = self.get_manifest().await?;
        if refs.into_iter().all(|name| read.0.refs.contains_key(name)) {
            return Ok(read);
        }
        self.get_latest_manifest().await
    }

    /// The manifest as the bucket holds it now, with its etag, for a decision
    /// that an outdated one would get wrong without looking wrong. It costs a
    /// download each time, so not for a page.
    ///
    /// # Errors
    ///
    /// As [`Self::get_manifest`]: a repo without a manifest is not one.
    pub async fn get_latest_manifest(&self) -> Result<(Manifest, Option<String>)> {
        Ok(match self.store().find_latest_manifest().await? {
            Some((manifest, etag)) => (manifest, Some(etag)),
            None => (Manifest::default(), None),
        })
    }

    /// The manifest's etag alone, without decrypting or decoding the
    /// manifest itself — for callers that only compare the etag (the
    /// mirror's sync-marker fast path).
    pub async fn get_manifest_etag(&self) -> Result<Option<String>> {
        self.store().get_manifest_etag().await
    }

    /// Compare-and-swap of the manifest. `expected_etag = None` means "must
    /// not exist yet". A pack the new manifest needs must already be
    /// uploaded.
    pub async fn put_manifest(&self, manifest: &Manifest, expected_etag: Option<&str>) -> Result<Cas> {
        self.store().put_manifest(manifest, expected_etag).await
    }

    /// The manifest once no [`Self::put_manifest`] tried before this call can land
    /// any more, for a caller that is about to undo what it did for one that
    /// failed. Until then the spool may still deliver that write, minutes later.
    ///
    /// Writes the manifest again as it is, so it conflicts with the writers under way.
    ///
    /// # Errors
    ///
    /// The repo has no manifest, or the bucket failed: the write may still land.
    pub async fn settle_manifest(&self) -> Result<Manifest> {
        self.store().settle_manifest().await
    }

    /// Current repo settings (description/owner/visibility/archived) and
    /// their etag.
    ///
    /// # Errors
    ///
    /// As [`super::settings::get_repo_config`]: a repo with no `config.json`
    /// is one, never a default config.
    pub async fn get_repo_config(&self) -> Result<(super::entities::RepoConfig, Option<String>)> {
        super::settings::get_repo_config(self.backend.as_ref(), self.repo_uid(), &self.cipher).await
    }

    /// [`Self::get_repo_config`] as the bucket holds it at this moment, past the
    /// backend's caches, for a decision that can't be taken back: another
    /// process may have just protected a branch or asked for a reviewer.
    ///
    /// Without an etag, so no write can be based on it.
    ///
    /// # Errors
    ///
    /// As [`Self::get_repo_config`].
    pub async fn get_repo_config_uncached(&self) -> Result<super::entities::RepoConfig> {
        let bucket = Uncached(Arc::clone(&self.backend));
        let (config, _etag) = super::settings::get_repo_config(&bucket, self.repo_uid(), &self.cipher).await?;
        Ok(config)
    }

    /// [`Self::get_repo_config`] with `None` for a repo that has none, which a
    /// gate must treat as a repo that doesn't exist.
    ///
    /// # Errors
    ///
    /// As [`super::settings::find_repo_config`].
    pub async fn find_repo_config(&self) -> Result<Option<(super::entities::RepoConfig, String)>> {
        super::settings::find_repo_config(self.backend.as_ref(), self.repo_uid(), &self.cipher).await
    }

    /// `self.prefix` is the full key prefix (`repos/<uid>`), while `settings`
    /// takes the bare uid and prepends [`super::REPOS_PREFIX`] itself: passed
    /// unstripped, the config would be looked up at a key that never exists.
    pub(crate) fn repo_uid(&self) -> &str {
        self.prefix
            .strip_prefix(super::REPOS_PREFIX)
            .and_then(|rest| rest.strip_prefix('/'))
            .unwrap_or(&self.prefix)
    }

    /// The pack catalog and its etag, `None` when the repo has none. Advisory in this release: the
    /// live pack set is still [`Self::list_pack_names`].
    ///
    /// # Errors
    ///
    /// A catalog that doesn't decrypt, doesn't decode or has a format this binary doesn't read
    /// ([`UnsupportedPackCatalog`]); never answered as `None`.
    pub async fn get_pack_catalog(&self) -> Result<Option<(PackCatalog, String)>> {
        self.store().get_pack_catalog().await
    }

    /// true if the repo already exists in the bucket (has a manifest).
    pub async fn exists(&self) -> Result<bool> {
        self.store().exists().await
    }

    /// Copies the objects under this repo's prefix to `dest`'s prefix,
    /// preserving each object's suffix (`refs.json` stays `refs.json`,
    /// `objects/pack/x.pack` stays `objects/pack/x.pack`, just under the new
    /// prefix). Downloads, decrypts, re-encrypts, and re-uploads each one —
    /// NOT a server-side copy: [`crate::crypto::Cipher::seal`]/
    /// [`crate::crypto::Cipher::seal_stream`] both bind each object's
    /// ciphertext to its own key as AAD (specifically so
    /// ciphertext can't be replayed under a different key), so a raw
    /// same-bytes copy under a new prefix would leave every object
    /// undecryptable at its new key forever — `open` failing with "data
    /// was modified/moved from a different key" is that mismatch, not a
    /// corrupt bucket. Doesn't touch the source.
    ///
    /// Only the objects whose suffix `inherited` accepts reach `dest`. Even if
    /// it accepts them, `refs.json` and `config.json` are left to the caller:
    /// they are what makes `dest` a repo and whose it is, and the source's own
    /// would make it a live second copy of the source until they were
    /// rewritten. A caller that will store the source's manifest must
    /// have read it before this call, or a push in between leaves it naming a
    /// pack that wasn't copied.
    ///
    /// Writes `packs.json` last (decision #588), so `dest` never holds a
    /// catalog without the packs it had when the copy started.
    pub async fn copy_contents_to(&self, dest: &Remote, inherited: impl Fn(&str) -> bool) -> Result<()> {
        let src_prefix = self.key("");
        let keys = list_all_keys(self.backend.as_ref(), &src_prefix).await?;
        let mut stages = [Vec::new(), Vec::new()];
        for src_key in &keys {
            let Some(suffix) = src_key.strip_prefix(&src_prefix) else {
                continue;
            };
            if suffix.is_empty() || suffix.ends_with('/') {
                // A zero-byte "folder" placeholder some S3 consoles create
                // when browsing/creating a path (key ends in `/`, at any
                // depth — `gitquarry/`, `gitquarry/.conf/`, ...) — gitquarry
                // never writes one of these, and at least one provider
                // rejects a `PutObject` whose key ends in `/` outright. Not
                // real repo data either way, so it's dropped rather than
                // carried over.
                continue;
            }
            if matches!(suffix, MANIFEST_SUFFIX | REPO_CONFIG_SUFFIX) || !inherited(suffix) {
                continue;
            }
            let stage = usize::from(suffix == PACK_CATALOG_SUFFIX);
            stages[stage].push((src_key.as_str(), dest.key(suffix)));
        }
        for pairs in &stages {
            // Every copy already started ends before a failure is returned: an
            // upload dropped half-way can still land after the caller has
            // removed what was copied.
            let failure = OnceLock::new();
            stream::iter(pairs)
                .for_each_concurrent(Some(COPY_CONCURRENCY), |(src_key, dest_key)| {
                    let failure = &failure;
                    async move {
                        if failure.get().is_none()
                            && let Err(e) = self.reencrypt_object(src_key, dest, dest_key).await
                        {
                            // Only the first one is reported.
                            let _ = failure.set(e);
                        }
                    }
                })
                .await;
            if let Some(e) = failure.into_inner() {
                return Err(e);
            }
        }
        Ok(())
    }

    /// Downloads `src_key` (this repo's own — decrypted with `self.cipher`,
    /// `src_key` as AAD) and re-uploads it to `dest_key` on `dest`
    /// (re-encrypted with `dest.cipher`, `dest_key` as AAD — in practice
    /// always the same [`crate::crypto::Cipher`] instance, since one
    /// process only ever has one, but going through `dest`'s own field
    /// rather than `self`'s keeps this correct if that ever stops being
    /// true).
    ///
    /// Every object under a repo's prefix goes through here — not just
    /// packs/LFS/release-assets (sealed with [`Cipher::seal_stream`]), but
    /// also `refs.json`/`config.json`/every small JSON entity (sealed with
    /// the plain, single-shot [`Cipher::seal`]) — and the two formats
    /// aren't interchangeable: `open_stream`ing a plain-`seal`ed object (or
    /// vice versa) fails outright ("not a gitquarry stream"), it doesn't
    /// silently produce garbage. [`Cipher::is_stream_sealed`] picks the
    /// matching pair per-object from its own first few bytes, so this one
    /// method still handles anything under the prefix without the caller
    /// (`copy_contents_to`/`delete_all` — this is the only one that actually
    /// decrypts) needing to know each key's format ahead of time. The
    /// initial download still goes through a scratch tempfile either way
    /// (via `Backend::get_stream`), so a multi-gigabyte pack never gets
    /// fully buffered just to peek its header.
    async fn reencrypt_object(&self, src_key: &str, dest: &Remote, dest_key: &str) -> Result<()> {
        let ciphertext_tmp = tempfile::Builder::new()
            .prefix(".gitquarry-tmp-")
            .tempfile()
            .context("creating temp file for re-encryption")?
            .into_temp_path();
        self.backend.get_stream(src_key, &ciphertext_tmp).await?;

        let mut header = [0u8; 8];
        let header_len = {
            use tokio::io::AsyncReadExt;
            let mut f = tokio::fs::File::open(&ciphertext_tmp)
                .await
                .with_context(|| format!("reopening downloaded {src_key}"))?;
            f.read(&mut header)
                .await
                .with_context(|| format!("peeking downloaded {src_key}"))?
        };

        if Cipher::is_stream_sealed(&header[..header_len]) {
            let plaintext_tmp = tempfile::Builder::new()
                .prefix(".gitquarry-tmp-")
                .tempfile()
                .context("creating temp file for re-encryption")?
                .into_temp_path();
            self.cipher
                .open_stream(src_key, &ciphertext_tmp, &plaintext_tmp)
                .await?;
            seal_and_upload(dest.backend.as_ref(), dest_key, &dest.cipher, &plaintext_tmp).await?;
        } else {
            let sealed = tokio::fs::read(&ciphertext_tmp)
                .await
                .with_context(|| format!("reading downloaded {src_key}"))?;
            let plaintext = self.cipher.open(src_key, &sealed)?;
            let resealed = dest
                .cipher
                .seal(dest_key, &plaintext, crate::crypto::CompressionStrategy::None)?;
            // `Conflict`: an earlier attempt at this copy already left it there.
            let _ = dest.backend.put_cas(dest_key, resealed, None).await?;
        }
        Ok(())
    }

    /// Deletes every object under this repo's prefix — manifest, config,
    /// every pack, all in one shot: unlike [`Self::upload_pack`] and
    /// friends this doesn't need to name each piece, they all live under
    /// `self.key("")`. Irreversible: there's no undo once the backend
    /// confirms the batch delete — the caller is the one that has to make
    /// sure this is really what an operator wanted (see
    /// `webui::repo_settings`'s confirmation-by-typing-the-name).
    ///
    /// The manifest and then `config.json` go last, each in its own call,
    /// after everything else is confirmed gone: [`list_repo_paths`] finds a
    /// repo by its manifest and a selection reads its config, so while both
    /// stay a wipe that stopped half-way is still listed as soft-deleted and
    /// claimed for purge, and can be run again instead of leaving objects no
    /// listing reaches. The config outlives the manifest because
    /// without it nothing says the repo was deleted: the deleted-repo sweep
    /// drops it from the index and never purges it.
    ///
    /// # Errors
    ///
    /// The listing failed, or the backend didn't confirm every delete (a
    /// best-effort `delete_many` answers that with a count, not an error).
    pub async fn delete_all(&self) -> Result<()> {
        let prefix = self.key("");
        let manifest = self.key(MANIFEST_SUFFIX);
        let config = self.key(REPO_CONFIG_SUFFIX);
        let mut stages = [Vec::new(), Vec::new(), Vec::new()];
        for key in list_all_keys(self.backend.as_ref(), &prefix).await? {
            let stage = if key == manifest {
                1
            } else if key == config {
                2
            } else {
                0
            };
            stages[stage].push(key);
        }
        for keys in stages {
            if keys.is_empty() {
                continue;
            }
            let outcome = self.backend.delete_many(&keys).await?;
            if outcome.confirmed < outcome.attempted {
                anyhow::bail!(
                    "{} of {} objects under {prefix} weren't deleted",
                    outcome.attempted - outcome.confirmed,
                    outcome.attempted
                );
            }
        }
        Ok(())
    }

    /// Base names (`pack-<sha>`) of the packs stored on the remote.
    pub async fn list_pack_names(&self) -> Result<Vec<String>> {
        self.store().list_pack_names().await
    }

    /// Uploads `.pack` then `.idx`, sealed, under a `base_name` never used in
    /// this repo before (`git::PackFiles` comes with one). A manifest that
    /// names the pack's objects may be written only once this returns, on an
    /// etag read before the pack was built; if that write conflicts, the pack
    /// has to be built and uploaded again.
    pub async fn upload_pack(&self, base_name: &str, pack_path: &Path, idx_path: &Path) -> Result<()> {
        self.store().upload_pack(base_name, pack_path, idx_path).await
    }

    /// Deletes one pack's `.pack` and `.idx` and nothing else under the
    /// repo's prefix. The caller must already hold every object it needs in
    /// another listed pack.
    ///
    /// # Errors
    ///
    /// Some of it is still in the bucket, which is also logged here.
    pub async fn delete_pack(&self, base_name: &str) -> Result<()> {
        self.store().delete_pack(base_name).await
    }

    /// Whether a purge has wiped this repo, or claimed it to, while a write to it
    /// was under way. Deletes `uploaded` then, the packs that writer had put
    /// there and nothing else would reach. They stay when only the manifest or
    /// only the config is missing: that repo is damaged, and its packs are what
    /// it is recovered from.
    ///
    /// Asked after the writes, a `false` says that a purge still to come finds
    /// them by itself. After a `true` the writer must not store a manifest, which
    /// would bring the repo back without a config, and has to remove any record
    /// it wrote.
    ///
    /// # Errors
    ///
    /// The bucket couldn't be asked, the config is there and can't be read, or a
    /// delete failed.
    pub async fn discard_if_purged(&self, uploaded: &BTreeSet<String>) -> Result<bool> {
        self.store().discard_if_purged(uploaded).await
    }

    /// Encrypts the contents of `path` and uploads it to `suffix`, streaming
    /// (see [`crate::crypto::Cipher::seal_stream`]) — bounded memory
    /// regardless of `path`'s size, unlike a plain [`crate::crypto::Cipher::seal`].
    async fn upload_file(&self, suffix: &str, path: &Path) -> Result<()> {
        let key = self.key(suffix);
        seal_and_upload(self.backend.as_ref(), &key, &self.cipher, path).await
    }

    /// Downloads `.idx` and `.pack` to `dest_dir`, each under its final
    /// name only once complete.
    pub async fn download_pack(&self, base_name: &str, dest_dir: &Path) -> Result<()> {
        self.store().download_pack(base_name, dest_dir).await
    }

    /// Downloads into `bare_repo` every pack of the bucket it lacks, also if a
    /// repack by another process replaces them meanwhile. The mirror's refs
    /// stay as they are.
    pub async fn download_missing_packs(&self, bare_repo: &Path) -> Result<()> {
        self.store().download_missing_packs(bare_repo).await.map(|_listed| ())
    }

    /// Downloads, decrypts (streaming, see
    /// [`crate::crypto::Cipher::open_stream`] — bounded memory regardless of
    /// `suffix`'s size), and writes to a temp file it renames at the end: a
    /// cut halfway through must not leave a partial file under the final
    /// name, which git would read as corrupt.
    async fn download_file(&self, suffix: &str, dest: &Path) -> Result<()> {
        let key = self.key(suffix);

        let dir = dest.parent().unwrap_or_else(|| Path::new("."));
        let tmp = tempfile::Builder::new()
            .prefix(".gitquarry-dl-")
            .tempfile_in(dir)
            .with_context(|| format!("creating temp file in {}", dir.display()))?;
        let tmp_path = tmp.into_temp_path();

        fetch_decrypted(self.backend.as_ref(), &key, &self.cipher, &tmp_path).await?;

        // fsync before the rename: if the machine cuts out, we don't want a
        // file with a valid name and half-written content.
        let file = tokio::fs::File::open(&tmp_path)
            .await
            .with_context(|| format!("reopening {}", tmp_path.display()))?;
        file.sync_all()
            .await
            .with_context(|| format!("syncing {}", tmp_path.display()))?;
        drop(file);

        tmp_path
            .persist(dest)
            .with_context(|| format!("moving temp file -> {}", dest.display()))?;
        Ok(())
    }

    /// `true` if this LFS object has already been uploaded — checked via
    /// [`Backend::list_prefix`] (metadata only, S3 `ListObjects` never
    /// transfers a body) rather than [`Backend::get`], since an LFS object
    /// can be arbitrarily large and this is called once per object on every
    /// batch request. Deliberately doesn't report a stored *size*: the
    /// backend only knows the ciphertext's length (nonce + per-chunk AEAD
    /// tag overhead on top of the plaintext, see
    /// [`crate::crypto::Cipher::seal_stream`]), which isn't the real object
    /// size a Git LFS client expects — callers that need the real size get
    /// it for free once they've actually decrypted (e.g. the download
    /// handler measuring its own decrypted tempfile), and the batch API
    /// doesn't need it at all: `upload`/`download` requests already carry
    /// the client's own claimed `size` (from its LFS pointer file), which
    /// the response just echoes back.
    pub async fn lfs_object_exists(&self, oid: &str) -> Result<bool> {
        let key = self.key(&format!("{LFS_PREFIX}/{oid}"));
        Ok(self.backend.list_prefix(&key).await?.into_iter().any(|(k, _)| k == key))
    }

    /// Whether this LFS object is stored with all of its `size` bytes, by the
    /// same listing as [`Self::lfs_object_exists`] and the start of the object. An
    /// upload the bucket cut short can stay at the object's key, and only its
    /// length tells.
    pub(crate) async fn holds_lfs_object(&self, oid: &str, size: u64) -> Result<bool> {
        let key = self.key(&format!("{LFS_PREFIX}/{oid}"));
        let listed = self.backend.list_prefix(&key).await?;
        match listed.into_iter().find(|(k, _)| *k == key) {
            Some((_, sealed)) => Ok(plaintext_len(self.backend.as_ref(), &key, sealed).await? == Some(size)),
            None => Ok(false),
        }
    }

    /// Uploads an LFS object (content-addressed by `oid`, already verified by
    /// the caller to actually hash to it) — same streaming primitive as
    /// [`Self::upload_pack`].
    pub async fn upload_lfs_object(&self, oid: &str, path: &Path) -> Result<()> {
        self.check_guard().await?;
        self.upload_file(&format!("{LFS_PREFIX}/{oid}"), path).await
    }

    /// Downloads an LFS object to `dest` — same streaming primitive as
    /// [`Self::download_pack`].
    pub async fn download_lfs_object(&self, oid: &str, dest: &Path) -> Result<()> {
        self.download_file(&format!("{LFS_PREFIX}/{oid}"), dest).await
    }

    fn release_key(&self, tag: &str) -> String {
        self.key(&format!("{RELEASES_PREFIX}/{tag}/{RELEASE_META_SUFFIX}"))
    }

    /// Current release metadata for `tag` and its etag; `None` etag if this
    /// tag has no release yet.
    pub async fn get_release(&self, tag: &str) -> Result<(ReleaseMeta, Option<String>)> {
        get_json(self.backend.as_ref(), &self.release_key(tag), &self.cipher).await
    }

    /// Compare-and-swap write, keyed by `release.tag`. `expected_etag = None`
    /// both creates ("must not exist yet" — this is what actually enforces
    /// one release per tag, no separate existence check needed) and lets a
    /// caller CAS an edit of an existing release.
    pub async fn put_release(&self, release: &ReleaseMeta, expected_etag: Option<&str>) -> Result<Cas> {
        self.check_guard().await?;
        put_json(
            self.backend.as_ref(),
            &self.release_key(&release.tag),
            release,
            expected_etag,
            &self.cipher,
        )
        .await
    }

    /// Deletes a release's metadata and its asset objects: the ones its
    /// metadata lists plus any unlisted one directly under its `assets/`
    /// (left by an upload whose CAS failed). Irreversible. An edit or an
    /// upload that lands meanwhile doesn't save the release: it is read again
    /// and deleted with what it lists now, up to [`WRITE_ATTEMPTS`] times.
    ///
    /// Never a bare prefix delete of `releases/<tag>/`: tags may contain `/`,
    /// so that prefix also holds the releases of `<tag>/rc1` and of
    /// `<tag>/assets` (whose `meta.json` and `assets/` sit inside this tag's
    /// own `assets/`). Asset object names never contain `/` (see
    /// `validate::validate_asset_filename`), so only direct children of
    /// `assets/` other than `meta.json` can be this tag's.
    ///
    /// An object a trashed record of `tag` lists is never deleted, stray or
    /// listed: the trash leaves its objects in place (see
    /// [`Self::trash_release`]), so a later release of the same tag shares
    /// this `assets/` with them.
    ///
    /// Idempotent: a missing release succeeds and deletes nothing, not even
    /// stray assets, since a cache can still answer "missing" for a release
    /// another instance has just created. The metadata goes last, so a failed batch leaves the release visible
    /// and the delete can be retried.
    ///
    /// # Errors
    ///
    /// If the metadata or a trash record of `tag` exists but can't be read or
    /// decrypted, or the release is in the bucket but this instance can't see
    /// it yet, nothing is deleted. If the backend doesn't confirm every
    /// asset delete, the metadata is kept.
    pub async fn delete_release(&self, tag: &str) -> Result<()> {
        for attempt in 1..=WRITE_ATTEMPTS {
            if self.delete_release_once(tag).await? == Cas::Ok {
                return Ok(());
            }
            if attempt < WRITE_ATTEMPTS {
                super::cas_retry_backoff(attempt).await;
            }
        }
        anyhow::bail!("release {tag} kept changing while it was being deleted")
    }

    /// Whether the bucket holds a release of `tag` at this moment. Asked with
    /// a listing, which no cache answers.
    pub async fn release_is_stored(&self, tag: &str) -> Result<bool> {
        let key = self.release_key(tag);
        Ok(self.backend.list_prefix(&key).await?.iter().any(|(k, _)| *k == key))
    }

    /// `Conflict` when the metadata changed after it was read, with the assets
    /// it listed then already deleted.
    async fn delete_release_once(&self, tag: &str) -> Result<Cas> {
        let (release, etag) = self
            .get_release(tag)
            .await
            .with_context(|| format!("reading release {tag} before deleting it"))?;
        let Some(etag) = etag else {
            if self.release_is_stored(tag).await? {
                anyhow::bail!("release {tag} was created a moment ago, try to delete it again");
            }
            return Ok(Cas::Ok);
        };
        let trashed = self
            .trashed_objects(tag, None)
            .await
            .with_context(|| format!("reading the trash of release {tag} before deleting it"))?;
        let assets_prefix = self.key(&format!("{RELEASES_PREFIX}/{tag}/assets/"));
        let mut keys: Vec<String> = list_all_keys(self.backend.as_ref(), &assets_prefix)
            .await?
            .into_iter()
            .filter(|key| {
                key.strip_prefix(&assets_prefix).is_some_and(|object| {
                    !object.contains('/') && object != RELEASE_META_SUFFIX && !trashed.contains(object)
                })
            })
            .collect();
        for asset in &release.assets {
            let object = asset.object_name();
            // An asset stored before `AssetMeta::object` existed and named
            // `meta.json` shares its key with the metadata of the release of
            // `<tag>/assets`; leaving it orphaned is the only choice that
            // can't delete another release.
            if object.contains('/') || object == RELEASE_META_SUFFIX {
                warn!(tag, object, "release asset kept, its key may be another tag's");
                continue;
            }
            if trashed.contains(object) {
                continue;
            }
            let key = format!("{assets_prefix}{object}");
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        if !keys.is_empty() {
            let outcome = self.backend.delete_many(&keys).await?;
            if outcome.confirmed < outcome.attempted {
                anyhow::bail!(
                    "release {tag}: {} of {} asset objects not deleted, metadata kept for a retry",
                    outcome.attempted - outcome.confirmed,
                    outcome.attempted
                );
            }
        }
        self.backend.delete_cas(&self.release_key(tag), &etag).await
    }

    /// Every tag that currently has a release — a `list_prefix` scan and
    /// strip, same convention `auth::access::list_names` already uses for
    /// users/groups, not a separate maintained index.
    ///
    /// `releases/<tag>/assets/meta.json` is either the metadata of the
    /// release of `<tag>/assets` or an asset of `<tag>` stored under its
    /// filename `meta.json` (before [`AssetMeta::object`] existed); only the
    /// latter is listed by `<tag>`'s own metadata, which is read to tell them
    /// apart when both candidates are present.
    pub async fn list_release_tags(&self) -> Result<Vec<String>> {
        release_tags(
            self.backend.as_ref(),
            &self.cipher,
            &self.key(&format!("{RELEASES_PREFIX}/")),
        )
        .await
    }

    /// The releases anyone who can read the repo may see. Left out are the
    /// drafts, and every object no published release lists: a trashed asset
    /// stays in place under `releases/<tag>/assets/` (see
    /// [`Self::trash_release`]), so its key alone doesn't tell.
    ///
    /// # Errors
    ///
    /// A release's metadata can't be read or decrypted.
    pub(crate) async fn published_releases(&self) -> Result<PublishedReleases> {
        let mut published = PublishedReleases {
            objects: BTreeSet::new(),
            metas: Vec::new(),
            bytes: 0,
        };
        for tag in self.list_release_tags().await? {
            let (mut release, etag) = self
                .get_release(&tag)
                .await
                .with_context(|| format!("reading release {tag}"))?;
            if etag.is_none() || release.is_draft {
                continue;
            }
            let dir = format!("{RELEASES_PREFIX}/{tag}");
            for asset in &release.assets {
                published
                    .objects
                    .insert(format!("{dir}/assets/{}", asset.object_name()));
                published.bytes = published.bytes.saturating_add(asset.size);
            }
            release.tag = tag;
            published.metas.push(release);
        }
        Ok(published)
    }

    /// Writes the metadata of `releases` here, once the assets they list were
    /// copied from the repo they were read of. The metadata read then, never
    /// the source's current one: that may list an asset uploaded after the
    /// copy was decided. One deleted before the copy got to it is left out.
    ///
    /// # Errors
    ///
    /// A read or a write failed, or this repo already has one of the releases.
    pub(crate) async fn put_copied_releases(&self, releases: PublishedReleases) -> Result<()> {
        if releases.metas.is_empty() {
            return Ok(());
        }
        let copied: BTreeSet<String> = list_all_keys(self.backend.as_ref(), &self.key(&format!("{RELEASES_PREFIX}/")))
            .await?
            .into_iter()
            .collect();
        for mut release in releases.metas {
            let dir = self.key(&format!("{RELEASES_PREFIX}/{}/assets", release.tag));
            release
                .assets
                .retain(|asset| copied.contains(&format!("{dir}/{}", asset.object_name())));
            if self.put_release(&release, None).await? == Cas::Conflict {
                anyhow::bail!("release {} is already in the copy", release.tag);
            }
        }
        Ok(())
    }

    /// Uploads one release asset's bytes as `object` (streaming — same
    /// primitive [`Self::upload_pack`]/[`Self::upload_lfs_object`] use).
    /// `object` must come from [`unique_asset_object`] for a new upload,
    /// so it never overwrites bytes an existing asset still references.
    pub async fn upload_asset(&self, tag: &str, object: &str, source: &Path) -> Result<()> {
        self.upload_file(&format!("{RELEASES_PREFIX}/{tag}/assets/{object}"), source)
            .await
    }

    /// Downloads one release asset to `dest` (streaming); `object` is
    /// [`AssetMeta::object_name`].
    pub async fn download_asset(&self, tag: &str, object: &str, dest: &Path) -> Result<()> {
        self.download_file(&format!("{RELEASES_PREFIX}/{tag}/assets/{object}"), dest)
            .await
    }

    /// Call only after the release's own metadata has already been
    /// CAS-updated to no longer list this asset (or, for an upload whose CAS
    /// lost, never listed it), so a lost race here never deletes bytes a
    /// concurrently-still-live release version still references. One that
    /// isn't there counts as deleted.
    ///
    /// # Errors
    ///
    /// The bytes are still in the bucket, which is also logged here with their
    /// key: no release lists them, so nothing else would name them.
    pub async fn delete_asset(&self, tag: &str, object: &str) -> Result<()> {
        let key = self.key(&format!("{RELEASES_PREFIX}/{tag}/assets/{object}"));
        let deleted = self.backend.delete(&key).await.and_then(all_deleted);
        if let Err(e) = &deleted {
            warn!(key, error = %without_contents(e), "release asset not deleted from the bucket");
        }
        deleted
    }

    /// [`Self::delete_asset`], unless a trashed record of `tag` can still
    /// restore `object`: a restore whose record update was lost leaves both
    /// the release and the record listing it.
    ///
    /// # Errors
    ///
    /// As [`Self::delete_asset`]. The bytes are kept too when the trash can't be
    /// read, logged as well: if a record does list them, purging it deletes them.
    pub(crate) async fn delete_untrashed_asset(&self, tag: &str, object: &str) -> Result<()> {
        match self.trashed_objects(tag, None).await {
            Ok(trashed) if trashed.contains(object) => Ok(()),
            Ok(_) => self.delete_asset(tag, object).await,
            Err(e) => {
                warn!(tag, object, error = %without_contents(&e), "release asset kept, the trash can't be read");
                Err(e)
            }
        }
    }

    /// Uploads an avatar image as `object` (already sniffed/validated by the
    /// caller — see `validate::sniff_avatar_content_type`). Only meaningful
    /// on the [`crate::app::AppContext::avatar_remote`] instance, whose
    /// `prefix` is already the top-level `avatars/` (an avatar belongs to
    /// the account, not any one repo, so it isn't nested under
    /// [`crate::app::AppContext::remote_for_uid`]'s per-repo prefix the way
    /// LFS objects/release assets are). `object` must come from
    /// [`unique_avatar_object`], so it never overwrites an image in use.
    pub async fn upload_avatar(&self, object: &str, source: &Path) -> Result<()> {
        self.upload_file(object, source).await
    }

    /// Downloads the avatar `object` ([`crate::auth::entities::User::avatar_object_name`])
    /// to `dest`. `Err` if none was ever uploaded — callers only reach this once
    /// `User::avatar_content_type` is `Some`, so a missing blob at that point is
    /// a genuine inconsistency worth surfacing, not a routine "no avatar" case
    /// to swallow.
    pub async fn download_avatar(&self, object: &str, dest: &Path) -> Result<()> {
        self.download_file(object, dest).await
    }

    /// Call only after the stored `User` no longer names `object`, or never did,
    /// the same metadata-first ordering as [`Self::delete_asset`]. One that
    /// isn't there counts as deleted.
    ///
    /// # Errors
    ///
    /// The image is still in the bucket, which is also logged here: it is the
    /// user's data, so whoever asked for the delete has to be told.
    pub async fn delete_avatar(&self, object: &str) -> Result<()> {
        let deleted = self.backend.delete(&self.key(object)).await.and_then(all_deleted);
        if let Err(e) = &deleted {
            let username = object.rsplit_once('/').map_or(object, |(_id, username)| username);
            warn!(username, object, error = %without_contents(e), "avatar image not deleted from the bucket");
        }
        deleted
    }
}

/// How many times [`fetch_decrypted`]/[`seal_and_upload`] retry after a
/// local-I/O failure (their tempfile writes/reads coming up short of what
/// `Cipher::seal_stream`/`open_stream` themselves confirm they wrote — see
/// those functions' own self-checks) before giving up. Observed in practice
/// under real host load: each occurrence is transient, and a fresh attempt
/// with a fresh tempfile normally succeeds — retrying here means the user
/// doesn't have to manually re-run `git push`/reload a repo view every time
/// one draw comes up short.
const LOCAL_IO_RETRIES: u32 = 4;

/// Downloads `key` from `backend` into a decrypted file at `plaintext_path`
/// (the caller creates/owns that path — this only writes to it). The
/// ciphertext itself only ever touches a scratch tempfile in the system
/// temp dir, cleaned up once this returns — there's no local "final
/// destination" for it to be renamed onto, unlike `plaintext_path`. A `key`
/// that isn't there fails at once.
async fn fetch_decrypted(backend: &dyn Backend, key: &str, cipher: &Cipher, plaintext_path: &Path) -> Result<()> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let ciphertext_tmp = tempfile::Builder::new()
            .prefix(".gitquarry-tmp-")
            .tempfile()
            .context("creating temp file for downloaded ciphertext")?
            .into_temp_path();
        let result: Result<()> = async {
            backend.get_stream(key, &ciphertext_tmp).await?;
            cipher.open_stream(key, &ciphertext_tmp, plaintext_path).await
        }
        .await;
        match result {
            Ok(()) => return Ok(()),
            Err(e) if ErrorKind::of(&e) == ErrorKind::NotFound => return Err(e),
            Err(e) if attempt < LOCAL_IO_RETRIES => warn!(
                attempt,
                max_attempts = LOCAL_IO_RETRIES,
                %key,
                error = %e,
                "download failed, retrying"
            ),
            Err(e) => return Err(e),
        }
    }
}

/// Encrypts `plaintext_path` (streaming) and uploads it to `key` on
/// `backend` — the other half of [`fetch_decrypted`]. Same scratch-tempfile
/// reasoning: the ciphertext is pure intermediate, never renamed anywhere.
///
/// A release before the current stream format can't read what this stores, so
/// the bucket's reader floor is raised first (see [`crate::migrations`]).
async fn seal_and_upload(backend: &dyn Backend, key: &str, cipher: &Cipher, plaintext_path: &Path) -> Result<()> {
    migrations::raise_reader_floor(backend, cipher, migrations::STREAM_READER_FLOOR).await?;
    let mut attempt = 0;
    loop {
        attempt += 1;
        let sealed_tmp = tempfile::Builder::new()
            .prefix(".gitquarry-tmp-")
            .tempfile()
            .context("creating temp file for ciphertext to upload")?
            .into_temp_path();
        let result: Result<()> = async {
            cipher.seal_stream(key, plaintext_path, &sealed_tmp).await?;
            backend.put_stream(key, &sealed_tmp).await
        }
        .await;
        match result {
            Ok(()) => return Ok(()),
            Err(e) if attempt < LOCAL_IO_RETRIES => warn!(
                attempt,
                max_attempts = LOCAL_IO_RETRIES,
                %key,
                error = %e,
                "upload failed, retrying"
            ),
            Err(e) => return Err(e),
        }
    }
}

/// Enumerates every repo's uid (the top-level segment under
/// [`super::REPOS_PREFIX`] of every key ending in `refs.json`) — the raw
/// storage-level catalog, not a display list: a repo's current name lives
/// on its own `RepoConfig::full_name` now, not in this path, so callers
/// that need names fetch each uid's config (which they need anyway, for
/// visibility/archived/topics). Scoped to `REPOS_PREFIX` rather than the
/// whole bucket: cheaper (backend filters server-side), and it can't
/// accidentally pick up `.conf/`'s own objects.
pub async fn list_repo_paths(backend: &dyn Backend) -> Result<Vec<super::uid::Uid>> {
    let scan_prefix = format!("{}/", super::REPOS_PREFIX);
    let mut uids: Vec<super::uid::Uid> = list_all_keys(backend, &scan_prefix)
        .await?
        .into_iter()
        .filter_map(|key| {
            let rest = key.strip_prefix(&scan_prefix)?;
            let uid = rest.strip_suffix(&format!("/{MANIFEST_SUFFIX}"))?;
            Some(super::uid::Uid::from(uid.to_string()))
        })
        .collect();
    uids.sort();
    uids.dedup();
    Ok(uids)
}

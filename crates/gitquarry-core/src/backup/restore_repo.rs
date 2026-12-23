//! Brings one repo back from a backup: the common case of a repo purged by
//! mistake, without writing anything of the rest of the instance.
//!
//! Each half of a backup supplies what only it holds:
//!
//! - The replica ([`super::replica`]) holds the repo's git data, LFS objects
//!   and release files at their own keys, sealed under this bucket's own data
//!   key, so they go back as the same ciphertext, never re-sealed. Each one is
//!   still opened under its key before it is written, since a copy that skips
//!   the AEAD check would publish a corrupt replica object and the repo would
//!   only fail later, on the first clone.
//! - A snapshot ([`super::snapshot`]) holds the repo's entities
//!   (`.conf/config.json`, merge requests, LFS locks, mirror configs) as they
//!   were at that run, and is re-sealed back under each live key. The replica
//!   carries them too, but only as of the last run, so it is the fallback
//!   when no snapshot holds the repo at all (snapshots switched off).
//!
//! A snapshot taken with `backup_snapshot_blobs` also holds the repo's git
//! data, LFS objects and release files; they are still taken from the
//! replica, so the packs and the `refs.json` naming them always come from
//! the same copy. Restoring the whole snapshot (`snapshot::restore`) is how
//! to take them from the snapshot instead.
//!
//! `refs.json` is read before anything is written and written last, and only
//! when every other object made it (kb note #30): refs pointing at a pack not
//! yet copied is a repo every clone fails on, while packs without refs are
//! just unreachable data the next run overwrites. The pack catalog
//! `packs.json` follows the same rule one step earlier (decision #588): read
//! and checked up front, written after the packs and before `refs.json`.
//!
//! What it leaves alone: permission grants live on the users and groups
//! (`User::repos`), which a purge never touches; the repo's name claim and
//! its owner/visible/permission indexes are derived, and rebuilding them is
//! `gitquarry backfill-repo-index`'s job (kb decision #7). Nothing is ever
//! deleted from the live bucket.

use crate::backup::inventory::{self, Class};
use crate::backup::pager::KeyPages;
use crate::backup::replica::DEFAULT_CONCURRENCY;
use crate::backup::{restore_blobs, restore_missing, snapshot};
use crate::crypto::Cipher;
use crate::storage::entities::RepoConfig;
use crate::storage::remote::{MANIFEST_SUFFIX, PACK_CATALOG_SUFFIX, PackCatalog};
use crate::storage::uid::Uid;
use crate::storage::{Backend, Cas, INDEX_PREFIX, REPOS_PREFIX, get_json, settings};
use crate::validate::validate_lfs_oid;
use anyhow::{Context, Result, bail};
use futures::future;
use futures::stream::{self, Stream, StreamExt, TryStreamExt};
use std::path::Path;
use std::sync::Arc;
use tempfile::TempPath;
use tokio::io::AsyncReadExt;

/// Same cut-off as the replica's: above it an object streams through a
/// scratch file instead of memory.
const INLINE_MAX_BYTES: u64 = 1 << 20;

/// Where a restore takes the repo's entity keys from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntitySource {
    Snapshot(String),
    /// No snapshot holds the repo's config: the replica's copy, i.e. the
    /// state at the last backup run.
    Replica,
}

/// What [`restore_repo`] wrote, or under `dry_run` would write.
#[derive(Debug)]
pub struct RepoRestoreReport {
    pub entities_from: EntitySource,
    /// Packs, `packs.json`, LFS objects, release files and unclassified keys
    /// copied from the replica. `refs.json` is not counted here.
    pub replica_objects: u64,
    pub replica_bytes: u64,
    /// LFS objects left as they are: the live bucket already holds them intact.
    pub lfs_kept: u64,
    pub entity_objects: u64,
    /// `false` when the replica holds no `refs.json` for the repo (it was
    /// never pushed to), or when it was withheld because of `failures`.
    pub refs_restored: bool,
    /// The backed-up config carried `deleted_at`: the repo was soft-deleted
    /// before its purge, and the restore clears it so the repo serves again.
    pub undeleted: bool,
    /// `key: error` per object that couldn't be restored. Non-empty means
    /// `refs.json` was not written and the repo isn't usable yet; running
    /// the restore again retries everything.
    pub failures: Vec<String>,
    /// LFS objects and release assets that the restored repo names and that
    /// neither the replica nor the live bucket holds. Not failures: running the
    /// restore again wouldn't find them. Empty when there are `failures`.
    pub missing: Vec<String>,
    /// Why `missing` may be short, one line per check that couldn't be made.
    pub unchecked: Vec<String>,
}

/// The keys of one repo, built once from its uid.
struct RepoKeys {
    prefix: String,
    config: String,
    refs: String,
    catalog: String,
    /// `.conf/index/mirrors-enabled/<uid>.json` lives outside the repo
    /// prefix and has no rebuild path (`backup::inventory` classifies it as
    /// an entity); without it a restored repo's enabled mirrors never sync.
    mirrors_index: String,
}

impl RepoKeys {
    fn new(uid: &Uid) -> Result<Self> {
        let prefix = format!("{REPOS_PREFIX}/{uid}/");
        Ok(RepoKeys {
            config: RepoConfig::COLLECTION.key(uid.as_str())?,
            refs: format!("{prefix}{MANIFEST_SUFFIX}"),
            catalog: format!("{prefix}{PACK_CATALOG_SUFFIX}"),
            mirrors_index: format!("{INDEX_PREFIX}/mirrors-enabled/{uid}.json"),
            prefix,
        })
    }
}

/// Restores repo `uid` into `live` from the backup at `backup` (a replica
/// destination, which also holds the snapshots). `snapshot_id` picks the
/// snapshot the entities come from; `None` takes the newest one holding the
/// repo's config, else the replica's own copy.
///
/// The caller must have validated `uid` (`validate::validate_repo_uid`).
/// Overwrites the repo's live objects, except an LFS object that is live and
/// intact; with `dry_run` it only reads.
///
/// Afterwards it looks for what the restored repo names and nobody holds
/// ([`RepoRestoreReport::missing`]), which takes a second download of the
/// replica's packs into a temporary directory.
///
/// # Errors
///
/// Before anything is written: the backup and `live` don't share their
/// `.conf/encryption.json` (the replica's ciphertext wouldn't open here),
/// the backup holds no config for the repo, or its config or `refs.json`
/// doesn't decrypt under `cipher`, or its `packs.json` doesn't decrypt or is
/// of a format this binary doesn't read. A decrypt failure is never worked
/// around.
/// After writing started: a failed listing, or a failure clearing
/// `deleted_at`. A single object's failure, including a replica object that
/// doesn't decrypt under its own key, is reported in
/// [`RepoRestoreReport::failures`] instead, and withholds `refs.json`.
pub async fn restore_repo(
    backup: &Arc<dyn Backend>,
    live: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    uid: &Uid,
    snapshot_id: Option<&str>,
    dry_run: bool,
) -> Result<RepoRestoreReport> {
    ensure_same_data_key(backup.as_ref(), live.as_ref()).await?;
    let keys = RepoKeys::new(uid)?;
    let entities_from = entity_source(backup, cipher, &keys.config, snapshot_id).await?;
    let source_prefix = match &entities_from {
        EntitySource::Snapshot(id) => format!("{}/", snapshot::snapshot_prefix(id)?),
        EntitySource::Replica => String::new(),
    };

    let (config, config_etag) =
        get_json::<RepoConfig>(backup.as_ref(), &format!("{source_prefix}{}", keys.config), cipher)
            .await
            .context("decrypting the repo's backed-up config")?;
    if config_etag.is_none() {
        bail!("the backup holds no config for repo {uid}: nothing to restore");
    }
    let (refs_sealed, refs_etag) = backup
        .get(&keys.refs)
        .await
        .context("reading the replica's refs.json")?;
    let refs = match refs_etag {
        Some(_) => {
            cipher
                .open(&keys.refs, &refs_sealed)
                .context("decrypting the replica's refs.json")?;
            Some(refs_sealed)
        }
        None => None,
    };
    let catalog = read_catalog(backup.as_ref(), cipher, &keys.catalog).await?;

    let mut report = RepoRestoreReport {
        entities_from,
        replica_objects: 0,
        replica_bytes: 0,
        lfs_kept: 0,
        entity_objects: 0,
        refs_restored: false,
        undeleted: config.deleted_at.is_some(),
        failures: Vec::new(),
        missing: Vec::new(),
        unchecked: Vec::new(),
    };

    let blobs = keys_under(backup, &keys.prefix).try_filter(|(key, _)| {
        future::ready(
            *key != keys.refs
                && *key != keys.catalog
                && matches!(
                    inventory::classify(key),
                    Class::Git | Class::Lfs | Class::Releases | Class::Unknown
                ),
        )
    });
    let mut copies = std::pin::pin!(
        blobs
            .map_ok(|(key, size)| async move {
                let outcome = match lfs_oid(&key) {
                    Some(oid) => restore_lfs(backup.as_ref(), live.as_ref(), dry_run, cipher, &key, oid).await,
                    None => {
                        let dest = (!dry_run).then_some(live.as_ref());
                        copy_raw(backup.as_ref(), dest, cipher, &key, size).await.map(Some)
                    }
                };
                Ok::<_, anyhow::Error>((key, outcome))
            })
            .try_buffer_unordered(DEFAULT_CONCURRENCY)
    );
    while let Some((key, outcome)) = copies.try_next().await? {
        match outcome {
            Ok(Some(bytes)) => {
                report.replica_objects += 1;
                report.replica_bytes += bytes;
            }
            Ok(None) => report.lfs_kept += 1,
            Err(e) => report.failures.push(format!("{key}: {e:#}")),
        }
    }

    let from_snapshot = !source_prefix.is_empty();
    let source_prefix = source_prefix.as_str();
    let mut entities = std::pin::pin!(
        keys_under(backup, &format!("{source_prefix}{}", keys.prefix))
            .chain(keys_under(backup, &format!("{source_prefix}{}", keys.mirrors_index)))
            .try_filter_map(|(key, size)| {
                let live_key = key
                    .strip_prefix(source_prefix)
                    .filter(|live_key| inventory::classify(live_key) == Class::Entities)
                    .map(str::to_string);
                future::ready(Ok(live_key.map(|live_key| (key, live_key, size))))
            })
            .map_ok(|(key, live_key, size)| async move {
                let dest = (!dry_run).then_some(live.as_ref());
                let outcome = match (from_snapshot, dest) {
                    (true, Some(live)) => {
                        snapshot::restore_one(backup.as_ref(), cipher, live, cipher, &key, &live_key, size).await
                    }
                    (true, None) => snapshot::verify_one(backup.as_ref(), cipher, &key, size).await,
                    (false, dest) => copy_raw(backup.as_ref(), dest, cipher, &live_key, size).await,
                };
                Ok::<_, anyhow::Error>((live_key, outcome))
            })
            .try_buffer_unordered(DEFAULT_CONCURRENCY)
    );
    while let Some((live_key, outcome)) = entities.try_next().await? {
        match outcome {
            Ok(_) => report.entity_objects += 1,
            Err(e) => report.failures.push(format!("{live_key}: {e:#}")),
        }
    }

    if !report.failures.is_empty() {
        return Ok(report);
    }
    if dry_run {
        if let Some(bytes) = &catalog {
            report.replica_objects += 1;
            report.replica_bytes += bytes.len() as u64;
        }
        report.refs_restored = refs.is_some();
        look_for_missing(backup, live, cipher, &keys.prefix, &mut report).await;
        return Ok(report);
    }
    if report.undeleted {
        undelete(live.as_ref(), cipher, uid).await?;
    }
    if let Some(bytes) = catalog {
        report.replica_bytes += overwrite(live.as_ref(), &keys.catalog, bytes)
            .await
            .context("writing packs.json")?;
        report.replica_objects += 1;
    }
    if let Some(bytes) = refs {
        overwrite(live.as_ref(), &keys.refs, bytes)
            .await
            .context("writing refs.json")?;
        report.refs_restored = true;
    }
    look_for_missing(backup, live, cipher, &keys.prefix, &mut report).await;
    Ok(report)
}

/// Fills in [`RepoRestoreReport::missing`]. The repo is restored by now, so a
/// check that can't be made is a line for the operator, never an error.
async fn look_for_missing(
    backup: &Arc<dyn Backend>,
    live: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    repo_prefix: &str,
    report: &mut RepoRestoreReport,
) {
    match restore_missing::release_assets(backup, live.as_ref(), cipher, repo_prefix).await {
        Ok(missing) => report.missing.extend(missing),
        Err(e) => report.unchecked.push(format!("release assets: {e:#}")),
    }
    if !report.refs_restored {
        return;
    }
    match restore_missing::lfs_objects(backup, live, cipher, repo_prefix).await {
        Ok(missing) => report.missing.extend(missing),
        Err(e) => report
            .unchecked
            .push(format!("git history and the LFS objects it points to: {e:#}")),
    }
}

/// The oid of an LFS object's key, `repos/<uid>/lfs/<oid>`.
fn lfs_oid(key: &str) -> Option<&str> {
    let (_uid, tail) = key.strip_prefix("repos/")?.split_once('/')?;
    tail.strip_prefix("lfs/").filter(|oid| validate_lfs_oid(oid).is_ok())
}

/// Restores one LFS object unless the live one already hashes to `oid`: a
/// replica object can open under its key and still hold something else, and it
/// must not take the place of good content. Returns the bytes written, `None`
/// when the live object stays.
///
/// # Errors
///
/// The live object can't be read, or the replica's one doesn't decrypt or
/// doesn't hash to `oid`. Nothing is written then.
async fn restore_lfs(
    backup: &dyn Backend,
    live: &dyn Backend,
    dry_run: bool,
    cipher: &Cipher,
    key: &str,
    oid: &str,
) -> Result<Option<u64>> {
    if restore_blobs::stored(live, key).await? {
        let current = scratch_file()?;
        live.get_stream(key, &current)
            .await
            .context("reading the live object")?;
        match restore_blobs::verify(cipher, key, oid, &current).await {
            Ok(()) => return Ok(None),
            Err(e) => {
                tracing::warn!(target: "gitquarry_core::backup", key, error = %e, "the live LFS object is damaged");
            }
        }
    }
    let sealed = scratch_file()?;
    backup
        .get_stream(key, &sealed)
        .await
        .context("reading the backup object")?;
    restore_blobs::verify(cipher, key, oid, &sealed).await?;
    let bytes = tokio::fs::metadata(&sealed)
        .await
        .context("measuring the backup object")?
        .len();
    if !dry_run {
        live.put_stream(key, &sealed).await.context("writing the live object")?;
    }
    Ok(Some(bytes))
}

/// The replica's `packs.json`, sealed as it stands, or `None` when the repo
/// has none. Decoded only to refuse a catalog this binary can't read before
/// anything is written, rather than restoring one the restored repo then
/// fails on.
async fn read_catalog(backup: &dyn Backend, cipher: &Cipher, key: &str) -> Result<Option<Vec<u8>>> {
    let (sealed, etag) = backup.get(key).await.context("reading the replica's packs.json")?;
    if etag.is_none() {
        return Ok(None);
    }
    let plain = cipher
        .open(key, &sealed)
        .context("decrypting the replica's packs.json")?;
    PackCatalog::decode(key, &plain)?;
    Ok(Some(sealed))
}

/// Read-only twin of `replica::ensure_same_data_key`, which would install
/// the config into an empty bucket: a dry run must not write, and a restore
/// into a bucket with another data key must fail before writing anything.
async fn ensure_same_data_key(backup: &dyn Backend, live: &dyn Backend) -> Result<()> {
    let key = s3db::bootstrap::ENCRYPTION_META_KEY;
    let (backup_conf, backup_etag) = backup
        .get(key)
        .await
        .with_context(|| format!("reading {key} from the backup"))?;
    let (live_conf, live_etag) = live
        .get(key)
        .await
        .with_context(|| format!("reading {key} from the live bucket"))?;
    if backup_etag.is_none() || live_etag.is_none() || backup_conf != live_conf {
        bail!(
            "the backup and the live bucket don't carry the same {key}, so the replica's objects \
             can't be opened here: a repo can only be restored from a replica of this same bucket"
        );
    }
    Ok(())
}

async fn entity_source(
    backup: &Arc<dyn Backend>,
    cipher: &Cipher,
    config_key: &str,
    snapshot_id: Option<&str>,
) -> Result<EntitySource> {
    if let Some(id) = snapshot_id {
        let key = format!("{}/{config_key}", snapshot::snapshot_prefix(id)?);
        let (_, etag) = backup.get(&key).await.context("reading the snapshot")?;
        if etag.is_none() {
            bail!("snapshot '{id}' holds no config for this repo");
        }
        return Ok(EntitySource::Snapshot(id.to_string()));
    }
    for manifest in snapshot::list(backup, cipher).await? {
        let key = format!("{}/{config_key}", snapshot::snapshot_prefix(&manifest.id)?);
        let (_, etag) = backup.get(&key).await.context("reading the snapshot")?;
        if etag.is_some() {
            return Ok(EntitySource::Snapshot(manifest.id));
        }
    }
    Ok(EntitySource::Replica)
}

fn keys_under(backend: &Arc<dyn Backend>, prefix: &str) -> impl Stream<Item = Result<(String, u64)>> + use<> {
    stream::try_unfold(KeyPages::new(Arc::clone(backend), prefix), |mut pages| async move {
        Ok(pages.next().await?.map(|entry| (entry, pages)))
    })
}

/// A purged repo was soft-deleted first (`domain::repo::purge` refuses
/// otherwise), so any backup taken in its grace window carries `deleted_at`,
/// and git ssh/http refuse to serve a repo with it set.
async fn undelete(live: &dyn Backend, cipher: &Cipher, uid: &Uid) -> Result<()> {
    let (current, etag) = settings::get_repo_config(live, uid.as_str(), cipher)
        .await
        .context("reading the restored repo config")?;
    let config = RepoConfig {
        deleted_at: None,
        // A backup taken mid-purge carries the claim; kept, it would make
        // any later soft delete of the restored repo impossible to undo.
        purge_started_at: None,
        ..current
    };
    match settings::put_repo_config(live, uid.as_str(), &config, etag.as_deref(), cipher)
        .await
        .context("clearing deleted_at on the restored repo config")?
    {
        Cas::Ok => {}
        Cas::Conflict => bail!("the repo config changed while it was being restored; run the restore again"),
    }
    settings::set_deleted_index(live, cipher, uid, false).await;
    Ok(())
}

/// Copies one object at its own key, ciphertext as-is, after opening it
/// under that key. Returns the bytes written. An object that doesn't open is
/// never written, so the live copy (if any) stays as it was. With no `dest`
/// (a dry run) it only opens the object and returns what would be written.
async fn copy_raw(src: &dyn Backend, dest: Option<&dyn Backend>, cipher: &Cipher, key: &str, size: u64) -> Result<u64> {
    if size > INLINE_MAX_BYTES {
        let tmp = scratch_file()?;
        src.get_stream(key, &tmp).await.context("reading the backup object")?;
        authenticate_file(cipher, key, &tmp).await?;
        let Some(dest) = dest else {
            return Ok(tokio::fs::metadata(&tmp).await.map(|m| m.len()).unwrap_or(size));
        };
        dest.put_stream(key, &tmp).await.context("writing the live object")?;
        return Ok(tokio::fs::metadata(&tmp).await.map(|m| m.len()).unwrap_or(size));
    }
    let (bytes, etag) = src.get(key).await.context("reading the backup object")?;
    if etag.is_none() {
        bail!("vanished from the backup mid-restore");
    }
    if Cipher::is_stream_sealed(&bytes) {
        let tmp = scratch_file()?;
        tokio::fs::write(&tmp, &bytes)
            .await
            .context("writing the backup object to a scratch file")?;
        open_stream_sealed(cipher, key, &tmp).await?;
    } else {
        cipher
            .open(key, &bytes)
            .context("the backup object doesn't decrypt (single-shot envelope)")?;
    }
    match dest {
        Some(dest) => overwrite(dest, key, bytes).await,
        None => Ok(bytes.len() as u64),
    }
}

/// Opens the downloaded object at `path` in the envelope its own first bytes
/// name, as `snapshot::reseal_body` does: `storage::remote::seal_and_upload`
/// stream-seals packs, LFS objects and release files whatever their size, so
/// neither key nor size tells. An object failing its own envelope is an
/// error, never retried as the other one.
async fn authenticate_file(cipher: &Cipher, key: &str, path: &Path) -> Result<()> {
    let mut header = Vec::with_capacity(8);
    tokio::fs::File::open(path)
        .await
        .context("reopening the downloaded object")?
        .take(8)
        .read_to_end(&mut header)
        .await
        .context("peeking the downloaded object")?;
    if Cipher::is_stream_sealed(&header) {
        return open_stream_sealed(cipher, key, path).await;
    }
    // A single-shot envelope only opens whole. Git data, LFS objects and
    // release files are always stream-sealed, so only an oversized entity
    // gets here.
    let sealed = tokio::fs::read(path).await.context("reading the downloaded object")?;
    cipher
        .open(key, &sealed)
        .context("the backup object doesn't decrypt (single-shot envelope)")?;
    Ok(())
}

/// `Cipher::open_stream` only writes to a file and checks the length that
/// landed there, so the plaintext goes through a scratch file, dropped (and
/// deleted) as soon as the check is done. Memory stays at one chunk.
async fn open_stream_sealed(cipher: &Cipher, key: &str, sealed: &Path) -> Result<()> {
    let plain = scratch_file()?;
    cipher
        .open_stream(key, sealed, &plain)
        .await
        .context("the backup object doesn't decrypt (streaming envelope)")
}

fn scratch_file() -> Result<TempPath> {
    Ok(tempfile::Builder::new()
        .prefix(".gitquarry-restore-")
        .tempfile()
        .context("creating a scratch file for the copy")?
        .into_temp_path())
}

/// Unconditional overwrite through CAS, so losing a write race is retried
/// instead of silently leaving the object un-restored.
async fn overwrite(dest: &dyn Backend, key: &str, bytes: Vec<u8>) -> Result<u64> {
    let written = bytes.len() as u64;
    let (_, mut etag) = dest.get(key).await.context("reading the live object")?;
    for _ in 0..3 {
        match dest
            .put_cas(key, bytes.clone(), etag.as_deref())
            .await
            .context("writing the live object")?
        {
            Cas::Ok => return Ok(written),
            Cas::Conflict => etag = dest.get(key).await.context("reading the live object")?.1,
        }
    }
    bail!("too many write conflicts restoring it (gave up after 3 attempts)")
}

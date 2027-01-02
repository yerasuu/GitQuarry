//! Mode B: a versioned, re-sealed copy of selected data under
//! `.conf/backups/<id>/`, keyed by the object's original key.
//!
//! What the replica ([`super::replica`]) can't give: history. A replica
//! overwrites a mutable object in place, so yesterday's `global.json`,
//! yesterday's user list, yesterday's repo config are gone the moment the
//! next run lands. A snapshot keeps each run's copy under its own id, which
//! is what "restore the config to how it was on Tuesday" actually needs.
//! It's only worth doing for data that's both mutable and small — which is
//! why the default selection here is the entity/config classes, not packs.
//!
//! ## Why this doesn't use `s3db::backup`
//!
//! `s3db::backup_collection` works one `Collection` at a time, which can't
//! reach a `Singleton` at all (`.conf/global.json`, the ssh host key, the
//! signing key — none of them are collections), and it would need a
//! hand-maintained list of every collection in the workspace, exactly the
//! staleness [`super::inventory`] exists to avoid. It also writes each
//! entity to `{prefix}/{name}.json` while its own restore reads back through
//! a `Collection` carrying the *original* suffix, so for a collection whose
//! suffix isn't `.json` — `RepoConfig`'s is `/.conf/config.json` — the
//! restore side finds zero entities and silently restores nothing. Working
//! at the key level sidesteps all of it, and picks up each collection's
//! `.deleted/`/`.history/` bookkeeping for free, since those are just keys
//! under the same prefix.
//!
//! ## Re-sealing, not copying
//!
//! Unlike the replica, the destination key differs from the source key, and
//! every object is sealed with its own key as AAD — so each object must be
//! opened under its source key and re-sealed under its snapshot key. That's
//! the cost of history, and it's why this is pointed at the small mutable set
//! rather than at everything.

use crate::backup::deletion::RestoredDeletion;
use crate::backup::floored::Floored;
use crate::backup::heads::{self, Broken, Copied, Destination};
use crate::backup::inventory::{self, Class, Selection, is_package_version};
use crate::backup::never_back::{self, Sealed};
use crate::backup::pager::{KeyPages, PAGE_SIZE};
use crate::backup::report::BackupRun;
use crate::backup::restore_accounts::{AccountRestore, RestoredAccount, Settled};
use crate::backup::restore_avatars::{AvatarRestore, RestoredAvatar};
use crate::backup::restore_blobs::{BlobReport, BlobRestore, stored};
use crate::backup::restore_config::{ConfigRestore, Deletion, RestoredVisibility};
use crate::backup::restore_credentials::{self, LeftAlone, RevokedCredentials};
use crate::backup::restore_guards::RestoredGuards;
use crate::backup::restore_issues::{self, IssueRestore, RestoredIssue, RestoredIssues};
use crate::backup::restore_mirrors::{self, RestoredMirror};
use crate::backup::restore_outbound::{self, OutboundKind, RestoredOutbound};
use crate::backup::restore_packs::{self, PACK_WITHOUT_IDX, Packs};
use crate::backup::restore_peers::{self, RestoredPeer};
use crate::backup::restore_publish;
use crate::backup::restore_refs::{ChangedRepo, LiveRefs, ReposDiffer, repo_key};
use crate::backup::restore_repo::{Mode, REFS_CHANGED, idx_of_pack, overwrite};
use crate::backup::restore_settings;
use crate::backup::stricter::StricterRestore;
use crate::crypto::{Cipher, CompressionStrategy};
use crate::migrations;
use crate::storage::commit_sig;
use crate::storage::remote::{MANIFEST_SUFFIX, PACK_CATALOG_SUFFIX, PackCatalog};
use crate::storage::uid::Uid;
use crate::storage::{Backend, Cas, get_json, put_json, settings};
use anyhow::{Context, Result, bail};
use futures::stream::{self, StreamExt};
use gitquarry_wire::time::unix_secs;
use gitquarry_wire::without_contents;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tempfile::TempPath;

/// Root of every snapshot. Classified [`Class::Never`] by
/// [`inventory::classify`], so a snapshot never captures a previous one.
pub const SNAPSHOT_ROOT: &str = ".conf/backups";

/// Where every snapshot's manifest lives. Inside [`SNAPSHOT_ROOT`], so a
/// destination bucket carries its own index of what it holds and a restore
/// needs nothing but the bucket; dot-prefixed, so it can never collide with
/// a snapshot id (`validate::validate_backup_id` rejects a leading `.`).
pub const MANIFEST_PREFIX: &str = ".conf/backups/.manifests/";

/// Objects at or under this size are read into memory; bigger ones go
/// through scratch files. It picks where the bytes live, not which envelope
/// they're sealed in (see `reseal_body`). Same threshold, and same
/// reasoning, as the replica's own inline cut-off.
const INLINE_MAX_BYTES: u64 = 1 << 20;

/// Which classes a snapshot captures unless a caller says otherwise: the
/// small, mutable, overwrite-in-place data whose previous value the replica
/// can't preserve. Packs, LFS objects and release assets are deliberately
/// absent — they're immutable, so the replica already keeps every version
/// there has ever been, and re-sealing them here multiplies the cost of a
/// backup; [`Blobs::Capture`] is the opt-in for a self-contained snapshot.
pub const DEFAULT_CLASSES: [Class; 1] = [Class::Entities];

/// Whether a snapshot also carries the blob classes (git data, LFS objects,
/// release files) — `ServerSettings::backup_snapshot_blobs`, or the CLI's
/// `--snapshot-blobs` for one run.
///
/// Opting in costs a full re-sealed copy of every selected blob in every
/// snapshot: each object is sealed with its snapshot key as AAD, and that key
/// carries the snapshot id, so no copy can be shared with another snapshot
/// or skipped because an earlier snapshot already holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blobs {
    Skip,
    Capture,
}

impl Blobs {
    /// What `settings` asks for; unset is [`Blobs::Skip`].
    pub fn from_settings(settings: &crate::storage::entities::ServerSettings) -> Self {
        if settings.backup_snapshot_blobs.unwrap_or(false) {
            Blobs::Capture
        } else {
            Blobs::Skip
        }
    }
}

/// The classes a scheduled or CLI snapshot captures: [`DEFAULT_CLASSES`],
/// plus git, LFS and releases under [`Blobs::Capture`], each only if
/// `selection` includes it. Empty when nothing is left to capture.
pub fn classes(selection: &Selection, blobs: Blobs) -> Vec<Class> {
    let blob_classes: &[Class] = match blobs {
        Blobs::Skip => &[],
        Blobs::Capture => &[Class::Git, Class::Lfs, Class::Releases],
    };
    DEFAULT_CLASSES
        .iter()
        .chain(blob_classes)
        .copied()
        .filter(|&class| selection.includes(class))
        .collect()
}

/// What one snapshot captured. Stored under [`MANIFEST_PREFIX`], a sibling
/// of every snapshot's own directory rather than inside one: listing the
/// snapshots then reads one small directory instead of every object of every
/// snapshot, and a snapshot's own key listing can't mistake a manifest for
/// one of its objects.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct SnapshotManifest {
    pub id: String,
    pub started_at: u64,
    pub finished_at: u64,
    /// [`Class::label`]s captured, so a restore can say what it holds
    /// without walking every key first.
    pub classes: Vec<String>,
    pub objects: u64,
    pub bytes: u64,
    /// `false` if any object failed to capture, or once [`delete`] has started
    /// on it. A partial snapshot is still
    /// restorable — it just isn't everything, and a restore says so instead
    /// of implying completeness.
    pub complete: bool,
}

/// `.conf/backups/<id>` — the directory every captured key hangs under.
pub(crate) fn snapshot_prefix(id: &str) -> Result<String> {
    // `id` lands straight in an object key, so it goes through the same
    // check every caller-supplied name does: an id like `../repos` wouldn't
    // make an odd-looking snapshot, it would write into live data.
    crate::validate::validate_backup_id(id)?;
    Ok(format!("{SNAPSHOT_ROOT}/{id}"))
}

fn manifest_key(id: &str) -> Result<String> {
    crate::validate::validate_backup_id(id)?;
    Ok(format!("{MANIFEST_PREFIX}{id}.json"))
}

/// Captures every key of the selected `classes` into snapshot `id` at
/// `dest`, re-sealed under `dest_cipher`.
///
/// `src` and `dest` may be the same backend (a snapshot alongside the live
/// data) or different ones; likewise the ciphers. Per-object failures are
/// counted in `run` and don't stop the pass — the manifest just comes back
/// `complete: false`.
///
/// What names packs, assets or blobs is read first and written last (see
/// [`super::heads`]), package versions even when the `classes` leave their
/// blobs out: one deleted during the run is then left out too. A repo with a pack that
/// couldn't be captured is left without its `packs.json` and `refs.json`, and a
/// release with such an asset without its metadata: restoring the snapshot then
/// keeps the live ones.
#[allow(clippy::too_many_arguments)] // Two (backend, cipher) pairs plus the id, classes and run: every one of them is a genuinely independent input, and bundling them into a struct would only move the same list somewhere less obvious.
pub async fn capture(
    src: &Arc<dyn Backend>,
    src_cipher: &Arc<Cipher>,
    dest: &Arc<dyn Backend>,
    dest_cipher: &Arc<Cipher>,
    id: &str,
    classes: &[Class],
    concurrency: usize,
    run: &mut BackupRun,
) -> Result<SnapshotManifest> {
    if classes.contains(&Class::Bootstrap) {
        // `.conf/encryption.json` is the one object in the bucket that isn't
        // sealed under the data key — it's what *holds* that key, wrapped
        // under the passphrase. There's nothing to open and re-seal, and a
        // snapshot doesn't need it either way: its objects are sealed under
        // the destination's own cipher, so restoring them needs the
        // destination's encryption config, which the destination already has.
        // Carrying it is the replica's job (see `replica::ensure_same_data_key`).
        bail!("the encryption config can't be snapshotted (it isn't sealed under the data key)");
    }
    let prefix = snapshot_prefix(id)?;
    let started_at = unix_secs();
    let mut manifest = SnapshotManifest {
        id: id.to_string(),
        started_at,
        finished_at: started_at,
        classes: classes.iter().map(|c| c.label().to_string()).collect(),
        objects: 0,
        bytes: 0,
        complete: true,
    };

    let failures_before = run.failures_total;
    let batch_size = concurrency.max(1);
    let captures_named = [Class::Entities, Class::Git, Class::Lfs, Class::Releases]
        .iter()
        .any(|class| classes.contains(class));
    let heads = if captures_named {
        Some(heads::read(src, None, |class| classes.contains(&class), batch_size, run).await?)
    } else {
        None
    };
    let mut broken = Broken::default();

    // Paged, not one flat listing: the entity set is small on a small
    // instance and millions of objects on a large one, and this pass has to
    // keep working in the second case.
    let mut keys = KeyPages::new(Arc::clone(src), "");
    let mut batch: Vec<(String, u64)> = Vec::with_capacity(batch_size);
    loop {
        match keys.next().await? {
            Some((key, size)) => {
                if !classes.contains(&inventory::classify(&key))
                    || (captures_named && inventory::names_other_objects(&key))
                {
                    continue;
                }
                batch.push((key, size));
                if batch.len() < batch_size {
                    continue;
                }
            }
            // Listing exhausted: flush whatever the last partial batch holds
            // and stop.
            None if batch.is_empty() => break,
            None => {}
        }

        let mut results = stream::iter(std::mem::take(&mut batch).into_iter().map(|(key, size)| {
            let src = Arc::clone(src);
            let src_cipher = Arc::clone(src_cipher);
            let dest = Arc::clone(dest);
            let dest_cipher = Arc::clone(dest_cipher);
            let dest_key = format!("{prefix}/{key}");
            async move {
                let outcome = reseal(
                    src.as_ref(),
                    &src_cipher,
                    dest.as_ref(),
                    &dest_cipher,
                    &key,
                    &dest_key,
                    size,
                )
                .await;
                (key, outcome)
            }
        }))
        .buffer_unordered(batch_size)
        .boxed();

        while let Some((key, outcome)) = results.next().await {
            let class = inventory::classify(&key);
            match outcome {
                Ok(Copied::Written(bytes)) => {
                    manifest.objects += 1;
                    manifest.bytes += bytes;
                    run.count(class, Some(bytes));
                }
                Ok(Copied::Unchanged) => run.count(class, None),
                Ok(Copied::Vanished) => {
                    broken.lost(&key);
                    run.count(class, None);
                }
                Err(e) => {
                    broken.lost(&key);
                    run.count_failure(class, &key, &without_contents(&e));
                }
            }
        }
    }

    if let Some(heads) = heads {
        let dest_prefix = format!("{prefix}/");
        let at_dest = Destination {
            backend: dest,
            prefix: &dest_prefix,
        };
        let (objects, bytes) = heads::write(heads, broken, at_dest, batch_size, run, |key, sealed| {
            let src_cipher = Arc::clone(src_cipher);
            let dest = Arc::clone(dest);
            let dest_cipher = Arc::clone(dest_cipher);
            let dest_key = format!("{prefix}/{key}");
            async move {
                let sealed = Body::Memory(sealed);
                let outcome = put_resealed(sealed, &src_cipher, dest.as_ref(), &dest_cipher, &key, &dest_key).await;
                (key, outcome)
            }
        })
        .await?;
        manifest.objects += objects;
        manifest.bytes += bytes;
    }

    manifest.complete = run.failures_total == failures_before;
    manifest.finished_at = unix_secs();
    // Capturing an id again keeps the manifest of the first time.
    let _ = put_json(dest.as_ref(), &manifest_key(id)?, &manifest, None, dest_cipher)
        .await
        .context("writing the snapshot manifest")?;
    Ok(manifest)
}

/// Opens one object under `src_key` and re-seals it under `dest_key`.
async fn reseal(
    src: &dyn Backend,
    src_cipher: &Cipher,
    dest: &dyn Backend,
    dest_cipher: &Cipher,
    src_key: &str,
    dest_key: &str,
    size: u64,
) -> Result<Copied> {
    let Some(sealed) = fetch(src, src_key, size).await.context("reading the source object")? else {
        // Deleted between the listing and now. The live bucket no longer has
        // it, so neither should the snapshot.
        return Ok(Copied::Vanished);
    };
    put_resealed(sealed, src_cipher, dest, dest_cipher, src_key, dest_key).await
}

/// The second half of [`reseal`], for an object already downloaded.
async fn put_resealed(
    sealed: Body,
    src_cipher: &Cipher,
    dest: &dyn Backend,
    dest_cipher: &Cipher,
    src_key: &str,
    dest_key: &str,
) -> Result<Copied> {
    let resealed = reseal_body(sealed, src_cipher, src_key, dest_cipher, dest_key)
        .await
        .context("re-sealing the source object for the snapshot")?;
    match resealed {
        Body::Memory(resealed) => {
            let written = resealed.len() as u64;
            // Create-only: a snapshot id is written once. A conflict means
            // this id already holds this key (a re-run after a partial
            // failure), which is not an error -- the object is already
            // captured.
            match dest
                .put_cas(dest_key, resealed, None)
                .await
                .context("writing the snapshot object")?
            {
                Cas::Ok => Ok(Copied::Written(written)),
                Cas::Conflict => Ok(Copied::Unchanged),
            }
        }
        Body::File(path) => {
            dest.put_stream(dest_key, &path)
                .await
                .context("writing the snapshot object")?;
            Ok(Copied::Written(
                tokio::fs::metadata(&path).await.map(|m| m.len()).unwrap_or(0),
            ))
        }
    }
}

/// One object's ciphertext: in memory at or under [`INLINE_MAX_BYTES`], in a
/// scratch file above it, so a multi-gigabyte pack is never buffered whole.
enum Body {
    Memory(Vec<u8>),
    File(TempPath),
}

impl Body {
    async fn bytes(&self) -> Result<Cow<'_, [u8]>> {
        Ok(match self {
            Body::Memory(bytes) => Cow::Borrowed(bytes),
            Body::File(path) => Cow::Owned(tokio::fs::read(path).await.context("reading the downloaded object")?),
        })
    }
}

fn scratch_file() -> Result<TempPath> {
    Ok(tempfile::Builder::new()
        .prefix(".gitquarry-snapshot-")
        .tempfile()
        .context("creating a scratch file")?
        .into_temp_path())
}

/// `Ok(None)` when `key` isn't there (only knowable on the in-memory path;
/// `get_stream` of a missing key is the backend's own error).
async fn fetch(backend: &dyn Backend, key: &str, size: u64) -> Result<Option<Body>> {
    if size > INLINE_MAX_BYTES {
        let path = scratch_file()?;
        backend.get_stream(key, &path).await?;
        return Ok(Some(Body::File(path)));
    }
    let (bytes, etag) = backend.get(key).await?;
    Ok(etag.map(|_| Body::Memory(bytes)))
}

/// Reads the envelope from the object's first bytes (see [`reseal_body`]).
async fn is_stream_sealed(sealed: &Body) -> Result<bool> {
    Ok(match sealed {
        Body::Memory(bytes) => Cipher::is_stream_sealed(bytes),
        Body::File(path) => {
            use tokio::io::AsyncReadExt;
            let mut header = Vec::with_capacity(8);
            tokio::fs::File::open(path)
                .await
                .context("reopening the downloaded object")?
                .take(8)
                .read_to_end(&mut header)
                .await
                .context("peeking the downloaded object")?;
            Cipher::is_stream_sealed(&header)
        }
    })
}

async fn floor_needed(record: Floored, sealed: &Body, cipher: &Cipher, key: &str) -> Result<Option<u32>> {
    record.needs(cipher, key, &sealed.bytes().await?)
}

/// Opens the downloaded `sealed` under `key` in its own envelope and throws
/// the plaintext away. A streaming envelope is checked through scratch files,
/// so memory stays at one chunk whatever the size.
async fn authenticate_body(sealed: Body, cipher: &Cipher, key: &str) -> Result<()> {
    if !is_stream_sealed(&sealed).await? {
        let sealed = match sealed {
            Body::Memory(bytes) => bytes,
            Body::File(path) => tokio::fs::read(&path).await.context("reading the downloaded object")?,
        };
        cipher
            .open(key, &sealed)
            .context("decrypting the object (single-shot envelope)")?;
        return Ok(());
    }
    let sealed_path = match sealed {
        Body::File(path) => path,
        Body::Memory(bytes) => {
            let path = scratch_file()?;
            tokio::fs::write(&path, bytes)
                .await
                .context("writing the downloaded object")?;
            path
        }
    };
    let plain_path = scratch_file()?;
    cipher
        .open_stream(key, &sealed_path, &plain_path)
        .await
        .context("decrypting the object (streaming envelope)")
}

/// Opens `sealed` under `src_key` and seals its plaintext under `dest_key`,
/// in the same envelope it came in.
///
/// Which envelope an object is in isn't knowable from its key or its size:
/// small JSON uses `Cipher::seal`, while `storage::remote::seal_and_upload`
/// writes every pack, LFS object and release file with `Cipher::seal_stream`,
/// however small. The live readers of those keys only open the envelope
/// they wrote, so a copy that changed envelope would restore to an object
/// nothing can read. The envelope is read from the object's own first bytes
/// (`Cipher::is_stream_sealed`), the same way
/// `storage::remote::Remote::reencrypt_object` does it; an object that fails
/// the open of its own envelope is an error, never retried as the other one.
///
/// A [`Body::File`] stays on disk end to end when stream-sealed. A
/// single-shot envelope can only be opened whole, so it comes back as
/// [`Body::Memory`] whatever its size.
async fn reseal_body(
    sealed: Body,
    src_cipher: &Cipher,
    src_key: &str,
    dest_cipher: &Cipher,
    dest_key: &str,
) -> Result<Body> {
    let stream_sealed = is_stream_sealed(&sealed).await?;

    if !stream_sealed {
        let sealed = match sealed {
            Body::Memory(bytes) => bytes,
            Body::File(path) => tokio::fs::read(&path).await.context("reading the downloaded object")?,
        };
        let plain = src_cipher
            .open(src_key, &sealed)
            .context("decrypting the object (single-shot envelope)")?;
        let resealed = dest_cipher
            .seal(dest_key, &plain, CompressionStrategy::None)
            .context("re-encrypting the object")?;
        return Ok(Body::Memory(resealed));
    }

    let in_memory = matches!(sealed, Body::Memory(_));
    let sealed_path = match sealed {
        Body::File(path) => path,
        Body::Memory(bytes) => {
            let path = scratch_file()?;
            tokio::fs::write(&path, bytes)
                .await
                .context("writing the downloaded object")?;
            path
        }
    };
    let plain_path = scratch_file()?;
    src_cipher
        .open_stream(src_key, &sealed_path, &plain_path)
        .await
        .context("decrypting the object (streaming envelope)")?;
    let resealed_path = scratch_file()?;
    dest_cipher
        .seal_stream(dest_key, &plain_path, &resealed_path)
        .await
        .context("re-encrypting the object")?;
    if in_memory {
        let resealed = tokio::fs::read(&resealed_path)
            .await
            .context("reading the re-encrypted object")?;
        return Ok(Body::Memory(resealed));
    }
    Ok(Body::File(resealed_path))
}

/// Every snapshot manifest at `backend`, newest first.
pub async fn list(backend: &Arc<dyn Backend>, cipher: &Cipher) -> Result<Vec<SnapshotManifest>> {
    let mut pages = KeyPages::new(Arc::clone(backend), MANIFEST_PREFIX);
    let mut keys: Vec<String> = Vec::new();
    while let Some((key, _size)) = pages.next().await? {
        keys.push(key);
    }
    keys.sort_unstable_by(|a, b| b.cmp(a));

    let mut out = Vec::with_capacity(keys.len());
    for key in keys {
        // An unreadable manifest is skipped rather than fatal: it must not
        // hide the snapshots that *are* readable, which is exactly when this
        // listing matters most.
        if let Ok((manifest, Some(_etag))) = get_json::<SnapshotManifest>(backend.as_ref(), &key, cipher).await {
            out.push(manifest);
        }
    }
    Ok(out)
}

/// What a [`restore`] did, or under [`Mode::DryRun`] would do.
#[derive(Debug, Default)]
pub struct RestoreReport {
    /// As stored, but never `complete` when fewer objects are left than it
    /// counts.
    pub manifest: SnapshotManifest,
    /// Keys written back (or that would be, under [`Mode::DryRun`]).
    pub restored: u64,
    /// Keys not written because what the live bucket has stands, such as the
    /// credentials and what was deleted. Not failures.
    pub kept: u64,
    pub bytes: u64,
    /// Packs not written: the live bucket already holds them intact.
    pub packs_kept: u64,
    /// `key: error` lines for objects that couldn't be restored.
    pub failures: Vec<String>,
    /// The package blobs brought back from the replica beside the snapshot,
    /// not counted in `restored` or `bytes`.
    pub blobs: BlobReport,
    /// The accounts and groups that don't come back as the snapshot has them, so as
    /// not to give back what was revoked since, and what becomes of each.
    pub accounts: Vec<RestoredAccount>,
    /// The credentials that the snapshot holds and that were revoked since, which
    /// stay so.
    pub revoked: Vec<RevokedCredentials>,
    /// The keys of the instance itself that are others now than in the snapshot, and
    /// stay as they are.
    pub instance_keys: Vec<String>,
    /// The instance's settings that aren't the snapshot's, because the ones now are
    /// stricter, by their name in `.conf/global.json`.
    pub settings_kept: Vec<String>,
    /// Nobody administers the instance once it is restored: an operator has to make
    /// an administrator from the command line.
    pub no_administrator: bool,
    /// The users whose avatar in the snapshot was gone, and what they get.
    pub avatars: Vec<RestoredAvatar>,
    /// The repos the snapshot holds as deleted, and what becomes of each.
    pub deletions: Vec<RestoredDeletion>,
    /// The live repos whose refs aren't the snapshot's. The restore puts them
    /// back to it, or under [`Mode::ApplyKeepRefs`] leaves them as they are.
    pub refs_changed: Vec<ChangedRepo>,
    /// The issues that are or may be confidential now and that the snapshot would
    /// have published, and what becomes of each.
    pub issues: Vec<RestoredIssue>,
    /// The repos that the snapshot would have left more open than they are now, and
    /// what becomes of each.
    pub visibilities: Vec<RestoredVisibility>,
    /// The repos that don't get back the owner or the looser rules that the snapshot
    /// has, and what stays of each.
    pub guards: Vec<RestoredGuards>,
    /// The federation peers that the snapshot would have left more open than they are
    /// now, and what becomes of each.
    pub peers: Vec<RestoredPeer>,
    /// The publish mirrors that don't come back as the snapshot has them, so as not to
    /// publish more than they do now, and what becomes of each.
    pub mirrors: Vec<RestoredMirror>,
    /// The webhooks that don't come back as the snapshot has them, and what becomes of
    /// each.
    pub webhooks: Vec<RestoredOutbound>,
    /// The same of the external mirrors.
    pub external_mirrors: Vec<RestoredOutbound>,
}

/// Writes snapshot `id` back over the live data at `dest`, re-sealed under
/// `dest_cipher` at each object's original key.
///
/// Destructive by nature — it overwrites whatever is live now, in
/// [`Mode::Apply`] only if no live repo's refs would change. [`Mode::DryRun`]
/// opens every snapshot object the way the real run would, reports the ones
/// that don't open in [`RestoreReport::failures`] and writes nothing; the caller
/// (`gitquarry restore`) is what makes the operator confirm.
///
/// [`Mode::ApplyKeepRefs`] leaves `refs.json`, `packs.json` and the packs of
/// the repos in [`RestoreReport::refs_changed`] as they are, and restores all
/// the rest, their other objects included.
///
/// A snapshot holding git data restores each repo's `packs.json` and
/// `refs.json` only if every pack of that repo opened; otherwise the live
/// ones are left as they are and the withheld ones are listed in the
/// failures. So are those of a repo pushed to since the restore began. A
/// `.pack` whose `.idx` neither opened nor is live isn't written: every `.pack`
/// that is there counts as a pack of the repo, and one without its `.idx` fails
/// the clones that the live refs still serve. Packs come back under new names,
/// as in [`super::restore_repo::restore_repo`].
///
/// A restored package version whose blobs the live bucket lacks gets them
/// from the replica at `snapshot`, each written before the version that
/// needs it (see [`super::restore_blobs`]); a blob that is live is never
/// overwritten.
///
/// A restored user whose avatar image the live bucket lacks gets it from there
/// too. If it isn't there either, they keep the avatar they have now, or none
/// ([`RestoreReport::avatars`], [`super::restore_avatars`]).
///
/// No account or group gets back what it has lost by now: the ways to sign in stay as
/// they are, and so does what was deleted ([`RestoreReport::accounts`],
/// [`super::restore_accounts`]). No token, passkey or key of the instance is restored
/// over the live ones ([`RestoreReport::revoked`], [`super::restore_credentials`]). Nor
/// do the instance's settings get looser ([`RestoreReport::settings_kept`]).
///
/// A repo that the snapshot holds as deleted keeps its live state if it isn't
/// deleted now, and otherwise starts its grace window again
/// ([`RestoreReport::deletions`]): with the snapshot's own `deleted_at`,
/// `mirror::deleted_repo_sweep` could purge it right after the restore.
///
/// An issue that is confidential now, or in the replica if the live bucket has none,
/// stays so, for those who may read it now
/// ([`RestoreReport::issues`], [`super::restore_issues`]), and a repo shows itself to
/// nobody that it is closed to now, nor goes back to an owner or loses a protection
/// ([`RestoreReport::visibilities`], [`RestoreReport::guards`],
/// [`super::restore_config`]).
///
/// A federation peer keeps its ban and its access level if they are stricter
/// ([`RestoreReport::peers`], [`super::restore_peers`]), and a publish mirror
/// publishes no more than now ([`RestoreReport::mirrors`],
/// [`super::restore_mirrors`]). Nor does a webhook or an external mirror
/// send more, or elsewhere ([`RestoreReport::webhooks`],
/// [`RestoreReport::external_mirrors`], [`super::restore_outbound`]).
///
/// # Errors
///
/// With nothing written: the snapshot doesn't exist, its refs can't be
/// compared with the live ones, the live accounts can't be listed, or, in [`Mode::Apply`], a [`ReposDiffer`].
/// Later, only a failed listing: a single object's failure goes to the report.
#[allow(clippy::too_many_arguments)] // Same as `capture`: two (backend, cipher) pairs are the real shape of this operation.
pub async fn restore(
    snapshot: &Arc<dyn Backend>,
    snapshot_cipher: &Cipher,
    dest: &dyn Backend,
    dest_cipher: &Cipher,
    id: &str,
    mode: Mode,
) -> Result<RestoreReport> {
    let dry_run = mode == Mode::DryRun;
    let (manifest, etag) = get_json::<SnapshotManifest>(snapshot.as_ref(), &manifest_key(id)?, snapshot_cipher)
        .await
        .context("reading the snapshot manifest")?;
    if etag.is_none() {
        bail!("no snapshot '{id}' found at {SNAPSHOT_ROOT}/");
    }

    let prefix = format!("{}/", snapshot_prefix(id)?);
    let mut live_refs = LiveRefs::compare(snapshot, snapshot_cipher, &prefix, dest, dest_cipher).await?;
    let refs_changed = std::mem::take(&mut live_refs.changed);
    if mode == Mode::Apply && !refs_changed.is_empty() {
        return Err(ReposDiffer(refs_changed).into());
    }
    // The packs too: the live ones are those the live refs were written over,
    // and the snapshot's could bring back what was deleted on purpose.
    let keep_git: HashSet<String> = match mode {
        Mode::ApplyKeepRefs => refs_changed.iter().map(|repo| repo.uid.to_string()).collect(),
        Mode::DryRun | Mode::Apply | Mode::ApplyOverRefs => HashSet::new(),
    };
    let mut report = RestoreReport {
        manifest,
        refs_changed,
        ..Default::default()
    };

    // Repos (`repos/<uid>/`) that keep their live refs, and why: mostly those
    // one of whose packs failed. Listings are in key
    // order, so a repo's `objects/pack/*` come before its `packs.json` and
    // its `refs.json`, and both are withheld: refs naming a pack that isn't
    // there break every clone, while the live refs still point at packs that
    // exist (kb note #30, same rule as `restore_repo`), and the catalog
    // follows the refs (decision #588).
    let mut withheld: HashMap<String, &str> = HashMap::new();
    // A pack's `.idx` comes right before its `.pack` in that order.
    let mut last_idx: Option<String> = None;
    // The repo whose packs were restored last, and the names they got.
    let mut repacked: Option<(String, HashMap<String, String>)> = None;
    let mut blobs = BlobRestore {
        backup: snapshot.as_ref(),
        snapshot_prefix: &prefix,
        snapshot_cipher,
        live: dest,
        live_cipher: dest_cipher,
        dry_run,
        seen: HashSet::new(),
    };
    let avatars = AvatarRestore {
        backup: snapshot.as_ref(),
        snapshot_prefix: &prefix,
        snapshot_cipher,
        live: dest,
        live_cipher: dest_cipher,
        dry_run,
    };
    let mut accounts = AccountRestore::new(&avatars).await?;
    let live = Sealed {
        backend: dest,
        cipher: dest_cipher,
    };
    let replica = Sealed {
        backend: snapshot.as_ref(),
        cipher: dest_cipher,
    };
    let held = Sealed {
        backend: snapshot.as_ref(),
        cipher: snapshot_cipher,
    };
    let stricter = StricterRestore {
        backup: held,
        prefix: &prefix,
        live,
        dry_run,
    };
    let may_be_confidential =
        restore_issues::may_hold_confidential(live).await || restore_issues::may_hold_confidential(replica).await;
    // The repo whose issues were restored last.
    let mut issues: Option<(String, RestoredIssues)> = None;
    let deleted_index = settings::deleted_index_prefix();
    let mut present = 0;
    // The repo whose config failed.
    let mut closed: Option<String> = None;
    let mut keys = KeyPages::new(Arc::clone(snapshot), &prefix);
    while let Some((snapshot_key, size)) = keys.next().await? {
        let Some(live_key) = snapshot_key.strip_prefix(&prefix) else {
            continue;
        };
        present += 1;
        // Follows from each repo's config, settled below against the live one.
        if live_key.starts_with(&deleted_index) {
            continue;
        }
        let stays = match restore_credentials::left_alone(live_key) {
            Some(LeftAlone::Credential(kind)) => restore_credentials::count(live, live_key, kind, &mut report.revoked)
                .await
                .map(|()| true),
            Some(LeftAlone::Beside) => Ok(true),
            Some(LeftAlone::Identity) if !accounts.all_lost() => Ok(true),
            Some(LeftAlone::Identity) => stored(dest, live_key).await,
            None if restore_credentials::is_instance_key(live_key) => {
                restore_credentials::keeps_instance_key(held, &snapshot_key, live, live_key, &mut report.instance_keys)
                    .await
            }
            None => Ok(false),
        };
        match stays {
            Ok(false) => {}
            Ok(true) => {
                report.kept += 1;
                continue;
            }
            Err(e) => {
                report.failures.push(format!("{live_key}: {}", without_contents(&e)));
                continue;
            }
        }
        let repo = repo_key(live_key);
        // Its entities, in key order after its config, are only as closed as that is.
        if let Some((uid, _tail)) = repo
            && closed.as_deref() == Some(uid)
        {
            continue;
        }
        if let Some((uid, tail)) = repo
            && keep_git.contains(uid)
            && (matches!(tail, MANIFEST_SUFFIX | PACK_CATALOG_SUFFIX) || tail.starts_with("objects/pack/"))
        {
            continue;
        }
        if !dry_run && let Some((uid, PACK_CATALOG_SUFFIX)) = repo {
            match live_refs.unchanged(dest, uid).await {
                Ok(true) => {}
                Ok(false) => {
                    withheld.entry(uid.to_string()).or_insert(REFS_CHANGED);
                }
                Err(e) => {
                    report.failures.push(format!("{live_key}: {}", without_contents(&e)));
                    continue;
                }
            }
        }
        if let Some((uid, MANIFEST_SUFFIX | PACK_CATALOG_SUFFIX)) = repo
            && let Some(reason) = withheld.get(uid)
        {
            report.failures.push(format!("{live_key}: withheld, {reason}"));
            continue;
        }
        if let Some((uid, tail)) = repo
            && restore_issues::waits_for_issues(tail)
        {
            let of_repo = IssueRestore {
                backup: snapshot,
                cipher: snapshot_cipher,
                prefix: &prefix,
                live,
                uid,
                may_be_confidential,
                dry_run,
            };
            if issues.as_ref().is_none_or(|(done, _)| done != uid) {
                let mut done = of_repo.restore().await?;
                report.restored += done.objects;
                report.bytes += done.bytes;
                report.failures.append(&mut done.failures);
                report.issues.append(&mut done.issues);
                issues = Some((uid.to_string(), done));
            }
            if let Some((_, done)) = &issues {
                if done.settles(tail) {
                    continue;
                }
                if !dry_run && done.miscounts(tail) {
                    match of_repo.restore_milestone(tail, done).await {
                        Ok(bytes) => {
                            report.restored += 1;
                            report.bytes += bytes;
                        }
                        Err(e) => report.failures.push(format!("{live_key}: {}", without_contents(&e))),
                    }
                    continue;
                }
            }
        }
        if is_package_version(live_key)
            && let Err(e) = blobs
                .bring_back(live_key, &mut report.blobs, &mut report.failures)
                .await
        {
            report.failures.push(format!("{live_key}: {}", without_contents(&e)));
            continue;
        }
        if AccountRestore::is_user(live_key) || AccountRestore::is_group(live_key) {
            let settled = if AccountRestore::is_user(live_key) {
                accounts
                    .restore_user(
                        live_key,
                        &mut report.accounts,
                        &mut report.avatars,
                        &mut report.failures,
                    )
                    .await
            } else {
                accounts.restore_group(live_key, &mut report.accounts).await
            };
            match settled {
                Ok(Settled::Restored) => {
                    report.restored += 1;
                    report.bytes += size;
                }
                Ok(Settled::Kept) => report.kept += 1,
                Err(e) => report.failures.push(format!("{live_key}: {}", without_contents(&e))),
            }
            continue;
        }
        if restore_settings::is_settings(live_key) {
            match restore_settings::restore(&stricter, live_key).await {
                Ok(kept) => {
                    report.restored += 1;
                    report.bytes += size;
                    report.settings_kept = kept;
                }
                Err(e) => report.failures.push(format!("{live_key}: {}", without_contents(&e))),
            }
            continue;
        }
        if restore_peers::is_peer(live_key) {
            match restore_peers::restore(&stricter, live_key).await {
                Ok(peer) => {
                    report.restored += 1;
                    report.bytes += size;
                    report.peers.extend(peer);
                }
                Err(e) => report.failures.push(format!("{live_key}: {}", without_contents(&e))),
            }
            continue;
        }
        if restore_outbound::is_old_copy(live_key) {
            report.kept += 1;
            continue;
        }
        if restore_outbound::is_outbound(live_key) {
            match restore_outbound::restore(&stricter, live_key).await {
                Ok((kind, told)) => {
                    report.restored += 1;
                    report.bytes += size;
                    match kind {
                        OutboundKind::Webhook => report.webhooks.extend(told),
                        OutboundKind::Mirror => report.external_mirrors.extend(told),
                    }
                }
                Err(e) => report.failures.push(format!("{live_key}: {}", without_contents(&e))),
            }
            continue;
        }
        if restore_mirrors::is_mirror(live_key) {
            match restore_mirrors::restore(&stricter, live_key).await {
                Ok(mirror) => {
                    report.restored += 1;
                    report.bytes += size;
                    report.mirrors.extend(mirror);
                }
                Err(e) => report.failures.push(format!("{live_key}: {}", without_contents(&e))),
            }
            continue;
        }
        if restore_publish::mirror_of(live_key).is_some() {
            match restore_publish::restore(&stricter, live_key).await {
                Ok(true) => {
                    report.restored += 1;
                    report.bytes += size;
                }
                Ok(false) => report.kept += 1,
                Err(e) => report.failures.push(format!("{live_key}: {}", without_contents(&e))),
            }
            continue;
        }
        if let Some((uid, ".conf/config.json")) = repo {
            let uid = Uid::from(uid.to_string());
            let config = ConfigRestore {
                backup: held,
                prefix: &prefix,
                live,
                deletion: Deletion::Settle,
                dry_run,
            };
            match config.restore(&uid).await {
                Ok(config) => {
                    report.restored += 1;
                    report.bytes += size;
                    report.deletions.extend(config.deletion);
                    report.visibilities.extend(config.visibility);
                    report.guards.extend(config.guards);
                }
                Err(e) => {
                    report
                        .failures
                        .push(format!("{live_key}: {}; {CONFIG_FAILED}", without_contents(&e)));
                    closed = Some(uid.to_string());
                }
            }
            continue;
        }
        if let Some((uid, _file)) = repo
            && restore_packs::is_repo_pack(live_key)
        {
            // All of them at the first one: which are copies of others takes
            // the whole list to tell.
            if repacked.as_ref().is_some_and(|(done, _)| done == uid) {
                continue;
            }
            let packs = Packs {
                backup: held,
                backup_prefix: &prefix,
                live,
                uid,
                dry_run,
            };
            let packs = packs.restore(&live_refs.reusable_packs(uid)).await?;
            report.restored += packs.objects;
            report.bytes += packs.bytes;
            report.packs_kept += packs.kept;
            if !packs.failures.is_empty() {
                withheld.insert(uid.to_string(), PACK_FAILED);
            }
            report.failures.extend(packs.failures);
            repacked = Some((uid.to_string(), packs.renamed));
            continue;
        }
        if let Some((uid, PACK_CATALOG_SUFFIX)) = repo
            && let Some((_, renamed)) = repacked.as_ref().filter(|(done, _)| done == uid)
        {
            let catalog = renamed_catalog(snapshot.as_ref(), snapshot_cipher, &snapshot_key, live_key, renamed).await;
            let written = match catalog {
                Ok(None) => None,
                Ok(Some(catalog)) => Some(write_catalog(dest, dest_cipher, live_key, &catalog, dry_run).await),
                Err(e) => Some(Err(e)),
            };
            match written {
                None => {}
                Some(Ok(bytes)) => {
                    report.restored += 1;
                    report.bytes += bytes;
                    continue;
                }
                Some(Err(e)) => {
                    withheld.insert(uid.to_string(), "the pack catalog of this repo failed to restore");
                    report.failures.push(format!("{live_key}: {}", without_contents(&e)));
                    continue;
                }
            }
        }
        let idx = idx_of_pack(live_key);
        let outcome = if let Some(idx) = &idx
            && last_idx.as_ref() != Some(idx)
            && !stored(dest, idx).await?
        {
            Err(anyhow::anyhow!(PACK_WITHOUT_IDX))
        } else if dry_run {
            verify_one(snapshot.as_ref(), snapshot_cipher, &snapshot_key, size).await
        } else if let Some((uid, MANIFEST_SUFFIX)) = repo {
            live_refs
                .restore(
                    snapshot.as_ref(),
                    snapshot_cipher,
                    &snapshot_key,
                    dest,
                    dest_cipher,
                    uid,
                )
                .await
        } else {
            restore_one(
                snapshot.as_ref(),
                snapshot_cipher,
                dest,
                dest_cipher,
                &snapshot_key,
                live_key,
                size,
            )
            .await
        };
        match outcome {
            Ok(bytes) => {
                report.restored += 1;
                report.bytes += bytes;
                if live_key.ends_with(".idx") {
                    last_idx = Some(live_key.to_string());
                }
            }
            Err(e) => {
                if let Some((uid, tail)) = repo
                    && tail.starts_with("objects/pack/")
                {
                    withheld.insert(uid.to_string(), PACK_FAILED);
                }
                report.failures.push(format!("{live_key}: {}", without_contents(&e)));
            }
        }
    }
    match accounts.leaves_no_administrator().await {
        Ok(none) => report.no_administrator = none,
        Err(e) => report.failures.push(format!(
            "couldn't check whether any administrator is left: {}",
            without_contents(&e)
        )),
    }
    if accounts.restored_any_user() && !dry_run {
        // Their keys and emails may be others than the cached verdicts on commit
        // signatures were reached with.
        commit_sig::bump_signing_epoch(dest, dest_cipher).await;
    }
    blobs.settle(&mut report.blobs, &mut report.failures).await;
    if present < report.manifest.objects {
        report.manifest.complete = false;
    }
    Ok(report)
}

pub(super) const CONFIG_FAILED: &str = "nothing else of this repo was restored, as its config says who may see it";

const PACK_FAILED: &str = "a pack of this repo failed to restore";

/// The snapshot's pack catalog with the names that the restored packs got, or
/// `None` if it goes back as it is.
async fn renamed_catalog(
    snapshot: &dyn Backend,
    snapshot_cipher: &Cipher,
    snapshot_key: &str,
    live_key: &str,
    renamed: &HashMap<String, String>,
) -> Result<Option<PackCatalog>> {
    let (sealed, etag) = snapshot.get(snapshot_key).await.context("reading the backup object")?;
    if etag.is_none() {
        bail!("vanished from the backup mid-restore");
    }
    let plain = snapshot_cipher
        .open(snapshot_key, &sealed)
        .context("opening the backup object")?;
    restore_packs::rename_in_catalog(live_key, &plain, renamed)
}

/// Returns the bytes written, or that a dry run would write.
async fn write_catalog(
    dest: &dyn Backend,
    dest_cipher: &Cipher,
    live_key: &str,
    catalog: &PackCatalog,
    dry_run: bool,
) -> Result<u64> {
    let sealed = restore_packs::seal_catalog(dest_cipher, live_key, catalog)?;
    if dry_run {
        return Ok(sealed.len() as u64);
    }
    overwrite(dest, live_key, sealed).await
}

/// What [`restore_one`] would find, without writing: opens the snapshot copy
/// of `size` bytes under its own key, in the envelope it is in. Returns `size`.
pub(crate) async fn verify_one(
    snapshot: &dyn Backend,
    snapshot_cipher: &Cipher,
    snapshot_key: &str,
    size: u64,
) -> Result<u64> {
    let Some(sealed) = fetch(snapshot, snapshot_key, size)
        .await
        .context("reading the backup object")?
    else {
        bail!("vanished from the backup mid-restore");
    };
    authenticate_body(sealed, snapshot_cipher, snapshot_key)
        .await
        .context("opening the backup object")?;
    Ok(size)
}

/// Re-seals one snapshot copy of `size` bytes back under `live_key`, in the
/// envelope the copy is in (see [`reseal_body`]). A copy that doesn't open is
/// a failure for this key; nothing is written for it.
///
/// A stream raises the live bucket's reader floor first, as an upload does, and
/// so does a question or time on an issue: the snapshot may have captured the floor before the record that raised
/// it. Neither the floor nor a counter goes back to the snapshot's
/// ([`never_back`]).
///
/// Not for an account or a group, the settings, an issue, a peer, a mirror
/// or a webhook, which the modules beside this one settle against the live one.
pub(crate) async fn restore_one(
    snapshot: &dyn Backend,
    snapshot_cipher: &Cipher,
    dest: &dyn Backend,
    dest_cipher: &Cipher,
    snapshot_key: &str,
    live_key: &str,
    size: u64,
) -> Result<u64> {
    if never_back::applies_to(live_key) {
        let from = Sealed {
            backend: snapshot,
            cipher: snapshot_cipher,
        };
        let live = Sealed {
            backend: dest,
            cipher: dest_cipher,
        };
        never_back::restore(from, snapshot_key, live, live_key).await?;
        return Ok(size);
    }
    let Some(sealed) = fetch(snapshot, snapshot_key, size)
        .await
        .context("reading the backup object")?
    else {
        bail!("vanished from the backup mid-restore");
    };
    if is_stream_sealed(&sealed).await? {
        migrations::raise_reader_floor(dest, dest_cipher, migrations::STREAM_READER_FLOOR).await?;
    }
    if let Some(record) = Floored::at(live_key)
        && let Some(floor) = floor_needed(record, &sealed, snapshot_cipher, snapshot_key).await?
    {
        migrations::raise_reader_floor(dest, dest_cipher, floor).await?;
    }
    let resealed = reseal_body(sealed, snapshot_cipher, snapshot_key, dest_cipher, live_key)
        .await
        .context("re-sealing the backup object for the live key")?;
    let resealed = match resealed {
        Body::Memory(resealed) => resealed,
        Body::File(path) => {
            // `put_stream` has no CAS: the same unconditional overwrite
            // `restore_repo::copy_raw` does for a large object.
            dest.put_stream(live_key, &path)
                .await
                .context("writing the live object")?;
            return Ok(tokio::fs::metadata(&path).await.map(|m| m.len()).unwrap_or(size));
        }
    };
    let written = resealed.len() as u64;

    // Read the live etag immediately before writing, and re-read on
    // conflict: a restore is a deliberate overwrite, but it still must not
    // lose the write race silently and leave this object un-restored.
    let (_, mut live_etag) = dest.get(live_key).await.context("reading the live object")?;
    for _ in 0..3 {
        match dest
            .put_cas(live_key, resealed.clone(), live_etag.as_deref())
            .await
            .context("writing the live object")?
        {
            Cas::Ok => return Ok(written),
            Cas::Conflict => live_etag = dest.get(live_key).await?.1,
        }
    }
    bail!("too many write conflicts restoring it (gave up after 3 attempts)")
}

/// Deletes snapshot `id` outright — its manifest and every key under it.
/// Irreversible: only the retention sweep and an explicit operator command
/// call this.
///
/// Its manifest is marked incomplete first and deleted last, so a delete that
/// stops half-way leaves a snapshot that says so and that the next sweep finds.
///
/// # Errors
///
/// The manifest can't be read or marked, or the bucket didn't confirm every
/// delete; the manifest is still there then.
pub async fn delete(backend: &Arc<dyn Backend>, cipher: &Cipher, id: &str) -> Result<usize> {
    let prefix = format!("{}/", snapshot_prefix(id)?);
    let manifest_key = manifest_key(id)?;
    let (manifest, etag) = get_json::<SnapshotManifest>(backend.as_ref(), &manifest_key, cipher)
        .await
        .context("reading the snapshot manifest")?;
    if let Some(etag) = etag
        && manifest.complete
    {
        let doomed = SnapshotManifest {
            complete: false,
            ..manifest
        };
        // A conflict is another sweep deleting the same snapshot.
        let _ = put_json(backend.as_ref(), &manifest_key, &doomed, Some(&etag), cipher)
            .await
            .context("marking the snapshot incomplete before deleting it")?;
    }
    // Deleted a page at a time rather than by collecting every key first:
    // the same bounded-memory reason the capture pass pages, and
    // `delete_many` already chunks to each driver's own batch limit.
    let mut keys = KeyPages::new(Arc::clone(backend), &prefix);
    let mut batch: Vec<String> = Vec::with_capacity(PAGE_SIZE);
    let mut deleted = 0usize;
    loop {
        match keys.next().await? {
            Some((key, _size)) => {
                batch.push(key);
                if batch.len() < PAGE_SIZE {
                    continue;
                }
            }
            None if batch.is_empty() => break,
            None => {}
        }
        deleted += batch.len();
        let outcome = backend
            .delete_many(&std::mem::take(&mut batch))
            .await
            .context("deleting the snapshot")?;
        if outcome.confirmed < outcome.attempted {
            bail!(
                "{} of {} objects of snapshot {id} weren't deleted",
                outcome.attempted - outcome.confirmed,
                outcome.attempted
            );
        }
    }
    backend
        .delete_many(&[manifest_key])
        .await
        .and_then(crate::storage::all_deleted)
        .context("deleting the snapshot manifest")?;
    Ok(deleted + 1)
}

/// Opens the live bucket's cipher for a restore, never creating one.
///
/// A bucket with no `.conf/encryption.json` can't take a snapshot back: a
/// fresh data key would not open the snapshot's objects, and even a dry run
/// would have written the key. Bringing back a whole dead instance is
/// starting gitquarry on the replica bucket, not a restore.
///
/// # Errors
///
/// The bucket has no encryption config, or `passphrase` doesn't open it.
pub async fn open_live_cipher(live: &dyn Backend, passphrase: &str) -> Result<Cipher> {
    crate::crypto::bootstrap::open_cipher(live, passphrase).await.context(
        "restoring into a bucket that has no data key is not supported (nothing was written): start gitquarry \
         on the replica bucket to recover a whole instance, or restore into a bucket that was already in use",
    )
}

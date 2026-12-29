//! Mode A: a byte-for-byte replica of the bucket in another bucket (or
//! another directory), at the *same* keys.
//!
//! Same keys is the whole trick. Every object is sealed with its own key as
//! AAD, so copying it to a different key would mean decrypt-and-re-seal —
//! a full read, a full write, and CPU on every byte, every run. Copied to
//! the same key in a destination that carries the source's own
//! `.conf/encryption.json` (hence the same wrapped data key), the ciphertext
//! is valid exactly as it stands: no re-sealing, and the
//! destination is a bucket `gitquarry --bucket <replica>` can serve straight
//! out of.
//!
//! ## How a run stays bounded
//!
//! Source and destination are walked as two *paged* listings merged against
//! each other (they're both in ascending key order, and mode A keeps keys
//! identical, so this is an ordinary merge join). Memory is one page per
//! side regardless of how many objects the bucket holds — the alternative,
//! listing either side in full first, is what stops scaling at a few million
//! objects.
//!
//! ## What is copied out of order
//!
//! `refs.json`, `packs.json`, the releases' metadata and the package version
//! records are read before the walk and written after it, so a push, an upload
//! or a publish during the run never leaves the replica naming a pack, an asset
//! or a blob it lacks; see [`super::heads`]. When a pack of a repo fails to copy
//! or a repack replaces it first, the replica keeps that repo's previous
//! `refs.json`; the same goes for a release and its assets, and for a package
//! version and its blobs.
//!
//! ## What gets skipped
//!
//! Only keys that are present at the destination, the same size, **and**
//! immutable ([`inventory::is_immutable`]). A mutable object is re-copied
//! every run even when its size matches, because a same-size rewrite
//! (a counter, a status flag, a rename to a name of equal length) is
//! completely ordinary and size alone can't see it.
//!
//! ## What is opened first
//!
//! A live object that got truncated or corrupted must not take the place of the
//! good copy a previous run made, which is what the replica is for. Nor may it
//! become the first copy of an immutable object: later runs skip that one by its
//! size, so it would count as backed up for good, even once the source is
//! repaired. So every object is opened under its own key before it is stored,
//! except one the destination already holds byte for byte. One that doesn't open
//! is a failure, the destination stays as it was and the next run tries again.
//! For packs that is one decryption each, of bytes the copy reads anyway.
//!
//! The copies the destination already holds are not opened again: that would
//! download the whole replica every run. One of the right size that got damaged
//! there, or that a version before this check copied damaged, is not noticed.
//!
//! ## What is never deleted
//!
//! Keys present at the destination and absent at the source are left alone.
//! That's not an oversight: it's what makes an accidental `repack`, an
//! erroneous repo purge, or a malicious deletion recoverable from the
//! replica instead of instantly mirrored into it. Removing them is a
//! separate, opt-in, grace-guarded prune. The exceptions are two index entries:
//! the `.conf/index/repo-deleted/` one of a repo the source purged, which would
//! get the replica's copy purged too ([`super::deletion`]), and the redirect
//! from a name that something else has taken at the source, which would come
//! back once the name is free ([`super::replica_remains`]).

use crate::auth::access;
use crate::backup::authenticate;
use crate::backup::deletion;
use crate::backup::heads::{self, Broken, Copied, Destination};
use crate::backup::inventory::{self, Class, Selection};
use crate::backup::pager::KeyPages;
use crate::backup::replica_floor::{self, ReplicaFloor};
use crate::backup::replica_remains;
use crate::backup::report::BackupRun;
use crate::backup::restore_blobs;
use crate::crypto::Cipher;
use crate::migrations;
use crate::storage::Backend;
use anyhow::{Context, Result, anyhow, bail};
use futures::stream::{self, StreamExt};
use gitquarry_wire::without_contents;
use std::collections::HashSet;
use std::sync::Arc;

/// Objects at or under this size are copied through memory and compared
/// byte-for-byte; bigger ones stream through a scratch file and are compared
/// only by size. The line is drawn where reading both sides to compare stops
/// being obviously cheaper than just rewriting.
const INLINE_MAX_BYTES: u64 = 1 << 20;

/// Concurrent object copies. Same value (and same reasoning) as
/// `storage::remote::COPY_CONCURRENCY`: enough to keep the pipe busy,
/// not enough to open a connection per object in a bucket with thousands
/// of small ones.
pub const DEFAULT_CONCURRENCY: usize = 8;

/// Refuses to replicate into a destination whose encryption config isn't the
/// source's, and installs it when the destination is empty.
///
/// This has to run before any data is copied, and not only because a raw
/// ciphertext copy is undecryptable under a different data key:
/// `s3db::encryption_conf::ensure_safe_to_initialize` refuses to bootstrap a
/// fresh encryption config into a bucket that already holds objects, so a
/// destination filled with data *first* could never be given a config
/// afterwards — it would be permanently unreadable.
pub async fn ensure_same_data_key(src: &dyn Backend, dest: &dyn Backend) -> Result<()> {
    let key = s3db::bootstrap::ENCRYPTION_META_KEY;
    let (src_bytes, src_etag) = src
        .get(key)
        .await
        .with_context(|| format!("reading {key} from the source"))?;
    if src_etag.is_none() {
        bail!("the source bucket has no {key}: it was never initialized, so there's nothing to replicate");
    }

    let (dest_bytes, dest_etag) = dest
        .get(key)
        .await
        .with_context(|| format!("reading {key} from the destination"))?;
    if dest_etag.is_some() {
        // Byte equality is exactly the right test: this object holds the
        // salt and the wrapped data key, so identical bytes mean the same
        // data key, and anything else means every object copied at its own
        // key would fail to open at the destination.
        if dest_bytes != src_bytes {
            bail!(
                "the destination was initialized with a different encryption config ({key} \
                 differs), so objects copied at their own keys could never be decrypted there. \
                 A replica destination must either be empty or already carry the source's own \
                 {key}."
            );
        }
        return Ok(());
    }

    // No config at the destination. Empty destination: install it. Anything
    // else is some other bucket's data, and writing our config over it would
    // claim it as ours while leaving all of it unreadable.
    let probe = dest.list_page("", None, 1).await.context("listing the destination")?;
    if !probe.entries.is_empty() {
        bail!(
            "the destination already holds objects but has no {key}, so it isn't a gitquarry \
             bucket this instance can replicate into. Point the backup at an empty destination, \
             or at one already replicated from this same source."
        );
    }
    let written = dest
        .put_cas(key, src_bytes, None)
        .await
        .with_context(|| format!("writing {key} to the destination"))?;
    if written == s3db::Cas::Conflict {
        bail!("another process wrote {key} to the destination meanwhile, nothing was copied; run the backup again");
    }
    Ok(())
}

/// Copies every selected object from `src` to `dest` at its own key,
/// recording what happened in `run`. See the module doc for the skip rule
/// and for why nothing but an index entry is ever deleted. `cipher` is the one both buckets are
/// sealed under. `dest` is marked as a replica ([`super::replica_mark`]), so it must
/// never be the live bucket.
///
/// `floor` is for a `dest` whose reader floor is below the source's. By default
/// no object is written to it; see [`super::replica_floor`].
///
/// `Err` only for a failure that makes the whole run meaningless (a listing
/// that fails, a destination that can't be marked or that `floor` protects); a
/// single object's failure is counted in `run` and the pass continues — one unreadable pack must not cost the other ten thousand.
pub async fn sync(
    src: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    dest: &Arc<dyn Backend>,
    selection: Selection,
    concurrency: usize,
    floor: ReplicaFloor,
    run: &mut BackupRun,
) -> Result<()> {
    ensure_same_data_key(src.as_ref(), dest.as_ref()).await?;
    let batch = concurrency.max(1) * 4;
    let heads = heads::read(src, Some(dest), |class| selection.includes(class), batch, run).await?;
    // Before any copy: a run cut half-way may already have carried a deleted
    // repo and its `repo-deleted` entry over, which the mark is for.
    let ceiling = replica_floor::admit(src, cipher, dest.as_ref(), floor).await?;
    let mut broken = Broken::default();

    // The whole bucket, not a list of known prefixes: a prefix nobody
    // taught this module about is exactly the data `Class::Unknown` exists
    // to carry, and it can only be seen by looking everywhere.
    let mut src_keys = KeyPages::new(Arc::clone(src), "");
    let mut dest_keys = KeyPages::new(Arc::clone(dest), "");

    let mut pending: Vec<Work> = Vec::with_capacity(batch);
    let mut src_next = src_keys.next().await?;
    let mut dest_next = dest_keys.next().await?;

    while let Some((src_key, src_size)) = src_next.clone() {
        let dest_size = match &dest_next {
            // Both listings are ascending, so a destination key that sorts
            // before this source key can only be one the source no longer
            // has: skip past it without touching it (see the module doc on
            // deletions) and re-compare.
            Some((dest_key, _)) if dest_key < &src_key => {
                dest_next = dest_keys.next().await?;
                continue;
            }
            Some((dest_key, size)) if dest_key == &src_key => Some(*size),
            _ => None,
        };

        if let Some(work) = plan(&src_key, src_size, dest_size, selection, run) {
            pending.push(work);
            if pending.len() >= batch {
                run_batch(
                    src,
                    cipher,
                    dest,
                    std::mem::take(&mut pending),
                    ceiling,
                    &mut broken,
                    run,
                )
                .await;
            }
        }

        if dest_size.is_some() {
            dest_next = dest_keys.next().await?;
        }
        src_next = src_keys.next().await?;
    }

    if !pending.is_empty() {
        run_batch(src, cipher, dest, pending, ceiling, &mut broken, run).await;
    }

    let lost_blobs = Arc::new(broken.take_package_blobs());
    let at_dest = Destination {
        backend: dest,
        prefix: "",
    };
    heads::write(heads, broken, at_dest, batch, run, |key, sealed| {
        let dest = Arc::clone(dest);
        let cipher = Arc::clone(cipher);
        let lost_blobs = Arc::clone(&lost_blobs);
        async move {
            let outcome = match ensure_blobs_copied(&cipher, &key, &sealed, &lost_blobs) {
                Ok(()) => put_small(dest.as_ref(), &cipher, &key, sealed, true).await,
                Err(e) => Err(e),
            };
            (key, outcome)
        }
    })
    .await?;
    // Without the blobs in the selection, a replica lacks them by choice.
    if selection.includes(Class::Entities) && selection.includes(Class::Lfs) {
        replica_remains::note_versions_without_blobs(src, dest, cipher, concurrency, run).await?;
    }
    if selection.includes(Class::Entities) {
        deletion::release_purged(src.as_ref(), dest, cipher, run).await?;
        replica_remains::drop_ended_redirects(src, dest, cipher, run).await?;
    }
    Ok(())
}

/// # Errors
///
/// The object at `key` is a package version that names one of the `lost` blobs,
/// or that can't be read to tell.
fn ensure_blobs_copied(cipher: &Cipher, key: &str, sealed: &[u8], lost: &HashSet<String>) -> Result<()> {
    if lost.is_empty() || !inventory::is_package_version(key) {
        return Ok(());
    }
    match restore_blobs::blobs_of(cipher, key, sealed)?
        .into_iter()
        .find(|blob| lost.contains(blob))
    {
        Some(blob) => Err(anyhow!(
            "withheld, {blob} failed to copy or was deleted meanwhile; the next run tries again"
        )),
        None => Ok(()),
    }
}

/// One object still to copy.
struct Work {
    key: String,
    size: u64,
    class: Class,
    /// The size of the destination's own copy, `None` when it has none. It
    /// decides whether the small-object path can create the key outright or has
    /// to overwrite.
    dest_size: Option<u64>,
}

/// Decides what to do with one source key, counting the "nothing to do"
/// cases straight into `run`. `None` means the walk has no copy to make.
fn plan(key: &str, size: u64, dest_size: Option<u64>, selection: Selection, run: &mut BackupRun) -> Option<Work> {
    let class = inventory::classify(key);
    if !selection.includes(class) || inventory::names_other_objects(key) {
        return None;
    }
    if class == Class::Unknown {
        run.note_unknown(key);
    }
    // Present, same size, and never rewritten in place -> genuinely already
    // backed up. Every other combination gets re-copied; see the module doc.
    if dest_size == Some(size) && inventory::is_immutable(key) {
        run.count(class, None);
        return None;
    }
    Some(Work {
        key: key.to_string(),
        size,
        class,
        dest_size,
    })
}

async fn run_batch(
    src: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    dest: &Arc<dyn Backend>,
    batch: Vec<Work>,
    ceiling: u32,
    broken: &mut Broken,
    run: &mut BackupRun,
) {
    let concurrent = batch.len();
    let mut results = stream::iter(batch.into_iter().map(|work| {
        let src = Arc::clone(src);
        let cipher = Arc::clone(cipher);
        let dest = Arc::clone(dest);
        async move {
            let outcome = copy_object(src.as_ref(), &cipher, dest.as_ref(), &work, ceiling).await;
            (work, outcome)
        }
    }))
    .buffer_unordered(concurrent)
    .boxed();

    while let Some((work, outcome)) = results.next().await {
        match outcome {
            Ok(Copied::Written(bytes)) => run.count(work.class, Some(bytes)),
            // The destination already had these exact bytes -- reached only
            // on the small-object path, which compares content rather than
            // trusting size.
            Ok(Copied::Unchanged) => run.count(work.class, None),
            Ok(Copied::Vanished) => {
                broken.lost(&work.key);
                run.count(work.class, None);
            }
            Err(e) => {
                broken.lost(&work.key);
                run.count_failure(work.class, &work.key, &without_contents(&e));
            }
        }
    }
}

/// `ceiling` is the highest reader floor the run may leave at `dest`
/// ([`replica_floor::admit`]).
async fn copy_object(
    src: &dyn Backend,
    cipher: &Cipher,
    dest: &dyn Backend,
    work: &Work,
    ceiling: u32,
) -> Result<Copied> {
    // One that can't be read has no floor to keep, and the copy repairs it.
    if work.key == migrations::DATA_VERSION_KEY
        && let Some(at_dest) = replica_floor::held(dest, cipher).await?
    {
        let at_source = migrations::stored_version(src, cipher)
            .await
            .context("reading the source object")?;
        // The source is an older copy of the bucket then: the replica still holds
        // the packs that raised its floor, since nothing is deleted from it.
        if at_dest > at_source.min_reader {
            migrations::restore_data_version(dest, cipher, at_source).await?;
            return Ok(Copied::Written(work.size));
        }
        if at_source.min_reader > ceiling {
            return Err(floor_rose(at_source.min_reader));
        }
    }
    if access::is_token_key(&work.key) {
        return copy_token(src, cipher, dest, work, ceiling).await;
    }
    // The small path reads the destination's copy too, which stays big when the
    // source's is a pack that got truncated.
    if work.size.max(work.dest_size.unwrap_or(0)) <= INLINE_MAX_BYTES {
        return copy_small(src, cipher, dest, work).await;
    }
    copy_streaming(src, cipher, dest, work).await
}

fn floor_rose(floor: u32) -> anyhow::Error {
    anyhow!(
        "withheld, the live bucket's reader floor rose to {floor} during the run and the replica keeps its own; the \
         next run says what to do"
    )
}

/// An access token, whatever its size: the first one made or edited in the form
/// that raises the source's floor may be stored after the run copied that floor.
async fn copy_token(
    src: &dyn Backend,
    cipher: &Cipher,
    dest: &dyn Backend,
    work: &Work,
    ceiling: u32,
) -> Result<Copied> {
    let (bytes, etag) = src.get(&work.key).await.context("reading the source object")?;
    if etag.is_none() {
        return Ok(Copied::Vanished);
    }
    if access::is_sealed_in_new_form(cipher, &work.key, &bytes)? {
        if migrations::TOKEN_READER_FLOOR > ceiling {
            return Err(floor_rose(migrations::TOKEN_READER_FLOOR));
        }
        migrations::raise_reader_floor(dest, cipher, migrations::TOKEN_READER_FLOOR)
            .await
            .context("raising the replica's reader floor")?;
    }
    put_small(dest, cipher, &work.key, bytes, work.dest_size.is_some()).await
}

/// Whether `key` has to open before it is stored; see the module doc. An
/// object of unknown class is exempt, since nothing says that whoever wrote it
/// sealed it.
fn must_open(key: &str) -> bool {
    inventory::classify(key) != Class::Unknown
}

/// Small objects go through memory, which buys an exact byte comparison: a
/// mutable object rewritten to the same value (very common — most config
/// saves change one field, many change none) costs a read on each side and
/// no write at all.
async fn copy_small(src: &dyn Backend, cipher: &Cipher, dest: &dyn Backend, work: &Work) -> Result<Copied> {
    let (bytes, etag) = src.get(&work.key).await.context("reading the source object")?;
    if etag.is_none() {
        // Vanished between the listing and now (a repack, a purge). Not an
        // error: the source no longer has it, so neither does the backup.
        return Ok(Copied::Vanished);
    }
    put_small(dest, cipher, &work.key, bytes, work.dest_size.is_some()).await
}

/// `at_dest` says whether the destination may already hold `key`; `false`
/// spares the read.
async fn put_small(dest: &dyn Backend, cipher: &Cipher, key: &str, bytes: Vec<u8>, at_dest: bool) -> Result<Copied> {
    let dest_etag = if at_dest {
        let (dest_bytes, dest_etag) = dest.get(key).await.context("reading the destination object")?;
        // A missing object reads as empty, like one truncated to nothing.
        if dest_etag.is_some() && dest_bytes == bytes {
            return Ok(Copied::Unchanged);
        }
        dest_etag
    } else {
        None
    };
    if must_open(key) {
        authenticate::bytes(cipher, key, &bytes).await?;
    }
    let written = bytes.len() as u64;
    match dest
        .put_cas(key, bytes, dest_etag.as_deref())
        .await
        .context("writing the destination object")?
    {
        crate::storage::Cas::Ok => Ok(Copied::Written(written)),
        // Something else wrote this key at the destination between the read
        // above and this write. For a replica that's only possible if two
        // backups are running at once, and the other one wrote the same
        // source object -- so the bytes are already right and there's
        // nothing to retry.
        crate::storage::Cas::Conflict => Ok(Copied::Unchanged),
    }
}

/// Big objects (packs, LFS objects, release assets) stream through a scratch
/// file, so a multi-gigabyte pack never lands in memory. No CAS: `put_stream`
/// doesn't offer one, and doesn't need to — reaching here means the size
/// already differs or the object is mutable, both of which want an
/// unconditional overwrite.
async fn copy_streaming(src: &dyn Backend, cipher: &Cipher, dest: &dyn Backend, work: &Work) -> Result<Copied> {
    let tmp = tempfile::Builder::new()
        .prefix(".gitquarry-backup-")
        .tempfile()
        .context("creating a scratch file for the copy")?
        .into_temp_path();
    src.get_stream(&work.key, &tmp)
        .await
        .context("reading the source object")?;
    if must_open(&work.key) {
        authenticate::file(cipher, &work.key, &tmp).await?;
    }
    dest.put_stream(&work.key, &tmp)
        .await
        .context("writing the destination object")?;
    let written = tokio::fs::metadata(&tmp).await.map(|m| m.len()).unwrap_or(work.size);
    Ok(Copied::Written(written))
}

//! Giving back what a deleted version held: the owner's charge for each blob
//! none of its versions uses any more, and the blob itself once no version of
//! any package does.
//!
//! The version records are the only truth about which blobs are used
//! ([`StoredVersions`] reads them), and nothing locks them against a publish,
//! which may be about to reuse the very blob, in this process or in another
//! one on the same bucket. The two sides meet through a mark per blob,
//! `artifacts/quota/reclaiming/<sha256>`:
//!
//! - A reclaim writes the mark, then reads which versions exist, then
//!   deletes, then takes the mark away.
//! - A publish stores its version record, then waits until the blob has no
//!   mark ([`wait_unmarked`]), then puts back the blob and the charge if they
//!   are gone (`domain::package::publish_version`).
//!
//! The bucket's reads are strongly consistent, so if the publish sees no
//! mark, any reclaim still to come reads the record and keeps the blob, and
//! any reclaim already over has left a state the publish can check. If it
//! does see one, it waits for that state.
//!
//! Whenever it isn't certain that nothing uses a blob (a version record that
//! doesn't decrypt, a package entry that is missing, a mark another process
//! holds), the blob and its charge stay. That leaves usage above the truth,
//! never a version without its file.

use crate::storage::cas::Contended;
use crate::storage::{blob, package, quota};
use anyhow::{Result, bail};
use futures::{StreamExt, TryStreamExt};
use gitquarry_wire::artifacts::NamespaceOwner;
use s3db::{Backend, Cas, Cipher, Collection};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::hash::{BuildHasher, RandomState};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;
use tokio::time::Instant;

/// Under `artifacts/quota/`, which backups already copy: a mark restored
/// from one is stale and cleared like any other.
const MARKS: Collection = Collection::new("artifacts/quota/reclaiming");

/// How long a reclaim may act on its marks.
const HOLD: Duration = Duration::from_secs(120);
/// How long a publish waits for a mark: past [`HOLD`], so only a holder that
/// died makes it give up.
const PUBLISH_WAIT: Duration = Duration::from_secs(150);
/// How long a reclaim waits for a mark another process holds before it
/// leaves the blob alone.
const RECLAIM_WAIT: Duration = Duration::from_secs(10);
/// Age at which a mark's holder is taken to have died. Far past [`HOLD`], to
/// leave room for a last request still on its way to the bucket.
const STALE: Duration = Duration::from_secs(600);
const POLL: Duration = Duration::from_millis(100);

const LIST_PAGE: usize = 1000;
const CONCURRENT_READS: usize = 16;

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Mark {
    /// Random, so a holder never takes away the mark of whoever replaced it.
    #[serde(default)]
    holder: u64,
    /// Unix seconds. Wall clock on purpose: unlike a monotonic one it keeps
    /// counting while the machine is suspended, when another process may
    /// have taken the mark over.
    #[serde(default)]
    taken_at: u64,
}

impl Mark {
    fn new() -> Self {
        let taken_at = unix_now();
        Mark {
            holder: RandomState::new().hash_one(taken_at),
            taken_at,
        }
    }

    fn age(&self) -> Duration {
        Duration::from_secs(unix_now().saturating_sub(self.taken_at))
    }

    /// # Errors
    ///
    /// Once [`HOLD`] is over, when a publish may stop honouring the mark.
    fn ensure_held(&self) -> Result<()> {
        if self.age() >= HOLD {
            bail!("the reclaim took longer than its mark lasts");
        }
        Ok(())
    }
}

/// Whether `sha256` is marked, clearing a [`STALE`] mark.
async fn marked(backend: &dyn Backend, cipher: &Cipher, sha256: &str) -> Result<bool> {
    let (Some(mark), Some(etag)) = MARKS.get::<Mark>(backend, cipher, sha256).await? else {
        return Ok(false);
    };
    if mark.age() < STALE {
        return Ok(true);
    }
    Ok(backend.delete_cas(&MARKS.key(sha256)?, &etag).await? == Cas::Conflict)
}

/// Returns once no reclaim is deciding about this blob. Call it only after
/// the version record that uses the blob is stored (see the module doc);
/// before that it proves nothing.
///
/// # Errors
///
/// [`Contended`] if the mark outlives [`PUBLISH_WAIT`], or a storage failure.
pub(crate) async fn wait_unmarked(backend: &dyn Backend, cipher: &Cipher, sha256: &str) -> Result<()> {
    let give_up = Instant::now() + PUBLISH_WAIT;
    while marked(backend, cipher, sha256).await? {
        if Instant::now() >= give_up {
            return Err(Contended.into());
        }
        tokio::time::sleep(POLL).await;
    }
    Ok(())
}

/// `None` when another holder keeps the mark past [`RECLAIM_WAIT`].
async fn take_mark(backend: &dyn Backend, cipher: &Cipher, sha256: &str) -> Result<Option<Mark>> {
    let give_up = Instant::now() + RECLAIM_WAIT;
    loop {
        let mark = Mark::new();
        if MARKS.put(backend, cipher, sha256, &mark, None).await? == Cas::Ok {
            return Ok(Some(mark));
        }
        if marked(backend, cipher, sha256).await? {
            if Instant::now() >= give_up {
                return Ok(None);
            }
            tokio::time::sleep(POLL).await;
        }
    }
}

async fn drop_mark(backend: &dyn Backend, cipher: &Cipher, sha256: &str, mark: &Mark) -> Result<()> {
    if let (Some(stored), Some(etag)) = MARKS.get::<Mark>(backend, cipher, sha256).await?
        && stored.holder == mark.holder
    {
        backend.delete_cas(&MARKS.key(sha256)?, &etag).await?;
    }
    Ok(())
}

struct Stored {
    /// Of the sealed record, as listed.
    size: u64,
    blobs: Vec<String>,
    seen: u64,
}

/// How many publishes of this process took back the record they had just
/// written, which breaks what [`StoredVersions`] relies on.
static WITHDRAWN: AtomicU64 = AtomicU64::new(0);

/// To be called by a publish after it removes its own version record.
pub(crate) fn record_withdrawn() {
    WITHDRAWN.fetch_add(1, Ordering::SeqCst);
}

/// Which blobs each stored version uses, by the key of its record. Every
/// [`Self::refresh`] lists the bucket again and reads only the records it
/// hasn't read before: a record never changes once written, so what was read
/// holds for as long as its key is listed with the same size.
///
/// The exception is a version that was removed and published again between
/// two passes. A delete drops it with [`Self::forget`], and a publish that
/// withdraws its record makes the next pass read everything. Another process
/// doing either isn't noticed, which is why only one artifacts process may
/// run on a bucket (docs/deploy-bluegreen.md, Modules).
#[derive(Default)]
pub(crate) struct StoredVersions {
    records: HashMap<String, Stored>,
    pass: u64,
    withdrawn: u64,
}

impl StoredVersions {
    /// # Errors
    ///
    /// A failed listing, or a record that can't be read or doesn't decrypt:
    /// what it uses is unknown, so nothing may be reclaimed.
    async fn refresh(&mut self, backend: &dyn Backend, cipher: &Cipher) -> Result<()> {
        self.pass += 1;
        // Read before the listing, so one withdrawn during it counts for the
        // next pass.
        let withdrawn = WITHDRAWN.load(Ordering::SeqCst);
        if self.withdrawn != withdrawn {
            self.records.clear();
            self.withdrawn = withdrawn;
        }
        let mut after = None;
        loop {
            let page = backend
                .list_page(package::RECORDS_PREFIX, after.as_deref(), LIST_PAGE)
                .await?;
            let mut unread = Vec::new();
            for (key, size) in page.entries {
                if package::parse_version_key(&key).is_none() {
                    continue;
                }
                match self.records.get_mut(&key) {
                    Some(stored) if stored.size == size => stored.seen = self.pass,
                    _ => unread.push((key, size)),
                }
            }
            let mut read = futures::stream::iter(unread)
                .map(|(key, size)| async move {
                    let blobs = package::version_blobs(backend, cipher, &key).await?;
                    anyhow::Ok((key, size, blobs))
                })
                .buffer_unordered(CONCURRENT_READS);
            while let Some((key, size, blobs)) = read.try_next().await? {
                // `None`: deleted since it was listed.
                if let Some(blobs) = blobs {
                    let seen = self.pass;
                    self.records.insert(key, Stored { size, blobs, seen });
                }
            }
            after = page.next_after;
            if after.is_none() {
                break;
            }
        }
        let pass = self.pass;
        self.records.retain(|_, stored| stored.seen == pass);
        Ok(())
    }

    pub(crate) fn forget(&mut self, format: &str, name: &str, version: &str) -> Result<()> {
        self.records.remove(&package::version_key(format, name, version)?);
        Ok(())
    }

    /// The packages with a version that uses `sha256`, as `(format, name)`.
    fn users(&self, sha256: &str) -> BTreeSet<(&str, &str)> {
        self.records
            .iter()
            .filter(|(_, stored)| stored.blobs.iter().any(|blob| blob == sha256))
            .filter_map(|(key, _)| package::parse_version_key(key))
            .map(|(format, name, _)| (format, name))
            .collect()
    }
}

/// Runs a process's deletes one at a time, and keeps what they have learnt
/// about the stored versions between them. One per process, shared by every
/// delete.
#[derive(Default)]
pub struct Removals(Mutex<StoredVersions>);

impl Removals {
    pub(crate) async fn begin(&self) -> tokio::sync::MutexGuard<'_, StoredVersions> {
        self.0.lock().await
    }
}

/// Reclaims `blobs`, which versions of `owner` that no longer exist used, and
/// returns the bytes given back to its quota. The versions are already gone
/// when this runs, so nothing here is an error to the caller: what couldn't
/// be reclaimed is logged and stays stored and charged.
pub(crate) async fn reclaim(
    backend: &dyn Backend,
    cipher: &Cipher,
    stored: &mut StoredVersions,
    owner: &NamespaceOwner,
    blobs: &BTreeSet<String>,
) -> u64 {
    if blobs.is_empty() {
        return 0;
    }
    // The first pass of a process reads every record there is. It runs before
    // any mark is taken, so the one that counts, under the marks, is short.
    if let Err(err) = stored.refresh(backend, cipher).await {
        kept(&err, blobs.len());
        return 0;
    }
    let mut held = Vec::with_capacity(blobs.len());
    for sha256 in blobs {
        match take_mark(backend, cipher, sha256).await {
            Ok(Some(mark)) => held.push((sha256, mark)),
            Ok(None) => kept(&anyhow::anyhow!("blob {sha256} is marked by another process"), 1),
            Err(err) => kept(&err, 1),
        }
    }
    let mut freed = 0;
    let reclaimed = tokio::time::timeout(HOLD, async {
        stored.refresh(backend, cipher).await?;
        for (sha256, mark) in &held {
            match reclaim_blob(backend, cipher, stored, owner, sha256, mark).await {
                Ok(bytes) => freed += bytes,
                Err(err) => kept(&err, 1),
            }
        }
        anyhow::Ok(())
    })
    .await;
    match reclaimed {
        Ok(Ok(())) => {}
        Ok(Err(err)) => kept(&err, held.len()),
        Err(elapsed) => kept(&elapsed.into(), held.len()),
    }
    for (sha256, mark) in &held {
        if let Err(err) = drop_mark(backend, cipher, sha256, mark).await {
            tracing::warn!(
                target: "gitquarry_artifacts::storage",
                sha256 = %sha256,
                error = %format!("{err:#}"),
                "couldn't take a reclaim mark away; publishes of this blob wait until it is stale"
            );
        }
    }
    freed
}

fn kept(err: &anyhow::Error, blobs: usize) {
    tracing::error!(
        target: "gitquarry_artifacts::storage",
        blobs,
        error = %format!("{err:#}"),
        "couldn't reclaim blobs of a deleted version; they stay stored and charged"
    );
}

/// The blob goes before its charge, so a failure in between leaves the owner
/// charged for a blob that is gone, not a blob nobody pays for.
async fn reclaim_blob(
    backend: &dyn Backend,
    cipher: &Cipher,
    stored: &StoredVersions,
    owner: &NamespaceOwner,
    sha256: &str,
    mark: &Mark,
) -> Result<u64> {
    let users = stored.users(sha256);
    for (format, name) in &users {
        match package::get_package(backend, cipher, format, name).await?.0 {
            Some(meta) if meta.owner.as_ref() == Some(owner) => return Ok(0),
            Some(_) => {}
            None => bail!("{format} package {name} has versions but no entry, so whose they are is unknown"),
        }
    }
    mark.ensure_held()?;
    // A charge without a version is a publish still running, or one that
    // failed: another owner's blob either way.
    if users.is_empty() && !quota::charged_to_others(backend, owner, sha256).await? {
        blob::delete_blob(backend, sha256).await?;
    }
    mark.ensure_held()?;
    quota::refund(backend, cipher, owner, sha256).await
}

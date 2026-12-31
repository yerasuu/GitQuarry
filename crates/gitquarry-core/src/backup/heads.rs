//! The objects of a bucket that name others: a repo's `refs.json` and
//! `packs.json`, which need the packs, a release's metadata, which needs the
//! assets, and a package's version records, which need the blobs
//! ([`inventory::names_other_objects`]).
//!
//! A backup runs while the instance is written to, and a listing sees a
//! repo's packs before its `refs.json`. Copied in that order, a push landing
//! in between puts refs in the backup whose pack isn't there, and every clone
//! of the restored repo fails. Writers store what is named before what names
//! it, so a run does the reverse: [`read`] takes all the heads before
//! anything else is listed, which makes every later listing hold what they
//! name, and [`write`] stores them after everything else.
//!
//! What a head names can also go away before it is copied: a repack replaces a
//! pack, an asset is deleted. When that falls between two pages of the listing,
//! the run sees neither the old object nor the new one. So [`read`] also takes
//! down what sits beside each head (packs and assets, not package blobs, which
//! no directory ties to a version) and [`write`] withholds a head unless the
//! backup holds all of it.
//!
//! A package version deleted during the run takes its blobs and maybe its
//! package with it, and a restore would bring back its record alone, so
//! [`write`] leaves out the ones the source no longer has. One published again
//! under the same name since [`read`] may need blobs the run didn't list, and
//! the record read before it names blobs that may be gone: it is withheld.
//!
//! One whose blob failed to copy is left to the caller ([`Broken`]). The replica
//! withholds it, since it would keep the record for good if the version were
//! deleted before the next run. A snapshot keeps it: its restore looks for the
//! blobs elsewhere and names the ones it doesn't find.
//!
//! In between they wait, still sealed, in an unlinked scratch file: a run's
//! memory must not grow with the number of repos.

use crate::backup::inventory::{self, Class};
use crate::backup::pager::KeyPages;
use crate::backup::report::BackupRun;
use crate::backup::restore_blobs;
use crate::storage::remote::MANIFEST_SUFFIX;
use crate::storage::{Backend, cas_retry_backoff};
use anyhow::{Context, Result, anyhow, bail};
use futures::stream::{self, StreamExt};
use gitquarry_wire::without_contents;
use std::collections::HashSet;
use std::future::Future;
use std::io::SeekFrom;
use std::sync::Arc;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader, BufWriter};

/// Everything [`inventory::names_other_objects`] accepts is under these.
const PREFIXES: [&str; 2] = ["repos/", "artifacts/pkg/"];

/// What copying one object came to.
pub(crate) enum Copied {
    Written(u64),
    /// The destination already held it.
    Unchanged,
    /// Deleted at the source since it was listed.
    Vanished,
}

/// What didn't make it into the backup, for the heads that need it.
#[derive(Default)]
pub(crate) struct Broken {
    /// Directories ([`inventory::named_dir`]) lacking a pack or an asset, whose
    /// heads [`write`] withholds.
    dirs: HashSet<String>,
    package_blobs: HashSet<String>,
}

impl Broken {
    /// Notes that `key` isn't in the backup; anything but a pack, an asset or a
    /// package blob is ignored. One that vanished counts, since a repack
    /// replaces a pack with one this run may not have listed.
    pub(crate) fn lost(&mut self, key: &str) {
        if restore_blobs::is_blob(key) {
            self.package_blobs.insert(key.to_string());
        } else if let Some((parent, _name)) = key.rsplit_once('/')
            && (parent.ends_with("/objects/pack") || parent.ends_with("/assets"))
        {
            self.dirs.insert(format!("{parent}/"));
        }
    }

    /// The keys of the package blobs noted. [`write`] doesn't look at them: only
    /// the version record tells which it needs, and it is sealed.
    pub(crate) fn take_package_blobs(&mut self) -> HashSet<String> {
        std::mem::take(&mut self.package_blobs)
    }

    fn withholds(&self, key: &str) -> bool {
        inventory::named_dir(key).is_some_and(|dir| self.dirs.contains(&dir))
    }
}

/// One head as [`read`] found it.
struct Head {
    sealed: Vec<u8>,
    /// Every key in its [`inventory::named_dir`], so at least all it names.
    beside: Vec<String>,
}

/// How often [`read_changed`] reads a head that is rewritten under it.
const READ_ATTEMPTS: u32 = 5;

/// The heads [`read`] took, in listing order.
pub(crate) struct Heads {
    src: Arc<dyn Backend>,
    spool: BufReader<File>,
    left: u64,
}

/// Reads the heads of the `selected` classes at `src`, `concurrency` at a
/// time. With a `replica`, one that is already there byte for byte is counted
/// as skipped and not kept. That is safe even though its packs aren't checked:
/// it was in place before this run listed anything, so the run copies them.
///
/// # Errors
///
/// A failed listing or scratch file. An object that can't be read is counted
/// in `run` instead, and the backup keeps whatever copy it had.
pub(crate) async fn read(
    src: &Arc<dyn Backend>,
    replica: Option<&Arc<dyn Backend>>,
    selected: impl Fn(Class) -> bool,
    concurrency: usize,
    run: &mut BackupRun,
) -> Result<Heads> {
    let mut spool = BufWriter::new(File::from_std(
        tempfile::tempfile().context("creating the scratch file for refs")?,
    ));
    let mut left = 0;
    for prefix in PREFIXES {
        let mut keys = KeyPages::new(Arc::clone(src), prefix);
        loop {
            let mut batch = Vec::with_capacity(concurrency);
            while batch.len() < concurrency {
                let Some((key, _size)) = keys.next().await? else { break };
                if inventory::names_other_objects(&key) && selected(inventory::classify(&key)) {
                    batch.push(key);
                }
            }
            if batch.is_empty() {
                break;
            }
            let mut reads = stream::iter(batch.into_iter().map(|key| {
                let src = Arc::clone(src);
                let replica = replica.map(Arc::clone);
                async move {
                    let changed = read_changed(&src, replica.as_deref(), &key).await;
                    (key, changed)
                }
            }))
            .buffered(concurrency)
            .boxed();
            while let Some((key, changed)) = reads.next().await {
                let class = inventory::classify(&key);
                match changed {
                    Ok(Some(Head { sealed, beside })) => {
                        append(&mut spool, key.as_bytes()).await?;
                        append(&mut spool, &sealed).await?;
                        append_len(&mut spool, beside.len()).await?;
                        for named in &beside {
                            append(&mut spool, named.as_bytes()).await?;
                        }
                        left += 1;
                    }
                    Ok(None) => run.count(class, None),
                    Err(e) => run.count_failure(class, &key, &without_contents(&e)),
                }
            }
        }
    }
    spool.flush().await.context("writing the scratch file for refs")?;
    let mut spool = spool.into_inner();
    spool
        .seek(SeekFrom::Start(0))
        .await
        .context("rewinding the scratch file for refs")?;
    Ok(Heads {
        src: Arc::clone(src),
        spool: BufReader::new(spool),
        left,
    })
}

/// `None` when there is nothing to back up: the object is gone, or `replica`
/// already holds these bytes.
///
/// What is beside a head is listed while the head stands: it reads the same
/// after the listing as before. Writers remove an object only once no head
/// needs it, but a repack leaves the head as it is from before it stores its
/// packs until it has deleted the old ones, and a listing in pages can miss
/// both. So a second listing has to hold all of the first, as in
/// `storage::remote`'s `settled_packs`: a pack that went before the first got
/// to it was replaced by then, and the second has the replacement.
async fn read_changed(src: &Arc<dyn Backend>, replica: Option<&dyn Backend>, key: &str) -> Result<Option<Head>> {
    let (mut sealed, etag) = src.get(key).await.context("reading the source object")?;
    if etag.is_none() {
        return Ok(None);
    }
    if let Some(replica) = replica {
        let (held, held_etag) = replica.get(key).await.context("reading the destination object")?;
        // A missing object reads as empty, like one truncated to nothing.
        if held_etag.is_some() && held == sealed {
            return Ok(None);
        }
    }
    let Some(dir) = inventory::named_dir(key) else {
        return Ok(Some(Head {
            sealed,
            beside: Vec::new(),
        }));
    };
    for attempt in 1..=READ_ATTEMPTS {
        let earlier = list_beside(src, &dir).await?;
        let beside = list_beside(src, &dir).await?;
        let (current, etag) = src.get(key).await.context("reading the source object again")?;
        if etag.is_none() {
            return Ok(None);
        }
        // Both in key order.
        let is_settled = earlier.iter().all(|named| beside.binary_search(named).is_ok());
        if current == sealed && is_settled {
            return Ok(Some(Head { sealed, beside }));
        }
        sealed = current;
        cas_retry_backoff(attempt).await;
    }
    bail!("it kept changing while it was being read; the next run tries again")
}

/// The keys directly in `dir`, in order.
async fn list_beside(src: &Arc<dyn Backend>, dir: &str) -> Result<Vec<String>> {
    let mut beside = Vec::new();
    let mut keys = KeyPages::new(Arc::clone(src), dir);
    while let Some((named, _size)) = keys.next().await? {
        // A tag may contain `/`, so the assets of `v1` can share their
        // directory with the whole release of a tag like `v1/assets/x`.
        if named.strip_prefix(dir).is_some_and(|name| !name.contains('/')) {
            beside.push(named);
        }
    }
    Ok(beside)
}

/// Where a run stores what it copies: each object of the source at its own key
/// behind `prefix`.
pub(crate) struct Destination<'a> {
    pub(crate) backend: &'a Arc<dyn Backend>,
    pub(crate) prefix: &'a str,
}

impl Destination<'_> {
    /// One of `keys`, all in the same directory, that isn't stored here.
    async fn lacks(&self, keys: Vec<String>) -> Result<Option<String>> {
        let Some((dir, _name)) = keys.first().and_then(|key| key.rsplit_once('/')) else {
            return Ok(None);
        };
        let mut pages = KeyPages::new(Arc::clone(self.backend), &format!("{}{dir}/", self.prefix));
        let mut lacking: HashSet<String> = keys.into_iter().collect();
        while !lacking.is_empty()
            && let Some((stored, _size)) = pages.next().await?
        {
            if let Some(key) = stored.strip_prefix(self.prefix) {
                lacking.remove(key);
            }
        }
        Ok(lacking.into_iter().next())
    }
}

/// Whether `src` still holds `sealed` at `key`, if that is a package version:
/// `false` when it was deleted. Every publish seals its record anew, so equal
/// bytes mean that nobody deleted this one, nor its blobs.
///
/// # Errors
///
/// It was replaced since, or can't be read.
async fn still_published(src: &dyn Backend, key: &str, sealed: &[u8]) -> Result<bool> {
    if !inventory::is_package_version(key) {
        return Ok(true);
    }
    let (current, etag) = src
        .get(key)
        .await
        .context("checking that the version is still published")?;
    if etag.is_none() {
        return Ok(false);
    }
    if current != sealed {
        bail!("withheld, the version was deleted and published again meanwhile; the next run tries again");
    }
    Ok(true)
}

/// Stores `heads` through `copy`, `concurrency` at a time, a repo's
/// `packs.json` before its `refs.json` (decision #588). One whose packs or
/// assets are in `broken`, or aren't all at `dest`, is withheld and counted as
/// a failure, so the backup keeps its previous one, whose packs or assets it
/// has. Call it only once everything else is copied. Returns how many objects
/// and bytes were written.
///
/// # Errors
///
/// The scratch file can't be read back. A failed `copy` is counted in `run`.
pub(crate) async fn write<F, Fut>(
    mut heads: Heads,
    mut broken: Broken,
    dest: Destination<'_>,
    concurrency: usize,
    run: &mut BackupRun,
    copy: F,
) -> Result<(u64, u64)>
where
    F: Fn(String, Vec<u8>) -> Fut + Sync,
    Fut: Future<Output = (String, Result<Copied>)> + Send,
{
    let (mut objects, mut bytes) = (0, 0);
    while heads.left > 0 {
        let mut refs = Vec::with_capacity(concurrency);
        let mut others = Vec::with_capacity(concurrency);
        while heads.left > 0 && refs.len() + others.len() < concurrency {
            let (key, head) = heads.next().await?;
            let is_refs = key.ends_with(MANIFEST_SUFFIX) && inventory::named_dir(&key).is_some();
            if is_refs { &mut refs } else { &mut others }.push((key, head));
        }
        for stage in [others, refs] {
            let mut copies = Vec::with_capacity(stage.len());
            for (key, Head { sealed, beside }) in stage {
                if broken.withholds(&key) {
                    run.count_failure(
                        inventory::classify(&key),
                        &key,
                        "withheld, a pack, asset or catalog it needs failed to copy, or was replaced or deleted \
                         meanwhile; the next run tries again",
                    );
                    continue;
                }
                let (src, dest, copy) = (heads.src.as_ref(), &dest, &copy);
                copies.push(async move {
                    match still_published(src, &key, &sealed).await {
                        Ok(true) => {}
                        Ok(false) => return (key, Ok(Copied::Vanished)),
                        Err(e) => return (key, Err(e)),
                    }
                    match dest.lacks(beside).await {
                        Ok(None) => copy(key, sealed).await,
                        Ok(Some(named)) => {
                            let withheld = anyhow!(
                                "withheld, {named} was replaced or deleted before it was copied; the next run tries \
                                 again"
                            );
                            (key, Err(withheld))
                        }
                        Err(e) => (key, Err(e.context("checking that the backup holds what it names"))),
                    }
                });
            }
            let mut copies = stream::iter(copies).buffer_unordered(concurrency).boxed();
            while let Some((key, outcome)) = copies.next().await {
                let class = inventory::classify(&key);
                match outcome {
                    Ok(Copied::Written(written)) => {
                        objects += 1;
                        bytes += written;
                        run.count(class, Some(written));
                    }
                    Ok(Copied::Unchanged | Copied::Vanished) => run.count(class, None),
                    Err(e) => {
                        // A repo whose catalog wasn't stored keeps its old refs too.
                        if let Some(dir) = inventory::named_dir(&key) {
                            broken.dirs.insert(dir);
                        }
                        run.count_failure(class, &key, &without_contents(&e));
                    }
                }
            }
        }
    }
    Ok((objects, bytes))
}

impl Heads {
    async fn next(&mut self) -> Result<(String, Head)> {
        self.left -= 1;
        let key = self.key().await?;
        let sealed = self.chunk().await?;
        let count = self.count().await?;
        let mut beside = Vec::with_capacity(count);
        for _ in 0..count {
            beside.push(self.key().await?);
        }
        Ok((key, Head { sealed, beside }))
    }

    async fn key(&mut self) -> Result<String> {
        String::from_utf8(self.chunk().await?).context("reading a key back from the scratch file")
    }

    async fn count(&mut self) -> Result<usize> {
        let count = self.spool.read_u64().await.context("reading the scratch file")?;
        usize::try_from(count).context("reading the scratch file")
    }

    async fn chunk(&mut self) -> Result<Vec<u8>> {
        let mut chunk = vec![0; self.count().await?];
        self.spool
            .read_exact(&mut chunk)
            .await
            .context("reading the scratch file")?;
        Ok(chunk)
    }
}

async fn append_len(spool: &mut BufWriter<File>, len: usize) -> Result<()> {
    spool
        .write_u64(len as u64)
        .await
        .context("writing the scratch file for refs")
}

async fn append(spool: &mut BufWriter<File>, chunk: &[u8]) -> Result<()> {
    append_len(spool, chunk.len()).await?;
    spool
        .write_all(chunk)
        .await
        .context("writing the scratch file for refs")
}

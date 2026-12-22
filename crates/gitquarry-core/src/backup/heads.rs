//! The objects of a bucket that name others: a repo's `refs.json` and
//! `packs.json`, which need the packs, and a package's version records, which
//! need the blobs ([`inventory::names_other_objects`]).
//!
//! A backup runs while the instance is written to, and a listing sees a
//! repo's packs before its `refs.json`. Copied in that order, a push landing
//! in between puts refs in the backup whose pack isn't there, and every clone
//! of the restored repo fails. Writers store what is named before what names
//! it, so a run does the reverse: [`read`] takes all the heads before
//! anything else is listed, which makes every later listing hold what they
//! name, and [`write`] stores them after everything else.
//!
//! In between they wait, still sealed, in an unlinked scratch file: a run's
//! memory must not grow with the number of repos.

use crate::backup::inventory::{self, Class};
use crate::backup::pager::KeyPages;
use crate::backup::report::BackupRun;
use crate::storage::Backend;
use crate::storage::remote::MANIFEST_SUFFIX;
use anyhow::{Context, Result};
use futures::stream::{self, StreamExt};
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

/// Repos (by uid) with a pack that didn't make it into the backup, whose
/// heads [`write`] withholds.
#[derive(Default)]
pub(crate) struct BrokenRepos(HashSet<String>);

impl BrokenRepos {
    /// Notes that `key` isn't in the backup; only a pack makes its repo
    /// broken. A pack that vanished counts, since a repack replaces it with
    /// one this run may not have listed.
    pub(crate) fn lost(&mut self, key: &str) {
        if let Some((uid, tail)) = split_repo_key(key)
            && tail.starts_with("objects/pack/")
        {
            self.0.insert(uid.to_string());
        }
    }

    fn withholds(&self, key: &str) -> bool {
        split_repo_key(key).is_some_and(|(uid, _)| self.0.contains(uid))
    }
}

fn split_repo_key(key: &str) -> Option<(&str, &str)> {
    key.strip_prefix("repos/")?.split_once('/')
}

/// The heads [`read`] took, in listing order.
pub(crate) struct Heads {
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
                    let changed = read_changed(src.as_ref(), replica.as_deref(), &key).await;
                    (key, changed)
                }
            }))
            .buffered(concurrency)
            .boxed();
            while let Some((key, changed)) = reads.next().await {
                let class = inventory::classify(&key);
                match changed {
                    Ok(Some(sealed)) => {
                        append(&mut spool, key.as_bytes()).await?;
                        append(&mut spool, &sealed).await?;
                        left += 1;
                    }
                    Ok(None) => run.count(class, None),
                    Err(e) => run.count_failure(class, &key, &format!("{e:#}")),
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
        spool: BufReader::new(spool),
        left,
    })
}

/// `None` when there is nothing to back up: the object is gone, or `replica`
/// already holds these bytes.
async fn read_changed(src: &dyn Backend, replica: Option<&dyn Backend>, key: &str) -> Result<Option<Vec<u8>>> {
    let (sealed, etag) = src.get(key).await.context("reading the source object")?;
    if etag.is_none() {
        return Ok(None);
    }
    if let Some(replica) = replica {
        let (held, _) = replica.get(key).await.context("reading the destination object")?;
        if held == sealed {
            return Ok(None);
        }
    }
    Ok(Some(sealed))
}

/// Stores `heads` through `copy`, `concurrency` at a time, a repo's
/// `packs.json` before its `refs.json` (decision #588). Those of a repo in
/// `broken` are withheld and counted as failures, so the backup keeps its
/// previous ones, whose packs it has. Call it only once everything else is
/// copied. Returns how many objects and bytes were written.
///
/// # Errors
///
/// The scratch file can't be read back. A failed `copy` is counted in `run`.
pub(crate) async fn write<F, Fut>(
    mut heads: Heads,
    mut broken: BrokenRepos,
    concurrency: usize,
    run: &mut BackupRun,
    copy: F,
) -> Result<(u64, u64)>
where
    F: Fn(String, Vec<u8>) -> Fut,
    Fut: Future<Output = (String, Result<Copied>)> + Send,
{
    let (mut objects, mut bytes) = (0, 0);
    while heads.left > 0 {
        let mut refs = Vec::with_capacity(concurrency);
        let mut others = Vec::with_capacity(concurrency);
        while heads.left > 0 && refs.len() + others.len() < concurrency {
            let (key, sealed) = heads.next().await?;
            let is_refs = split_repo_key(&key).is_some_and(|(_, tail)| tail == MANIFEST_SUFFIX);
            if is_refs { &mut refs } else { &mut others }.push((key, sealed));
        }
        for stage in [others, refs] {
            let mut copies = Vec::with_capacity(stage.len());
            for (key, sealed) in stage {
                if broken.withholds(&key) {
                    run.count_failure(
                        inventory::classify(&key),
                        &key,
                        "withheld, a pack or the catalog of this repo failed to copy, or a repack replaced the pack \
                         meanwhile; the next run tries again",
                    );
                } else {
                    copies.push(copy(key, sealed));
                }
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
                        if let Some((uid, _)) = split_repo_key(&key) {
                            broken.0.insert(uid.to_string());
                        }
                        run.count_failure(class, &key, &format!("{e:#}"));
                    }
                }
            }
        }
    }
    Ok((objects, bytes))
}

impl Heads {
    async fn next(&mut self) -> Result<(String, Vec<u8>)> {
        self.left -= 1;
        let key = String::from_utf8(self.chunk().await?).context("reading a key back from the scratch file")?;
        Ok((key, self.chunk().await?))
    }

    async fn chunk(&mut self) -> Result<Vec<u8>> {
        let len = self.spool.read_u64().await.context("reading the scratch file")?;
        let mut chunk = vec![0; usize::try_from(len).context("reading the scratch file")?];
        self.spool
            .read_exact(&mut chunk)
            .await
            .context("reading the scratch file")?;
        Ok(chunk)
    }
}

async fn append(spool: &mut BufWriter<File>, chunk: &[u8]) -> Result<()> {
    spool
        .write_u64(chunk.len() as u64)
        .await
        .context("writing the scratch file for refs")?;
    spool
        .write_all(chunk)
        .await
        .context("writing the scratch file for refs")
}

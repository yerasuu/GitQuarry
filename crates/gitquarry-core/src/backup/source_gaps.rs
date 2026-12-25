//! The package versions still published at the source that name a file it has
//! lost. The copy pass only sees what is listed, so a missing blob is nothing to
//! it, and a version the destination already holds isn't opened again.

use crate::backup::inventory;
use crate::backup::pager::KeyPages;
use crate::backup::replica_remains::{PACKAGES_PREFIX, blobs_named, lacking_blobs};
use crate::backup::report::BackupRun;
use crate::backup::restore_blobs::{self, BLOBS_PREFIX};
use crate::crypto::Cipher;
use crate::storage::Backend;
use anyhow::{Context, Result};
use futures::stream::{self, Stream, StreamExt, TryStreamExt};
use gitquarry_wire::without_contents;
use std::collections::BTreeSet;
use std::sync::Arc;

/// How many named blobs are held in memory against one listing of the stored
/// ones. Asking for each blob apart would cost a request per file every run.
const NAMED_AT_ONCE: usize = 50_000;

/// Notes in `run` each package version published at `src` that names a blob
/// `src` lacks, with how many of those `replica` holds, if there is one.
/// Changes nothing in either bucket.
///
/// Not failures: what the source does hold was copied, and no retry finds the
/// blob. A version that can't be read is noted too, and only the copy decides
/// whether that fails the run.
///
/// # Errors
///
/// `src` can't be listed.
pub(super) async fn note_versions_without_blobs(
    src: &Arc<dyn Backend>,
    replica: Option<&Arc<dyn Backend>>,
    cipher: &Cipher,
    concurrency: usize,
    run: &mut BackupRun,
) -> Result<()> {
    let concurrency = concurrency.max(1);
    let mut records = std::pin::pin!(
        package_versions(src)
            .map_ok(|key| async move {
                let blobs = blobs_named(src.as_ref(), cipher, &key).await;
                Ok::<_, anyhow::Error>((key, blobs))
            })
            .try_buffered(concurrency)
    );
    loop {
        let mut named = Vec::new();
        while named.len() < NAMED_AT_ONCE
            && let Some((key, blobs)) = records.try_next().await?
        {
            match blobs {
                Ok(blobs) => named.extend(blobs.into_iter().map(|blob| (blob, key.clone()))),
                Err(e) => run.note_broken_version(&key, &format!("can't be read: {}", without_contents(&e))),
            }
        }
        if named.is_empty() {
            return Ok(());
        }
        let mut gaps = stream::iter(naming_unlisted(src, named).await?)
            .map(|key| async move {
                let gap = confirm(src.as_ref(), replica.map(Arc::as_ref), cipher, &key).await;
                (key, gap)
            })
            .buffered(concurrency)
            .boxed();
        while let Some((key, gap)) = gaps.next().await {
            match gap {
                Ok(Some(gap)) => run.note_broken_version(&key, &gap),
                Ok(None) => {}
                Err(e) => run.note_broken_version(&key, &format!("can't be read: {}", without_contents(&e))),
            }
        }
    }
}

/// What the version at `key` lacks, looked at again: a version published or
/// deleted while the listings were read may only have seemed to lack it. `None`
/// when it lacks nothing or isn't published any more.
async fn confirm(
    src: &dyn Backend,
    replica: Option<&dyn Backend>,
    cipher: &Cipher,
    key: &str,
) -> Result<Option<String>> {
    let lacking = lacking_blobs(src, cipher, key).await?;
    let Some(first) = lacking.first() else {
        return Ok(None);
    };
    // A delete removes the record first and its blobs after.
    let (_, etag) = src
        .get(key)
        .await
        .context("checking that the version is still published")?;
    if etag.is_none() {
        return Ok(None);
    }
    let mut gap = format!("lacks {} file(s), the first {first}", lacking.len());
    if let Some(replica) = replica {
        let mut held = 0;
        for blob in &lacking {
            held += usize::from(restore_blobs::stored(replica, blob).await?);
        }
        gap.push_str(&format!("; the replica holds {held} of them"));
    }
    Ok(Some(gap))
}

/// Of `named`, pairs of a blob and the version that names it, the versions whose
/// blob isn't in the listing of `src`.
async fn naming_unlisted(src: &Arc<dyn Backend>, mut named: Vec<(String, String)>) -> Result<BTreeSet<String>> {
    named.sort_unstable();
    let mut stored = KeyPages::new(Arc::clone(src), &format!("{BLOBS_PREFIX}/"));
    let mut next = stored.next().await?;
    let mut versions = BTreeSet::new();
    for (blob, version) in named {
        while next.as_ref().is_some_and(|(key, _size)| *key < blob) {
            next = stored.next().await?;
        }
        if next.as_ref().is_none_or(|(key, _size)| *key != blob) {
            versions.insert(version);
        }
    }
    Ok(versions)
}

/// The keys of the version records at `src`, in listing order.
pub(super) fn package_versions(src: &Arc<dyn Backend>) -> impl Stream<Item = Result<String>> + use<> {
    stream::try_unfold(KeyPages::new(Arc::clone(src), PACKAGES_PREFIX), |mut keys| async move {
        while let Some((key, _size)) = keys.next().await? {
            if inventory::is_package_version(&key) {
                return Ok(Some((key, keys)));
            }
        }
        Ok(None)
    })
}

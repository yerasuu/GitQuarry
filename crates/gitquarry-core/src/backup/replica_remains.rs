//! What the replica still holds and the source no longer does, where keeping it
//! as it is misleads: nothing else in a run looks at those objects, since the
//! copy pass walks the source.

use crate::backup::inventory::{self, Class};
use crate::backup::pager::KeyPages;
use crate::backup::report::BackupRun;
use crate::backup::restore_blobs;
use crate::crypto::Cipher;
use crate::domain::repo_redirect;
use crate::storage::uncached::Uncached;
use crate::storage::{Backend, Cas, is_stored, settings};
use anyhow::{Context, Result};
use futures::stream::{self, Stream, TryStreamExt};
use gitquarry_wire::without_contents;
use std::sync::Arc;
use tracing::info;

/// Where `gitquarry-artifacts` keeps its records; [`inventory::is_package_version`]
/// picks the versions.
pub(super) const PACKAGES_PREFIX: &str = "artifacts/pkg/";

/// Notes in `run` each package version that only the replica holds and that
/// names a blob the replica lacks. A run before versions were withheld for that
/// ([`super::replica`]) could store one, and once it is deleted at the source no
/// later run copies its blob.
///
/// Not a failure: no retry finds the blob, and a run that ends as partial for
/// good would never reach the retention that removes such a record. One that
/// can't be read is a failure.
///
/// # Errors
///
/// Either bucket can't be listed.
pub(super) async fn note_versions_without_blobs(
    src: &Arc<dyn Backend>,
    dest: &Arc<dyn Backend>,
    cipher: &Cipher,
    concurrency: usize,
    run: &mut BackupRun,
) -> Result<()> {
    let mut checks = std::pin::pin!(
        only_at_backup(src, dest, "", PACKAGES_PREFIX)
            .try_filter(|key| std::future::ready(inventory::is_package_version(key)))
            .map_ok(|key| async move {
                let lacking = lacking_blobs(dest.as_ref(), cipher, &key).await;
                Ok::<_, anyhow::Error>((key, lacking))
            })
            .try_buffered(concurrency.max(1))
    );
    while let Some((key, lacking)) = checks.try_next().await? {
        match lacking {
            Ok(blobs) => {
                if let Some(first) = blobs.first() {
                    run.note_incomplete_version(&key, first, blobs.len());
                }
            }
            Err(e) => run.count_failure(
                Class::Entities,
                &key,
                &format!("the replica's copy: {}", without_contents(&e)),
            ),
        }
    }
    Ok(())
}

/// The keys of the blobs that the version at `key` names; none if it is gone.
pub(super) async fn blobs_named(backend: &dyn Backend, cipher: &Cipher, key: &str) -> Result<Vec<String>> {
    let (sealed, etag) = backend.get(key).await.context("reading it")?;
    if etag.is_none() {
        return Ok(Vec::new());
    }
    restore_blobs::blobs_of(cipher, key, &sealed)
}

/// Those of [`blobs_named`] that `backend` doesn't hold.
pub(super) async fn lacking_blobs(backend: &dyn Backend, cipher: &Cipher, key: &str) -> Result<Vec<String>> {
    let mut lacking = Vec::new();
    for blob in blobs_named(backend, cipher, key).await? {
        if !restore_blobs::stored(backend, &blob).await? {
            lacking.push(blob);
        }
    }
    Ok(lacking)
}

/// Takes off the replica each redirect from a repo's former name that the source
/// has dropped and whose name something else holds there now: taking a name ends
/// its redirect for good. Kept, it would lead to the repo again once the name is
/// free, from the replica or after a restore.
///
/// One that the source dropped without its name being taken now stays. The repo
/// may have been purged, and then a restore needs it. A failure is counted in
/// `run`.
///
/// # Errors
///
/// Either bucket can't be listed.
pub(super) async fn drop_ended_redirects(
    src: &Arc<dyn Backend>,
    dest: &Arc<dyn Backend>,
    cipher: &Cipher,
    run: &mut BackupRun,
) -> Result<()> {
    let prefix = settings::repo_redirect_prefix();
    // Another process may have just taken or freed one of the names.
    let live = Uncached(Arc::clone(src));
    let mut keys = std::pin::pin!(only_at_backup(src, dest, "", &prefix));
    while let Some(key) = keys.try_next().await? {
        let Some(former) = key.strip_prefix(&prefix).and_then(settings::indexed_repo_name) else {
            continue;
        };
        match drop_if_ended(&live, dest.as_ref(), cipher, &key, &former).await {
            Ok(false) => {}
            Ok(true) => info!(
                former,
                "redirect taken off the replica: its name was taken at the source"
            ),
            Err(e) => run.count_failure(inventory::classify(&key), &key, &without_contents(&e)),
        }
    }
    Ok(())
}

async fn drop_if_ended(src: &Uncached, dest: &dyn Backend, cipher: &Cipher, key: &str, former: &str) -> Result<bool> {
    let Some((uid, etag)) = settings::repo_redirect_entry(dest, cipher, former)
        .await
        .context("reading the replica's copy")?
    else {
        return Ok(false);
    };
    if !repo_redirect::is_taken(src, cipher, former, &uid)
        .await
        .context("looking for who has the name at the source")?
    {
        return Ok(false);
    }
    // After the check above: a holder that has moved away since left a redirect
    // of its own before it let go of the name.
    if is_stored(src, key).await.context("looking for the source object")? {
        return Ok(false);
    }
    Ok(settings::delete_repo_redirect_at(dest, former, &etag)
        .await
        .context("deleting the replica's copy")?
        == Cas::Ok)
}

/// The keys under `prefix` that `src` doesn't hold and `dest` does, behind `base`:
/// nothing for the replica, a snapshot's own directory with its trailing `/`.
pub(super) fn only_at_backup(
    src: &Arc<dyn Backend>,
    dest: &Arc<dyn Backend>,
    base: &str,
    prefix: &str,
) -> impl Stream<Item = Result<String>> + use<> {
    let src_keys = KeyPages::new(Arc::clone(src), prefix);
    let dest_keys = KeyPages::new(Arc::clone(dest), &format!("{base}{prefix}"));
    let base_len = base.len();
    stream::try_unfold(
        (src_keys, dest_keys, None::<String>),
        move |(mut src_keys, mut dest_keys, mut src_next)| async move {
            while let Some((mut key, _size)) = dest_keys.next().await? {
                key.drain(..base_len);
                while src_next.as_ref().is_none_or(|src_key| *src_key < key) {
                    let Some((src_key, _size)) = src_keys.next().await? else {
                        src_next = None;
                        break;
                    };
                    src_next = Some(src_key);
                }
                if src_next.as_ref() != Some(&key) {
                    return Ok(Some((key, (src_keys, dest_keys, src_next))));
                }
            }
            Ok(None)
        },
    )
}

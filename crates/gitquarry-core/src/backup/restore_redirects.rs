//! The former names of a repo restored by [`super::restore_repo`]. A purge
//! deletes the redirects from them (`domain::repo_redirect`), and nothing else
//! records what a repo used to be called.

use crate::backup::pager::KeyPages;
use crate::backup::replica::DEFAULT_CONCURRENCY;
use crate::crypto::Cipher;
use crate::domain::repo_redirect;
use crate::storage::uid::Uid;
use crate::storage::{Backend, Cas, settings};
use anyhow::{Context, Result};
use futures::stream::{self, StreamExt};
use gitquarry_wire::without_contents;
use std::sync::Arc;

/// Where a restore takes the redirects from.
pub(super) struct Held<'a> {
    pub(super) backup: &'a Arc<dyn Backend>,
    /// Where the snapshot's copies hang, with the trailing `/`; empty for the
    /// replica's own.
    pub(super) prefix: &'a str,
    pub(super) cipher: &'a Cipher,
}

#[derive(Default)]
pub(super) struct Redirects {
    /// The former names that lead to the repo again, or would under a dry run.
    pub(super) restored: Vec<String>,
    /// One line per redirect that couldn't be read, or written.
    pub(super) failures: Vec<String>,
}

/// Writes back each redirect to `uid` that the backup holds, except the one from
/// `full_name`, the repo's own name now. A former name that another repo or a
/// group has taken, or that has a redirect in `live` already, whatever that one
/// holds, is left as it is.
pub(super) async fn bring_back(
    held: &Held<'_>,
    live: &dyn Backend,
    uid: &Uid,
    full_name: &str,
    dry_run: bool,
) -> Redirects {
    let mut redirects = Redirects::default();
    let formers = match former_names(held, uid, &mut redirects.failures).await {
        Ok(formers) => formers,
        Err(e) => {
            redirects
                .failures
                .push(format!("the backup's redirects: {}", without_contents(&e)));
            return redirects;
        }
    };
    for former in formers.into_iter().filter(|former| former != full_name) {
        match bring_one_back(live, held.cipher, &former, uid, dry_run).await {
            Ok(true) => redirects.restored.push(former),
            Ok(false) => {}
            Err(e) => redirects.failures.push(format!("{former}: {}", without_contents(&e))),
        }
    }
    redirects
}

/// Reads every redirect of the backup, because they are keyed by the former
/// name only. One that can't be read may be any repo's, so it goes to
/// `failures`.
async fn former_names(held: &Held<'_>, uid: &Uid, failures: &mut Vec<String>) -> Result<Vec<String>> {
    let prefix = format!("{}{}", held.prefix, settings::repo_redirect_prefix());
    let mut entries = Vec::new();
    let mut keys = KeyPages::new(Arc::clone(held.backup), &prefix);
    while let Some((key, _size)) = keys.next().await.context("listing them")? {
        if let Some(former) = key.strip_prefix(&prefix).and_then(settings::indexed_repo_name) {
            entries.push((key, former));
        }
    }
    let mut reads = stream::iter(entries)
        .map(|(key, former)| async move {
            let to = settings::repo_redirect_at(held.backup.as_ref(), held.cipher, &key).await;
            (key, former, to)
        })
        .buffered(DEFAULT_CONCURRENCY);
    let mut formers = Vec::new();
    while let Some((key, former, to)) = reads.next().await {
        match to {
            Ok(to) if to.as_ref() == Some(uid) => formers.push(former),
            Ok(_) => {}
            Err(e) => failures.push(format!("{key}: {}", without_contents(&e))),
        }
    }
    Ok(formers)
}

/// `false` when the name isn't the repo's to redirect any more, or already does.
async fn bring_one_back(live: &dyn Backend, cipher: &Cipher, former: &str, uid: &Uid, dry_run: bool) -> Result<bool> {
    if settings::repo_redirect(live, cipher, former).await?.is_some()
        || repo_redirect::is_taken(live, cipher, former, uid).await?
    {
        return Ok(false);
    }
    if dry_run {
        return Ok(true);
    }
    // Create-only: a repo that left the name since has the better claim to it.
    // Whoever takes the name between the check and this leaves an entry that
    // answers nothing meanwhile, and that `gitquarry fsck` lists.
    Ok(settings::create_repo_redirect(live, cipher, former, uid).await? == Cas::Ok)
}

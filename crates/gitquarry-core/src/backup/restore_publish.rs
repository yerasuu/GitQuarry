//! Restores what a publish mirror remembers of its public side: its log, and per
//! epoch what each private commit became there.
//!
//! No restore takes back what was published, so the latest copy goes on being the
//! true one. With an older log the mirror would take its own last publish for
//! somebody else's commits, and stop.
//!
//! The packs of an epoch aren't here: they never change under their name.

use crate::backup::inventory::{self, Class};
use crate::backup::never_back::Sealed;
use crate::backup::restore_issues::decode_map;
use crate::backup::stricter::StricterRestore;
use crate::crypto::CompressionStrategy;
use crate::storage::{Cas, REPOS_PREFIX};
use anyhow::{Context, Result, bail};

/// Under `repos/<uid>/`.
pub(super) const PREFIXES: [&str; 2] = ["publish-log/", "publish/"];

/// The id of the publish mirror that remembers what is at `live_key`, if that is what
/// it holds.
pub(super) fn mirror_of(live_key: &str) -> Option<&str> {
    let (_uid, tail) = live_key
        .strip_prefix(REPOS_PREFIX)?
        .strip_prefix('/')?
        .split_once('/')?;
    if let Some(log) = tail.strip_prefix("publish-log/") {
        return log.strip_suffix(".json").filter(|id| !id.contains('/'));
    }
    let (id, _rest) = tail.strip_prefix("publish/")?.split_once('/')?;
    (inventory::classify(live_key) == Class::Entities).then_some(id)
}

/// What is at `key` and its etag, past the caches. One that can't be read is an etag
/// alone: the restore is what mends it.
async fn find(bucket: Sealed<'_>, key: &str) -> Result<(Option<Vec<u8>>, Option<String>)> {
    let (sealed, etag) = bucket.backend.get_uncached(key).await?;
    if etag.is_none() {
        return Ok((None, None));
    }
    let is_log = key.ends_with(".json");
    let opened = bucket.cipher.open(key, &sealed).ok();
    Ok((opened.filter(|plain| !is_log || decode_map(plain).is_some()), etag))
}

/// Writes the object at `live_key` ([`mirror_of`]) unless the live one can be read,
/// from the replica, which is later than any snapshot, or else from the backup.
/// Returns whether it was written, or under a dry run would be.
///
/// # Errors
///
/// Neither copy can be read, the bucket failed, or the live one kept changing. Nothing
/// was written then.
pub(super) async fn restore(from: &StricterRestore<'_>, live_key: &str) -> Result<bool> {
    let (live, mut etag) = find(from.live, live_key).await.context("reading the live object")?;
    if live.is_some() {
        return Ok(false);
    }
    let replica = Sealed {
        backend: from.backup.backend,
        cipher: from.live.cipher,
    };
    let (replicated, _etag) = find(replica, live_key).await.context("reading the replica's copy")?;
    let plain = match replicated {
        Some(plain) => plain,
        None => held(from, &format!("{}{live_key}", from.prefix)).await?,
    };
    if from.dry_run {
        return Ok(true);
    }
    for _ in 0..3 {
        let sealed = from
            .live
            .cipher
            .seal(live_key, &plain, CompressionStrategy::None)
            .context("sealing it for the live bucket")?;
        let written = from
            .live
            .backend
            .put_cas(live_key, sealed, etag.as_deref())
            .await
            .context("writing the live object")?;
        if written == Cas::Ok {
            return Ok(true);
        }
        let (now, latest) = find(from.live, live_key).await.context("reading the live object")?;
        if now.is_some() {
            return Ok(false);
        }
        etag = latest;
    }
    bail!("too many write conflicts restoring it (gave up after 3 attempts)")
}

async fn held(from: &StricterRestore<'_>, key: &str) -> Result<Vec<u8>> {
    let (sealed, etag) = from
        .backup
        .backend
        .get(key)
        .await
        .context("reading the backup object")?;
    if etag.is_none() {
        bail!("vanished from the backup mid-restore");
    }
    from.backup
        .cipher
        .open(key, &sealed)
        .context("opening the backup object")
}

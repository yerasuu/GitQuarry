//! The objects a restore may move forward but never back: what was written
//! since the backup stays in the bucket, and their old value would deny it.
//!
//! - `.conf/data-version.json`: with the reader floor of the backup, a binary
//!   that can't read the packs still there would open the bucket and serve
//!   errors; with its revision, a migration that the live objects still wait
//!   for would count as done ([`migrations::restore_data_version`]).
//! - The counters that number a repo's issues, merge requests, milestones and
//!   LFS locks: the old one would give out numbers already taken.

use crate::crypto::Cipher;
use crate::migrations::{self, DataVersion};
use crate::storage::{Backend, Cas, REPOS_PREFIX, get_json, put_json};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// The same record in the four collections, one of them of `gitquarry-tracker`.
#[derive(Default, Serialize, Deserialize)]
struct Counter {
    #[serde(default)]
    next: u64,
}

fn is_counter(key: &str) -> bool {
    let tail = key
        .strip_prefix(REPOS_PREFIX)
        .and_then(|rest| rest.strip_prefix('/'))
        .and_then(|rest| rest.split_once('/'));
    matches!(
        tail,
        Some((
            _uid,
            "issues/_counter.json" | "merges/_counter.json" | "milestones/_counter.json" | "lfs-locks/_counter.json"
        ))
    )
}

/// Whether the object at `live_key` has to be restored with [`restore`].
pub(super) fn applies_to(live_key: &str) -> bool {
    live_key == migrations::DATA_VERSION_KEY || is_counter(live_key)
}

/// One bucket and what it is sealed under.
#[derive(Clone, Copy)]
pub(super) struct Sealed<'a> {
    pub(super) backend: &'a dyn Backend,
    pub(super) cipher: &'a Cipher,
}

/// Restores the copy at `backup_key` to `live_key`, for which [`applies_to`]
/// holds, keeping of the live one what must not go back.
///
/// # Errors
///
/// Either copy can't be read, or the live one kept changing. Nothing was written
/// then.
pub(super) async fn restore(backup: Sealed<'_>, backup_key: &str, live: Sealed<'_>, live_key: &str) -> Result<()> {
    if live_key == migrations::DATA_VERSION_KEY {
        let held = read::<DataVersion>(backup, backup_key).await?;
        return migrations::restore_data_version(live.backend, live.cipher, held).await;
    }
    let held = read::<Counter>(backup, backup_key).await?;
    for _ in 0..3 {
        let (current, etag) = get_json::<Counter>(live.backend, live_key, live.cipher)
            .await
            .context("reading the live counter")?;
        if etag.is_some() && current.next >= held.next {
            return Ok(());
        }
        let written = put_json(live.backend, live_key, &held, etag.as_deref(), live.cipher)
            .await
            .context("writing the live counter")?;
        if written == Cas::Ok {
            return Ok(());
        }
    }
    bail!("too many write conflicts restoring it (gave up after 3 attempts)")
}

async fn read<T: serde::de::DeserializeOwned + Default>(from: Sealed<'_>, key: &str) -> Result<T> {
    let (held, etag) = get_json::<T>(from.backend, key, from.cipher)
        .await
        .context("reading the backup object")?;
    if etag.is_none() {
        bail!("vanished from the backup mid-restore");
    }
    Ok(held)
}

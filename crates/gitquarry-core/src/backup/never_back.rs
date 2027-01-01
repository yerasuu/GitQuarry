//! The objects a restore may move forward but never back: what was written
//! since the backup stays in the bucket, and their old value would deny it.
//!
//! - `.conf/data-version.json`: with the reader floor of the backup, a binary
//!   that can't read the packs still there would open the bucket and serve
//!   errors; with its revision, a migration that the live objects still wait
//!   for would count as done ([`migrations::restore_data_version`]).
//! - The counters that number a repo's issues, merge requests, milestones and
//!   LFS locks: the old one would give out numbers already taken.
//! - The signing epoch: with the old one, the verdicts on commit signatures that a
//!   later key change had voided would count again.
//! - The signature counter of a passkey: with the old one, a copy of the
//!   authenticator could use the counts that were already spent.
//!
//! The same goes for what a user record holds of this kind
//! ([`super::restore_users`]).

use crate::auth::entities::Passkey;
use crate::backup::restore_issues::decode_map;
use crate::crypto::Cipher;
use crate::migrations::{self, DataVersion};
use crate::storage::commit_sig::{SIGNING_EPOCH_KEY, SigningEpoch};
use crate::storage::{Backend, Cas, REPOS_PREFIX, get_json, put_json};
use anyhow::{Context, Result, bail};
use s3db::{Collection, Entity};
use serde::de::DeserializeOwned;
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

/// Whether `key` holds a `T`, and not its collection's own bookkeeping, such as
/// `.deleted/`.
pub(super) fn is_record<T: Entity>(key: &str) -> bool {
    is_record_of(&T::COLLECTION, key)
}

/// [`is_record`] for a collection whose type is another crate's.
pub(super) fn is_record_of(collection: &Collection, key: &str) -> bool {
    key.rsplit_once('/')
        .and_then(|(_collection, name)| name.strip_suffix(".json"))
        .and_then(|name| collection.key(name).ok())
        .is_some_and(|own| own == key)
}

/// Whether the object at `live_key` has to be restored with [`restore`].
pub(super) fn applies_to(live_key: &str) -> bool {
    matches!(live_key, migrations::DATA_VERSION_KEY | SIGNING_EPOCH_KEY)
        || is_counter(live_key)
        || is_record::<Passkey>(live_key)
}

/// The epoch to restore where the backup has `held`, so that nothing stamped with
/// one that has ended counts again. `live` is `None` if that one can't be told.
///
/// Unless the live one is the latest known, the ones given out since the backup
/// aren't known either, so the next after `held` could be one of them: it gets a
/// random one. Epochs are only compared for equality, and half of the range is
/// left for the bumps to come.
pub(super) fn epoch_after(held: u64, live: Option<u64>) -> u64 {
    live.filter(|live| *live >= held)
        .unwrap_or_else(|| rand::random::<u64>() >> 1)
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
/// The backup's copy can't be read, or the live one, if it is a data version or a
/// counter, or the live one kept changing. Nothing was written then.
pub(super) async fn restore(backup: Sealed<'_>, backup_key: &str, live: Sealed<'_>, live_key: &str) -> Result<()> {
    if live_key == migrations::DATA_VERSION_KEY {
        let held = read::<DataVersion>(backup, backup_key).await?;
        return migrations::restore_data_version(live.backend, live.cipher, held).await;
    }
    if live_key == SIGNING_EPOCH_KEY {
        let held = read::<SigningEpoch>(backup, backup_key).await?;
        return replace(live, live_key, |now: Option<SigningEpoch>| SigningEpoch {
            epoch: epoch_after(held.epoch, now.map(|now| now.epoch)),
        })
        .await;
    }
    if is_record::<Passkey>(live_key) {
        let held = read::<Passkey>(backup, backup_key).await?;
        return replace(live, live_key, |now: Option<Passkey>| Passkey {
            sign_count: held.sign_count.max(now.map_or(0, |now| now.sign_count)),
            ..held.clone()
        })
        .await;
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

/// Writes what `settled` makes of the live object, which it gets as `None` if there
/// is none or it can't be read, at the etag it was judged at.
async fn replace<T: DeserializeOwned + Serialize>(
    live: Sealed<'_>,
    live_key: &str,
    settled: impl Fn(Option<T>) -> T,
) -> Result<()> {
    for _ in 0..3 {
        let (now, etag) = live_copy(live, live_key).await?;
        let written = put_json(live.backend, live_key, &settled(now), etag.as_deref(), live.cipher)
            .await
            .context("writing the live object")?;
        if written == Cas::Ok {
            return Ok(());
        }
    }
    bail!("too many write conflicts restoring it (gave up after 3 attempts)")
}

/// The object at `key` and its etag, past the caches. One that is there but doesn't
/// open, or isn't a `T`, is an etag alone: the restore is what mends it.
///
/// # Errors
///
/// The bucket failed.
pub(super) async fn live_copy<T: DeserializeOwned>(live: Sealed<'_>, key: &str) -> Result<(Option<T>, Option<String>)> {
    let (sealed, etag) = live
        .backend
        .get_uncached(key)
        .await
        .context("reading the live object")?;
    if etag.is_none() {
        return Ok((None, None));
    }
    let opened = live.cipher.open(key, &sealed).ok();
    Ok((opened.and_then(|plain| decode(&plain)), etag))
}

/// The backup's object at `key`.
///
/// # Errors
///
/// It is gone, doesn't open or isn't a `T`, or the bucket failed.
pub(super) async fn read<T: DeserializeOwned>(from: Sealed<'_>, key: &str) -> Result<T> {
    let (sealed, etag) = from.backend.get(key).await.context("reading the backup object")?;
    if etag.is_none() {
        bail!("vanished from the backup mid-restore");
    }
    let plain = from.cipher.open(key, &sealed).context("opening the backup object")?;
    decode(&plain).context("the backup object isn't a valid record")
}

/// `None` unless `plain` is a `T`. A list isn't, though serde would take it for one.
fn decode<T: DeserializeOwned>(plain: &[u8]) -> Option<T> {
    decode_map(plain)?;
    rmp_serde::from_slice(plain).ok()
}

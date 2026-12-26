//! The objects a restore may move forward but never back: what was written
//! since the backup stays in the bucket, and their old value would deny it.
//!
//! `.conf/data-version.json` is one: with the reader floor of the backup, a binary
//! that can't read the packs still there would open the bucket and serve errors
//! ([`migrations::restore_data_version`]).

use crate::crypto::Cipher;
use crate::migrations::{self, DataVersion};
use crate::storage::{Backend, get_json};
use anyhow::{Context, Result, bail};

/// Whether the object at `live_key` has to be restored with [`restore`].
pub(super) fn applies_to(live_key: &str) -> bool {
    live_key == migrations::DATA_VERSION_KEY
}

/// One bucket and what it is sealed under.
#[derive(Clone, Copy)]
pub(super) struct Sealed<'a> {
    pub(super) backend: &'a dyn Backend,
    pub(super) cipher: &'a Cipher,
}

/// Restores the copy at `backup_key` to the key [`applies_to`] is for, keeping
/// of the live one what must not go back.
///
/// # Errors
///
/// Either copy can't be read, or the live one kept changing. Nothing was written
/// then.
pub(super) async fn restore(backup: Sealed<'_>, backup_key: &str, live: Sealed<'_>) -> Result<()> {
    let held = read::<DataVersion>(backup, backup_key).await?;
    migrations::restore_data_version(live.backend, live.cipher, held).await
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

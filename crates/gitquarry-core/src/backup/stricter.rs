//! What [`super::restore_peers`] and [`super::restore_mirrors`] share: restoring a
//! record of another crate, which is only a map here, settled against what is known
//! of it now.

use crate::backup::never_back::{self, Sealed};
use crate::backup::restore_issues::decode_map;
use crate::storage::{Cas, put_json};
use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};

pub(super) type Record = Map<String, Value>;

/// A copy of the record other than the one being restored.
pub(super) enum Found<T = Record> {
    Missing,
    /// It is there, and may say anything.
    Unreadable,
    Record(T),
}

/// What is known of the record now.
pub(super) struct Current {
    pub(super) live: Found,
    /// The replica's copy, looked up only if there is no live one to read.
    /// [`Found::Missing`] otherwise.
    pub(super) replica: Found,
}

/// Which copy of a record to restore, and over what.
pub(super) struct StricterRestore<'a> {
    pub(super) backup: Sealed<'a>,
    /// What the keys of `backup` have before the live ones: nothing for the
    /// replica's own copy.
    pub(super) prefix: &'a str,
    pub(super) live: Sealed<'a>,
    pub(super) dry_run: bool,
}

/// The record at `key` and its etag, past the caches. One that doesn't open or isn't
/// a map isn't an error: the restore is what mends it.
async fn find(bucket: Sealed<'_>, key: &str) -> Result<(Found, Option<String>)> {
    let (sealed, etag) = bucket.backend.get_uncached(key).await?;
    if etag.is_none() {
        return Ok((Found::Missing, None));
    }
    let opened = bucket.cipher.open(key, &sealed).ok();
    let record = opened.and_then(|plain| decode_map(&plain));
    Ok((record.map_or(Found::Unreadable, Found::Record), etag))
}

impl StricterRestore<'_> {
    /// Writes to `live_key` what `settle` makes of the backup's record and of the
    /// current one, or under a dry run writes nothing. Returns what `settle` has to
    /// say of it.
    ///
    /// # Errors
    ///
    /// The backup's record can't be read, `settle` refuses it, the bucket failed, or
    /// the live one kept changing. Nothing was written then.
    pub(super) async fn restore<N>(
        &self,
        live_key: &str,
        settle: impl Fn(&Record, &Current) -> Result<(Record, N)>,
    ) -> Result<N> {
        let held = never_back::read(self.backup, &format!("{}{live_key}", self.prefix)).await?;
        for _ in 0..3 {
            // Judged again at each etag: it may be closed while this runs.
            let (live, etag) = find(self.live, live_key).await.context("reading the live object")?;
            let replica = match live {
                Found::Record(_) => Found::Missing,
                Found::Missing | Found::Unreadable => self.replicated(live_key).await?,
            };
            let (settled, told) = settle(&held, &Current { live, replica })?;
            if self.dry_run {
                return Ok(told);
            }
            let written = put_json(self.live.backend, live_key, &settled, etag.as_deref(), self.live.cipher)
                .await
                .context("writing the live object")?;
            if written == Cas::Ok {
                return Ok(told);
            }
        }
        bail!("too many write conflicts restoring it (gave up after 3 attempts)")
    }

    /// Under the live cipher, as a replica holds the live bucket's own ciphertext.
    async fn replicated(&self, live_key: &str) -> Result<Found> {
        let replica = Sealed {
            backend: self.backup.backend,
            cipher: self.live.cipher,
        };
        let (found, _etag) = find(replica, live_key).await.context("reading the replica's copy")?;
        Ok(found)
    }
}

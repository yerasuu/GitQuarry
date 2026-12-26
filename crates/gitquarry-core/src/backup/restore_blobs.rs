//! The package blobs a restored package record needs.
//!
//! A default snapshot captures `gitquarry-artifacts`' version records
//! (`Class::Entities`) but not the blobs they name (`Class::Lfs`), which only
//! the replica half of the backup holds. Restoring the records alone brings
//! back packages that list and don't download, so [`super::snapshot::restore`]
//! runs each version record through [`BlobRestore`].
//!
//! Restoring one repo (`super::restore_repo`) needs none of this: packages
//! belong to a namespace, so no key under `repos/<uid>/` names a package
//! blob, and that restore already takes the repo's LFS objects from the
//! replica.

use crate::backup::restore_repo;
use crate::crypto::Cipher;
use crate::storage::{Backend, Cas, get_json};
use crate::validate::validate_lfs_oid;
use anyhow::{Context, Result, bail};
use gitquarry_wire::without_contents;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tempfile::TempPath;
use tokio::io::AsyncReadExt;
use tokio::time::Instant;

/// `gitquarry_artifacts::storage::blob`'s own prefix. Core doesn't depend on
/// that crate; `tests/backup/backup_restore_blobs.rs` uses it to check that this and
/// [`VersionFiles`] still match.
pub(super) const BLOBS_PREFIX: &str = "artifacts/blobs";

/// `gitquarry_artifacts::storage::reclaim`'s marks: one stands while a delete is
/// deciding whether the blob goes.
const MARKS_PREFIX: &str = "artifacts/quota/reclaiming";

/// Past the 120 s a delete acts on a mark for, so an older one is of a process
/// that died, or came with the snapshot.
const MARK_WAIT: Duration = Duration::from_secs(150);
const MARK_POLL: Duration = Duration::from_millis(500);

/// Up to this size a blob is written create-only, which needs it in memory.
const INLINE_MAX_BYTES: u64 = 1 << 20;

const CHUNK_LEN: usize = 64 * 1024;

/// The part of `gitquarry_artifacts::storage::package::PackageVersionMeta`
/// that names blobs.
#[derive(Default, Deserialize)]
struct VersionFiles {
    #[serde(default)]
    files: Vec<VersionFile>,
}

#[derive(Deserialize)]
struct VersionFile {
    sha256: String,
}

#[derive(Default, Deserialize)]
struct ReclaimMark {
    /// Unix seconds.
    #[serde(default)]
    taken_at: u64,
}

/// Whether `key` is where a package blob is stored.
pub(crate) fn is_blob(key: &str) -> bool {
    key.strip_prefix(BLOBS_PREFIX).is_some_and(|rest| rest.starts_with('/'))
}

/// The keys of the blobs named by the version record at `key`, still `sealed`.
///
/// # Errors
///
/// The record doesn't decrypt, or isn't one.
pub(crate) fn blobs_of(cipher: &Cipher, key: &str, sealed: &[u8]) -> Result<Vec<String>> {
    let plain = cipher
        .open(key, sealed)
        .context("reading which blobs the version needs")?;
    let record: VersionFiles = rmp_serde::from_slice(&plain).with_context(|| format!("{key} is invalid"))?;
    Ok(record
        .files
        .into_iter()
        .map(|file| format!("{BLOBS_PREFIX}/{}", file.sha256))
        .collect())
}

/// What became of the blobs the restored package versions name and the live
/// bucket lacked. Under a dry run, what would.
#[derive(Debug, Default)]
pub struct BlobReport {
    pub copied: u64,
    pub bytes: u64,
    /// One line per blob that neither the live bucket nor the backup holds,
    /// naming a version that needs it. Not failures: that version was restored
    /// all the same, and no retry finds the blob.
    pub missing: Vec<String>,
}

/// One restore's pass over the blobs its package versions name.
pub(crate) struct BlobRestore<'a> {
    pub(crate) backup: &'a dyn Backend,
    /// Where the snapshot's own copies hang, with the trailing `/`.
    pub(crate) snapshot_prefix: &'a str,
    pub(crate) snapshot_cipher: &'a Cipher,
    pub(crate) live: &'a dyn Backend,
    /// Also what opens the replica's blobs: a replica is the live bucket's own
    /// ciphertext at the same keys, so a copy that doesn't open under the live
    /// cipher is not one the live bucket could read.
    pub(crate) live_cipher: &'a Cipher,
    pub(crate) dry_run: bool,
    /// Versions share blobs; each is looked for once.
    pub(crate) seen: HashSet<String>,
}

impl BlobRestore<'_> {
    /// Copies from the replica every blob the version record at `live_key`
    /// names that the live bucket lacks, adding to `report`, and to `failures`
    /// a `key: error` line for each one the replica holds but that can't be
    /// used. An object already live is never written to, whatever it holds.
    ///
    /// # Errors
    ///
    /// The snapshot's copy of the record can't be read, so what it names is
    /// unknown.
    pub(crate) async fn bring_back(
        &mut self,
        live_key: &str,
        report: &mut BlobReport,
        failures: &mut Vec<String>,
    ) -> Result<()> {
        let record_key = format!("{}{live_key}", self.snapshot_prefix);
        let (record, _) = get_json::<VersionFiles>(self.backup, &record_key, self.snapshot_cipher)
            .await
            .context("reading which blobs the version needs")?;
        for VersionFile { sha256 } in record.files {
            validate_lfs_oid(&sha256).context("the version names a blob by something that is not a sha256")?;
            if self.seen.contains(&sha256) {
                continue;
            }
            let key = format!("{BLOBS_PREFIX}/{sha256}");
            match self.copy_if_missing(&key, &sha256).await {
                Ok(Outcome::Present) => {}
                Ok(Outcome::Copied(bytes)) => {
                    report.copied += 1;
                    report.bytes += bytes;
                }
                Ok(Outcome::Missing) => report.missing.push(format!("{key} (needed by {live_key})")),
                Err(e) => failures.push(format!("{key}: {}", without_contents(&e))),
            }
            self.seen.insert(sha256);
        }
        Ok(())
    }

    /// Looks again at every blob the restored versions name. To be called once
    /// their records are live: a registry left running may have been deleting
    /// the last other version of one, and removes the blob without having seen
    /// the record. As a publish does, this waits for such a delete and puts the
    /// blob back. Adds to `report` and `failures` as [`Self::bring_back`] does.
    pub(crate) async fn settle(&self, report: &mut BlobReport, failures: &mut Vec<String>) {
        if self.dry_run {
            return;
        }
        for sha256 in &self.seen {
            let key = format!("{BLOBS_PREFIX}/{sha256}");
            let settled = async {
                self.wait_unmarked(sha256).await?;
                self.copy_if_missing(&key, sha256).await
            };
            let known = |lines: &[String]| lines.iter().any(|line| line.starts_with(&key));
            match settled.await {
                Ok(Outcome::Present) => {}
                Ok(Outcome::Copied(bytes)) => {
                    report.copied += 1;
                    report.bytes += bytes;
                }
                Ok(Outcome::Missing) if known(&report.missing) => {}
                Ok(Outcome::Missing) => report.missing.push(format!("{key} (deleted during the restore)")),
                Err(_) if known(failures) => {}
                Err(e) => failures.push(format!("{key}: {}", without_contents(&e))),
            }
        }
    }

    async fn wait_unmarked(&self, sha256: &str) -> Result<()> {
        let key = format!("{MARKS_PREFIX}/{sha256}.json");
        let give_up = Instant::now() + MARK_WAIT;
        loop {
            let (mark, etag) = get_json::<ReclaimMark>(self.live, &key, self.live_cipher)
                .await
                .context("reading whether the blob is being deleted")?;
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
            let age = now.saturating_sub(Duration::from_secs(mark.taken_at));
            if etag.is_none() || age >= MARK_WAIT || Instant::now() >= give_up {
                return Ok(());
            }
            tokio::time::sleep(MARK_POLL).await;
        }
    }

    async fn copy_if_missing(&self, key: &str, sha256: &str) -> Result<Outcome> {
        if stored(self.live, key).await? {
            return Ok(Outcome::Present);
        }
        // A snapshot taken with blobs restores this one itself, but a dry run
        // hasn't put it in the live bucket.
        if self.dry_run && stored(self.backup, &format!("{}{key}", self.snapshot_prefix)).await? {
            return Ok(Outcome::Present);
        }
        if !stored(self.backup, key).await? {
            return Ok(Outcome::Missing);
        }

        let sealed = scratch_file()?;
        self.backup
            .get_stream(key, &sealed)
            .await
            .context("reading the replica's blob")?;
        verify(self.live_cipher, key, sha256, &sealed).await?;
        let bytes = tokio::fs::metadata(&sealed)
            .await
            .context("measuring the replica's blob")?
            .len();
        if self.dry_run {
            return Ok(Outcome::Copied(bytes));
        }
        restore_repo::inherit_reader_floor(self.backup, self.live, self.live_cipher).await?;
        if bytes <= INLINE_MAX_BYTES {
            let body = tokio::fs::read(&sealed).await.context("reading the replica's blob")?;
            return match self
                .live
                .put_cas(key, body, None)
                .await
                .context("writing the live blob")?
            {
                Cas::Ok => Ok(Outcome::Copied(bytes)),
                Cas::Conflict => Ok(Outcome::Present),
            };
        }
        // `put_stream` has no create-only form, so a publish of this very
        // content could still land between this check and the write. Both
        // copies then hold the same verified plaintext.
        if stored(self.live, key).await? {
            return Ok(Outcome::Present);
        }
        self.live
            .put_stream(key, &sealed)
            .await
            .context("writing the live blob")?;
        Ok(Outcome::Copied(bytes))
    }
}

enum Outcome {
    /// Already live, or about to be restored from the snapshot itself.
    Present,
    Copied(u64),
    Missing,
}

/// The seal only proves that a holder of the data key wrote these bytes for
/// this key; the hash is what proves they are the content the key names, the
/// check `gitquarry-artifacts` makes on every download.
pub(crate) async fn verify(cipher: &Cipher, key: &str, sha256: &str, sealed: &Path) -> Result<()> {
    let plain = scratch_file()?;
    cipher
        .open_stream(key, sealed, &plain)
        .await
        .context("the blob doesn't decrypt")?;
    let mut file = tokio::fs::File::open(&plain)
        .await
        .context("reopening the decrypted blob")?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; CHUNK_LEN];
    loop {
        let n = file.read(&mut buf).await.context("hashing the decrypted blob")?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if actual != sha256 {
        bail!("the blob is not what its name says: its content hashes to {actual}");
    }
    Ok(())
}

/// Whether an object sits at exactly `key`, by listing: a `get` would
/// download the whole blob. The listing also matches longer keys, but `key`
/// sorts first among those it prefixes.
pub(crate) async fn stored(backend: &dyn Backend, key: &str) -> Result<bool> {
    let page = backend
        .list_page(key, None, 1)
        .await
        .with_context(|| format!("looking for {key}"))?;
    Ok(page.entries.first().is_some_and(|(found, _)| found == key))
}

fn scratch_file() -> Result<TempPath> {
    Ok(tempfile::Builder::new()
        .prefix(".gitquarry-restore-")
        .tempfile()
        .context("creating a scratch file for the blob")?
        .into_temp_path())
}

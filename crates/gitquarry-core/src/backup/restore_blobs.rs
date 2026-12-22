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

use crate::crypto::Cipher;
use crate::storage::{Backend, Cas, get_json};
use crate::validate::validate_lfs_oid;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::Path;
use tempfile::TempPath;
use tokio::io::AsyncReadExt;

/// `gitquarry_artifacts::storage::blob`'s own prefix. Core doesn't depend on
/// that crate; `tests/backup_restore_blobs.rs` uses it to check that this and
/// [`VersionFiles`] still match.
const BLOBS_PREFIX: &str = "artifacts/blobs";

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

/// A version record's key is `artifacts/pkg/<format>/<name>/versions/<version>`,
/// and no package can be named `meta` or `tags`, the collections beside it.
pub(crate) fn is_package_version(key: &str) -> bool {
    key.strip_prefix("artifacts/pkg/")
        .and_then(|rest| rest.rsplit_once('/'))
        .is_some_and(|(collection, _version)| collection.ends_with("/versions"))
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
                Err(e) => failures.push(format!("{key}: {e:#}")),
            }
            self.seen.insert(sha256);
        }
        Ok(())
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
        self.verify(key, sha256, &sealed).await?;
        let bytes = tokio::fs::metadata(&sealed)
            .await
            .context("measuring the replica's blob")?
            .len();
        if self.dry_run {
            return Ok(Outcome::Copied(bytes));
        }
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

    /// The seal only proves that a holder of the data key wrote these bytes
    /// for this key; the hash is what proves they are the published file, the
    /// check `gitquarry-artifacts` makes on every download.
    async fn verify(&self, key: &str, sha256: &str, sealed: &Path) -> Result<()> {
        let plain = scratch_file()?;
        self.live_cipher
            .open_stream(key, sealed, &plain)
            .await
            .context("the replica's blob doesn't decrypt")?;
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
            bail!("the replica's blob is not what its name says: its content hashes to {actual}");
        }
        Ok(())
    }
}

enum Outcome {
    /// Already live, or about to be restored from the snapshot itself.
    Present,
    Copied(u64),
    Missing,
}

/// Whether an object sits at exactly `key`, by listing: a `get` would
/// download the whole blob. The listing also matches longer keys, but `key`
/// sorts first among those it prefixes.
async fn stored(backend: &dyn Backend, key: &str) -> Result<bool> {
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

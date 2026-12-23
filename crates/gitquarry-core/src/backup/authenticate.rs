//! Proves that an object about to be copied as the same ciphertext opens under
//! its own key. A raw copy never decrypts, so without this a truncated or
//! corrupt object takes the place of a good one and nobody notices until it is
//! needed.

use crate::crypto::Cipher;
use anyhow::{Context, Result};
use std::path::Path;
use tempfile::TempPath;
use tokio::io::AsyncReadExt;
use tokio::sync::Semaphore;

/// One plaintext on disk at a time: a first backup checks every pack of the
/// bucket, dozens at once, and would otherwise need twice the scratch space.
static PLAINTEXT_ON_DISK: Semaphore = Semaphore::const_new(1);

/// # Errors
///
/// `sealed` doesn't open under `key` in the envelope its first bytes name.
pub(crate) async fn bytes(cipher: &Cipher, key: &str, sealed: &[u8]) -> Result<()> {
    if Cipher::is_stream_sealed(sealed) {
        let tmp = scratch_file()?;
        tokio::fs::write(&tmp, sealed)
            .await
            .context("writing the object to a scratch file")?;
        return stream_sealed(cipher, key, &tmp).await;
    }
    single_shot(cipher, key, sealed)
}

/// [`bytes`] for the downloaded object at `path`.
///
/// The envelope is read from the object, as `snapshot::reseal_body` does:
/// `storage::remote::seal_and_upload` stream-seals packs, LFS objects and
/// release files whatever their size, so neither key nor size tells. An object
/// failing its own envelope is an error, never retried as the other one.
///
/// # Errors
///
/// As [`bytes`], or the file can't be read.
pub(crate) async fn file(cipher: &Cipher, key: &str, path: &Path) -> Result<()> {
    let mut header = Vec::with_capacity(8);
    tokio::fs::File::open(path)
        .await
        .context("reopening the downloaded object")?
        .take(8)
        .read_to_end(&mut header)
        .await
        .context("peeking the downloaded object")?;
    if Cipher::is_stream_sealed(&header) {
        return stream_sealed(cipher, key, path).await;
    }
    // A single-shot envelope only opens whole. Git data, LFS objects and
    // release files are always stream-sealed, so only an oversized entity
    // gets here.
    let sealed = tokio::fs::read(path).await.context("reading the downloaded object")?;
    single_shot(cipher, key, &sealed)
}

fn single_shot(cipher: &Cipher, key: &str, sealed: &[u8]) -> Result<()> {
    cipher
        .open(key, sealed)
        .context("the object to copy doesn't decrypt (single-shot envelope)")?;
    Ok(())
}

/// `Cipher::open_stream` only writes to a file and checks the length that
/// landed there, so the plaintext goes through a scratch file, dropped (and
/// deleted) as soon as the check is done. Memory stays at one chunk.
async fn stream_sealed(cipher: &Cipher, key: &str, sealed: &Path) -> Result<()> {
    let _permit = PLAINTEXT_ON_DISK
        .acquire()
        .await
        .context("waiting to check the object")?;
    let plain = scratch_file()?;
    cipher
        .open_stream(key, sealed, &plain)
        .await
        .context("the object to copy doesn't decrypt (streaming envelope)")
}

fn scratch_file() -> Result<TempPath> {
    Ok(tempfile::Builder::new()
        .prefix(".gitquarry-authenticate-")
        .tempfile()
        .context("creating a scratch file to check the object")?
        .into_temp_path())
}

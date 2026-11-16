//! Content-addressed blob storage shared across every package/version —
//! `blobs/<sha256>`. Built directly on `Backend::put_stream`/`get_stream` +
//! `Cipher::seal_stream`/`open_stream` (this crate never depends on
//! `gitquarry-core`, so there's no `storage::remote::Remote` to reuse — same
//! "no dependency on core" posture `gitquarry-federation`/`gitquarry-ci`
//! already establish), mirroring the exact "tempfile → hash → seal → commit"
//! discipline `gitquarry-core`'s own LFS object storage already proves
//! (`git::lfs::upload_object_impl`/`storage::remote::seal_and_upload`).
//!
//! The key is a claim about the content, not a proof of it: the AAD binds a
//! sealed object to its key, but anyone who can write the bucket and holds
//! the cipher can seal other bytes under that key. So every path that hands
//! out or reuses a blob re-hashes the plaintext against its key.

use crate::validate::validate_sha256;
use anyhow::{Context, Result, bail};
use s3db::{Backend, Cipher};
use sha2::{Digest, Sha256};
use std::path::Path;
use tokio::io::AsyncReadExt;

const BLOBS_PREFIX: &str = "artifacts/blobs";

fn blob_key(sha256_hex: &str) -> Result<String> {
    validate_sha256(sha256_hex)?;
    Ok(format!("{BLOBS_PREFIX}/{sha256_hex}"))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

async fn sha256_file(path: &Path) -> Result<(String, u64)> {
    let mut file = tokio::fs::File::open(path).await.context("opening file to hash")?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut len = 0u64;
    loop {
        let n = file.read(&mut buf).await.context("reading file to hash")?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        len += n as u64;
    }
    Ok((hex(&hasher.finalize()), len))
}

/// `list_prefix` alone would also match `<key>.part` or any longer key, so
/// only an entry equal to `key` counts. It sorts first among the keys it
/// prefixes, which is why one entry of the page is enough.
async fn key_exists(backend: &dyn Backend, key: &str) -> Result<bool> {
    let page = backend.list_page(key, None, 1).await?;
    Ok(page.entries.first().is_some_and(|(found, _)| found == key))
}

/// Any failure leaves `plaintext` holding unverified bytes the caller must
/// not use.
async fn fetch_verified(
    backend: &dyn Backend,
    cipher: &Cipher,
    key: &str,
    sha256_hex: &str,
    plaintext: &Path,
) -> Result<()> {
    let sealed = tempfile::NamedTempFile::new().context("creating scratch tempfile")?;
    backend
        .get_stream(key, sealed.path())
        .await
        .context("downloading blob")?;
    cipher
        .open_stream(key, sealed.path(), plaintext)
        .await
        .with_context(|| format!("blob {sha256_hex} failed to decrypt (corrupted, or moved from another key)"))?;
    let (actual, _) = sha256_file(plaintext).await?;
    if actual != sha256_hex {
        bail!("blob {sha256_hex} failed its integrity check: its content hashes to {actual}");
    }
    Ok(())
}

/// `true` if an object is stored under exactly this blob's key. Says nothing
/// about whether its content verifies; [`download_blob`] checks that.
///
/// # Errors
///
/// `sha256_hex` is not 64 lowercase hex digits, or the listing fails.
pub async fn blob_exists(backend: &dyn Backend, sha256_hex: &str) -> Result<bool> {
    key_exists(backend, &blob_key(sha256_hex)?).await
}

/// Streams `source`'s bytes into the content-addressed store, hashing while
/// streaming rather than requiring the caller to have hashed it already —
/// same discipline `git::lfs::upload_object_impl` uses. Returns the hex
/// sha256 (the blob's own key) and its byte length.
///
/// `declared_sha256` is the client's own claim about the bytes (a raw
/// upload's sha256, npm's `dist.shasum`/integrity once decoded to hex); when
/// it is given and differs from the computed hash nothing is stored.
///
/// An object already under the computed key is reused only after it is
/// downloaded and verified against that key, so identical content is never
/// uploaded twice but a tampered object is never adopted either. `source`
/// must not change while this runs: it is hashed and sealed in two reads.
///
/// # Errors
///
/// `declared_sha256` is malformed or does not match `source`; an existing
/// blob under the computed key fails to decrypt or to verify (a hard error,
/// left for an operator: it is not overwritten); or I/O, sealing or the
/// backend fail.
pub async fn upload_blob(
    backend: &dyn Backend,
    cipher: &Cipher,
    source: &Path,
    declared_sha256: Option<&str>,
) -> Result<(String, u64)> {
    if let Some(declared) = declared_sha256 {
        validate_sha256(declared).context("declared sha256")?;
    }
    let (digest, len) = sha256_file(source).await.context("hashing upload source")?;
    if let Some(declared) = declared_sha256
        && declared != digest
    {
        bail!("upload does not match its declared sha256 {declared}: its content hashes to {digest}");
    }
    let key = blob_key(&digest)?;
    if key_exists(backend, &key).await? {
        let check = tempfile::NamedTempFile::new().context("creating scratch tempfile")?;
        fetch_verified(backend, cipher, &key, &digest, check.path())
            .await
            .context("refusing to reuse the stored blob")?;
        return Ok((digest, len));
    }
    let sealed = tempfile::NamedTempFile::new().context("creating scratch tempfile")?;
    cipher
        .seal_stream(&key, source, sealed.path())
        .await
        .context("sealing blob for upload")?;
    backend
        .put_stream(&key, sealed.path())
        .await
        .context("uploading blob")?;
    Ok((digest, len))
}

/// Downloads and decrypts the blob keyed by `sha256_hex` to `dest`, which is
/// written only once its content hashes to `sha256_hex`: the plaintext is
/// staged in a tempfile next to `dest` and renamed over it, so a failed
/// check leaves `dest` as it was.
///
/// # Errors
///
/// `sha256_hex` is malformed; the blob is missing; it fails to decrypt
/// (corrupted, or sealed under another key) or its content does not hash to
/// `sha256_hex`; or I/O fails.
pub async fn download_blob(backend: &dyn Backend, cipher: &Cipher, sha256_hex: &str, dest: &Path) -> Result<()> {
    let key = blob_key(sha256_hex)?;
    let dir = match dest.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let staged = tempfile::NamedTempFile::new_in(dir).context("creating staging tempfile")?;
    fetch_verified(backend, cipher, &key, sha256_hex, staged.path()).await?;
    staged
        .persist(dest)
        .map_err(|e| e.error)
        .context("moving verified blob into place")?;
    Ok(())
}

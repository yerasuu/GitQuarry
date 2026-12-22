//! Content-addressed blob storage shared across every package/version —
//! `blobs/<sha256>`. Built directly on `Backend::put_stream`/`get_stream` +
//! `Cipher::seal_stream`/`open_stream` (this crate never depends on
//! `gitquarry-core`, so there's no `storage::remote::Remote` to reuse — same
//! "no dependency on core" posture `gitquarry-federation`/`gitquarry-tracker`
//! already establish), mirroring the exact "tempfile → hash → seal → commit"
//! discipline `gitquarry-core`'s own LFS object storage already proves
//! (`git::lfs::upload_object_impl`/`storage::remote::seal_and_upload`).
//!
//! The key is a claim about the content, not a proof of it: the AAD binds a
//! sealed object to its key, but anyone who can write the bucket and holds
//! the cipher can seal other bytes under that key. So every path that hands
//! out or reuses a blob re-hashes the plaintext against its key.

use crate::error::{MissingBlob, Refused};
use crate::validate::validate_sha256;
use anyhow::{Context, Result, bail};
use s3db::{Backend, Cipher};
use sha2::{Digest, Sha256};
use std::path::Path;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

const BLOBS_PREFIX: &str = "artifacts/blobs";

fn blob_key(sha256_hex: &str) -> Result<String> {
    validate_sha256(sha256_hex)?;
    Ok(format!("{BLOBS_PREFIX}/{sha256_hex}"))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

const CHUNK_LEN: usize = 64 * 1024;

/// Stops reading as soon as the content passes `max_bytes`, so an oversized
/// file is refused without being read to its end.
async fn sha256_file(path: &Path, max_bytes: u64) -> Result<(String, u64)> {
    let mut file = tokio::fs::File::open(path).await.context("opening file to hash")?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; CHUNK_LEN];
    let mut len = 0u64;
    loop {
        let n = file.read(&mut buf).await.context("reading file to hash")?;
        if n == 0 {
            break;
        }
        len += n as u64;
        if len > max_bytes {
            return Err(Refused::BlobTooLarge { max_bytes }.into());
        }
        hasher.update(&buf[..n]);
    }
    Ok((hex(&hasher.finalize()), len))
}

/// A file whose sha256 and size [`hash_source`] computed. Only that function
/// builds one, which is what lets [`upload_blob`] store the file under that
/// hash without hashing it again.
#[derive(Debug)]
pub struct HashedSource<'a> {
    path: &'a Path,
    sha256: String,
    size: u64,
}

impl HashedSource<'_> {
    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    pub fn size(&self) -> u64 {
        self.size
    }
}

/// Hashes `source` for [`upload_blob`], refusing it once it passes
/// `max_bytes`: a file whose metadata already says so is not read at all,
/// and one that grows while it is read stops at the first byte over.
///
/// `declared_sha256` is the client's own claim about the bytes (a raw
/// upload's sha256, npm's `dist.shasum`/integrity once decoded to hex); when
/// it is given and differs from the computed hash, the file is refused.
///
/// # Errors
///
/// [`Refused::BlobTooLarge`] over `max_bytes`; [`Refused::DigestMismatch`]
/// when `declared_sha256` does not match `source`; `declared_sha256` is
/// malformed; or reading `source` fails.
pub async fn hash_source<'a>(
    source: &'a Path,
    declared_sha256: Option<&str>,
    max_bytes: u64,
) -> Result<HashedSource<'a>> {
    if let Some(declared) = declared_sha256 {
        validate_sha256(declared).context("declared sha256")?;
    }
    let metadata = tokio::fs::metadata(source)
        .await
        .context("reading upload source size")?;
    if metadata.len() > max_bytes {
        return Err(Refused::BlobTooLarge { max_bytes }.into());
    }
    let (sha256, size) = sha256_file(source, max_bytes).await?;
    if declared_sha256.is_some_and(|declared| declared != sha256) {
        return Err(Refused::DigestMismatch.into());
    }
    Ok(HashedSource {
        path: source,
        sha256,
        size,
    })
}

/// Copies a streamed upload body into a new tempfile, refusing it the moment
/// it passes `max_bytes`: the chunk that would cross the limit is never
/// written, so at most `max_bytes` bytes of it ever reach the disk. This is
/// the limit for a body read as a stream, which axum's `DefaultBodyLimit`
/// doesn't cover (see [`crate::config::Limits::body_limit`]). The tempfile is
/// removed when the returned handle is dropped.
///
/// # Errors
///
/// [`Refused::BlobTooLarge`] over `max_bytes`, or reading `body` or writing
/// the tempfile fails.
pub async fn spool<R: AsyncRead + Unpin>(mut body: R, max_bytes: u64) -> Result<tempfile::NamedTempFile> {
    let spooled = tempfile::NamedTempFile::new().context("creating upload tempfile")?;
    let mut file = tokio::fs::File::from_std(spooled.reopen().context("opening upload tempfile")?);
    let mut buf = vec![0u8; CHUNK_LEN];
    let mut len = 0u64;
    loop {
        let n = body.read(&mut buf).await.context("reading upload body")?;
        if n == 0 {
            break;
        }
        len += n as u64;
        if len > max_bytes {
            return Err(Refused::BlobTooLarge { max_bytes }.into());
        }
        file.write_all(&buf[..n]).await.context("writing upload tempfile")?;
    }
    file.flush().await.context("writing upload tempfile")?;
    Ok(spooled)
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
///
/// s3db opens a stream only from one file into another (`Cipher::open_stream`
/// at v0.6.1 has no reader or writer form), so the sealed and the plaintext
/// copy both exist while it decrypts: about twice the blob on disk. The
/// sealed copy goes as soon as it is opened, so the hash pass and whatever
/// the caller does next hold only the plaintext.
async fn fetch_verified(
    backend: &dyn Backend,
    cipher: &Cipher,
    key: &str,
    sha256_hex: &str,
    plaintext: &Path,
) -> Result<()> {
    let sealed = tempfile::NamedTempFile::new().context("creating scratch tempfile")?;
    if let Err(e) = backend.get_stream(key, sealed.path()).await {
        // `get_stream` fails the same way for a missing key and for a storage
        // fault, and only the first is worth telling the client apart.
        if matches!(key_exists(backend, key).await, Ok(false)) {
            return Err(MissingBlob {
                sha256: sha256_hex.to_string(),
            }
            .into());
        }
        return Err(e.context("downloading blob"));
    }
    cipher
        .open_stream(key, sealed.path(), plaintext)
        .await
        .with_context(|| format!("blob {sha256_hex} failed to decrypt (corrupted, or moved from another key)"))?;
    drop(sealed);
    let (actual, _) = sha256_file(plaintext, u64::MAX).await?;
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

/// Stores a hashed file in the content-addressed store under its sha256 —
/// same "hash, then seal, then commit" discipline
/// `git::lfs::upload_object_impl` uses.
///
/// An object already under that key is reused only after it is downloaded
/// and verified against the key, so identical content is never uploaded
/// twice but a tampered object is never adopted either. The file must not
/// change between [`hash_source`] and this call: it is hashed and sealed in
/// two reads.
///
/// # Errors
///
/// An existing blob under the key fails to decrypt or to verify (a hard
/// error, left for an operator: it is not overwritten); or I/O, sealing or
/// the backend fail.
pub async fn upload_blob(backend: &dyn Backend, cipher: &Cipher, source: &HashedSource<'_>) -> Result<()> {
    let key = blob_key(&source.sha256)?;
    if key_exists(backend, &key).await? {
        let check = tempfile::NamedTempFile::new().context("creating scratch tempfile")?;
        match fetch_verified(backend, cipher, &key, &source.sha256, check.path()).await {
            Ok(()) => return Ok(()),
            // Deleted while it was being read (`storage::reclaim`): nothing
            // is left to reuse, so it is stored like any new blob.
            Err(_) if !key_exists(backend, &key).await? => {}
            Err(err) => return Err(err.context("refusing to reuse the stored blob")),
        }
    }
    let sealed = tempfile::NamedTempFile::new().context("creating scratch tempfile")?;
    cipher
        .seal_stream(&key, source.path, sealed.path())
        .await
        .context("sealing blob for upload")?;
    backend
        .put_stream(&key, sealed.path())
        .await
        .context("uploading blob")?;
    Ok(())
}

/// Removes the blob for good; one already missing counts as removed. Only
/// `storage::reclaim` may call this, since only it knows that no version
/// uses the blob.
///
/// # Errors
///
/// `sha256_hex` is malformed, or the backend didn't confirm the removal.
pub(crate) async fn delete_blob(backend: &dyn Backend, sha256_hex: &str) -> Result<()> {
    let outcome = backend.delete(&blob_key(sha256_hex)?).await?;
    if outcome.confirmed != outcome.attempted {
        bail!("deleting blob {sha256_hex}: the backend didn't confirm it");
    }
    Ok(())
}

/// Downloads and decrypts the blob keyed by `sha256_hex` to `dest`, which is
/// written only once its content hashes to `sha256_hex`: the plaintext is
/// staged in a tempfile next to `dest` and renamed over it, so a failed
/// check leaves `dest` as it was.
///
/// # Errors
///
/// [`MissingBlob`] when no object is stored under the blob's key;
/// `sha256_hex` is malformed; the blob fails to decrypt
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

//! What a repo's LFS objects really hold, measured from the bucket, to correct
//! the best-effort `RepoConfig::lfs_bytes` counter that uploads only ever add
//! to.

use crate::crypto::Cipher;
use crate::storage::uid::Uid;
use crate::storage::{self, Backend};
use anyhow::{Context, Result, bail};
use futures::stream::{self, StreamExt, TryStreamExt};
use s3db_crypto::SealedLayout;

/// 8-byte magic, then the plaintext length as a `u64` LE: the start of a
/// stream of either layout.
const STREAM_PREFIX_LEN: u64 = 16;
/// The random id that follows in [`SealedLayout::BoundStream`].
const STREAM_ID_LEN: u64 = 24;
/// Per chunk: `u32` length, 24-byte nonce, 16-byte AEAD tag.
const CHUNK_OVERHEAD: u64 = 4 + 24 + 16;
const CHUNK_PLAINTEXT_LEN: u64 = 4 * 1024 * 1024;

const CONCURRENT_READS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LfsStats {
    pub count: usize,
    /// Plaintext bytes, the unit the counter is kept in.
    pub bytes: u64,
}

/// Plaintext size of the LFS object at `key`, `sealed` bytes long in the
/// bucket, from the start of its stream (`Cipher::seal_stream`). The object's
/// own length isn't enough: buckets written since before s3db 0.7 hold two
/// layouts, whose headers differ in size.
///
/// `None` if `sealed` isn't the length of a whole stream of that size, as in an
/// upload that was cut short.
///
/// # Errors
///
/// The start of the object couldn't be read.
pub(crate) async fn plaintext_len(backend: &dyn Backend, key: &str, sealed: u64) -> Result<Option<u64>> {
    if sealed < STREAM_PREFIX_LEN {
        return Ok(None);
    }
    let start = backend
        .get_range(key, 0, STREAM_PREFIX_LEN)
        .await
        .with_context(|| format!("reading the size of {key}"))?;
    let header = match Cipher::sealed_format(&start).map(|format| format.layout) {
        Some(SealedLayout::UnboundStream) => STREAM_PREFIX_LEN,
        Some(SealedLayout::BoundStream) => STREAM_PREFIX_LEN + STREAM_ID_LEN,
        _ => return Ok(None),
    };
    let Some(len) = start.last_chunk().copied().map(u64::from_le_bytes) else {
        return Ok(None);
    };
    // A zero-byte object is still one (empty) chunk.
    let framing = len.div_ceil(CHUNK_PLAINTEXT_LEN).max(1) * CHUNK_OVERHEAD + header;
    Ok((len.checked_add(framing) == Some(sealed)).then_some(len))
}

/// Sums the plaintext size of every LFS object stored for `repo_uid`: one
/// listing and a small ranged read per object.
///
/// # Errors
///
/// Listing or a read failed, or an object's stored size doesn't fit the stream
/// format: the sum is refused rather than guessed, because it feeds a counter
/// that quotas are charged against.
pub async fn lfs_stats(backend: &dyn Backend, repo_uid: &Uid) -> Result<LfsStats> {
    let prefix = format!("{}/{repo_uid}/lfs/", storage::REPOS_PREFIX);
    stream::iter(backend.list_prefix(&prefix).await?)
        .map(|(key, sealed)| async move {
            match plaintext_len(backend, &key, sealed).await? {
                Some(len) => Ok(len),
                None => bail!("LFS object {key} is {sealed} bytes, which no stream-sealed object can be"),
            }
        })
        .buffer_unordered(CONCURRENT_READS)
        .try_fold(LfsStats { count: 0, bytes: 0 }, |stats, len| async move {
            Ok(LfsStats {
                count: stats.count + 1,
                bytes: stats.bytes.saturating_add(len),
            })
        })
        .await
}

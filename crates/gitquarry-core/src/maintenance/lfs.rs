//! What a repo's LFS objects really hold, measured from the bucket, to correct
//! the best-effort `RepoConfig::lfs_bytes` counter that uploads only ever add
//! to.

use crate::storage::uid::Uid;
use crate::storage::{self, Backend};
use anyhow::{Result, bail};

/// Stream header: 8-byte magic plus the 8-byte plaintext length.
const STREAM_HEADER_LEN: u64 = 16;
/// Per chunk: `u32` length, 24-byte nonce, 16-byte AEAD tag.
const CHUNK_OVERHEAD: u64 = 4 + 24 + 16;
const CHUNK_PLAINTEXT_LEN: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LfsStats {
    pub count: usize,
    /// Plaintext bytes, the unit the counter is kept in.
    pub bytes: u64,
}

/// Plaintext size of an LFS object from its stored (sealed) size, in one
/// listing and without downloading anything: the stream format
/// (`Cipher::seal_stream`) frames every 4 MiB chunk with a fixed overhead
/// behind a fixed header, so the plaintext length is what is left after
/// subtracting them, for the one chunk count that is consistent.
pub(crate) fn plaintext_len(sealed: u64) -> Option<u64> {
    let body = sealed.checked_sub(STREAM_HEADER_LEN)?;
    // A zero-byte object is still one (empty) chunk.
    let chunks = body.div_ceil(CHUNK_PLAINTEXT_LEN + CHUNK_OVERHEAD).max(1);
    let total = body.checked_sub(chunks * CHUNK_OVERHEAD)?;
    (total.div_ceil(CHUNK_PLAINTEXT_LEN).max(1) == chunks).then_some(total)
}

/// Sums the plaintext size of every LFS object stored for `repo_uid`.
///
/// # Errors
///
/// Listing failed, or an object's stored size doesn't fit the stream format:
/// the sum is refused rather than guessed, because it feeds a counter that
/// quotas are charged against.
pub async fn lfs_stats(backend: &dyn Backend, repo_uid: &Uid) -> Result<LfsStats> {
    let prefix = format!("{}/{repo_uid}/lfs/", storage::REPOS_PREFIX);
    let mut stats = LfsStats { count: 0, bytes: 0 };
    for (key, sealed) in backend.list_prefix(&prefix).await? {
        let Some(len) = plaintext_len(sealed) else {
            bail!("LFS object {key} is {sealed} bytes, which no stream-sealed object can be");
        };
        stats.count += 1;
        stats.bytes = stats.bytes.saturating_add(len);
    }
    Ok(stats)
}

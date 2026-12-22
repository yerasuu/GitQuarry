//! Moving release asset bytes between this server and a forge without
//! holding an asset in memory: uploads stream from a reader and downloads
//! stream into a private scratch directory, both hashed and counted as they
//! go (`docs/external-mirror-concept.md` §9.1).

use crate::RemoteAsset;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;

/// The most bytes one asset may hold in either direction: GitHub's own
/// per-asset limit, and the same disk-fill guard core puts on an asset
/// uploaded by hand.
pub const MAX_ASSET_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Longest asset name accepted, in bytes: the common file-name limit, so
/// a name that fits here also fits on the local side.
const MAX_NAME_BYTES: usize = 255;
const CHUNK_BYTES: usize = 64 * 1024;

/// Why an asset transfer was refused or did not verify. Returned inside
/// `anyhow::Error`; a caller that needs to act on one downcasts with
/// `err.downcast_ref::<AssetError>()`.
#[derive(Debug)]
#[non_exhaustive]
pub enum AssetError {
    /// The asset is over [`MAX_ASSET_BYTES`], or a download sent more than
    /// the size the forge listed for it. Nothing past `limit` was kept.
    TooLarge { limit: u64 },
    /// Fewer or more bytes moved than declared. `actual` is the count when
    /// the transfer stopped, which for an overlong upload source is only
    /// the first byte past `expected`. The `Display` text leaves it out, so
    /// a caller storing that text does not record it.
    SizeMismatch { expected: u64, actual: u64 },
    /// The sha256 of the bytes that moved is not the forge's digest. After
    /// an upload the asset exists on the forge as `asset_id` all the same;
    /// whether to delete it is the caller's call.
    DigestMismatch {
        asset_id: u64,
        expected: String,
        actual: String,
    },
    /// The name would not survive as one URL query value or one file name.
    InvalidName(String),
}

impl std::fmt::Display for AssetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AssetError::TooLarge { limit } => write!(f, "release asset is larger than {limit} bytes"),
            // `actual` stays out: this text ends up in stored sync status,
            // and the count a redirect target sent would tell whoever reads
            // it the length of a body they could not otherwise fetch.
            AssetError::SizeMismatch { expected, .. } => {
                write!(f, "release asset did not move the {expected} bytes expected")
            }
            AssetError::DigestMismatch {
                asset_id,
                expected,
                actual,
            } => write!(
                f,
                "release asset {asset_id} has sha256 {actual}, the forge reports {expected}"
            ),
            AssetError::InvalidName(name) => write!(f, "invalid release asset name {name:?}"),
        }
    }
}

impl std::error::Error for AssetError {}

/// The edge check on an asset name before it goes into an upload URL or
/// becomes a file name on either side: non-empty, at most 255 bytes, no
/// path separator, no control character, and not `.` or `..`.
///
/// # Errors
///
/// [`AssetError::InvalidName`] for a name that breaks any of those rules.
pub fn check_asset_name(name: &str) -> Result<(), AssetError> {
    let bad = name.is_empty()
        || name.len() > MAX_NAME_BYTES
        || name == "."
        || name == ".."
        || name.chars().any(|c| c == '/' || c == '\\' || c.is_control());
    if bad {
        return Err(AssetError::InvalidName(name.chars().take(MAX_NAME_BYTES).collect()));
    }
    Ok(())
}

/// A downloaded asset in a scratch directory only this process can read.
/// Dropping it removes the directory and the file; so does every failed
/// download, before its error comes back.
#[derive(Debug)]
pub struct DownloadedAsset {
    path: PathBuf,
    pub size: u64,
    /// Lower-case hex, of the bytes in the file.
    pub sha256: String,
    _dir: TempDir,
}

impl DownloadedAsset {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}

/// What [`upload_body`] reports once the body is read: the sha256 hex of
/// exactly `size` bytes, or why the source did not hold that many.
pub(crate) type UploadDigest = oneshot::Receiver<Result<String, AssetError>>;

struct UploadSource {
    reader: Box<dyn AsyncRead + Send + Unpin>,
    buf: Vec<u8>,
    hasher: Option<Sha256>,
    sent: u64,
    size: u64,
    report: Option<oneshot::Sender<Result<String, AssetError>>>,
}

impl UploadSource {
    /// Reports the digest as soon as the last declared byte is read: the
    /// HTTP client stops polling a body once `Content-Length` is reached,
    /// so waiting for end-of-file would never report.
    fn finish_if_complete(&mut self) {
        if self.sent == self.size
            && let Some(hasher) = self.hasher.take()
            && let Some(report) = self.report.take()
        {
            // The receiver is gone only when the upload was abandoned.
            let _ = report.send(Ok(hex(&hasher.finalize())));
        }
    }

    fn fail(&mut self) -> std::io::Error {
        let err = AssetError::SizeMismatch {
            expected: self.size,
            actual: self.sent,
        };
        let msg = err.to_string();
        if let Some(report) = self.report.take() {
            let _ = report.send(Err(err));
        }
        std::io::Error::other(msg)
    }
}

/// A request body that streams `size` bytes from `reader`, hashing them on
/// the way, and fails the request if the reader holds fewer or more.
pub(crate) fn upload_body(reader: Box<dyn AsyncRead + Send + Unpin>, size: u64) -> (reqwest::Body, UploadDigest) {
    let (report, digest) = oneshot::channel();
    let mut source = UploadSource {
        reader,
        buf: vec![0; CHUNK_BYTES],
        hasher: Some(Sha256::new()),
        sent: 0,
        size,
        report: Some(report),
    };
    source.finish_if_complete();
    let chunks = futures::stream::try_unfold(source, |mut source| async move {
        let n = source.reader.read(&mut source.buf).await?;
        if n == 0 {
            if source.sent != source.size {
                return Err(source.fail());
            }
            return Ok(None);
        }
        source.sent += n as u64;
        if source.sent > source.size {
            return Err(source.fail());
        }
        if let Some(hasher) = source.hasher.as_mut() {
            hasher.update(&source.buf[..n]);
        }
        source.finish_if_complete();
        let chunk = source.buf[..n].to_vec();
        Ok(Some((chunk, source)))
    });
    (reqwest::Body::wrap_stream(chunks), digest)
}

/// Streams `resp`'s body into a new private directory under `scratch`,
/// refusing it once it passes `asset.size`, then checks the count and, when
/// the forge reported one, the digest.
pub(crate) async fn spool_download(
    mut resp: reqwest::Response,
    asset: &RemoteAsset,
    scratch: &Path,
) -> anyhow::Result<DownloadedAsset> {
    use anyhow::Context;
    let limit = asset.size;
    if resp.content_length().is_some_and(|len| len > limit) {
        return Err(AssetError::TooLarge { limit }.into());
    }
    let dir =
        private_dir(scratch).with_context(|| format!("creating a scratch directory under {}", scratch.display()))?;
    let path = dir.path().join("asset");
    let mut file = tokio::fs::File::create(&path)
        .await
        .with_context(|| format!("creating {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| anyhow::anyhow!("reading release asset {}: {}", asset.id, e.without_url()))?
    {
        size += chunk.len() as u64;
        if size > limit {
            return Err(AssetError::TooLarge { limit }.into());
        }
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .with_context(|| format!("writing {}", path.display()))?;
    }
    file.flush()
        .await
        .with_context(|| format!("writing {}", path.display()))?;
    drop(file);
    if size != limit {
        return Err(AssetError::SizeMismatch {
            expected: limit,
            actual: size,
        }
        .into());
    }
    let sha256 = hex(&hasher.finalize());
    if let Some(expected) = asset.sha256.as_deref()
        && !expected.eq_ignore_ascii_case(&sha256)
    {
        return Err(AssetError::DigestMismatch {
            asset_id: asset.id,
            expected: expected.to_string(),
            actual: sha256,
        }
        .into());
    }
    Ok(DownloadedAsset {
        path,
        size,
        sha256,
        _dir: dir,
    })
}

/// A directory only the server's user can enter, whatever the umask: the
/// scratch parent may be a shared `/tmp`.
fn private_dir(scratch: &Path) -> std::io::Result<TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".gitquarry-forge-asset-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir_in(scratch)
}

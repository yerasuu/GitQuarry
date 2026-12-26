//! Refusals the client caused and can act on, as opposed to faults of this
//! server or its storage. They travel inside `anyhow::Error` like every other
//! failure in this crate and are never wrapped in context on the way out, so
//! an HTTP adapter finds one with `downcast_ref::<Refused>()` and answers with
//! [`Refused::status`]; any other error is a server fault.

use axum::http::StatusCode;
use gitquarry_wire::artifacts::NO_SUCH_PACKAGE;
use std::fmt;

#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refused {
    /// One file is over `max_blob_bytes`.
    BlobTooLarge { max_bytes: u64 },
    /// The version's record, its manifest and file list, encodes to more
    /// than the `max_bytes` s3db stores in one object.
    ManifestTooLarge { size_bytes: u64, max_bytes: u64 },
    /// The version is already published; versions are immutable, so a
    /// retry gets the same answer.
    VersionExists,
    /// The package already has `max_versions` versions
    /// (`max_versions_per_package`), counting publishes still running.
    /// Deleting one, or a higher limit, lets another in.
    TooManyVersions { max_versions: u64 },
    /// The package name is already taken by another namespace (or by an
    /// entry that records no owner): names are unique per format.
    PackageOwnedElsewhere,
    /// Whoever publishes lost their permission over the namespace while the
    /// publish was being stored; no version was.
    AccessLost,
    /// What a delete names doesn't exist in the namespace it goes through;
    /// the same whether the package, the version or neither does.
    NoSuchPackage,
    /// A delete of the package has started and not finished. One that failed
    /// part-way stays so until the delete is sent again.
    PackageBeingDeleted,
    /// The package's packument would be larger than `max_bytes`
    /// (`max_packument_bytes`). Only the full document carries every
    /// manifest whole, so the abbreviated one may still fit.
    PackumentTooLarge { max_bytes: u64 },
    /// A file's content does not hash to the digest its client declared.
    DigestMismatch,
    /// Storing the publish's new bytes would take the owner past
    /// `quota_bytes`. `needed_bytes` counts only what isn't already charged
    /// to the owner.
    QuotaExceeded {
        used_bytes: u64,
        needed_bytes: u64,
        quota_bytes: u64,
    },
}

impl Refused {
    /// 413 for an oversized packument as well, though it is the response that
    /// is too large: the request is valid and the server sound, so not a
    /// 5xx, which npm's fetch layer also retries, paying for the document
    /// again each time.
    ///
    /// 413 for the quota too, not core's 403 for an LFS upload over quota:
    /// the request is refused for its size against what the owner has left,
    /// and a 403 would read as a permission denial. The version cap is a 409
    /// instead: the request is fine in itself and its size is beside the
    /// point, it conflicts with the package's state, as a taken version does.
    pub fn status(&self) -> StatusCode {
        match self {
            Refused::BlobTooLarge { .. }
            | Refused::ManifestTooLarge { .. }
            | Refused::QuotaExceeded { .. }
            | Refused::PackumentTooLarge { .. } => StatusCode::PAYLOAD_TOO_LARGE,
            Refused::VersionExists
            | Refused::TooManyVersions { .. }
            | Refused::PackageOwnedElsewhere
            | Refused::PackageBeingDeleted => StatusCode::CONFLICT,
            Refused::NoSuchPackage => StatusCode::NOT_FOUND,
            Refused::AccessLost => StatusCode::FORBIDDEN,
            Refused::DigestMismatch => StatusCode::BAD_REQUEST,
        }
    }
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refused::BlobTooLarge { max_bytes } => write!(f, "file is larger than the {max_bytes}-byte limit"),
            Refused::ManifestTooLarge { size_bytes, max_bytes } => write!(
                f,
                "the version manifest takes {size_bytes} bytes stored, over the {max_bytes}-byte limit"
            ),
            Refused::VersionExists => f.write_str("this version is already published, and versions are immutable"),
            Refused::TooManyVersions { max_versions } => {
                write!(f, "this package already has the limit of {max_versions} versions")
            }
            Refused::PackageOwnedElsewhere => f.write_str("this package name is already taken by another namespace"),
            Refused::NoSuchPackage => f.write_str(NO_SUCH_PACKAGE),
            Refused::AccessLost => {
                f.write_str("nothing was published: the permission for it was taken away while it was being stored")
            }
            Refused::PackageBeingDeleted => f.write_str("this package is being deleted"),
            Refused::PackumentTooLarge { max_bytes } => {
                write!(f, "this package's metadata is larger than the {max_bytes}-byte limit")
            }
            Refused::DigestMismatch => f.write_str("the uploaded content does not match its declared digest"),
            Refused::QuotaExceeded {
                used_bytes,
                needed_bytes,
                quota_bytes,
            } => write!(
                f,
                "storage quota exceeded: {used_bytes} of {quota_bytes} bytes used, this publish needs {needed_bytes} more"
            ),
        }
    }
}

impl std::error::Error for Refused {}

/// A version names a blob the bucket doesn't hold, which no publish leaves
/// behind: the blob was removed, or the version was restored from a backup
/// without it. Not a [`Refused`], since the client did nothing wrong, but not
/// an internal error to it either: publishing the same bytes again or
/// restoring the blob fixes it.
#[derive(Debug)]
pub struct MissingBlob {
    pub sha256: String,
}

impl fmt::Display for MissingBlob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "blob {} is not in the bucket", self.sha256)
    }
}

impl std::error::Error for MissingBlob {}

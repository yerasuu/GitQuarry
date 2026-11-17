//! Refusals the client caused and can act on, as opposed to faults of this
//! server or its storage. They travel inside `anyhow::Error` like every other
//! failure in this crate and are never wrapped in context on the way out, so
//! an HTTP adapter finds one with `downcast_ref::<Refused>()` and answers with
//! [`Refused::status`]; any other error is a server fault.

use axum::http::StatusCode;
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
    /// The package name is already taken by another namespace (or by an
    /// entry that records no owner): names are unique per format.
    PackageOwnedElsewhere,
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
    /// 413 for the quota too, not core's 403 for an LFS upload over quota:
    /// the request is refused for its size against what the owner has left,
    /// and a 403 would read as a permission denial.
    pub fn status(&self) -> StatusCode {
        match self {
            Refused::BlobTooLarge { .. } | Refused::ManifestTooLarge { .. } | Refused::QuotaExceeded { .. } => {
                StatusCode::PAYLOAD_TOO_LARGE
            }
            Refused::VersionExists | Refused::PackageOwnedElsewhere => StatusCode::CONFLICT,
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
            Refused::PackageOwnedElsewhere => f.write_str("this package name is already taken by another namespace"),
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

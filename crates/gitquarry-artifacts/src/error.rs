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
    /// The version is already published; versions are immutable, so a
    /// retry gets the same answer.
    VersionExists,
}

impl Refused {
    pub fn status(&self) -> StatusCode {
        match self {
            Refused::BlobTooLarge { .. } => StatusCode::PAYLOAD_TOO_LARGE,
            Refused::VersionExists => StatusCode::CONFLICT,
        }
    }
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refused::BlobTooLarge { max_bytes } => write!(f, "file is larger than the {max_bytes}-byte limit"),
            Refused::VersionExists => f.write_str("this version is already published, and versions are immutable"),
        }
    }
}

impl std::error::Error for Refused {}

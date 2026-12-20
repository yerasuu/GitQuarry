//! The tracker loopback client lives in `gitquarry-core::tracker_client` so
//! any consumer of tracker over loopback (the webui today, the public API
//! area and the CLI later) sits on one client. This module keeps webui's
//! mapping of a typed [`TrackerRefusal`] onto [`AppError`].

pub use gitquarry_core::tracker_client::*;

use crate::webui::AppError;

/// What a failed tracker call becomes in a handler: a [`TrackerRefusal`]
/// keeps its message under the matching 4xx, anything else is a 500 that
/// [`AppError`] logs and answers with its generic sentence.
pub fn app_error(e: anyhow::Error) -> AppError {
    match e.downcast_ref::<TrackerRefusal>().map(|r| r.status) {
        Some(reqwest::StatusCode::NOT_FOUND) => AppError::not_found(e),
        Some(reqwest::StatusCode::FORBIDDEN) => AppError::forbidden(e),
        Some(_) => AppError::bad_request(e),
        None => AppError::from(e),
    }
}

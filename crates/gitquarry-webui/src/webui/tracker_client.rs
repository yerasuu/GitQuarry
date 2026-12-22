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

/// [`app_error`] for an edit that carried the version its form was rendered
/// with. A refusal because that version is stale goes back to `to` with a
/// notice instead of an error page: `to` is the page holding the form, which
/// renders the current values and version, so the edit can be made again.
pub fn edit_error(
    headers: &axum::http::HeaderMap,
    to: &str,
    locale: gitquarry_i18n::Locale,
    e: anyhow::Error,
) -> AppError {
    if e.downcast_ref::<TrackerRefusal>()
        .is_some_and(TrackerRefusal::is_edit_conflict)
    {
        let notice = gitquarry_i18n::shared::tracker::edit_conflict(locale);
        return AppError::flash_back(headers, to, anyhow::anyhow!("{notice}"));
    }
    app_error(e)
}

/// A form's hidden `version` field as an edit's `expected_version`: blank
/// when the page was rendered by a tracker that hands out no versions.
pub fn expected_version(field: String) -> Option<String> {
    (!field.is_empty()).then_some(field)
}

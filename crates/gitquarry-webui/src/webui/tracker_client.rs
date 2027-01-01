//! The tracker loopback client lives in `gitquarry-core::tracker_client` so
//! any consumer of tracker over loopback (the webui today, the public API
//! area and the CLI later) sits on one client. This module keeps webui's
//! mapping of a typed [`TrackerRefusal`] onto [`AppError`].

pub use gitquarry_core::tracker_client::*;

use crate::auth::web::login;
use crate::webui::{AppError, no_store};
use axum::http::HeaderMap;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::User;
use gitquarry_core::storage::remote::AccessLost;
use gitquarry_wire::tracker::{TrackerErrorCode, Viewer};
use reqwest::StatusCode;

/// Whom the session in `headers` makes the tracker's answers about `target`
/// for; nobody signed in is [`Viewer::public`]. The response is then kept out of
/// every cache ([`no_store`]).
pub async fn viewer(ctx: &AppContext, headers: &HeaderMap, target: &ResolvedRepo) -> Result<Viewer, AppError> {
    no_store::mark();
    match login::current_user(ctx, headers).await {
        Some(user) => viewer_for(ctx, &user, target).await,
        None => Ok(Viewer::public()),
    }
}

/// [`viewer`] for a handler that already has the signed-in user.
pub async fn viewer_for(ctx: &AppContext, me: &User, target: &ResolvedRepo) -> Result<Viewer, AppError> {
    Ok(access::session_viewer(ctx.backend().as_ref(), &ctx.cipher, me, &target.uid).await?)
}

/// What a failed tracker call becomes in a handler. A [`TrackerRefusal`]
/// keeps its message only where tracker wrote it for the requester: a 400,
/// 403 or 404, or a 409 that carries a code the user can act on (a stale
/// edit, a full cap). A 401 or an uncoded 409 is tracker's token layer
/// refusing this server's own internal token or wire version, a deploy fault
/// whose text is for the operator, so it is logged and the page shows
/// [`AppError`]'s generic sentence, as does any other failure.
pub fn app_error(e: anyhow::Error) -> AppError {
    let Some(refusal) = e.downcast_ref::<TrackerRefusal>() else {
        return AppError::from(e);
    };
    match (refusal.status, refusal.code) {
        (StatusCode::NOT_FOUND, _) => AppError::not_found(e),
        (StatusCode::FORBIDDEN, Some(TrackerErrorCode::Archived)) => {
            AppError::from(anyhow::Error::from(AccessLost::Archived))
        }
        (StatusCode::FORBIDDEN, _) => AppError::forbidden(e),
        (StatusCode::BAD_REQUEST, _) => AppError::bad_request(e),
        (StatusCode::CONFLICT, Some(code)) if code != TrackerErrorCode::Unknown => AppError::bad_request(e),
        _ => {
            tracing::error!(
                target: "gitquarry_webui::tracker_client",
                status = %refusal.status,
                code = ?refusal.code,
                error = %refusal.message,
                "gitquarry-tracker refused this server's call"
            );
            AppError::from(anyhow::anyhow!("gitquarry-tracker refused this server's call"))
        }
    }
}

/// [`app_error`] for an edit that carried the version its form was rendered
/// with. A refusal because that version is stale goes back to `to` with a
/// notice instead of an error page: `to` is the page holding the form, which
/// renders the current values and version, so the edit can be made again.
pub fn edit_error(headers: &HeaderMap, to: &str, locale: gitquarry_i18n::Locale, e: anyhow::Error) -> AppError {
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

//! Pages asked for under a name the repo had before a move.

use super::can_list_repo;
use crate::webui::AppError;
use crate::webui::compound_path::find_marker;
use crate::webui::escaping::url_encode;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use gitquarry_core::app::AppContext;
use gitquarry_core::domain::repo_redirect;
use gitquarry_core::validate;

/// The 301 to the same page of the repo that `path` named before it was moved,
/// `query` kept. `path` is what `<route>/{*repo}` captured for a name no repo
/// has: a repo's former name, alone or followed by
/// `<marker>/<branch>/<file>` (see [`crate::webui::compound_path`]; an empty
/// `marker` for a route that has no such form).
///
/// `None` unless the viewer may see the repo named by someone else
/// ([`can_list_repo`]) under the name it has now, so that anyone else gets the
/// page of a name nobody ever had: a redirect would tell them that a private
/// repo exists and what it is called. An unlisted one is open to whoever has
/// its address, and a rename is how that address is taken back, so knowing the
/// former one isn't enough.
pub(crate) async fn redirect(
    ctx: &AppContext,
    headers: &HeaderMap,
    route: &str,
    path: &str,
    marker: &[&str],
    query: Option<&str>,
) -> Result<Option<Response>, AppError> {
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let marker_at = find_marker(&segments, marker).filter(|at| *at > 0);
    for name_ends in [Some(segments.len()), marker_at].into_iter().flatten() {
        let Ok(former) = validate::sanitize_path(&segments[..name_ends].join("/")) else {
            continue;
        };
        let Some(moved) = repo_redirect::moved(ctx, &former).await? else {
            continue;
        };
        if !can_list_repo(ctx, headers, &moved.full_name, &moved.config).await? {
            return Ok(None);
        }
        let mut location = format!("{route}/{}", url_encode(&moved.full_name));
        for segment in &segments[name_ends..] {
            location.push('/');
            location.push_str(&url_encode(segment));
        }
        if let Some(query) = query.filter(|q| !q.is_empty()) {
            location.push('?');
            location.push_str(query);
        }
        return Ok(Some(
            (
                StatusCode::MOVED_PERMANENTLY,
                // A stored 301 would outlive the former name's reuse.
                [
                    (header::LOCATION, location),
                    (header::CACHE_CONTROL, "no-store".to_string()),
                ],
            )
                .into_response(),
        ));
    }
    Ok(None)
}

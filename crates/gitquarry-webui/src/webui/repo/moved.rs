//! Pages asked for under a name the repo had before a move.

use crate::webui::escaping::url_encode;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};

/// The 301 to the same page of the repo that is called `full_name` now
/// ([`super::Opened::Moved`]), `query` kept. `rest` is what `<route>/{*repo}` captured
/// after the former name: `<marker>/<branch>/<file>` (see
/// [`crate::webui::compound_path`]), or nothing.
pub(crate) fn redirect(route: &str, full_name: &str, rest: &[&str], query: Option<&str>) -> Response {
    let mut location = format!("{route}/{}", url_encode(full_name));
    for segment in rest {
        location.push('/');
        location.push_str(&url_encode(segment));
    }
    if let Some(query) = query.filter(|q| !q.is_empty()) {
        location.push('?');
        location.push_str(query);
    }
    (
        StatusCode::MOVED_PERMANENTLY,
        // A stored 301 would outlive the former name's reuse.
        [
            (header::LOCATION, location),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
    )
        .into_response()
}

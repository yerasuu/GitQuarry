//! How a listing says that it is incomplete. The listings between processes
//! and `/_api/pulls` answer a bare JSON array, which has no room for a field,
//! so the count travels in a header a reader that predates it ignores.

use axum::http::{HeaderMap, HeaderValue};
use axum::response::Response;

/// How many stored records a listing left out because they were read and
/// decrypted but couldn't be parsed. Only sent when there is one.
pub const UNREADABLE_HEADER: &str = "x-gitquarry-unreadable";

/// The records a listing could read, for whoever shows them to a person.
/// Never decide a write on one: a record counted in [`Self::unreadable`]
/// exists and may hold anything.
#[derive(Debug, Clone)]
pub struct PartialListing<T> {
    pub items: Vec<T>,
    /// Records left out because they couldn't be parsed, or for accounts and
    /// groups because they couldn't be read at all. Nothing about them is
    /// known, so it counts them whatever filter narrowed `items`.
    pub unreadable: usize,
}

/// `response` with [`UNREADABLE_HEADER`], untouched when `count` is zero.
pub fn with_unreadable(mut response: Response, count: usize) -> Response {
    if count > 0 {
        response
            .headers_mut()
            .insert(UNREADABLE_HEADER, HeaderValue::from(count));
    }
    response
}

/// What [`with_unreadable`] put in `headers`. Zero without the header, which
/// is also what a sender that predates it answers, and for a malformed one.
pub fn unreadable_in(headers: &HeaderMap) -> usize {
    headers
        .get(UNREADABLE_HEADER)
        .and_then(|value| value.to_str().ok()?.parse().ok())
        .unwrap_or(0)
}

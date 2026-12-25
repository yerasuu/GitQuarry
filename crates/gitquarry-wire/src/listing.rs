//! How a listing says that it is incomplete. The listings between processes
//! and `/_api/pulls` answer a bare JSON array, which has no room for a field,
//! so the count travels in a header a reader that predates it ignores.

use axum::http::{HeaderMap, HeaderValue};
use axum::response::Response;

/// How many stored records a listing left out because they were read and
/// decrypted but couldn't be parsed. Only sent when there is one.
pub const UNREADABLE_HEADER: &str = "x-gitquarry-unreadable";

/// How many records a listing left out because it is too long to send whole.
/// Only sent when there is one.
pub const OMITTED_HEADER: &str = "x-gitquarry-omitted";

/// Where the next page of a listing begins: only its records with a number
/// below this one are left. Sent with [`OMITTED_HEADER`] by a sender that takes
/// `before=`; without it, asking for that would get the same page again.
pub const NEXT_BEFORE_HEADER: &str = "x-gitquarry-next-before";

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
pub fn with_unreadable(response: Response, count: usize) -> Response {
    with_count(response, UNREADABLE_HEADER, count)
}

/// `response` with [`OMITTED_HEADER`], untouched when `count` is zero.
pub fn with_omitted(response: Response, count: usize) -> Response {
    with_count(response, OMITTED_HEADER, count)
}

/// `response` with [`NEXT_BEFORE_HEADER`], untouched without a next page.
pub fn with_next_before(mut response: Response, before: Option<u64>) -> Response {
    if let Some(before) = before {
        response
            .headers_mut()
            .insert(NEXT_BEFORE_HEADER, HeaderValue::from(before));
    }
    response
}

fn with_count(mut response: Response, header: &'static str, count: usize) -> Response {
    if count > 0 {
        response.headers_mut().insert(header, HeaderValue::from(count));
    }
    response
}

/// What [`with_unreadable`] put in `headers`. Zero without the header, which
/// is also what a sender that predates it answers, and for a malformed one.
pub fn unreadable_in(headers: &HeaderMap) -> usize {
    count_in(headers, UNREADABLE_HEADER)
}

/// [`unreadable_in`] for what [`with_omitted`] put there.
pub fn omitted_in(headers: &HeaderMap) -> usize {
    count_in(headers, OMITTED_HEADER)
}

/// What [`with_next_before`] put in `headers`. `None` for a malformed one too.
pub fn next_before_in(headers: &HeaderMap) -> Option<u64> {
    number_in(headers, NEXT_BEFORE_HEADER)
}

fn count_in(headers: &HeaderMap, header: &str) -> usize {
    number_in(headers, header).unwrap_or(0)
}

fn number_in<T: std::str::FromStr>(headers: &HeaderMap, header: &str) -> Option<T> {
    headers.get(header)?.to_str().ok()?.parse().ok()
}

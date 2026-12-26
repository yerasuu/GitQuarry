//! The address a client reached this server at, as its request tells it, for
//! the absolute URLs an answer carries.
//!
//! The server speaks no TLS, so the scheme is always what the reverse proxy in
//! front of it says in `X-Forwarded-Proto`.

use axum::http::{HeaderMap, header};

/// The scheme the client used, by `X-Forwarded-Proto`: that of the first hop
/// if each proxy of a chain added its own (`https, http`), since that one faced
/// the client. `None` if the header is missing or names neither `http` nor
/// `https`, so its text never ends up in a URL.
///
/// A client can forge it. That only changes what the same client is answered.
pub fn forwarded_proto(headers: &HeaderMap) -> Option<&'static str> {
    let sent = headers.get("x-forwarded-proto")?.to_str().ok()?;
    let first = sent.split(',').next()?.trim();
    ["https", "http"]
        .into_iter()
        .find(|scheme| first.eq_ignore_ascii_case(scheme))
}

/// Scheme and host, with no trailing slash. `http` when the proxy names no
/// scheme, which is wrong behind one that terminates TLS. `None` without a
/// `Host`.
pub fn base_url(headers: &HeaderMap) -> Option<String> {
    let host = headers.get(header::HOST)?.to_str().ok()?;
    Some(format!("{}://{host}", forwarded_proto(headers).unwrap_or("http")))
}

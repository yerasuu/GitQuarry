//! Tells `composer.js` that the server took a text, so that the draft it keeps
//! in the browser is only dropped then: a submit can also end in the login
//! page, in an error or in the page it came from with a notice, and after a
//! full-page submit the script cannot see which.
//!
//! The script names the submit in the form's URL (`?draft=<id>`) and the answer
//! to an accepted one sets a cookie with that name, which `app.js` reads, and
//! clears, on whatever page comes next.

use super::{cookies, flash};
use axum::extract::Request;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;

/// Long enough for a slow page to load after the redirect.
const RECEIPT_SECS: i64 = 300;

pub(crate) async fn middleware(req: Request, next: Next) -> Response {
    let receipt = (req.method() == Method::POST)
        .then(|| draft_id(req.uri().query()?))
        .flatten()
        .map(|id| cookies::script_cookie(req.headers(), &format!("gq_draft_{id}"), "1", RECEIPT_SECS));
    let mut response = next.run(req).await;
    if let Some((name, cookie)) = receipt
        && accepted(&response)
        && let Ok(cookie) = HeaderValue::from_str(&cookie)
    {
        response.headers_mut().append(name, cookie);
    }
    response
}

/// The id ends up in a `Set-Cookie` name, so only letters and digits pass.
fn draft_id(query: &str) -> Option<String> {
    let (_, id) = form_urlencoded::parse(query.as_bytes()).find(|(name, _)| name == "draft")?;
    ((1..=32).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric())).then(|| id.into_owned())
}

/// Every form with a Markdown editor answers a write it made with a redirect,
/// and one it refused with a page, a redirect carrying an error notice or, when
/// the session is over, a redirect to the login page.
fn accepted(response: &Response) -> bool {
    let headers = response.headers();
    let to_login = headers
        .get(header::LOCATION)
        .is_none_or(|to| to.as_bytes().starts_with(b"/_login"));
    let refused = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .any(|cookie| cookie.to_str().is_ok_and(flash::is_error_cookie));
    response.status() == StatusCode::SEE_OTHER && !to_login && !refused
}

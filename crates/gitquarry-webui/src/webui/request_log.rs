//! One `debug` line per request the web port answers, git and the APIs
//! included, under the target `webui::request`.
//!
//! The headers and the query are never logged: they carry the session, the
//! credentials, `/_bootstrap`'s token and the identity provider's code. No
//! route takes a secret in its path, but clients put one there (`npm logout`
//! deletes `/-/user/token/<token>`), hence [`shown_path`].

use axum::extract::Request;
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;
use std::time::Instant;
use tracing::{Level, debug, enabled};

const TARGET: &str = "webui::request";

/// Shorter than any token GitQuarry makes (a prefix and 40 hex digits, or 48
/// hex digits) and longer than a uid (32), which has to stay readable. A
/// commit or LFS hash can't be told from a token, so it goes too.
const SECRET_LEN: usize = 40;

/// Bounds a line whose length the client picks.
const MAX_PATH_CHARS: usize = 256;

/// Goes outside every other layer, so that the line has the status the client
/// gets and the time all of them took.
pub(super) async fn middleware(request: Request, next: Next) -> Response {
    if !enabled!(target: TARGET, Level::DEBUG) {
        return next.run(request).await;
    }
    let mut line = Line {
        method: request.method().clone(),
        path: shown_path(request.uri().path()),
        started: Instant::now(),
        status: None,
    };
    let response = next.run(request).await;
    line.status = Some(response.status().as_u16());
    response
}

/// Logs on drop because hyper drops the request of a client that leaves
/// before the answer, which is then logged without a `status`.
struct Line {
    method: Method,
    path: String,
    started: Instant,
    status: Option<u16>,
}

impl Drop for Line {
    fn drop(&mut self) {
        let elapsed_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        debug!(
            target: TARGET,
            method = %self.method,
            // `?` escapes what a terminal would act on.
            path = ?self.path,
            status = self.status,
            elapsed_ms,
            "request"
        );
    }
}

/// `path` with every run of [`SECRET_LEN`] or more token characters that has
/// a digit in it replaced, and cut at [`MAX_PATH_CHARS`].
fn shown_path(path: &str) -> String {
    let is_token_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    let mut shown = String::new();
    for piece in path.split_inclusive(|c| !is_token_char(c)) {
        let run = piece.trim_end_matches(|c| !is_token_char(c));
        if run.len() >= SECRET_LEN && run.contains(|c: char| c.is_ascii_digit()) {
            shown.push_str("[redacted]");
            shown.push_str(&piece[run.len()..]);
        } else {
            shown.push_str(piece);
        }
    }
    if let Some((cut, _)) = shown.char_indices().nth(MAX_PATH_CHARS) {
        shown.truncate(cut);
        shown.push_str("...");
    }
    shown
}

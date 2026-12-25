//! The loopback-IPC transport wrapper every core↔optional-module pair
//! shares verbatim: the `X-Internal-Token` header + [`crate::WIRE_VERSION_HEADER`]
//! pair every outbound call carries, and the axum middleware every loopback
//! listener enforces them with. Extracted here (not duplicated per crate)
//! after near-identical copies accumulated across `gitquarry-core::internal_api`
//! and each optional module's own `core_client.rs` — nothing about the wire
//! shape changes, this only stops the same ~40 lines from being free to
//! drift out of sync.

use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use std::net::IpAddr;
use std::time::Duration;
use subtle::{Choice, ConstantTimeEq};

/// Header carrying the shared secret every loopback call authenticates
/// with — same value every existing copy already used.
pub const INTERNAL_TOKEN_HEADER: &str = "x-internal-token";

/// The `internal_token` values a loopback listener accepts: the current one,
/// and during a rotation the one it replaces, so the processes of a pair can
/// be restarted one at a time (`docs/secret-rotation.md`). What a process
/// sends is always the current one, never this.
///
/// No `Debug`, so it can't end up in a log.
#[derive(Clone)]
pub struct AcceptedTokens {
    current: String,
    previous: Option<String>,
}

impl AcceptedTokens {
    pub fn new(current: String, previous: Option<String>) -> Self {
        AcceptedTokens { current, previous }
    }

    /// Constant-time over the token bytes, so a caller probing the loopback
    /// port can't recover a secret byte by byte from response timing. Both
    /// tokens are always compared, so the timing doesn't tell which matched.
    pub fn matches(&self, headers: &HeaderMap) -> bool {
        let Some(got) = headers.get(INTERNAL_TOKEN_HEADER) else {
            return false;
        };
        let got = got.as_bytes();
        let current = got.ct_eq(self.current.as_bytes());
        let previous = self
            .previous
            .as_ref()
            .map_or(Choice::from(0), |previous| got.ct_eq(previous.as_bytes()));
        bool::from(current | previous)
    }
}

/// `true` unless the caller's `gitquarry-wire` build doesn't match this
/// one's [`crate::WIRE_PROTOCOL_VERSION`] — checked so a mismatch surfaces
/// as one clear error at the door instead of a confusing serde failure deep
/// inside whichever route happens to get called first after a partial
/// upgrade (one side of a pair redeployed, not both).
pub fn wire_version_matches(headers: &HeaderMap) -> bool {
    headers
        .get(crate::WIRE_VERSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u32>().ok())
        .is_some_and(|got| got == crate::WIRE_PROTOCOL_VERSION)
}

/// Loopback peers are on the same host, so a connect that takes longer than
/// this means the peer is wedged or the address is wrong, not a slow network.
pub const LOOPBACK_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// Bounds a whole loopback call. A tracker request does a handful of S3
/// round trips and may call back into core; past this the peer is hung, and
/// without a bound one hung peer holds every webui request that reaches it.
pub const LOOPBACK_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// [`LOOPBACK_REQUEST_TIMEOUT`] for the one call that isn't short: core
/// answers a fork from a peer once it has fetched the whole repo, for which
/// it gives git ten minutes, and uploaded it. The fork goes on in core past
/// this; only the answer is lost.
pub const FORK_REQUEST_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// reqwest drops `Authorization` when a redirect leaves the host, but knows
/// nothing of [`INTERNAL_TOKEN_HEADER`] and would send it to any `Location`.
/// An error rather than `Policy::none`, because core's public proxy routes
/// relay what a module answers and would pass the redirect to the browser.
fn refuse_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| attempt.error("internal calls don't follow redirects"))
}

/// The HTTP client for a core<->module loopback leg, with
/// [`LOOPBACK_CONNECT_TIMEOUT`] and [`LOOPBACK_REQUEST_TIMEOUT`] applied:
/// a request that exceeds either fails with `reqwest::Error::is_timeout`.
/// It ignores the environment's proxy settings: a proxy would read
/// `internal_token` in clear, and couldn't reach this host's loopback anyway.
/// A redirect fails the request with `reqwest::Error::is_redirect`.
///
/// # Errors
///
/// When reqwest can't build its client (its TLS backend failing to load).
pub fn loopback_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(LOOPBACK_CONNECT_TIMEOUT)
        .timeout(LOOPBACK_REQUEST_TIMEOUT)
        .no_proxy()
        .redirect(refuse_redirects())
        .build()
}

/// The HTTP client for a loopback leg whose bodies run to gigabytes
/// (`gitquarry-artifacts`' packages), with only [`LOOPBACK_CONNECT_TIMEOUT`].
/// A total timeout would cut a large transfer that is still moving, and
/// reqwest's `read_timeout` can't stand in for an inactivity timeout: until
/// the response headers arrive it is one fixed deadline from the start of
/// the request, so it would cut a slow upload too. The caller must bound
/// inactivity itself. Ignores the environment's proxy settings and
/// fails on a redirect, like [`loopback_client`].
///
/// # Errors
///
/// When reqwest can't build its client (its TLS backend failing to load).
pub fn streaming_loopback_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(LOOPBACK_CONNECT_TIMEOUT)
        .no_proxy()
        .redirect(refuse_redirects())
        .build()
}

/// Whether `url`'s host is this one: `localhost` or an IP in the loopback
/// range, never another name, since that could resolve anywhere.
pub fn is_loopback_url(url: &reqwest::Url) -> bool {
    url.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    })
}

/// Logs a warning when calls to `url`, the value of the config key `key`,
/// would put the internal secret on a network in clear: `http://` to a host
/// other than this one. A value that isn't a URL is let through in silence,
/// for whoever dials it to refuse.
pub fn warn_cleartext_url(key: &str, url: &str) {
    if let Ok(url) = reqwest::Url::parse(url)
        && url.scheme() == "http"
        && !is_loopback_url(&url)
    {
        // Only the host: the URL may hold credentials.
        tracing::warn!(
            host = url.host_str().unwrap_or_default(),
            "{key} is not loopback: it is plain HTTP and requests carry the internal secret, \
             so only use it over a private network, or switch to https:// (TLS)"
        );
    }
}

/// How long [`report_wire_mismatch`] waits for a peer that starts at the same
/// time, and how often it asks meanwhile.
const PEER_STARTS_WITHIN: Duration = Duration::from_secs(60);
const PEER_ASKED_EVERY: Duration = Duration::from_secs(1);

/// Logs an error if `peer`, the other side of a loopback pair, was built at
/// another [`crate::WIRE_PROTOCOL_VERSION`]. For a process to run detached as
/// it starts: each refuses the other's calls anyway, but without this nothing
/// says so until the first one, or until someone asks core's `/_readyz`. It
/// never stops the process, since the two sides of an upgrade restart one
/// after the other.
///
/// `url` can be any path of the peer behind [`require_internal_token`], routed
/// or not: only its 409 matters. Gives up on a peer that doesn't answer within
/// a minute.
pub async fn report_wire_mismatch(peer: &'static str, url: String, internal_token: String) {
    let Ok(http) = loopback_client() else {
        return;
    };
    let answer = async {
        loop {
            if let Ok(response) = http.get(&url).signed(&internal_token).send().await {
                return response.status();
            }
            tokio::time::sleep(PEER_ASKED_EVERY).await;
        }
    };
    if tokio::time::timeout(PEER_STARTS_WITHIN, answer).await == Ok(StatusCode::CONFLICT) {
        tracing::error!(
            peer,
            wire_version = crate::WIRE_PROTOCOL_VERSION,
            "{peer} runs another wire protocol version, so every call between it and this process is refused: \
             deploy core and its modules from one release"
        );
    }
}

#[derive(Serialize)]
struct ApiError<'a> {
    error: &'a str,
}

/// `body` as JSON at `status`. A body that fails to serialize goes out as
/// `{}` under the same status.
pub fn json_response<T: Serialize>(status: StatusCode, body: &T) -> Response {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    (status, [(axum::http::header::CONTENT_TYPE, "application/json")], bytes).into_response()
}

/// A JSON `{"error": "..."}` body at `status` — the shape every existing
/// `/_internal/*`-style error response already used, standardized here so
/// a client's JSON-error-body parse works uniformly regardless of which
/// layer rejected the request.
pub fn json_error(status: StatusCode, message: &str) -> Response {
    json_response(status, &ApiError { error: message })
}

/// The middleware every loopback listener in this codebase layers onto its
/// router: reject with 401 on an `X-Internal-Token` missing or not in
/// `accepted`, 409 on a wire-version mismatch, otherwise pass through unchanged.
pub async fn require_internal_token(accepted: &AcceptedTokens, req: Request, next: Next) -> Response {
    if !accepted.matches(req.headers()) {
        return json_error(StatusCode::UNAUTHORIZED, "missing or invalid internal token");
    }
    if !wire_version_matches(req.headers()) {
        return json_error(
            StatusCode::CONFLICT,
            "wire protocol version mismatch — the two sides of this loopback call were built from different versions, redeploy both",
        );
    }
    next.run(req).await
}

/// Adds the [`INTERNAL_TOKEN_HEADER`] + [`crate::WIRE_VERSION_HEADER`] pair
/// every outbound loopback call needs — the one-liner every `core_client.rs`
/// repeated at every single call site before this existed.
pub trait SignedRequestBuilderExt {
    fn signed(self, internal_token: &str) -> Self;
}

impl SignedRequestBuilderExt for reqwest::RequestBuilder {
    fn signed(self, internal_token: &str) -> Self {
        self.header(INTERNAL_TOKEN_HEADER, internal_token)
            .header(crate::WIRE_VERSION_HEADER, crate::WIRE_PROTOCOL_VERSION)
    }
}

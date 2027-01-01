//! What one client may cost `/_api/v1` (decision #144): a request rate per
//! token, a rate of failed authentications per client address, and the
//! `RateLimit-*` fields that tell a client where it stands, as
//! [draft-ietf-httpapi-ratelimit-headers-06](https://datatracker.ietf.org/doc/html/draft-ietf-httpapi-ratelimit-headers-06)
//! names them.
//!
//! The values come from `[api]` in `gitquarry.toml`
//! ([`crate::config::ApiSection`]); each has a ceiling here that no
//! configuration raises, so a typo'd extra zero can't open the server up.
//!
//! Counters live in memory, in fixed one-minute windows, and a restart
//! clears them, as with the federation limiter (decision #69) and
//! [`crate::app::GitRateLimiter`]. A fixed window lets a client spend up to
//! twice its rate across a window boundary; in exchange each key costs one
//! counter instead of a timestamp per request, and the `RateLimit-Reset` a
//! client reads is the moment its whole quota comes back.
//!
//! Decision #144 also asks for a path on log, blame and search over repos
//! above a size threshold: `[api] path_required_above_mib`, read through
//! [`ApiLimits::path_required_above_bytes`]. The code endpoints that walk a
//! whole repo refuse an empty `path` with `invalid_parameter` past it.
//!
//! A batch (`POST /_api/v1/batch`, [`super::batch`]) counts once, and
//! each read it dispatches counts once more, as the request of its own it
//! stands for: N reads cost N + 1, so batching never stretches a token's
//! rate. A read past it answers its own `rate_limited` entry.
//!
//! Each code read has a cap of its own below the response cap, so a large
//! file or diff comes back cut and flagged `truncated` instead of refused
//! as `response_too_large`: [`MAX_BLOB_BYTES`], [`MAX_DIFF_BYTES`],
//! [`MAX_DIFF_FILES`], [`MAX_SEARCH_SCAN_BYTES`] and
//! [`MAX_SEARCH_LINE_BYTES`]; a cross-repo search stops at
//! [`MAX_SEARCH_REPOS`] and answers a cursor for the rest.

use super::error::{ApiError, ErrorCode};
use super::token_version::{self, VersionSlot};
use crate::app::AppContext;
use crate::auth::domain::pat;
use crate::auth::token_permissions::Risk;
use crate::config::ApiSection;
use crate::copy_slots::{COPY_QUEUE_WAIT, TooManyCopies};
use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{Extensions, HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;
// The same clock as `std`'s in a running server; a test can pause tokio's, so
// that a window doesn't end under it however slow the machine is.
use tokio::time::Instant;

pub const REQUESTS_PER_MINUTE_CEILING: u32 = 1200;
pub const FAILED_AUTH_PER_MINUTE_CEILING: u32 = 300;
pub const MAX_RESPONSE_BYTES_CEILING: u32 = 8 * 1024 * 1024;
/// Floor on `[api] max_response_bytes`, far above any error body, so a cap
/// set too low still lets the API say what went wrong.
pub const MIN_RESPONSE_BYTES: u32 = 4096;
pub const PATH_REQUIRED_ABOVE_MIB_CEILING: u32 = 64 * 1024;

/// Most bytes of file content one blob answer holds, before JSON escaping;
/// half of `[api] max_response_bytes` when that is lower.
pub const MAX_BLOB_BYTES: usize = 512 * 1024;
/// Most bytes of a file git is asked for to answer one blob read, so a line
/// range deep in a huge file is cut there rather than read whole.
pub const MAX_BLOB_READ_BYTES: u64 = 8 * 1024 * 1024;
/// Most bytes of unified patch one diff answer holds, as [`MAX_BLOB_BYTES`].
pub const MAX_DIFF_BYTES: usize = 512 * 1024;
/// Most files one diff answer lists.
pub const MAX_DIFF_FILES: usize = 1000;
/// Most bytes of `git grep` output one search reads, across every page
/// before the one asked for; matches past it are not reachable and the
/// answer says `truncated`.
pub const MAX_SEARCH_SCAN_BYTES: u64 = 4 * 1024 * 1024;
/// Most bytes of one matching line a search answers with.
pub const MAX_SEARCH_LINE_BYTES: usize = 512;
/// Most repos one cross-repo search (`GET /_api/v1/search`) examines. Each
/// costs a few small storage reads and never a git process; past it the
/// answer is what was found, with a `next_cursor` that resumes at the next
/// repo, so a token naming many repos pages through them instead of one
/// request reading them all.
pub const MAX_SEARCH_REPOS: usize = 25;

/// Most file changes one commit made through the API holds.
pub const MAX_COMMIT_CHANGES: usize = 100;
/// Most bytes of one file a commit writes, once decoded.
pub const MAX_COMMIT_FILE_BYTES: usize = 1024 * 1024;
/// Most bytes of the JSON body of one commit request, contents included.
pub const MAX_COMMIT_BODY_BYTES: usize = 8 * 1024 * 1024;

const WINDOW: Duration = Duration::from_secs(60);

/// Keys one table holds at most. Token keys are bounded by the tokens that
/// exist, but failure keys are client addresses, which a client with a
/// large address block mints at will. Past this [`Windows::hit`] refuses a
/// new key as if it were over its limit, so a fresh address's failed
/// attempts are refused rather than left unlimited, while
/// [`Windows::peek`] still answers a missing key as fresh: a full table
/// must not refuse a valid token it was never asked to count.
const MAX_KEYS: usize = 100_000;

/// Where one key stands in its current window, as the `RateLimit-*` fields
/// report it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Quota {
    limit: u32,
    remaining: u32,
    reset: u64,
    exceeded: bool,
}

impl Quota {
    /// Whether the request this quota was read for was refused.
    pub(crate) fn exceeded(&self) -> bool {
        self.exceeded
    }

    /// Whole seconds until the window ends.
    pub(crate) fn reset(&self) -> u64 {
        self.reset
    }

    /// Writes `RateLimit-Limit`, `RateLimit-Remaining`, `RateLimit-Reset`
    /// and `RateLimit-Policy`, and on a `429` a `Retry-After` for the same
    /// moment as `RateLimit-Reset`, which the draft asks for when both are
    /// sent. A `Retry-After` already there stays: the refusal came from a
    /// limit other than the token's, with a window of its own.
    fn write_headers(&self, headers: &mut HeaderMap, refused: bool) {
        headers.insert("ratelimit-limit", HeaderValue::from(self.limit));
        headers.insert("ratelimit-remaining", HeaderValue::from(self.remaining));
        headers.insert("ratelimit-reset", HeaderValue::from(self.reset));
        if let Ok(policy) = HeaderValue::from_str(&format!("{};w={}", self.limit, WINDOW.as_secs())) {
            headers.insert("ratelimit-policy", policy);
        }
        if refused {
            headers
                .entry(header::RETRY_AFTER)
                .or_insert(HeaderValue::from(self.reset));
        }
    }
}

#[derive(Debug)]
struct Window {
    started: Instant,
    count: u32,
}

#[derive(Debug, Default)]
struct Table {
    by_key: HashMap<String, Window>,
    last_sweep: Option<Instant>,
}

#[derive(Debug, Default)]
pub(crate) struct Windows {
    inner: Mutex<Table>,
}

/// Whole seconds until `started`'s window ends, rounded up so a client that
/// waits that long is never early.
fn seconds_left(started: Instant, now: Instant) -> u64 {
    let left = WINDOW.saturating_sub(now.duration_since(started));
    left.as_secs() + u64::from(left.subsec_nanos() > 0)
}

impl Windows {
    /// A poisoned lock only means another request panicked mid-update; the
    /// counters are still a valid, if slightly off, limit.
    fn lock(&self) -> MutexGuard<'_, Table> {
        let mut table = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        // At most once per window, so the map holds only keys seen in about
        // the last two windows.
        if table.last_sweep.is_none_or(|last| now.duration_since(last) >= WINDOW) {
            table
                .by_key
                .retain(|_, window| now.duration_since(window.started) < WINDOW);
            table.last_sweep = Some(now);
        }
        table
    }

    /// Counts one request against `key` if it is under `max`; a refused
    /// request is not counted, so a client at its limit gets its full
    /// quota back when the window ends.
    pub(crate) fn hit(&self, key: &str, max: u32) -> Quota {
        let mut table = self.lock();
        let now = Instant::now();
        if !table.by_key.contains_key(key) && table.by_key.len() >= MAX_KEYS {
            return full_table(max);
        }
        let window = table
            .by_key
            .entry(key.to_string())
            .or_insert(Window { started: now, count: 0 });
        if now.duration_since(window.started) >= WINDOW {
            *window = Window { started: now, count: 0 };
        }
        let exceeded = window.count >= max;
        if !exceeded {
            window.count += 1;
        }
        Quota {
            limit: max,
            remaining: max.saturating_sub(window.count),
            reset: seconds_left(window.started, now),
            exceeded,
        }
    }

    /// Where `key` stands, counting nothing. `exceeded` means a [`Self::hit`]
    /// now would be refused.
    pub(crate) fn peek(&self, key: &str, max: u32) -> Quota {
        let table = self.lock();
        let now = Instant::now();
        match table.by_key.get(key) {
            Some(window) if now.duration_since(window.started) < WINDOW => Quota {
                limit: max,
                remaining: max.saturating_sub(window.count),
                reset: seconds_left(window.started, now),
                exceeded: window.count >= max,
            },
            Some(_) | None => fresh(max),
        }
    }

    /// Takes back one [`Self::hit`] on `key` in its current window, for a
    /// request counted before its outcome was known that turned out not to
    /// be one this table limits.
    pub(crate) fn refund(&self, key: &str) {
        let mut table = self.lock();
        let now = Instant::now();
        if let Some(window) = table.by_key.get_mut(key)
            && now.duration_since(window.started) < WINDOW
        {
            window.count = window.count.saturating_sub(1);
        }
    }
}

fn fresh(max: u32) -> Quota {
    Quota {
        limit: max,
        remaining: max,
        reset: WINDOW.as_secs(),
        exceeded: false,
    }
}

fn full_table(max: u32) -> Quota {
    Quota {
        limit: max,
        remaining: 0,
        reset: WINDOW.as_secs(),
        exceeded: true,
    }
}

/// The most days a token may live by what it can do, each no longer than the
/// one before.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TokenMaxima {
    /// `None` only when the operator lifted it; the others can't be.
    any: Option<u32>,
    pub(crate) sensitive: u32,
    administration: u32,
}

impl TokenMaxima {
    pub(crate) fn of(section: &ApiSection) -> Self {
        let any = match section.max_token_lifetime_days {
            None => Some(pat::DEFAULT_MAX_LIFETIME_DAYS),
            Some(0) => None,
            Some(days) => Some(days.min(pat::MAX_LIFETIME_DAYS)),
        };
        let sensitive = section
            .max_sensitive_token_lifetime_days
            .unwrap_or(pat::DEFAULT_SENSITIVE_MAX_LIFETIME_DAYS)
            .clamp(1, any.unwrap_or(pat::MAX_LIFETIME_DAYS));
        let administration = section
            .max_admin_token_lifetime_days
            .unwrap_or(pat::DEFAULT_ADMIN_MAX_LIFETIME_DAYS)
            .clamp(1, sensitive);
        TokenMaxima {
            any,
            sensitive,
            administration,
        }
    }

    /// The most days any token may be asked for.
    pub(crate) fn longest(self) -> u32 {
        self.any.unwrap_or(pat::MAX_LIFETIME_DAYS)
    }
}

/// The API's limits and their counters, one per process, held by
/// [`crate::app::AppContext::api_limits`].
#[derive(Debug)]
pub struct ApiLimits {
    requests_per_minute: u32,
    failed_auth_per_minute: u32,
    max_page_size: u32,
    max_response_bytes: usize,
    path_required_above_bytes: u64,
    token_maxima: TokenMaxima,
    by_token: Windows,
    failures_by_client: Windows,
}

impl ApiLimits {
    /// Limits from `section`. A value outside its range is brought inside
    /// it here as well as refused by [`crate::config::Config::load_from`],
    /// so a section built in code can't exceed a ceiling either.
    pub fn new(section: &ApiSection) -> Self {
        ApiLimits {
            requests_per_minute: section.requests_per_minute.clamp(1, REQUESTS_PER_MINUTE_CEILING),
            failed_auth_per_minute: section.failed_auth_per_minute.clamp(1, FAILED_AUTH_PER_MINUTE_CEILING),
            max_page_size: section.max_page_size.clamp(1, super::cursor::MAX_LIMIT),
            max_response_bytes: usize::try_from(
                section
                    .max_response_bytes
                    .clamp(MIN_RESPONSE_BYTES, MAX_RESPONSE_BYTES_CEILING),
            )
            .unwrap_or(usize::MAX),
            path_required_above_bytes: u64::from(section.path_required_above_mib.min(PATH_REQUIRED_ABOVE_MIB_CEILING))
                * 1024
                * 1024,
            token_maxima: TokenMaxima::of(section),
            by_token: Windows::default(),
            failures_by_client: Windows::default(),
        }
    }

    /// Counts one request by the token with this uid. Keyed by uid, never
    /// by secret, so nothing secret sits in memory and every spelling of
    /// the `Authorization` header that opens the token shares its quota.
    pub(crate) fn hit_token(&self, token_uid: &str) -> Quota {
        self.by_token.hit(token_uid, self.requests_per_minute)
    }

    /// Counts one missing or refused credential from `client`.
    pub(crate) fn record_failure(&self, client: &str) -> Quota {
        self.failures_by_client.hit(client, self.failed_auth_per_minute)
    }

    /// The most bytes one response body holds; a batch's whole answer
    /// included.
    pub(crate) fn max_response_bytes(&self) -> usize {
        self.max_response_bytes
    }

    pub(crate) fn max_page_size(&self) -> u32 {
        self.max_page_size
    }

    /// Bytes of a response body a code read may fill with file content or
    /// patch text: half the response cap, leaving room for JSON escaping
    /// and the rest of the answer.
    pub(crate) fn content_budget(&self, ceiling: usize) -> usize {
        ceiling.min(self.max_response_bytes / 2)
    }

    /// Object store size past which a log or search needs a `path`.
    pub(crate) fn path_required_above_bytes(&self) -> u64 {
        self.path_required_above_bytes
    }

    /// The operator maximum on a personal access token's lifetime, in days;
    /// `None` only when `[api] max_token_lifetime_days` is an explicit `0`;
    /// absent, it is [`crate::auth::domain::pat::DEFAULT_MAX_LIFETIME_DAYS`].
    pub fn max_token_lifetime_days(&self) -> Option<u32> {
        self.token_maxima.any
    }

    /// The most days a token whose permissions are of this `risk` may be given:
    /// [`Self::max_token_lifetime_days`], or the lower maximum of a riskier
    /// one, which there always is.
    pub fn max_token_lifetime_days_for(&self, risk: Risk) -> Option<u32> {
        match risk {
            Risk::Normal => self.token_maxima.any,
            Risk::Sensitive => Some(self.token_maxima.sensitive),
            Risk::Administration => Some(self.token_maxima.administration),
        }
    }

    /// Where `client` stands on failed credentials; checked before a token
    /// is looked up, so a client past it costs no storage read.
    pub(crate) fn failures(&self, client: &str) -> Quota {
        self.failures_by_client.peek(client, self.failed_auth_per_minute)
    }
}

impl Default for ApiLimits {
    fn default() -> Self {
        ApiLimits::new(&ApiSection::default())
    }
}

/// The address failed credentials are counted against, resolved as
/// git-smart-HTTP resolves it for its anonymous limit (`trust_forwarded_for`,
/// see #20). Served without `ConnectInfo`, every client falls into one
/// shared bucket: the limit then gets stricter, never absent.
///
/// An IPv6 address counts as its /64, since one host is routinely handed a
/// whole /64 and could otherwise start over at every address in it. An
/// IPv4-mapped IPv6 address, which a dual-stack listener reports for an
/// IPv4 client, counts as that IPv4 address.
pub fn client(ctx: &AppContext, headers: &HeaderMap, extensions: &Extensions) -> String {
    let socket = extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED), |info| info.0.ip());
    let key = crate::git::http::client_key(ctx, headers, socket);
    match key.parse::<IpAddr>().ok().as_ref().map(IpAddr::to_canonical) {
        Some(IpAddr::V6(v6)) => format!("{}/64", Ipv6Addr::from(u128::from(v6) & !u128::from(u64::MAX))),
        Some(IpAddr::V4(v4)) => v4.to_string(),
        None => key,
    }
}

pub(crate) fn rate_limited(message: &'static str) -> ApiError {
    ApiError::new(ErrorCode::RateLimited, message)
        .with_hint("wait the seconds `Retry-After` gives, then retry; `RateLimit-Remaining` counts what is left")
}

/// The `429` for an account past
/// [`MISSES_PER_MINUTE`](crate::auth::username_lookups::MISSES_PER_MINUTE).
pub fn too_many_unknown_names(retry_after: u64) -> Response {
    let refusal = ApiError::new(ErrorCode::RateLimited, "too many names that match no account")
        .with_hint("wait the seconds `Retry-After` gives, then retry with a name you know exists");
    ([(header::RETRY_AFTER, HeaderValue::from(retry_after))], refusal).into_response()
}

/// The `429` for a fork that got no slot
/// ([`TooManyCopies`](crate::copy_slots::TooManyCopies)). A copy ends when it
/// ends, so `Retry-After` is only how long the next try may wait in turn.
pub(crate) fn too_many_copies(refused: &TooManyCopies) -> Response {
    let refusal = ApiError::new(ErrorCode::RateLimited, refused.to_string())
        .with_hint("wait the seconds `Retry-After` gives, then retry; copies already running go on");
    (
        [(header::RETRY_AFTER, HeaderValue::from(COPY_QUEUE_WAIT.as_secs()))],
        refusal,
    )
        .into_response()
}

/// A response extension for a body [`middleware`] leaves uncapped: a
/// release asset, whose size has its own cap where it was uploaded and
/// which must not be held in memory, and the OpenAPI document, whose size
/// the build fixes.
#[derive(Clone, Copy)]
pub(crate) struct Streamed;

/// Where [`super::auth::ApiPrincipal`] leaves the token's quota for
/// [`middleware`] to report. Set at most once per request.
#[derive(Clone, Default)]
pub(crate) struct TokenQuota(Arc<OnceLock<Quota>>);

impl TokenQuota {
    pub(crate) fn set(&self, quota: Quota) {
        // A second principal in one request would be counted twice; the
        // first quota is the one its headers already describe.
        let _ = self.0.set(quota);
    }
}

/// Caps every `/_api/v1` response body at `[api] max_response_bytes`, and
/// puts the `RateLimit-*` fields and `X-GitQuarry-Token-Version` on every
/// response for an accepted token.
/// A response without one (missing or refused credentials, an unknown
/// route) carries none, so a caller learns nothing about any token's
/// budget; only a `429` from the failed-credential limit adds `Retry-After`.
///
/// The cap buffers the body, which costs nothing for the JSON endpoints
/// that build theirs in memory anyway. A response marked [`Streamed`] is
/// passed through uncapped and unbuffered.
pub(crate) async fn middleware(State(ctx): State<Arc<AppContext>>, mut request: Request, next: Next) -> Response {
    let client = client(&ctx, request.headers(), request.extensions());
    let slot = TokenQuota::default();
    request.extensions_mut().insert(slot.clone());
    let version = VersionSlot::default();
    request.extensions_mut().insert(version.clone());
    let response = next.run(request).await;
    let mut response = if response.extensions().get::<Streamed>().is_some() {
        response
    } else {
        capped(response, ctx.api_limits.max_response_bytes).await
    };
    // A 401 may follow a first authentication, as a token revoked while its
    // request's body was arriving does: by then there is no valid token.
    if response.status() != StatusCode::UNAUTHORIZED
        && let Some(version) = version.get()
    {
        response.headers_mut().insert(token_version::HEADER, version);
    }
    let refused = response.status() == StatusCode::TOO_MANY_REQUESTS;
    match slot.0.get() {
        Some(quota) => quota.write_headers(response.headers_mut(), refused),
        None if refused => {
            let wait = ctx.api_limits.failures(&client).reset;
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(wait));
        }
        None => {}
    }
    response
}

async fn capped(response: Response, max: usize) -> Response {
    let (parts, body) = response.into_parts();
    match axum::body::to_bytes(body, max).await {
        Ok(bytes) => Response::from_parts(parts, Body::from(bytes)),
        Err(e) => {
            if over_limit(&e) {
                ApiError::new(
                    ErrorCode::ResponseTooLarge,
                    "the answer is larger than this server sends at once",
                )
                .with_hint("ask for fewer items with `limit`, or for a narrower path")
                .into_response()
            } else {
                ApiError::internal(&anyhow::Error::new(e)).into_response()
            }
        }
    }
}

/// Whether `error`, from reading a body under a byte limit, is that limit
/// being reached rather than the body failing.
pub(super) fn over_limit(error: &axum::Error) -> bool {
    std::iter::successors(Some(error as &(dyn std::error::Error + 'static)), |err| err.source())
        .any(|err| err.is::<http_body_util::LengthLimitError>())
}

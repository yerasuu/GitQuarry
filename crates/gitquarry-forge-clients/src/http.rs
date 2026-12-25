//! The HTTP layer every forge call goes through: rate limits, retries,
//! write pacing and conditional GETs, per GitHub's REST guidance
//! (`docs/external-mirror-concept.md` §9.4). Adapters build their requests
//! (auth header, media type) and hand them to [`ForgeHttp::send`]; nothing
//! here knows a provider's URL layout.

use crate::lane::{Lane, lane};
use reqwest::header::HeaderMap;
use reqwest::{Method, StatusCode};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::Instant;
use tracing::warn;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// Asset transfers run for as long as their size needs, so they have no
/// whole-request timeout of their own (see [`transfer_timeout`]); a peer
/// that stops sending for this long is dropped instead.
const TRANSFER_STALL: Duration = Duration::from_secs(60);
/// The slowest rate an asset transfer is given time for. 2 GiB at this
/// rate is a little over two hours.
const MIN_TRANSFER_RATE: u64 = 256 * 1024;
/// GitHub's floor for a rate-limited answer that names no wait of its own.
const UNNAMED_LIMIT_WAIT: Duration = Duration::from_secs(60);
const FIRST_BACKOFF: Duration = Duration::from_secs(1);
/// Upper bound on a wait taken from a header, so a hostile `retry-after`
/// can't overflow the `SystemTime` it is turned into.
const LONGEST_WAIT: Duration = Duration::from_secs(86_400);

/// Largest JSON answer read into memory. A forge page is a few hundred KiB at
/// most; the cap stops a hostile or broken one from filling the server's RAM
/// inside the 15 s request timeout.
const MAX_JSON_BYTES: usize = 16 * 1024 * 1024;
/// Largest slice of an error body kept for the error message.
const MAX_ERROR_BYTES: usize = 64 * 1024;

/// How hard a client presses on a forge. Public so the sync can pass its
/// own bound and tests can collapse the waits.
#[derive(Debug, Clone)]
pub struct Pacing {
    /// Gap between the end of one modifying request and the start of the
    /// next; GitHub asks for at least a second.
    pub min_write_gap: Duration,
    /// Attempts per request, the first included; 0 counts as 1.
    pub max_attempts: u32,
    /// The longest all the waits of one request may block the caller
    /// together. A rate limit asking for more comes back as [`ForgeError::RateLimited`] so the sweep can
    /// postpone this mirror instead of holding up the others.
    pub max_inline_wait: Duration,
}

impl Default for Pacing {
    fn default() -> Self {
        Pacing {
            min_write_gap: Duration::from_secs(1),
            max_attempts: 4,
            max_inline_wait: Duration::from_secs(60),
        }
    }
}

/// The answer to a GET sent with `If-None-Match`.
#[derive(Debug)]
pub enum Conditional<T> {
    /// 304: what the caller holds under that ETag is still current.
    NotModified,
    Fresh {
        value: T,
        etag: Option<String>,
    },
}

/// What a forge request failed with. Adapters return it inside
/// `anyhow::Error`, so a caller that needs to tell a rate limit apart
/// downcasts with `err.downcast_ref::<ForgeError>()`.
#[derive(Debug)]
#[non_exhaustive]
pub enum ForgeError {
    /// The forge refused for rate reasons and the wait is longer than
    /// [`Pacing::max_inline_wait`], or the attempts ran out. Also a server
    /// error whose `Retry-After` is longer than that: the caller holds off
    /// the same way.
    RateLimited { until: SystemTime },
    /// A non-success answer. `body` is the whole line (URL, status and
    /// response body) with the token already redacted, since a hostile
    /// forge can echo the `Authorization` header back.
    Status { status: u16, body: String },
    /// The request never got an answer (connect, timeout, read).
    Transport(String),
}

impl std::fmt::Display for ForgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ForgeError::RateLimited { until } => {
                let secs = until.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
                write!(f, "forge rate limit, retry at unix time {secs}")
            }
            ForgeError::Status { body, .. } => f.write_str(body),
            ForgeError::Transport(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ForgeError {}

/// The `rel="next"` URL of a `Link` header, as GitHub paginates. The URL
/// comes from the server: a caller checks it stays on its own API base
/// before following it.
pub fn next_link(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(reqwest::header::LINK)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .find_map(|part| {
            let (target, params) = part.trim().split_once(';')?;
            let is_next = params
                .split(';')
                .any(|p| matches!(p.trim(), "rel=\"next\"" | "rel=next"));
            let url = target.trim().strip_prefix('<')?.strip_suffix('>')?;
            is_next.then(|| url.to_string())
        })
}

/// Reads at most `cap` bytes of `resp`'s body; the flag says more was left.
async fn read_capped(mut resp: reqwest::Response, cap: usize) -> reqwest::Result<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        let room = cap - out.len();
        if chunk.len() > room {
            out.extend_from_slice(&chunk[..room]);
            return Ok((out, true));
        }
        out.extend_from_slice(&chunk);
    }
    Ok((out, false))
}

/// Deserializes a 2xx body, failing once it passes [`MAX_JSON_BYTES`].
pub(crate) async fn read_json<T: serde::de::DeserializeOwned>(resp: reqwest::Response, url: &str) -> anyhow::Result<T> {
    use anyhow::Context;
    if resp.content_length().is_some_and(|len| len > MAX_JSON_BYTES as u64) {
        anyhow::bail!("{url} answered with more than {MAX_JSON_BYTES} bytes");
    }
    let (body, truncated) = read_capped(resp, MAX_JSON_BYTES)
        .await
        .with_context(|| format!("{url} body could not be read"))?;
    if truncated {
        anyhow::bail!("{url} answered with more than {MAX_JSON_BYTES} bytes");
    }
    serde_json::from_slice(&body).with_context(|| format!("{url} returned malformed JSON"))
}

/// Which answers [`ForgeHttp::send`] hands back instead of turning them
/// into a [`ForgeError::Status`].
#[derive(Clone, Copy)]
pub(crate) enum Expect {
    Success,
    /// A 3xx too, for an asset download the caller follows by hand.
    SuccessOrRedirect,
}

/// How long a modifying request keeps its token's turn.
#[derive(Clone, Copy)]
enum Turn {
    UntilAnswered,
    /// Only until it starts: an asset's body may take hours to upload, and
    /// every mirror with the same token would wait for it.
    UntilSent,
}

/// The whole-request timeout of a transfer of `bytes`: one stall window
/// plus the time [`MIN_TRANSFER_RATE`] needs, so a peer trickling a few
/// bytes per minute cannot hold the sweep forever.
pub(crate) fn transfer_timeout(bytes: u64) -> Duration {
    TRANSFER_STALL.saturating_add(Duration::from_secs(bytes / MIN_TRANSFER_RATE))
}

/// `url` without its query and fragment, for an error message: the query
/// of a CDN's signed URL is the credential that opens it.
pub(crate) fn without_query(url: &reqwest::Url) -> String {
    format!("{}{}", url.origin().ascii_serialization(), url.path())
}

pub(crate) struct ForgeHttp {
    client: reqwest::Client,
    /// [`Self::client`] without the whole-request timeout, for asset
    /// bodies; each request sets [`transfer_timeout`] for its size.
    transfer: reqwest::Client,
    token: String,
    /// Held by every request, reads too, until the head of its answer is
    /// in, so the ones that share a token go out one at a time, as GitHub's
    /// secondary limits require. Asset uploads let go of it earlier.
    lane: Arc<Lane>,
    pacing: Pacing,
}

enum Step {
    Done(Result<reqwest::Response, ForgeError>),
    /// Worth another attempt after `wait`; `err` is what the caller gets
    /// if no attempt is left.
    Retry {
        wait: Duration,
        err: ForgeError,
    },
}

impl ForgeHttp {
    pub(crate) fn new(api_base: &str, token: &str, pacing: Pacing) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            // No redirect following. The instance's host allowlist is what
            // decides where a mirror may make this server open connections;
            // a 302 from an allowed host would otherwise pick a different
            // destination — including one inside the network the server
            // sits in — after that check already passed.
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let transfer = reqwest::Client::builder()
            .connect_timeout(REQUEST_TIMEOUT)
            .read_timeout(TRANSFER_STALL)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(ForgeHttp {
            client,
            transfer,
            token: token.to_string(),
            lane: lane(api_base, token)?,
            pacing,
        })
    }

    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    pub(crate) fn request(&self, method: Method, url: &str) -> reqwest::RequestBuilder {
        self.client.request(method, url)
    }

    /// Sends `req`, retrying rate limits and transient failures within the
    /// [`Pacing`] bounds. `Ok` only for a 2xx, or a 304 to a request that
    /// carries `If-None-Match`.
    ///
    /// A POST or a merge PUT is never retried after it may have reached the
    /// forge (a timeout, a 5xx): creating a PR or a comment twice, or
    /// merging on a request whose answer was lost, is worse than failing
    /// this tick. Rate-limit answers are retried for every method,
    /// since the forge refused them before acting.
    pub(crate) async fn send(&self, req: reqwest::RequestBuilder) -> Result<reqwest::Response, ForgeError> {
        self.send_on(&self.client, req, Expect::Success, Turn::UntilAnswered)
            .await
    }

    /// [`Self::send`] on the transfer client, for a request whose body or
    /// answer is an asset. A streamed body cannot be replayed, so such a
    /// request gets one attempt whatever [`Pacing::max_attempts`] says.
    pub(crate) async fn send_transfer(
        &self,
        req: reqwest::RequestBuilder,
        expect: Expect,
    ) -> Result<reqwest::Response, ForgeError> {
        self.send_on(&self.transfer, req, expect, Turn::UntilSent).await
    }

    /// One GET of a URL a forge redirected to, built here so no caller can
    /// add the token to it: the target is a CDN whose signed query is the
    /// whole credential. The connection goes to `pinned` and nowhere else,
    /// with no proxy, while `Host`, SNI and certificate checks keep the
    /// URL's host. A 2xx or 3xx is `Ok`; anything else is an error that
    /// names the URL without its query and leaves the body out.
    pub(crate) async fn fetch_without_credentials(
        &self,
        url: reqwest::Url,
        pinned: &[std::net::SocketAddr],
        user_agent: &str,
        timeout: Duration,
    ) -> Result<reqwest::Response, ForgeError> {
        let shown = without_query(&url);
        let mut builder = reqwest::Client::builder()
            .connect_timeout(REQUEST_TIMEOUT)
            .read_timeout(TRANSFER_STALL)
            .redirect(reqwest::redirect::Policy::none())
            // A proxy would resolve the name itself and connect wherever
            // that lands, past the addresses checked for `pinned`.
            .no_proxy();
        // An IP literal is dialled as written, and `pinned` is that address.
        if let Some(domain) = url.domain() {
            builder = builder.resolve_to_addrs(domain, pinned);
        }
        let client = builder
            .build()
            .map_err(|e| ForgeError::Transport(format!("{shown}: building the client: {e}")))?;
        let resp = client
            .get(url)
            .header(reqwest::header::USER_AGENT, user_agent)
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| ForgeError::Transport(format!("{shown}: {}", e.without_url())))?;
        let status = resp.status();
        if status.is_success() || status.is_redirection() {
            return Ok(resp);
        }
        // There is one attempt per hop, so a rate limit is already out of
        // them however short its wait.
        let held =
            rate_limit_wait(status, resp.headers(), "", 1).or_else(|| self.unavailable_wait(status, resp.headers()));
        if let Some(wait) = held {
            warn!(url = %shown, status = status.as_u16(), wait_secs = wait.as_secs(), "forge download held off");
            return Err(ForgeError::RateLimited {
                until: SystemTime::now() + wait,
            });
        }
        Err(ForgeError::Status {
            status: status.as_u16(),
            body: format!("{shown} returned {status}"),
        })
    }

    async fn send_on(
        &self,
        client: &reqwest::Client,
        req: reqwest::RequestBuilder,
        expect: Expect,
        turn: Turn,
    ) -> Result<reqwest::Response, ForgeError> {
        let mut next = req.build().map_err(|e| ForgeError::Transport(e.to_string()))?;
        let method = next.method().clone();
        let url = next.url().to_string();
        let repeatable = is_repeatable(&method, next.url().path());
        let conditional = next.headers().contains_key(reqwest::header::IF_NONE_MATCH);
        let max_attempts = self.pacing.max_attempts.max(1);
        let mut attempt = 0u32;
        let mut waited = Duration::ZERO;
        loop {
            attempt = attempt.saturating_add(1);
            let replay = next.try_clone();
            let outcome = self.execute_paced(client, next, &method, turn).await;
            let step = match outcome {
                Ok(resp) if resp.status() == StatusCode::NOT_MODIFIED && !conditional => {
                    Step::Done(Err(ForgeError::Status {
                        status: StatusCode::NOT_MODIFIED.as_u16(),
                        body: crate::redact(&format!("{url} answered 304 to an unconditional request"), &self.token),
                    }))
                }
                Ok(resp) => self.classify(resp, expect, repeatable, &url, attempt).await,
                Err(e) => self.classify_transport(&e, repeatable, attempt),
            };
            match step {
                Step::Done(result) => return result,
                Step::Retry { wait, err } => {
                    // The budget is per send, not per wait: three 60 s
                    // `retry-after`s would otherwise hold a sweep for minutes.
                    waited = waited.saturating_add(wait);
                    let Some(again) =
                        replay.filter(|_| attempt < max_attempts && waited <= self.pacing.max_inline_wait)
                    else {
                        return Err(err);
                    };
                    warn!(%url, attempt, ?wait, error = %err, "retrying forge request");
                    tokio::time::sleep(wait).await;
                    next = again;
                }
            }
        }
    }

    /// [`Self::send`] with `If-None-Match: etag` when the caller holds one.
    pub(crate) async fn send_conditional(
        &self,
        req: reqwest::RequestBuilder,
        etag: Option<&str>,
    ) -> Result<Conditional<reqwest::Response>, ForgeError> {
        let req = match etag {
            Some(tag) => req.header(reqwest::header::IF_NONE_MATCH, tag),
            None => req,
        };
        let resp = self.send(req).await?;
        if resp.status() == StatusCode::NOT_MODIFIED {
            return Ok(Conditional::NotModified);
        }
        let etag = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        Ok(Conditional::Fresh { value: resp, etag })
    }

    async fn execute_paced(
        &self,
        client: &reqwest::Client,
        req: reqwest::Request,
        method: &Method,
        turn: Turn,
    ) -> reqwest::Result<reqwest::Response> {
        let mut last = self.lane.lock().await;
        if matches!(*method, Method::GET | Method::HEAD) {
            return client.execute(req).await;
        }
        if let Some(prev) = *last {
            tokio::time::sleep_until(prev + self.pacing.min_write_gap).await;
        }
        if matches!(turn, Turn::UntilSent) {
            *last = Some(Instant::now());
            drop(last);
            let result = client.execute(req).await;
            *self.lane.lock().await = Some(Instant::now());
            return result;
        }
        let result = client.execute(req).await;
        *last = Some(Instant::now());
        result
    }

    async fn classify(
        &self,
        resp: reqwest::Response,
        expect: Expect,
        repeatable: bool,
        url: &str,
        attempt: u32,
    ) -> Step {
        let status = resp.status();
        let redirect_ok = matches!(expect, Expect::SuccessOrRedirect) && status.is_redirection();
        if status.is_success() || status == StatusCode::NOT_MODIFIED || redirect_ok {
            return Step::Done(Ok(resp));
        }
        let headers = resp.headers().clone();
        // A truncated error body still explains the failure; the cap only
        // keeps a hostile forge from streaming megabytes into the message.
        let body = read_capped(resp, MAX_ERROR_BYTES)
            .await
            .map(|(bytes, _)| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        if let Some(wait) = rate_limit_wait(status, &headers, &body, attempt) {
            let until = SystemTime::now() + wait;
            warn!(%url, status = status.as_u16(), wait_secs = wait.as_secs(), "forge rate limit");
            let err = ForgeError::RateLimited { until };
            if wait > self.pacing.max_inline_wait {
                return Step::Done(Err(err));
            }
            return Step::Retry { wait, err };
        }
        let err = ForgeError::Status {
            status: status.as_u16(),
            body: crate::redact(&format!("{url} returned {status}: {body}"), &self.token),
        };
        if status.is_server_error() {
            // Nothing is sent here, so this holds for a POST too.
            if let Some(wait) = self.unavailable_wait(status, &headers) {
                warn!(%url, status = status.as_u16(), wait_secs = wait.as_secs(), "forge unavailable");
                return Step::Done(Err(ForgeError::RateLimited {
                    until: SystemTime::now() + wait,
                }));
            }
            if repeatable {
                let named = retry_after(&headers).unwrap_or_default();
                return self.retry(err, named.clamp(backoff_wait(attempt), LONGEST_WAIT));
            }
        }
        Step::Done(Err(err))
    }

    /// The wait of a server error whose `Retry-After` is over the inline
    /// budget: a plain status error would let the next sync ask again before
    /// the forge said it could answer.
    fn unavailable_wait(&self, status: StatusCode, headers: &HeaderMap) -> Option<Duration> {
        let named = retry_after(headers).filter(|_| status.is_server_error())?;
        (named > self.pacing.max_inline_wait).then(|| named.min(LONGEST_WAIT))
    }

    fn classify_transport(&self, e: &reqwest::Error, repeatable: bool, attempt: u32) -> Step {
        let err = ForgeError::Transport(crate::redact(&e.to_string(), &self.token));
        // A connect failure means nothing was sent, so even a POST is safe
        // to repeat; any later failure may have landed.
        if repeatable || e.is_connect() {
            return self.retry(err, backoff_wait(attempt));
        }
        Step::Done(Err(err))
    }

    fn retry(&self, err: ForgeError, wait: Duration) -> Step {
        if wait > self.pacing.max_inline_wait {
            return Step::Done(Err(err));
        }
        Step::Retry { wait, err }
    }
}

/// The wait after failed attempt number `attempt` (from 1) that names none.
fn backoff_wait(attempt: u32) -> Duration {
    FIRST_BACKOFF.saturating_mul(2u32.saturating_pow(attempt.saturating_sub(1)))
}

/// Whether a request that may have reached the forge can be sent again.
/// A POST creates something, and a merge (GitHub and GitLab take it as a
/// PUT) can't be undone, so a 5xx that hid a success must not repeat it.
fn is_repeatable(method: &Method, path: &str) -> bool {
    match *method {
        Method::POST => false,
        Method::PUT => !path.ends_with("/merge"),
        _ => true,
    }
}

/// The wait `retry-after` names, in seconds or as the date it ends (RFC 9110
/// section 10.2.3); zero for a date already past.
fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(secs) = value.parse() {
        return Some(Duration::from_secs(secs));
    }
    let at = u64::try_from(crate::stamp::http_date_to_unix(value)?).ok()?;
    let at = UNIX_EPOCH.checked_add(Duration::from_secs(at))?;
    Some(at.duration_since(SystemTime::now()).unwrap_or(Duration::ZERO))
}

/// How long a rate-limited answer asks to wait, or `None` if this isn't
/// one. A 403 is also what a token without the scope gets, so a 403 counts
/// only with a rate-limit header or a "rate limit" message (GitHub, Gitea);
/// a 429 always does.
///
/// Never shorter than [`backoff_wait`]: a `retry-after: 0`, or a reset this
/// machine's clock already counts as past (a few seconds of skew against
/// the forge), would otherwise send every attempt at once into a limit
/// that is still on, which GitHub answers with a longer one.
fn rate_limit_wait(status: StatusCode, headers: &HeaderMap, body: &str, attempt: u32) -> Option<Duration> {
    if status != StatusCode::TOO_MANY_REQUESTS && status != StatusCode::FORBIDDEN {
        return None;
    }
    if let Some(wait) = retry_after(headers) {
        return Some(wait.clamp(backoff_wait(attempt), LONGEST_WAIT));
    }
    let number = |name: &str| headers.get(name)?.to_str().ok()?.trim().parse::<u64>().ok();
    // GitHub names them `x-ratelimit-*`; GitLab drops the prefix and sends
    // the reset as an epoch too.
    let quota =
        |suffix: &str| number(&format!("x-ratelimit-{suffix}")).or_else(|| number(&format!("ratelimit-{suffix}")));
    if quota("remaining") == Some(0) {
        let reset = quota("reset").and_then(|secs| UNIX_EPOCH.checked_add(Duration::from_secs(secs)));
        let wait = reset.map_or(UNNAMED_LIMIT_WAIT, |at| {
            at.duration_since(SystemTime::now()).unwrap_or(Duration::ZERO)
        });
        return Some(wait.clamp(backoff_wait(attempt), LONGEST_WAIT));
    }
    if status == StatusCode::TOO_MANY_REQUESTS || body.to_ascii_lowercase().contains("rate limit") {
        let wait = UNNAMED_LIMIT_WAIT.saturating_mul(2u32.saturating_pow(attempt - 1));
        return Some(wait.min(LONGEST_WAIT));
    }
    None
}

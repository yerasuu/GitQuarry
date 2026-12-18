//! The HTTP side: one `reqwest` client per run, every URL built from
//! segments and query pairs (each percent-encoded by `Url`, never by string
//! concatenation), and every non-2xx answer turned into an [`Error`].

use crate::cli::WriteArgs;
use crate::config::{Credentials, Token};
use crate::error::{Error, Result};
use crate::output::Output;
use reqwest::header::{AUTHORIZATION, CONTENT_LENGTH, HeaderValue, RETRY_AFTER};
use reqwest::{Method, Response, StatusCode, Url, redirect};
use serde_json::Value;
use std::fmt;
use std::str::FromStr;
use std::time::{Duration, Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Between two reads of a response, not for the whole of it: a large asset
/// download may take any time as long as bytes keep coming.
const READ_TIMEOUT: Duration = Duration::from_secs(120);
/// The longest `Retry-After` a read waits out by itself; past it the 429 is
/// reported so the caller can decide.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(30);
/// How much of an error answer is read; the API's error bodies are tiny,
/// and a proxy's error page needs no more to be recognised.
const MAX_ERROR_BODY: usize = 64 * 1024;
const IDEMPOTENCY_HEADER: &str = "idempotency-key";

/// A repo as `namespace/name`, any number of namespace segments. Checked
/// only as far as building a URL needs: no empty, `.` or `..` segment, which
/// would make the path name another endpoint. Everything else is the
/// server's to judge.
#[derive(Debug, Clone)]
pub struct RepoName(String);

impl RepoName {
    fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split('/')
    }
}

impl FromStr for RepoName {
    type Err = String;

    fn from_str(raw: &str) -> std::result::Result<RepoName, String> {
        let trimmed = raw.trim().trim_matches('/');
        if trimmed.is_empty() || trimmed.split('/').any(|s| s.is_empty() || s == "." || s == "..") {
            return Err(format!("`{raw}` is not a repo name; write it as namespace/name"));
        }
        Ok(RepoName(trimmed.to_string()))
    }
}

impl fmt::Display for RepoName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

pub struct Client {
    http: reqwest::Client,
    host: Url,
    auth: HeaderValue,
    out: Output,
}

impl Client {
    /// # Errors
    ///
    /// `config` for a token that can't be an HTTP header value, or a client
    /// the TLS stack can't build.
    pub fn new(credentials: &Credentials, out: Output) -> Result<Client> {
        Client::with_token(credentials.host.clone(), &credentials.token, out)
    }

    pub fn with_token(host: Url, token: &Token, out: Output) -> Result<Client> {
        let mut auth = HeaderValue::from_str(&format!("Bearer {}", token.expose()))
            .map_err(|_| Error::config("the token holds characters an HTTP header can't carry"))?;
        auth.set_sensitive(true);
        let http = reqwest::Client::builder()
            .user_agent(concat!("gq/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            .redirect(same_origin_redirects())
            .build()
            .map_err(|e| Error::config(format!("cannot set up the HTTP client: {e}")))?;
        Ok(Client { http, host, auth, out })
    }

    /// `<host>/_api/v1/<segments>`, each segment percent-encoded.
    pub fn url(&self, segments: &[&str]) -> Result<Url> {
        let mut url = self.host.clone();
        url.path_segments_mut()
            .map_err(|()| Error::config(format!("{} can't take a path", self.host)))?
            .pop_if_empty()
            .extend(["_api", "v1"])
            .extend(segments);
        Ok(url)
    }

    /// [`Self::url`] with the repo's own segments after `segments`, for the
    /// endpoints still addressed by name until they move to uids
    /// ([`Self::repo_resource`], kb #426).
    pub fn repo_url(&self, segments: &[&str], repo: &RepoName) -> Result<Url> {
        let mut url = self.url(segments)?;
        url.path_segments_mut()
            .map_err(|()| Error::config(format!("{} can't take a path", self.host)))?
            .extend(repo.segments());
        Ok(url)
    }

    /// `<host>/_api/v1/repos/<uid>/<segments>`: a repo resource, the uid
    /// looked up by name with `GET /repos?full_name=`, since the API
    /// addresses repos by uid alone (kb #426). Each command looks its repo
    /// up once.
    ///
    /// # Errors
    ///
    /// `not_found` for a name the token can't read, as the server answers a
    /// uid it can't see; whatever the lookup itself fails with.
    pub async fn repo_resource(&self, repo: &RepoName, segments: &[&str]) -> Result<Url> {
        let mut lookup = self.url(&["repos"])?;
        lookup.query_pairs_mut().append_pair("full_name", &repo.0);
        let page = self.get(lookup).await?;
        let uid = match page["items"].as_array().map(Vec::as_slice) {
            Some([]) => return Err(Error::repo_not_found(repo)),
            Some([item]) => item["uid"].as_str(),
            _ => None,
        }
        .ok_or_else(|| Error::invalid_response(format!("looking up {repo} answered no single repo uid")))?;
        let mut url = self.url(&["repos", uid])?;
        url.path_segments_mut()
            .map_err(|()| Error::config(format!("{} can't take a path", self.host)))?
            .extend(segments);
        Ok(url)
    }

    /// The JSON a `GET` answers. A 429 is waited out once when its
    /// `Retry-After` is short; reads are safe to repeat, writes never are.
    pub async fn get(&self, url: Url) -> Result<Value> {
        let response = self.send(self.request(Method::GET, url.clone())).await?;
        let response = match retry_wait(&response) {
            Some(wait) => {
                self.out
                    .trace(&format!("rate limited; retrying in {}s", wait.as_secs()));
                tokio::time::sleep(wait).await;
                self.send(self.request(Method::GET, url)).await?
            }
            None => response,
        };
        json(checked(response).await?).await
    }

    /// A JSON write: `body` (none sends an empty one), `?dry_run=true` under
    /// `--dry-run`, and an `Idempotency-Key`, the caller's or a fresh one.
    pub async fn write(&self, method: Method, mut url: Url, body: Option<&Value>, write: &WriteArgs) -> Result<Value> {
        if write.dry_run {
            url.query_pairs_mut().append_pair("dry_run", "true");
        }
        let mut request = self
            .request(method, url)
            .header(IDEMPOTENCY_HEADER, idempotency_key(write)?);
        if let Some(body) = body {
            request = request.json(body);
        }
        json(checked(self.send(request).await?).await?).await
    }

    /// A write whose body is `file`, streamed; `len` is sent as
    /// `Content-Length` so the server can refuse an oversized file before
    /// any of it is sent. A dry run sends no body, only `len` as `?size=`, so
    /// the server checks the real size against its cap all the same.
    pub async fn upload(&self, mut url: Url, file: tokio::fs::File, len: u64, write: &WriteArgs) -> Result<Value> {
        if write.dry_run {
            url.query_pairs_mut()
                .append_pair("dry_run", "true")
                .append_pair("size", &len.to_string());
        }
        let mut request = self
            .request(Method::POST, url)
            .header(IDEMPOTENCY_HEADER, idempotency_key(write)?);
        if !write.dry_run {
            request = request.header(CONTENT_LENGTH, len).body(reqwest::Body::from(file));
        }
        json(checked(self.send(request).await?).await?).await
    }

    /// A successful `GET` response, for the caller to stream its body.
    pub async fn download(&self, url: Url) -> Result<Response> {
        checked(self.send(self.request(Method::GET, url)).await?).await
    }

    /// Any request, for `gq api`: the body of a 2xx answer as sent.
    pub async fn raw(&self, method: Method, url: Url, body: Option<Vec<u8>>, key: Option<String>) -> Result<Vec<u8>> {
        let mut request = self.request(method, url);
        if let Some(key) = key {
            request = request.header(IDEMPOTENCY_HEADER, header_value(&key)?);
        }
        if let Some(body) = body {
            request = request
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body);
        }
        let response = checked(self.send(request).await?).await?;
        Ok(response.bytes().await.map_err(|e| Error::network(chain(&e)))?.to_vec())
    }

    fn request(&self, method: Method, url: Url) -> reqwest::RequestBuilder {
        self.out.trace(&format!("> {method} {url}"));
        self.http.request(method, url).header(AUTHORIZATION, self.auth.clone())
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<Response> {
        let started = Instant::now();
        let response = request.send().await.map_err(|e| Error::network(chain(&e)))?;
        self.out.trace(&format!(
            "< {} in {} ms",
            response.status(),
            started.elapsed().as_millis()
        ));
        Ok(response)
    }
}

/// Appends the pairs whose value is given, each percent-encoded; leaves
/// the URL alone when there are none, so it never ends in a bare `?`.
pub fn append_query(url: &mut Url, pairs: &[(&str, Option<&str>)]) {
    if pairs.iter().all(|(_, value)| value.is_none()) {
        return;
    }
    let mut query = url.query_pairs_mut();
    for (key, value) in pairs {
        if let Some(value) = value {
            query.append_pair(key, value);
        }
    }
}

/// Follows a redirect only within the origin the request started on, so the
/// token is never sent to another host, port or scheme.
fn same_origin_redirects() -> redirect::Policy {
    redirect::Policy::custom(|attempt| {
        let same = attempt
            .previous()
            .first()
            .is_some_and(|first| first.origin() == attempt.url().origin());
        if attempt.previous().len() > 5 {
            attempt.error("too many redirects")
        } else if same {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

fn retry_wait(response: &Response) -> Option<Duration> {
    if response.status() != StatusCode::TOO_MANY_REQUESTS {
        return None;
    }
    let seconds = retry_after(response)?.parse::<u64>().ok()?;
    let wait = Duration::from_secs(seconds.max(1));
    (wait <= MAX_RETRY_WAIT).then_some(wait)
}

fn retry_after(response: &Response) -> Option<String> {
    response
        .headers()
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

async fn checked(mut response: Response) -> Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let retry_after = retry_after(&response);
    let mut body = Vec::new();
    while body.len() < MAX_ERROR_BODY {
        match response.chunk().await {
            Ok(Some(chunk)) => body.extend_from_slice(&chunk),
            // A body that breaks off still leaves the status to report.
            Ok(None) | Err(_) => break,
        }
    }
    if status.is_redirection() {
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("?");
        return Err(Error::http(status.as_u16(), &body, retry_after).with_hint(format!(
            "the server redirected to {location}; gq does not follow redirects to other hosts"
        )));
    }
    Err(Error::http(status.as_u16(), &body, retry_after))
}

async fn json(response: Response) -> Result<Value> {
    let bytes = response.bytes().await.map_err(|e| Error::network(chain(&e)))?;
    serde_json::from_slice(&bytes).map_err(|e| Error::invalid_response(format!("the server's answer is not JSON: {e}")))
}

fn idempotency_key(write: &WriteArgs) -> Result<HeaderValue> {
    match &write.idempotency_key {
        Some(key) => header_value(key),
        None => header_value(&format!("gq-{:032x}", rand::random::<u128>())),
    }
}

fn header_value(raw: &str) -> Result<HeaderValue> {
    HeaderValue::from_str(raw).map_err(|_| Error::usage("the idempotency key must be printable ASCII"))
}

/// `error` and its causes, joined: reqwest's own message alone rarely says
/// what actually failed (refused, DNS, TLS).
fn chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        if !message.contains(&text) {
            message.push_str(": ");
            message.push_str(&text);
        }
        source = cause.source();
    }
    message
}

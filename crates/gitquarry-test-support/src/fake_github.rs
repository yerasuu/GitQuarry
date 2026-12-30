//! A stand-in GitHub forge for tests: one axum server answering both git
//! smart-HTTP (clone/fetch/push against a real bare repo under its own git
//! dir) and the REST API v3 subset the forge clients and the release sync
//! exercise (`/api/v3/repos/<owner>/<repo>/releases...`, paginated with
//! `Link` headers, conditional GETs via ETag, creation refused when the
//! tag is missing, 403/429 rate-limit responses with the real headers).
//!
//! Every request is recorded, so a test asserts on what the client
//! actually sent, and knobs (`limit_next`, ...) let a test stage the next
//! response. Asset uploads go to the `/api/uploads` tree, and downloads
//! redirect to a signed URL on a second listener, so a client meets the
//! host change github.com's CDN imposes.
//!
//! Like [`crate::tracker`], a fixture the tests start once and share; the
//! git side is a plain bare repo (created by the caller or via [`Self::bare_repo`]),
//! so pushing to the fake forge is a real git receive-pack.

use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex, RwLock};

/// One release as the fake stores it — GitHub's release JSON shape, kept
/// as a value so fields the sync doesn't read yet still come back exactly
/// as they were PUT in.
#[derive(Clone, Debug)]
pub struct FakeRelease {
    pub id: u64,
    pub tag_name: String,
    pub body: Value,
}

/// One release asset as the fake stores it — GitHub's asset JSON shape
/// plus the raw bytes, served by the download host.
#[derive(Clone, Debug)]
pub struct FakeAsset {
    pub id: u64,
    pub release_id: u64,
    pub name: String,
    pub body: Vec<u8>,
}

/// Everything a test staged for the fake to serve.
#[derive(Default)]
pub struct FakeGitHubInner {
    releases: Vec<FakeRelease>,
    next_release_id: u64,
    /// `Some(n)` on GETs that would otherwise be served: the next response
    /// is `429` with the rate-limit headers, and the knob clears itself so
    /// a test doesn't have to unset it.
    limit_next: Option<u64>,
    forbidden: bool,
    /// ETag sent on the last release-list GET; `""` before the first one.
    /// Served release lists carry it, so a client that honours
    /// conditional requests gets a real 304.
    last_list_etag: String,
    requests: Vec<Recorded>,
    assets: Vec<FakeAsset>,
    next_asset_id: u64,
    /// `Some(())`: the next asset upload answers `502` and clears itself.
    fail_next_upload_502: bool,
    /// The next asset upload is cut: it answers `502` but leaves the asset
    /// behind in the `starter` state, and clears itself.
    cut_next_upload: bool,
    /// Release-immutability mode: deleting a release, an asset or the tag
    /// it points at, or uploading an asset, answers `422` exactly as an
    /// immutable GitHub release does, so the sync has to surface the refusal.
    immutable: bool,
    /// The release list leaves drafts out, as GitHub's does for a token
    /// without push access to the repo.
    hide_drafts: bool,
    /// Extra redirects the download host chains through before serving.
    download_hops: u32,
    /// `Location` the asset endpoint answers with instead of the download
    /// host's signed URL.
    redirect_override: Option<String>,
    /// Bytes the download host serves instead of the stored ones.
    download_override: Option<Vec<u8>>,
    /// Uploads and listings report a digest that matches no content.
    misreport_digest: bool,
    /// Pull requests, the JSON the MR sync consumes (`GhPullRequest`
    /// shape), oldest number first. Empty until a test stages one with
    /// [`FakeGitHub::add_pull`].
    pulls: Vec<Value>,
    /// Issue comments keyed by the MR number they hang off.
    comments: BTreeMap<u64, Vec<Value>>,
    /// `(release id, key, value)` set once the next release list has been
    /// served, then cleared.
    edit_after_next_list: Option<(u64, String, Value)>,
}

/// One request the fake saw, enough for a test to assert method, path,
/// query, body and the headers a conditional request carries
/// (`if-none-match`, `authorization`).
#[derive(Clone, Debug)]
pub struct Recorded {
    pub method: String,
    pub path: String,
    pub query: String,
    pub body: Vec<u8>,
    /// Lower-cased header name -> value, present headers only.
    pub headers: BTreeMap<String, String>,
}

#[derive(Clone)]
pub struct FakeGitHub {
    shared: Arc<FakeState>,
    base: String,
    /// Host the asset downloads redirect to (a second listener), so a
    /// client meets GitHub's “redirect to another host” reality.
    pub download_base: String,
    /// Absolute path of the bare repo this forge serves over smart-HTTP.
    pub git_dir: PathBuf,
    /// The bearer token every API request must present; GitHub answers
    /// 401 without it and the sync has to send it.
    pub token: String,
}

/// What happens before a request to a path with that ending is answered.
type Meanwhile = (&'static str, BoxFuture<'static, ()>);

struct FakeState {
    inner: RwLock<FakeGitHubInner>,
    meanwhile: Mutex<Option<Meanwhile>>,
    git_dir: PathBuf,
    download: RwLock<Option<String>>,
    token: String,
}

impl FakeGitHub {
    /// Starts the server on a random loopback port with an empty repo
    /// named `owner/repo` and no releases. The bare repo is created here
    /// so git pushes land in a real one this same fixture owns.
    pub async fn start(_owner: &str, repo: &str) -> FakeGitHub {
        let dir = tempfile::tempdir().expect("tempdir for the fake forge's repo");
        let git_dir = dir.path().join(format!("{repo}.git"));
        std::fs::create_dir_all(&git_dir).unwrap();
        crate::git(&git_dir, &["init", "--quiet", "--bare", "--initial-branch=main"]).await;
        // Leak the tempdir: the fixture lives for the whole test process
        // and a dropped tempdir would unlink the repo under running clones.
        let git_dir = git_dir.canonicalize().unwrap();
        std::mem::forget(dir);

        let shared = Arc::new(FakeState {
            inner: RwLock::new(FakeGitHubInner::default()),
            meanwhile: Mutex::default(),
            git_dir: git_dir.clone(),
            download: RwLock::new(None),
            token: format!("fake-token-{repo}"),
        });
        let app = axum::Router::new().fallback(handle).with_state(shared.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        // The download host: a second plain listener serving raw asset
        // bytes, one port over, so redirects genuinely change host.
        let dl_app = axum::Router::new().fallback(download_handle).with_state(shared.clone());
        let dl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dl_addr = dl.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(dl, dl_app).await.unwrap() });
        *shared.download.write().unwrap() = Some(format!("http://{dl_addr}"));
        FakeGitHub {
            shared,
            base: format!("http://{addr}"),
            download_base: format!("http://{dl_addr}"),
            git_dir,
            token: format!("fake-token-{repo}"),
        }
    }
    /// `http://127.0.0.1:port/` — the base both git (`<base>/<owner>/<repo>.git`)
    /// and the REST client (`<base>/api/v3`) build their URLs on.
    pub fn base(&self) -> &str {
        &self.base
    }

    pub fn repo_url(&self, owner: &str, repo: &str) -> String {
        format!("{}/{owner}/{repo}.git", self.base)
    }

    pub fn api_url(&self, owner: &str, repo: &str) -> String {
        format!("{}/api/v3/repos/{owner}/{repo}", self.base)
    }

    /// Has `action` happen while the forge answers the next request to a path
    /// that ends in `end`.
    pub fn meanwhile(&self, end: &'static str, action: impl Future<Output = ()> + Send + 'static) {
        *self.shared.meanwhile.lock().unwrap() = Some((end, Box::pin(action)));
    }

    /// Stages the next served GET to come back `429 Too Many Requests`
    /// with GitHub's real headers (`retry-after` seconds, `x-ratelimit-*`).
    /// Clears itself after one answer.
    pub fn limit_next(&self, retry_after_secs: u64) {
        self.shared.inner.write().unwrap().limit_next = Some(retry_after_secs);
    }

    /// Stages every request for now to come back `403 Forbidden` (a token
    /// that lost its scopes, the real shape a sync has to surface).
    pub fn forbid(&self, on: bool) {
        self.shared.inner.write().unwrap().forbidden = on;
    }

    /// Creates lightweight tags in the bare repo on one empty commit, so
    /// the ref and release endpoints see them exactly as they would a tag
    /// pushed over git. Creating a release for a tag that isn't there must
    /// fail with 422 (GitHub does).
    pub async fn create_tags(&self, names: &[&str]) {
        let tree = crate::git(&self.git_dir, &["mktree"]).await;
        let commit = crate::git(&self.git_dir, &["commit-tree", &tree, "-m", "init"]).await;
        for name in names {
            crate::git(&self.git_dir, &["tag", name, &commit]).await;
        }
    }

    /// The next asset upload answers `502` and clears itself: a staged
    /// transient failure the upload retry logic has to survive.
    pub fn fail_next_upload_502(&self) {
        self.shared.inner.write().unwrap().fail_next_upload_502 = true;
    }

    /// The next asset upload answers `502` after storing the asset in the
    /// `starter` state, as GitHub does when an upload breaks off half way;
    /// clears itself.
    pub fn cut_next_upload(&self) {
        self.shared.inner.write().unwrap().cut_next_upload = true;
    }

    /// The download host redirects to itself `hops` more times before it
    /// serves the bytes.
    pub fn download_hops(&self, hops: u32) {
        self.shared.inner.write().unwrap().download_hops = hops;
    }

    /// The asset endpoint's 302 points at `location` instead of the
    /// download host; `None` restores the signed URL.
    pub fn redirect_override(&self, location: Option<&str>) {
        self.shared.inner.write().unwrap().redirect_override = location.map(str::to_string);
    }

    /// The download host serves `bytes` instead of what was uploaded, so
    /// the size and digest the listing reports no longer match; `None`
    /// restores the stored bytes.
    pub fn download_override(&self, bytes: Option<&[u8]>) {
        self.shared.inner.write().unwrap().download_override = bytes.map(<[u8]>::to_vec);
    }

    /// Uploads answer, and listings carry, a sha256 digest of no content
    /// the fake holds.
    pub fn misreport_digest(&self, on: bool) {
        self.shared.inner.write().unwrap().misreport_digest = on;
    }

    /// The query string the download host's signed URLs carry and
    /// require; a client error message that leaks it leaks a credential.
    pub fn signed_query(&self) -> String {
        signed_query(&self.shared.token)
    }

    /// `http://127.0.0.1:port/api/uploads` — where a GitHub Enterprise
    /// Server takes asset uploads, off the `/api/v3` tree.
    pub fn uploads_url(&self, owner: &str, repo: &str) -> String {
        format!("{}/api/uploads/repos/{owner}/{repo}", self.base)
    }

    /// Release-immutability mode on or off.
    pub fn immutable(&self, on: bool) {
        self.shared.inner.write().unwrap().immutable = on;
    }

    /// Drafts left out of the release list on or off.
    pub fn hide_drafts(&self, on: bool) {
        self.shared.inner.write().unwrap().hide_drafts = on;
    }

    /// The assets the fake currently holds (id ascending), outside HTTP.
    pub fn assets(&self) -> Vec<FakeAsset> {
        let mut out: Vec<_> = self.shared.inner.read().unwrap().assets.clone();
        out.sort_by_key(|a| a.id);
        out
    }

    /// Every request so far, oldest first.
    pub fn requests(&self) -> Vec<Recorded> {
        self.shared.inner.read().unwrap().requests.clone()
    }

    /// Stage one pull request: the caller supplies the `GhPullRequest`
    /// JSON minus `number`, which is assigned in sequence.
    pub fn add_pull(&self, mut pull: Value) -> u64 {
        let mut gh = self.shared.inner.write().unwrap();
        let number = gh.pulls.iter().filter_map(|p| p["number"].as_u64()).max().unwrap_or(0) + 1;
        pull["number"] = json!(number);
        gh.pulls.push(pull);
        number
    }

    /// Stage a comment on an MR (issue) number.
    pub fn add_comment(&self, number: u64, user: &str, body: &str) {
        self.shared
            .inner
            .write()
            .unwrap()
            .comments
            .entry(number)
            .or_default()
            .push(json!({
                "id": number * 100,
                "user": {"login": user},
                "body": body,
                "created_at": "2026-01-01T00:00:00Z",
            }));
    }

    /// Sets one key of a stored release's JSON outside HTTP, the way an
    /// edit on the forge's own UI would: a date the API never lets a client
    /// write, or a title the sync didn't send.
    pub fn set_release_field(&self, id: u64, key: &str, value: Value) {
        let mut gh = self.shared.inner.write().unwrap();
        let release = gh
            .releases
            .iter_mut()
            .find(|r| r.id == id)
            .expect("no such fake release");
        release.body[key] = value;
    }

    /// [`Self::set_release_field`] right after the next release list is
    /// served: a forge-side edit landing between a sync's listing and its
    /// write. Clears itself.
    pub fn set_release_field_after_next_list(&self, id: u64, key: &str, value: Value) {
        self.shared.inner.write().unwrap().edit_after_next_list = Some((id, key.to_string(), value));
    }

    /// The releases the fake currently holds (id ascending), outside HTTP.
    pub fn releases(&self) -> Vec<FakeRelease> {
        let mut out: Vec<_> = self.shared.inner.read().unwrap().releases.clone();
        out.sort_by_key(|r| r.id);
        out
    }
}

type Shared = Arc<FakeState>;

impl FakeState {
    async fn before_answering(&self, path: &str) {
        let now = self.meanwhile.lock().unwrap().take_if(|(end, _)| path.ends_with(*end));
        if let Some((_, action)) = now {
            action.await;
        }
    }
}

async fn handle(State(state): State<Shared>, headers: HeaderMap, req: Request) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    state.before_answering(&path).await;
    let query = req.uri().query().unwrap_or("").to_string();
    let body = axum::body::to_bytes(req.into_body(), usize::MAX)
        .await
        .unwrap_or_default();

    let recorded_headers: BTreeMap<String, String> = headers
        .iter()
        .filter_map(|(k, v)| v.to_str().ok().map(|v| (k.as_str().to_string(), v.to_string())))
        .collect();
    state.inner.write().unwrap().requests.push(Recorded {
        method: method.to_string(),
        path: path.clone(),
        query: query.clone(),
        body: body.to_vec(),
        headers: recorded_headers,
    });

    // Knobs first: a staged 403/429 answers before anything else is
    // consulted, whichever path the request named.
    let (limit, forbidden) = {
        let mut s = state.inner.write().unwrap();
        let limit = s.limit_next.take();
        (limit, s.forbidden)
    };
    if forbidden {
        // GitHub's real 403 shape: a lost scope, with the primary quota
        // exhausted and a reset epoch in the future.
        let reset_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() + 3600)
            .unwrap_or(0);
        return (
            StatusCode::FORBIDDEN,
            [
                (
                    header::HeaderName::from_static("x-ratelimit-remaining"),
                    HeaderValue::from_static("0"),
                ),
                (
                    header::HeaderName::from_static("x-ratelimit-reset"),
                    HeaderValue::from(reset_epoch),
                ),
            ],
            axum::Json(json!({"message": "Forbidden"})),
        )
            .into_response();
    }
    if let Some(secs) = limit {
        return rate_limited(secs);
    }

    if path.ends_with("/info/refs") || path.contains("/git-upload-pack") || path.contains("/git-receive-pack") {
        let protocol = headers
            .get("git-protocol")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        return git_smart_http(&state.git_dir, &method, &path, &query, protocol.as_deref(), body).await;
    }

    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let unauthorized = || {
        (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"message": "Requires authentication"})),
        )
            .into_response()
    };

    // `POST /api/uploads/repos/<o>/<r>/releases/<id>/assets?name=`: the
    // upload host of a GitHub Enterprise Server (`uploads.github.com` on
    // github.com), never the `/api/v3` tree.
    if let Some(rest) = path.strip_prefix("/api/uploads/repos/") {
        if presented != Some(state.token.as_str()) {
            return unauthorized();
        }
        let Some(rel_id) = rest
            .strip_suffix("/assets")
            .and_then(|h| h.rsplit_once("/releases/").map(|(_, id)| id))
        else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if method != Method::POST {
            return StatusCode::METHOD_NOT_ALLOWED.into_response();
        }
        return upload_asset(&state.inner, rel_id, &query, &body);
    }

    if let Some(rest) = path.strip_prefix("/api/v3/repos/") {
        // Every REST request presents the bearer token; missing or wrong
        // is 401 exactly as github.com answers.
        if presented != Some(state.token.as_str()) {
            return unauthorized();
        }
        // The MR sync's endpoints: /pulls (list, POST) and /pulls/<n>
        // (GET, PATCH), PUT .../merge, and issue comments.
        if rest.contains("/pulls") || rest.contains("/issues/") {
            let host = headers
                .get(header::HOST)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("127.0.0.1");
            let api_root = format!("http://{host}/api/v3/repos/{rest}");
            let api_root = api_root
                .rsplit_once("/pulls")
                .map(|(h, _)| h.to_string())
                .or_else(|| api_root.rsplit_once("/issues/").map(|(h, _)| h.to_string()))
                .unwrap_or(api_root);
            return pulls_and_issues(&state.inner, &method, rest, &query, &body, &api_root);
        }
        // `DELETE .../assets/<id>`: refused with 422 when the release is
        // immutable, like github.com refuses to mutate a locked release.
        if method == Method::DELETE
            && let Some((_, asset_id)) = rest.rsplit_once("/assets/")
        {
            return delete_asset(&state.inner, asset_id);
        }
        // `GET .../releases/assets/<id>` with `Accept: application/octet-stream`:
        // a 302 to a signed URL on the second host, as github.com sends
        // asset bytes from a CDN off the API host.
        if method == Method::GET
            && let Some((rel_head, tail)) = rest.rsplit_once("/assets/")
            && rel_head.contains("/releases")
            && tail
                .split('/')
                .next()
                .map(|id| id.parse::<u64>().is_ok())
                .unwrap_or(false)
        {
            let gh = state.inner.read().unwrap();
            let location = gh.redirect_override.clone().unwrap_or_else(|| {
                let dl = state.download.read().unwrap().clone().unwrap_or_default();
                let hops = match gh.download_hops {
                    0 => String::new(),
                    n => format!("/hop/{n}"),
                };
                format!("{dl}{hops}{path}?{}", signed_query(&state.token))
            });
            return Response::builder()
                .status(StatusCode::FOUND)
                .header(header::LOCATION, location)
                .body(axum::body::Body::empty())
                .unwrap();
        }
        // The Link URL needs the absolute root: scheme/host from the
        // request's Host header, plus the /api/v3 prefix it was reached at.
        let host = headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("127.0.0.1");
        let api_root = format!("http://{host}/api/v3");
        let if_none_match = headers
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        return api_v3(
            &state.inner,
            &state.git_dir,
            &api_root,
            &method,
            rest,
            &ApiCall {
                query: &query,
                body: &body,
                if_none_match: if_none_match.as_deref(),
            },
        );
    }

    StatusCode::NOT_FOUND.into_response()
}

/// The signed query of a download URL, derived from the token so each
/// fixture has its own and a test can search error text for it.
fn signed_query(token: &str) -> String {
    format!("X-Amz-Expires=300&X-Amz-Signature=sig-{token}")
}

/// Serves raw asset bytes on the second host a redirect points at. Like
/// the S3 signed URL github.com redirects to, it needs the signature in
/// the query and answers 400 to a request that also carries an
/// `Authorization` header.
async fn download_handle(State(state): State<Shared>, headers: HeaderMap, req: Request) -> Response {
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();
    if let Some(rest) = path.strip_prefix("/hop/")
        && let Some((n, tail)) = rest.split_once('/')
        && let Ok(n) = n.parse::<u32>()
    {
        let next = match n {
            0 | 1 => format!("/{tail}?{query}"),
            n => format!("/hop/{}/{tail}?{query}", n - 1),
        };
        return Response::builder()
            .status(StatusCode::FOUND)
            .header(header::LOCATION, next)
            .body(axum::body::Body::empty())
            .unwrap();
    }
    // Any path carrying an asset id serves it; unknown ids are 404.
    // The asset id is the segment after the last `/assets/`, possibly
    // followed by `/download`.
    let Some((_, tail)) = path.rsplit_once("/assets/") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let id = tail.split('/').next().unwrap_or_default();
    let Ok(id) = id.parse::<u64>() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // Recorded too: a test asserts the client really followed to this host.
    state.inner.write().unwrap().requests.push(Recorded {
        method: "DOWNLOAD".to_string(),
        path,
        query: query.clone(),
        body: Vec::new(),
        headers: headers
            .iter()
            .filter_map(|(k, v)| v.to_str().ok().map(|v| (k.as_str().to_string(), v.to_string())))
            .collect(),
    });
    if headers.contains_key(header::AUTHORIZATION) {
        return (
            StatusCode::BAD_REQUEST,
            "Only one auth mechanism allowed; only the X-Amz-Algorithm query parameter, Signature query string \
             parameter or the Authorization header should be specified",
        )
            .into_response();
    }
    if query != signed_query(&state.token) {
        return (
            StatusCode::FORBIDDEN,
            "Request has expired or the signature does not match",
        )
            .into_response();
    }
    let gh = state.inner.read().unwrap();
    match gh.assets.iter().find(|a| a.id == id) {
        Some(a) => {
            let bytes = gh.download_override.clone().unwrap_or_else(|| a.body.clone());
            (
                StatusCode::OK,
                [(header::CONTENT_LENGTH, HeaderValue::from(bytes.len()))],
                bytes,
            )
                .into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn delete_asset(state: &RwLock<FakeGitHubInner>, asset_id: &str) -> Response {
    let Ok(id) = asset_id.parse::<u64>() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut gh = state.write().unwrap();
    if gh.immutable {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            axum::Json(
                json!({"message": "permanent_headers_error", "errors": [{"code": "invalid", "field": "asset"}]}),
            ),
        )
            .into_response();
    }
    let before = gh.assets.len();
    gh.assets.retain(|a| a.id != id);
    if gh.assets.len() == before {
        return StatusCode::NOT_FOUND.into_response();
    }
    // The release's own listing drops it too, as github.com's does.
    for release in &mut gh.releases {
        if let Some(Value::Array(assets)) = release.body.get_mut("assets") {
            assets.retain(|a| a["id"].as_u64() != Some(id));
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

pub(crate) fn rate_limited(retry_after: u64) -> Response {
    let headers = [
        (header::RETRY_AFTER, HeaderValue::from(retry_after)),
        (
            header::HeaderName::from_static("x-ratelimit-remaining"),
            HeaderValue::from_static("0"),
        ),
        // GitHub's reset is an epoch second, not a relative count.
        (
            header::HeaderName::from_static("x-ratelimit-reset"),
            HeaderValue::from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() + retry_after)
                    .unwrap_or(0),
            ),
        ),
    ];
    (
        StatusCode::TOO_MANY_REQUESTS,
        headers,
        axum::Json(json!({"message": "API rate limit exceeded"})),
    )
        .into_response()
}

/// git smart-HTTP exactly the way `gitquarry_core::git::http` speaks
/// it: `GET info/refs?service=` advertises with `--advertise-refs`, the
/// `POST /git-<svc>` bodies are handed to `git <svc> --stateless-rpc` and
/// its stdout streamed back. A local path is fine here — the fake IS the
/// remote end, which is the whole point of rejecting local paths in
/// [`gitquarry_forge_clients::check_authority`] but not in a fixture.
pub(crate) async fn git_smart_http(
    git_dir: &std::path::Path,
    method: &Method,
    path: &str,
    query: &str,
    client_protocol: Option<&str>,
    body: Bytes,
) -> Response {
    let svc = if path.contains("git-upload-pack") {
        "upload-pack"
    } else if path.contains("git-receive-pack") {
        "receive-pack"
    } else if *method == Method::GET {
        // GET info/refs: which service did the client ask to advertise?
        match query.split('&').find_map(|kv| kv.strip_prefix("service=")) {
            Some("git-upload-pack") => "upload-pack",
            Some("git-receive-pack") => "receive-pack",
            _ => return StatusCode::BAD_REQUEST.into_response(),
        }
    } else {
        return StatusCode::BAD_REQUEST.into_response();
    };

    let is_advertise = *method == Method::GET;
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg(svc).arg("--stateless-rpc");
    if is_advertise {
        cmd.arg("--advertise-refs");
    }
    // receive-pack insists on an explicit <git-dir> argument (cwd alone
    // gives "you must specify a directory"); upload-pack accepts either,
    // so both take the absolute path.
    cmd.arg(git_dir);
    if is_advertise {
        cmd.arg("--advertise-refs");
    }
    cmd.stdin(if is_advertise { Stdio::null() } else { Stdio::piped() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // The GET advertisement answers `...-advertisement`; the POST rpc
    // answers `...-result` (git checks both strictly).
    // The client's Git-Protocol header (protocol v2 for upload-pack)
    // travels to the child via GIT_PROTOCOL, exactly as git-http-backend
    // does — for upload-pack only, both the advertise and the rpc call:
    // receive-pack is v1-only, and handing it version=2 corrupts it.
    if svc == "upload-pack"
        && let Some(proto) = client_protocol
    {
        cmd.env("GIT_PROTOCOL", proto);
    }

    let content_type = format!(
        "application/x-git-{svc}-{}",
        if is_advertise { "advertisement" } else { "result" }
    );
    // git-http-backend prefixes the advertisement with a pkt-line naming the
    // service followed by a flush; `git <svc> --advertise-refs` alone does
    // not, and the client rejects the bare advertisement ("invalid server
    // response"). Same framing for a dumb-client answer would differ, but
    // the fake only speaks smart HTTP.
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    if !is_advertise {
        use tokio::io::AsyncWriteExt;
        let mut stdin = child.stdin.take().unwrap();
        let _ = stdin.write_all(&body).await;
    }
    drop(child.stdin.take());
    match child.wait_with_output().await {
        Ok(out) if out.status.success() => {
            let mut body_out = Vec::new();
            if is_advertise {
                let svc_line = format!("# service=git-{svc}\n");
                body_out.extend_from_slice(format!("{:04x}", svc_line.len() + 4).as_bytes());
                body_out.extend_from_slice(svc_line.as_bytes());
                body_out.extend_from_slice(b"0000");
            }
            body_out.extend_from_slice(&out.stdout);
            (StatusCode::OK, [(header::CONTENT_TYPE, content_type)], body_out).into_response()
        }
        Ok(out) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "git {svc} exited {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            ),
        )
            .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

struct ApiCall<'a> {
    query: &'a str,
    body: &'a [u8],
    if_none_match: Option<&'a str>,
}

fn api_v3(
    state: &RwLock<FakeGitHubInner>,
    git_dir: &std::path::Path,
    base: &str,
    method: &Method,
    rest: &str,
    call: &ApiCall<'_>,
) -> Response {
    // rest is `<owner>/<repo>/releases[/...]` or `<owner>/<repo>/git/...`;
    // split at the `/releases` and `/git/ref/tags/` landmarks.
    if let Some(idx) = rest.find("git/ref/tags/") {
        let tag = decode(&rest[idx + "git/ref/tags/".len()..]);
        // The tag ref endpoint answers only what a real `git tag -l`
        // against the bare repo would, reading the repo on every call.
        return if real_tags(git_dir).contains(&tag) {
            axum::Json(json!({"object": {"sha": "tag-or-commit", "type": "commit", "url": format!("{base}/api/v3/repos/git/refs/tags/{tag}")}})).into_response()
        } else {
            StatusCode::NOT_FOUND.into_response()
        };
    }
    let Some((_owner_repo, tail)) = rest.rsplit_once("/releases") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !_owner_repo.contains('/') {
        return StatusCode::NOT_FOUND.into_response();
    }
    let segments: Vec<&str> = tail.split('/').filter(|s| !s.is_empty()).collect();
    let mut gh = state.write().unwrap();
    match (method.as_str(), segments.as_slice()) {
        // List: paginated with the same Link header github.com sends, and
        // answerable 304 Not Modified when the client re-presents the ETag
        // it already has (the release sync's conditional GET).
        ("GET", []) => {
            let (page, per_page) = page_params(call.query);
            let all: Vec<_> = gh
                .releases
                .iter()
                .filter(|r| !(gh.hide_drafts && r.body["draft"] == true))
                .collect();
            let start = (page - 1) * per_page;
            let slice: Vec<_> = all.iter().skip(start).take(per_page).collect();
            // Over the content, not the count: an edit that keeps the
            // number of releases has to change the ETag, or a client
            // holding the old one would read a 304 and miss the edit.
            let etag = {
                use std::hash::{Hash, Hasher};
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                for r in &all {
                    r.body.to_string().hash(&mut hasher);
                }
                format!(
                    "W/\"releases-{}-{start}-{per_page}-{:016x}\"",
                    all.len(),
                    hasher.finish()
                )
            };
            let body_json = axum::Json(json!(slice.iter().map(|r| r.body.clone()).collect::<Vec<_>>()));
            let mut headers = HeaderMap::new();
            if let Some(link) = link_header(
                &format!("{base}/repos/{_owner_repo}/releases"),
                page,
                per_page,
                all.len(),
            ) {
                headers.insert(header::LINK, link);
            }
            headers.insert(header::ETAG, HeaderValue::from_str(&etag).unwrap());
            gh.last_list_etag = etag.clone();
            // The conditional GET: a matching if-none-match means 304 with
            // no body, exactly what the release sync's cheap re-check wants.
            if call.if_none_match == Some(etag.as_str()) {
                return StatusCode::NOT_MODIFIED.into_response();
            }
            if let Some((id, key, value)) = gh.edit_after_next_list.take()
                && let Some(release) = gh.releases.iter_mut().find(|r| r.id == id)
            {
                release.body[key.as_str()] = value;
            }
            (headers, body_json).into_response()
        }
        // Create: refused with GitHub's real error when the tag doesn't
        // exist — the release sync must surface that, not invent the tag.
        ("POST", []) => {
            let parsed: Value = match serde_json::from_slice(call.body) {
                Ok(v) => v,
                Err(e) => return (StatusCode::BAD_REQUEST, format!("malformed JSON: {e}")).into_response(),
            };
            let tag = parsed.get("tag_name").and_then(Value::as_str).unwrap_or_default();
            if !real_tags(git_dir).iter().any(|t| t == tag) {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    axum::Json(
                        json!({"message": "Validation Failed", "errors": [{"field": "tag_name", "code": "missing"}]}),
                    ),
                )
                    .into_response();
            }
            gh.next_release_id += 1;
            let id = gh.next_release_id;
            let mut stored = parsed.clone();
            stored["id"] = json!(id);
            // Fields GitHub always answers with, whatever the request named.
            for (key, default) in [
                ("name", Value::Null),
                ("body", Value::Null),
                ("draft", json!(false)),
                ("prerelease", json!(false)),
                ("target_commitish", json!("main")),
                ("assets", json!([])),
            ] {
                if stored.get(key).is_none() {
                    stored[key] = default;
                }
            }
            // GitHub stamps all three; `published_at` stays null for a draft.
            let now = gitquarry_wire::time::now_stamp();
            stored["created_at"] = json!(now);
            stored["updated_at"] = json!(now);
            stored["published_at"] = if stored["draft"] == true {
                Value::Null
            } else {
                json!(now)
            };
            gh.releases.push(FakeRelease {
                id,
                tag_name: tag.to_string(),
                body: stored.clone(),
            });
            (StatusCode::CREATED, axum::Json(stored)).into_response()
        }
        // Fetch one release by id, or by tag (`releases/tags/<tag>`
        // answers only published releases — a draft is not there).
        ("GET", ["tags", tag]) => {
            let tag = decode(tag);
            match gh
                .releases
                .iter()
                .find(|r| r.tag_name == tag && r.body["draft"] != true)
            {
                Some(r) => axum::Json(r.body.clone()).into_response(),
                None => StatusCode::NOT_FOUND.into_response(),
            }
        }
        ("GET", [id]) => {
            let Ok(id) = id.parse::<u64>() else {
                return StatusCode::NOT_FOUND.into_response();
            };
            let Some(r) = gh.releases.iter().find(|r| r.id == id) else {
                return StatusCode::NOT_FOUND.into_response();
            };
            axum::Json(r.body.clone()).into_response()
        }
        // Edit.
        ("PATCH", [id]) => {
            let Ok(id) = id.parse::<u64>() else {
                return StatusCode::NOT_FOUND.into_response();
            };
            let Some(r) = gh.releases.iter_mut().find(|r| r.id == id) else {
                return StatusCode::NOT_FOUND.into_response();
            };
            if let Ok(patch) = serde_json::from_slice::<Value>(call.body) {
                for key in ["name", "body", "draft", "prerelease", "tag_name", "target_commitish"] {
                    if let Some(v) = patch.get(key) {
                        r.body[key] = v.clone();
                    }
                }
                if let Some(tag) = patch.get("tag_name").and_then(Value::as_str) {
                    r.tag_name = tag.to_string();
                }
                if r.body["draft"] != true && r.body["published_at"].is_null() {
                    r.body["published_at"] = json!(gitquarry_wire::time::now_stamp());
                }
                r.body["updated_at"] = json!(gitquarry_wire::time::now_stamp());
            }
            axum::Json(r.body.clone()).into_response()
        }
        // Delete: refused with 422 when the release is immutable (a
        // locked release on github.com), which the sync has to surface.
        ("DELETE", [id]) => {
            if gh.immutable {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    axum::Json(json!({"message": "release is immutable"})),
                )
                    .into_response();
            }
            let Ok(id) = id.parse::<u64>() else {
                return StatusCode::NOT_FOUND.into_response();
            };
            let before = gh.releases.len();
            gh.releases.retain(|r| r.id != id);
            gh.assets.retain(|a| a.release_id != id);
            if gh.releases.len() == before {
                return StatusCode::NOT_FOUND.into_response();
            }
            StatusCode::NO_CONTENT.into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

/// `page` (from 1) and `per_page` (default 30, at most 100) as GitHub reads them.
fn page_params(query: &str) -> (usize, usize) {
    let get = |key: &str| {
        form_urlencoded::parse(query.as_bytes())
            .find_map(|(k, v)| (k == key).then(|| v.parse::<usize>().ok()))
            .flatten()
    };
    (
        get("page").unwrap_or(1).max(1),
        get("per_page").unwrap_or(30).clamp(1, 100),
    )
}

/// GitHub's `Link` header with absolute URLs (`next`, `prev`, `first`,
/// `last`); `None` when everything fits one page, as GitHub omits it then.
fn link_header(url: &str, page: usize, per_page: usize, total: usize) -> Option<HeaderValue> {
    let last = total.div_ceil(per_page).max(1);
    if last == 1 {
        return None;
    }
    let at = |p: usize| format!("<{url}?page={p}&per_page={per_page}>");
    let mut links = Vec::new();
    if page < last {
        links.push(format!("{}; rel=\"next\"", at(page + 1)));
        links.push(format!("{}; rel=\"last\"", at(last)));
    }
    if page > 1 {
        links.push(format!("{}; rel=\"first\"", at(1)));
        links.push(format!("{}; rel=\"prev\"", at(page - 1)));
    }
    HeaderValue::from_str(&links.join(", ")).ok()
}

/// Routes are split on `/` before decoding, so an encoded `/` inside a tag
/// stays one segment.
fn decode(segment: &str) -> String {
    percent_encoding::percent_decode_str(segment)
        .decode_utf8_lossy()
        .into_owned()
}

/// The MR sync's endpoints, minimal: a `/pulls` list (newest-updated
/// first, Link-paginated), one pull GET/PATCH, PUT `/merge` marking
/// merged, and issue comments (list + POST) — the exact verbs
/// `GitHubForge` uses.
fn pulls_and_issues(
    state: &RwLock<FakeGitHubInner>,
    method: &Method,
    rest: &str,
    query: &str,
    body: &[u8],
    base: &str,
) -> Response {
    let mut gh = state.write().unwrap();
    if let Some((_head, tail)) = rest.split_once("/issues/") {
        let mut seg = tail.split('/');
        let number = seg.next().and_then(|n| n.parse::<u64>().ok());
        match (method.as_str(), number, seg.next()) {
            ("GET", Some(n), Some("comments")) => {
                return axum::Json(gh.comments.get(&n).cloned().unwrap_or_default()).into_response();
            }
            ("POST", Some(n), Some("comments")) => {
                let Ok(parsed) = serde_json::from_slice::<Value>(body) else {
                    return StatusCode::BAD_REQUEST.into_response();
                };
                let entry = json!({
                    "id": n * 100 + gh.comments.get(&n).map(|c| c.len()).unwrap_or(0) as u64 + 1,
                    "user": {"login": "mirror"},
                    "body": parsed.get("body").cloned().unwrap_or(json!("")),
                    "created_at": "2026-01-01T00:00:00Z",
                });
                gh.comments.entry(n).or_default().push(entry.clone());
                return (StatusCode::CREATED, axum::Json(entry)).into_response();
            }
            _ => return StatusCode::NOT_FOUND.into_response(),
        }
    }
    // rest is `.../pulls` or `.../pulls/<n>[/merge]`.
    let tail = rest.rsplit_once("/pulls").map(|(_, t)| t).unwrap_or("");
    let mut seg = tail.split('/').filter(|s| !s.is_empty());
    match (method.as_str(), seg.next(), seg.next()) {
        // List: GitHub sorts newest-updated-first, the direction the MR
        // sync's cursor walk relies on. Link pages like the release list.
        ("GET", None, _) => {
            let mut all: Vec<Value> = gh.pulls.clone();
            all.sort_by_key(|p| p["updated_at"].as_str().unwrap_or("").to_string());
            all.reverse();
            let (page, per_page) = page_params(query);
            let slice: Vec<_> = all.iter().skip((page - 1) * per_page).take(per_page).cloned().collect();
            let mut headers = HeaderMap::new();
            if let Some(link) = link_header(&format!("{base}/pulls"), page, per_page, all.len()) {
                headers.insert(header::LINK, link);
            }
            (headers, axum::Json(slice)).into_response()
        }
        ("POST", None, _) => {
            let Ok(mut parsed) = serde_json::from_slice::<Value>(body) else {
                return StatusCode::BAD_REQUEST.into_response();
            };
            let number = gh.pulls.iter().filter_map(|p| p["number"].as_u64()).max().unwrap_or(0) + 1;
            parsed["number"] = json!(number);
            parsed["state"] = json!("open");
            gh.pulls.push(parsed.clone());
            (StatusCode::CREATED, axum::Json(parsed)).into_response()
        }
        ("GET", Some(n), None) => {
            let Ok(n) = n.parse::<u64>() else {
                return StatusCode::NOT_FOUND.into_response();
            };
            match gh.pulls.iter().find(|p| p["number"].as_u64() == Some(n)) {
                Some(p) => axum::Json(p.clone()).into_response(),
                None => StatusCode::NOT_FOUND.into_response(),
            }
        }
        ("PATCH", Some(n), None) => {
            let Ok(n) = n.parse::<u64>() else {
                return StatusCode::NOT_FOUND.into_response();
            };
            let Some(p) = gh.pulls.iter_mut().find(|p| p["number"].as_u64() == Some(n)) else {
                return StatusCode::NOT_FOUND.into_response();
            };
            if let Ok(patch) = serde_json::from_slice::<Value>(body) {
                for field in ["title", "body", "state"] {
                    if let Some(v) = patch.get(field) {
                        p[field] = v.clone();
                    }
                }
            }
            axum::Json(p.clone()).into_response()
        }
        // PUT /merge: mark merged like the real endpoint does.
        ("PUT", Some(n), Some("merge")) => {
            let Ok(n) = n.parse::<u64>() else {
                return StatusCode::NOT_FOUND.into_response();
            };
            let Some(p) = gh.pulls.iter_mut().find(|p| p["number"].as_u64() == Some(n)) else {
                return StatusCode::NOT_FOUND.into_response();
            };
            p["merged"] = json!(true);
            p["state"] = json!("closed");
            p["merged_at"] = json!("2026-01-01T00:00:00Z");
            p["merge_commit_sha"] = json!("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef");
            axum::Json(json!({"sha": "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef", "merged": true, "message": "Pull Request successfully merged"}))
                .into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

/// The tags the underlying bare repo really has, read on every call: a
/// test pushes tags over git and the fake must see them without knobs.
pub(crate) fn real_tags(git_dir: &std::path::Path) -> Vec<String> {
    let out = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["tag", "--list"])
        .output();
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(str::trim)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

/// `POST .../releases/<id>/assets?name=<name>`: GitHub takes the raw bytes
/// with a `Content-Length` and names the asset from the query, refusing a
/// duplicate name with 422. The response carries the `digest` field (sha256)
/// the sync verifies.
fn upload_asset(state: &RwLock<FakeGitHubInner>, rel_id: &str, query: &str, body: &[u8]) -> Response {
    let name = form_urlencoded::parse(query.as_bytes())
        .find_map(|(k, v)| (k == "name").then(|| v.into_owned()))
        .unwrap_or_default();
    let name = name.as_str();
    if name.is_empty() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            axum::Json(json!({"message": "missing name"})),
        )
            .into_response();
    }
    let Ok(rel_id) = rel_id.parse::<u64>() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut gh = state.write().unwrap();
    if !gh.releases.iter().any(|r| r.id == rel_id) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if gh.immutable {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            axum::Json(json!({"message": "Cannot upload assets to an immutable release."})),
        )
            .into_response();
    }
    if gh.assets.iter().any(|a| a.release_id == rel_id && a.name == name) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            axum::Json(json!({"message": "already_exists", "errors": [{"code": "already_exists", "field": "name"}]})),
        )
            .into_response();
    }
    if gh.fail_next_upload_502 {
        gh.fail_next_upload_502 = false;
        return (StatusCode::BAD_GATEWAY, axum::Json(json!({"message": "bad gateway"}))).into_response();
    }
    gh.next_asset_id += 1;
    let id = gh.next_asset_id;
    let cut = std::mem::take(&mut gh.cut_next_upload);
    let state = if cut { "starter" } else { "uploaded" };
    let digest = if gh.misreport_digest {
        "0".repeat(64)
    } else {
        sha256_hex(body)
    };
    gh.assets.push(FakeAsset {
        id,
        release_id: rel_id,
        name: name.to_string(),
        body: body.to_vec(),
    });
    // The stored release JSON gets an assets[] entry too, exactly the
    // shape a release GET answers with on github.com.
    if let Some(r) = gh.releases.iter_mut().find(|r| r.id == rel_id) {
        let entry = json!({
            "id": id,
            "name": name,
            "size": body.len(),
            "digest": format!("sha256:{digest}"),
            "state": state,
            "browser_download_url": format!("/releases/{rel_id}/assets/{id}/download"),
        });
        r.body["assets"] = match r.body.get("assets") {
            Some(Value::Array(v)) => {
                let mut v = v.clone();
                v.push(entry);
                Value::Array(v)
            }
            _ => Value::Array(vec![entry]),
        };
    }
    if cut {
        return (StatusCode::BAD_GATEWAY, axum::Json(json!({"message": "bad gateway"}))).into_response();
    }
    let asset_json = json!({
        "id": id,
        "name": name,
        "size": body.len(),
        "digest": format!("sha256:{digest}"),
        "state": "uploaded",
    });
    (StatusCode::CREATED, axum::Json(asset_json)).into_response()
}

pub(crate) fn sha256_hex(data: &[u8]) -> String {
    use sha2::Digest;
    use std::fmt::Write;
    let digest: [u8; 32] = {
        let mut h = sha2::Sha256::new();
        h.update(data);
        h.finalize().into()
    };
    digest.iter().fold(String::new(), |mut s, b| {
        write!(s, "{b:02x}").unwrap();
        s
    })
}

//! A stand-in GitHub forge for tests: one axum server answering both git
//! smart-HTTP (clone/fetch/push against a real bare repo under its own git
//! dir) and the REST API v3 subset the forge clients and the release sync
//! exercise (`/api/v3/repos/<owner>/<repo>/releases...`, paginated with
//! `Link` headers, conditional GETs via ETag, creation refused when the
//! tag is missing, 403/429 rate-limit responses with the real headers).
//!
//! Every request is recorded, so a test asserts on what the client
//! actually sent, and knobs (`limit_next`, ...) let a test stage the next
//! response. Later work (#515) adds asset uploads, digests and the
//! immutable-release mode on the same server.
//!
//! Like [`crate::tracker`], a fixture the tests start once and share; the
//! git side is a plain bare repo (created by the caller or via [`Self::bare_repo`]),
//! so pushing to the fake forge is a real git receive-pack.

use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, RwLock};

/// One release as the fake stores it — GitHub's release JSON shape, kept
/// as a value so fields the sync doesn't read yet still come back exactly
/// as they were PUT in.
#[derive(Clone, Debug)]
pub struct FakeRelease {
    pub id: u64,
    pub tag_name: String,
    pub body: Value,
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
    tags: Vec<String>,
    requests: Vec<Recorded>,
}

/// One request the fake saw, enough for a test to assert method, path,
/// query, and body.
#[derive(Clone, Debug)]
pub struct Recorded {
    pub method: String,
    pub path: String,
    pub query: String,
    pub body: Vec<u8>,
}

pub struct FakeGitHub {
    shared: Arc<FakeState>,
    base: String,
    /// Absolute path of the bare repo this forge serves over smart-HTTP.
    pub git_dir: PathBuf,
}

struct FakeState {
    inner: RwLock<FakeGitHubInner>,
    git_dir: PathBuf,
}

impl FakeGitHub {
    /// Starts the server on a random loopback port with an empty repo
    /// named `owner/repo` and no releases. The bare repo is created here
    /// so git pushes land in a real one this same fixture owns.
    pub async fn start(owner: &str, repo: &str) -> FakeGitHub {
        let dir = tempfile::tempdir().expect("tempdir for the fake forge's repo");
        let git_dir = dir.path().join(format!("{repo}.git"));
        std::fs::create_dir_all(&git_dir).unwrap();
        crate::git(
            &git_dir,
            &["init", "--quiet", "--bare", "--initial-branch=main"],
        )
        .await;
        // Leak the tempdir: the fixture lives for the whole test process
        // and a dropped tempdir would unlink the repo under running clones.
        let git_dir = git_dir.canonicalize().unwrap();
        std::mem::forget(dir);

        let shared = Arc::new(FakeState {
            inner: RwLock::new(FakeGitHubInner::default()),
            git_dir: git_dir.clone(),
        });
        let app = axum::Router::new()
            .fallback(handle)
            .with_state(shared.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        FakeGitHub {
            shared,
            base: format!("http://{addr}"),
            git_dir,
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

    /// Stages the next served GET to come back `429 Too Many Requests`
    /// with GitHub's real headers (`retry-after` seconds, `x-ratelimit-*`).
    /// Clears itself after one answer.
    pub fn limit_next(&self, retry_after_secs: u64) {
        self.shared.inner.write().unwrap().limit_next = Some(retry_after_secs);    }

    /// Stages every request for now to come back `403 Forbidden` (a token
    /// that lost its scopes, the real shape a sync has to surface).
    pub fn forbid(&self, on: bool) {
        self.shared.inner.write().unwrap().forbidden = on;
    }

    /// Adds refs the release endpoints can be asked about: creating a
    /// release for a tag that isn't here must fail with 422 (GitHub does).
    pub fn add_tag(&self, name: &str) {
        self.shared.inner.write().unwrap().tags.push(name.to_string());
    }

    /// Every request so far, oldest first.
    pub fn requests(&self) -> Vec<Recorded> {
        self.shared.inner.read().unwrap().requests.clone()
    }

    /// The releases the fake currently holds (id ascending), outside HTTP.
    pub fn releases(&self) -> Vec<FakeRelease> {
        let mut out: Vec<_> = self.shared.inner.read().unwrap().releases.clone();
        out.sort_by_key(|r| r.id);
        out
    }
}

type Shared = Arc<FakeState>;

async fn handle(State(state): State<Shared>, headers: HeaderMap, req: Request) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();
    let body = axum::body::to_bytes(req.into_body(), usize::MAX)
        .await
        .unwrap_or_default();

    state.inner.write().unwrap().requests.push(Recorded {
        method: method.to_string(),
        path: path.clone(),
        query: query.clone(),
        body: body.to_vec(),
    });

    // Knobs first: a staged 403/429 answers before anything else is
    // consulted, whichever path the request named.
    let (limit, forbidden) = {
        let mut s = state.inner.write().unwrap();
        let limit = s.limit_next.take();
        (limit, s.forbidden)
    };
    if forbidden {
        return (StatusCode::FORBIDDEN, axum::Json(json!({"message": "Forbidden"}))).into_response();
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

    if let Some(rest) = path.strip_prefix("/api/v3/repos/") {
            return api_v3(&state.inner, &method, rest, &query, &body);
    }

    StatusCode::NOT_FOUND.into_response()
}

fn rate_limited(retry_after: u64) -> Response {
    let headers = [
        (header::RETRY_AFTER, HeaderValue::from(retry_after)),
        (
            header::HeaderName::from_static("x-ratelimit-remaining"),
            HeaderValue::from_static("0"),
        ),
        (
            header::HeaderName::from_static("x-ratelimit-reset"),
            HeaderValue::from(retry_after),
        ),
    ];
    (
        StatusCode::TOO_MANY_REQUESTS,
        headers,
        axum::Json(json!({"message": "API rate limit exceeded"})),
    )
        .into_response()
}

/// git smart-HTTP exactly the way `gitquarry-core/src/git/http.rs` speaks
/// it: `GET info/refs?service=` advertises with `--advertise-refs`, the
/// `POST /git-<svc>` bodies are handed to `git <svc> --stateless-rpc` and
/// its stdout streamed back. A local path is fine here — the fake IS the
/// remote end, which is the whole point of rejecting local paths in
/// [`gitquarry_forge_clients::check_authority`] but not in a fixture.
async fn git_smart_http(
    git_dir: &std::path::Path,
    method: &Method,
    path: &str,
    query: &str,
    client_protocol: Option<&str>,
    body: Bytes,
) -> Response {
    eprintln!("FAKE git {method} {path}?{query}");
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
    if svc == "upload-pack" {
        if let Some(proto) = client_protocol {
            cmd.env("GIT_PROTOCOL", proto);
        }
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
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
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
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, content_type)],
                body_out,
            )
                .into_response()
        }
        Ok(out) => {
            eprintln!("FAKE git {svc} exited {:?}: {}", out.status, String::from_utf8_lossy(&out.stderr));
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn api_v3(state: &RwLock<FakeGitHubInner>, method: &Method, rest: &str, query: &str, body: &[u8]) -> Response {
    eprintln!("FAKE api_v3 rest={rest:?} method={method}");
    // rest is `<owner>/<repo>/releases[/...]`; only the tail after
    // `releases` matters here.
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
            let page = page_of(query);
            let all = &gh.releases;
            let start = (page.saturating_sub(1)) * 30;
            let slice: Vec<_> = all.iter().skip(start).take(30).collect();
            let etag = format!("W/\"releases-{}-{}\"", all.len(), start);
            let body_json = axum::Json(json!(slice.iter().map(|r| r.body.clone()).collect::<Vec<_>>()));
            let mut headers = HeaderMap::new();
            if start + 30 < all.len() {
                headers.insert(
                    header::LINK,
                    HeaderValue::from_str(&format!(
                        "<{{url}}?page={}&per_page=30>; rel=\"next\"",
                        page + 1
                    ))
                    .unwrap(),
                );
            }
            headers.insert(header::ETAG, HeaderValue::from_str(&etag).unwrap());
            (headers, body_json).into_response()
        }
        // Create: refused with GitHub's real error when the tag doesn't
        // exist — the release sync must surface that, not invent the tag.
        ("POST", []) => {
            let parsed: Value = match serde_json::from_slice(body) {
                Ok(v) => v,
                Err(_) => return (StatusCode::BAD_REQUEST, "malformed JSON").into_response(),
            };
            let tag = parsed.get("tag_name").and_then(Value::as_str).unwrap_or_default();
            if !gh.tags.iter().any(|t| t == tag) {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    axum::Json(json!({"message": "Validation Failed", "errors": [{"field": "tag_name", "code": "missing"}]})),
                )
                    .into_response();
            }
            gh.next_release_id += 1;
            let id = gh.next_release_id;
            let mut stored = parsed.clone();
            stored["id"] = json!(id);
            gh.releases.push(FakeRelease {
                id,
                tag_name: tag.to_string(),
                body: stored.clone(),
            });
            (StatusCode::CREATED, axum::Json(stored)).into_response()
        }
        // Fetch one release by id.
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
            if let Ok(patch) = serde_json::from_slice::<Value>(body) {
                if let Some(body_text) = patch.get("body").and_then(Value::as_str) {
                    r.body["body"] = json!(body_text);
                }
                if let Some(name) = patch.get("name").and_then(Value::as_str) {
                    r.body["name"] = json!(name);
                }
            }
            axum::Json(r.body.clone()).into_response()
        }
        // Delete.
        ("DELETE", [id]) => {
            let Ok(id) = id.parse::<u64>() else {
                return StatusCode::NOT_FOUND.into_response();
            };
            let before = gh.releases.len();
            gh.releases.retain(|r| r.id != id);
            if gh.releases.len() == before {
                return StatusCode::NOT_FOUND.into_response();
            }
            StatusCode::NO_CONTENT.into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

fn page_of(query: &str) -> usize {
    query
        .split('&')
        .find_map(|kv| kv.strip_prefix("page="))
        .and_then(|p| p.parse().ok())
        .unwrap_or(1)
}

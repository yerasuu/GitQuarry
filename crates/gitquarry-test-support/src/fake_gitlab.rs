//! A stand-in GitLab forge for tests: one axum server answering git
//! smart-HTTP against a real bare repo and the `/api/v4` subset the release
//! sync exercises (releases keyed by tag, tag lookups, offset pagination
//! with `Link` and `X-Next-Page`, `PRIVATE-TOKEN` auth).
//!
//! Like GitLab, a release has no id, no draft and no prerelease state, and
//! its assets are links. Every request is recorded; knobs stage the next
//! response.

use crate::fake_github::{Recorded, git_smart_http, rate_limited, real_tags, sha256_hex};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

/// One release as the fake stores it: GitLab's release JSON, kept as a value
/// so a field the sync does not read still comes back as it was written.
#[derive(Clone, Debug)]
pub struct FakeGitLabRelease {
    pub tag_name: String,
    pub body: Value,
}

struct Inner {
    releases: Vec<FakeGitLabRelease>,
    tags: Vec<String>,
    requests: Vec<Recorded>,
    limit_next: Option<u64>,
    forbidden: bool,
    page_size: usize,
    link_override: Option<String>,
    omit_link: bool,
}

struct GitLabState {
    inner: RwLock<Inner>,
    git_dir: PathBuf,
    token: String,
    project: String,
}

type Shared = Arc<GitLabState>;

pub struct FakeGitLab {
    shared: Shared,
    base: String,
    /// Absolute path of the bare repo served over smart-HTTP.
    pub git_dir: PathBuf,
    /// What every API request must present as `PRIVATE-TOKEN`.
    pub token: String,
}

impl FakeGitLab {
    /// Starts the server on a random loopback port with an empty bare repo
    /// for `project` (`group/name`, subgroups allowed) and no releases.
    pub async fn start(project: &str) -> FakeGitLab {
        let dir = tempfile::tempdir().expect("tempdir for the fake forge's repo");
        let git_dir = dir.path().join("project.git");
        std::fs::create_dir_all(&git_dir).unwrap();
        crate::git(&git_dir, &["init", "--quiet", "--bare", "--initial-branch=main"]).await;
        // The fixture lives for the whole test process; a dropped tempdir
        // would unlink the repo under running clones.
        let git_dir = git_dir.canonicalize().unwrap();
        std::mem::forget(dir);

        let token = "gitlab-token".to_string();
        let shared = Arc::new(GitLabState {
            inner: RwLock::new(Inner {
                releases: Vec::new(),
                tags: Vec::new(),
                requests: Vec::new(),
                limit_next: None,
                forbidden: false,
                page_size: 100,
                link_override: None,
                omit_link: false,
            }),
            git_dir: git_dir.clone(),
            token: token.clone(),
            project: project.to_string(),
        });
        let app = axum::Router::new().fallback(handle).with_state(shared.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        FakeGitLab {
            shared,
            base: format!("http://{addr}"),
            git_dir,
            token,
        }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// `<base>/<project>.git`: both the git remote and, with `/api/v4` after
    /// the host, what the REST client derives its API base from.
    pub fn repo_url(&self) -> String {
        format!("{}/{}.git", self.base, self.shared.project)
    }

    /// The next served API request is answered `429` with `retry-after`.
    pub fn limit_next(&self, retry_after_secs: u64) {
        self.shared.inner.write().unwrap().limit_next = Some(retry_after_secs);
    }

    /// Every API request answers `403`.
    pub fn forbid(&self, on: bool) {
        self.shared.inner.write().unwrap().forbidden = on;
    }

    /// Adds a tag the API knows without it being in git.
    pub fn add_tag(&self, name: &str) {
        self.shared.inner.write().unwrap().tags.push(name.to_string());
    }

    /// Releases per list page, to force pagination with few releases.
    pub fn page_size(&self, size: usize) {
        self.shared.inner.write().unwrap().page_size = size;
    }

    /// The list's `Link: rel="next"` points at `location` instead of the
    /// next page of this server; `None` restores it.
    pub fn link_override(&self, location: Option<&str>) {
        self.shared.inner.write().unwrap().link_override = location.map(str::to_string);
    }

    /// With `true`, the list answers `X-Next-Page` only, no `Link` header.
    pub fn omit_link(&self, on: bool) {
        self.shared.inner.write().unwrap().omit_link = on;
    }

    /// Sets one key of a stored release's JSON outside HTTP, as an edit in
    /// the forge's own UI would.
    pub fn set_release_field(&self, tag: &str, key: &str, value: Value) {
        let mut inner = self.shared.inner.write().unwrap();
        inner
            .releases
            .iter_mut()
            .find(|r| r.tag_name == tag)
            .expect("no such fake release")
            .body[key] = value;
    }

    /// Adds a link asset to a stored release outside HTTP.
    pub fn add_link(&self, tag: &str, name: &str, url: &str) {
        let mut inner = self.shared.inner.write().unwrap();
        let release = inner
            .releases
            .iter_mut()
            .find(|r| r.tag_name == tag)
            .expect("no such fake release");
        let links = release.body["assets"]["links"].as_array_mut().unwrap();
        let id = links.len() + 1;
        links.push(json!({"id": id, "name": name, "url": url, "link_type": "other"}));
        release.body["assets"]["count"] = json!(links.len());
    }

    pub fn releases(&self) -> Vec<FakeGitLabRelease> {
        self.shared.inner.read().unwrap().releases.clone()
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.shared.inner.read().unwrap().requests.clone()
    }
}

fn record(state: &GitLabState, method: &str, path: &str, query: &str, body: &[u8], headers: &HeaderMap) {
    state.inner.write().unwrap().requests.push(Recorded {
        method: method.to_string(),
        path: path.to_string(),
        query: query.to_string(),
        body: body.to_vec(),
        headers: headers
            .iter()
            .filter_map(|(k, v)| v.to_str().ok().map(|v| (k.as_str().to_string(), v.to_string())))
            .collect::<BTreeMap<_, _>>(),
    });
}

fn percent_decode(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok());
        match (bytes[i], hex.and_then(|h| u8::from_str_radix(h, 16).ok())) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (byte, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn handle(State(state): State<Shared>, headers: HeaderMap, req: Request) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();
    let body = axum::body::to_bytes(req.into_body(), usize::MAX)
        .await
        .unwrap_or_default();
    record(&state, method.as_str(), &path, &query, &body, &headers);

    if path.ends_with("/info/refs") || path.contains("/git-upload-pack") || path.contains("/git-receive-pack") {
        let protocol = headers
            .get("git-protocol")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        return git_smart_http(&state.git_dir, &method, &path, &query, protocol.as_deref(), body).await;
    }

    let (limit, forbidden) = {
        let mut s = state.inner.write().unwrap();
        (s.limit_next.take(), s.forbidden)
    };
    if forbidden {
        return (StatusCode::FORBIDDEN, axum::Json(json!({"message": "403 Forbidden"}))).into_response();
    }
    if let Some(secs) = limit {
        // GitLab sends `RateLimit-*` and `Retry-After`, not GitHub's headers.
        let mut resp = rate_limited(secs);
        for name in ["x-ratelimit-remaining", "x-ratelimit-reset"] {
            resp.headers_mut().remove(name);
        }
        return resp;
    }

    let authorized = headers.get("private-token").and_then(|v| v.to_str().ok()) == Some(state.token.as_str());
    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"message": "401 Unauthorized"})),
        )
            .into_response();
    }
    let Some(rest) = path.strip_prefix("/api/v4/projects/") else {
        return not_found();
    };
    let mut segments = rest.split('/').filter(|s| !s.is_empty()).map(percent_decode);
    if segments.next().as_deref() != Some(state.project.as_str()) {
        return not_found();
    }
    let segments: Vec<String> = segments.collect();
    let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("127.0.0.1");
    let api = Api {
        state: &state,
        host,
        query: &query,
        body: &body,
        if_none_match: headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()),
    };
    api.route(&method, &segments)
}

struct Api<'a> {
    state: &'a GitLabState,
    host: &'a str,
    query: &'a str,
    body: &'a [u8],
    if_none_match: Option<&'a str>,
}

impl Api<'_> {
    fn route(&self, method: &Method, segments: &[&str]) -> Response {
        let tag_known = |tag: &str| {
            real_tags(&self.state.git_dir).iter().any(|t| t == tag)
                || self.state.inner.read().unwrap().tags.iter().any(|t| t == tag)
        };
        match (method.as_str(), segments) {
            ("GET", ["repository", "tags", tag]) => {
                if tag_known(tag) {
                    axum::Json(json!({"name": tag, "commit": {"id": "0"}})).into_response()
                } else {
                    not_found()
                }
            }
            ("GET", ["releases"]) => self.list_releases(),
            ("POST", ["releases"]) => self.create_release(&tag_known),
            ("GET", ["releases", tag]) => {
                let inner = self.state.inner.read().unwrap();
                match inner.releases.iter().find(|r| r.tag_name == *tag) {
                    Some(r) => axum::Json(r.body.clone()).into_response(),
                    None => not_found(),
                }
            }
            ("PUT", ["releases", tag]) => self.edit_release(tag),
            ("DELETE", ["releases", tag]) => {
                let mut inner = self.state.inner.write().unwrap();
                let Some(at) = inner.releases.iter().position(|r| r.tag_name == *tag) else {
                    return not_found();
                };
                let gone = inner.releases.remove(at);
                axum::Json(gone.body).into_response()
            }
            _ => not_found(),
        }
    }

    fn list_releases(&self) -> Response {
        let inner = self.state.inner.read().unwrap();
        let size = inner.page_size.max(1);
        let page = form_urlencoded::parse(self.query.as_bytes())
            .find_map(|(k, v)| (k == "page").then(|| v.parse::<usize>().unwrap_or(1)))
            .unwrap_or(1)
            .max(1);
        let start = (page - 1) * size;
        // GitLab lists newest `released_at` first.
        let slice: Vec<Value> = inner
            .releases
            .iter()
            .rev()
            .skip(start)
            .take(size)
            .map(|r| r.body.clone())
            .collect();
        let mut headers = HeaderMap::new();
        let more = start + size < inner.releases.len();
        if more {
            headers.insert(
                header::HeaderName::from_static("x-next-page"),
                HeaderValue::from(page + 1),
            );
            if !inner.omit_link {
                let default = format!(
                    "http://{}/api/v4/projects/{}/releases?per_page={size}&page={}",
                    self.host,
                    self.state.project.replace('/', "%2F"),
                    page + 1
                );
                let next = inner.link_override.clone().unwrap_or(default);
                headers.insert(
                    header::LINK,
                    HeaderValue::from_str(&format!("<{next}>; rel=\"next\"")).unwrap(),
                );
            }
        } else {
            headers.insert(
                header::HeaderName::from_static("x-next-page"),
                HeaderValue::from_static(""),
            );
        }
        headers.insert(
            header::HeaderName::from_static("x-total"),
            HeaderValue::from(inner.releases.len()),
        );
        // GitLab's API answers every GET with a weak ETag of its body.
        let body = serde_json::to_vec(&slice).unwrap();
        let etag = format!("W/\"{}\"", &sha256_hex(&body)[..32]);
        if self.if_none_match == Some(etag.as_str()) {
            return (StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response();
        }
        headers.insert(header::ETAG, HeaderValue::from_str(&etag).unwrap());
        (headers, axum::Json(slice)).into_response()
    }

    fn create_release(&self, tag_known: &dyn Fn(&str) -> bool) -> Response {
        let Ok(parsed) = serde_json::from_slice::<Value>(self.body) else {
            return (StatusCode::BAD_REQUEST, "malformed JSON").into_response();
        };
        let tag = parsed.get("tag_name").and_then(Value::as_str).unwrap_or_default();
        // Without a `ref`, GitLab refuses a release for a tag it lacks.
        if !tag_known(tag) {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({"message": "Tag does not exist"})),
            )
                .into_response();
        }
        let mut inner = self.state.inner.write().unwrap();
        if inner.releases.iter().any(|r| r.tag_name == tag) {
            return (
                StatusCode::CONFLICT,
                axum::Json(json!({"message": "Release already exists"})),
            )
                .into_response();
        }
        let now = gitquarry_wire::time::now_stamp();
        let name = match parsed.get("name").and_then(Value::as_str) {
            Some(name) if !name.is_empty() => json!(name),
            _ => json!(tag),
        };
        let stored = json!({
            "tag_name": tag,
            "name": name,
            "description": parsed.get("description").cloned().unwrap_or(json!("")),
            "created_at": now,
            "released_at": now,
            "upcoming_release": false,
            "assets": {"count": 0, "sources": [], "links": []},
        });
        inner.releases.push(FakeGitLabRelease {
            tag_name: tag.to_string(),
            body: stored.clone(),
        });
        (StatusCode::CREATED, axum::Json(stored)).into_response()
    }

    fn edit_release(&self, tag: &str) -> Response {
        let mut inner = self.state.inner.write().unwrap();
        let Some(release) = inner.releases.iter_mut().find(|r| r.tag_name == tag) else {
            return not_found();
        };
        if let Ok(patch) = serde_json::from_slice::<Value>(self.body) {
            for key in ["name", "description"] {
                if let Some(value) = patch.get(key) {
                    release.body[key] = value.clone();
                }
            }
        }
        axum::Json(release.body.clone()).into_response()
    }
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, axum::Json(json!({"message": "404 Not found"}))).into_response()
}

//! A stand-in Gitea/Forgejo forge for tests: one axum server answering git
//! smart-HTTP against a real bare repo and the `/api/v1` subset the release
//! sync exercises (releases, attachments uploaded as multipart, `Link`
//! pagination, no ETag and no digests, as Gitea has neither).
//!
//! Attachment bytes are served from `/attachments/<uuid>`, which redirects
//! to a signed URL on a second listener (Gitea's object-storage mode), so a
//! client meets the host change and must not carry its token across it.
//! Every request is recorded; knobs stage the next response.

use crate::fake_github::{Recorded, git_smart_http, rate_limited, real_tags, sha256_hex};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

/// One release as the fake stores it: Gitea's release JSON, kept as a value
/// so a field the sync does not read still comes back as it was written.
#[derive(Clone, Debug)]
pub struct FakeGiteaRelease {
    pub id: u64,
    pub tag_name: String,
    pub body: Value,
}

/// One attachment and the raw bytes the storage host serves for it.
#[derive(Clone, Debug)]
pub struct FakeGiteaAsset {
    pub id: u64,
    pub release_id: u64,
    pub name: String,
    pub uuid: String,
    pub body: Vec<u8>,
}

struct Inner {
    releases: Vec<FakeGiteaRelease>,
    assets: Vec<FakeGiteaAsset>,
    next_release_id: u64,
    next_asset_id: u64,
    tags: Vec<String>,
    requests: Vec<Recorded>,
    limit_next: Option<u64>,
    forbidden: bool,
    page_size: usize,
    fail_next_upload_502: bool,
    serve_direct: bool,
    redirect_override: Option<String>,
    download_override: Option<Vec<u8>>,
}

struct GiteaState {
    inner: RwLock<Inner>,
    git_dir: PathBuf,
    storage: RwLock<String>,
    token: String,
}

type Shared = Arc<GiteaState>;

pub struct FakeGitea {
    shared: Shared,
    base: String,
    /// The second listener attachment downloads redirect to.
    pub storage_base: String,
    /// Absolute path of the bare repo served over smart-HTTP.
    pub git_dir: PathBuf,
    /// What every API request must present as `Authorization: token <it>`.
    pub token: String,
}

impl FakeGitea {
    /// Starts the server on a random loopback port with an empty bare repo
    /// named `repo` and no releases.
    pub async fn start(_owner: &str, repo: &str) -> FakeGitea {
        let dir = tempfile::tempdir().expect("tempdir for the fake forge's repo");
        let git_dir = dir.path().join(format!("{repo}.git"));
        std::fs::create_dir_all(&git_dir).unwrap();
        crate::git(&git_dir, &["init", "--quiet", "--bare", "--initial-branch=main"]).await;
        // The fixture lives for the whole test process; a dropped tempdir
        // would unlink the repo under running clones.
        let git_dir = git_dir.canonicalize().unwrap();
        std::mem::forget(dir);

        let token = format!("gitea-token-{repo}");
        let shared = Arc::new(GiteaState {
            inner: RwLock::new(Inner {
                releases: Vec::new(),
                assets: Vec::new(),
                next_release_id: 0,
                next_asset_id: 0,
                tags: Vec::new(),
                requests: Vec::new(),
                limit_next: None,
                forbidden: false,
                page_size: 50,
                fail_next_upload_502: false,
                serve_direct: false,
                redirect_override: None,
                download_override: None,
            }),
            git_dir: git_dir.clone(),
            storage: RwLock::new(String::new()),
            token: token.clone(),
        });
        let app = axum::Router::new().fallback(handle).with_state(shared.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let storage_app = axum::Router::new().fallback(storage_handle).with_state(shared.clone());
        let storage = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let storage_addr = storage.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(storage, storage_app).await.unwrap() });
        *shared.storage.write().unwrap() = format!("http://{storage_addr}");
        FakeGitea {
            shared,
            base: format!("http://{addr}"),
            storage_base: format!("http://{storage_addr}"),
            git_dir,
            token,
        }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// `<base>/<owner>/<repo>.git`: both the git remote and, with
    /// `/api/v1` after the host, the mirror URL the REST client derives its
    /// API base from.
    pub fn repo_url(&self, owner: &str, repo: &str) -> String {
        format!("{}/{owner}/{repo}.git", self.base)
    }

    pub fn api_url(&self, owner: &str, repo: &str) -> String {
        format!("{}/api/v1/repos/{owner}/{repo}", self.base)
    }

    /// The next served API request is answered `429` with `retry-after`.
    pub fn limit_next(&self, retry_after_secs: u64) {
        self.shared.inner.write().unwrap().limit_next = Some(retry_after_secs);
    }

    /// Every API request answers `403`.
    pub fn forbid(&self, on: bool) {
        self.shared.inner.write().unwrap().forbidden = on;
    }

    /// Adds a tag the release endpoints know without it being in git.
    pub fn add_tag(&self, name: &str) {
        self.shared.inner.write().unwrap().tags.push(name.to_string());
    }

    /// Releases per list page, to force `Link` pagination with few releases.
    pub fn page_size(&self, size: usize) {
        self.shared.inner.write().unwrap().page_size = size;
    }

    /// The next attachment upload answers `502` without storing anything.
    pub fn fail_next_upload_502(&self) {
        self.shared.inner.write().unwrap().fail_next_upload_502 = true;
    }

    /// With `true`, `/attachments/<uuid>` answers the bytes itself instead of
    /// redirecting to the storage host.
    pub fn serve_direct(&self, on: bool) {
        self.shared.inner.write().unwrap().serve_direct = on;
    }

    /// The attachment endpoint's redirect points at `location` instead of
    /// the storage host; `None` restores it.
    pub fn redirect_override(&self, location: Option<&str>) {
        self.shared.inner.write().unwrap().redirect_override = location.map(str::to_string);
    }

    /// The storage host serves `bytes` instead of what was uploaded.
    pub fn download_override(&self, bytes: Option<&[u8]>) {
        self.shared.inner.write().unwrap().download_override = bytes.map(<[u8]>::to_vec);
    }

    /// The query a storage URL carries and requires.
    pub fn signed_query(&self) -> String {
        signed_query(&self.shared.token)
    }

    /// Sets one key of a stored release's JSON outside HTTP, as an edit in
    /// the forge's own UI would.
    pub fn set_release_field(&self, id: u64, key: &str, value: Value) {
        let mut inner = self.shared.inner.write().unwrap();
        inner
            .releases
            .iter_mut()
            .find(|r| r.id == id)
            .expect("no such fake release")
            .body[key] = value;
    }

    pub fn releases(&self) -> Vec<FakeGiteaRelease> {
        let mut out = self.shared.inner.read().unwrap().releases.clone();
        out.sort_by_key(|r| r.id);
        out
    }

    pub fn assets(&self) -> Vec<FakeGiteaAsset> {
        let mut out = self.shared.inner.read().unwrap().assets.clone();
        out.sort_by_key(|a| a.id);
        out
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.shared.inner.read().unwrap().requests.clone()
    }
}

fn signed_query(token: &str) -> String {
    format!("X-Amz-Expires=300&X-Amz-Signature=sig-{token}")
}

fn record(state: &GiteaState, method: &str, path: &str, query: &str, body: &[u8], headers: &HeaderMap) {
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
        return (StatusCode::FORBIDDEN, axum::Json(json!({"message": "Forbidden"}))).into_response();
    }
    if let Some(secs) = limit {
        // Gitea sends no `x-ratelimit-*`; a 429 with `retry-after` is all
        // a proxy in front of it adds.
        let mut resp = rate_limited(secs);
        for name in ["x-ratelimit-remaining", "x-ratelimit-reset"] {
            resp.headers_mut().remove(name);
        }
        return resp;
    }

    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("token "));
    let authorized = presented == Some(state.token.as_str());
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("127.0.0.1");

    if let Some(uuid) = path.strip_prefix("/attachments/") {
        // Gitea answers 404 for a private repo's attachment to a request it
        // cannot authenticate.
        if !authorized || method != Method::GET {
            return StatusCode::NOT_FOUND.into_response();
        }
        return attachment(&state, uuid);
    }
    let Some(rest) = path.strip_prefix("/api/v1/repos/") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"message": "user does not exist [uid: 0, name: ]"})),
        )
            .into_response();
    }
    let Some((owner_repo, tail)) = rest.split_once('/').and_then(|(owner, t)| {
        let (repo, tail) = t.split_once('/')?;
        Some((format!("{owner}/{repo}"), tail.to_string()))
    }) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let segments: Vec<&str> = tail.split('/').filter(|s| !s.is_empty()).collect();
    let api = Api {
        state: &state,
        host,
        owner_repo: &owner_repo,
        query: &query,
        headers: &headers,
        body: &body,
    };
    api.route(&method, &segments)
}

struct Api<'a> {
    state: &'a GiteaState,
    host: &'a str,
    owner_repo: &'a str,
    query: &'a str,
    headers: &'a HeaderMap,
    body: &'a [u8],
}

impl Api<'_> {
    fn route(&self, method: &Method, segments: &[&str]) -> Response {
        let tag_known = |tag: &str| {
            real_tags(&self.state.git_dir).iter().any(|t| t == tag)
                || self.state.inner.read().unwrap().tags.iter().any(|t| t == tag)
        };
        match (method.as_str(), segments) {
            ("GET", ["tags", tag]) => {
                if tag_known(tag) {
                    axum::Json(json!({"name": tag, "id": "0", "commit": {"sha": "0"}})).into_response()
                } else {
                    not_found()
                }
            }
            ("GET", ["releases"]) => self.list_releases(),
            ("POST", ["releases"]) => self.create_release(&tag_known),
            ("GET", ["releases", "tags", tag]) => {
                let inner = self.state.inner.read().unwrap();
                match inner.releases.iter().find(|r| r.tag_name == *tag) {
                    Some(r) => axum::Json(r.body.clone()).into_response(),
                    None => not_found(),
                }
            }
            ("GET", ["releases", id]) => {
                let inner = self.state.inner.read().unwrap();
                match inner.releases.iter().find(|r| id.parse() == Ok(r.id)) {
                    Some(r) => axum::Json(r.body.clone()).into_response(),
                    None => not_found(),
                }
            }
            ("PATCH", ["releases", id]) => self.edit_release(id),
            ("DELETE", ["releases", id]) => {
                let mut inner = self.state.inner.write().unwrap();
                let Some(at) = inner.releases.iter().position(|r| id.parse() == Ok(r.id)) else {
                    return not_found();
                };
                let gone = inner.releases.remove(at);
                inner.assets.retain(|a| a.release_id != gone.id);
                StatusCode::NO_CONTENT.into_response()
            }
            ("GET", ["releases", id, "assets"]) => {
                let inner = self.state.inner.read().unwrap();
                match inner.releases.iter().find(|r| id.parse() == Ok(r.id)) {
                    Some(r) => axum::Json(r.body["assets"].clone()).into_response(),
                    None => not_found(),
                }
            }
            ("POST", ["releases", id, "assets"]) => self.upload(id),
            ("DELETE", ["releases", id, "assets", asset]) => self.delete_asset(id, asset),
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
        let slice: Vec<Value> = inner
            .releases
            .iter()
            .skip(start)
            .take(size)
            .map(|r| r.body.clone())
            .collect();
        let mut headers = HeaderMap::new();
        if start + size < inner.releases.len() {
            let root = format!("http://{}/api/v1/repos/{}/releases", self.host, self.owner_repo);
            let last = inner.releases.len().div_ceil(size);
            headers.insert(
                header::LINK,
                HeaderValue::from_str(&format!(
                    "<{root}?limit={size}&page={}>; rel=\"next\",<{root}?limit={size}&page={last}>; rel=\"last\"",
                    page + 1
                ))
                .unwrap(),
            );
        }
        headers.insert(
            header::HeaderName::from_static("x-total-count"),
            HeaderValue::from(inner.releases.len()),
        );
        (headers, axum::Json(slice)).into_response()
    }

    fn create_release(&self, tag_known: &dyn Fn(&str) -> bool) -> Response {
        let Ok(parsed) = serde_json::from_slice::<Value>(self.body) else {
            return (StatusCode::BAD_REQUEST, "malformed JSON").into_response();
        };
        let tag = parsed.get("tag_name").and_then(Value::as_str).unwrap_or_default();
        let mut inner = self.state.inner.write().unwrap();
        if inner.releases.iter().any(|r| r.tag_name == tag) {
            return (
                StatusCode::CONFLICT,
                axum::Json(json!({"message": "Release tag already exists: ".to_string() + tag})),
            )
                .into_response();
        }
        // Gitea cuts a missing tag from `target_commitish` (the default
        // branch) instead of refusing, which is why the client asks first.
        if !tag_known(tag) {
            inner.tags.push(tag.to_string());
        }
        inner.next_release_id += 1;
        let id = inner.next_release_id;
        let now = gitquarry_wire::time::now_stamp();
        let stored = json!({
            "id": id,
            "tag_name": tag,
            "target_commitish": "main",
            "name": parsed.get("name").cloned().unwrap_or(json!("")),
            "body": parsed.get("body").cloned().unwrap_or(json!("")),
            "draft": parsed.get("draft").cloned().unwrap_or(json!(false)),
            "prerelease": parsed.get("prerelease").cloned().unwrap_or(json!(false)),
            "created_at": now,
            // Gitea reports the creation time here even for a draft.
            "published_at": now,
            "assets": [],
        });
        inner.releases.push(FakeGiteaRelease {
            id,
            tag_name: tag.to_string(),
            body: stored.clone(),
        });
        (StatusCode::CREATED, axum::Json(stored)).into_response()
    }

    fn edit_release(&self, id: &str) -> Response {
        let mut inner = self.state.inner.write().unwrap();
        let Some(release) = inner.releases.iter_mut().find(|r| id.parse() == Ok(r.id)) else {
            return not_found();
        };
        if let Ok(patch) = serde_json::from_slice::<Value>(self.body) {
            for key in ["name", "body", "draft", "prerelease"] {
                if let Some(value) = patch.get(key) {
                    release.body[key] = value.clone();
                }
            }
        }
        axum::Json(release.body.clone()).into_response()
    }

    fn upload(&self, id: &str) -> Response {
        let Some((file_name, bytes)) = multipart_attachment(self.headers, self.body) else {
            return (StatusCode::BAD_REQUEST, "no attachment part").into_response();
        };
        let name = form_urlencoded::parse(self.query.as_bytes())
            .find_map(|(k, v)| (k == "name").then(|| v.into_owned()))
            .unwrap_or(file_name);
        let mut inner = self.state.inner.write().unwrap();
        let Some(rel_id) = inner.releases.iter().find(|r| id.parse() == Ok(r.id)).map(|r| r.id) else {
            return not_found();
        };
        if std::mem::take(&mut inner.fail_next_upload_502) {
            return (StatusCode::BAD_GATEWAY, "bad gateway").into_response();
        }
        inner.next_asset_id += 1;
        let asset_id = inner.next_asset_id;
        let hash = sha256_hex(format!("{}:{asset_id}", self.state.token).as_bytes());
        let uuid = format!(
            "{}-{}-{}-{}-{}",
            &hash[0..8],
            &hash[8..12],
            &hash[12..16],
            &hash[16..20],
            &hash[20..32]
        );
        let tag = inner
            .releases
            .iter()
            .find(|r| r.id == rel_id)
            .map(|r| r.tag_name.clone())
            .unwrap_or_default();
        let entry = json!({
            "id": asset_id,
            "name": name,
            "size": bytes.len(),
            "download_count": 0,
            "created_at": gitquarry_wire::time::now_stamp(),
            "uuid": uuid,
            "browser_download_url": format!("http://{}/{}/releases/download/{tag}/{name}", self.host, self.owner_repo),
        });
        inner.assets.push(FakeGiteaAsset {
            id: asset_id,
            release_id: rel_id,
            name,
            uuid,
            body: bytes,
        });
        if let Some(release) = inner.releases.iter_mut().find(|r| r.id == rel_id)
            && let Some(assets) = release.body["assets"].as_array_mut()
        {
            assets.push(entry.clone());
        }
        (StatusCode::CREATED, axum::Json(entry)).into_response()
    }

    fn delete_asset(&self, release: &str, asset: &str) -> Response {
        let mut inner = self.state.inner.write().unwrap();
        let (Ok(release), Ok(asset)) = (release.parse::<u64>(), asset.parse::<u64>()) else {
            return not_found();
        };
        let before = inner.assets.len();
        inner.assets.retain(|a| !(a.id == asset && a.release_id == release));
        if inner.assets.len() == before {
            return not_found();
        }
        if let Some(r) = inner.releases.iter_mut().find(|r| r.id == release)
            && let Some(assets) = r.body["assets"].as_array_mut()
        {
            assets.retain(|a| a["id"].as_u64() != Some(asset));
        }
        StatusCode::NO_CONTENT.into_response()
    }
}

fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        axum::Json(json!({"message": "The target couldn't be found."})),
    )
        .into_response()
}

/// `/attachments/<uuid>`: the bytes, or a redirect to the storage host.
fn attachment(state: &GiteaState, uuid: &str) -> Response {
    let inner = state.inner.read().unwrap();
    let Some(asset) = inner.assets.iter().find(|a| a.uuid == uuid) else {
        return not_found();
    };
    if inner.serve_direct {
        let bytes = inner.download_override.clone().unwrap_or_else(|| asset.body.clone());
        return (
            StatusCode::OK,
            [(header::CONTENT_LENGTH, HeaderValue::from(bytes.len()))],
            bytes,
        )
            .into_response();
    }
    let location = inner.redirect_override.clone().unwrap_or_else(|| {
        format!(
            "{}/{uuid}?{}",
            state.storage.read().unwrap(),
            signed_query(&state.token)
        )
    });
    Response::builder()
        .status(StatusCode::FOUND)
        .header(header::LOCATION, location)
        .body(axum::body::Body::empty())
        .unwrap()
}

/// The object-storage host: answers only a signed URL without an
/// `Authorization` header, like S3 does.
async fn storage_handle(State(state): State<Shared>, headers: HeaderMap, req: Request) -> Response {
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();
    record(&state, "DOWNLOAD", &path, &query, &[], &headers);
    if headers.contains_key(header::AUTHORIZATION) {
        return (StatusCode::BAD_REQUEST, "Only one auth mechanism allowed").into_response();
    }
    if query != signed_query(&state.token) {
        return (
            StatusCode::FORBIDDEN,
            "Request has expired or the signature does not match",
        )
            .into_response();
    }
    let inner = state.inner.read().unwrap();
    match inner.assets.iter().find(|a| path == format!("/{}", a.uuid)) {
        Some(asset) => {
            let bytes = inner.download_override.clone().unwrap_or_else(|| asset.body.clone());
            (
                StatusCode::OK,
                [(header::CONTENT_LENGTH, HeaderValue::from(bytes.len()))],
                bytes,
            )
                .into_response()
        }
        None => not_found(),
    }
}

/// The `attachment` part of a `multipart/form-data` body: its filename and
/// content.
fn multipart_attachment(headers: &HeaderMap, body: &[u8]) -> Option<(String, Vec<u8>)> {
    let content_type = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
    let boundary = content_type
        .split(';')
        .find_map(|p| p.trim().strip_prefix("boundary="))?;
    let delimiter = format!("--{}", boundary.trim_matches('"')).into_bytes();
    let find = |hay: &[u8], needle: &[u8], from: usize| {
        hay.get(from..)?
            .windows(needle.len())
            .position(|w| w == needle)
            .map(|at| at + from)
    };
    let mut at = find(body, &delimiter, 0)?;
    while let Some(next) = find(body, &delimiter, at + delimiter.len()) {
        let part = &body[at + delimiter.len()..next];
        let split = find(part, b"\r\n\r\n", 0)?;
        let head = String::from_utf8_lossy(&part[..split]);
        if head.contains("name=\"attachment\"") {
            let file_name = head
                .split("filename=\"")
                .nth(1)
                .and_then(|r| r.split('"').next())
                .unwrap_or_default()
                .to_string();
            let content = part[split + 4..].strip_suffix(b"\r\n").unwrap_or(&part[split + 4..]);
            return Some((file_name, content.to_vec()));
        }
        at = next;
    }
    None
}

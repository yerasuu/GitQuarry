//! An S3 endpoint that ignores `If-Match` on `DELETE`, as MinIO does.
//!
//! `s3db` finds that out with a probe and from then on deletes an entry with a `PUT` of
//! a marker over it, so no `DELETE` at the entry's key arrives here.

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use gitquarry_core::app::AppContext;
use s3db::{BackendConfig, S3Params};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

const BUCKET: &str = "bucket";

#[derive(Default)]
struct Objects {
    by_key: HashMap<String, (String, Bytes)>,
    written: u32,
    lose_next_put_reply: bool,
    lose_put_reply_at: Option<String>,
    refuse_writes_from: Option<String>,
    refuses_writes: bool,
    refuses_deletes: bool,
    ignores_put_conditions: bool,
    hides_nested: bool,
    rival: Option<(String, Bytes)>,
    held: Option<(Method, String, Arc<Signals>)>,
}

#[derive(Default)]
struct Signals {
    reached: Notify,
    resume: Notify,
}

/// A request that [`FakeS3::hold_next`] keeps without an answer.
pub struct HeldAnswer(Arc<Signals>);

impl HeldAnswer {
    /// Resolves once the request has had its effect and waits for its answer.
    pub async fn reached(&self) {
        self.0.reached.notified().await;
    }

    pub fn let_go(&self) {
        self.0.resume.notify_one();
    }
}

/// Objects by key, without range reads or multipart uploads, and with listings of a
/// single page. It serves until the test's runtime ends.
pub struct FakeS3 {
    addr: SocketAddr,
    objects: Arc<Mutex<Objects>>,
}

impl FakeS3 {
    pub async fn start() -> Self {
        let objects = Arc::<Mutex<Objects>>::default();
        let app = Router::new()
            .route(&format!("/{BUCKET}"), get(list).post(delete_many))
            .route(&format!("/{BUCKET}/"), get(list).post(delete_many))
            .route(&format!("/{BUCKET}/{{*key}}"), any(object))
            .layer(DefaultBodyLimit::disable())
            .with_state(Arc::clone(&objects));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binding the fake S3 endpoint");
        let addr = listener.local_addr().expect("reading the bound address");
        tokio::spawn(async move { axum::serve(listener, app).await });
        FakeS3 { addr, objects }
    }

    pub fn params(&self) -> S3Params {
        let mut params = S3Params::new(BUCKET, "id", "secret".to_string().into());
        params.region = Some("us-east-1".to_string());
        params.endpoint_url = Some(format!("http://{}", self.addr));
        params.path_style = true;
        params.allow_insecure_http = true;
        params
    }

    /// `ctx` over this endpoint, opened as a server opens it.
    pub fn serve(&self, ctx: AppContext) -> AppContext {
        AppContext {
            backend: gitquarry_config::open_bucket(&BackendConfig::S3(self.params())).expect("opening the fake S3"),
            ..ctx
        }
    }

    /// The object at `key` as the bucket holds it, also where a driver of `s3db`
    /// reads nothing.
    pub fn stored(&self, key: &str) -> Option<Bytes> {
        let objects = self.objects.lock().expect("the fake S3 objects");
        objects.by_key.get(key).map(|(_, body)| body.clone())
    }

    /// From now on an object below the key of another one is left out of the listings, as MinIO does.
    pub fn hide_nested_keys(&self) {
        self.objects.lock().expect("the fake S3 objects").hides_nested = true;
    }

    /// The next `PUT` is stored and answered with a 500, as when a proxy loses
    /// the answer on its way back.
    pub fn lose_next_put_reply(&self) {
        self.objects.lock().expect("the fake S3 objects").lose_next_put_reply = true;
    }

    /// As [`FakeS3::lose_next_put_reply`], for the next `PUT` at `key`.
    pub fn lose_put_reply_at(&self, key: impl Into<String>) {
        self.objects.lock().expect("the fake S3 objects").lose_put_reply_at = Some(key.into());
    }

    /// The next `PUT` at `key` and every write after it are denied, until
    /// [`FakeS3::accept_writes`].
    pub fn refuse_writes_from(&self, key: impl Into<String>) {
        self.objects.lock().expect("the fake S3 objects").refuse_writes_from = Some(key.into());
    }

    /// Every write is denied from now on, as with credentials that may only read.
    pub fn refuse_writes(&self) {
        self.objects.lock().expect("the fake S3 objects").refuses_writes = true;
    }

    /// Every delete is denied from now on, as with credentials that may only add.
    pub fn refuse_deletes(&self) {
        self.objects.lock().expect("the fake S3 objects").refuses_deletes = true;
    }

    /// From now on a `PUT` is stored whatever its `If-Match` or `If-None-Match` says.
    pub fn ignore_put_conditions(&self) {
        self.objects.lock().expect("the fake S3 objects").ignores_put_conditions = true;
    }

    pub fn accept_writes(&self) {
        self.objects.lock().expect("the fake S3 objects").refuses_writes = false;
    }

    /// Another client stores `body` at `key` right before the next `PUT` there.
    pub fn beat_next_put(&self, key: impl Into<String>, body: impl Into<Bytes>) {
        self.objects.lock().expect("the fake S3 objects").rival = Some((key.into(), body.into()));
    }

    /// The next `method` on a key that starts with `prefix` is done, and answered
    /// only once let go.
    pub fn hold_next(&self, method: Method, prefix: impl Into<String>) -> HeldAnswer {
        let signals = Arc::<Signals>::default();
        self.objects.lock().expect("the fake S3 objects").held = Some((method, prefix.into(), Arc::clone(&signals)));
        HeldAnswer(signals)
    }
}

async fn list(
    State(objects): State<Arc<Mutex<Objects>>>,
    Query(query): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let prefix = query.get("prefix").map_or("", String::as_str);
    let objects = objects.lock().expect("the fake S3 objects");
    let is_hidden = |key: &str| {
        key.match_indices('/')
            .any(|(end, _)| objects.by_key.contains_key(&key[..end]))
    };
    let mut keys: Vec<_> = objects
        .by_key
        .iter()
        .filter(|(key, _)| key.starts_with(prefix) && !(objects.hides_nested && is_hidden(key)))
        .collect();
    keys.sort_by_key(|(key, _)| *key);
    let entries: String = keys
        .into_iter()
        .map(|(key, (_etag, body))| format!("<Contents><Key>{key}</Key><Size>{}</Size></Contents>", body.len()))
        .collect();
    format!(
        "<?xml version=\"1.0\"?><ListBucketResult><Name>{BUCKET}</Name><IsTruncated>false</IsTruncated>\
         {entries}</ListBucketResult>"
    )
}

/// `DeleteObjects`, for keys that need no escaping.
async fn delete_many(State(objects): State<Arc<Mutex<Objects>>>, body: String) -> Response {
    let mut objects = objects.lock().expect("the fake S3 objects");
    if objects.refuses_writes || objects.refuses_deletes {
        return access_denied();
    }
    let deleted: String = body
        .split("<Key>")
        .skip(1)
        .filter_map(|rest| rest.split_once("</Key>"))
        .map(|(key, _)| {
            objects.by_key.remove(key);
            format!("<Deleted><Key>{key}</Key></Deleted>")
        })
        .collect();
    format!("<?xml version=\"1.0\"?><DeleteResult>{deleted}</DeleteResult>").into_response()
}

fn access_denied() -> Response {
    (
        StatusCode::FORBIDDEN,
        "<?xml version=\"1.0\"?><Error><Code>AccessDenied</Code><Message>none</Message></Error>",
    )
        .into_response()
}

/// The object in an `aws-chunked` body, how the SDK sends what it streams from
/// a file: `<hex size>[;signature]\r\n<data>\r\n` until a size of 0.
fn without_chunk_framing(body: &[u8]) -> Bytes {
    let mut object = Vec::with_capacity(body.len());
    let mut rest = body;
    while let Some(line_end) = rest.windows(2).position(|pair| pair == b"\r\n") {
        let line = std::str::from_utf8(&rest[..line_end]).expect("a chunk size line");
        let size = line.split(';').next().unwrap_or_default();
        let size = usize::from_str_radix(size, 16).expect("a chunk size");
        if size == 0 {
            break;
        }
        let data = line_end + 2;
        object.extend_from_slice(&rest[data..data + size]);
        rest = &rest[data + size + 2..];
    }
    object.into()
}

async fn object(
    State(objects): State<Arc<Mutex<Objects>>>,
    method: Method,
    Path(key): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let held = objects
        .lock()
        .expect("the fake S3 objects")
        .held
        .take_if(|(held, prefix, _)| *held == method && key.starts_with(prefix.as_str()));
    let response = answer(&objects, &method, key, &headers, body);
    if let Some((_, _, signals)) = held {
        signals.reached.notify_one();
        signals.resume.notified().await;
    }
    response
}

fn answer(objects: &Mutex<Objects>, method: &Method, key: String, headers: &HeaderMap, body: Bytes) -> Response {
    let mut objects = objects.lock().expect("the fake S3 objects");
    if *method == Method::PUT
        && let Some((_, body)) = objects.rival.take_if(|(rival, _)| *rival == key)
    {
        objects.written += 1;
        let etag = format!("\"{}\"", objects.written);
        objects.by_key.insert(key.clone(), (etag, body));
    }
    if method == Method::PUT && objects.refuse_writes_from.take_if(|from| *from == key).is_some() {
        objects.refuses_writes = true;
    }
    if objects.refuses_writes && (method == Method::PUT || method == Method::DELETE) {
        return access_denied();
    }
    if objects.refuses_deletes && method == Method::DELETE {
        return access_denied();
    }
    let etag = objects.by_key.get(&key).map(|(etag, _)| etag.clone());
    match *method {
        Method::PUT => {
            let expected = headers.get(header::IF_MATCH).and_then(|value| value.to_str().ok());
            let create = headers.contains_key(header::IF_NONE_MATCH);
            let is_met = !(create && etag.is_some()) && (expected.is_none() || expected == etag.as_deref());
            if !is_met && !objects.ignores_put_conditions {
                return StatusCode::PRECONDITION_FAILED.into_response();
            }
            objects.written += 1;
            let etag = format!("\"{}\"", objects.written);
            let body = if headers.contains_key("x-amz-decoded-content-length") {
                without_chunk_framing(&body)
            } else {
                body
            };
            let is_reply_lost = objects.lose_put_reply_at.take_if(|at| *at == key).is_some();
            objects.by_key.insert(key, (etag.clone(), body));
            if std::mem::take(&mut objects.lose_next_put_reply) || is_reply_lost {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            [(header::ETAG, etag)].into_response()
        }
        Method::DELETE => {
            objects.by_key.remove(&key);
            StatusCode::NO_CONTENT.into_response()
        }
        _ => match objects.by_key.get(&key) {
            Some((etag, body)) => ([(header::ETAG, etag.clone())], body.clone()).into_response(),
            None => (
                StatusCode::NOT_FOUND,
                "<?xml version=\"1.0\"?><Error><Code>NoSuchKey</Code><Message>none</Message></Error>",
            )
                .into_response(),
        },
    }
}

//! An S3 endpoint that ignores `If-Match` on `DELETE`, as MinIO does.

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use s3db::S3Params;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

const BUCKET: &str = "bucket";

#[derive(Default)]
struct Objects {
    by_key: HashMap<String, (String, Bytes)>,
    written: u32,
    lose_next_put_reply: bool,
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
            .route(&format!("/{BUCKET}"), get(list))
            .route(&format!("/{BUCKET}/"), get(list))
            .route(&format!("/{BUCKET}/{{*key}}"), any(object))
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

    /// The next `PUT` is stored and answered with a 500, as when a proxy loses
    /// the answer on its way back.
    pub fn lose_next_put_reply(&self) {
        self.objects.lock().expect("the fake S3 objects").lose_next_put_reply = true;
    }
}

async fn list(
    State(objects): State<Arc<Mutex<Objects>>>,
    Query(query): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let prefix = query.get("prefix").map_or("", String::as_str);
    let objects = objects.lock().expect("the fake S3 objects");
    let mut keys: Vec<_> = objects
        .by_key
        .iter()
        .filter(|(key, _)| key.starts_with(prefix))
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

async fn object(
    State(objects): State<Arc<Mutex<Objects>>>,
    method: Method,
    Path(key): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut objects = objects.lock().expect("the fake S3 objects");
    let etag = objects.by_key.get(&key).map(|(etag, _)| etag.clone());
    match method {
        Method::PUT => {
            let expected = headers.get(header::IF_MATCH).and_then(|value| value.to_str().ok());
            let create = headers.contains_key(header::IF_NONE_MATCH);
            if (create && etag.is_some()) || (expected.is_some() && expected != etag.as_deref()) {
                return StatusCode::PRECONDITION_FAILED.into_response();
            }
            objects.written += 1;
            let etag = format!("\"{}\"", objects.written);
            objects.by_key.insert(key, (etag.clone(), body));
            if std::mem::take(&mut objects.lose_next_put_reply) {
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

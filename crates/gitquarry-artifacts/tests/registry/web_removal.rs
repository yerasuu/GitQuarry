//! Deletes over HTTP: `npm unpublish` as npm's client sends it, and the two
//! `/_internal/packages` routes core's API calls.

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::routing::post;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use gitquarry_artifacts::config::Limits;
use gitquarry_artifacts::core_client::CoreClient;
use gitquarry_artifacts::state::ArtifactsState;
use gitquarry_artifacts::storage::quota;
use gitquarry_artifacts::web::router;
use gitquarry_test_support::fake_s3::FakeS3;
use gitquarry_wire::artifacts::{
    CALLER_HEADER, CALLER_TOKEN_HEADER, CALLER_UID_HEADER, NAMESPACE_HEADER, NPM_REGISTRY_URL_HEADER, NamespaceOwner,
    NamespacePermissionRequest, OWNER_HEADER, PackageRemovalReport, PermissionLevel,
};
use gitquarry_wire::ipc::{AcceptedTokens, INTERNAL_TOKEN_HEADER};
use gitquarry_wire::{Uid, WIRE_PROTOCOL_VERSION, WIRE_VERSION_HEADER};
use s3db::{Backend, BackendConfig, LocalBackend, LocalEngine, LocalParams};
use serde_json::{Value, json};
use sha1::Sha1;
use sha2::{Digest, Sha512};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

const TOKEN: &str = "internal secret";
const PAD: &str = "/_packages/npm/pad";
const LIMITS: Limits = Limits {
    max_blob_bytes: 1024,
    quota_bytes: 1 << 20,
    max_versions_per_package: 1000,
    max_packument_bytes: 64 << 20,
    max_concurrent_downloads: 16,
    max_concurrent_publishes: 4,
    download_idle_timeout_secs: 60,
};

fn acme() -> NamespaceOwner {
    NamespaceOwner::Group(Uid::from("b".repeat(32)))
}

type Reports = Arc<Mutex<Vec<PackageRemovalReport>>>;

/// In acme, max is a maintainer, dev a developer and guest can't read. zoe is a
/// maintainer who is removed from the group once core has been asked about her.
/// Nobody holds anything unless asked about with the token they came with.
async fn fake_core(reports: Reports) -> String {
    let removed = Arc::new(AtomicBool::new(false));
    let permission = move |body: axum::Json<NamespacePermissionRequest>| async move {
        let came_with = format!("token-of-{}", body.username);
        let held = match body.username.as_str() {
            _ if body.token.as_ref().map(Uid::as_str) != Some(came_with.as_str()) => 0,
            "max" => 4,
            "dev" => 3,
            "zoe" if !removed.swap(true, Ordering::SeqCst) => 4,
            _ => 0,
        };
        let required = match body.require {
            PermissionLevel::Guest => 1,
            PermissionLevel::Reporter => 2,
            PermissionLevel::Developer => 3,
            PermissionLevel::Maintainer => 4,
            PermissionLevel::Owner => 5,
        };
        axum::Json(json!({ "ok": held >= required }))
    };
    let removal = move |body: axum::Json<PackageRemovalReport>| async move {
        reports.lock().unwrap().push(body.0);
        StatusCode::NO_CONTENT
    };
    let app = Router::new()
        .route("/_internal/artifacts/namespace-permission", post(permission))
        .route("/_internal/artifacts/package-removal", post(removal));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/_internal")
}

struct Env {
    app: Router,
    state: Arc<ArtifactsState>,
    reports: Reports,
    _dir: tempfile::TempDir,
}

impl Env {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let backend = LocalBackend::new(&LocalParams::new(dir.path().to_string_lossy(), LocalEngine::Redb));
        Self::over(Arc::new(backend), dir).await
    }

    async fn over(backend: Arc<dyn Backend>, dir: tempfile::TempDir) -> Self {
        let reports = Reports::default();
        let state = Arc::new(ArtifactsState::new(
            backend,
            Arc::new(s3db_crypto::Cipher::derive("test passphrase", &[31u8; s3db_crypto::SALT_LEN]).unwrap()),
            CoreClient::new(fake_core(Arc::clone(&reports)).await, TOKEN.to_string()).unwrap(),
            LIMITS,
            AcceptedTokens::new(TOKEN.to_string(), None),
        ));
        Env {
            app: router(Arc::clone(&state)),
            state,
            reports,
            _dir: dir,
        }
    }

    async fn send(&self, method: Method, uri: &str, user: Option<&str>, body: Vec<u8>) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(INTERNAL_TOKEN_HEADER, TOKEN)
            .header(WIRE_VERSION_HEADER, WIRE_PROTOCOL_VERSION)
            .header(OWNER_HEADER, acme().to_string())
            .header(NAMESPACE_HEADER, "acme")
            .header(NPM_REGISTRY_URL_HEADER, "https://git.example/_packages/acme/npm/");
        if let Some(user) = user {
            request = request
                .header(CALLER_HEADER, user)
                .header(CALLER_UID_HEADER, "c".repeat(32))
                .header(CALLER_TOKEN_HEADER, format!("token-of-{user}"));
        }
        let request = request.body(Body::from(body)).unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    async fn delete(&self, uri: &str, user: &str) -> (StatusCode, Value) {
        self.send(Method::DELETE, uri, Some(user), Vec::new()).await
    }

    async fn put(&self, uri: &str, user: &str, body: &Value) -> (StatusCode, Value) {
        self.send(Method::PUT, uri, Some(user), serde_json::to_vec(body).unwrap())
            .await
    }

    async fn packument(&self) -> Value {
        let (status, doc) = self.send(Method::GET, PAD, Some("dev"), Vec::new()).await;
        assert_eq!(status, StatusCode::OK, "{doc}");
        doc
    }

    async fn publish(&self, version: &str) {
        let tarball = format!("pad {version}");
        let shasum: String = Sha1::digest(&tarball).iter().map(|b| format!("{b:02x}")).collect();
        let body = json!({
            "name": "pad",
            "dist-tags": { "latest": version },
            "versions": { version: {
                "name": "pad",
                "version": version,
                "dist": {
                    "shasum": shasum,
                    "integrity": format!("sha512-{}", STANDARD.encode(Sha512::digest(&tarball))),
                },
            } },
            "_attachments": { format!("pad-{version}.tgz"): {
                "data": STANDARD.encode(&tarball),
                "length": tarball.len(),
            } },
        });
        let (status, answer) = self.put(PAD, "dev", &body).await;
        assert_eq!(status, StatusCode::CREATED, "{answer}");
    }

    async fn used(&self) -> u64 {
        quota::used_bytes(self.state.backend.as_ref(), &self.state.cipher, &acme())
            .await
            .unwrap()
    }

    fn reported(&self) -> Vec<PackageRemovalReport> {
        std::mem::take(&mut self.reports.lock().unwrap())
    }
}

/// The packument as npm sends it back to unpublish `versions`.
fn without(doc: &Value, versions: &[&str]) -> Value {
    let mut doc = doc.clone();
    for version in versions {
        doc["versions"].as_object_mut().unwrap().remove(*version).unwrap();
    }
    doc
}

fn rev(doc: &Value) -> &str {
    doc["_rev"].as_str().unwrap()
}

#[tokio::test]
async fn npm_unpublish_of_one_version_deletes_it_and_moves_latest() {
    let env = Env::new().await;
    for version in ["1.9.0", "1.10.0", "2.0.0-rc.1", "2.0.0"] {
        env.publish(version).await;
    }
    let before = env.used().await;
    let doc = env.packument().await;

    let uri = format!("{PAD}/-rev/{}", rev(&doc));
    let (status, answer) = env.put(&uri, "max", &without(&doc, &["2.0.0"])).await;
    assert_eq!(status, StatusCode::OK, "{answer}");

    let after = env.packument().await;
    assert_ne!(rev(&after), rev(&doc));
    let left: Vec<_> = after["versions"].as_object().unwrap().keys().collect();
    assert_eq!(left, ["1.10.0", "1.9.0", "2.0.0-rc.1"]);
    assert_eq!(after["dist-tags"], json!({ "latest": "1.10.0" }));

    let tarball = format!("{PAD}/-/pad-2.0.0.tgz");
    let (status, _) = env.delete(&format!("{tarball}/-rev/{}", rev(&after)), "max").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = env.send(Method::GET, &tarball, Some("dev"), Vec::new()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, answer) = env.delete(&format!("{PAD}/-/pad-1.9.0.tgz/-rev/any"), "max").await;
    assert_eq!(
        (status, &answer["code"]),
        (StatusCode::CONFLICT, &json!("version_exists"))
    );

    let [report] = &env.reported()[..] else {
        panic!("one delete, one report")
    };
    assert_eq!((report.username.as_str(), &report.owner), ("max", &acme()));
    assert_eq!(report.token.as_ref().map(Uid::as_str), Some("token-of-max"));
    assert!(report.complete);
    assert_eq!(report.removal.versions, ["2.0.0"]);
    assert_eq!(report.removal.freed_bytes, Some(before - env.used().await));
}

/// It would pass for a session, which no token's limits hold.
#[tokio::test]
async fn a_token_that_can_not_be_read_is_refused_and_not_left_out() {
    let env = Env::new().await;
    for token in [&b""[..], b"\xff"] {
        let request = Request::get(PAD)
            .header(INTERNAL_TOKEN_HEADER, TOKEN)
            .header(WIRE_VERSION_HEADER, WIRE_PROTOCOL_VERSION)
            .header(OWNER_HEADER, acme().to_string())
            .header(CALLER_HEADER, "dev")
            .header(CALLER_UID_HEADER, "c".repeat(32))
            .header(CALLER_TOKEN_HEADER, token)
            .body(Body::empty())
            .unwrap();
        let response = env.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{token:?}");
    }
}

#[tokio::test]
async fn npm_unpublish_of_one_version_is_judged_again_when_its_body_is_in() {
    let env = Env::new().await;
    for version in ["1.0.0", "2.0.0"] {
        env.publish(version).await;
    }
    let doc = env.packument().await;

    let uri = format!("{PAD}/-rev/{}", rev(&doc));
    let (status, answer) = env.put(&uri, "zoe", &without(&doc, &["2.0.0"])).await;

    assert_eq!(env.packument().await, doc, "deleted all the same");
    assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
}

#[tokio::test]
async fn npm_unpublish_of_the_whole_package_frees_everything_it_used() {
    let env = Env::new().await;
    env.publish("1.0.0").await;
    env.publish("1.1.0").await;
    let doc = env.packument().await;

    let (status, answer) = env.delete(&format!("{PAD}/-rev/{}", rev(&doc)), "max").await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let (status, _) = env.send(Method::GET, PAD, Some("dev"), Vec::new()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(env.used().await, 0);
    let [report] = &env.reported()[..] else {
        panic!("one delete, one report")
    };
    assert!(report.removal.package_removed);
    assert_eq!(report.removal.versions, ["1.0.0", "1.1.0"]);
}

/// As on MinIO or R2. The version comes back, over whatever the delete left at its keys.
#[tokio::test]
async fn a_package_is_unpublished_on_a_bucket_without_conditional_deletes() {
    let bucket = FakeS3::start().await;
    let backend = gitquarry_config::open_bucket(&BackendConfig::S3(bucket.params())).unwrap();
    let env = Env::over(backend, tempfile::tempdir().unwrap()).await;
    env.publish("1.0.0").await;
    let doc = env.packument().await;

    let (status, answer) = env.delete(&format!("{PAD}/-rev/{}", rev(&doc)), "max").await;

    assert_eq!(status, StatusCode::OK, "{answer}");
    let (status, _) = env.send(Method::GET, PAD, Some("dev"), Vec::new()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(env.used().await, 0);
    env.publish("2.0.0").await;
    assert!(env.packument().await["versions"]["2.0.0"].is_object());
}

#[tokio::test]
async fn an_unpublish_from_old_metadata_or_of_several_versions_deletes_nothing() {
    let env = Env::new().await;
    env.publish("1.0.0").await;
    let old = env.packument().await;
    env.publish("1.1.0").await;
    let doc = env.packument().await;

    let stale = format!("{PAD}/-rev/{}", rev(&old));
    for (status, answer) in [
        env.delete(&stale, "max").await,
        env.put(&stale, "max", &without(&old, &["1.0.0"])).await,
    ] {
        assert_eq!(
            (status, &answer["code"]),
            (StatusCode::CONFLICT, &json!("stale_revision"))
        );
    }

    let current = format!("{PAD}/-rev/{}", rev(&doc));
    let mut renamed = without(&doc, &["1.0.0"]);
    renamed["name"] = json!("other");
    let mut invented = without(&doc, &["1.0.0"]);
    invented["versions"]["9.9.9"] = json!({});
    for body in [
        without(&doc, &["1.0.0", "1.1.0"]),
        doc.clone(),
        renamed,
        invented,
        json!({ "name": "pad" }),
    ] {
        let (status, answer) = env.put(&current, "max", &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    }
    assert_eq!(env.packument().await, doc);
    assert!(env.reported().is_empty());
}

#[tokio::test]
async fn only_a_maintainer_deletes_and_who_cannot_read_learns_nothing() {
    let env = Env::new().await;
    env.publish("1.0.0").await;
    let doc = env.packument().await;
    let paths = |name: &str| {
        [
            format!("/_packages/npm/{name}/-rev/{}", rev(&doc)),
            format!("/_packages/npm/{name}/-/{name}-1.0.0.tgz/-rev/{}", rev(&doc)),
            format!("/_internal/packages/npm/{name}"),
            format!("/_internal/packages/npm/{name}?dry_run=true"),
            format!("/_internal/packages/npm/{name}/versions/1.0.0"),
        ]
    };
    for (existing, missing) in paths("pad").iter().zip(paths("nope")) {
        assert_eq!(env.delete(existing, "dev").await.0, StatusCode::FORBIDDEN, "{existing}");
        let unreadable = env.delete(existing, "guest").await;
        assert_eq!(unreadable.0, StatusCode::NOT_FOUND, "{existing}");
        assert_eq!(unreadable, env.delete(&missing, "guest").await);
        assert_eq!(unreadable, env.delete(&missing, "max").await);
        let anonymous = env.send(Method::DELETE, existing, None, Vec::new()).await;
        assert_eq!(anonymous.0, StatusCode::UNAUTHORIZED, "{existing}");
    }
    assert_eq!(env.packument().await, doc);
    assert!(env.reported().is_empty());
}

/// Core answers 404 for a namespace that doesn't exist, so a 400 for a bad name
/// would say that this one does.
#[tokio::test]
async fn a_bad_name_is_refused_only_to_who_may_delete() {
    let env = Env::new().await;
    let missing = env.delete("/_internal/packages/npm/nope", "guest").await;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);
    for uri in [
        "/_internal/packages/npm/UPPER%20case",
        "/_internal/packages/maven/pad",
        "/_internal/packages/npm/pad/versions/a%20b",
        "/_packages/npm/UPPER%20case/-rev/1-a",
    ] {
        assert_eq!(env.delete(uri, "guest").await, missing, "{uri}");
        assert_eq!(env.delete(uri, "max").await.0, StatusCode::BAD_REQUEST, "{uri}");
    }
}

#[tokio::test]
async fn the_internal_routes_preview_and_then_delete() {
    let env = Env::new().await;
    env.publish("1.0.0").await;
    env.publish("1.1.0").await;
    let used = env.used().await;
    let removal = |versions: &[&str], package_removed: bool, freed: Option<u64>| {
        json!({
            "format": "npm",
            "name": "pad",
            "versions": versions,
            "package_removed": package_removed,
            "freed_bytes": freed,
        })
    };
    let package = "/_internal/packages/npm/pad";
    let version = "/_internal/packages/npm/pad/versions/1.0.0";

    let preview = env.delete(&format!("{version}?dry_run=true"), "max").await;
    assert_eq!(preview, (StatusCode::OK, removal(&["1.0.0"], false, None)));
    let preview = env.delete(&format!("{package}?dry_run=true"), "max").await;
    assert_eq!(preview, (StatusCode::OK, removal(&["1.0.0", "1.1.0"], true, None)));
    assert_eq!(env.used().await, used);
    assert!(env.reported().is_empty());

    let deleted = env.delete(version, "max").await;
    let left = env.used().await;
    assert_eq!(deleted, (StatusCode::OK, removal(&["1.0.0"], false, Some(used - left))));
    assert_eq!(env.delete(version, "max").await.0, StatusCode::NOT_FOUND);
    let deleted = env.delete(package, "max").await;
    assert_eq!(deleted, (StatusCode::OK, removal(&["1.1.0"], true, Some(left))));
    assert_eq!(env.reported().len(), 2);
}

/// The first version goes and the second can't be read: what is gone is
/// still reported.
#[tokio::test]
async fn a_delete_that_fails_part_way_reports_what_it_deleted() {
    let env = Env::new().await;
    env.publish("1.0.0").await;
    env.publish("1.1.0").await;
    let key = "artifacts/pkg/npm/pad/versions/1.1.0.json";
    let backend = env.state.backend.as_ref();
    let (_, etag) = backend.get(key).await.unwrap();
    let _ = backend
        .put_cas(key, b"garbage".to_vec(), etag.as_deref())
        .await
        .unwrap();

    let (status, _) = env.delete("/_internal/packages/npm/pad", "max").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let [report] = &env.reported()[..] else {
        panic!("one delete, one report")
    };
    assert!(!report.complete);
    assert!(!report.removal.package_removed);
    assert_eq!(report.removal.versions, ["1.0.0"]);
}

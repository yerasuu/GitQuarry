//! The absolute URLs in the answers of `/_api/v1`, through `api::router`:
//! they start with the address the client reached the instance at.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::{account, send};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

struct Env {
    ctx: Arc<AppContext>,
    repo: Uid,
    bearer: String,
}

impl Env {
    /// `alice/proj` and a token of alice's that reads it.
    async fn new(dir: &Path) -> Env {
        let ctx = Arc::new(gitquarry_test_support::ctx(dir));
        let alice = account(&ctx, "alice", None).await;
        let repo = gitquarry_core::domain::repo::create(&ctx, "alice/proj", None, None, None, Visibility::Private)
            .await
            .unwrap()
            .unwrap()
            .uid;
        let grant = ApiGrant {
            scopes: [ApiScope::RepoRead].into(),
            paths: BTreeMap::new(),
        };
        let repos = BTreeMap::from([(repo.clone(), Permission::Owner)]);
        let secret = pat::create_api(&ctx, &alice.uid, "agent", repos, grant, Lifetime::Default)
            .await
            .unwrap()
            .unwrap()
            .1;
        Env {
            ctx,
            repo,
            bearer: format!("Bearer {secret}"),
        }
    }

    /// The answer to `request`, which gets the token.
    async fn send(&self, request: axum::http::request::Builder, body: Body) -> (HeaderMap, Value) {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let request = request.header(header::AUTHORIZATION, &self.bearer).body(body).unwrap();
        let page = send(&app, request).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        (page.headers, serde_json::from_str(&page.body).unwrap())
    }

    /// Asserts that every kind of link starts with `base` when `address`
    /// makes a request for a path: a repo's, a search hit's, a batched
    /// read's and the index's.
    async fn assert_links(&self, base: &str, what: &str, address: impl Fn(&str) -> axum::http::request::Builder) {
        let repo = format!("/_api/v1/repos/{}", self.repo);
        let (_, viewed) = self.send(address(&repo), Body::empty()).await;
        assert_eq!(viewed["url"], format!("{base}{repo}"), "{what}");
        assert_eq!(viewed["urls"]["web"], format!("{base}/alice/proj"), "{what}");
        assert_eq!(viewed["urls"]["clone_http"], format!("{base}/alice/proj"), "{what}");

        let (_, found) = self
            .send(address("/_api/v1/search?type=repos&q=proj"), Body::empty())
            .await;
        assert_eq!(found["items"][0]["url"], format!("{base}{repo}"), "{what}: {found}");

        let reads = format!(r#"{{"requests":[{{"id":"a","path":"{repo}"}}]}}"#);
        let batch = address("/_api/v1/batch")
            .method("POST")
            .header(header::CONTENT_TYPE, "application/json");
        let (_, batched) = self.send(batch, Body::from(reads)).await;
        assert_eq!(batched["responses"][0]["body"], viewed, "{what}");

        let (_, index) = self.send(address("/_api/v1"), Body::empty()).await;
        assert_eq!(index["openapi"], format!("{base}/_api/v1/openapi.json"), "{what}");
    }
}

#[tokio::test]
async fn links_have_the_scheme_that_faced_the_client() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    for (proto, scheme) in [("https, http", "https"), ("http, https", "http"), ("HTTPS", "https")] {
        env.assert_links(&format!("{scheme}://git.example.com"), proto, |path| {
            Request::get(path)
                .header(header::HOST, "git.example.com")
                .header("x-forwarded-proto", proto)
        })
        .await;
    }
}

#[tokio::test]
async fn links_take_the_scheme_of_the_public_url_when_the_proxy_names_none() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let (mut stored, etag) = settings::get_settings(env.ctx.backend().as_ref(), &env.ctx.cipher)
        .await
        .unwrap();
    stored.public_url = Some("https://git.example.com".to_string());
    let _ = settings::put_settings(env.ctx.backend().as_ref(), &stored, etag.as_deref(), &env.ctx.cipher)
        .await
        .unwrap();

    for (host, proto, base) in [
        ("git.example.com", None, "https://git.example.com"),
        ("git.example.com:443", None, "https://git.example.com:443"),
        ("git.example.com", Some("http"), "http://git.example.com"),
        // Reached past the proxy, where nothing speaks TLS.
        ("192.168.1.5:8080", None, "http://192.168.1.5:8080"),
        ("git.example.com:8080", None, "http://git.example.com:8080"),
    ] {
        env.assert_links(base, &format!("{host} {proto:?}"), |path| {
            let request = Request::get(path).header(header::HOST, host);
            match proto {
                Some(proto) => request.header("x-forwarded-proto", proto),
                None => request,
            }
        })
        .await;
    }
}

/// As in HTTP/2, whose `:authority` is the URI's.
#[tokio::test]
async fn links_take_the_uri_s_host_without_a_host_header() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    env.assert_links("http://git.example.com:8080", "no Host", |path| {
        Request::get(format!("http://git.example.com:8080{path}"))
    })
    .await;

    let request = Request::get(format!("http://git.example.com:8080/_api/v1/repos/{}", env.repo));
    let (_, viewed) = env.send(request, Body::empty()).await;
    let ssh = viewed["urls"]["clone_ssh"].as_str().unwrap_or_default();
    assert!(ssh.starts_with("ssh://git.example.com:"), "{viewed}");
}

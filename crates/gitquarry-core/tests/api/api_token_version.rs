//! `X-GitQuarry-Token-Version` as a client sees it through `api::router`.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::api::limits::ApiLimits;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain::pat::{self, Edit, EditOutcome, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, Permission};
use gitquarry_core::auth::token_permissions::{Level, Permissions, Subject};
use gitquarry_core::config::ApiSection;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::{Page, account, send};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

const HEADER: &str = "x-gitquarry-token-version";
const WHOAMI: &str = "/_api/v1/whoami";

struct Env {
    ctx: Arc<AppContext>,
    owner: Uid,
    proj: Uid,
    uid: Uid,
    bearer: String,
}

impl Env {
    /// alice, her `alice/proj` and a token of hers that reads it.
    async fn new(dir: &Path, requests_per_minute: u32) -> Env {
        let ctx = Arc::new(AppContext {
            api_limits: ApiLimits::new(&ApiSection {
                requests_per_minute,
                ..ApiSection::default()
            }),
            ..gitquarry_test_support::ctx(dir)
        });
        let owner = account(&ctx, "alice", None).await.uid;
        let proj = gitquarry_core::domain::repo::create(&ctx, "alice/proj", None, None, None, Visibility::Private)
            .await
            .unwrap()
            .unwrap()
            .uid;
        let grant = ApiGrant {
            permissions: BTreeMap::from([(Subject::Contents, Level::Read)]),
            ..ApiGrant::default()
        };
        let repos = BTreeMap::from([(proj.clone(), Permission::Reporter)]);
        let (token, secret) = pat::create_api(&ctx, &owner, "agent", repos, grant, Lifetime::Default)
            .await
            .unwrap()
            .unwrap();
        Env {
            ctx,
            owner,
            proj,
            uid: token.uid,
            bearer: format!("Bearer {secret}"),
        }
    }

    async fn call(&self, method: Method, uri: &str, bearer: Option<&str>, body: &str) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let mut request = Request::builder().method(method).uri(uri);
        if let Some(bearer) = bearer {
            request = request.header(header::AUTHORIZATION, bearer);
        }
        send(&app, request.body(Body::from(body.to_string())).unwrap()).await
    }

    async fn get(&self, uri: &str) -> Page {
        self.call(Method::GET, uri, Some(&self.bearer), "").await
    }

    /// The version `whoami` answers the token with.
    async fn version(&self) -> String {
        let page = self.get(WHOAMI).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        version_of(&page).expect("whoami answered no token version")
    }

    async fn edit(&self, change: Edit) {
        let (outcome, _) = pat::edit_confirmed(&self.ctx, &self.owner, self.uid.as_str(), &change)
            .await
            .unwrap();
        assert!(matches!(outcome, EditOutcome::Edited(_)), "{change:?}: {outcome:?}");
    }
}

fn version_of(page: &Page) -> Option<String> {
    page.headers.get(HEADER).map(|v| v.to_str().unwrap().to_string())
}

#[tokio::test]
async fn every_answer_to_a_valid_token_carries_its_version() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 100).await;
    let version = env.version().await;
    let repo = format!("/_api/v1/repos/{}", env.proj);
    let missing = format!("/_api/v1/repos/{}", "0".repeat(32));
    for (method, uri, body, status) in [
        (Method::GET, repo.as_str(), "", StatusCode::OK),
        (Method::GET, missing.as_str(), "", StatusCode::NOT_FOUND),
        (
            Method::PATCH,
            repo.as_str(),
            r#"{"description": "x"}"#,
            StatusCode::FORBIDDEN,
        ),
        (Method::PATCH, repo.as_str(), "", StatusCode::FORBIDDEN),
    ] {
        let page = env.call(method, uri, Some(&env.bearer), body).await;
        assert_eq!(page.status, status, "{uri}: {}", page.body);
        assert_eq!(version_of(&page), Some(version.clone()), "{uri}: {}", page.body);
    }

    let batch = format!(r#"{{"requests": [{{"id": "a", "path": "{repo}"}}]}}"#);
    let page = env
        .call(Method::POST, "/_api/v1/batch", Some(&env.bearer), &batch)
        .await;
    assert_eq!(version_of(&page), Some(version.clone()), "{}", page.body);
}

#[tokio::test]
async fn a_token_over_its_rate_is_still_told_its_version() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 1).await;
    let version = env.version().await;
    let page = env.get(WHOAMI).await;
    assert_eq!(page.status, StatusCode::TOO_MANY_REQUESTS, "{}", page.body);
    assert_eq!(version_of(&page), Some(version));
}

#[tokio::test]
async fn an_answer_without_a_valid_token_carries_no_version() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 100).await;
    let unknown = format!("Bearer gqpat_{}", "0".repeat(40));
    for (uri, bearer) in [
        (WHOAMI, None),
        (WHOAMI, Some(unknown.as_str())),
        (WHOAMI, Some("Bearer nonsense")),
        ("/_api/v1/nothing", None),
    ] {
        let page = env.call(Method::GET, uri, bearer, "").await;
        assert!(page.status.is_client_error(), "{}", page.body);
        assert_eq!(version_of(&page), None, "{uri} {bearer:?}");
    }
}

#[tokio::test]
async fn the_version_changes_with_what_the_token_may_do_and_with_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 100).await;
    let first = env.version().await;

    env.edit(Edit {
        label: Some("renamed".to_string()),
        ..Edit::default()
    })
    .await;
    assert_eq!(env.version().await, first);

    let held = |levels: &[(Subject, Level)]| Edit {
        permissions: Some(Permissions {
            levels: levels.iter().copied().collect(),
            ..Permissions::default()
        }),
        ..Edit::default()
    };
    let read = [(Subject::Contents, Level::Read)];
    let mut seen = BTreeSet::from([first.clone()]);
    env.edit(held(&[(Subject::Contents, Level::Write)])).await;
    assert!(seen.insert(env.version().await), "a permission");
    env.edit(Edit {
        repos: Some(BTreeMap::from([(env.proj.clone(), Permission::Developer)])),
        ..Edit::default()
    })
    .await;
    assert!(seen.insert(env.version().await), "a repo's ceiling");
    env.edit(Edit {
        paths: BTreeMap::from([(env.proj.clone(), BTreeSet::from(["docs".to_string()]))]),
        ..Edit::default()
    })
    .await;
    assert!(seen.insert(env.version().await), "a path list");
    // A path list can't stay on a repo that a namespace holds, so it goes first.
    env.edit(Edit {
        paths: BTreeMap::from([(env.proj.clone(), BTreeSet::new())]),
        ..Edit::default()
    })
    .await;
    assert!(
        !seen.insert(env.version().await),
        "the same grant as before the path list"
    );
    env.edit(Edit {
        namespaces: Some(BTreeMap::from([(env.owner.clone(), Permission::Reporter)])),
        ..Edit::default()
    })
    .await;
    assert!(seen.insert(env.version().await), "a namespace");

    // The same grant again is the same version, so a client compares only for equality.
    env.edit(Edit {
        namespaces: Some(BTreeMap::new()),
        repos: Some(BTreeMap::from([(env.proj.clone(), Permission::Reporter)])),
        ..held(&read)
    })
    .await;
    assert_eq!(env.version().await, first);
}

#[tokio::test]
async fn the_openapi_document_declares_the_version_on_answers() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 100).await;
    let page = env.get("/_api/v1/openapi.json").await;
    let spec: serde_json::Value = serde_json::from_str(&page.body).unwrap();
    assert!(spec["components"]["headers"]["X-GitQuarry-Token-Version"]["schema"].is_object());
    for headers in [
        &spec["paths"]["/_api/v1/whoami"]["get"]["responses"]["200"]["headers"],
        &spec["components"]["responses"]["Error"]["headers"],
    ] {
        assert!(headers["X-GitQuarry-Token-Version"]["$ref"].is_string(), "{headers}");
    }
}

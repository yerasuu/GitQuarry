//! `DELETE /_api/v1/packages/…` as a client sees it, through `api::router`,
//! against a stand-in for `gitquarry-artifacts` that answers what each test
//! needs and records what it was asked.

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode, Uri, header};
use gitquarry_core::api;
use gitquarry_core::app::{AppContext, ArtifactsLink};
use gitquarry_core::auth::domain::group;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, User};
use gitquarry_core::auth::token_permissions::{Permissions, Within};
use gitquarry_core::storage::token_audit;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::namespaces::group_of;
use gitquarry_test_support::{Page, account, send};
use gitquarry_wire::artifacts::{NO_SUCH_PACKAGE, NO_SUCH_PACKAGE_HINT};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

const PACKAGE: &str = "/_api/v1/packages/alice/npm/pad";
const VERSION: &str = "/_api/v1/packages/alice/npm/pad/versions/1.0.0";

struct Fake {
    answer: (StatusCode, Value),
    asked: Vec<(String, HeaderMap)>,
}

type Shared = Arc<Mutex<Fake>>;

async fn answer(State(fake): State<Shared>, uri: Uri, headers: HeaderMap) -> (StatusCode, axum::Json<Value>) {
    let mut fake = fake.lock().unwrap();
    fake.asked.push((uri.to_string(), headers));
    let (status, body) = fake.answer.clone();
    (status, axum::Json(body))
}

fn removal(versions: &[&str], package_removed: bool, freed: Option<u64>) -> Value {
    json!({
        "format": "npm",
        "name": "pad",
        "versions": versions,
        "package_removed": package_removed,
        "freed_bytes": freed,
    })
}

struct Env {
    ctx: Arc<AppContext>,
    alice: User,
    fake: Shared,
    _dir: tempfile::TempDir,
}

impl Env {
    async fn new() -> Self {
        let fake = Arc::new(Mutex::new(Fake {
            answer: (StatusCode::OK, removal(&["1.0.0"], false, Some(9))),
            asked: Vec::new(),
        }));
        let app = axum::Router::new().fallback(answer).with_state(Arc::clone(&fake));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self::with(Some(base_url), fake).await
    }

    async fn with(base_url: Option<String>, fake: Shared) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext {
            artifacts: base_url.map(|base_url| ArtifactsLink {
                base_url,
                internal_token: "secret".to_string(),
                http: gitquarry_wire::ipc::streaming_loopback_client().unwrap(),
                max_request_bytes: 1 << 20,
            }),
            ..gitquarry_test_support::ctx(dir.path())
        });
        let alice = account(&ctx, "alice", None).await;
        Env {
            ctx,
            alice,
            fake,
            _dir: dir,
        }
    }

    /// The token's uid and secret.
    async fn token(&self, scope: ApiScope) -> (Uid, String) {
        let grant = ApiGrant {
            scopes: [scope].into(),
            ..ApiGrant::default()
        };
        let (token, secret) = pat::create_api(
            &self.ctx,
            &self.alice.uid,
            "ci",
            BTreeMap::new(),
            grant,
            Lifetime::Default,
        )
        .await
        .unwrap()
        .unwrap();
        (token.uid, secret)
    }

    /// The secret of a token with `packages:write` over `places`.
    async fn token_over(&self, places: Within) -> String {
        let grant = ApiGrant::from(Permissions {
            packages_in: Some(places),
            ..Permissions::from(BTreeSet::from([ApiScope::PackagesWrite]))
        });
        let made = pat::create_api(
            &self.ctx,
            &self.alice.uid,
            "ci",
            BTreeMap::new(),
            grant,
            Lifetime::Default,
        );
        made.await.unwrap().unwrap().1
    }

    async fn delete(&self, uri: &str, secret: Option<&str>, key: Option<&str>) -> Page {
        self.delete_with(uri, secret, key, "").await
    }

    async fn delete_with(&self, uri: &str, secret: Option<&str>, key: Option<&str>, body: &'static str) -> Page {
        let app = api::router(&self.ctx).with_state(Arc::clone(&self.ctx));
        let mut request = Request::delete(uri).header(header::HOST, "git.example.com");
        if let Some(secret) = secret {
            request = request.header(header::AUTHORIZATION, format!("Bearer {secret}"));
        }
        if let Some(key) = key {
            request = request.header("idempotency-key", key);
        }
        send(&app, request.body(Body::from(body)).unwrap()).await
    }

    fn answers(&self, status: StatusCode, body: Value) {
        self.fake.lock().unwrap().answer = (status, body);
    }

    fn asked(&self) -> Vec<(String, HeaderMap)> {
        std::mem::take(&mut self.fake.lock().unwrap().asked)
    }
}

fn body(page: &Page) -> Value {
    serde_json::from_str(&page.body).unwrap_or_else(|_| panic!("not JSON: {}", page.body))
}

#[tokio::test]
async fn a_delete_reaches_artifacts_once_as_the_token_s_owner_and_is_in_its_trail() {
    let env = Env::new().await;
    let (uid, secret) = env.token(ApiScope::PackagesWrite).await;

    let page = env.delete(VERSION, Some(&secret), Some("retry-1")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(body(&page), removal(&["1.0.0"], false, Some(9)));
    let again = env.delete(VERSION, Some(&secret), Some("retry-1")).await;
    assert_eq!(body(&again), body(&page));

    let asked = env.asked();
    let [(uri, headers)] = &asked[..] else {
        panic!("asked {} times", asked.len())
    };
    assert_eq!(uri, "/_internal/packages/npm/pad/versions/1.0.0");
    assert_eq!(headers["x-internal-token"], "secret");
    assert_eq!(headers["x-gitquarry-caller"], "alice");
    assert_eq!(headers["x-gitquarry-caller-uid"], env.alice.uid.as_str());
    assert_eq!(headers["x-gitquarry-caller-token"], uid.as_str());
    assert_eq!(headers["x-gitquarry-owner"], format!("user:{}", env.alice.uid).as_str());

    env.answers(StatusCode::OK, removal(&["1.1.0"], true, Some(5)));
    let scoped = "/_api/v1/packages/alice/npm/@alice%2Fpad";
    assert_eq!(env.delete(scoped, Some(&secret), None).await.status, StatusCode::OK);
    assert_eq!(env.asked()[0].0, "/_internal/packages/npm/@alice%2Fpad");

    let backend = env.ctx.backend();
    let (names, _) = token_audit::page_names(backend.as_ref(), &uid, None, 10).await.unwrap();
    let mut actions = Vec::new();
    for name in names {
        let event = token_audit::get(backend.as_ref(), &env.ctx.cipher, &uid, &name).await;
        actions.push(event.unwrap().unwrap().action);
    }
    actions.sort();
    assert_eq!(actions, ["package.delete", "package.delete_version"]);
}

#[tokio::test]
async fn a_dry_run_is_passed_on_and_leaves_no_trail() {
    let env = Env::new().await;
    let (uid, secret) = env.token(ApiScope::PackagesWrite).await;
    env.answers(StatusCode::OK, removal(&["1.0.0", "1.1.0"], true, None));

    let page = env
        .delete(&format!("{PACKAGE}?dry_run=true"), Some(&secret), None)
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(body(&page)["versions"], json!(["1.0.0", "1.1.0"]));
    assert_eq!(env.asked()[0].0, "/_internal/packages/npm/pad?dry_run=true");
    let backend = env.ctx.backend();
    let (names, _) = token_audit::page_names(backend.as_ref(), &uid, None, 10).await.unwrap();
    assert!(names.is_empty());
}

#[tokio::test]
async fn without_packages_write_nothing_is_asked() {
    let env = Env::new().await;
    assert_eq!(env.delete(PACKAGE, None, None).await.status, StatusCode::UNAUTHORIZED);
    let (_, read_only) = env.token(ApiScope::PackagesRead).await;
    for uri in [PACKAGE, VERSION, "/_api/v1/packages/nobody/npm/pad"] {
        let page = env.delete(uri, Some(&read_only), None).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{uri}: {}", page.body);
        assert_eq!(body(&page)["code"], "forbidden");
    }
    assert!(env.asked().is_empty());
}

/// Whichever side finds it out, and whatever words artifacts used.
#[tokio::test]
async fn what_is_missing_answers_alike() {
    let env = Env::new().await;
    let (_, secret) = env.token(ApiScope::PackagesWrite).await;
    env.answers(StatusCode::NOT_FOUND, json!({ "message": "other words" }));
    let mut answers = Vec::new();
    for uri in [
        PACKAGE,
        VERSION,
        "/_api/v1/packages/nobody/npm/pad",
        "/_api/v1/packages/no%20body/npm/pad",
        "/_api/v1/packages/alice/npm/%2E%2E",
    ] {
        let page = env.delete(uri, Some(&secret), None).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{uri}: {}", page.body);
        answers.push(body(&page));
    }
    assert_eq!(answers[0]["message"], NO_SUCH_PACKAGE);
    assert_eq!(answers[0]["hint"], NO_SUCH_PACKAGE_HINT);
    assert!(answers.iter().all(|answer| *answer == answers[0]), "{answers:?}");
    assert_eq!(env.asked().len(), 2);
}

/// Elsewhere is answered as a name nobody has, before artifacts hears of it.
#[tokio::test]
async fn a_token_held_to_some_namespaces_deletes_in_no_other() {
    let env = Env::new().await;
    let alice = env.alice.uid.clone();
    let team = group_of(&env.ctx, &alice, "team", None).await;
    let web = group_of(&env.ctx, &alice, "web", Some(&team)).await;
    group_of(&env.ctx, &alice, "other", None).await;
    let listed = |uid: &Uid| Within::Listed([uid.clone()].into());
    let of = |namespace: &str| format!("/_api/v1/packages/{namespace}/npm/pad");
    let reached = async |secret: &str| {
        let mut reached = Vec::new();
        let mut refused = vec![env.delete(&of("nobody"), Some(secret), None).await];
        for namespace in ["alice", "team", "team%2Fweb", "other"] {
            for uri in [format!("{}?dry_run=true", of(namespace)), of(namespace)] {
                let page = env.delete(&uri, Some(secret), None).await;
                match page.status {
                    StatusCode::OK => reached.push(namespace),
                    _ => refused.push(page),
                }
            }
        }
        for page in &refused {
            assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);
            assert_eq!(page.body, refused[0].body);
        }
        assert_eq!(env.asked().len(), reached.len());
        reached.dedup();
        reached
    };

    let by_team = env.token_over(listed(&team.uid)).await;
    assert_eq!(reached(&by_team).await, ["team", "team%2Fweb"]);
    let by_web = env.token_over(listed(&web.uid)).await;
    assert_eq!(reached(&by_web).await, ["team%2Fweb"]);
    let personal = env.token_over(listed(&alice)).await;
    assert_eq!(reached(&personal).await, ["alice"]);
    let everywhere = ["alice", "team", "team%2Fweb", "other"];
    assert_eq!(reached(&env.token_over(Within::Own).await).await, everywhere);
    let (_, inherited) = env.token(ApiScope::PackagesWrite).await;
    assert_eq!(reached(&inherited).await, everywhere);

    // The name of a deleted group, taken again, is another group.
    for name in ["team/web", "team"] {
        group::delete(&env.ctx, name, Locale::En).await.unwrap();
    }
    let again = group_of(&env.ctx, &alice, "team", None).await;
    group_of(&env.ctx, &alice, "web", Some(&again)).await;
    assert!(reached(&by_team).await.is_empty());
    assert!(reached(&by_web).await.is_empty());
}

/// What is wrong with the request itself is answered the same whether the
/// namespace exists or not.
#[tokio::test]
async fn a_bad_request_does_not_tell_which_namespaces_exist() {
    let env = Env::new().await;
    let (_, secret) = env.token(ApiScope::PackagesWrite).await;
    let unknown = "/_api/v1/packages/nobody/npm/pad";

    let mut answers = Vec::new();
    for uri in [PACKAGE, unknown] {
        let page = env.delete_with(uri, Some(&secret), None, r#"{"force":true}"#).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{uri}: {}", page.body);
        answers.push(body(&page));
    }
    assert_eq!(answers[0], answers[1]);

    let used = env.delete(VERSION, Some(&secret), Some("used")).await;
    assert_eq!(used.status, StatusCode::OK, "{}", used.body);
    let [known, unknown] = [
        env.delete(PACKAGE, Some(&secret), Some("used")).await,
        env.delete(unknown, Some(&secret), Some("used")).await,
    ];
    assert!(known.status.is_client_error(), "{}", known.body);
    assert_eq!((known.status, body(&known)), (unknown.status, body(&unknown)));
}

#[tokio::test]
async fn a_refusal_keeps_artifacts_words_and_a_failure_does_not() {
    let env = Env::new().await;
    let (_, secret) = env.token(ApiScope::PackagesWrite).await;
    let refusal = json!({ "code": "forbidden", "message": "needs a maintainer", "hint": "ask one" });
    env.answers(StatusCode::FORBIDDEN, refusal);
    let page = env.delete(PACKAGE, Some(&secret), None).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN);
    assert_eq!(body(&page)["message"], "needs a maintainer");
    assert_eq!(body(&page)["hint"], "ask one");

    for status in [StatusCode::INTERNAL_SERVER_ERROR, StatusCode::UNAUTHORIZED] {
        env.answers(status, json!({ "message": "inner detail" }));
        let page = env.delete(PACKAGE, Some(&secret), None).await;
        assert_eq!(body(&page)["code"], "artifacts_unreachable", "{status}");
        assert!(!page.body.contains("inner detail"));
    }
}

#[tokio::test]
async fn without_artifacts_the_answer_says_so() {
    let fake = Env::new().await.fake;
    let env = Env::with(None, fake).await;
    let (_, secret) = env.token(ApiScope::PackagesWrite).await;
    let page = env.delete(PACKAGE, Some(&secret), None).await;
    assert_eq!(body(&page)["code"], "artifacts_unavailable");
}

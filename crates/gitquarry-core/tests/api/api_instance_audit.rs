//! `GET /_api/v1/audit` as a client sees it: who reads the instance's audit
//! trail, how it pages, and that no secret comes out of it.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain;
use gitquarry_core::auth::domain::pat::{EditedBy, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::auth::token_permissions::{Level, Subject};
use gitquarry_core::storage::audit;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::{Page, account, send, stored_by_names};
use s3db::{Collection, CompressionStrategy};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

const AUDIT: &str = "/_api/v1/audit";

struct Env {
    ctx: Arc<AppContext>,
    root: Uid,
}

impl Env {
    /// An instance whose admin is `root`.
    async fn new(dir: &Path) -> Env {
        let ctx = Arc::new(gitquarry_test_support::ctx(dir));
        let root = account(&ctx, "root", None).await.uid;
        let env = Env { ctx, root };
        env.set_admin("root", true).await;
        env
    }

    async fn set_admin(&self, username: &str, is_admin: bool) {
        let backend = self.ctx.backend();
        let (user, etag) = access::get_user(backend.as_ref(), &self.ctx.cipher, username)
            .await
            .unwrap();
        let mut user = user.unwrap();
        user.is_admin = is_admin;
        let _ = access::put_user(backend.as_ref(), &self.ctx.cipher, &user, etag.as_deref())
            .await
            .unwrap();
    }

    async fn holding(&self, owner: &Uid, subject: Subject, level: Level) -> (Uid, String) {
        let grant = ApiGrant {
            permissions: BTreeMap::from([(subject, level)]),
            ..ApiGrant::default()
        };
        self.token(owner, grant).await
    }

    /// Recorded as `pat.create`, as every surface that makes one does.
    async fn token(&self, owner: &Uid, grant: ApiGrant) -> (Uid, String) {
        let made = gitquarry_test_support::token_made_as_admin(
            &self.ctx,
            owner,
            "agent",
            BTreeMap::new(),
            grant,
            Lifetime::Default,
        );
        let (token, secret) = made.await.unwrap().unwrap();
        domain::pat::record_created(&self.ctx, "operator", &token, EditedBy::Operator).await;
        (token.uid, secret)
    }

    async fn auditor(&self) -> String {
        self.holding(&self.root, Subject::AdminAudit, Level::Read).await.1
    }

    /// Stores an entry as recorded `nth` milliseconds into January 2024.
    async fn past(&self, nth: u64, action: &str, target: &str, detail: Option<&str>) {
        let entry = audit::AuditEntry {
            at: "2024-01-01T00:00:00Z".to_string(),
            actor: "alice".to_string(),
            action: action.to_string(),
            target: target.to_string(),
            detail: detail.map(str::to_string),
        };
        let name = format!("{:020}-00000000", 1_704_067_200_000 + nth);
        let _ = Collection::new_owned(".conf/audit/2024-01".to_string())
            .without_history()
            .put(self.ctx.backend().as_ref(), &self.ctx.cipher, &name, &entry, None)
            .await
            .unwrap();
    }

    async fn call(&self, method: Method, uri: &str, secret: &str, body: Option<Value>) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "gq.example")
            .header(header::AUTHORIZATION, format!("Bearer {secret}"));
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        send(&app, request.body(body).unwrap()).await
    }

    async fn read(&self, query: &str, secret: &str) -> Value {
        let page = self.call(Method::GET, &format!("{AUDIT}{query}"), secret, None).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        json(&page)
    }

    #[track_caller]
    fn refused(page: &Page, status: StatusCode, code: &str) {
        assert_eq!(page.status, status, "{}", page.body);
        assert_eq!(json(page)["code"], code, "{}", page.body);
    }
}

fn json(page: &Page) -> Value {
    serde_json::from_str(&page.body).unwrap_or_else(|_| panic!("not JSON: {}", page.body))
}

fn targets(page: &Value) -> Vec<&str> {
    let items = page["items"].as_array().unwrap();
    items.iter().map(|item| item["target"].as_str().unwrap()).collect()
}

#[tokio::test]
async fn an_auditor_reads_the_whole_trail_newest_first_in_pages() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let auditor = env.auditor().await;
    for nth in 0..5 {
        env.past(nth, "repo.create", &format!("alice/{nth}"), Some("private"))
            .await;
    }
    let first = env.read("?limit=3", &auditor).await;
    // The token's own making, and the two latest before it.
    assert_eq!(first["items"][0]["action"], "pat.create");
    assert_eq!(targets(&first)[1..], ["alice/4", "alice/3"]);
    assert_eq!(
        first["items"][1],
        json!({
            "at": "2024-01-01T00:00:00Z",
            "actor": "alice",
            "action": "repo.create",
            "target": "alice/4",
            "detail": "private",
        })
    );
    assert_eq!(first["unreadable"], 0);
    let cursor = first["next_cursor"].as_str().unwrap();
    let last = env.read(&format!("?limit=3&cursor={cursor}"), &auditor).await;
    assert_eq!(targets(&last), ["alice/2", "alice/1", "alice/0"]);
    assert_eq!(last["next_cursor"], Value::Null);
}

#[tokio::test]
async fn it_keeps_to_an_action_and_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let auditor = env.auditor().await;
    env.past(0, "repo.create", "alice/a", None).await;
    env.past(1, "repo.delete", "alice/a", None).await;
    env.past(2, "repo.create", "alice/b", None).await;

    let created = env.read("?action=repo.create", &auditor).await;
    assert_eq!(targets(&created), ["alice/b", "alice/a"]);
    // The first page holds only entries of another action, and isn't the end.
    let sparse = env.read("?action=repo.delete&limit=1", &auditor).await;
    assert_eq!(targets(&sparse), [""; 0]);
    assert!(sparse["next_cursor"].is_string());
    let recent = env.read("?since=2024-02-01T00:00:00Z", &auditor).await;
    assert_eq!(recent["items"].as_array().unwrap().len(), 1);
    assert_eq!(recent["next_cursor"], Value::Null);

    for query in ["?since=yesterday", "?action=Repo%20create", "?cursor=nonsense"] {
        let page = env.call(Method::GET, &format!("{AUDIT}{query}"), &auditor, None).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{query}: {}", page.body);
    }
}

#[tokio::test]
async fn a_cursor_works_only_for_its_token_and_filters() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let (auditor, other) = (env.auditor().await, env.auditor().await);
    env.past(0, "repo.create", "alice/a", None).await;
    let first = env.read("?limit=1", &auditor).await;
    let cursor = first["next_cursor"].as_str().unwrap();
    let elsewhere = [
        (&other, format!("{AUDIT}?limit=1&cursor={cursor}")),
        (&auditor, format!("{AUDIT}?limit=1&action=repo.create&cursor={cursor}")),
        (
            &auditor,
            format!("{AUDIT}?limit=1&since=2024-01-01T00:00:00Z&cursor={cursor}"),
        ),
        (&auditor, format!("/_api/v1/tokens/self/audit?limit=1&cursor={cursor}")),
    ];
    for (secret, uri) in elsewhere {
        let page = env.call(Method::GET, &uri, secret, None).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{uri}: {}", page.body);
    }
}

/// `admin:read` was given out when no token could read the audit log.
#[tokio::test]
async fn no_other_permission_or_scope_reads_it() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let mut secrets = Vec::new();
    for scope in ApiScope::ALL {
        let grant = ApiGrant {
            scopes: [scope].into_iter().collect(),
            ..ApiGrant::default()
        };
        // Every scope over a repo, since those about repos need one.
        let name = format!("root/{}", scope.as_str().replace(':', "-"));
        let repo = gitquarry_core::domain::repo::create(&env.ctx, &name, None, None, None, Visibility::Private);
        let repo = repo.await.unwrap().unwrap().uid;
        let repos = BTreeMap::from([(repo, Permission::Owner)]);
        let made = domain::pat::create_api(&env.ctx, &env.root, "agent", repos, grant, Lifetime::Default);
        let (token, secret) = made.await.unwrap().unwrap();
        let page = env.call(Method::GET, AUDIT, &secret, None).await;
        Env::refused(&page, StatusCode::FORBIDDEN, "forbidden");
        stored_by_names(env.ctx.backend().as_ref(), &env.ctx.cipher, &token.uid, &[scope]).await;
        secrets.push((scope.as_str().to_string(), secret));
    }
    for subject in [Subject::AdminUsers, Subject::AdminGroups, Subject::AdminTokens] {
        let (_, secret) = env.holding(&env.root, subject, Level::Write).await;
        secrets.push((format!("{subject:?}"), secret));
    }
    for (held, secret) in secrets {
        let page = env.call(Method::GET, AUDIT, &secret, None).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{held}: {}", page.body);
        assert!(page.body.contains("admin_audit:read"), "{held}: {}", page.body);
        assert!(!page.body.contains("pat.create"), "{held}: {}", page.body);
    }
}

#[tokio::test]
async fn it_stops_the_moment_its_owner_is_no_instance_admin() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let auditor = env.auditor().await;
    let bob = account(&env.ctx, "bob", None).await.uid;
    let (_, bobs) = env.holding(&bob, Subject::AdminAudit, Level::Read).await;
    let page = env.call(Method::GET, AUDIT, &bobs, None).await;
    Env::refused(&page, StatusCode::FORBIDDEN, "forbidden");

    let first = env.read("?limit=1", &auditor).await;
    let cursor = first["next_cursor"].as_str().unwrap();
    env.set_admin("root", false).await;
    for uri in [AUDIT.to_string(), format!("{AUDIT}?limit=1&cursor={cursor}")] {
        let page = env.call(Method::GET, &uri, &auditor, None).await;
        Env::refused(&page, StatusCode::FORBIDDEN, "forbidden");
    }
}

#[tokio::test]
async fn it_never_shows_a_secret() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let (uid, auditor) = env.holding(&env.root, Subject::AdminAudit, Level::Read).await;
    let hex = "0123456789abcdef0123456789abcdef01234567";
    let typed = format!("leaked gqpat_{hex}, token_{hex} and https://bob:hunter2@git.example/a?b=c@d");
    env.past(0, "user.ban", &format!("gqpat_{hex}"), Some(&typed)).await;
    // Names that only start like a secret stay.
    env.past(
        1,
        "repo.create",
        "alice/token_deadbeef",
        Some("https://git.example/@me"),
    )
    .await;

    let page = env.call(Method::GET, AUDIT, &auditor, None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let stored = access::get_pat(env.ctx.backend().as_ref(), &env.ctx.cipher, uid.as_str())
        .await
        .unwrap()
        .unwrap();
    for secret in [hex, "hunter2", auditor.as_str(), stored.token_hash.as_str()] {
        assert!(!page.body.contains(secret), "{secret}: {}", page.body);
    }
    let read = json(&page);
    assert_eq!(read["items"][0]["action"], "pat.create");
    assert_eq!(targets(&read)[1], "alice/token_deadbeef");
    assert_eq!(read["items"][1]["detail"], "https://git.example/@me");
    assert_eq!(targets(&read)[2], "gqpat_(hidden)");
    assert_eq!(
        read["items"][2]["detail"],
        "leaked gqpat_(hidden), token_(hidden) and https://(hidden)@git.example/a?b=c@d"
    );
}

#[tokio::test]
async fn a_damaged_entry_is_counted_and_hides_no_other() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let auditor = env.auditor().await;
    env.past(0, "repo.create", "alice/a", None).await;
    let key = ".conf/audit/2024-01/00000001704067200001-00000000.json";
    let sealed = env
        .ctx
        .cipher
        .seal(key, b"not an entry", CompressionStrategy::None)
        .unwrap();
    let _ = env.ctx.backend().put_cas(key, sealed, None).await.unwrap();
    let read = env.read("", &auditor).await;
    assert_eq!(read["unreadable"], 1);
    assert_eq!(targets(&read)[1..], ["alice/a"]);
}

#[tokio::test]
async fn it_only_reads_and_a_batch_holds_it_to_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let auditor = env.auditor().await;
    for method in [Method::POST, Method::PATCH, Method::DELETE] {
        let page = env.call(method, AUDIT, &auditor, None).await;
        Env::refused(&page, StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed");
    }
    let (_, users) = env.holding(&env.root, Subject::AdminUsers, Level::Read).await;
    for (secret, status) in [(&auditor, 200), (&users, 403)] {
        let requests = json!({ "requests": [{ "id": "a", "path": AUDIT }] });
        let page = env.call(Method::POST, "/_api/v1/batch", secret, Some(requests)).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert_eq!(json(&page)["responses"][0]["status"], status, "{}", page.body);
    }
}

/// Seeing the name of a repo the owner has lost took `admin:read`; none of the
/// three it stands for is about repos.
#[tokio::test]
async fn one_admin_permission_alone_shows_no_name_of_a_repo_out_of_reach() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let made = gitquarry_core::domain::repo::create(&env.ctx, "bob/hush", None, None, None, Visibility::Private);
    let repo = made.await.unwrap().unwrap().uid;
    let alone = [
        Subject::AdminUsers,
        Subject::AdminGroups,
        Subject::AdminTokens,
        Subject::AdminAudit,
    ]
    .map(|subject| ApiGrant {
        permissions: BTreeMap::from([(subject, Level::Read)]),
        ..ApiGrant::default()
    });
    let whole = ApiGrant {
        scopes: [ApiScope::AdminRead].into_iter().collect(),
        ..ApiGrant::default()
    };
    for (grant, shown) in alone.into_iter().map(|grant| (grant, false)).chain([(whole, true)]) {
        let held = format!("{grant:?}");
        let repos = BTreeMap::from([(repo.clone(), Permission::Reporter)]);
        let made = domain::pat::create_api(&env.ctx, &env.root, "agent", repos, grant, Lifetime::Default);
        let (_, secret) = made.await.unwrap().unwrap();
        let page = env.call(Method::GET, "/_api/v1/whoami", &secret, None).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert_eq!(page.body.contains("bob/hush"), shown, "{held}: {}", page.body);
    }
}

#[tokio::test]
async fn each_admin_permission_lasts_thirty_days_at_most() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    for subject in [
        Subject::AdminUsers,
        Subject::AdminGroups,
        Subject::AdminTokens,
        Subject::AdminAudit,
    ] {
        for (days, allowed) in [(30, true), (31, false)] {
            let grant = ApiGrant {
                permissions: BTreeMap::from([(subject, Level::Read)]),
                ..ApiGrant::default()
            };
            let lifetime = Lifetime::Days(days);
            let made = domain::pat::create_api(&env.ctx, &env.root, "agent", BTreeMap::new(), grant, lifetime);
            assert_eq!(made.await.is_ok(), allowed, "{subject:?} for {days} days");
        }
    }
}

#[tokio::test]
async fn the_document_says_what_it_answers_and_needs() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let auditor = env.auditor().await;
    let read = env.read("", &auditor).await;
    let page = env.call(Method::GET, "/_api/v1/openapi.json", &auditor, None).await;
    let spec = json(&page);
    let keys = |value: &Value| value.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    let schema = &spec["components"]["schemas"]["InstanceAuditPage"]["properties"];
    assert_eq!(keys(schema), keys(&read));
    assert_eq!(keys(&schema["items"]["items"]["properties"]), keys(&read["items"][0]));
    let operation = spec["paths"]["/_api/v1/audit"]["get"].to_string();
    assert!(
        operation.contains("Needs the `admin_audit:read` permission, which no scope includes."),
        "{operation}"
    );
    let users = spec["paths"]["/_api/v1/users"]["post"].to_string();
    assert!(
        users.contains("Needs the `admin_users:write` permission, which `admin:write` includes."),
        "{users}"
    );
}

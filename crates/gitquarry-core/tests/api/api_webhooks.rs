//! `/_api/v1/repos/{uid}/webhooks` as a client sees it, through `api::router`: what
//! is told of a webhook and what never is, who may see or delete one, and what a
//! delete leaves stored and audited.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::auth::token_permissions::{Level, Subject};
use gitquarry_core::domain::repo;
use gitquarry_core::domain::webhook;
use gitquarry_core::storage::audit;
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::webhooks::{Webhook, WebhookEvent};
use gitquarry_i18n::Locale;
use gitquarry_test_support::undeletable::refusing_deletes;
use gitquarry_test_support::webhooks::{WEBHOOK_SECRET, webhook_to};
use gitquarry_test_support::{Page, account, ctx, send, set_archived};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const READ: &[(Subject, Level)] = &[(Subject::Webhooks, Level::Read)];
const WRITE: &[(Subject, Level)] = &[(Subject::Webhooks, Level::Write)];

struct World {
    dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    proj: ResolvedRepo,
    /// Oldest first.
    hooks: Vec<Webhook>,
}

/// Private `alice/proj` with three webhooks, whose maintainer is `mia`, `bob` a
/// developer, `carol` a reporter and `gus` a guest.
async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    let alice = account(&ctx, "alice", None).await;
    let owner = || Some(OwnerRef::User(alice.uid.clone()));
    let proj = repo::create(&ctx, "alice/proj", None, owner(), None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    for (user, permission) in [
        ("mia", Permission::Maintainer),
        ("bob", Permission::Developer),
        ("carol", Permission::Reporter),
        ("gus", Permission::Guest),
    ] {
        account(&ctx, user, None).await;
        let _ = repo::set_permission(&ctx, &proj.uid, user, Some(permission), Locale::En)
            .await
            .unwrap();
    }
    let mut hooks = Vec::new();
    for name in ["one", "two", "three"] {
        hooks.push(hook(&ctx, &proj, name).await);
    }
    hooks.sort_by_key(|hook| (hook.created_at.clone(), hook.id.to_string()));
    World { dir, ctx, proj, hooks }
}

async fn hook(ctx: &AppContext, repo: &ResolvedRepo, name: &str) -> Webhook {
    let url = format!("https://{name}.example.com/path-of-{name}?key=query-of-{name}");
    webhook_to(ctx, &repo.uid, &url, &[WebhookEvent::Push]).await
}

/// A bearer of `username`'s with `held` on `repo`, confined to `paths` there
/// unless that is empty.
async fn bearer(
    w: &World,
    username: &str,
    ceiling: Permission,
    held: &[(Subject, Level)],
    paths: &[&str],
) -> (String, String) {
    let (ctx, repo) = (&w.ctx, &w.proj.uid);
    let (user, _) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username)
        .await
        .unwrap();
    let mut grant = ApiGrant {
        permissions: held.iter().copied().collect(),
        ..ApiGrant::default()
    };
    if !paths.is_empty() {
        let paths = paths.iter().map(ToString::to_string).collect::<BTreeSet<_>>();
        grant.paths.insert(repo.clone(), paths);
    }
    let repos = BTreeMap::from([(repo.clone(), ceiling)]);
    let made = pat::create_api(ctx, &user.unwrap().uid, "agent", repos, grant, Lifetime::Default).await;
    let (token, secret) = made.unwrap().unwrap();
    (format!("Bearer {secret}"), token.uid.to_string())
}

async fn call(ctx: &Arc<AppContext>, method: Method, uri: &str, bearer: &str, body: Body) -> Page {
    let app = axum::Router::new().merge(api::router(ctx)).with_state(Arc::clone(ctx));
    let request = Request::builder()
        .method(method)
        .uri(format!("/_api/v1/repos/{uri}"))
        .header(header::HOST, "gq.example")
        .header(header::AUTHORIZATION, bearer);
    send(&app, request.body(body).unwrap()).await
}

impl World {
    async fn mia(&self, held: &[(Subject, Level)]) -> String {
        bearer(self, "mia", Permission::Maintainer, held, &[]).await.0
    }

    async fn list(&self, bearer: &str, query: &str) -> Page {
        let uri = format!("{}/webhooks{query}", self.proj.uid);
        call(&self.ctx, Method::GET, &uri, bearer, Body::empty()).await
    }

    async fn delete(&self, bearer: &str, id: &str) -> Page {
        let uri = format!("{}/webhooks/{id}", self.proj.uid);
        call(&self.ctx, Method::DELETE, &uri, bearer, Body::empty()).await
    }

    async fn left(&self) -> usize {
        webhook::list(&self.ctx, &self.proj.uid).await.unwrap().len()
    }

    async fn trail(&self) -> Vec<(String, String, String)> {
        let entries = audit::list_recent(&self.ctx.backend(), &self.ctx.cipher).await.unwrap();
        entries
            .into_iter()
            .map(|entry| (entry.action, entry.target, entry.detail.unwrap_or_default()))
            .collect()
    }
}

fn parsed(page: &Page) -> Value {
    serde_json::from_str(&page.body).unwrap_or_else(|e| panic!("{e}: {}", page.body))
}

#[track_caller]
fn assert_error(page: &Page, status: StatusCode, code: &str, what: &str) {
    assert_eq!(page.status, status, "{what}: {}", page.body);
    assert_eq!(parsed(page)["code"], code, "{what}: {}", page.body);
}

#[track_caller]
fn assert_ok(page: &Page) -> Value {
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    for hidden in [WEBHOOK_SECRET, "path-of", "query-of"] {
        assert!(!page.body.contains(hidden), "{hidden}: {}", page.body);
    }
    parsed(page)
}

fn described(hook: &Webhook) -> Value {
    json!({
        "id": hook.id.to_string(),
        "host": hook.host(),
        "events": ["push"],
        "active": true,
        "created_by": "alice",
        "created_at": hook.created_at,
        "updated_at": hook.updated_at,
        "consecutive_failures": 0,
        "disabled_reason": null,
    })
}

#[tokio::test]
async fn a_maintainer_lists_them_with_the_host_alone_a_page_at_a_time() {
    let w = world().await;
    let mia = w.mia(READ).await;
    let expected: Vec<Value> = w.hooks.iter().map(described).collect();
    let all = assert_ok(&w.list(&mia, "").await);
    assert_eq!(all, json!({ "items": expected, "next_cursor": null }));

    let first = assert_ok(&w.list(&mia, "?limit=2").await);
    assert_eq!(first["items"], json!(expected[..2]));
    let cursor = first["next_cursor"].as_str().unwrap();
    // The one a page stopped at may be gone by the next.
    webhook::delete(&w.ctx, &w.proj.uid, &w.hooks[1].id).await.unwrap();
    let rest = assert_ok(&w.list(&mia, &format!("?limit=2&cursor={cursor}")).await);
    assert_eq!(rest, json!({ "items": expected[2..], "next_cursor": null }));

    // A cursor is of the token it was given to.
    let other = w.mia(READ).await;
    let page = w.list(&other, &format!("?cursor={cursor}")).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    assert!(w.trail().await.is_empty());
}

#[tokio::test]
async fn a_delete_takes_one_answers_it_and_is_audited() {
    let w = world().await;
    let (mia, token) = bearer(&w, "mia", Permission::Maintainer, WRITE, &[]).await;
    let (first, second) = (&w.hooks[0], &w.hooks[1]);
    let id = first.id.to_string();

    let dry = assert_ok(&w.delete(&mia, &format!("{id}?dry_run=true")).await);
    assert_eq!(dry, described(first));
    assert_eq!(w.left().await, 3);
    assert!(w.trail().await.is_empty());

    let page = w.delete(&mia, &id).await;
    assert_eq!(assert_ok(&page), described(first));
    assert!(!page.headers.contains_key(header::WARNING));
    assert_eq!(w.left().await, 2);
    let trail = w.trail().await;
    let [(action, target, detail)] = &trail[..] else {
        panic!("{trail:?}")
    };
    assert_eq!((action.as_str(), target.as_str()), ("webhook.delete", "alice/proj"));
    for part in [&id, first.host(), &format!("by=token:{token}")] {
        assert!(detail.contains(part), "no {part} in {detail}");
    }
    assert!(
        !detail.contains("path-of") && !detail.contains(WEBHOOK_SECRET),
        "{detail}"
    );

    for query in ["", "?dry_run=true"] {
        let again = w.delete(&mia, &format!("{id}{query}")).await;
        assert_error(&again, StatusCode::NOT_FOUND, "not_found", query);
    }

    // As on the web, an archived repo's go too.
    set_archived(&w.ctx, &w.proj, true).await;
    assert_ok(&w.delete(&mia, &second.id.to_string()).await);
    assert_eq!(w.left().await, 1);
}

#[tokio::test]
async fn an_id_of_no_webhook_of_the_repo_deletes_nothing() {
    let w = world().await;
    let mia = w.mia(WRITE).await;
    let other = repo::create(&w.ctx, "alice/other", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    let theirs = hook(&w.ctx, &other, "theirs").await;
    for id in [
        theirs.id.to_string(),
        "0".repeat(16),
        "1".to_string(),
        "..%2F..%2Fconfig".to_string(),
        w.hooks[0].id.to_string().to_uppercase() + "0",
    ] {
        let page = w.delete(&mia, &id).await;
        assert_error(&page, StatusCode::NOT_FOUND, "not_found", &id);
        assert!(!page.body.contains("theirs"), "{}", page.body);
    }
    let uri = format!("{}/webhooks/{}", w.proj.uid, w.hooks[0].id);
    let page = call(&w.ctx, Method::DELETE, &uri, &mia, Body::from(r#"{"all":true}"#)).await;
    assert_error(&page, StatusCode::BAD_REQUEST, "invalid_parameter", "a body");
    assert_eq!(w.left().await, 3);
    assert_eq!(webhook::list(&w.ctx, &other.uid).await.unwrap().len(), 1);
    assert!(w.trail().await.is_empty());
}

#[tokio::test]
async fn no_token_creates_or_changes_one() {
    let w = world().await;
    let mia = w.mia(WRITE).await;
    let (all, one) = (
        format!("{}/webhooks", w.proj.uid),
        format!("{}/webhooks/{}", w.proj.uid, w.hooks[0].id),
    );
    for (method, uri) in [(Method::POST, &all), (Method::PATCH, &one), (Method::PUT, &one)] {
        let body = Body::from(r#"{"url":"https://x.example.com/","events":["push"]}"#);
        let page = call(&w.ctx, method.clone(), uri, &mia, body).await;
        assert_eq!(page.status, StatusCode::METHOD_NOT_ALLOWED, "{method}: {}", page.body);
    }
    assert_eq!(w.left().await, 3);
}

#[tokio::test]
async fn only_a_maintainer_with_the_permission_over_the_whole_repo_may() {
    let w = world().await;
    // Every older scope together, which mean none of this.
    let scopes = ApiGrant {
        scopes: [ApiScope::RepoAdmin, ApiScope::RepoMerge, ApiScope::TrackerWrite].into(),
        ..ApiGrant::default()
    };
    let older = scopes.translated().permissions.clone().into_iter();
    let older: Vec<_> = older.filter(|(subject, _)| *subject != Subject::RepoCreate).collect();
    let (owner, maintainer) = (Permission::Owner, Permission::Maintainer);
    let (forbidden, hidden) = (StatusCode::FORBIDDEN, StatusCode::NOT_FOUND);
    for (what, user, ceiling, held, paths, status) in [
        ("without the permission", "alice", owner, &older[..], &[][..], forbidden),
        ("a developer's", "bob", owner, WRITE, &[], forbidden),
        ("a reporter's", "carol", owner, WRITE, &[], forbidden),
        ("a low ceiling", "alice", Permission::Developer, WRITE, &[], forbidden),
        ("confined to a path", "alice", owner, WRITE, &["src"], forbidden),
        ("a guest's", "gus", owner, WRITE, &[], hidden),
        (
            "for something else",
            "mia",
            maintainer,
            &[(Subject::Issues, Level::Write)],
            &[],
            hidden,
        ),
    ] {
        let (bearer, _) = bearer(&w, user, ceiling, held, paths).await;
        for page in [
            w.list(&bearer, "").await,
            w.delete(&bearer, &w.hooks[0].id.to_string()).await,
            w.delete(&bearer, "nothing").await,
        ] {
            assert_eq!(page.status, status, "{what}: {}", page.body);
            assert!(!page.body.contains("example.com"), "{what}: {}", page.body);
        }
    }
    let reads = w.mia(READ).await;
    let refused = w.delete(&reads, &w.hooks[0].id.to_string()).await;
    assert_error(&refused, forbidden, "forbidden", "read only");
    assert!(refused.body.contains("`webhooks:write`"), "{}", refused.body);
    assert_eq!(w.left().await, 3);
    assert!(w.trail().await.is_empty());
}

/// Still configured means still sending, so it isn't answered as gone.
#[tokio::test]
async fn one_the_bucket_keeps_is_not_answered_as_deleted() {
    let w = world().await;
    let mia = w.mia(WRITE).await;
    let keeps = refusing_deletes(ctx(w.dir.path()), &format!("repos/{}/webhooks/", w.proj.uid));
    let uri = format!("{}/webhooks/{}", w.proj.uid, w.hooks[0].id);
    let page = call(&Arc::new(keeps), Method::DELETE, &uri, &mia, Body::empty()).await;
    assert_eq!(page.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", page.body);
    assert!(!page.body.contains("one.example"), "{}", page.body);
    assert_eq!(w.left().await, 3);
    assert!(w.trail().await.is_empty());
}

/// It is gone all the same, so it is answered and audited, with a warning.
#[tokio::test]
async fn a_kept_copy_of_one_that_is_gone_is_warned_of() {
    let w = world().await;
    let mia = w.mia(WRITE).await;
    let keeps = refusing_deletes(ctx(w.dir.path()), &format!("repos/{}/webhooks/.history/", w.proj.uid));
    let uri = format!("{}/webhooks/{}", w.proj.uid, w.hooks[0].id);
    let page = call(&Arc::new(keeps), Method::DELETE, &uri, &mia, Body::empty()).await;
    assert_eq!(assert_ok(&page), described(&w.hooks[0]));
    let warning = page.headers[header::WARNING].to_str().unwrap();
    assert!(warning.contains("sealed copy"), "{warning}");
    assert_eq!(w.left().await, 2);
    assert_eq!(w.trail().await[0].0, "webhook.delete");
}

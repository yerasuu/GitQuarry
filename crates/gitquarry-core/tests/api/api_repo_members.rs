//! `/_api/v1/repos/{uid}/members` as a client sees it, through `api::router`: who is
//! listed, what a change leaves stored and audited, and that no token reaches the
//! tiers above developer, for itself or for anybody.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, User};
use gitquarry_core::auth::token_permissions::{Level, Subject};
use gitquarry_core::domain::repo;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, audit};
use gitquarry_i18n::Locale;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::namespaces::{group_of, owned_repo, set_role, stored_group};
use gitquarry_test_support::{Page, account, ctx, send, set_admin, set_archived};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const READ: &[(Subject, Level)] = &[(Subject::Members, Level::Read)];
const WRITE: &[(Subject, Level)] = &[(Subject::Members, Level::Write)];

struct World {
    dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    app: ResolvedRepo,
}

/// Private `team/app` of the group `team`, which `alice` owns, `max` maintains and
/// `dev` develops in. Given on the repo itself: `mia` and `mel` maintainer, `oz`
/// owner, `bob` developer, `carol` reporter and `gus` guest. `eve` has nothing and
/// `dora` is a maintainer by default.
async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    let alice = account(&ctx, "alice", None).await;
    for name in ["max", "dev", "mia", "mel", "oz", "bob", "carol", "gus", "eve", "dora"] {
        account(&ctx, name, None).await;
    }
    let team = group_of(&ctx, &alice.uid, "team", None).await;
    set_role(&ctx, &team, "max", Some("maintainer")).await;
    set_role(&ctx, &stored_group(&ctx, "team").await, "dev", Some("developer")).await;
    let app = owned_repo(&ctx, "team/app").await;
    for (user, permission) in [
        ("mia", Permission::Maintainer),
        ("mel", Permission::Maintainer),
        ("oz", Permission::Owner),
        ("bob", Permission::Developer),
        ("carol", Permission::Reporter),
        ("gus", Permission::Guest),
    ] {
        give(&ctx, &app.uid, user, Some(permission)).await;
    }
    by_default(&ctx, "dora", Some(Permission::Maintainer)).await;
    World { dir, ctx, app }
}

async fn give(ctx: &AppContext, repo: &Uid, user: &str, permission: Option<Permission>) {
    let _ = repo::set_permission(ctx, repo, user, permission, Locale::En)
        .await
        .unwrap();
}

async fn by_default(ctx: &AppContext, name: &str, permission: Option<Permission>) {
    let (user, etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, name)
        .await
        .unwrap();
    let mut user = user.unwrap();
    user.default_permission = permission;
    let _ = access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref())
        .await
        .unwrap();
}

async fn call(ctx: &Arc<AppContext>, method: Method, uri: &str, bearer: &str, body: &Value) -> Page {
    let app = axum::Router::new().merge(api::router(ctx)).with_state(Arc::clone(ctx));
    let body = if body.is_null() {
        Body::empty()
    } else {
        Body::from(body.to_string())
    };
    let request = Request::builder()
        .method(method)
        .uri(format!("/_api/v1/repos/{uri}"))
        .header(header::HOST, "gq.example")
        .header(header::AUTHORIZATION, bearer);
    send(&app, request.body(body).unwrap()).await
}

impl World {
    async fn user(&self, name: &str) -> User {
        let (user, _) = access::get_user(self.ctx.backend().as_ref(), &self.ctx.cipher, name)
            .await
            .unwrap();
        user.unwrap()
    }

    /// A bearer of `username`'s with `held` on the repo, confined to `paths` there
    /// unless that is empty.
    async fn bearer(
        &self,
        username: &str,
        ceiling: Permission,
        held: &[(Subject, Level)],
        paths: &[&str],
    ) -> (String, String) {
        let repo = &self.app.uid;
        let mut grant = ApiGrant {
            permissions: held.iter().copied().collect(),
            ..ApiGrant::default()
        };
        if !paths.is_empty() {
            let paths = paths.iter().map(ToString::to_string).collect::<BTreeSet<_>>();
            grant.paths.insert(repo.clone(), paths);
        }
        let repos = BTreeMap::from([(repo.clone(), ceiling)]);
        let owner = self.user(username).await.uid;
        let made = pat::create_api(&self.ctx, &owner, "agent", repos, grant, Lifetime::Default).await;
        let (token, secret) = made.unwrap().unwrap();
        (format!("Bearer {secret}"), token.uid.to_string())
    }

    async fn token(&self, username: &str) -> String {
        self.bearer(username, Permission::Owner, WRITE, &[]).await.0
    }

    /// What `user` was given on the repo.
    async fn given(&self, user: &str) -> Option<Permission> {
        self.user(user).await.repos.get(&self.app.uid).copied()
    }

    async fn everybody(&self) -> Vec<(String, Permission)> {
        let granted = access::list_repo_permissions(&self.ctx.backend(), &self.ctx.cipher, &self.app.uid)
            .await
            .unwrap();
        let granted = granted.items.into_iter();
        granted.map(|(user, role)| (user.username, role)).collect()
    }

    async fn list(&self, bearer: &str, query: &str) -> Page {
        let uri = format!("{}/members{query}", self.app.uid);
        call(&self.ctx, Method::GET, &uri, bearer, &Value::Null).await
    }

    async fn add(&self, bearer: &str, user: &str, role: &str) -> Page {
        let uri = format!("{}/members", self.app.uid);
        let body = json!({ "user": self.user(user).await.uid, "role": role });
        call(&self.ctx, Method::POST, &uri, bearer, &body).await
    }

    async fn edit(&self, bearer: &str, user: &str, role: &str) -> Page {
        let uri = format!("{}/members/{}", self.app.uid, self.user(user).await.uid);
        call(&self.ctx, Method::PATCH, &uri, bearer, &json!({ "role": role })).await
    }

    async fn remove(&self, bearer: &str, user: &str) -> Page {
        let uri = format!("{}/members/{}", self.app.uid, self.user(user).await.uid);
        call(&self.ctx, Method::DELETE, &uri, bearer, &Value::Null).await
    }

    /// The instance's trail, newest first, as action, target and detail.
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
    parsed(page)
}

#[tokio::test]
async fn those_given_access_are_listed_by_name_a_page_at_a_time() {
    let w = world().await;
    let (mia, _) = w.bearer("mia", Permission::Maintainer, READ, &[]).await;
    let all = assert_ok(&w.list(&mia, "").await);
    let of = |page: &Value| -> Vec<(String, String)> {
        let items = page["items"].as_array().unwrap().iter();
        let text = |item: &Value, key: &str| item[key].as_str().unwrap().to_string();
        items.map(|item| (text(item, "username"), text(item, "role"))).collect()
    };
    let expected = [
        ("bob", "developer"),
        ("carol", "reporter"),
        ("gus", "guest"),
        ("mel", "maintainer"),
        ("mia", "maintainer"),
        ("oz", "owner"),
    ]
    .map(|(name, role)| (name.to_string(), role.to_string()));
    assert_eq!(of(&all), expected);
    assert_eq!((&all["next_cursor"], &all["unreadable"]), (&Value::Null, &json!(0)));
    let bob = json!({ "user_uid": w.user("bob").await.uid, "username": "bob", "role": "developer" });
    assert_eq!(all["items"][0], bob);

    let first = assert_ok(&w.list(&mia, "?limit=4").await);
    assert_eq!(of(&first), expected[..4]);
    let cursor = first["next_cursor"].as_str().unwrap();
    // The one a page stopped at may be gone by the next.
    give(&w.ctx, &w.app.uid, "mel", None).await;
    let rest = assert_ok(&w.list(&mia, &format!("?limit=4&cursor={cursor}")).await);
    assert_eq!(of(&rest), expected[4..]);
    assert_eq!(rest["next_cursor"], Value::Null);

    let (other, _) = w.bearer("mia", Permission::Maintainer, READ, &[]).await;
    let page = w.list(&other, &format!("?cursor={cursor}")).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
}

#[tokio::test]
async fn a_maintainer_gives_changes_and_takes_access_and_each_is_audited() {
    let w = world().await;
    let (mia, token) = w.bearer("mia", Permission::Maintainer, WRITE, &[]).await;
    let eve = w.user("eve").await.uid;
    let entry = |role: &str| json!({ "user_uid": eve, "username": "eve", "role": role });

    let uri = format!("{}/members?dry_run=true", w.app.uid);
    let body = json!({ "user": eve, "role": "developer" });
    let dry = call(&w.ctx, Method::POST, &uri, &mia, &body).await;
    assert_eq!(assert_ok(&dry), entry("developer"));
    assert_eq!(w.given("eve").await, None);
    assert!(w.trail().await.is_empty());

    assert_eq!(assert_ok(&w.add(&mia, "eve", "guest").await), entry("guest"));
    assert_eq!(w.given("eve").await, Some(Permission::Guest));
    // One already there gets the role.
    assert_eq!(assert_ok(&w.add(&mia, "eve", "reporter").await), entry("reporter"));
    assert_eq!(assert_ok(&w.edit(&mia, "eve", "developer").await), entry("developer"));
    assert_eq!(w.given("eve").await, Some(Permission::Developer));
    assert!(
        w.everybody()
            .await
            .contains(&("eve".to_string(), Permission::Developer))
    );

    for (method, body) in [
        (Method::PATCH, json!({ "role": "guest" })),
        (Method::DELETE, Value::Null),
    ] {
        let uri = format!("{}/members/{eve}?dry_run=true", w.app.uid);
        assert_ok(&call(&w.ctx, method, &uri, &mia, &body).await);
    }
    assert_eq!(w.given("eve").await, Some(Permission::Developer));

    assert_eq!(assert_ok(&w.remove(&mia, "eve").await), entry("developer"));
    assert_eq!(w.given("eve").await, None);
    assert!(w.everybody().await.iter().all(|(name, _)| name != "eve"));

    let trail = w.trail().await;
    assert_eq!(trail.len(), 4, "{trail:?}");
    for ((action, target, detail), given) in trail.iter().rev().zip(["guest", "reporter", "developer", "none"]) {
        assert_eq!((action.as_str(), target.as_str()), ("repo.set_perm", "team/app"));
        assert!(detail.contains(&format!("eve: {given}")), "{detail}");
        assert!(detail.contains(&format!("by=token:{token}")), "{detail}");
    }

    // As on the web, an archived repo's members change too.
    set_archived(&w.ctx, &w.app, true).await;
    assert_ok(&w.add(&mia, "eve", "guest").await);
    assert_ok(&w.remove(&mia, "eve").await);
}

/// By the token of an owner who is an instance admin too, who does it all on the web.
#[tokio::test]
async fn no_token_reaches_the_tiers_above_developer() {
    let w = world().await;
    set_admin(&w.ctx, "alice", true).await;
    let before = w.everybody().await;
    for by in ["alice", "oz", "mia"] {
        let token = w.token(by).await;
        for role in ["maintainer", "owner"] {
            for page in [
                w.add(&token, "eve", role).await,
                w.add(&token, "bob", role).await,
                w.edit(&token, "bob", role).await,
                w.add(&token, by, role).await,
            ] {
                assert_error(&page, StatusCode::FORBIDDEN, "forbidden", role);
            }
        }
        // Given on the repo, by the group, by default, and the token's own owner.
        for user in ["mel", "oz", "max", "dora", "mia", "alice"] {
            let page = w.add(&token, user, "developer").await;
            assert_error(&page, StatusCode::FORBIDDEN, "forbidden", user);
        }
        for user in ["mel", "oz", "mia"] {
            for page in [w.edit(&token, user, "guest").await, w.remove(&token, user).await] {
                assert_error(&page, StatusCode::FORBIDDEN, "forbidden", user);
                assert!(page.body.contains("on the web"), "{}", page.body);
            }
        }
    }
    assert_eq!(w.everybody().await, before);
    assert!(w.trail().await.is_empty());
}

#[tokio::test]
async fn taking_a_role_away_never_leaves_more_than_developer() {
    let w = world().await;
    let mia = w.token("mia").await;
    for user in ["max", "dora", "dev"] {
        give(&w.ctx, &w.app.uid, user, Some(Permission::Guest)).await;
    }
    for user in ["max", "dora"] {
        let page = w.remove(&mia, user).await;
        assert_error(&page, StatusCode::FORBIDDEN, "forbidden", user);
        assert_eq!(w.given(user).await, Some(Permission::Guest), "{user}");
        // What holds them down can still be changed within what a token gives.
        assert_ok(&w.edit(&mia, user, "reporter").await);
    }
    assert_ok(&w.remove(&mia, "dev").await);
    assert_eq!(w.given("dev").await, None);
}

#[tokio::test]
async fn what_names_no_member_or_no_role_changes_nothing() {
    let w = world().await;
    let mia = w.token("mia").await;
    let (bob, dev) = (w.user("bob").await.uid, w.user("dev").await.uid);
    let before = w.everybody().await;
    let repo = &w.app.uid;
    let all = format!("{repo}/members");
    let (bad, missing) = (StatusCode::BAD_REQUEST, StatusCode::NOT_FOUND);
    for (body, status, code) in [
        (json!({ "user": Uid::new(), "role": "guest" }), missing, "not_found"),
        (json!({ "user": "bob", "role": "guest" }), bad, "invalid_parameter"),
        (json!({ "user": "../bob", "role": "guest" }), bad, "invalid_parameter"),
        (json!({ "user": bob }), bad, "invalid_parameter"),
        (json!({ "user": bob, "role": "admin" }), bad, "invalid_parameter"),
        (json!({ "user": bob, "role": null }), bad, "invalid_parameter"),
        (
            json!({ "user": bob, "role": "guest", "is_admin": true }),
            bad,
            "invalid_parameter",
        ),
    ] {
        let page = call(&w.ctx, Method::POST, &all, &mia, &body).await;
        assert_error(&page, status, code, &body.to_string());
    }
    // `dev` reaches the repo by the group alone, and `eve` by nothing.
    let eve = w.user("eve").await.uid;
    for user in [dev.to_string(), eve.to_string(), Uid::new().to_string(), "bob".into()] {
        let uri = format!("{all}/{user}");
        for (method, body) in [
            (Method::PATCH, json!({ "role": "guest" })),
            (Method::DELETE, Value::Null),
        ] {
            let page = call(&w.ctx, method, &uri, &mia, &body).await;
            assert_error(&page, missing, "not_found", &user);
        }
    }
    let uri = format!("{all}/{bob}");
    for (method, body) in [
        (Method::PATCH, json!({})),
        (Method::PATCH, json!({ "role": "guest", "user": bob })),
        (Method::DELETE, json!({ "role": "guest" })),
    ] {
        let page = call(&w.ctx, method, &uri, &mia, &body).await;
        assert_error(&page, bad, "invalid_parameter", &body.to_string());
    }
    assert_eq!(w.everybody().await, before);
    assert!(w.trail().await.is_empty());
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
    let before = w.everybody().await;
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
        let (bearer, _) = w.bearer(user, ceiling, held, paths).await;
        for page in [
            w.list(&bearer, "").await,
            w.add(&bearer, "eve", "guest").await,
            w.edit(&bearer, "carol", "guest").await,
            w.remove(&bearer, "carol").await,
            // One that isn't a member is told apart from one that is by nobody else.
            w.remove(&bearer, "eve").await,
        ] {
            assert_eq!(page.status, status, "{what}: {}", page.body);
            assert!(!page.body.contains("carol"), "{what}: {}", page.body);
        }
    }
    let (reads, _) = w.bearer("mia", maintainer, READ, &[]).await;
    let refused = w.add(&reads, "eve", "guest").await;
    assert_error(&refused, forbidden, "forbidden", "read only");
    assert!(refused.body.contains("`members:write`"), "{}", refused.body);
    assert_eq!(w.everybody().await, before);
    assert!(w.trail().await.is_empty());
}

/// Made a maintainer by the group before any of the times the request looks at it: what
/// a group gives is in no record the write compares, so it is asked as it is stored too.
#[tokio::test]
async fn one_the_group_raises_meanwhile_is_left_alone() {
    for skips in 0.. {
        let w = world().await;
        let mia = w.token("mia").await;
        let dev = w.user("dev").await.uid;
        let elsewhere = Arc::clone(&w.ctx);
        let raising = async move {
            let team = stored_group(&elsewhere, "team").await;
            set_role(&elsewhere, &team, "dev", Some("maintainer")).await;
        };
        let racing = Interrupted::new(w.ctx.backend(), Before::Get, ".conf/groups/team.json", raising);
        let racing = Arc::new(racing.skipping(skips));
        let server = Arc::new(AppContext {
            backend: Arc::clone(&racing) as Arc<dyn Backend>,
            cipher: Arc::clone(&w.ctx.cipher),
            ..ctx(&w.dir.path().join("server"))
        });
        let uri = format!("{}/members", w.app.uid);
        let body = json!({ "user": dev, "role": "developer" });
        let page = call(&server, Method::POST, &uri, &mia, &body).await;
        if !racing.happened().await {
            assert_ok(&page);
            assert!(skips >= 2, "asked {skips} times");
            return;
        }
        assert_error(&page, StatusCode::FORBIDDEN, "forbidden", &skips.to_string());
        assert_eq!(w.given("dev").await, None, "{skips}");
    }
}

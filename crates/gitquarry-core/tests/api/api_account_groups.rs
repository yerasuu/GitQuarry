//! `/_api/v1/groups…` as a client sees it, through `api::router`: a group
//! is seen by the members of its chain and run by its owners, an unseen
//! one is the same `not_found` as a missing one, no token gives a role above
//! `developer` nor deletes a group, and top-level groups and quotas stay
//! admin-only.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain;
use gitquarry_core::auth::domain::pat::Lifetime;
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Group, Permission, User};
use gitquarry_core::auth::token_permissions::{Level, Subject, Within};
use gitquarry_core::crypto::CompressionStrategy;
use gitquarry_core::storage::audit;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::namespaces::set_role;
use gitquarry_test_support::{Page, account, send};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

const READ: &[ApiScope] = &[ApiScope::AccountRead];

struct Env {
    ctx: Arc<AppContext>,
}

impl Env {
    fn new(dir: &Path) -> Env {
        Env {
            ctx: Arc::new(gitquarry_test_support::ctx(dir)),
        }
    }

    async fn user(&self, username: &str, is_admin: bool) -> User {
        let mut user = account(&self.ctx, username, None).await;
        if is_admin {
            user.is_admin = true;
            let (_, etag) = access::get_user(self.ctx.backend().as_ref(), &self.ctx.cipher, username)
                .await
                .unwrap();
            let _ = access::put_user(self.ctx.backend().as_ref(), &self.ctx.cipher, &user, etag.as_deref())
                .await
                .unwrap();
        }
        user
    }

    async fn token(&self, owner: &User, scopes: &[ApiScope]) -> String {
        self.granted(
            owner,
            ApiGrant {
                scopes: scopes.iter().copied().collect(),
                ..ApiGrant::default()
            },
        )
        .await
        .1
    }

    /// The secret of a token with `groups:write` and nothing else.
    async fn manager(&self, owner: &User) -> String {
        self.manager_of(owner, Within::Own).await
    }

    async fn manager_of(&self, owner: &User, groups: Within) -> String {
        self.granted(
            owner,
            ApiGrant {
                permissions: BTreeMap::from([(Subject::Groups, Level::Write)]),
                groups: Some(groups),
                ..ApiGrant::default()
            },
        )
        .await
        .1
    }

    async fn granted(&self, owner: &User, grant: ApiGrant) -> (Uid, String) {
        let made = gitquarry_test_support::token_made_as_admin(
            &self.ctx,
            &owner.uid,
            "agent",
            BTreeMap::new(),
            grant,
            Lifetime::Default,
        );
        let (token, secret) = made.await.unwrap().unwrap();
        (token.uid, secret)
    }

    /// Everything running a group is, over `group`, each with what it asks for.
    fn runs(group: &Group, member: &User, new: &User) -> [(Method, String, Option<Value>); 5] {
        let subgroup = json!({ "name": "infra", "parent": group.uid.as_str() });
        let add = json!({ "user": new.uid.as_str(), "role": "developer" });
        [
            (Method::POST, "/_api/v1/groups".to_string(), Some(subgroup)),
            (Method::PATCH, uri(group), Some(json!({ "description": "taken" }))),
            (Method::POST, format!("{}/members", uri(group)), Some(add)),
            (
                Method::PATCH,
                member_uri(group, member),
                Some(json!({ "role": "developer" })),
            ),
            (Method::DELETE, member_uri(group, member), None),
        ]
    }

    /// `secret` runs nothing of `group`, whose members and fields stay as they
    /// are, and is told what it lacks.
    async fn cannot_run(&self, secret: &str, group: &Group, member: &User, new: &User) {
        let before = self.stored(&group.name).await;
        for (method, uri, body) in Self::runs(group, member, new) {
            let page = self.call(method.clone(), &uri, secret, body).await;
            refused(&page, StatusCode::FORBIDDEN, "forbidden");
            assert!(page.body.contains("`groups:write`"), "{method} {uri}: {}", page.body);
        }
        assert_eq!(self.stored(&group.name).await, before);
        assert!(self.stored(&format!("{}/infra", group.name)).await.is_none());
    }

    /// `segment` under `parent`, owned by `owner`.
    async fn group(&self, segment: &str, owner: &User, parent: Option<&Group>) -> Group {
        let _ = domain::group::create(&self.ctx, segment, None, owner.uid.clone(), parent, Locale::DEFAULT)
            .await
            .unwrap()
            .unwrap();
        let name = domain::group::full_name(segment, parent, Locale::DEFAULT).unwrap();
        self.stored(&name).await.unwrap()
    }

    async fn stored(&self, name: &str) -> Option<Group> {
        access::get_group(self.ctx.backend().as_ref(), &self.ctx.cipher, name)
            .await
            .unwrap()
            .0
    }

    async fn add(&self, group: &Group, member: &User, role: &str) {
        let (Some(mut group), etag) = access::get_group(self.ctx.backend().as_ref(), &self.ctx.cipher, &group.name)
            .await
            .unwrap()
        else {
            panic!("no group {}", group.name);
        };
        domain::group::set_member(&self.ctx, &mut group, &member.username, role, Locale::DEFAULT)
            .await
            .unwrap();
        let _ = access::put_group(self.ctx.backend().as_ref(), &self.ctx.cipher, &group, etag.as_deref())
            .await
            .unwrap();
    }

    async fn call(&self, method: Method, uri: &str, secret: &str, body: Option<Value>) -> Page {
        self.call_with(method, uri, secret, body, None).await
    }

    async fn call_with(
        &self,
        method: Method,
        uri: &str,
        secret: &str,
        body: Option<Value>,
        if_match: Option<&str>,
    ) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "gq.example")
            .header(header::AUTHORIZATION, format!("Bearer {secret}"));
        if let Some(tag) = if_match {
            request = request.header(header::IF_MATCH, tag);
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        send(&app, request.body(body).unwrap()).await
    }
}

fn json(page: &Page) -> Value {
    serde_json::from_str(&page.body).unwrap_or_else(|_| panic!("not JSON: {}", page.body))
}

#[track_caller]
fn ok(page: &Page) -> Value {
    assert!(page.status.is_success(), "{} {}", page.status, page.body);
    json(page)
}

#[track_caller]
fn refused(page: &Page, status: StatusCode, code: &str) {
    assert_eq!(page.status, status, "{}", page.body);
    assert_eq!(json(page)["code"], code, "{}", page.body);
}

fn uri(group: &Group) -> String {
    format!("/_api/v1/groups/{}", group.uid)
}

fn member_uri(group: &Group, user: &User) -> String {
    format!("/_api/v1/groups/{}/members/{}", group.uid, user.uid)
}

fn role(group: &Value, user: &User) -> Value {
    group["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["user_uid"] == user.uid.as_str())
        .map_or(Value::Null, |m| m["role"].clone())
}

#[tokio::test]
async fn members_of_the_chain_see_a_group_and_nobody_else_learns_it_exists() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let bob = env.user("bob", false).await;
    let root = env.user("root", true).await;
    let team = env.group("team", &alice, None).await;
    let sub = env.group("sub", &alice, Some(&team)).await;
    let other = env.group("other", &root, None).await;
    env.add(&team, &bob, "developer").await;
    env.add(&sub, &bob, "maintainer").await;
    let bobs = env.token(&bob, READ).await;

    let listed = ok(&env.call(Method::GET, "/_api/v1/groups", &bobs, None).await);
    let names: Vec<&str> = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["team", "team/sub"]);

    let page = env.call(Method::GET, &uri(&sub), &bobs, None).await;
    assert!(page.headers.contains_key(header::ETAG));
    let seen = ok(&page);
    assert_eq!(seen["parent_uid"], team.uid.as_str());
    assert_eq!(seen["role"], "maintainer");
    assert_eq!(role(&seen, &alice), "owner");
    let usernames: Vec<&str> = seen["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["username"].as_str().unwrap())
        .collect();
    assert_eq!(usernames, ["alice", "bob"]);

    let found = ok(&env
        .call(Method::GET, "/_api/v1/groups?name=team/sub", &bobs, None)
        .await);
    assert_eq!(found["items"][0]["uid"], sub.uid.as_str());
    let hidden = ok(&env.call(Method::GET, "/_api/v1/groups?name=other", &bobs, None).await);
    assert_eq!(hidden["items"], json!([]));

    let unseen = env.call(Method::GET, &uri(&other), &bobs, None).await;
    refused(&unseen, StatusCode::NOT_FOUND, "not_found");
    for missing in [Uid::new().to_string(), "not-a-uid".to_string()] {
        let page = env
            .call(Method::GET, &format!("/_api/v1/groups/{missing}"), &bobs, None)
            .await;
        assert_eq!(page.body, unseen.body);
    }

    let pretender = env.token(&bob, &[ApiScope::AccountRead, ApiScope::AdminRead]).await;
    assert_eq!(
        env.call(Method::GET, &uri(&other), &pretender, None).await.body,
        unseen.body
    );
    let root_admin = env.token(&root, &[ApiScope::AdminRead]).await;
    let all = ok(&env
        .call(Method::GET, "/_api/v1/groups?limit=2", &root_admin, None)
        .await);
    assert_eq!(all["items"].as_array().unwrap().len(), 2);
    let cursor = all["next_cursor"].as_str().unwrap();
    let rest = ok(&env
        .call(
            Method::GET,
            &format!("/_api/v1/groups?limit=2&cursor={cursor}"),
            &root_admin,
            None,
        )
        .await);
    assert_eq!(rest["items"][0]["name"], "team/sub");
    ok(&env.call(Method::GET, &uri(&sub), &root_admin, None).await);
}

#[tokio::test]
async fn an_owners_token_runs_the_members_up_to_developer() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let bob = env.user("bob", false).await;
    let carol = env.user("carol", false).await;
    let team = env.group("team", &alice, None).await;
    env.add(&team, &bob, "maintainer").await;
    let owner = env.manager(&alice).await;
    let owner_reader = env.token(&alice, READ).await;
    let maintainer = env.manager(&bob).await;
    let members = format!("{}/members", uri(&team));

    let add_carol = json!({ "user": carol.uid.as_str(), "role": "reporter" });
    for secret in [&maintainer, &owner_reader] {
        let page = env.call(Method::POST, &members, secret, Some(add_carol.clone())).await;
        refused(&page, StatusCode::FORBIDDEN, "forbidden");
    }
    let dry = format!("{members}?dry_run=true");
    let dry = ok(&env.call(Method::POST, &dry, &owner, Some(add_carol.clone())).await);
    assert_eq!(role(&dry, &carol), "reporter");
    assert!(!env.stored("team").await.unwrap().members.contains_key(&carol.uid));
    let added = ok(&env.call(Method::POST, &members, &owner, Some(add_carol)).await);
    assert_eq!(role(&added, &carol), "reporter");

    for (body, status, code) in [
        (
            json!({ "user": Uid::new().as_str(), "role": "guest" }),
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            json!({ "user": carol.uid.as_str(), "role": "boss" }),
            StatusCode::BAD_REQUEST,
            "invalid_parameter",
        ),
    ] {
        refused(
            &env.call(Method::POST, &members, &owner, Some(body)).await,
            status,
            code,
        );
    }

    let carols = member_uri(&team, &carol);
    let developer = json!({ "role": "developer" });
    let changed = ok(&env.call(Method::PATCH, &carols, &owner, Some(developer.clone())).await);
    assert_eq!(role(&changed, &carol), "developer");
    let old = Some("\"0123456789abcdef0123456789abcdef\"");
    let stale = env
        .call_with(Method::PATCH, &carols, &owner, Some(developer), old)
        .await;
    refused(&stale, StatusCode::PRECONDITION_FAILED, "precondition_failed");

    let dry = format!("{carols}?dry_run=true");
    ok(&env.call(Method::DELETE, &dry, &owner, None).await);
    let stored = env.stored("team").await.unwrap();
    assert_eq!(stored.members[&carol.uid], Permission::Developer);
    ok(&env.call(Method::DELETE, &carols, &owner, None).await);
    assert!(!env.stored("team").await.unwrap().members.contains_key(&carol.uid));
    let again = env.call(Method::DELETE, &carols, &owner, None).await;
    refused(&again, StatusCode::NOT_FOUND, "not_found");

    let trail = audit::list_recent(&env.ctx.backend(), &env.ctx.cipher).await.unwrap();
    for action in ["group.set_member", "group.remove_member"] {
        let by_alice = |e: &audit::AuditEntry| e.action == action && e.actor == "alice";
        assert!(trail.iter().any(by_alice), "{action}: {trail:?}");
    }
}

/// Whoever got hold of the token would stay an owner once it is revoked
/// (#1425, CWE-269).
#[tokio::test]
async fn a_token_neither_gives_nor_takes_a_role_above_developer() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let bob = env.user("bob", false).await;
    let mallory = env.user("mallory", false).await;
    let maria = env.user("maria", false).await;
    let olga = env.user("olga", false).await;
    let team = env.group("team", &alice, None).await;
    env.add(&team, &bob, "developer").await;
    env.add(&team, &maria, "maintainer").await;
    env.add(&team, &olga, "owner").await;
    let secret = env.manager(&alice).await;
    let before = env.stored("team").await;

    let members = format!("{}/members", uri(&team));
    let add = |user: &User, role: &str| {
        let body = json!({ "user": user.uid.as_str(), "role": role });
        (Method::POST, members.clone(), Some(body))
    };
    let change = |user: &User, role: &str| (Method::PATCH, member_uri(&team, user), Some(json!({ "role": role })));
    let remove = |user: &User| (Method::DELETE, member_uri(&team, user), None);
    for (method, uri, body) in [
        add(&mallory, "maintainer"),
        add(&mallory, "owner"),
        add(&bob, "owner"),
        change(&bob, "maintainer"),
        change(&bob, "owner"),
        add(&maria, "developer"),
        change(&maria, "guest"),
        change(&maria, "maintainer"),
        remove(&maria),
        change(&olga, "developer"),
        remove(&olga),
        change(&alice, "developer"),
        remove(&alice),
    ] {
        for uri in [format!("{uri}?dry_run=true"), uri] {
            let page = env.call(method.clone(), &uri, &secret, body.clone()).await;
            refused(&page, StatusCode::FORBIDDEN, "forbidden");
            assert!(page.body.contains("/_groups"), "{method} {uri}: {}", page.body);
        }
    }
    assert_eq!(env.stored("team").await, before);
}

/// It would reach every repo of every group, which no admin's token does by
/// itself (#1425, CWE-269).
#[tokio::test]
async fn admin_write_changes_no_groups_members() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let bob = env.user("bob", false).await;
    let root = env.user("root", true).await;
    let team = env.group("team", &alice, None).await;
    let own = env.group("own", &root, None).await;
    let admin = env.token(&root, &[ApiScope::AdminWrite]).await;
    let manager = env.manager(&root).await;
    for group in [&team, &own] {
        env.add(group, &bob, "reporter").await;
        let before = env.stored(&group.name).await;
        let add = json!({ "user": root.uid.as_str(), "role": "guest" });
        for (method, uri, body) in [
            (Method::POST, format!("{}/members", uri(group)), Some(add)),
            (
                Method::PATCH,
                member_uri(group, &bob),
                Some(json!({ "role": "developer" })),
            ),
            (Method::DELETE, member_uri(group, &bob), None),
        ] {
            let page = env.call(method, &uri, &admin, body).await;
            refused(&page, StatusCode::FORBIDDEN, "forbidden");
            assert!(page.body.contains("/_groups"), "{uri}: {}", page.body);
        }
        assert_eq!(env.stored(&group.name).await, before);
    }
    // An admin who owns the group runs it as any owner does.
    ok(&env.call(Method::DELETE, &member_uri(&own, &bob), &manager, None).await);
}

/// The role in the group is all that holds them below their default one.
#[tokio::test]
async fn a_token_removes_nobody_whose_default_permission_is_above_developer() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let team = env.group("team", &alice, None).await;
    let secret = env.manager(&alice).await;
    for (name, default, status) in [
        ("held", Permission::Maintainer, StatusCode::FORBIDDEN),
        ("plain", Permission::Developer, StatusCode::OK),
    ] {
        let user = env.user(name, false).await;
        let _ = domain::user::set_repo_perm(&env.ctx, name, "*", Some(default), Locale::DEFAULT)
            .await
            .unwrap();
        env.add(&team, &user, "guest").await;
        for query in ["?dry_run=true", ""] {
            let uri = format!("{}{query}", member_uri(&team, &user));
            let page = env.call(Method::DELETE, &uri, &secret, None).await;
            assert_eq!(page.status, status, "{name}: {}", page.body);
        }
        let kept = env.stored("team").await.unwrap().members.contains_key(&user.uid);
        assert_eq!(kept, status == StatusCode::FORBIDDEN, "{name}");
    }
}

/// It would reach every repo of the group, which the token need not name (#1342).
#[tokio::test]
async fn account_write_reads_its_owners_groups_and_runs_none() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let bob = env.user("bob", false).await;
    let carol = env.user("carol", false).await;
    let team = env.group("team", &alice, None).await;
    env.add(&team, &bob, "reporter").await;
    let backend = env.ctx.backend();
    let account_write = || ApiGrant {
        scopes: [ApiScope::AccountWrite].into(),
        ..ApiGrant::default()
    };

    let (_, made) = env.granted(&alice, account_write()).await;
    let (older, stored_by_name) = env.granted(&alice, account_write()).await;
    gitquarry_test_support::stored_by_names(backend.as_ref(), &env.ctx.cipher, &older, &[ApiScope::AccountWrite]).await;
    let (develop, stored_with_groups) = env.granted(&alice, account_write()).await;
    gitquarry_test_support::stored_running_groups(backend.as_ref(), &env.ctx.cipher, &develop).await;

    for secret in [&made, &stored_by_name, &stored_with_groups] {
        ok(&env.call(Method::GET, &uri(&team), secret, None).await);
        env.cannot_run(secret, &team, &bob, &carol).await;
        // Nor once it has been used, which writes it again.
        env.cannot_run(secret, &team, &bob, &carol).await;
    }
    // The very requests that `groups:write` is for.
    let manager = env.manager(&alice).await;
    for (method, uri, body) in Env::runs(&team, &bob, &carol) {
        ok(&env.call(method, &uri, &manager, body).await);
    }
}

#[tokio::test]
async fn a_token_over_some_groups_reaches_those_and_the_ones_inside_them() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let bob = env.user("bob", false).await;
    let carol = env.user("carol", false).await;
    let team = env.group("team", &alice, None).await;
    let web = env.group("web", &alice, Some(&team)).await;
    let api = env.group("api", &alice, Some(&web)).await;
    // Its name starts like a listed one's, and it is not inside it.
    let website = env.group("website", &alice, Some(&team)).await;
    let other = env.group("other", &alice, None).await;
    let theirs = env.group("theirs", &carol, None).await;
    for group in [&team, &web, &api, &website, &other] {
        env.add(group, &bob, "reporter").await;
    }
    env.add(&theirs, &alice, "developer").await;
    let listed = Within::Listed([web.uid.clone(), theirs.uid.clone()].into());
    let secret = env.manager_of(&alice, listed).await;
    set_role(&env.ctx, &theirs, "alice", None).await;

    let page = ok(&env.call(Method::GET, "/_api/v1/groups", &secret, None).await);
    let names: Vec<_> = page["items"].as_array().unwrap().iter().map(|g| &g["name"]).collect();
    assert_eq!(names, ["team/web", "team/web/api"], "{page}");

    // Naming a group gives nothing its owner doesn't have there.
    for outside in [&team, &website, &other, &theirs] {
        let before = env.stored(&outside.name).await;
        let unseen = env.call(Method::GET, &uri(outside), &secret, None).await;
        refused(&unseen, StatusCode::NOT_FOUND, "not_found");
        let by_name = format!("/_api/v1/groups?name={}", outside.name);
        assert_eq!(
            ok(&env.call(Method::GET, &by_name, &secret, None).await)["items"],
            json!([])
        );
        for (method, uri, body) in Env::runs(outside, &bob, &carol) {
            let page = env.call(method, &uri, &secret, body).await;
            refused(&page, StatusCode::NOT_FOUND, "not_found");
        }
        assert_eq!(env.stored(&outside.name).await, before);
    }
    for inside in [&web, &api] {
        for (method, uri, body) in Env::runs(inside, &bob, &carol) {
            ok(&env.call(method, &uri, &secret, body).await);
        }
        assert!(env.stored(&format!("{}/infra", inside.name)).await.is_some());
    }
}

#[tokio::test]
async fn an_owner_creates_subgroups_and_only_an_admin_creates_top_level_ones() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let bob = env.user("bob", false).await;
    let root = env.user("root", true).await;
    let team = env.group("team", &alice, None).await;
    let other = env.group("other", &root, None).await;
    env.add(&team, &bob, "developer").await;
    let owner = env.manager(&alice).await;
    let developer = env.manager(&bob).await;
    let pretender = env.token(&alice, &[ApiScope::AccountWrite, ApiScope::AdminWrite]).await;
    let admin = env.token(&root, &[ApiScope::AdminWrite]).await;
    let sub = json!({ "name": "sub", "parent": team.uid.as_str(), "description": "docs" });

    refused(
        &env.call(Method::POST, "/_api/v1/groups", &developer, Some(sub.clone()))
            .await,
        StatusCode::FORBIDDEN,
        "forbidden",
    );
    refused(
        &env.call(
            Method::POST,
            "/_api/v1/groups",
            &owner,
            Some(json!({ "name": "x", "parent": other.uid.as_str() })),
        )
        .await,
        StatusCode::NOT_FOUND,
        "not_found",
    );
    let dry = ok(&env
        .call(Method::POST, "/_api/v1/groups?dry_run=true", &owner, Some(sub.clone()))
        .await);
    assert_eq!(dry["name"], "team/sub");
    assert_eq!(dry["uid"], Value::Null);
    assert!(env.stored("team/sub").await.is_none());

    let page = env
        .call(Method::POST, "/_api/v1/groups", &owner, Some(sub.clone()))
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let created = json(&page);
    assert_eq!(created["parent_uid"], team.uid.as_str());
    assert_eq!(created["description"], "docs");
    assert_eq!(
        page.location(),
        format!("/_api/v1/groups/{}", created["uid"].as_str().unwrap())
    );
    assert!(env.stored("team/sub").await.is_some());
    refused(
        &env.call(Method::POST, "/_api/v1/groups", &owner, Some(sub)).await,
        StatusCode::CONFLICT,
        "already_exists",
    );
    refused(
        &env.call(
            Method::POST,
            "/_api/v1/groups",
            &owner,
            Some(json!({ "name": "a/b", "parent": team.uid.as_str() })),
        )
        .await,
        StatusCode::BAD_REQUEST,
        "invalid_parameter",
    );

    for token in [&owner, &pretender] {
        refused(
            &env.call(Method::POST, "/_api/v1/groups", token, Some(json!({ "name": "top" })))
                .await,
            StatusCode::FORBIDDEN,
            "forbidden",
        );
    }
    let top = env
        .call(Method::POST, "/_api/v1/groups", &admin, Some(json!({ "name": "top" })))
        .await;
    assert_eq!(top.status, StatusCode::CREATED, "{}", top.body);
    assert_eq!(json(&top)["role"], "owner");
    refused(
        &env.call(
            Method::POST,
            "/_api/v1/groups?dry_run=true",
            &admin,
            Some(json!({ "name": "alice" })),
        )
        .await,
        StatusCode::CONFLICT,
        "already_exists",
    );
}

#[tokio::test]
async fn quotas_are_for_an_admin() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let root = env.user("root", true).await;
    let team = env.group("team", &alice, None).await;
    let owner = env.manager(&alice).await;
    let admin = env.token(&root, &[ApiScope::AdminWrite]).await;
    let admin_read = env.token(&root, &[ApiScope::AdminRead]).await;

    let described = ok(&env
        .call(
            Method::PATCH,
            &uri(&team),
            &owner,
            Some(json!({ "description": "the team" })),
        )
        .await);
    assert_eq!(described["description"], "the team");
    refused(
        &env.call(
            Method::PATCH,
            &uri(&team),
            &owner,
            Some(json!({ "storage_quota_bytes": 10 })),
        )
        .await,
        StatusCode::FORBIDDEN,
        "forbidden",
    );
    refused(
        &env.call(
            Method::PATCH,
            &uri(&team),
            &admin_read,
            Some(json!({ "description": "x" })),
        )
        .await,
        StatusCode::FORBIDDEN,
        "forbidden",
    );
    ok(&env
        .call(
            Method::PATCH,
            &uri(&team),
            &admin,
            Some(json!({ "storage_quota_bytes": 10 })),
        )
        .await);
    assert_eq!(env.stored("team").await.unwrap().storage_quota_bytes, Some(10));
    ok(&env
        .call(
            Method::PATCH,
            &uri(&team),
            &admin,
            Some(json!({ "storage_quota_bytes": null })),
        )
        .await);
    let stored = env.stored("team").await.unwrap();
    assert_eq!(stored.storage_quota_bytes, None);
    assert_eq!(stored.description.as_deref(), Some("the team"));

    let trail = audit::list_recent(&env.ctx.backend(), &env.ctx.cipher).await.unwrap();
    for action in ["group.set_description", "group.set_storage_quota"] {
        assert!(trail.iter().any(|e| e.action == action), "{action}: {trail:?}");
    }
}

/// The refusal is the same for a group that doesn't exist or can't be seen.
#[tokio::test]
async fn no_token_deletes_a_group() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let bob = env.user("bob", false).await;
    let root = env.user("root", true).await;
    let team = env.group("team", &alice, None).await;
    let sub = env.group("sub", &alice, Some(&team)).await;
    let every = [ApiScope::AccountWrite, ApiScope::AdminWrite];
    let tokens = [
        env.token(&root, &every).await,
        env.manager(&root).await,
        env.manager(&alice).await,
        env.token(&bob, &every).await,
    ];
    let nothing = format!("/_api/v1/groups/{}", Uid::new());
    let mut answers = std::collections::BTreeSet::new();
    for secret in &tokens {
        for uri in [uri(&sub), uri(&team), nothing.clone()] {
            for uri in [format!("{uri}?dry_run=true"), uri] {
                let page = env.call(Method::DELETE, &uri, secret, None).await;
                refused(&page, StatusCode::FORBIDDEN, "forbidden");
                let answer = json(&page);
                assert!(answer["hint"].as_str().unwrap().contains("/_groups"), "{answer}");
                answers.insert(format!("{} {}", answer["message"], answer["hint"]));
            }
        }
    }
    assert_eq!(answers.len(), 1, "{answers:?}");
    for name in ["team", "team/sub"] {
        assert!(env.stored(name).await.is_some(), "{name}");
    }
    let trail = audit::list_recent(&env.ctx.backend(), &env.ctx.cipher).await.unwrap();
    assert!(trail.is_empty(), "{trail:?}");
}

#[tokio::test]
async fn an_admin_is_told_how_many_groups_cannot_be_parsed() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.user("root", true).await;
    env.group("team", &root, None).await;
    env.group("other", &root, None).await;
    let admin = env.token(&root, &[ApiScope::AdminRead]).await;
    let listed = ok(&env.call(Method::GET, "/_api/v1/groups", &admin, None).await);
    assert_eq!(listed["unreadable"], 0, "{listed}");

    let key = ".conf/groups/other.json";
    let sealed = env
        .ctx
        .cipher
        .seal(key, b"not a group", CompressionStrategy::None)
        .unwrap();
    let backend = env.ctx.backend();
    let (_, etag) = backend.get(key).await.unwrap();
    let _ = backend.put_cas(key, sealed, etag.as_deref()).await.unwrap();
    let listed = ok(&env.call(Method::GET, "/_api/v1/groups", &admin, None).await);
    let names: Vec<&Value> = listed["items"].as_array().unwrap().iter().map(|g| &g["name"]).collect();
    assert_eq!(names, ["team"], "{listed}");
    assert_eq!(listed["unreadable"], 1, "{listed}");
}

#[tokio::test]
async fn a_group_that_cannot_be_decrypted_fails_the_whole_list() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.user("root", true).await;
    env.group("team", &root, None).await;
    env.group("other", &root, None).await;
    let admin = env.token(&root, &[ApiScope::AdminRead]).await;
    let key = ".conf/groups/other.json";
    let backend = env.ctx.backend();
    let (_, etag) = backend.get(key).await.unwrap();
    let _ = backend
        .put_cas(key, b"garbage".to_vec(), etag.as_deref())
        .await
        .unwrap();

    let page = env.call(Method::GET, "/_api/v1/groups", &admin, None).await;

    assert_eq!(page.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", page.body);
}

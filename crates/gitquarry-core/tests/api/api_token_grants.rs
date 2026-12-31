//! What a token may do, by the names of `token_permissions::CATALOGUE`, as a client
//! reads it in `whoami` and `/tokens`, sets it with a `PATCH` and finds it in the
//! OpenAPI document; and what no surface lets a token be given.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Lifetime, Selection};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Group, Permission, PersonalAccessToken};
use gitquarry_core::auth::token_permissions::{CATALOGUE, CreateIn, Level, Permissions, Subject, Within};
use gitquarry_core::storage::audit;
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::namespaces::{group_of, owned_repo, set_role};
use gitquarry_test_support::{Page, account, send, set_admin, stored_by_names, stored_holding};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

struct Env {
    ctx: Arc<AppContext>,
    alice: Uid,
    bob: Uid,
    team: Group,
    /// Bob's, that alice isn't in.
    other: Group,
    app: Uid,
}

struct Token {
    uid: Uid,
    secret: String,
}

impl Env {
    async fn new(dir: &Path) -> Env {
        let ctx = Arc::new(gitquarry_test_support::ctx(dir));
        let alice = account(&ctx, "alice", None).await.uid;
        let bob = account(&ctx, "bob", None).await.uid;
        let team = group_of(&ctx, &alice, "team", None).await;
        let other = group_of(&ctx, &bob, "hidden", None).await;
        let app = owned_repo(&ctx, "alice/app").await.uid;
        Env {
            ctx,
            alice,
            bob,
            team,
            other,
            app,
        }
    }

    async fn token(&self, grant: impl Into<ApiGrant>) -> Token {
        self.token_for(20, grant).await
    }

    /// A [`Self::token`] that can widen the others: a token can't widen one that
    /// lasts longer than itself, and with the same days each, the one made later
    /// does as soon as the clock's second changes between the two.
    async fn outliving(&self, grant: impl Into<ApiGrant>) -> Token {
        self.token_for(21, grant).await
    }

    async fn token_for(&self, days: u32, grant: impl Into<ApiGrant>) -> Token {
        let repos = BTreeMap::from([(self.app.clone(), Permission::Owner)]);
        let lifetime = Lifetime::Days(days);
        let made = pat::create_api(&self.ctx, &self.alice, "agent", repos, grant.into(), lifetime).await;
        let (token, secret) = made.unwrap().unwrap();
        Token { uid: token.uid, secret }
    }

    /// One with [`everything`], over all of alice's places and not only `app`.
    /// It lasts as long as [`Self::outliving`], for the same reason.
    async fn giver(&self) -> Token {
        let places = [&self.alice, &self.team.uid].map(|place| (place.clone(), Permission::Owner));
        let reach = Selection {
            repos: BTreeMap::from([(self.app.clone(), Permission::Owner)]),
            namespaces: BTreeMap::from(places),
        };
        let grant = Some(everything().into());
        let made = pat::create_over(&self.ctx, &self.alice, "giver", reach, grant, Lifetime::Days(21)).await;
        let (token, secret) = made.unwrap().unwrap();
        Token { uid: token.uid, secret }
    }

    async fn call(&self, method: Method, uri: &str, by: &Token, body: &Value) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let body = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        let request = Request::builder()
            .method(method)
            .uri(format!("/_api/v1{uri}"))
            .header(header::HOST, "gq.example")
            .header(header::AUTHORIZATION, format!("Bearer {}", by.secret))
            .body(Body::from(body))
            .unwrap();
        send(&app, request).await
    }

    async fn get(&self, uri: &str, by: &Token) -> Value {
        let page = self.call(Method::GET, uri, by, &Value::Null).await;
        assert_eq!(page.status, StatusCode::OK, "{uri}: {}", page.body);
        serde_json::from_str(&page.body).unwrap()
    }

    async fn patch(&self, by: &Token, token: &Token, body: &Value) -> Page {
        self.call(Method::PATCH, &format!("/tokens/{}", token.uid), by, body)
            .await
    }

    async fn patched(&self, by: &Token, token: &Token, body: &Value) -> Value {
        let page = self.patch(by, token, body).await;
        assert_eq!(page.status, StatusCode::OK, "{body}: {}", page.body);
        serde_json::from_str(&page.body).unwrap()
    }

    async fn stored(&self, token: &Token) -> PersonalAccessToken {
        access::get_pat(self.ctx.backend().as_ref(), &self.ctx.cipher, token.uid.as_str())
            .await
            .unwrap()
            .unwrap()
    }

    /// Refused with `status`, saying `why`, and nothing is written.
    async fn assert_refused(&self, by: &Token, token: &Token, body: &Value, status: StatusCode, why: &str) {
        let before = self.stored(token).await;
        let page = self.patch(by, token, body).await;
        assert_eq!(page.status, status, "{body}: {}", page.body);
        assert!(page.body.contains(why), "{body}: no {why:?} in {}", page.body);
        let after = self.stored(token).await;
        assert_eq!(
            (after.api, after.scopes, after.namespaces),
            (before.api, before.scopes, before.namespaces),
            "{body}"
        );
    }
}

/// Everything but the instance's, wherever the owner reaches.
fn everything() -> Permissions {
    let mut levels = BTreeMap::new();
    let given = CATALOGUE.iter().filter(|entry| entry.available);
    for entry in given.filter(|entry| !entry.name.starts_with("admin_")) {
        let level = levels.entry(entry.subject).or_insert(entry.level);
        *level = entry.level.max(*level);
    }
    Permissions {
        levels,
        create_in: Some(CreateIn::Own),
        packages_in: Some(Within::Own),
        groups: Some(Within::Own),
        adds_created: true,
    }
}

fn scopes(scopes: &[ApiScope]) -> ApiGrant {
    ApiGrant {
        scopes: scopes.iter().copied().collect(),
        ..ApiGrant::default()
    }
}

#[tokio::test]
async fn whoami_and_tokens_say_the_same_by_the_new_names() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let held = [
        ApiScope::RepoWrite,
        ApiScope::TrackerRead,
        ApiScope::AccountRead,
        ApiScope::RepoCreate,
    ];
    let old = env.token(scopes(&held)).await;
    stored_by_names(env.ctx.backend().as_ref(), &env.ctx.cipher, &old.uid, &held).await;
    let (git, _) = pat::create(
        &env.ctx,
        &env.alice,
        "laptop",
        BTreeMap::from([(env.app.clone(), Permission::Developer)]),
        Lifetime::Default,
    )
    .await
    .unwrap()
    .unwrap();

    let whoami = env.get("/whoami", &old).await;
    let viewed = env.get(&format!("/tokens/{}", old.uid), &old).await;
    for answer in [&whoami["token"], &viewed] {
        assert_eq!(
            answer["permissions"],
            json!({
                "contents": "write", "merge_requests": "write", "releases": "write", "fork": "write",
                "issues": "read", "profile": "read", "tokens": "read", "groups": "read", "repo": "create",
            })
        );
        assert_eq!(answer["class"], "sensitive");
        assert_eq!(answer["create_in"], "own");
        assert_eq!(answer["groups"], "own");
        assert_eq!(answer["packages_in"], Value::Null);
        assert_eq!(answer.get("scopes"), None);
    }
    assert_eq!(whoami.get("scopes"), None);
    assert_eq!(whoami["repos"]["items"][0]["repo"], "alice/app");
    // Reading a token doesn't rewrite it.
    let stored = env.stored(&old).await.api.unwrap();
    assert!(stored.permissions.is_empty() && !stored.scopes.is_empty());

    let git = env.get(&format!("/tokens/{}", git.uid), &old).await;
    assert_eq!(git["permissions"], Value::Null);
    assert_eq!(git.get("scopes"), None);
}

/// What an answer says, sent back, changes nothing; and each part can be changed
/// alone.
#[tokio::test]
async fn an_edit_sets_permissions_and_places_as_an_answer_has_them() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let giver = env.giver().await;
    let agent = env.token(scopes(&[ApiScope::RepoRead])).await;
    let (team, alice) = (&env.team.uid, &env.alice);

    let body = json!({
        "permissions": { "contents": "write", "issues": "read", "repo": "create", "groups": "write", "packages": "read" },
        "create_in": { "listed": [team] },
        "groups": { "listed": [team] },
        "packages_in": "own",
        "adds_created": true,
        "namespaces": [{ "uid": team, "ceiling": "developer" }, { "uid": alice, "ceiling": "reporter" }],
    });
    let answer = env.patched(&giver, &agent, &body).await;
    for (field, value) in body.as_object().unwrap() {
        if field != "namespaces" {
            assert_eq!(&answer[field], value, "{field}");
        }
    }
    assert_eq!(answer["namespaces"].as_array().unwrap().len(), 2);
    let whoami = env.get("/whoami", &agent).await;
    assert_eq!(whoami["token"]["permissions"], body["permissions"]);

    let mut same = body.clone();
    same["label"] = json!("again");
    let again = env.patched(&giver, &agent, &same).await;
    assert_eq!((&again["label"], &again["groups"]), (&json!("again"), &body["groups"]));

    // A field alone leaves the rest, and one left out is not taken for none.
    let answer = env.patched(&giver, &agent, &json!({ "create_in": "own" })).await;
    assert_eq!(answer["create_in"], "own");
    assert_eq!(answer["permissions"], body["permissions"]);
    assert_eq!(answer["groups"], body["groups"]);

    // A permission taken away takes its place, and adding what it makes, with it.
    let answer = env
        .patched(&giver, &agent, &json!({ "permissions": { "contents": "read" } }))
        .await;
    assert_eq!(answer["permissions"], json!({ "contents": "read" }));
    for field in ["create_in", "groups", "packages_in"] {
        assert_eq!(answer[field], Value::Null, "{field}");
    }
    assert_eq!(answer["adds_created"], false);
    let answer = env.patched(&giver, &agent, &json!({ "namespaces": [] })).await;
    assert_eq!(answer["namespaces"], json!([]));
}

#[tokio::test]
async fn an_edit_by_the_older_names_is_translated_and_warned_about() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let giver = env.giver().await;
    let held = Permissions {
        levels: BTreeMap::from([(Subject::Contents, Level::Read), (Subject::Groups, Level::Read)]),
        groups: Some(Within::Listed(BTreeSet::from([env.team.uid.clone()]))),
        ..Permissions::default()
    };
    let agent = env.token(held).await;

    let page = env
        .patch(&giver, &agent, &json!({ "scopes": ["repo:write", "account:read"] }))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let warning = page.headers[header::WARNING].to_str().unwrap();
    assert!(
        warning.starts_with("299 gitquarry \"") && warning.ends_with('"'),
        "{warning}"
    );
    assert!(warning.contains("`permissions`"), "{warning}");
    let answer: Value = serde_json::from_str(&page.body).unwrap();
    assert_eq!(answer["permissions"]["merge_requests"], "write");
    assert_eq!(answer.get("scopes"), None);
    // The names say all the groups; the token was held to one.
    assert_eq!(answer["groups"], json!({ "listed": [env.team.uid] }));
    let stored = env.stored(&agent).await.api.unwrap();
    assert!(stored.scopes.is_empty() && !stored.permissions.is_empty());

    let page = env.patch(&giver, &agent, &json!({ "label": "ci" })).await;
    assert_eq!(page.headers.get(header::WARNING), None);
}

#[tokio::test]
async fn an_edit_that_makes_no_sense_or_reaches_too_far_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let giver = env.giver().await;
    let agent = env.token(scopes(&[ApiScope::RepoRead])).await;
    let (team, other) = (&env.team.uid, &env.other.uid);
    let many: Vec<Uid> = (0..=pat::MAX_PLACES_PER_TOKEN).map(|_| Uid::new()).collect();
    let place = |uid: &str| json!({ "uid": uid, "ceiling": "reporter" });
    let groups = |places: Value| json!({ "permissions": { "contents": "read", "groups": "read" }, "groups": places });

    let packages =
        |places: Value| json!({ "permissions": { "contents": "read", "packages": "read" }, "packages_in": places });

    let bad = StatusCode::BAD_REQUEST;
    for (body, why) in [
        (json!({ "permissions": { "contents": "admin" } }), "`contents:admin`"),
        (json!({ "permissions": { "repo": "write" } }), "`repo:write`"),
        (json!({ "permissions": { "": "" } }), "no permission"),
        (json!({ "permissions": { "contents:read": "x" } }), "no permission"),
        (json!({ "permissions": {} }), "at least one permission"),
        (json!({ "permissions": null }), ""),
        (json!({ "permissions": ["contents:read"] }), ""),
        (json!({ "create_in": null }), ""),
        (json!({ "namespaces": null }), ""),
        (json!({ "scopes": ["contents:read"] }), ""),
        (
            json!({ "scopes": ["repo:read"], "permissions": { "contents": "read" } }),
            "`scopes`",
        ),
        (json!({ "scopes": ["repo:read"], "adds_created": false }), "`scopes`"),
        // Held nowhere, or somewhere without the permission.
        (
            json!({ "permissions": { "contents": "read", "groups": "read" } }),
            "at least one place",
        ),
        (
            json!({ "permissions": { "contents": "read", "packages": "read" } }),
            "at least one place",
        ),
        (json!({ "create_in": "own" }), "`repo:create`"),
        (json!({ "groups": "own" }), "`groups`"),
        (groups(json!({ "listed": [] })), "at least one place"),
        (groups(json!({ "listed": many })), "at most"),
        (groups(json!("instance")), "`own` or `listed`"),
        (groups(json!({ "listed": [team], "own": null })), ""),
        (packages(json!({ "listed": [] })), "at least one place"),
        (packages(json!({ "listed": many })), "at most"),
        (packages(json!("instance")), "`own` or `listed`"),
        (json!({ "packages_in": "own" }), "`packages`"),
        (
            json!({ "permissions": { "repo": "create" }, "create_in": "instance" }),
            "instance admin",
        ),
        (json!({ "adds_created": true }), ""),
        (
            json!({ "namespaces": [place(team.as_str()), place(team.as_str())] }),
            "twice",
        ),
        (
            json!({ "namespaces": many.iter().map(|uid| place(uid.as_str())).collect::<Vec<_>>() }),
            "at most",
        ),
    ] {
        env.assert_refused(&giver, &agent, &body, bad, why).await;
    }
    let denied = StatusCode::FORBIDDEN;
    for body in [
        groups(json!({ "listed": ["../../conf/pat"] })),
        groups(json!({ "listed": [""] })),
        packages(json!({ "listed": ["../../conf/pat"] })),
        json!({ "permissions": { "repo": "create" }, "create_in": { "listed": ["x"] } }),
        json!({ "namespaces": [place("../x")] }),
    ] {
        env.assert_refused(&giver, &agent, &body, denied, "forbidden").await;
    }
    // A group the owner isn't in, whichever way it is named, tells nothing of itself.
    let unknown = Uid::new();
    let mut packages_of = Vec::new();
    for uid in [other, &unknown, &env.bob] {
        let page = env.patch(&giver, &agent, &packages(json!({ "listed": [uid] }))).await;
        packages_of.push((page.status, page.body.replace(uid.as_str(), "")));
    }
    assert!(packages_of[0].0.is_client_error(), "{packages_of:?}");
    assert!(
        packages_of.iter().all(|answer| *answer == packages_of[0]),
        "{packages_of:?}"
    );
    for uid in [other, &unknown] {
        for body in [
            groups(json!({ "listed": [uid] })),
            json!({ "permissions": { "repo": "create" }, "create_in": { "listed": [uid] } }),
            json!({ "namespaces": [place(uid.as_str())] }),
        ] {
            let page = env.patch(&giver, &agent, &body).await;
            assert!(page.status.is_client_error(), "{body}: {}", page.body);
            let bodies = page.body.replace(uid.as_str(), "");
            assert!(!bodies.contains("hidden"), "{bodies}");
        }
    }
    assert!(env.stored(&agent).await.namespaces.is_empty());
}

#[tokio::test]
async fn a_token_gives_no_permission_or_place_it_does_not_have() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let sub = group_of(&env.ctx, &env.alice, "sub", Some(&env.team)).await;
    let mine = group_of(&env.ctx, &env.alice, "mine", None).await;
    let listed = |group: &Group| Some(Within::Listed(BTreeSet::from([group.uid.clone()])));
    let giver = Permissions {
        levels: BTreeMap::from([
            (Subject::Tokens, Level::Write),
            (Subject::Contents, Level::Write),
            (Subject::Groups, Level::Read),
        ]),
        groups: listed(&env.team),
        ..Permissions::default()
    };
    let giver = env.outliving(giver).await;
    let agent = env
        .token(Permissions {
            levels: BTreeMap::from([(Subject::Contents, Level::Read)]),
            ..Permissions::default()
        })
        .await;
    for body in [
        json!({ "permissions": { "contents": "read", "issues": "read" } }),
        json!({ "permissions": { "contents": "read", "releases": "read" } }),
        json!({ "permissions": { "contents": "read", "groups": "write" }, "groups": { "listed": [env.team.uid] } }),
        json!({ "permissions": { "contents": "read", "groups": "read" }, "groups": "own" }),
        json!({ "permissions": { "contents": "read", "groups": "read" }, "groups": { "listed": [mine.uid] } }),
        json!({ "permissions": { "contents": "read", "repo": "create" }, "create_in": "own" }),
        json!({ "namespaces": [{ "uid": env.team.uid, "ceiling": "reporter" }] }),
    ] {
        env.assert_refused(&giver, &agent, &body, StatusCode::FORBIDDEN, "reach")
            .await;
    }
    // One inside a group it has is inside what it has.
    let body = json!({ "permissions": { "contents": "read", "groups": "read" }, "groups": { "listed": [sub.uid] } });
    env.patched(&giver, &agent, &body).await;
    // And no token gives itself more.
    let more = json!({ "permissions": { "tokens": "write", "contents": "write", "issues": "write" } });
    env.assert_refused(&giver, &giver, &more, StatusCode::FORBIDDEN, "")
        .await;
}

#[tokio::test]
async fn packages_are_given_over_some_namespaces_and_shown_as_given() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let web = group_of(&env.ctx, &env.alice, "web", Some(&env.team)).await.uid;
    let (alice, team) = (&env.alice, &env.team.uid);
    let to = |places: &[&Uid]| json!({ "permissions": { "contents": "read", "packages": "write" }, "packages_in": { "listed": places } });
    let shown = |token: &Value| {
        let listed = token["packages_in"]["listed"].as_array().unwrap().clone();
        listed
            .into_iter()
            .map(|uid| uid.as_str().unwrap().to_string())
            .collect::<BTreeSet<_>>()
    };
    let named = |places: &[&Uid]| places.iter().map(|uid| uid.to_string()).collect::<BTreeSet<_>>();

    let giver = env.giver().await;
    let agent = env.token(scopes(&[ApiScope::RepoRead])).await;
    let answer = env.patched(&giver, &agent, &to(&[alice, team])).await;
    assert_eq!(shown(&answer), named(&[alice, team]));
    assert_eq!(shown(&env.get("/whoami", &agent).await["token"]), named(&[alice, team]));
    let trail = audit::list_recent(&env.ctx.backend(), &env.ctx.cipher).await.unwrap();
    let edit = trail.iter().find(|entry| entry.action == "pat.edit").unwrap();
    let detail = edit.detail.as_deref().unwrap();
    let grant = detail.split_once("grant: ").unwrap().1;
    for place in [format!("{alice}(\"alice\")"), format!("{team}(\"team\")")] {
        assert!(grant.contains(&place), "no {place} in {grant}");
    }

    // It narrows itself, and never back.
    assert_eq!(shown(&env.patched(&agent, &agent, &to(&[team])).await), named(&[team]));
    for wider in [
        to(&[alice, team]),
        json!({ "permissions": { "contents": "read", "packages": "write" }, "packages_in": "own" }),
    ] {
        env.assert_refused(&agent, &agent, &wider, StatusCode::FORBIDDEN, "")
            .await;
    }

    // One token edits another only when it reaches all the packages that one does.
    let holder = async |places: &[&Uid]| {
        env.token(Permissions {
            levels: BTreeMap::from([
                (Subject::Tokens, Level::Write),
                (Subject::Contents, Level::Write),
                (Subject::Packages, Level::Write),
            ]),
            packages_in: Some(Within::Listed(places.iter().map(|uid| (*uid).clone()).collect())),
            ..Permissions::default()
        })
        .await
    };
    env.patched(&giver, &agent, &to(&[&web])).await;
    let (of_team, of_alice) = (holder(&[team]).await, holder(&[alice]).await);
    let label = json!({ "label": "renamed" });
    env.assert_refused(&of_alice, &agent, &label, StatusCode::FORBIDDEN, "")
        .await;
    env.patched(&of_team, &agent, &label).await;
    env.assert_refused(&of_team, &agent, &to(&[team, alice]), StatusCode::FORBIDDEN, "reach")
        .await;
    env.patched(&of_team, &agent, &to(&[team])).await;

    // A token of before this could be said reaches all it did, until it is held to some.
    let inherited = env.token(scopes(&[ApiScope::RepoRead, ApiScope::PackagesWrite])).await;
    let token = &env.get("/whoami", &inherited).await["token"];
    assert_eq!(token["packages_in"], "own");
    env.assert_refused(&of_team, &inherited, &label, StatusCode::FORBIDDEN, "")
        .await;
    env.patched(&inherited, &inherited, &to(&[team])).await;
}

/// `auth_token_owner` has the same of every other way to make or edit a token.
#[tokio::test]
async fn no_edit_gives_what_the_owner_may_not_or_a_ceiling_that_opens_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    set_admin(&env.ctx, "alice", true).await;
    let holds = [ApiScope::AccountWrite, ApiScope::AdminWrite, ApiScope::RepoRead];
    let giver = env.outliving(scopes(&holds)).await;
    let agent = env.token(scopes(&[ApiScope::RepoRead])).await;
    set_admin(&env.ctx, "alice", false).await;

    let admin = json!({ "permissions": { "contents": "read", "admin_users": "read" } });
    for body in [&admin, &json!({ "scopes": ["repo:read", "admin:read"] })] {
        let why = "only the token of an instance admin";
        env.assert_refused(&giver, &agent, body, StatusCode::BAD_REQUEST, why)
            .await;
    }
    let guest = json!({ "repos": [{ "repo_uid": env.app, "ceiling": "guest" }] });
    env.assert_refused(&giver, &agent, &guest, StatusCode::BAD_REQUEST, "reporter at least")
        .await;

    set_admin(&env.ctx, "alice", true).await;
    let answer = env.patched(&giver, &agent, &admin).await;
    assert_eq!(answer["class"], "administration");
}

#[tokio::test]
async fn a_permission_no_request_uses_is_kept_where_stored_and_never_given() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let bad = StatusCode::BAD_REQUEST;
    let giver = env.giver().await;
    let plain = env.token(scopes(&[ApiScope::RepoRead])).await;
    for entry in CATALOGUE.iter().filter(|entry| !entry.available) {
        let (resource, level) = entry.name.split_once(':').unwrap();
        let body = json!({ "permissions": { "contents": "read", resource: level } });
        env.assert_refused(&giver, &plain, &body, bad, &format!("`{}` yet", entry.name))
            .await;
        let grant = ApiGrant::from(Permissions {
            levels: BTreeMap::from([(entry.subject, entry.level)]),
            ..Permissions::default()
        });
        let repos = BTreeMap::from([(env.app.clone(), Permission::Owner)]);
        let made = pat::create_api(&env.ctx, &env.alice, "no", repos, grant, Lifetime::Days(20)).await;
        let refused = made.unwrap_err().downcast::<pat::GrantError>().unwrap();
        assert_eq!(refused, pat::GrantError::Unavailable(entry.name));
    }

    // Stored before: the one that edits holds more of it, and still passes none on.
    let (backend, cipher) = (env.ctx.backend(), &env.ctx.cipher);
    let held = env.token(scopes(&[ApiScope::RepoRead])).await;
    for (token, level) in [(&giver, Level::Write), (&held, Level::Read)] {
        stored_holding(backend.as_ref(), cipher, &token.uid, &[(Subject::Members, level)]).await;
    }
    let kept = |members: &str| json!({ "contents": "read", "issues": "read", "members": members });
    let answer = env
        .patched(&giver, &held, &json!({ "permissions": kept("read"), "label": "ci" }))
        .await;
    assert_eq!(answer["permissions"], kept("read"));
    let answer = env.patched(&giver, &held, &json!({ "namespaces": [] })).await;
    assert_eq!(answer["permissions"], kept("read"));
    let upgrade = json!({ "permissions": kept("write") });
    env.assert_refused(&giver, &held, &upgrade, bad, "`members:write` yet")
        .await;
    env.assert_refused(
        &giver,
        &plain,
        &json!({ "permissions": kept("read") }),
        bad,
        "`members:read` yet",
    )
    .await;

    let without = json!({ "permissions": { "contents": "read" } });
    assert_eq!(
        env.patched(&giver, &held, &without).await["permissions"],
        without["permissions"]
    );
    env.assert_refused(
        &giver,
        &held,
        &json!({ "permissions": kept("read") }),
        bad,
        "`members:read` yet",
    )
    .await;
}

#[test]
fn no_older_name_stands_for_a_permission_no_request_uses() {
    let every = Permissions::from(ApiScope::ALL.into_iter().collect::<BTreeSet<_>>());
    for entry in CATALOGUE.iter().filter(|entry| !entry.available) {
        assert!(!every.levels.contains_key(&entry.subject), "{}", entry.name);
    }
}

/// What a handler or the package routes, which are not under `/_api/v1`, ask for
/// by themselves, so that no operation of the document names it.
const ASKED_OUTSIDE_THE_TABLE: [&str; 8] = [
    "admin_users:read",
    "admin_groups:read",
    "admin_groups:write",
    "admin_tokens:read",
    "admin_tokens:write",
    "confidential_issues:read",
    "confidential_issues:write",
    "packages:read",
];

/// A route that asks for a new permission has to make it available, and one made
/// available has to be asked for.
#[tokio::test]
async fn a_permission_is_available_when_and_only_when_a_request_asks_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let any = env.token(scopes(&[ApiScope::RepoRead])).await;
    let document = env.get("/openapi.json", &any).await;
    let items = document["paths"].as_object().unwrap().values();
    let operations = items.flat_map(|item| item.as_object().unwrap().values());
    let named: BTreeSet<&str> = operations
        .filter_map(|operation| operation["x-gitquarry-scope"].as_str())
        .collect();
    for name in ASKED_OUTSIDE_THE_TABLE {
        assert!(!named.contains(name), "{name} is in the document, take it off the list");
    }
    let resources = &document["components"]["schemas"]["TokenPermissions"]["properties"];
    for entry in CATALOGUE {
        let asked = named.contains(entry.name) || ASKED_OUTSIDE_THE_TABLE.contains(&entry.name);
        assert_eq!(entry.available, asked, "{}", entry.name);
        let (resource, level) = entry.name.split_once(':').unwrap();
        let mut levels = resources[resource]["oneOf"].as_array().unwrap().iter();
        let described = levels.find(|described| described["const"] == level).unwrap();
        assert_eq!(described["x-gitquarry-available"], entry.available, "{}", entry.name);
    }
}

/// The permission each operation of the document says it needs is one the server
/// asks for: a token with every other is let in nowhere.
#[tokio::test]
async fn every_operation_asks_for_the_permission_its_description_names() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    // Somebody a token may take out of the group, which no token does to an owner.
    set_role(&env.ctx, &env.team, "bob", Some("developer")).await;
    let all = env.token(everything()).await;
    let document = env.get("/openapi.json", &all).await;
    let names: BTreeSet<&str> = CATALOGUE.iter().map(|entry| entry.name).collect();
    let mut without = BTreeMap::new();
    let mut asked = BTreeSet::new();
    let mut wrong = Vec::new();

    for (template, item) in document["paths"].as_object().unwrap() {
        for (method, operation) in item.as_object().unwrap() {
            let Some(needed) = operation["x-gitquarry-scope"].as_str() else {
                assert_eq!(operation["security"], json!([{ "bearer": [] }]), "{template}");
                continue;
            };
            assert!(names.contains(needed), "{template}: {needed}");
            assert_eq!(operation["security"], json!([{ "bearer": [needed] }]), "{template}");
            // Alice is no admin, so nobody without the permission is told apart.
            if needed.starts_with("admin_") {
                continue;
            }
            asked.insert(needed.to_string());
            if !without.contains_key(needed) {
                let subject = CATALOGUE.iter().find(|entry| entry.name == needed).unwrap().subject;
                let mut held = everything();
                held.levels.remove(&subject);
                // Whoever runs a repo sees it, whatever else they hold.
                if subject == Subject::Contents {
                    held.levels.remove(&Subject::Settings);
                }
                match subject {
                    Subject::RepoCreate => held.create_in = None,
                    Subject::Groups => held.groups = None,
                    Subject::Packages => held.packages_in = None,
                    _ => {}
                }
                without.insert(needed.to_string(), env.token(held).await);
            }
            // Of the owner, whom these routes let read themselves, and of a member.
            let user = if template.contains("/members/") {
                &env.bob
            } else {
                &env.alice
            };
            let path = template
                .strip_prefix("/_api/v1")
                .unwrap()
                .replace("{uid}", env.app.as_str())
                .replace("{user_uid}", user.as_str())
                .replace("{group_uid}", env.team.uid.as_str())
                .replace("{token_uid}", all.uid.as_str())
                .replace("{number}", "1")
                .replace("{namespace}", "alice")
                .replace("{format}", "npm");
            let path: String = path
                .split('/')
                .map(|segment| if segment.starts_with('{') { "1" } else { segment })
                .collect::<Vec<_>>()
                .join("/");
            let query = match (method.as_str(), path.as_str()) {
                ("get", "/search") => "?type=commits&q=x",
                ("get", "/users") => "?username=alice",
                ("get", _) if path.ends_with("/search") => "?q=x",
                ("get", _) if path.ends_with("/blob") => "?path=x",
                ("get", _) if path.ends_with("/diff") => "?base=x",
                ("get", _) => "",
                _ => "?dry_run=true",
            };
            let method = Method::from_bytes(method.to_uppercase().as_bytes()).unwrap();
            let page = env
                .call(
                    method.clone(),
                    &format!("{path}{query}"),
                    &without[needed],
                    &Value::Null,
                )
                .await;
            // The one that lists what the token may read, which is nothing then.
            let empty = path == "/repos" && page.body.contains("\"items\":[]");
            if !empty && !matches!(page.status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND) {
                wrong.push(format!(
                    "{method} {path} without {needed}: {} {}",
                    page.status, page.body
                ));
            }
            let page = env
                .call(method.clone(), &format!("{path}{query}"), &all, &Value::Null)
                .await;
            if page.status == StatusCode::FORBIDDEN {
                wrong.push(format!("{method} {path} with every permission: {}", page.body));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(asked.len() > 12, "{asked:?}");
}

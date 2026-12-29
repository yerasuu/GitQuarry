//! `/_groups`: shared namespaces and their members, driven through
//! `router()` with real sessions for an admin (`carol`), a group owner
//! (`alice`) and a plain member (`bob`).

use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::{Permission, Team};
use gitquarry_core::auth::username_lookups::MISSES_PER_MINUTE;
use gitquarry_core::crypto::CompressionStrategy;
use std::collections::{BTreeMap, BTreeSet};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain;
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{PASSWORD, Session, ctx, send, user};
use std::sync::Arc;

/// The page at `uri` for `session`, which has to render.
async fn page(app: &axum::Router, uri: &str, session: &Session) -> String {
    let page = session.get(app, uri).await;
    assert_eq!(page.status, StatusCode::OK, "GET {uri}");
    page.body
}

async fn setup(root: &std::path::Path) -> (Arc<AppContext>, axum::Router) {
    let ctx = ctx(root);
    user(&ctx, "carol", true).await;
    user(&ctx, "alice", false).await;
    user(&ctx, "bob", false).await;
    let ctx = Arc::new(ctx);
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    (ctx, app)
}

async fn uid_of(ctx: &AppContext, username: &str) -> gitquarry_core::storage::uid::Uid {
    access::get_user(ctx.backend().as_ref(), &ctx.cipher, username)
        .await
        .unwrap()
        .0
        .unwrap()
        .uid
}

/// `segment` under `parent` (a full group path), created by `creator`, who
/// becomes its first `Owner`.
async fn new_group(ctx: &AppContext, segment: &str, parent: Option<&str>, creator: &str) {
    let parent = match parent {
        Some(name) => Some(
            access::get_group(ctx.backend().as_ref(), &ctx.cipher, name)
                .await
                .unwrap()
                .0
                .unwrap(),
        ),
        None => None,
    };
    let creator = uid_of(ctx, creator).await;
    let _ = domain::group::create(ctx, segment, None, creator, parent.as_ref(), gitquarry_i18n::Locale::En)
        .await
        .unwrap()
        .unwrap();
}

async fn add_member(ctx: &AppContext, group: &str, username: &str, perm: &str) {
    let (group, etag) = access::get_group(ctx.backend().as_ref(), &ctx.cipher, group)
        .await
        .unwrap();
    let mut group = group.unwrap();
    domain::group::set_member(ctx, &mut group, username, perm, gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    let _ = access::put_group(ctx.backend().as_ref(), &ctx.cipher, &group, etag.as_deref())
        .await
        .unwrap();
}

/// `acme`, created by the admin, with alice as `Owner` and bob as `Developer`.
async fn acme(ctx: &AppContext) {
    new_group(ctx, "acme", None, "carol").await;
    add_member(ctx, "acme", "alice", "owner").await;
    add_member(ctx, "acme", "bob", "developer").await;
}

#[tokio::test]
async fn the_page_needs_a_session() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app) = setup(dir.path()).await;
    let response = Session::get_as(&app, "/_groups", None).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert_eq!(response.location(), "/_login?return_to=/_groups");
}

#[tokio::test]
async fn groups_page_echoes_the_search_query_in_the_input() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app) = setup(dir.path()).await;
    let carol = Session::login(&app, "carol").await;
    let html = page(&app, "/_groups?q=acme", &carol).await;
    assert!(html.contains(r#"input name="q" value="acme""#), "{html}");
}

/// Creating or deleting a whole group reserves or frees a namespace, which
/// stays an operator decision even for the group's own `Owner`.
#[tokio::test]
async fn only_an_admin_gets_or_may_use_delete_group() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app) = setup(dir.path()).await;
    acme(&ctx).await;

    let carol = Session::login(&app, "carol").await;
    let html = page(&app, "/_groups", &carol).await;
    assert!(html.contains(r#"value="delete_group""#), "{html}");

    let alice = Session::login(&app, "alice").await;
    let html = page(&app, "/_groups", &alice).await;
    assert!(!html.contains(r#"value="delete_group""#), "{html}");
    let response = alice
        .post(&app, "/_groups", &[("group_action", "delete_group"), ("name", "acme")])
        .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert!(
        access::get_group(ctx.backend().as_ref(), &ctx.cipher, "acme")
            .await
            .unwrap()
            .0
            .is_some()
    );
}

/// A member's tier is shown to everyone in the group, but only a viewer who
/// may manage it gets the forms that change it — and the POST refuses the
/// same viewer the page withheld them from.
#[tokio::test]
async fn member_forms_only_reach_a_manager() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app) = setup(dir.path()).await;
    acme(&ctx).await;

    let alice = Session::login(&app, "alice").await;
    let html = page(&app, "/_groups", &alice).await;
    assert!(html.contains(r#"value="set_member""#), "{html}");
    assert!(html.contains(r#"value="remove_member""#), "{html}");

    let bob = Session::login(&app, "bob").await;
    let html = page(&app, "/_groups", &bob).await;
    assert!(html.contains("<td>bob</td>"), "{html}");
    assert!(!html.contains(r#"value="set_member""#), "{html}");
    assert!(!html.contains(r#"value="remove_member""#), "{html}");

    let fields = [
        ("group_action", "set_member"),
        ("name", "acme"),
        ("username", "bob"),
        ("perm", "owner"),
    ];
    let response = bob.post(&app, "/_groups", &fields).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    let (group, _etag) = access::get_group(ctx.backend().as_ref(), &ctx.cipher, "acme")
        .await
        .unwrap();
    assert_eq!(
        group.unwrap().role_of(&uid_of(&ctx, "bob").await),
        Some(Permission::Developer)
    );
}

/// The legacy fields still grant access until the `group-members` data
/// migration runs, and a team scoped to only some repos can't be shown as a
/// group-wide role — so the page has to say so rather than render a member
/// table that looks complete but isn't.
#[tokio::test]
async fn groups_page_warns_while_legacy_teams_remain() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app) = setup(dir.path()).await;
    acme(&ctx).await;
    let alice = Session::login(&app, "alice").await;

    let html = page(&app, "/_groups", &alice).await;
    assert!(!html.contains("gitquarry migrate"), "{html}");

    let (group, etag) = access::get_group(ctx.backend().as_ref(), &ctx.cipher, "acme")
        .await
        .unwrap();
    let mut group = group.unwrap();
    group.legacy_teams = vec![Team {
        name: "frontend".to_string(),
        members: BTreeSet::from([uid_of(&ctx, "alice").await]),
        permission: Permission::Developer,
        repos: Some(BTreeSet::from([gitquarry_core::storage::uid::Uid::from(
            "acme/web".to_string(),
        )])),
    }];
    let _ = access::put_group(ctx.backend().as_ref(), &ctx.cipher, &group, etag.as_deref())
        .await
        .unwrap();
    let html = page(&app, "/_groups", &alice).await;
    assert!(html.contains("gitquarry migrate"), "{html}");
}

/// Regression: every form on a group card targets the same `#groups-list`,
/// and an async submit gets exactly that fragment back. Losing any one of
/// them quietly brings back the browser's "confirm resubmission" dialog on
/// F5 for that specific action.
#[tokio::test]
async fn every_group_form_targets_groups_list() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app) = setup(dir.path()).await;
    new_group(&ctx, "acme", None, "carol").await;
    let carol = Session::login(&app, "carol").await;

    let fields = [
        ("csrf", carol.csrf.as_str()),
        ("group_action", "set_description"),
        ("name", "acme"),
        ("description", "the acme group"),
    ];
    // As `style/app.js` sends a `data-async` submit, which gets back just
    // the fragment its target names.
    let request = Request::post("/_groups")
        .header(header::COOKIE, &carol.cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header("x-gq-async", "1")
        .body(Body::from(
            form_urlencoded::Serializer::new(String::new())
                .extend_pairs(fields)
                .finish(),
        ))
        .unwrap();
    let response = send(&app, request).await;
    assert_eq!(response.status, StatusCode::OK);
    let fragment = response.body;
    assert!(fragment.starts_with(r#"<div id="groups-list">"#), "{fragment}");
    assert!(fragment.contains(r#"value="the acme group""#), "{fragment}");
    // set_description, set_storage_quota, set_member (row), remove_member
    // (row), set_member (add), delete_group.
    assert_eq!(
        fragment
            .matches(r##"data-async data-async-target="#groups-list""##)
            .count(),
        6,
        "{fragment}"
    );
}

/// Membership is inherited downward, so a subgroup reached only through a
/// parent's membership — no member entry of its own — is listed too.
#[tokio::test]
async fn a_member_sees_subgroups_of_their_group() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app) = setup(dir.path()).await;
    acme(&ctx).await;
    new_group(&ctx, "team", Some("acme"), "carol").await;
    new_group(&ctx, "widgets", None, "carol").await;

    let bob = Session::login(&app, "bob").await;
    let html = page(&app, "/_groups", &bob).await;
    assert!(html.contains("<h4>acme</h4>"), "{html}");
    assert!(html.contains("<h4>acme/team</h4>"), "{html}");
    assert!(!html.contains("widgets"), "{html}");
}

/// The bar for "may create here" is `Owner` in the group *or* in any group
/// above it — the same chain the POST enforces, so the picker can't offer
/// less (a missing option) or more (an option every submit rejects) than
/// the server accepts. Only an admin may claim a brand-new top-level
/// namespace.
#[tokio::test]
async fn the_create_form_offers_a_parent_only_where_the_viewer_may_create() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app) = setup(dir.path()).await;
    acme(&ctx).await;
    new_group(&ctx, "team", Some("acme"), "carol").await;
    // A sibling whose name merely starts with the same letters, which a
    // plain `starts_with` would wrongly treat as under `acme`. Alice is only
    // a `Developer` there, so it's on her page but not in her picker.
    new_group(&ctx, "acmeworks", None, "carol").await;
    add_member(&ctx, "acmeworks", "alice", "developer").await;
    new_group(&ctx, "widgets", None, "carol").await;

    let alice = Session::login(&app, "alice").await;
    let html = page(&app, "/_groups", &alice).await;
    assert!(html.contains(r#"value="add_group""#), "{html}");
    assert!(html.contains(r#"<option value="acme">"#), "{html}");
    assert!(html.contains(r#"<option value="acme/team">"#), "{html}");
    assert!(html.contains("<h4>acmeworks</h4>"), "{html}");
    assert!(!html.contains(r#"<option value="acmeworks">"#), "{html}");
    assert!(!html.contains(r#"<option value="">"#), "{html}");
    let response = alice
        .post(&app, "/_groups", &[("group_action", "add_group"), ("name", "rogue")])
        .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    let response = alice
        .post(
            &app,
            "/_groups",
            &[("group_action", "add_group"), ("parent", "acmeworks"), ("name", "x")],
        )
        .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    let response = alice
        .post(
            &app,
            "/_groups",
            &[("group_action", "add_group"), ("parent", "acme"), ("name", "ops")],
        )
        .await;
    assert_eq!(response.status, StatusCode::OK);
    assert!(
        access::get_group(ctx.backend().as_ref(), &ctx.cipher, "acme/ops")
            .await
            .unwrap()
            .0
            .is_some()
    );

    // `Developer` manages nothing, so there's nowhere to create.
    let bob = Session::login(&app, "bob").await;
    let html = page(&app, "/_groups", &bob).await;
    assert!(!html.contains(r#"value="add_group""#), "{html}");

    let carol = Session::login(&app, "carol").await;
    let html = page(&app, "/_groups", &carol).await;
    for option in ["", "acme", "acme/ops", "acme/team", "acmeworks", "widgets"] {
        assert!(
            html.contains(&format!(r#"<option value="{option}">"#)),
            "{option}: {html}"
        );
    }
}

#[tokio::test]
async fn a_groups_post_without_the_session_csrf_token_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app) = setup(dir.path()).await;
    let carol = Session::login(&app, "carol").await;

    let fields = [("csrf", "forged"), ("group_action", "add_group"), ("name", "acme")];
    let request = Request::post("/_groups")
        .header(header::COOKIE, &carol.cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(
            form_urlencoded::Serializer::new(String::new())
                .extend_pairs(fields)
                .finish(),
        ))
        .unwrap();
    let response = send(&app, request).await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert!(
        access::get_group(ctx.backend().as_ref(), &ctx.cipher, "acme")
            .await
            .unwrap()
            .0
            .is_none()
    );
}

/// The limit a group owner meets when naming accounts that don't exist, over
/// a burst sent at once: none of it may get past the count (CWE-204).
#[tokio::test]
async fn a_group_owner_cannot_enumerate_accounts_through_the_member_form() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app) = setup(dir.path()).await;
    acme(&ctx).await;
    user(&ctx, "dave", false).await;
    let alice = Session::login(&app, "alice").await;
    let add = async |name: String| {
        let fields = [
            ("group_action", "set_member"),
            ("name", "acme"),
            ("username", name.as_str()),
            ("perm", "reporter"),
        ];
        alice.post(&app, "/_groups", &fields).await.body
    };
    let burst = futures::future::join_all((0..3 * MISSES_PER_MINUTE).map(|i| add(format!("ghost{i}")))).await;
    let answered = burst.iter().filter(|html| !html.contains("too many usernames")).count();
    assert_eq!(answered, MISSES_PER_MINUTE as usize);

    let refused = add("dave".to_string()).await;
    assert!(refused.contains("too many usernames"), "{refused}");
    let group = access::get_group(ctx.backend().as_ref(), &ctx.cipher, "acme")
        .await
        .unwrap()
        .0
        .unwrap();
    assert!(!group.members.contains_key(&uid_of(&ctx, "dave").await));
}

/// The rules of the API, which both forms went past.
#[tokio::test]
async fn a_description_the_api_refuses_is_refused_here_too() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app) = setup(dir.path()).await;
    acme(&ctx).await;
    let carol = Session::login(&app, "carol").await;
    let long = "x".repeat(1025);
    for (description, why) in [("one\u{7}two", "control characters"), (&long, "too long")] {
        for (action, name) in [("set_description", "acme"), ("add_group", "described")] {
            let fields = [("group_action", action), ("name", name), ("description", description)];
            let page = carol.post(&app, "/_groups", &fields).await;
            assert!(page.body.contains(why), "{action}: {}", page.body);
        }
    }
    let stored = async |name: &str| {
        access::get_group(ctx.backend().as_ref(), &ctx.cipher, name)
            .await
            .unwrap()
            .0
    };
    assert_eq!(stored("acme").await.unwrap().description, None);
    assert!(stored("described").await.is_none());

    let fields = [
        ("group_action", "set_description"),
        ("name", "acme"),
        ("description", " Tools \n"),
    ];
    carol.post(&app, "/_groups", &fields).await;
    assert_eq!(stored("acme").await.unwrap().description.as_deref(), Some("Tools"));
}

async fn overwrite(ctx: &AppContext, key: &str, bytes: Vec<u8>) {
    let (_, etag) = ctx.backend.get(key).await.unwrap();
    assert!(etag.is_some(), "no {key}");
    let _ = ctx.backend.put_cas(key, bytes, etag.as_deref()).await.unwrap();
}

/// Overwrites a stored record with something that decrypts but isn't one.
async fn damage(ctx: &AppContext, key: &str) {
    let sealed = ctx
        .cipher
        .seal(key, b"not a record", CompressionStrategy::None)
        .unwrap();
    overwrite(ctx, key, sealed).await;
}

#[tokio::test]
async fn the_groups_page_says_how_many_records_cannot_be_parsed() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app) = setup(dir.path()).await;
    acme(&ctx).await;
    new_group(&ctx, "tools", None, "carol").await;
    let carol = Session::login(&app, "carol").await;
    let html = page(&app, "/_groups", &carol).await;
    assert!(!html.contains("can't be read"), "{html}");

    damage(&ctx, ".conf/groups/tools.json").await;
    let html = page(&app, "/_groups", &carol).await;
    assert!(
        html.contains("a group is missing from this page: 1 can't be read"),
        "{html}"
    );
    assert!(html.contains("acme"), "{html}");

    damage(&ctx, ".conf/users/bob.json").await;
    let html = page(&app, "/_groups", &carol).await;
    assert!(
        html.contains("or shown as deleted: 1 can't be read"),
        "bob would pass for a deleted account: {html}"
    );
}

#[tokio::test]
async fn a_record_that_cannot_be_decrypted_fails_the_groups_page() {
    for key in [".conf/groups/tools.json", ".conf/users/bob.json"] {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, app) = setup(dir.path()).await;
        acme(&ctx).await;
        new_group(&ctx, "tools", None, "carol").await;
        let carol = Session::login(&app, "carol").await;

        overwrite(&ctx, key, b"garbage".to_vec()).await;
        let page = carol.get(&app, "/_groups").await;

        assert_eq!(page.status, StatusCode::INTERNAL_SERVER_ERROR, "{key}");
    }
}

/// The entry `username` leaves in `acme` once their account is deleted.
async fn left_by_a_deleted(ctx: &AppContext, username: &str) -> String {
    let uid = uid_of(ctx, username).await;
    domain::user::delete(ctx, username).await.unwrap();
    assert!(acme_members(ctx).await.contains_key(&uid), "{username}");
    uid.to_string()
}

async fn acme_members(ctx: &AppContext) -> BTreeMap<gitquarry_core::storage::uid::Uid, Permission> {
    access::get_group(ctx.backend().as_ref(), &ctx.cipher, "acme")
        .await
        .unwrap()
        .0
        .unwrap()
        .members
}

/// Whatever the role: above developer, no other form takes it away.
#[tokio::test]
async fn an_owner_removes_what_a_deleted_user_left_only_once_confirmed() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app) = setup(dir.path()).await;
    acme(&ctx).await;
    for (name, role) in [("dora", "maintainer"), ("erin", "owner")] {
        user(&ctx, name, false).await;
        add_member(&ctx, "acme", name, role).await;
    }
    let left = [
        left_by_a_deleted(&ctx, "dora").await,
        left_by_a_deleted(&ctx, "erin").await,
    ];
    let alice = Session::login(&app, "alice").await;
    let bob = Session::login(&app, "bob").await;

    for uid in &left {
        let field = format!(r#"name="member_uid" value="{uid}""#);
        let html = page(&app, "/_groups", &alice).await;
        let (_, form) = html.split_once(&field).unwrap_or_else(|| panic!("no {uid} in {html}"));
        let form = form.split("</form>").next().unwrap();
        assert!(form.contains(r#"name="reauth""#), "{form}");
        assert!(!page(&app, "/_groups", &bob).await.contains(&field));

        let before = acme_members(&ctx).await;
        let remove = [
            ("group_action", "remove_member"),
            ("name", "acme"),
            ("member_uid", uid.as_str()),
        ];
        let forbidden = bob
            .post(&app, "/_groups", &[&remove[..], &[("reauth", PASSWORD)]].concat())
            .await;
        assert_eq!(forbidden.status, StatusCode::FORBIDDEN);
        for attempt in ["", "not the password"] {
            let refused = alice
                .post(&app, "/_groups", &[&remove[..], &[("reauth", attempt)]].concat())
                .await;
            assert!(refused.body.contains("flash-err"), "{}", refused.body);
            assert_eq!(acme_members(&ctx).await, before);
        }
        alice
            .post(&app, "/_groups", &[&remove[..], &[("reauth", PASSWORD)]].concat())
            .await;
        let after = acme_members(&ctx).await;
        assert!(after.keys().all(|member| member.as_str() != uid), "{after:?}");
        assert_eq!(after.len(), before.len() - 1);
    }

    let audited: Vec<_> = gitquarry_core::storage::audit::list_recent(&ctx.backend(), &ctx.cipher)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.action == "group.remove_member")
        .filter_map(|e| e.detail)
        .collect();
    assert_eq!(audited, [left[1].clone(), left[0].clone()]);
}

/// Their role is still theirs, though the page can't name them.
#[tokio::test]
async fn a_member_who_cannot_be_read_is_not_offered_as_a_deleted_one() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app) = setup(dir.path()).await;
    acme(&ctx).await;
    let alice = Session::login(&app, "alice").await;
    damage(&ctx, ".conf/users/bob.json").await;
    let html = page(&app, "/_groups", &alice).await;
    assert!(html.contains("(deleted user)"), "{html}");
    assert!(!html.contains(r#"name="member_uid""#), "{html}");
}

/// Carol removes bob from [`acme`], and `other` happens right before the first
/// `call` on the key `at` gives for bob's uid and the group's. Whatever the
/// removal comes to, it leaves bob a member, who has to be shown the group.
async fn removed_meanwhile<F: Future<Output = ()> + Send + 'static>(
    call: Before,
    at: fn(&str, &str) -> String,
    other: fn(AppContext) -> F,
) {
    let dir = tempfile::tempdir().unwrap();
    let seeded = ctx(dir.path());
    for (name, is_admin) in [("carol", true), ("alice", false), ("bob", false)] {
        user(&seeded, name, is_admin).await;
    }
    acme(&seeded).await;
    let bob = uid_of(&seeded, "bob").await;
    let (group, _etag) = access::get_group(seeded.backend.as_ref(), &seeded.cipher, "acme")
        .await
        .unwrap();
    let key = at(bob.as_str(), group.unwrap().uid.as_str());
    let elsewhere = AppContext {
        backend: Arc::clone(&seeded.backend),
        cipher: Arc::clone(&seeded.cipher),
        ..ctx(&dir.path().join("elsewhere"))
    };
    let racing = Arc::new(Interrupted::new(
        Arc::clone(&seeded.backend),
        call,
        key,
        other(elsewhere),
    ));
    let ctx = Arc::new(AppContext {
        backend: Arc::clone(&racing) as Arc<dyn Backend>,
        ..seeded
    });
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let carol = Session::login(&app, "carol").await;
    let fields = [
        ("group_action", "remove_member"),
        ("name", "acme"),
        ("member_uid", bob.as_str()),
        ("reauth", PASSWORD),
    ];

    carol.post(&app, "/_groups", &fields).await;

    assert!(racing.happened().await);
    let (group, _etag) = access::get_group(ctx.latest_backend().as_ref(), &ctx.cipher, "acme")
        .await
        .unwrap();
    assert!(group.unwrap().role_of(&bob).is_some());
    let shown = access::list_groups_for_user(ctx.backend.as_ref(), &ctx.cipher, &bob)
        .await
        .unwrap();
    assert_eq!(shown.len(), 1, "bob is a member and isn't shown the group");
}

#[tokio::test]
async fn a_removal_that_loses_to_another_change_leaves_the_member_their_group() {
    let group = |_: &str, _: &str| ".conf/groups/acme.json".to_string();
    removed_meanwhile(Before::Put, group, |ctx| async move {
        let (acme, etag) = access::get_group(ctx.backend.as_ref(), &ctx.cipher, "acme")
            .await
            .unwrap();
        let mut acme = acme.unwrap();
        domain::group::set_description(&mut acme, Some("described meanwhile".to_string()));
        let put = access::put_group(ctx.backend.as_ref(), &ctx.cipher, &acme, etag.as_deref()).await;
        assert_eq!(put.unwrap(), Cas::Ok);
    })
    .await;
}

#[tokio::test]
async fn a_member_added_back_while_they_are_removed_is_shown_the_group() {
    let entry = |user: &str, group: &str| format!(".conf/index/user-group/{user}/{group}.json");
    removed_meanwhile(Before::Delete, entry, |ctx| async move {
        add_member(&ctx, "acme", "bob", "reporter").await;
    })
    .await;
}

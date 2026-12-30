//! What `/_api/v1` answers about a repo or a group that a token can't see, and what it
//! reads to do so, against the same for one that doesn't exist.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Lifetime, Selection};
use gitquarry_core::auth::entities::Permission::{Developer, Reporter};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Group, Permission};
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::counted::{Counted, damage};
use gitquarry_test_support::namespaces::{group_of, lose_group, move_repo, owned_repo, set_role};
use gitquarry_test_support::{account, send};
use s3db::Entity;
use std::sync::Arc;

/// Whoever `username` is, with a token that reads over `repos` and `places`.
async fn token(ctx: &AppContext, owner: &Uid, repos: &[(&Uid, Permission)], places: &[(&Uid, Permission)]) -> String {
    let ceilings = |of: &[(&Uid, Permission)]| of.iter().map(|(uid, ceiling)| ((*uid).clone(), *ceiling)).collect();
    let selection = Selection {
        repos: ceilings(repos),
        namespaces: ceilings(places),
    };
    let grant = ApiGrant {
        scopes: [ApiScope::RepoRead, ApiScope::AccountRead].into(),
        ..ApiGrant::default()
    };
    let made = pat::create_over(ctx, owner, "agent", selection, Some(grant), Lifetime::Default).await;
    made.unwrap().unwrap().1
}

type Answer = (StatusCode, String, (usize, usize));

/// The answers to asking twice for `uri`, the first time with nothing cached and the
/// second once somebody else has opened it, each with the objects read that are there and
/// that aren't.
async fn ask(ctx: &AppContext, uri: &str, secret: &str) -> [Answer; 2] {
    let dir = tempfile::tempdir().unwrap();
    let counted = Counted::over(ctx, dir.path()).await;
    let app = axum::Router::new()
        .merge(api::router(&counted.ctx))
        .with_state(Arc::clone(&counted.ctx));
    let once = async || {
        counted.reset();
        let request = Request::get(format!("/_api/v1{uri}"))
            .header(header::HOST, "gq.example")
            .header(header::AUTHORIZATION, format!("Bearer {secret}"))
            .body(Body::empty())
            .unwrap();
        let page = send(&app, request).await;
        (page.status, page.body, counted.reads().await)
    };
    [once().await, once().await]
}

/// Makes the groups `gone/inner/most`, in `parent` if there is one, and once `fill` has
/// put something in the last takes the records of all three away.
async fn lost_groups(ctx: &AppContext, owner: &Uid, parent: Option<&Group>, fill: impl AsyncFnOnce()) {
    let gone = group_of(ctx, owner, "gone", parent).await;
    let inner = group_of(ctx, owner, "inner", Some(&gone)).await;
    let most = group_of(ctx, owner, "most", Some(&inner)).await;
    fill().await;
    for group in [most, inner, gone] {
        lose_group(ctx, &group.name).await;
    }
}

async fn damage_config(ctx: &AppContext, uid: &Uid) {
    damage(ctx, &RepoConfig::COLLECTION.key(uid.as_str()).unwrap()).await;
}

async fn damage_group(ctx: &AppContext, name: &str) {
    damage(ctx, &Group::COLLECTION.key(name).unwrap()).await;
}

#[tokio::test]
async fn looking_a_hidden_repo_up_by_name_costs_what_a_missing_one_does() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = account(&ctx, "alice", None).await.uid;
    let bob = account(&ctx, "bob", None).await.uid;
    let other = group_of(&ctx, &alice, "other", None).await;
    let deep = group_of(&ctx, &alice, "deep", Some(&other)).await;
    let web = group_of(&ctx, &bob, "web", None).await;
    let named = owned_repo(&ctx, "web/named").await.uid;
    owned_repo(&ctx, "other/hidden").await;
    let deleted = owned_repo(&ctx, "other/deleted").await;
    repo::delete(&ctx, &deleted, "other/deleted").await.unwrap();
    let damaged = owned_repo(&ctx, "other/damaged").await.uid;
    damage_config(&ctx, &damaged).await;
    let moved = owned_repo(&ctx, "other/moved").await;
    move_repo(&ctx, &moved, "other/moved", "other/deep/now").await;
    let lost = owned_repo(&ctx, "other/lost").await;
    let into_damaged = group_of(&ctx, &alice, "ruined", Some(&deep)).await;
    move_repo(&ctx, &lost, "other/lost", "other/deep/ruined/now").await;
    damage_group(&ctx, &into_damaged.name).await;
    let orphaned = owned_repo(&ctx, "other/orphaned").await;
    lost_groups(&ctx, &alice, None, async || {
        move_repo(&ctx, &orphaned, "other/orphaned", "gone/inner/most/now").await;
    })
    .await;

    let over_repo = token(&ctx, &bob, &[(&named, Reporter)], &[]).await;
    let over_place = token(&ctx, &bob, &[], &[(&web.uid, Developer)]).await;
    for secret in [&over_repo, &over_place] {
        let missing = ask(&ctx, "/repos?full_name=other/never", secret).await;
        assert_eq!(missing[0].0, StatusCode::OK);
        for name in ["hidden", "deleted", "damaged", "moved", "lost", "orphaned"] {
            let answer = ask(&ctx, &format!("/repos?full_name=other/{name}"), secret).await;
            assert_eq!(answer, missing, "{name}");
        }
    }
    let found = ask(&ctx, "/repos?full_name=web/named", &over_repo).await;
    assert!(found[0].1.contains("web/named"), "{}", found[0].1);

    damage_group(&ctx, "other").await;
    for secret in [&over_repo, &over_place] {
        let missing = ask(&ctx, "/repos?full_name=other/never", secret).await;
        assert_eq!(missing[0].0, StatusCode::INTERNAL_SERVER_ERROR);
        for name in ["hidden", "deleted", "damaged", "moved", "lost", "orphaned"] {
            let answer = ask(&ctx, &format!("/repos?full_name=other/{name}"), secret).await;
            assert_eq!(answer, missing, "{name} in a damaged group");
        }
    }
}

#[tokio::test]
async fn a_uid_a_token_may_reach_tells_nothing_of_a_repo_it_cannot_read() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = account(&ctx, "alice", None).await.uid;
    let bob = account(&ctx, "bob", None).await.uid;
    let team = group_of(&ctx, &alice, "team", None).await;
    set_role(&ctx, &team, "bob", Some("developer")).await;
    group_of(&ctx, &alice, "sub", Some(&team)).await;
    let other = group_of(&ctx, &alice, "other", None).await;
    set_role(&ctx, &other, "bob", Some("developer")).await;
    let in_damaged = owned_repo(&ctx, "team/sub/app").await.uid;
    damage_group(&ctx, "team/sub").await;
    let mut in_lost = Uid::default();
    lost_groups(&ctx, &alice, Some(&team), async || {
        in_lost = owned_repo(&ctx, "team/gone/inner/most/app").await.uid;
    })
    .await;
    let damaged = owned_repo(&ctx, "team/damaged").await.uid;
    damage_config(&ctx, &damaged).await;
    let left = owned_repo(&ctx, "other/left").await.uid;
    let secret = token(&ctx, &bob, &[(&left, Reporter)], &[(&team.uid, Developer)]).await;
    set_role(&ctx, &other, "bob", None).await;
    let hidden = owned_repo(&ctx, "alice/own").await.uid;

    let missing = ask(&ctx, &format!("/repos/{}", Uid::new()), &secret).await;
    assert_eq!(missing[0].0, StatusCode::NOT_FOUND);
    for (what, uid) in [
        ("in a damaged group", in_damaged),
        ("in groups that are gone", in_lost),
        ("damaged", damaged),
        ("no longer its owner's", left),
        ("elsewhere", hidden),
    ] {
        assert_eq!(ask(&ctx, &format!("/repos/{uid}"), &secret).await, missing, "{what}");
    }
}

/// Their own damaged repo is a failure to report, not a repo that went away.
#[tokio::test]
async fn a_damaged_repo_fails_for_whoever_has_it() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let bob = account(&ctx, "bob", None).await.uid;
    let own = owned_repo(&ctx, "bob/own").await.uid;
    let secret = token(&ctx, &bob, &[(&own, Reporter)], &[]).await;
    damage_config(&ctx, &own).await;
    let [(status, ..), _] = ask(&ctx, "/repos?full_name=bob/own", &secret).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn a_hidden_group_costs_what_a_missing_one_does() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = account(&ctx, "alice", None).await.uid;
    let bob = account(&ctx, "bob", None).await.uid;
    let own = group_of(&ctx, &bob, "own", None).await;
    let hidden = group_of(&ctx, &alice, "hidden", None).await;
    let nested = group_of(&ctx, &alice, "nested", Some(&hidden)).await;
    let damaged = group_of(&ctx, &alice, "damaged", None).await;
    damage_group(&ctx, "damaged").await;
    let outer = group_of(&ctx, &alice, "outer", None).await;
    let middle = group_of(&ctx, &alice, "middle", Some(&outer)).await;
    let orphaned = group_of(&ctx, &alice, "orphaned", Some(&middle)).await;
    for group in [middle, outer] {
        lose_group(&ctx, &group.name).await;
    }
    let secret = token(&ctx, &bob, &[], &[(&own.uid, Reporter)]).await;

    let missing = ask(&ctx, &format!("/groups/{}", Uid::new()), &secret).await;
    assert_eq!(missing[0].0, StatusCode::NOT_FOUND);
    for group in [&hidden, &nested, &damaged, &orphaned] {
        let answer = ask(&ctx, &format!("/groups/{}", group.uid), &secret).await;
        assert_eq!(answer, missing, "{}", group.name);
    }
    for (there, not) in [
        ("hidden", "never"),
        ("damaged", "never"),
        ("hidden/nested", "never/ever"),
        ("outer/middle/orphaned", "never/ever/anywhere"),
    ] {
        let missing = ask(&ctx, &format!("/groups?name={not}"), &secret).await;
        let answer = ask(&ctx, &format!("/groups?name={there}"), &secret).await;
        assert_eq!(answer, missing, "{there}");
    }
    let seen = ask(&ctx, &format!("/groups/{}", own.uid), &secret).await;
    assert_eq!(seen[0].0, StatusCode::OK, "{}", seen[0].1);
    let stored = access::get_group(ctx.backend().as_ref(), &ctx.cipher, "own")
        .await
        .unwrap();
    assert!(stored.0.is_some());
}

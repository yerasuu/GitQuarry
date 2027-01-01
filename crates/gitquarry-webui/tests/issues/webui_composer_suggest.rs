#![cfg(feature = "tracker")]
//! `GET /_issues/suggest` and `GET /_users/suggest`, the data behind the
//! `#N` and `@user` completion in `composer.js`.

use axum::http::StatusCode;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::{group, user};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, TrackerFixture, tracker_fixture};
use gitquarry_tracker::domain::issue;
use std::sync::Arc;

async fn logged_in() -> (TrackerFixture, axum::Router, Session) {
    let f = tracker_fixture(&[]).await;
    gitquarry_test_support::user(&f.ctx, "alice", false).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, "alice").await;
    (f, app, session)
}

fn json(body: &str) -> serde_json::Value {
    serde_json::from_str(body).unwrap_or_else(|e| panic!("not json ({e}): {body}"))
}

async fn make_private(f: &TrackerFixture) {
    let (mut config, etag) = f.repo.remote.get_repo_config().await.unwrap();
    config.visibility = Visibility::Private;
    let _ = gitquarry_core::storage::settings::put_repo_config(
        f.ctx.backend().as_ref(),
        f.repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &f.ctx.cipher,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn anonymous_callers_get_a_bare_401() {
    let (_f, app, _session) = logged_in().await;
    for route in [
        "/_issues/suggest?repo=team/proj&q=",
        "/_users/suggest?repo=team/proj&q=",
    ] {
        let page = Session::get_as(&app, route, None).await;
        assert_eq!(page.status, StatusCode::UNAUTHORIZED, "{route}: {}", page.body);
        assert!(page.body.is_empty(), "{route}: {}", page.body);
    }
}

#[tokio::test]
async fn issues_match_by_number_prefix_and_title_substring() {
    let (f, app, session) = logged_in().await;
    for title in ["Crash on start", "Login Page broken", "Docs typo"] {
        issue::create(&f.tracker, &f.target, title, "b", "alice").await.unwrap();
    }
    let by_number = session.get(&app, "/_issues/suggest?repo=team/proj&q=%232").await;
    assert_eq!(by_number.status, StatusCode::OK, "{}", by_number.body);
    assert_eq!(
        json(&by_number.body),
        serde_json::json!([{ "number": 2, "title": "Login Page broken" }])
    );

    let by_title = session.get(&app, "/_issues/suggest?repo=team/proj&q=page").await;
    assert_eq!(
        json(&by_title.body),
        serde_json::json!([{ "number": 2, "title": "Login Page broken" }])
    );

    let all = session.get(&app, "/_issues/suggest?repo=team/proj").await;
    let numbers: Vec<_> = json(&all.body)
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["number"].as_u64().unwrap())
        .collect();
    assert_eq!(numbers, [3, 2, 1]);
}

#[tokio::test]
async fn responses_are_never_cached() {
    let (_f, app, session) = logged_in().await;
    for route in [
        "/_issues/suggest?repo=team/proj&q=",
        "/_users/suggest?repo=team/proj&q=",
    ] {
        let page = session.get(&app, route).await;
        assert_eq!(page.status, StatusCode::OK, "{route}: {}", page.body);
        let cache = page.headers.get("cache-control").unwrap().to_str().unwrap();
        assert!(cache.contains("no-store"), "{route}: {cache}");
    }
}

#[tokio::test]
async fn issue_suggestions_stop_at_ten() {
    let (f, app, session) = logged_in().await;
    for n in 0..12 {
        issue::create(&f.tracker, &f.target, &format!("Issue {n}"), "b", "alice")
            .await
            .unwrap();
    }
    let page = session.get(&app, "/_issues/suggest?repo=team/proj&q=issue").await;
    assert_eq!(json(&page.body).as_array().unwrap().len(), 10, "{}", page.body);
}

#[tokio::test]
async fn a_private_repo_and_an_unknown_one_are_404_for_an_outsider() {
    let (f, app, _alice) = logged_in().await;
    issue::create(&f.tracker, &f.target, "Secret roadmap", "b", "alice")
        .await
        .unwrap();
    make_private(&f).await;
    gitquarry_test_support::user(&f.ctx, "mallory", false).await;
    let mallory = Session::login(&app, "mallory").await;
    for route in [
        "/_issues/suggest?repo=team/proj&q=",
        "/_users/suggest?repo=team/proj&q=",
        "/_issues/suggest?repo=team/nope&q=",
    ] {
        let page = mallory.get(&app, route).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{route}: {}", page.body);
        assert!(!page.body.contains("Secret roadmap"), "{route}: {}", page.body);
    }
}

#[tokio::test]
async fn users_are_limited_to_people_with_a_grant_on_the_repo() {
    let (f, app, session) = logged_in().await;
    for name in ["bob", "bella", "carol"] {
        gitquarry_test_support::user(&f.ctx, name, false).await;
    }
    for name in ["bob", "alice"] {
        let _ = user::set_repo_perm(&f.ctx, name, "team/proj", Some(Permission::Reporter), Locale::En)
            .await
            .unwrap();
    }
    let all = session.get(&app, "/_users/suggest?repo=team/proj&q=").await;
    assert_eq!(all.status, StatusCode::OK, "{}", all.body);
    assert_eq!(
        json(&all.body),
        serde_json::json!([{ "username": "alice" }, { "username": "bob" }])
    );
    let b = session.get(&app, "/_users/suggest?repo=team/proj&q=%40b").await;
    assert_eq!(json(&b.body), serde_json::json!([{ "username": "bob" }]));
}

#[tokio::test]
async fn the_query_is_capped_at_64_characters() {
    let (_f, app, session) = logged_in().await;
    let ok = "a".repeat(64);
    let long = "a".repeat(65);
    for route in ["_issues", "_users"] {
        let fine = session
            .get(&app, &format!("/{route}/suggest?repo=team/proj&q={ok}"))
            .await;
        assert_eq!(fine.status, StatusCode::OK, "{route}: {}", fine.body);
        let page = session
            .get(&app, &format!("/{route}/suggest?repo=team/proj&q={long}"))
            .await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{route}: {}", page.body);
    }
}

#[tokio::test]
async fn composer_js_ships_the_completion_and_the_forms_carry_its_urls() {
    let (f, app, session) = logged_in().await;
    let script = Session::get_as(&app, "/_assets/composer.js", None).await;
    assert_eq!(script.status, StatusCode::OK);
    assert!(script.body.contains("aria-activedescendant"), "{}", script.body);
    assert!(script.body.contains("issuesSuggestUrl"), "{}", script.body);
    issue::create(&f.tracker, &f.target, "First", "b", "alice")
        .await
        .unwrap();
    let page = session.get(&app, "/team/proj?view=new_issue").await;
    assert!(
        page.body.contains(r#"data-issues-suggest-url="/_issues/suggest""#),
        "{}",
        page.body
    );
    assert!(
        page.body.contains(r#"data-users-suggest-url="/_users/suggest""#),
        "{}",
        page.body
    );
}

/// Turns `team`, the namespace of the fixture's public `team/proj`, into a
/// group owned by `olga`, with `gina` as a `Guest` member. The repo is moved
/// away meanwhile: a new group can't take a name with repos under it.
async fn team_group(f: &TrackerFixture) {
    let ctx = &f.ctx;
    for name in ["olga", "gina"] {
        gitquarry_test_support::user(ctx, name, false).await;
    }
    let olga = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "olga")
        .await
        .unwrap()
        .0
        .unwrap();
    move_repo(f, "team/proj", "olga/proj", OwnerRef::User(olga.uid.clone())).await;
    let _ = group::create(ctx, "team", None, olga.uid, None, Locale::En)
        .await
        .unwrap()
        .expect("the team group already exists");
    let (mut team, etag) = access::get_group(ctx.backend().as_ref(), &ctx.cipher, "team")
        .await
        .unwrap();
    let team = team.as_mut().unwrap();
    group::set_member(ctx, team, "gina", "guest", Locale::En).await.unwrap();
    let _ = access::put_group(ctx.backend().as_ref(), &ctx.cipher, team, etag.as_deref())
        .await
        .unwrap();
    move_repo(f, "olga/proj", "team/proj", OwnerRef::Group(team.uid.clone())).await;
}

async fn move_repo(f: &TrackerFixture, from: &str, to: &str, owner: OwnerRef) {
    let _ = repo::rename(&f.ctx, &f.repo, from, to, owner, None, Locale::En)
        .await
        .unwrap()
        .expect("the repo's new name is taken");
}

#[tokio::test]
async fn a_logged_in_outsider_gets_no_names_on_a_public_group_repo() {
    let (f, app, _alice) = logged_in().await;
    team_group(&f).await;
    gitquarry_test_support::user(&f.ctx, "mallory", false).await;
    let mallory = Session::login(&app, "mallory").await;
    for q in ["", "o", "g", "olga", "mallory"] {
        let page = mallory
            .get(&app, &format!("/_users/suggest?repo=team/proj&q={q}"))
            .await;
        assert_eq!(page.status, StatusCode::OK, "q={q}: {}", page.body);
        assert_eq!(json(&page.body), serde_json::json!([]), "q={q}");
    }
    let issues = mallory.get(&app, "/_issues/suggest?repo=team/proj&q=").await;
    assert_eq!(issues.status, StatusCode::OK, "{}", issues.body);
}

#[tokio::test]
async fn group_members_and_admins_get_the_whole_chain_and_a_reporter_only_the_grants() {
    let (f, app, _alice) = logged_in().await;
    team_group(&f).await;
    let _ = user::set_repo_perm(&f.ctx, "alice", "team/proj", Some(Permission::Reporter), Locale::En)
        .await
        .unwrap();
    gitquarry_test_support::user(&f.ctx, "root", true).await;
    let gina = Session::login(&app, "gina").await;
    let root = Session::login(&app, "root").await;
    let everyone = serde_json::json!([{ "username": "alice" }, { "username": "gina" }, { "username": "olga" }]);
    for (who, session) in [("gina", &gina), ("root", &root)] {
        let page = session.get(&app, "/_users/suggest?repo=team/proj&q=").await;
        assert_eq!(page.status, StatusCode::OK, "{who}: {}", page.body);
        assert_eq!(json(&page.body), everyone, "{who}");
    }
}

#[tokio::test]
async fn a_repo_reporter_outside_the_group_cannot_enumerate_its_members() {
    let (f, app, alice) = logged_in().await;
    team_group(&f).await;
    let _ = user::set_repo_perm(&f.ctx, "alice", "team/proj", Some(Permission::Reporter), Locale::En)
        .await
        .unwrap();
    for q in ["", "g", "o", "gina", "olga"] {
        let page = alice.get(&app, &format!("/_users/suggest?repo=team/proj&q={q}")).await;
        assert_eq!(page.status, StatusCode::OK, "q={q}: {}", page.body);
        let names: Vec<_> = json(&page.body)
            .as_array()
            .unwrap()
            .iter()
            .map(|u| u["username"].as_str().unwrap().to_owned())
            .collect();
        assert!(
            names.iter().all(|n| n == "alice"),
            "q={q}: group members leaked: {names:?}"
        );
    }
}

#[tokio::test]
async fn a_guest_grant_on_the_repo_is_not_enough() {
    let (f, app, alice) = logged_in().await;
    team_group(&f).await;
    let _ = user::set_repo_perm(&f.ctx, "alice", "team/proj", Some(Permission::Guest), Locale::En)
        .await
        .unwrap();
    let page = alice.get(&app, "/_users/suggest?repo=team/proj&q=").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(json(&page.body), serde_json::json!([]));
}

/// A group or account that took the name of a deleted one isn't told who was given
/// the repos left under it, nor are its people offered there (#1418, CWE-708).
#[tokio::test]
async fn the_people_of_a_repo_are_not_shown_to_whoever_took_its_namespace() {
    let (f, app, alice) = logged_in().await;
    let _ = user::set_repo_perm(&f.ctx, "alice", "team/proj", Some(Permission::Reporter), Locale::En)
        .await
        .unwrap();
    let (mut config, etag) = f.repo.remote.get_repo_config().await.unwrap();
    config.owner = Some(OwnerRef::Group(gitquarry_core::storage::uid::Uid::new()));
    let _ = gitquarry_core::storage::settings::put_repo_config(
        f.ctx.backend().as_ref(),
        f.repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &f.ctx.cipher,
    )
    .await
    .unwrap();
    let mallory = gitquarry_test_support::account(&f.ctx, "mallory", None).await;
    let usurper = gitquarry_core::auth::entities::Group {
        uid: gitquarry_core::storage::uid::Uid::new(),
        name: "team".to_string(),
        members: [(mallory.uid, Permission::Owner)].into(),
        ..Default::default()
    };
    let _ = access::put_group(f.ctx.backend().as_ref(), &f.ctx.cipher, &usurper, None)
        .await
        .unwrap();
    let _ = user::set_password(&f.ctx, "mallory", Some(gitquarry_test_support::PASSWORD), Locale::En)
        .await
        .unwrap();
    let mallory = Session::login(&app, "mallory").await;

    for (session, seen) in [
        (&mallory, serde_json::json!([])),
        (&alice, serde_json::json!([{ "username": "alice" }])),
    ] {
        let page = session.get(&app, "/_users/suggest?repo=team/proj&q=").await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert_eq!(json(&page.body), seen);
    }
}

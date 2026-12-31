#![cfg(feature = "tracker")]
//! An issue's workflow state on the issue pages and `POST /_issues/transition`,
//! driven through `webui::router` against a real tracker and core.

use axum::http::StatusCode;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, TrackerFixture, tracker_fixture};
use gitquarry_wire::tracker::Viewer;
use std::collections::BTreeSet;
use std::sync::Arc;

const WORKFLOW: &str = "todo | To do\ndoing | In progress\ndone | Done | terminal";

async fn customize(f: &TrackerFixture) {
    let _ = gitquarry_core::domain::workflow::set_states(&f.ctx, &f.repo, WORKFLOW, &BTreeSet::new(), Locale::En)
        .await
        .unwrap();
}

async fn issue(f: &TrackerFixture) -> u64 {
    gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, "Bug", "b", "alice")
        .await
        .unwrap()
        .number
}

async fn state_of(f: &TrackerFixture, number: u64) -> String {
    gitquarry_tracker::domain::issue::get_unfiltered(&f.tracker, &f.target, number)
        .await
        .unwrap()
        .unwrap()
        .state_id()
        .to_string()
}

async fn alice(f: &TrackerFixture) -> (axum::Router, Session) {
    gitquarry_test_support::user(&f.ctx, "alice", false).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, "alice").await;
    (app, session)
}

async fn detail(app: &axum::Router, session: Option<&Session>, number: u64) -> String {
    let page = Session::get_as(
        app,
        &format!("/team/proj?view=issue&number={number}"),
        session.map(|s| s.cookie.as_str()),
    )
    .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    page.body
}

#[tokio::test]
async fn a_repo_on_the_default_pair_shows_open_and_no_state_selector() {
    let f = tracker_fixture(&[]).await;
    let number = issue(&f).await;
    let (app, alice) = alice(&f).await;
    let html = detail(&app, Some(&alice), number).await;
    assert!(
        html.contains(r#"<p class="issue-state"><span class="badge ok">open</span></p>"#),
        "{html}"
    );
    assert!(!html.contains(r#"action="/_issues/transition""#), "{html}");
    assert!(html.contains(r#"action="/_issues/close""#), "{html}");
}

#[tokio::test]
async fn the_author_moves_an_issue_through_the_state_selector() {
    let f = tracker_fixture(&[]).await;
    customize(&f).await;
    let number = issue(&f).await;
    let (app, alice) = alice(&f).await;

    let html = detail(&app, Some(&alice), number).await;
    assert!(
        html.contains(r#"<p class="issue-state"><span class="badge ok">To do</span></p>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<option value="todo" selected>To do</option>"#),
        "{html}"
    );
    assert!(html.contains(r#"<option value="doing">In progress</option>"#), "{html}");

    let number_field = number.to_string();
    let page = alice
        .post(
            &app,
            "/_issues/transition",
            &[("repo", "team/proj"), ("number", &number_field), ("state", "doing")],
        )
        .await;
    assert!(page.status.is_redirection(), "{}: {}", page.status, page.body);
    assert_eq!(state_of(&f, number).await, "doing");
    let html = detail(&app, Some(&alice), number).await;
    assert!(
        html.contains(r#"<p class="issue-state"><span class="badge ok">In progress</span></p>"#),
        "{html}"
    );

    // Close still works and lands in the first terminal state.
    alice
        .post(
            &app,
            "/_issues/close",
            &[("repo", "team/proj"), ("number", &number_field)],
        )
        .await;
    assert_eq!(state_of(&f, number).await, "done");
}

#[tokio::test]
async fn a_transition_to_a_state_the_repo_does_not_have_is_a_400() {
    let f = tracker_fixture(&[]).await;
    customize(&f).await;
    let number = issue(&f).await;
    let (app, alice) = alice(&f).await;
    let number_field = number.to_string();
    let page = alice
        .post(
            &app,
            "/_issues/transition",
            &[("repo", "team/proj"), ("number", &number_field), ("state", "closed")],
        )
        .await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    assert_eq!(state_of(&f, number).await, "todo");
}

#[tokio::test]
async fn someone_who_cannot_manage_the_issue_cannot_move_it() {
    let f = tracker_fixture(&[]).await;
    customize(&f).await;
    let number = issue(&f).await;
    gitquarry_test_support::user(&f.ctx, "bob", false).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let bob = Session::login(&app, "bob").await;

    let html = detail(&app, Some(&bob), number).await;
    assert!(!html.contains(r#"action="/_issues/transition""#), "{html}");
    let number_field = number.to_string();
    let page = bob
        .post(
            &app,
            "/_issues/transition",
            &[("repo", "team/proj"), ("number", &number_field), ("state", "done")],
        )
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert_eq!(state_of(&f, number).await, "todo");
}

#[tokio::test]
async fn the_issues_list_shows_each_issue_under_its_state_name() {
    let f = tracker_fixture(&[]).await;
    customize(&f).await;
    let number = issue(&f).await;
    let _ = gitquarry_tracker::domain::issue::transition(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        number,
        "doing",
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let page = Session::get_as(&app, "/team/proj?view=issues&status=open", None).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.body.contains(r#"<span class="badge ok">In progress</span>"#),
        "{}",
        page.body
    );
}

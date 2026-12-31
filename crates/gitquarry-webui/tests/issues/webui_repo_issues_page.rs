#![cfg(feature = "tracker")]
//! The issue page's layout: the side column with the state, edit mode
//! (`&edit=1`), the activity thread and its dates. Driven through
//! `webui::router` against a real tracker.

use axum::Router;
use axum::http::StatusCode;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, TrackerFixture, tracker_fixture};
use gitquarry_tracker::domain::issue;
use gitquarry_wire::tracker::Viewer;
use std::sync::Arc;

async fn login(f: &TrackerFixture, name: &str, perm: Option<Permission>) -> (Router, Session) {
    gitquarry_test_support::user(&f.ctx, name, false).await;
    if perm.is_some() {
        let _ = user::set_repo_perm(&f.ctx, name, "team/proj", perm, Locale::En)
            .await
            .unwrap();
    }
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, name).await;
    (app, session)
}

async fn new_issue(f: &TrackerFixture) -> u64 {
    issue::create(&f.tracker, &f.target, "Calendar", "The description.", "alice")
        .await
        .unwrap()
        .number
}

async fn page(app: &Router, session: &Session, number: u64, extra: &str) -> String {
    let page = session
        .get(app, &format!("/team/proj?view=issue&number={number}{extra}"))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    page.body
}

fn at(html: &str, needle: &str) -> usize {
    html.find(needle)
        .unwrap_or_else(|| panic!("{needle} missing in {html}"))
}

async fn change(f: &TrackerFixture, number: u64, change: issue::IssueChange<'_>) {
    let _ = issue::change(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        number,
        "alice",
        change,
        Locale::En,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn the_page_has_no_edit_form_and_keeps_the_state_above_the_description() {
    let f = tracker_fixture(&[]).await;
    let number = new_issue(&f).await;
    let (app, alice) = login(&f, "alice", None).await;

    let html = page(&app, &alice, number, "").await;
    assert!(!html.contains(r#"action="/_issues/edit""#), "{html}");
    assert!(!html.contains(r#"id="issue-edit-body""#), "{html}");
    let link = format!(r#"href="/team/proj?view=issue&amp;number={number}&amp;edit=1" data-shortcut="edit""#);
    assert!(html.contains(&link), "{html}");
    let side = at(&html, r#"<aside class="issue-sidebar""#);
    let state = at(&html, r#"id="issue-actions""#);
    let description = at(&html, "The description.");
    assert!(side < state && state < description, "{html}");
    assert!(at(&html, r#"id="sidebar-priority""#) < at(&html, r#"id="issue-details-toggle""#));
    assert!(at(&html, r#"id="issue-details-toggle""#) < at(&html, r#"id="sidebar-labels""#));
}

#[tokio::test]
async fn edit_mode_swaps_the_description_for_a_form_that_keeps_the_other_fields() {
    let f = tracker_fixture(&[]).await;
    let number = new_issue(&f).await;
    let (app, alice) = login(&f, "alice", Some(Permission::Developer)).await;
    change(&f, number, issue::IssueChange::SetPriority(Some("high"))).await;
    change(&f, number, issue::IssueChange::SetAssignees(&["alice".to_string()])).await;

    let html = page(&app, &alice, number, "&edit=1").await;
    assert!(html.contains(r#"id="issue-edit-form""#), "{html}");
    assert!(
        html.contains(r#"name="title" form="issue-edit-form" value="Calendar""#),
        "{html}"
    );
    assert!(!html.contains(r#"class="readme plain""#), "{html}");
    assert!(!html.contains(r#"action="/_issues/field""#), "{html}");
    assert!(!html.contains(r#"action="/_issues/comment""#), "{html}");
    for hidden in [r#"name="priority" value="high""#, r#"name="assignees" value="alice""#] {
        assert!(html.contains(hidden), "{hidden}: {html}");
    }
}

#[tokio::test]
async fn edit_mode_is_ignored_for_who_cannot_edit() {
    let f = tracker_fixture(&[]).await;
    let number = new_issue(&f).await;
    let (app, bob) = login(&f, "bob", None).await;

    let html = page(&app, &bob, number, "&edit=1").await;
    assert!(!html.contains(r#"action="/_issues/edit""#), "{html}");
    assert!(html.contains("The description."), "{html}");
}

#[tokio::test]
async fn a_save_refused_for_being_stale_returns_to_edit_mode_with_the_typed_title() {
    let f = tracker_fixture(&[]).await;
    let number = new_issue(&f).await;
    let (app, alice) = login(&f, "alice", None).await;
    let number_field = number.to_string();

    let page = alice
        .post(
            &app,
            "/_issues/edit",
            &[
                ("repo", "team/proj"),
                ("number", &number_field),
                ("title", "Typed title"),
                ("body", "typed"),
                ("version", "stale"),
            ],
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(page.location(), format!("/team/proj?view=issue&number={number}&edit=1"));
    let cookies = format!("{}; {}", alice.cookie, page.cookie("gq_kept"));
    let back = Session::get_as(&app, page.location(), Some(&cookies)).await;
    assert!(back.body.contains(r#"value="Typed title""#), "{}", back.body);
    let stored = issue::get_unfiltered(&f.tracker, &f.target, number)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.title, "Calendar");
}

#[tokio::test]
async fn the_comments_filter_leaves_the_history_out_and_long_runs_fold() {
    let f = tracker_fixture(&[]).await;
    let number = new_issue(&f).await;
    for priority in ["high", "low", "high", "low"] {
        change(&f, number, issue::IssueChange::SetPriority(Some(priority))).await;
    }
    issue::add_comment(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        number,
        "alice",
        "a remark",
        Locale::En,
    )
    .await
    .unwrap();
    change(&f, number, issue::IssueChange::SetPriority(Some("high"))).await;
    let (app, alice) = login(&f, "alice", None).await;

    let all = page(&app, &alice, number, "").await;
    let run = at(&all, r#"<details class="event-run">"#);
    assert!(all.contains("alice made 4 changes"), "{all}");
    assert!(run < at(&all, "a remark"), "{all}");
    assert_eq!(all.matches(r#"<details class="event-run">"#).count(), 1, "{all}");
    assert_eq!(all.matches(r#"<div class="issue-event""#).count(), 5, "{all}");
    assert!(all.contains("comments (1)"), "{all}");

    let comments = page(&app, &alice, number, "&activity=comments").await;
    assert!(comments.contains("a remark"), "{comments}");
    assert!(!comments.contains("issue-event"), "{comments}");
}

#[tokio::test]
async fn dates_read_as_elapsed_time_with_the_exact_stamp_on_hover() {
    let f = tracker_fixture(&[]).await;
    let number = new_issue(&f).await;
    let created = issue::get_unfiltered(&f.tracker, &f.target, number)
        .await
        .unwrap()
        .unwrap()
        .created_at;
    let (app, alice) = login(&f, "alice", None).await;

    let html = page(&app, &alice, number, "").await;
    let time = format!(r#"<time datetime="{created}" title="{created}">just now</time>"#);
    assert!(html.contains(&format!("opened by alice {time}")), "{html}");

    let meta = gitquarry_tracker::storage::issues::IssueMeta {
        number: 9,
        title: "Old".to_string(),
        author: "alice".to_string(),
        created_at: "2020-01-01T00:00:00Z".to_string(),
        ..Default::default()
    };
    let _ = gitquarry_tracker::storage::issues::put_issue(
        f.tracker.backend.as_ref(),
        &f.tracker.cipher,
        &f.target.uid,
        &meta,
        None,
    )
    .await
    .unwrap();
    let html = page(&app, &alice, 9, "").await;
    assert!(
        html.contains(r#"title="2020-01-01T00:00:00Z">"#) && html.contains("years ago</time>"),
        "{html}"
    );
}

#[tokio::test]
async fn only_who_can_edit_sees_that_a_side_field_is_editable() {
    let f = tracker_fixture(&[]).await;
    let number = new_issue(&f).await;
    let (app, alice) = login(&f, "alice", Some(Permission::Developer)).await;
    let (_, bob) = login(&f, "bob", None).await;

    let html = page(&app, &alice, number, "").await;
    assert!(html.contains(r#"<summary title="change priority">"#), "{html}");
    assert!(html.contains(r#"<span class="picker-pencil"><svg"#), "{html}");

    let html = page(&app, &bob, number, "").await;
    assert!(!html.contains("picker-pencil"), "{html}");
    assert!(!html.contains(r#"title="change priority""#), "{html}");
}

#[tokio::test]
async fn the_comment_actions_are_icons_that_keep_their_names() {
    let f = tracker_fixture(&[]).await;
    let number = new_issue(&f).await;
    issue::add_comment(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        number,
        "alice",
        "a remark",
        Locale::En,
    )
    .await
    .unwrap();
    let (app, alice) = login(&f, "alice", None).await;

    let html = page(&app, &alice, number, "").await;
    for name in ["edit", "delete"] {
        let control = &html[at(&html, &format!(r#"title="{name}"><svg"#))..];
        let label = format!(r#"<span class="sr-only">{name}</span>"#);
        assert!(
            at(control, &label) < at(control, "</svg>") + "</svg>".len() + label.len(),
            "{html}"
        );
    }
}

#![cfg(feature = "tracker")]
//! Accessibility markup of the tracker pages: every control a label, tables
//! with scoped headers, headings without gaps, banners announced. There is
//! no browser here, so rendering and contrast are not covered, only what the
//! served HTML says.

use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, TrackerFixture, blank_board, tracker_fixture};
use gitquarry_tracker::domain::{board, issue, milestone};
use gitquarry_tracker::storage::board::CardRef;
use gitquarry_wire::tracker::Viewer;
use std::sync::Arc;

async fn manager(f: &TrackerFixture) -> (axum::Router, Session) {
    gitquarry_test_support::user(&f.ctx, "alice", false).await;
    let _ = user::set_repo_perm(&f.ctx, "alice", "team/proj", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let alice = Session::login(&app, "alice").await;
    (app, alice)
}

async fn body(app: &axum::Router, s: &Session, query: &str) -> String {
    let page = s.get(app, &format!("/team/proj?{query}")).await;
    assert_eq!(page.status, axum::http::StatusCode::OK, "{}", page.body);
    page.body
}

fn assert_labelled(html: &str, id: &str) {
    assert!(html.contains(&format!(r#"for="{id}""#)), "no label for {id}: {html}");
    assert!(html.contains(&format!(r#"id="{id}""#)), "no control {id}: {html}");
}

#[tokio::test]
async fn the_issue_page_labels_its_forms_and_keeps_its_headings_in_order() {
    let f = tracker_fixture(&[]).await;
    let created = issue::create(&f.tracker, &f.target, "Plan", "body", "alice")
        .await
        .unwrap();
    issue::add_comment(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        created.number,
        "alice",
        "hello",
        Locale::En,
    )
    .await
    .unwrap();
    let (app, alice) = manager(&f).await;

    let html = body(&app, &alice, &format!("view=issue&number={}", created.number)).await;
    assert_labelled(&html, "comment-body");
    let edit = body(&app, &alice, &format!("view=issue&number={}&edit=1", created.number)).await;
    for id in ["issue-edit-title", "issue-edit-body"] {
        assert_labelled(&edit, id);
    }
    assert!(html.contains(r#"aria-label="milestone""#), "{html}");
    assert_eq!(html.matches("<h1").count(), 1, "{html}");
    assert!(html.contains(r#"<h2 class="tracker-title">"#), "{html}");
    assert!(!html.contains("<h4"), "{html}");
}

#[tokio::test]
async fn the_issue_page_has_no_duplicated_element_ids() {
    let f = tracker_fixture(&[]).await;
    let created = issue::create(&f.tracker, &f.target, "Plan", "body", "alice")
        .await
        .unwrap();
    let (app, alice) = manager(&f).await;

    let html = body(&app, &alice, &format!("view=issue&number={}", created.number)).await;
    let mut seen = std::collections::HashSet::new();
    for id in html.split(" id=\"").skip(1).filter_map(|rest| rest.split('"').next()) {
        assert!(seen.insert(id), "id {id} appears twice: {html}");
    }
    assert!(seen.contains("picker-priority"), "{html}");
    assert_eq!(
        html.matches("<h3 class=\"subhead\" id=\"issue-relations\"").count(),
        1,
        "{html}"
    );
}

#[tokio::test]
async fn the_new_issue_form_labels_title_and_body_and_the_list_scopes_its_headers() {
    let f = tracker_fixture(&[]).await;
    issue::create(&f.tracker, &f.target, "Plan", "body", "alice")
        .await
        .unwrap();
    let (app, alice) = manager(&f).await;

    let form = body(&app, &alice, "view=new_issue").await;
    assert_labelled(&form, "issue-title");
    assert_labelled(&form, "issue-body");

    let list = body(&app, &alice, "view=issues").await;
    assert!(list.contains(r#"<th scope="col">"#), "{list}");
    assert!(!list.contains("<th>"), "{list}");
    assert!(list.contains(r#"aria-label="select task #1""#), "{list}");
    assert!(list.contains(r#"aria-label="bulk action""#), "{list}");
    assert!(list.contains(r#"class="table-scroll""#), "{list}");
}

#[tokio::test]
async fn a_refused_query_and_a_flash_are_announced() {
    let f = tracker_fixture(&[]).await;
    let (app, alice) = manager(&f).await;

    let bad = body(&app, &alice, "view=issues&q=is%3Abogus").await;
    assert!(bad.contains(r#"role="alert""#), "{bad}");

    let saved = alice
        .post(
            &app,
            "/_issues/filters",
            &[("repo", "team/proj"), ("name", "Mine"), ("q", "is:open")],
        )
        .await;
    let flash = saved.cookie("gq_flash");
    let cookie = format!("{}; {flash}", alice.cookie);
    let page = Session::get_as(&app, "/team/proj?view=issues", Some(&cookie)).await;
    assert!(page.body.contains(r#"role="status""#), "{}", page.body);
    assert!(
        page.body.contains(r#"aria-label="delete filter Mine""#),
        "{}",
        page.body
    );
    assert!(page.body.contains(r#"role="button" tabindex="0""#), "{}", page.body);
}

#[tokio::test]
async fn the_board_names_its_icon_buttons_and_labels_its_column_forms() {
    let f = tracker_fixture(&[]).await;
    blank_board(&f.ctx, &f.target.uid).await;
    let _ = board::add_column(&f.tracker, &f.target, "todo").await.unwrap();
    let _ = board::add_column(&f.tracker, &f.target, "done").await.unwrap();
    board::add_card(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        0,
        CardRef::Note("n".into()),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    let (app, alice) = manager(&f).await;

    let html = body(&app, &alice, "view=board").await;
    for name in [
        "move card up",
        "move card down",
        "move to column",
        "move column left",
        "column name",
    ] {
        assert!(html.contains(&format!(r#"aria-label="{name}""#)), "{name}: {html}");
    }
    for id in [
        "column-0-bound-state",
        "column-0-wip-limit",
        "column-0-card-kind",
        "column-0-card-value",
    ] {
        assert_labelled(&html, id);
    }
    assert!(html.contains(r#"<h2 class="tracker-title">"#), "{html}");
}

#[tokio::test]
async fn milestone_forms_are_labelled_and_the_issue_table_scrolls_inside_its_container() {
    let f = tracker_fixture(&[]).await;
    let m = milestone::create(&f.tracker, &f.target, "v1", "first", "", "")
        .await
        .unwrap();
    milestone::create(&f.tracker, &f.target, "v2", "second", "", "")
        .await
        .unwrap();
    let (app, alice) = manager(&f).await;

    let list = body(&app, &alice, "view=milestones").await;
    for id in [
        "milestone-new-title",
        "milestone-new-description",
        "milestone-new-due-date",
        "milestone-new-start-date",
        format!("milestone-{}-title", m.number).as_str(),
    ] {
        assert_labelled(&list, id);
    }
    assert!(list.contains(r#"aria-label="bulk action""#), "{list}");

    let detail = body(&app, &alice, &format!("view=milestone&number={}", m.number)).await;
    assert!(detail.contains(r#"<th scope="col">"#), "{detail}");
    assert!(
        detail.contains(r#"<div class="table-scroll"><table id="milestone-issues""#),
        "{detail}"
    );
}

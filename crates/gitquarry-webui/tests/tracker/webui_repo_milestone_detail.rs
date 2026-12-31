#![cfg(feature = "tracker")]
//! The milestone detail page, the progress bar on the milestones list and
//! the optional start date, driven through `webui::router` against a real
//! tracker.

use axum::http::StatusCode;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, TrackerFixture, tracker_fixture};
use gitquarry_tracker::domain::{issue, milestone};
use gitquarry_wire::tracker::Viewer;
use std::sync::Arc;

async fn get(f: &TrackerFixture, query: &str) -> (StatusCode, String) {
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let page = Session::get_as(&app, &format!("/team/proj?{query}"), None).await;
    (page.status, page.body)
}

async fn put_on_milestone(f: &TrackerFixture, title: &str, number: u64, close: bool) -> u64 {
    let created = issue::create(&f.tracker, &f.target, title, "body", "alice")
        .await
        .unwrap();
    let _ = issue::edit(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        created.number,
        issue::IssueEdit {
            actor: "alice",
            title,
            body: "body",
            labels_csv: "",
            assignees_csv: "",
            expected_version: None,
            milestone: Some(number),
            fields: Default::default(),
        },
        Locale::En,
    )
    .await
    .unwrap();
    if close {
        let _ = issue::close(
            &f.tracker,
            &f.target,
            &Viewer::public(),
            created.number,
            "tester",
            Locale::En,
        )
        .await
        .unwrap();
    }
    created.number
}

#[tokio::test]
async fn the_list_shows_a_labelled_progress_bar_percent_dates_and_overdue_badge() {
    let f = tracker_fixture(&[]).await;
    let m = milestone::create(&f.tracker, &f.target, "v1.0", "", "2020-01-01", "2019-06-01")
        .await
        .unwrap();
    put_on_milestone(&f, "done", m.number, true).await;
    put_on_milestone(&f, "todo", m.number, false).await;

    let (status, html) = get(&f, "view=milestones").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains(r#"aria-label="progress: 50% complete""#), "{html}");
    assert!(html.contains(r#"value="1" max="2""#), "{html}");
    assert!(html.contains("50% complete"), "{html}");
    assert!(html.contains("2019-06-01") && html.contains("2020-01-01"), "{html}");
    assert!(html.contains(r#"class="overdue badge""#), "{html}");
    assert!(
        html.contains(&format!("view=milestone&amp;number={}", m.number)),
        "{html}"
    );
}

#[tokio::test]
async fn the_detail_page_lists_open_and_closed_issues_of_that_milestone_only() {
    let f = tracker_fixture(&[]).await;
    let m = milestone::create(&f.tracker, &f.target, "v1.0", "**ship it**", "", "")
        .await
        .unwrap();
    let other = milestone::create(&f.tracker, &f.target, "v2.0", "", "", "")
        .await
        .unwrap();
    put_on_milestone(&f, "open one", m.number, false).await;
    put_on_milestone(&f, "closed one", m.number, true).await;
    put_on_milestone(&f, "elsewhere", other.number, false).await;

    let (status, html) = get(&f, &format!("view=milestone&number={}", m.number)).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("<strong>ship it</strong>"), "{html}");
    assert!(html.contains("open one") && !html.contains("closed one"), "{html}");
    assert!(!html.contains("elsewhere"), "{html}");
    assert!(
        html.contains("open tasks (1)") && html.contains("closed tasks (1)"),
        "{html}"
    );

    let (_, html) = get(&f, &format!("view=milestone&number={}&status=closed", m.number)).await;
    assert!(html.contains("closed one") && !html.contains("open one"), "{html}");
}

#[tokio::test]
async fn an_unknown_milestone_is_404() {
    let f = tracker_fixture(&[]).await;
    let (status, _) = get(&f, "view=milestone&number=99").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_issue_page_links_to_its_milestone() {
    let f = tracker_fixture(&[]).await;
    let m = milestone::create(&f.tracker, &f.target, "v1.0", "", "", "")
        .await
        .unwrap();
    let number = put_on_milestone(&f, "bug", m.number, false).await;
    let (_, html) = get(&f, &format!("view=issue&number={number}")).await;
    assert!(
        html.contains(&format!("view=milestone&amp;number={}", m.number)),
        "{html}"
    );
}

#[tokio::test]
async fn the_forms_take_a_start_date_and_refuse_one_after_the_due_date() {
    let f = tracker_fixture(&[]).await;
    gitquarry_test_support::user(&f.ctx, "carol", false).await;
    let _ = user::set_repo_perm(&f.ctx, "carol", "team/proj", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let carol = Session::login(&app, "carol").await;

    let created = carol
        .post(
            &app,
            "/_milestones",
            &[
                ("repo", "team/proj"),
                ("title", "v1"),
                ("due_date", "2026-12-31"),
                ("start_date", "2026-01-01"),
            ],
        )
        .await;
    assert!(created.status.is_redirection(), "{}", created.body);
    let stored = milestone::get(&f.tracker, &f.target, 1).await.unwrap().unwrap();
    assert_eq!(stored.start_date, "2026-01-01");

    let rejected = carol
        .post(
            &app,
            "/_milestones/edit",
            &[
                ("repo", "team/proj"),
                ("number", "1"),
                ("title", "v1"),
                ("due_date", "2026-12-31"),
                ("start_date", "2027-01-01"),
            ],
        )
        .await;
    assert!(!rejected.status.is_redirection(), "{}", rejected.body);
    let stored = milestone::get(&f.tracker, &f.target, 1).await.unwrap().unwrap();
    assert_eq!(stored.start_date, "2026-01-01");

    let page = carol.get(&app, "/team/proj?view=milestones").await;
    assert!(page.body.contains(r#"name="start_date""#), "{}", page.body);
    assert!(page.body.contains("start: 2026-01-01"), "{}", page.body);
}

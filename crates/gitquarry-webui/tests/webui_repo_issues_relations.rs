#![cfg(feature = "tracker")]
//! An issue's parent, dependencies and estimate on the issue page, driven
//! through `webui::router` against a real tracker and core.

use axum::http::StatusCode;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, TrackerFixture, tracker_fixture};
use gitquarry_tracker::domain::issue::{self, RelationsEdit};
use std::sync::Arc;

async fn issues(f: &TrackerFixture, titles: &[&str]) -> Vec<u64> {
    let mut numbers = Vec::with_capacity(titles.len());
    for title in titles {
        numbers.push(
            issue::create(&f.tracker, &f.target, title, "", "alice")
                .await
                .unwrap()
                .number,
        );
    }
    numbers
}

async fn relate(f: &TrackerFixture, number: u64, edit: RelationsEdit<'_>) {
    issue::edit_relations(&f.tracker, &f.target, number, edit, Locale::En)
        .await
        .unwrap();
}

async fn detail(f: &TrackerFixture, number: u64) -> String {
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let page = Session::get_as(&app, &format!("/team/proj?view=issue&number={number}"), None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    page.body
}

#[tokio::test]
async fn the_page_shows_the_breadcrumb_children_and_estimate() {
    let f = tracker_fixture(&[]).await;
    let n = issues(&f, &["Epic", "Story", "Task"]).await;
    let none = RelationsEdit {
        parent: None,
        blocks: &[],
        blocked_by: &[],
        estimate: None,
    };
    relate(
        &f,
        n[1],
        RelationsEdit {
            parent: Some(n[0]),
            estimate: Some(8),
            ..none
        },
    )
    .await;
    relate(
        &f,
        n[2],
        RelationsEdit {
            parent: Some(n[1]),
            ..none
        },
    )
    .await;

    let html = detail(&f, n[1]).await;
    assert!(html.contains(r#"<ol class="breadcrumb">"#), "{html}");
    assert!(html.contains(&format!("#{} Epic</a>", n[0])), "{html}");
    assert!(html.contains("child issues: "), "{html}");
    assert!(html.contains(&format!("#{} Task</a> (open)", n[2])), "{html}");
    assert!(html.contains("estimate: 8 points"), "{html}");
}

#[tokio::test]
async fn the_blocked_banner_follows_the_blockers_state() {
    let f = tracker_fixture(&[]).await;
    let n = issues(&f, &["Blocker", "Blocked"]).await;
    relate(
        &f,
        n[1],
        RelationsEdit {
            parent: None,
            blocks: &[],
            blocked_by: &[n[0]],
            estimate: None,
        },
    )
    .await;

    let html = detail(&f, n[1]).await;
    assert!(html.contains(r#"id="issue-blocked""#), "{html}");
    assert!(
        html.contains(&format!(
            "blocked by <a href=\"/team/proj?view=issue&amp;number={}\">#{} Blocker</a> (open)",
            n[0], n[0]
        )),
        "{html}"
    );
    let blocker = detail(&f, n[0]).await;
    assert!(blocker.contains("blocks: <a"), "{blocker}");

    issue::close(&f.tracker, &f.target, n[0], Locale::En).await.unwrap();
    let html = detail(&f, n[1]).await;
    assert!(!html.contains(r#"id="issue-blocked""#), "{html}");
    assert!(html.contains(&format!("#{} Blocker</a> (closed)", n[0])), "{html}");
}

#![cfg(feature = "tracker")]
//! The issue list's label, assignee, milestone and author filters, its sort
//! orders and its pages, driven through `webui::router` against a real
//! tracker.

use axum::http::StatusCode;
use gitquarry_test_support::{Page, Session, TrackerFixture, tracker_fixture};
use gitquarry_tracker::storage::issues::{IssueMeta, put_issue};
use gitquarry_wire::tracker::Viewer;
use std::sync::Arc;

/// Stored straight to tracker storage: the list shows what issues hold, so
/// these needn't pass the edit-time checks on labels, users or milestones.
async fn seed(f: &TrackerFixture, issue: IssueMeta) {
    let _ = put_issue(f.tracker.backend.as_ref(), &f.tracker.cipher, &f.repo.uid, &issue, None)
        .await
        .unwrap();
}

fn issue(number: u64) -> IssueMeta {
    IssueMeta {
        number,
        title: format!("issue {number}"),
        author: "alice".to_string(),
        created_at: "2026-01-01T00:00:00Z".to_string(),
        updated_at: format!("2026-01-01T00:00:{:02}Z", number % 60),
        ..IssueMeta::default()
    }
}

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_string()).collect()
}

async fn page(f: &TrackerFixture, query: &str) -> Page {
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    Session::get_as(&app, &format!("/team/proj?view=issues{query}"), None).await
}

/// Issue numbers in the order the page lists them.
fn listed(html: &str) -> Vec<u64> {
    html.split("?view=issue&amp;number=")
        .skip(1)
        .filter_map(|rest| rest.split('"').next()?.parse().ok())
        .collect()
}

async fn list(f: &TrackerFixture, query: &str) -> Vec<u64> {
    let page = page(f, query).await;
    assert_eq!(page.status, StatusCode::OK, "{query}: {}", page.body);
    listed(&page.body)
}

/// #1 bug, alice's, on milestone 1; #2 bug+docs, bob's, assigned to bob, on
/// milestone 2; #3 nothing, assigned to nobody.
async fn three_issues(f: &TrackerFixture) {
    seed(
        f,
        IssueMeta {
            labels: names(&["bug"]),
            assignees: names(&["alice"]),
            milestone: Some(1),
            ..issue(1)
        },
    )
    .await;
    seed(
        f,
        IssueMeta {
            labels: names(&["bug", "docs"]),
            assignees: names(&["bob"]),
            milestone: Some(2),
            author: "bob".to_string(),
            ..issue(2)
        },
    )
    .await;
    seed(f, issue(3)).await;
}

#[tokio::test]
async fn the_list_filters_by_label_including_none() {
    let f = tracker_fixture(&[]).await;
    three_issues(&f).await;
    assert_eq!(list(&f, "&label=bug").await, [2, 1]);
    assert_eq!(list(&f, "&label=docs").await, [2]);
    assert_eq!(list(&f, "&label=none").await, [3]);
    assert_eq!(list(&f, "&label=").await, [3, 2, 1]);
}

#[tokio::test]
async fn the_list_filters_by_assignee_including_none() {
    let f = tracker_fixture(&[]).await;
    three_issues(&f).await;
    assert_eq!(list(&f, "&assignee=alice").await, [1]);
    assert_eq!(list(&f, "&assignee=none").await, [3]);
    assert!(list(&f, "&assignee=carol").await.is_empty());
}

#[tokio::test]
async fn the_list_filters_by_milestone_including_none() {
    let f = tracker_fixture(&[]).await;
    three_issues(&f).await;
    assert_eq!(list(&f, "&milestone=2").await, [2]);
    assert_eq!(list(&f, "&milestone=none").await, [3]);
}

#[tokio::test]
async fn the_list_filters_by_author_and_combines_filters() {
    let f = tracker_fixture(&[]).await;
    three_issues(&f).await;
    assert_eq!(list(&f, "&author=alice").await, [3, 1]);
    assert_eq!(list(&f, "&author=alice&label=bug").await, [1]);
    assert!(list(&f, "&author=bob&milestone=1").await.is_empty());
}

#[tokio::test]
async fn the_list_sorts_by_oldest_and_by_last_update() {
    let f = tracker_fixture(&[]).await;
    for (number, second) in [(1, 30), (2, 10), (3, 20)] {
        seed(
            &f,
            IssueMeta {
                updated_at: format!("2026-02-01T00:00:{second:02}Z"),
                ..issue(number)
            },
        )
        .await;
    }
    assert_eq!(list(&f, "").await, [3, 2, 1]);
    assert_eq!(list(&f, "&sort=newest").await, [3, 2, 1]);
    assert_eq!(list(&f, "&sort=oldest").await, [1, 2, 3]);
    assert_eq!(list(&f, "&sort=updated").await, [1, 3, 2]);
}

#[tokio::test]
async fn the_list_pages_by_25_and_clamps_past_the_last_page() {
    let f = tracker_fixture(&[]).await;
    for number in 1..=60 {
        seed(&f, issue(number)).await;
    }
    assert_eq!(list(&f, "").await, (36..=60).rev().collect::<Vec<_>>());
    assert_eq!(list(&f, "&page=2").await, (11..=35).rev().collect::<Vec<_>>());
    assert_eq!(list(&f, "&page=3").await, (1..=10).rev().collect::<Vec<_>>());
    assert_eq!(list(&f, "&page=99").await, (1..=10).rev().collect::<Vec<_>>());

    let html = page(&f, "&page=2").await.body;
    assert!(html.contains("60 tasks"), "{html}");
    assert!(html.contains("page 2 of 3"), "{html}");
}

#[tokio::test]
async fn a_list_that_fits_one_page_shows_no_pager() {
    let f = tracker_fixture(&[]).await;
    for number in 1..=25 {
        seed(&f, issue(number)).await;
    }
    let html = page(&f, "").await.body;
    assert_eq!(listed(&html).len(), 25);
    assert!(!html.contains(r#"id="issue-pages""#), "{html}");
}

#[tokio::test]
async fn page_links_and_status_tabs_keep_every_other_parameter() {
    let f = tracker_fixture(&[]).await;
    for number in 1..=30 {
        seed(
            &f,
            IssueMeta {
                labels: names(&["bug"]),
                ..issue(number)
            },
        )
        .await;
    }
    let html = page(
        &f,
        "&status=all&q=issue&label=bug&assignee=none&milestone=none&author=alice&sort=oldest",
    )
    .await
    .body;
    let kept = "q=issue&amp;label=bug&amp;assignee=none&amp;author=alice&amp;milestone=none&amp;sort=oldest";
    assert!(
        html.contains(&format!("/team/proj?view=issues&amp;status=all&amp;{kept}&amp;page=2")),
        "{html}"
    );
    // A tab goes back to the first page of the other status.
    assert!(
        html.contains(&format!(r#"/team/proj?view=issues&amp;status=closed&amp;{kept}""#)),
        "{html}"
    );

    let second = page(
        &f,
        "&status=all&q=issue&label=bug&assignee=none&milestone=none&author=alice&sort=oldest&page=2",
    )
    .await
    .body;
    assert_eq!(listed(&second), (26..=30).collect::<Vec<_>>());
    assert!(
        second.contains(&format!("/team/proj?view=issues&amp;status=all&amp;{kept}\"")),
        "the previous link of page 2 is page 1: {second}"
    );
}

#[tokio::test]
async fn malformed_list_parameters_are_a_400() {
    let f = tracker_fixture(&[]).await;
    for query in [
        "&page=0",
        "&page=x",
        "&sort=sideways",
        "&milestone=first",
        "&label=%01",
        "&assignee=a%2Fb",
        "&author=%01",
    ] {
        assert_eq!(page(&f, query).await.status, StatusCode::BAD_REQUEST, "{query}");
    }
}

#[tokio::test]
async fn status_tabs_count_issues_and_rows_carry_colored_label_pills() {
    let f = gitquarry_test_support::tracker_fixture(&[]).await;
    let (mut config, etag) = f.repo.remote.get_repo_config().await.unwrap();
    config.labels.push(gitquarry_core::storage::entities::Label {
        name: "bug".to_string(),
        color: "#d73a4a".to_string(),
    });
    let _ = gitquarry_core::storage::settings::put_repo_config(
        f.ctx.backend().as_ref(),
        f.repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &f.ctx.cipher,
    )
    .await
    .unwrap();
    for title in ["one", "two", "three"] {
        gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, title, "", "alice")
            .await
            .unwrap();
    }
    let _ = gitquarry_tracker::domain::issue::change(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        1,
        "alice",
        gitquarry_tracker::domain::issue::IssueChange::AddLabel("bug"),
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    let _ = gitquarry_tracker::domain::issue::close(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        3,
        "tester",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();

    let app = gitquarry_webui::webui::router(std::sync::Arc::clone(&f.ctx));
    let page = gitquarry_test_support::Session::get_as(&app, "/team/proj?view=issues", None).await;
    assert_eq!(page.status, axum::http::StatusCode::OK, "{}", page.body);
    for tab in ["open (2)", "closed (1)", "all (3)"] {
        assert!(page.body.contains(tab), "{tab}: {}", page.body);
    }
    assert!(
        page.body
            .contains(r##"<span class="decoration" data-label-color="#d73a4a">bug</span>"##),
        "{}",
        page.body
    );

    let none = gitquarry_test_support::Session::get_as(&app, "/team/proj?view=issues&status=closed&q=zzz", None).await;
    assert!(none.body.contains("(no matches)"), "{}", none.body);
}

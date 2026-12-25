#![cfg(feature = "tracker")]
//! The issue list's filter bar: the `q` query syntax, the older parameters
//! folded into it, `me`, quick filters and invalid queries, driven through
//! `webui::router` against a real tracker.

use axum::http::StatusCode;
use gitquarry_test_support::{Page, Session, TrackerFixture, tracker_fixture};
use gitquarry_tracker::storage::issues::{IssueMeta, put_issue};
use std::sync::Arc;

async fn seed(f: &TrackerFixture, number: u64, author: &str, assignees: &[&str], labels: &[&str], title: &str) {
    let issue = IssueMeta {
        number,
        title: title.to_string(),
        author: author.to_string(),
        assignees: assignees.iter().map(|s| (*s).to_string()).collect(),
        labels: labels.iter().map(|s| (*s).to_string()).collect(),
        created_at: "2026-01-01T00:00:00Z".to_string(),
        updated_at: format!("2026-01-01T00:00:{number:02}Z"),
        ..IssueMeta::default()
    };
    let _ = put_issue(f.tracker.backend.as_ref(), &f.tracker.cipher, &f.repo.uid, &issue, None)
        .await
        .unwrap();
}

/// #1 alice's bug assigned to alice; #2 bob's bug+docs assigned to bob;
/// #3 bob's, unassigned.
async fn three(f: &TrackerFixture) {
    seed(f, 1, "alice", &["alice"], &["bug"], "crash on start").await;
    seed(f, 2, "bob", &["bob"], &["bug", "docs"], "typo in guide").await;
    seed(f, 3, "bob", &[], &[], "Crash again").await;
}

async fn get(f: &TrackerFixture, query: &str, cookie: Option<&str>) -> Page {
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    Session::get_as(&app, &format!("/team/proj?view=issues{query}"), cookie).await
}

fn listed(html: &str) -> Vec<u64> {
    html.split("?view=issue&amp;number=")
        .skip(1)
        .filter_map(|rest| rest.split('"').next()?.parse().ok())
        .collect()
}

async fn list(f: &TrackerFixture, query: &str) -> Vec<u64> {
    let page = get(f, query, None).await;
    assert_eq!(page.status, StatusCode::OK, "{query}: {}", page.body);
    listed(&page.body)
}

async fn alice(f: &TrackerFixture) -> String {
    gitquarry_test_support::user(&f.ctx, "alice", false).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    Session::login(&app, "alice").await.cookie
}

#[tokio::test]
async fn q_takes_the_query_syntax() {
    let f = tracker_fixture(&[]).await;
    three(&f).await;
    assert_eq!(list(&f, "&q=label:bug").await, [2, 1]);
    assert_eq!(list(&f, "&q=label:bug+label:docs").await, [2]);
    assert_eq!(list(&f, "&q=no:label").await, [3]);
    assert_eq!(list(&f, "&q=assignee:bob").await, [2]);
    assert_eq!(list(&f, "&q=crash").await, [3, 1]);
    assert_eq!(list(&f, "&q=sort:created-asc").await, [1, 2, 3]);
}

#[tokio::test]
async fn is_in_q_wins_over_the_status_tab_and_the_old_params_fold_in() {
    let f = tracker_fixture(&[]).await;
    three(&f).await;
    assert_eq!(list(&f, "&status=all&q=is:open").await, [3, 2, 1]);
    assert_eq!(list(&f, "&q=is:closed").await, Vec::<u64>::new());
    assert_eq!(list(&f, "&label=bug&q=assignee:bob").await, [2]);
    assert_eq!(list(&f, "&label=bug&q=label:docs").await, [2]);
    assert_eq!(list(&f, "&assignee=none").await, [3]);
}

#[tokio::test]
async fn me_resolves_to_the_logged_in_user() {
    let f = tracker_fixture(&[]).await;
    three(&f).await;
    let cookie = alice(&f).await;
    let page = get(&f, "&q=assignee:me", Some(&cookie)).await;
    assert_eq!(listed(&page.body), [1], "{}", page.body);
    let page = get(&f, "&assignee=me", Some(&cookie)).await;
    assert_eq!(listed(&page.body), [1], "{}", page.body);
}

#[tokio::test]
async fn me_without_a_session_says_so_instead_of_listing_nothing() {
    let f = tracker_fixture(&[]).await;
    three(&f).await;
    let page = get(&f, "&q=assignee:me", None).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains(r#"id="issue-query-error""#), "{}", page.body);
    assert!(page.body.contains("only works when logged in"), "{}", page.body);
    assert!(listed(&page.body).is_empty());
}

#[tokio::test]
async fn an_invalid_query_is_reported_and_the_input_survives() {
    let f = tracker_fixture(&[]).await;
    three(&f).await;
    let page = get(&f, "&q=bogus:%3Cb%3Ex%3C/b%3E+label:bug", None).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains(r#"id="issue-query-error""#), "{}", page.body);
    assert!(page.body.contains("unknown key `bogus`"), "{}", page.body);
    assert!(
        page.body.contains(r#"value="bogus:&lt;b&gt;x&lt;/b&gt; label:bug""#),
        "{}",
        page.body
    );
    assert!(!page.body.contains("<b>x</b>"));
    assert!(listed(&page.body).is_empty());

    let es = get(&f, "&q=bogus:1", Some("locale=es")).await;
    assert!(
        es.body
            .contains("consulta no valida: en el byte 0: clave desconocida `bogus`"),
        "{}",
        es.body
    );
}

#[tokio::test]
async fn quick_filters_need_a_session_and_toggle() {
    let f = tracker_fixture(&[]).await;
    three(&f).await;
    let anonymous = get(&f, "", None).await;
    assert!(!anonymous.body.contains(r#"id="issue-quick-filters""#));

    let cookie = alice(&f).await;
    let page = get(&f, "", Some(&cookie)).await;
    assert!(
        page.body
            .contains(r#"href="/team/proj?view=issues&amp;status=open&amp;q=assignee%3Ame""#),
        "{}",
        page.body
    );
    assert!(
        page.body
            .contains(r#"href="/team/proj?view=issues&amp;status=open&amp;q=author%3Aalice""#),
        "{}",
        page.body
    );
    let on = get(&f, "&q=assignee:me", Some(&cookie)).await;
    assert!(on.body.contains(r#"id="issue-active-filter""#), "{}", on.body);
    assert!(on.body.contains("is:open assignee:me"), "{}", on.body);
    assert!(on.body.contains(r#"aria-pressed="true""#));
}

#[tokio::test]
async fn tab_links_keep_q_without_its_state() {
    let f = tracker_fixture(&[]).await;
    three(&f).await;
    let page = get(&f, "&q=is:closed+label:bug", None).await;
    assert!(page.body.contains("status=open&amp;q=label%3Abug"), "{}", page.body);
}

#[tokio::test]
async fn q_names_a_milestone_by_its_title_or_number() {
    let f = tracker_fixture(&[]).await;
    let milestone = gitquarry_tracker::domain::milestone::create(&f.tracker, &f.target, "v1.0", "", "", "")
        .await
        .unwrap();
    let issue = IssueMeta {
        number: 4,
        title: "planned".to_string(),
        author: "alice".to_string(),
        milestone: Some(milestone.number),
        ..IssueMeta::default()
    };
    let _ = put_issue(f.tracker.backend.as_ref(), &f.tracker.cipher, &f.repo.uid, &issue, None)
        .await
        .unwrap();
    three(&f).await;
    assert_eq!(list(&f, "&q=milestone:v1.0").await, [4]);
    assert_eq!(list(&f, &format!("&q=milestone:{}", milestone.number)).await, [4]);
    assert_eq!(list(&f, "&q=no:milestone").await, [3, 2, 1]);
    assert!(list(&f, "&q=milestone:v2.0").await.is_empty());
}

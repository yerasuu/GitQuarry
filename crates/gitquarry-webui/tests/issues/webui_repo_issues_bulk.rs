#![cfg(feature = "tracker")]
//! Bulk label, assignee and milestone changes from the issue list, driven
//! through `webui::router` against a real tracker and core: each issue is
//! changed on its own and the redirect reports which ones weren't.

use axum::http::StatusCode;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Session, TrackerFixture, tracker_fixture};
use gitquarry_tracker::domain::{issue, milestone};
use std::sync::Arc;

async fn developer_session(f: &TrackerFixture) -> (axum::Router, Session) {
    gitquarry_test_support::user(&f.ctx, "carol", false).await;
    let _ = user::set_repo_perm(&f.ctx, "carol", "team/proj", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, "carol").await;
    (app, session)
}

async fn with_labels(f: &TrackerFixture, labels: &[&str]) {
    let (mut config, etag) = f.repo.remote.get_repo_config().await.unwrap();
    config
        .labels
        .extend(labels.iter().map(|name| gitquarry_core::storage::entities::Label {
            name: (*name).to_string(),
            color: "#d73a4a".to_string(),
        }));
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

async fn issues(f: &TrackerFixture, count: usize) {
    for i in 0..count {
        issue::create(&f.tracker, &f.target, &format!("issue {i}"), "", "alice")
            .await
            .unwrap();
    }
}

async fn bulk(app: &axum::Router, session: &Session, action: &[(&str, &str)], numbers: &[u64]) -> Page {
    let numbers: Vec<String> = numbers.iter().map(u64::to_string).collect();
    let mut fields = vec![("repo", "team/proj")];
    fields.extend_from_slice(action);
    fields.extend(numbers.iter().map(|n| ("numbers", n.as_str())));
    session.post(app, "/_issues/bulk", &fields).await
}

/// The flash the redirect parks for the list: whether it is an ok one, and
/// its text.
fn flash(page: &Page) -> (bool, String) {
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(page.location(), "/team/proj?view=issues");
    let cookie = page.cookie("gq_flash");
    let value = cookie.trim_start_matches("gq_flash=");
    let (tag, encoded) = value.split_at(1);
    let text: String = form_urlencoded::parse(format!("x={encoded}").as_bytes())
        .map(|(_, v)| v.into_owned())
        .collect();
    (tag == "o", text)
}

async fn stored(f: &TrackerFixture, number: u64) -> gitquarry_tracker::storage::issues::IssueMeta {
    issue::get_unfiltered(&f.tracker, &f.target, number)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn bulk_adds_and_removes_a_label_on_every_selected_issue() {
    let f = tracker_fixture(&[]).await;
    with_labels(&f, &["bug"]).await;
    issues(&f, 3).await;
    let (app, carol) = developer_session(&f).await;

    let page = bulk(&app, &carol, &[("action", "add_label"), ("label", "bug")], &[1, 3]).await;
    assert_eq!(flash(&page), (true, "applied to 2 of 2 tasks".to_string()));
    assert_eq!(stored(&f, 1).await.labels, ["bug"]);
    assert!(stored(&f, 2).await.labels.is_empty());
    assert_eq!(stored(&f, 3).await.labels, ["bug"]);

    let page = bulk(
        &app,
        &carol,
        &[("action", "remove_label"), ("label", "bug")],
        &[1, 2, 3],
    )
    .await;
    assert!(flash(&page).0);
    for number in 1..=3 {
        assert!(stored(&f, number).await.labels.is_empty(), "#{number}");
    }
}

#[tokio::test]
async fn bulk_sets_and_clears_the_assignee() {
    let f = tracker_fixture(&[]).await;
    issues(&f, 2).await;
    gitquarry_test_support::user(&f.ctx, "bob", false).await;
    let _ = user::set_repo_perm(&f.ctx, "bob", "team/proj", Some(Permission::Reporter), Locale::En)
        .await
        .unwrap();
    let (app, carol) = developer_session(&f).await;

    let page = bulk(
        &app,
        &carol,
        &[("action", "set_assignee"), ("assignee", "bob")],
        &[1, 2],
    )
    .await;
    assert!(flash(&page).0);
    assert_eq!(stored(&f, 2).await.assignees, ["bob"]);

    let page = bulk(&app, &carol, &[("action", "set_assignee"), ("assignee", "")], &[1, 2]).await;
    assert!(flash(&page).0);
    assert!(stored(&f, 1).await.assignees.is_empty());
}

#[tokio::test]
async fn bulk_reports_each_issue_it_could_not_change_and_changes_the_rest() {
    let f = tracker_fixture(&[]).await;
    issues(&f, 3).await;
    let open = milestone::create(&f.tracker, &f.target, "v1", "", "", "")
        .await
        .unwrap()
        .number;
    let closed = milestone::create(&f.tracker, &f.target, "v0", "", "", "")
        .await
        .unwrap()
        .number;
    let _ = milestone::close(&f.tracker, &f.target, closed, Locale::En)
        .await
        .unwrap();
    let (app, carol) = developer_session(&f).await;

    let page = bulk(
        &app,
        &carol,
        &[("action", "set_milestone"), ("milestone", &open.to_string())],
        &[1, 2, 99],
    )
    .await;
    let (ok, text) = flash(&page);
    assert!(!ok, "{text}");
    assert!(
        text.starts_with("applied to 2 of 3 tasks; not applied: #99 ("),
        "{text}"
    );
    assert_eq!(stored(&f, 1).await.milestone, Some(open));
    assert_eq!(stored(&f, 2).await.milestone, Some(open));

    let page = bulk(
        &app,
        &carol,
        &[("action", "set_milestone"), ("milestone", &closed.to_string())],
        &[1, 3],
    )
    .await;
    let (ok, text) = flash(&page);
    assert!(!ok, "{text}");
    assert!(text.contains("#1 ("), "{text}");
    assert!(text.contains("#3 ("), "{text}");
    assert_eq!(stored(&f, 1).await.milestone, Some(open));
}

/// The assignee field must not tell an existing account with no stake in the
/// repo from one that doesn't exist: both fail with the same words.
#[tokio::test]
async fn an_assignee_without_a_grant_fails_like_one_that_does_not_exist() {
    let f = tracker_fixture(&[]).await;
    issues(&f, 1).await;
    gitquarry_test_support::user(&f.ctx, "stranger", false).await;
    let (app, carol) = developer_session(&f).await;
    let mut texts = Vec::new();
    for name in ["stranger", "ghost"] {
        let page = bulk(&app, &carol, &[("action", "set_assignee"), ("assignee", name)], &[1]).await;
        let (ok, text) = flash(&page);
        assert!(!ok, "{name}: {text}");
        texts.push(text.replace(name, "<name>"));
    }
    assert_eq!(texts[0], texts[1]);
    assert!(stored(&f, 1).await.assignees.is_empty());
}

#[tokio::test]
async fn bulk_refuses_a_bad_action_or_value_before_touching_any_issue() {
    let f = tracker_fixture(&[]).await;
    issues(&f, 1).await;
    let (app, carol) = developer_session(&f).await;
    for action in [
        vec![("action", "explode")],
        vec![("action", "add_label")],
        vec![("action", "add_label"), ("label", "\u{1}")],
        vec![("action", "set_assignee"), ("assignee", "a/b")],
        vec![("action", "set_milestone"), ("milestone", "first")],
    ] {
        let page = bulk(&app, &carol, &action, &[1]).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{action:?}: {}", page.body);
    }
    assert!(stored(&f, 1).await.labels.is_empty());
}

#[tokio::test]
async fn bulk_refuses_a_field_change_over_the_selection_cap() {
    let f = tracker_fixture(&[]).await;
    with_labels(&f, &["bug"]).await;
    let (app, carol) = developer_session(&f).await;
    let numbers: Vec<u64> = (1..=101).collect();
    let page = bulk(&app, &carol, &[("action", "add_label"), ("label", "bug")], &numbers).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
}

#[tokio::test]
async fn bulk_field_changes_need_developer_on_the_repo() {
    let f = tracker_fixture(&[]).await;
    with_labels(&f, &["bug"]).await;
    issue::create(&f.tracker, &f.target, "mine", "", "dave").await.unwrap();
    gitquarry_test_support::user(&f.ctx, "dave", false).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let dave = Session::login(&app, "dave").await;
    let page = bulk(&app, &dave, &[("action", "add_label"), ("label", "bug")], &[1]).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert!(stored(&f, 1).await.labels.is_empty());
}

#[tokio::test]
async fn the_list_offers_the_bulk_field_actions_to_a_developer() {
    let f = tracker_fixture(&[]).await;
    with_labels(&f, &["bug"]).await;
    issues(&f, 1).await;
    let (app, carol) = developer_session(&f).await;
    let page = Session::get_as(&app, "/team/proj?view=issues", Some(&carol.cookie)).await;
    for action in ["add_label", "remove_label", "set_assignee", "set_milestone"] {
        assert!(
            page.body.contains(&format!(r#"value="{action}""#)),
            "{action}: {}",
            page.body
        );
    }
}

#[tokio::test]
async fn bulk_sets_and_clears_priority_and_kind() {
    let f = tracker_fixture(&[]).await;
    issues(&f, 2).await;
    let (app, carol) = developer_session(&f).await;

    for action in [
        [("action", "set_priority"), ("priority", "high")],
        [("action", "set_kind"), ("kind", "bug")],
    ] {
        let page = bulk(&app, &carol, &action, &[1, 2]).await;
        assert_eq!(flash(&page), (true, "applied to 2 of 2 tasks".to_string()));
    }
    for number in 1..=2 {
        let issue = stored(&f, number).await;
        assert_eq!(issue.priority.as_deref(), Some("high"), "#{number}");
        assert_eq!(issue.kind.as_deref(), Some("bug"), "#{number}");
    }

    let page = bulk(&app, &carol, &[("action", "set_priority"), ("priority", "")], &[1]).await;
    assert!(flash(&page).0);
    assert_eq!(stored(&f, 1).await.priority, None);
    assert_eq!(stored(&f, 1).await.kind.as_deref(), Some("bug"));
    assert_eq!(stored(&f, 2).await.priority.as_deref(), Some("high"));
}

/// A malformed id is refused outright; one the repo doesn't list is tracker's
/// to refuse, issue by issue.
#[tokio::test]
async fn bulk_refuses_a_priority_or_kind_the_repo_does_not_have() {
    let f = tracker_fixture(&[]).await;
    issues(&f, 1).await;
    let (app, carol) = developer_session(&f).await;

    for action in [
        [("action", "set_priority"), ("priority", "Not An Id")],
        [("action", "set_kind"), ("kind", "Not An Id")],
    ] {
        let page = bulk(&app, &carol, &action, &[1]).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{action:?}: {}", page.body);
    }
    for action in [
        [("action", "set_priority"), ("priority", "whenever")],
        [("action", "set_kind"), ("kind", "chore")],
    ] {
        let page = bulk(&app, &carol, &action, &[1]).await;
        let (ok, text) = flash(&page);
        assert!(!ok, "{action:?}: {text}");
        assert!(text.contains("#1 ("), "{text}");
    }
    let issue = stored(&f, 1).await;
    assert_eq!((issue.priority, issue.kind), (None, None));
}

#[tokio::test]
async fn bulk_priority_needs_developer() {
    let f = tracker_fixture(&[]).await;
    issues(&f, 1).await;
    gitquarry_test_support::user(&f.ctx, "rita", false).await;
    let _ = user::set_repo_perm(&f.ctx, "rita", "team/proj", Some(Permission::Reporter), Locale::En)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let rita = Session::login(&app, "rita").await;

    let page = bulk(&app, &rita, &[("action", "set_priority"), ("priority", "high")], &[1]).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert_eq!(stored(&f, 1).await.priority, None);
}

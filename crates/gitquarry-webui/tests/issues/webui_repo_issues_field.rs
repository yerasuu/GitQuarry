#![cfg(feature = "tracker")]
//! The issue page's sidebar pickers: each posts one field to
//! `/_issues/field`, driven through `webui::router` against a real tracker
//! and core.

use axum::http::StatusCode;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, TrackerFixture, tracker_fixture};
use gitquarry_tracker::domain::issue;
use gitquarry_wire::tracker::Viewer;
use std::sync::Arc;

async fn session_for(f: &TrackerFixture, name: &str, perm: Option<Permission>) -> (axum::Router, Session) {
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

async fn new_issue(f: &TrackerFixture) -> u64 {
    issue::create(&f.tracker, &f.target, "title", "body", "alice")
        .await
        .unwrap()
        .number
}

async fn stored(f: &TrackerFixture, number: u64) -> gitquarry_tracker::storage::issues::IssueMeta {
    issue::get_unfiltered(&f.tracker, &f.target, number)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn the_label_picker_replaces_the_labels_and_leaves_the_rest_alone() {
    let f = tracker_fixture(&[]).await;
    with_labels(&f, &["bug", "docs"]).await;
    let (app, carol) = session_for(&f, "carol", Some(Permission::Developer)).await;
    let number = new_issue(&f).await;
    let n = number.to_string();

    let page = carol
        .post(
            &app,
            "/_issues/field",
            &[
                ("repo", "team/proj"),
                ("number", &n),
                ("field", "labels"),
                ("label", "bug"),
                ("label", "docs"),
            ],
        )
        .await;
    assert!(page.status.is_redirection(), "{}: {}", page.status, page.body);
    let issue = stored(&f, number).await;
    assert_eq!(issue.labels, ["bug", "docs"]);
    assert_eq!((issue.title.as_str(), issue.body.as_str()), ("title", "body"));

    let page = carol
        .post(
            &app,
            "/_issues/field",
            &[("repo", "team/proj"), ("number", &n), ("field", "labels")],
        )
        .await;
    assert!(page.status.is_redirection(), "{}", page.body);
    assert!(stored(&f, number).await.labels.is_empty());
}

#[tokio::test]
async fn an_unknown_label_is_refused_and_nothing_is_written() {
    let f = tracker_fixture(&[]).await;
    with_labels(&f, &["bug"]).await;
    let (app, carol) = session_for(&f, "carol", Some(Permission::Developer)).await;
    let number = new_issue(&f).await;
    let page = carol
        .post(
            &app,
            "/_issues/field",
            &[
                ("repo", "team/proj"),
                ("number", &number.to_string()),
                ("field", "labels"),
                ("label", "nope"),
            ],
        )
        .await;
    assert!(page.status.is_client_error(), "{}: {}", page.status, page.body);
    assert!(stored(&f, number).await.labels.is_empty());
}

#[tokio::test]
async fn priority_kind_estimate_assignees_and_milestone_each_save_alone() {
    let f = tracker_fixture(&[]).await;
    let (app, carol) = session_for(&f, "carol", Some(Permission::Developer)).await;
    gitquarry_test_support::user(&f.ctx, "bob", false).await;
    let _ = user::set_repo_perm(&f.ctx, "bob", "team/proj", Some(Permission::Reporter), Locale::En)
        .await
        .unwrap();
    let milestone = gitquarry_tracker::domain::milestone::create(&f.tracker, &f.target, "v1", "", "", "")
        .await
        .unwrap()
        .number;
    let number = new_issue(&f).await;
    let n = number.to_string();
    let m = milestone.to_string();

    for extra in [
        ("priority", "urgent"),
        ("kind", "bug"),
        ("estimate", "8"),
        ("assignees", "bob"),
        ("milestone", m.as_str()),
    ] {
        let page = carol
            .post(
                &app,
                "/_issues/field",
                &[("repo", "team/proj"), ("number", &n), ("field", extra.0), extra],
            )
            .await;
        assert!(page.status.is_redirection(), "{}: {}", page.status, page.body);
    }
    let issue = stored(&f, number).await;
    assert_eq!(issue.priority.as_deref(), Some("urgent"));
    assert_eq!(issue.kind.as_deref(), Some("bug"));
    assert_eq!(issue.estimate, Some(8));
    assert_eq!(issue.assignees, ["bob"]);
    assert_eq!(issue.milestone, Some(milestone));

    let page = carol
        .post(
            &app,
            "/_issues/field",
            &[
                ("repo", "team/proj"),
                ("number", &n),
                ("field", "priority"),
                ("priority", ""),
            ],
        )
        .await;
    assert!(page.status.is_redirection(), "{}", page.body);
    assert_eq!(stored(&f, number).await.priority, None);
}

#[tokio::test]
async fn a_bad_field_or_value_is_a_400_and_a_stranger_is_refused() {
    let f = tracker_fixture(&[]).await;
    let (app, carol) = session_for(&f, "carol", Some(Permission::Developer)).await;
    let (_, mallory) = session_for(&f, "mallory", None).await;
    let number = new_issue(&f).await;
    let n = number.to_string();

    for fields in [
        vec![("field", "title"), ("title", "hijacked")],
        vec![("field", "estimate"), ("estimate", "lots")],
        vec![("field", "milestone"), ("milestone", "x")],
    ] {
        let mut all = vec![("repo", "team/proj"), ("number", n.as_str())];
        all.extend(fields);
        let page = carol.post(&app, "/_issues/field", &all).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    }
    let page = mallory
        .post(
            &app,
            "/_issues/field",
            &[
                ("repo", "team/proj"),
                ("number", &n),
                ("field", "kind"),
                ("kind", "bug"),
            ],
        )
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert_eq!(stored(&f, number).await.kind, None);
}

async fn issue_page(app: &axum::Router, session: Option<&Session>, number: u64) -> String {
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
async fn the_sidebar_shows_colored_labels_and_offers_pickers_only_to_who_can_manage() {
    let f = tracker_fixture(&[]).await;
    with_labels(&f, &["bug", "docs"]).await;
    let (app, carol) = session_for(&f, "carol", Some(Permission::Developer)).await;
    let number = new_issue(&f).await;
    let _ = issue::change(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        number,
        "alice",
        issue::IssueChange::AddLabel("bug"),
        Locale::En,
    )
    .await
    .unwrap();

    let html = issue_page(&app, Some(&carol), number).await;
    assert!(html.contains(r##"<aside class="issue-sidebar""##), "{html}");
    assert!(
        html.contains(r##"<span class="decoration" data-label-color="#d73a4a">bug</span>"##),
        "{html}"
    );
    assert!(html.contains(r#"action="/_issues/field""#), "{html}");
    assert!(
        html.contains(r#"<input type="checkbox" name="label" value="bug" checked>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<input type="checkbox" name="label" value="docs">"#),
        "{html}"
    );
    assert!(html.contains("data-label-swatch="), "{html}");

    let anonymous = issue_page(&app, None, number).await;
    assert!(anonymous.contains(r##"data-label-color="#d73a4a""##), "{anonymous}");
    assert!(!anonymous.contains("/_issues/field"), "{anonymous}");
}

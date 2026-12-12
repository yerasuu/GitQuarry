#![cfg(feature = "tracker")]
//! An issue's priority and kind on the issue pages and forms, driven through
//! `webui::router` against a real tracker and core.

use axum::http::StatusCode;
use gitquarry_core::domain::issue_fields::IssueField;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, TrackerFixture, tracker_fixture};
use gitquarry_tracker::domain::issue::{self, IssueFields};
use std::collections::BTreeSet;
use std::sync::Arc;

async fn issue_with(f: &TrackerFixture, title: &str, priority: Option<&str>, kind: Option<&str>) -> u64 {
    issue::create_with_fields(
        &f.tracker,
        &f.target,
        title,
        "b",
        "alice",
        IssueFields { priority, kind },
        Locale::En,
    )
    .await
    .unwrap()
    .number
}

async fn fields_of(f: &TrackerFixture, number: u64) -> (Option<String>, Option<String>) {
    let issue = issue::get(&f.tracker, &f.target, number).await.unwrap().unwrap();
    (issue.priority, issue.kind)
}

async fn alice(f: &TrackerFixture) -> (axum::Router, Session) {
    gitquarry_test_support::user(&f.ctx, "alice", false).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, "alice").await;
    (app, session)
}

async fn page(app: &axum::Router, session: Option<&Session>, path: &str) -> String {
    let page = Session::get_as(app, path, session.map(|s| s.cookie.as_str())).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    page.body
}

#[tokio::test]
async fn the_new_issue_form_offers_the_default_priorities_and_kinds() {
    let f = tracker_fixture(&[]).await;
    let (app, alice) = alice(&f).await;
    let html = page(&app, Some(&alice), "/team/proj?view=new_issue").await;
    assert!(
        html.contains(r#"<select id="issue-priority" name="priority">"#),
        "{html}"
    );
    assert!(html.contains(r#"<option value="urgent">Urgent</option>"#), "{html}");
    assert!(html.contains(r#"<option value="" selected>(none)</option>"#), "{html}");
    assert!(html.contains(r#"<option value="task">Task</option>"#), "{html}");
}

#[tokio::test]
async fn creating_an_issue_with_a_priority_and_kind_stores_both() {
    let f = tracker_fixture(&[]).await;
    let (app, alice) = alice(&f).await;
    let page = alice
        .post(
            &app,
            "/_issues",
            &[
                ("repo", "team/proj"),
                ("title", "Crash"),
                ("body", "b"),
                ("priority", "high"),
                ("kind", "bug"),
            ],
        )
        .await;
    assert!(page.status.is_redirection(), "{}: {}", page.status, page.body);
    assert_eq!(
        fields_of(&f, 1).await,
        (Some("high".to_string()), Some("bug".to_string()))
    );
}

#[tokio::test]
async fn an_unknown_priority_on_create_redisplays_the_form_with_the_reason() {
    let f = tracker_fixture(&[]).await;
    let (app, alice) = alice(&f).await;
    let page = alice
        .post(
            &app,
            "/_issues",
            &[
                ("repo", "team/proj"),
                ("title", "Crash"),
                ("body", "b"),
                ("priority", "p9"),
                ("kind", "bug"),
            ],
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("no such priority &quot;p9&quot;"), "{}", page.body);
    assert!(page.body.contains(r#"value="Crash""#), "{}", page.body);
    assert!(
        page.body.contains(r#"<option value="bug" selected>Bug</option>"#),
        "{}",
        page.body
    );
    assert!(
        issue::get(&f.tracker, &f.target, 1).await.unwrap().is_none(),
        "nothing created"
    );
}

#[tokio::test]
async fn the_edit_form_round_trips_priority_and_kind() {
    let f = tracker_fixture(&[]).await;
    let number = issue_with(&f, "Bug", None, None).await;
    let (app, alice) = alice(&f).await;
    let number_field = number.to_string();
    let edit = |priority: &'static str, kind: &'static str| {
        let (app, alice, number_field) = (app.clone(), &alice, number_field.clone());
        async move {
            alice
                .post(
                    &app,
                    "/_issues/edit",
                    &[
                        ("repo", "team/proj"),
                        ("number", &number_field),
                        ("title", "Bug"),
                        ("body", "b"),
                        ("priority", priority),
                        ("kind", kind),
                    ],
                )
                .await
        }
    };

    let resp = edit("urgent", "feature").await;
    assert!(resp.status.is_redirection(), "{}: {}", resp.status, resp.body);
    assert_eq!(
        fields_of(&f, number).await,
        (Some("urgent".to_string()), Some("feature".to_string()))
    );
    let html = page(&app, Some(&alice), &format!("/team/proj?view=issue&number={number}")).await;
    assert!(
        html.contains(r#"<option value="urgent" selected>Urgent</option>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<option value="feature" selected>Feature</option>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<span class="badge warn issue-priority" title="priority">Urgent</span>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<span class="badge info issue-kind" title="kind">Feature</span>"#),
        "{html}"
    );

    let resp = edit("", "").await;
    assert!(resp.status.is_redirection(), "{}: {}", resp.status, resp.body);
    assert_eq!(fields_of(&f, number).await, (None, None));
    let html = page(&app, Some(&alice), &format!("/team/proj?view=issue&number={number}")).await;
    assert!(!html.contains("badge warn issue-priority"), "{html}");
}

#[tokio::test]
async fn the_issues_list_shows_priority_and_kind_badges() {
    let f = tracker_fixture(&[]).await;
    issue_with(&f, "Crash", Some("urgent"), Some("bug")).await;
    issue_with(&f, "Plain", None, None).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let html = page(&app, None, "/team/proj?view=issues").await;
    assert!(
        html.contains(r#"Crash</a> <span class="badge warn issue-priority" title="priority">Urgent</span> <span class="badge info issue-kind" title="kind">Bug</span>"#),
        "{html}"
    );
    assert!(html.contains("Plain</a></td>"), "{html}");
}

/// The repo's own names show once it saves its own lists; an id the issue
/// holds that has since left the list shows bare and stays selected.
#[tokio::test]
async fn a_custom_name_shows_and_a_removed_id_shows_bare() {
    let f = tracker_fixture(&[]).await;
    let number = issue_with(&f, "Bug", Some("low"), Some("bug")).await;
    gitquarry_core::domain::issue_fields::set_choices(
        &f.ctx,
        &f.repo,
        IssueField::Priority,
        "p0 | Drop everything\np1 | Soon",
        &BTreeSet::new(),
        Locale::En,
    )
    .await
    .unwrap();
    gitquarry_core::domain::issue_fields::set_choices(
        &f.ctx,
        &f.repo,
        IssueField::Kind,
        "bug | Defect",
        &BTreeSet::new(),
        Locale::En,
    )
    .await
    .unwrap();
    let (app, alice) = alice(&f).await;
    let html = page(&app, Some(&alice), &format!("/team/proj?view=issue&number={number}")).await;
    assert!(
        html.contains(r#"<span class="badge warn issue-priority" title="priority">low</span>"#),
        "{html}"
    );
    assert!(html.contains(r#"<option value="low" selected>low</option>"#), "{html}");
    assert!(
        html.contains(r#"<option value="p0">Drop everything</option>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<span class="badge info issue-kind" title="kind">Defect</span>"#),
        "{html}"
    );
}

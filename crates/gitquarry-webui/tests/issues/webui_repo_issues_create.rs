#![cfg(feature = "tracker")]
//! The new-issue form with every field, and "create and add another", driven
//! through `webui::router` against a real tracker and core.

use axum::http::StatusCode;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Session, TrackerFixture, tracker_fixture};
use gitquarry_tracker::domain::{issue, milestone};
use gitquarry_tracker::storage::issues::IssueMeta;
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

/// A repo with the label `bug` and the milestone `<b>v1`, and `carol`, a
/// developer of it, signed in.
async fn setup() -> (TrackerFixture, axum::Router, Session) {
    let f = tracker_fixture(&[]).await;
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
    milestone::create(&f.tracker, &f.target, "<b>v1", "", "", "")
        .await
        .unwrap();
    let (app, carol) = session_for(&f, "carol", Some(Permission::Developer)).await;
    (f, app, carol)
}

async fn get(app: &axum::Router, session: &Session, query: &str) -> String {
    let page = session.get(app, &format!("/team/proj?{query}")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    page.body
}

async fn post(app: &axum::Router, session: &Session, fields: &[(&str, &str)]) -> Page {
    let fields: Vec<(&str, &str)> = std::iter::once(("repo", "team/proj"))
        .chain(fields.iter().copied())
        .collect();
    session.post(app, "/_issues", &fields).await
}

async fn stored(f: &TrackerFixture, number: u64) -> Option<IssueMeta> {
    issue::get_unfiltered(&f.tracker, &f.target, number).await.unwrap()
}

const ALL_FIELDS: [(&str, &str); 9] = [
    ("title", "Full"),
    ("body", "text"),
    ("kind", "subtask"),
    ("priority", "high"),
    ("assignees", "carol"),
    ("label", "bug"),
    ("milestone", "1"),
    ("estimate", "3"),
    ("parent", "#1"),
];

#[tokio::test]
async fn the_form_offers_every_field_and_starts_from_the_parent_it_was_opened_for() {
    let (f, app, carol) = setup().await;
    let page = post(&app, &carol, &[("title", "Parent"), ("kind", "task")]).await;
    assert!(page.status.is_redirection(), "{}", page.body);

    let issue_page = get(&app, &carol, "view=issue&number=1").await;
    assert!(
        issue_page.contains(r#"href="/team/proj?view=new_issue&amp;parent=1""#),
        "{issue_page}"
    );
    let html = get(&app, &carol, "view=new_issue&parent=1&milestone=1").await;
    for name in [
        "title",
        "body",
        "kind",
        "priority",
        "assignees",
        "assign_me",
        "label",
        "milestone",
        "estimate",
        "parent",
        "another",
    ] {
        assert!(html.contains(&format!(r#"name="{name}""#)), "{name}: {html}");
    }
    assert!(html.contains(r#"name="parent" value="1""#), "{html}");
    assert!(html.contains(r#"<option value="subtask" selected>"#), "{html}");
    assert!(html.contains("&lt;b&gt;v1") && !html.contains("<b>v1"), "{html}");
    assert!(html.contains(r#"<option value="1" selected>"#), "{html}");

    let junk = get(
        &app,
        &carol,
        "view=new_issue&parent=%22%3E%3Cscript%3E&kind=%3Cscript%3E",
    )
    .await;
    assert!(
        !junk.contains("<script>alert") && !junk.contains("\"><script>"),
        "{junk}"
    );
    assert!(junk.contains(r#"name="parent" value="""#), "{junk}");

    let anonymous = Session::get_as(&app, "/team/proj?view=new_issue", None).await;
    assert!(!anonymous.body.contains("assign_me"), "{}", anonymous.body);
    drop(f);
}

#[tokio::test]
async fn an_issue_is_filed_with_every_field_in_one_go() {
    let (f, app, carol) = setup().await;
    post(&app, &carol, &[("title", "Parent"), ("kind", "task")]).await;

    let page = post(&app, &carol, &ALL_FIELDS).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert!(page.location().ends_with("number=2"), "{}", page.location());
    let issue = stored(&f, 2).await.unwrap();
    assert_eq!(issue.labels, ["bug"]);
    assert_eq!(issue.assignees, ["carol"]);
    assert_eq!(
        (issue.milestone, issue.estimate, issue.parent),
        (Some(1), Some(3), Some(1))
    );
    assert_eq!(issue.kind.as_deref(), Some("subtask"));
    assert_eq!(issue.priority.as_deref(), Some("high"));
    let listed = milestone::list(&f.tracker, &f.target).await.unwrap();
    assert_eq!(listed.items[0].open_issues, 1);

    let page = post(&app, &carol, &[("title", "Mine"), ("assign_me", "1")]).await;
    assert!(page.status.is_redirection(), "{}", page.body);
    assert_eq!(stored(&f, 3).await.unwrap().assignees, ["carol"]);
}

#[tokio::test]
async fn create_and_add_another_keeps_the_kind_parent_and_milestone() {
    let (f, app, carol) = setup().await;
    post(&app, &carol, &[("title", "Parent"), ("kind", "task")]).await;

    let fields: Vec<(&str, &str)> = ALL_FIELDS.into_iter().chain([("another", "1")]).collect();
    let page = post(&app, &carol, &fields).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(
        page.location(),
        "/team/proj?view=new_issue&kind=subtask&parent=1&milestone=1"
    );
    let flash = page.cookie("gq_flash");
    assert!(flash.starts_with("gq_flash=o"), "{flash}");
    assert!(stored(&f, 2).await.is_some());
}

#[tokio::test]
async fn a_refused_form_keeps_what_was_typed_and_files_nothing() {
    let (f, app, carol) = setup().await;
    for (field, value, reason) in [
        ("label", "nope", "nope"),
        ("assignees", "nobody", "nobody"),
        ("estimate", "soon", "soon"),
        ("parent", "9", "9"),
    ] {
        let page = post(&app, &carol, &[("title", "<i>kept"), (field, value)]).await;
        assert!(
            page.body.contains(r#"class="alert alert-err""#),
            "{field}: {}",
            page.body
        );
        assert!(page.body.contains(reason), "{field}: {}", page.body);
        assert!(page.body.contains(r#"value="&lt;i&gt;kept""#), "{field}: {}", page.body);
    }
    assert!(stored(&f, 1).await.is_none());
}

/// As the subtask forms: only who can edit an issue files another under it.
#[tokio::test]
async fn filing_under_a_parent_needs_the_right_to_edit_it() {
    let (f, app, carol) = setup().await;
    post(&app, &carol, &[("title", "Parent")]).await;
    let (app, mallory) = session_for(&f, "mallory", None).await;

    let page = post(&app, &mallory, &[("title", "Child"), ("parent", "1")]).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert!(stored(&f, 2).await.is_none());
}

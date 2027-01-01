#![cfg(feature = "tracker")]
//! The issue, comment and milestone edit forms carry the version they were
//! rendered with, so a save made after someone else's goes back to the page
//! with a notice instead of silently undoing it. Driven through
//! `webui::router` against a real tracker.

use axum::http::StatusCode;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Session, TrackerFixture, tracker_fixture};
use gitquarry_tracker::domain::{issue, milestone};
use gitquarry_wire::tracker::Viewer;
use std::sync::Arc;

async fn developer_session(f: &TrackerFixture) -> (axum::Router, Session) {
    gitquarry_test_support::user(&f.ctx, "alice", false).await;
    let _ = user::set_repo_perm(&f.ctx, "alice", "team/proj", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, "alice").await;
    (app, session)
}

/// Every hidden `version` field on the page, in document order, unescaped.
fn rendered_versions(html: &str) -> Vec<String> {
    let marker = r#"name="version" value=""#;
    html.match_indices(marker)
        .map(|(at, _)| {
            let rest = &html[at + marker.len()..];
            rest[..rest.find('"').unwrap()]
                .replace("&quot;", "\"")
                .replace("&#39;", "'")
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&amp;", "&")
        })
        .collect()
}

async fn page_versions(app: &axum::Router, session: &Session, query: &str) -> Vec<String> {
    let page = session.get(app, &format!("/team/proj?{query}")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    rendered_versions(&page.body)
}

/// The error flash a redirect parks for the page it goes back to.
fn error_flash(page: &Page, to: &str) -> String {
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(page.location(), to);
    let cookie = page.cookie("gq_flash");
    let value = cookie.trim_start_matches("gq_flash=");
    let (tag, encoded) = value.split_at(1);
    assert_eq!(tag, "e", "{value}");
    form_urlencoded::parse(format!("x={encoded}").as_bytes())
        .map(|(_, v)| v.into_owned())
        .collect()
}

fn no_flash(page: &Page) {
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert!(
        !page
            .headers
            .get_all(axum::http::header::SET_COOKIE)
            .iter()
            .any(|c| c.to_str().unwrap_or_default().starts_with("gq_flash=e")),
        "{:?}",
        page.headers
    );
}

fn edit_issue_fields<'a>(number: &'a str, title: &'a str, version: &'a str) -> Vec<(&'a str, &'a str)> {
    let mut fields = vec![
        ("repo", "team/proj"),
        ("number", number),
        ("title", title),
        ("body", "b"),
    ];
    if !version.is_empty() {
        fields.push(("version", version));
    }
    fields
}

async fn someone_else_retitles(f: &TrackerFixture, number: u64, title: &str) {
    let edit = issue::IssueEdit {
        actor: "alice",
        title,
        body: "b",
        labels_csv: "",
        assignees_csv: "",
        milestone: None,
        fields: Default::default(),
        expected_version: None,
    };
    let _ = issue::edit(&f.tracker, &f.target, &Viewer::public(), number, edit, Locale::En)
        .await
        .unwrap();
}

#[tokio::test]
async fn an_issue_save_after_someone_elses_goes_back_with_a_notice_and_keeps_theirs() {
    let f = tracker_fixture(&[]).await;
    let created = issue::create(&f.tracker, &f.target, "Bug", "b", "bob").await.unwrap();
    let (app, session) = developer_session(&f).await;
    let query = format!("view=issue&number={}&edit=1", created.number);
    let rendered = page_versions(&app, &session, &query).await;
    assert_eq!(rendered.len(), 1, "{rendered:?}");

    someone_else_retitles(&f, created.number, "Theirs").await;
    let number = created.number.to_string();
    let page = session
        .post(&app, "/_issues/edit", &edit_issue_fields(&number, "Mine", &rendered[0]))
        .await;

    let to = format!("/team/proj?{query}");
    let notice = gitquarry_i18n::shared::tracker::edit_conflict(Locale::En);
    assert_eq!(error_flash(&page, &to), notice);
    let stored = issue::get_unfiltered(&f.tracker, &f.target, created.number)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.title, "Theirs");

    // The page it lands on holds the current version, so the retry goes in.
    let current = page_versions(&app, &session, &query).await;
    assert_ne!(current, rendered);
    let page = session
        .post(&app, "/_issues/edit", &edit_issue_fields(&number, "Mine", &current[0]))
        .await;
    no_flash(&page);
    let stored = issue::get_unfiltered(&f.tracker, &f.target, created.number)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.title, "Mine");
}

#[tokio::test]
async fn an_issue_form_without_a_version_still_saves() {
    let f = tracker_fixture(&[]).await;
    let created = issue::create(&f.tracker, &f.target, "Bug", "b", "bob").await.unwrap();
    let (app, session) = developer_session(&f).await;
    someone_else_retitles(&f, created.number, "Theirs").await;

    let number = created.number.to_string();
    let page = session
        .post(&app, "/_issues/edit", &edit_issue_fields(&number, "Mine", ""))
        .await;
    no_flash(&page);
    let stored = issue::get_unfiltered(&f.tracker, &f.target, created.number)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.title, "Mine");
}

#[tokio::test]
async fn a_comment_save_after_another_edit_of_it_goes_back_with_a_notice() {
    let f = tracker_fixture(&[]).await;
    let created = issue::create(&f.tracker, &f.target, "Bug", "b", "bob").await.unwrap();
    issue::add_comment(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        created.number,
        "alice",
        "first",
        Locale::En,
    )
    .await
    .unwrap();
    let (app, session) = developer_session(&f).await;
    let query = format!("view=issue&number={}", created.number);
    let rendered = page_versions(&app, &session, &query).await;
    assert_eq!(rendered.len(), 3, "pin, lock and comment forms: {rendered:?}");

    let (comment_id, _) = issue::list_comments_unfiltered(&f.tracker, &f.target, created.number)
        .await
        .unwrap()
        .remove(0);
    let edit = issue::CommentEdit {
        body: "from another tab",
        expected_version: None,
    };
    let (alice, _etag) = access::get_user(f.ctx.backend().as_ref(), &f.ctx.cipher, "alice")
        .await
        .unwrap();
    let _ = issue::edit_comment(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        issue::CommentRef {
            issue: created.number,
            id: &comment_id,
        },
        issue::Requester {
            username: "alice",
            uid: Some(&alice.unwrap().uid),
            is_moderator: false,
        },
        edit,
        Locale::En,
    )
    .await
    .unwrap();

    let number = created.number.to_string();
    let fields = [
        ("repo", "team/proj"),
        ("number", number.as_str()),
        ("comment_id", comment_id.as_str()),
        ("body", "mine"),
        ("version", rendered[2].as_str()),
    ];
    let page = session.post(&app, "/_issues/comment/edit", &fields).await;
    let notice = gitquarry_i18n::shared::tracker::edit_conflict(Locale::En);
    assert_eq!(error_flash(&page, &format!("/team/proj?{query}")), notice);
    let comments = issue::list_comments_unfiltered(&f.tracker, &f.target, created.number)
        .await
        .unwrap();
    assert_eq!(comments[0].1.body, "from another tab");
}

#[tokio::test]
async fn a_milestone_save_after_someone_elses_goes_back_with_a_notice() {
    let f = tracker_fixture(&[]).await;
    let created = milestone::create(&f.tracker, &f.target, "v1", "", "", "")
        .await
        .unwrap();
    let (app, session) = developer_session(&f).await;
    let rendered = page_versions(&app, &session, "view=milestones").await;
    assert_eq!(rendered.len(), 1, "{rendered:?}");

    let edit = milestone::MilestoneEdit {
        title: "v1.0",
        description: "",
        due_date: "",
        start_date: "",
        expected_version: None,
    };
    let _ = milestone::edit(&f.tracker, &f.target, created.number, edit, Locale::En)
        .await
        .unwrap();

    let number = created.number.to_string();
    let fields = [
        ("repo", "team/proj"),
        ("number", number.as_str()),
        ("title", "v2"),
        ("version", rendered[0].as_str()),
    ];
    let page = session.post(&app, "/_milestones/edit", &fields).await;
    let notice = gitquarry_i18n::shared::tracker::edit_conflict(Locale::En);
    assert_eq!(error_flash(&page, "/team/proj?view=milestones"), notice);
    let stored = milestone::get(&f.tracker, &f.target, created.number)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.title, "v1.0");
}

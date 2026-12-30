#![cfg(feature = "tracker")]
//! The subtasks of an issue page and the forms that hang one more under it,
//! driven through `webui::router` against a real tracker and core.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, TrackerFixture, send, tracker_fixture, user};
use gitquarry_tracker::domain::issue::{self, IssueChange, IssueFields, NewIssue};
use gitquarry_tracker::storage::issues::IssueMeta;
use std::sync::Arc;

async fn file(f: &TrackerFixture, title: &str, author: &str, kind: Option<&str>, parent: Option<u64>) -> u64 {
    let new = NewIssue {
        title,
        body: "",
        author,
        fields: IssueFields { priority: None, kind },
        parent,
        ..NewIssue::default()
    };
    issue::create_issue(&f.tracker, &f.target, new, Locale::En)
        .await
        .unwrap()
        .number
}

async fn change(f: &TrackerFixture, number: u64, change: IssueChange<'_>) {
    let _ = issue::change(&f.tracker, &f.target, number, "alice", change, Locale::En)
        .await
        .unwrap();
}

async fn close(f: &TrackerFixture, number: u64) {
    let _ = issue::close(&f.tracker, &f.target, number, "alice", Locale::En)
        .await
        .unwrap();
}

async fn stored(f: &TrackerFixture, number: u64) -> Option<IssueMeta> {
    issue::get(&f.tracker, &f.target, number).await.unwrap()
}

async fn login(f: &TrackerFixture, name: &str) -> (axum::Router, Session) {
    user(&f.ctx, name, false).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, name).await;
    (app, session)
}

async fn page(app: &axum::Router, session: &Session, number: u64) -> String {
    let page = session
        .get(app, &format!("/team/proj?view=issue&number={number}"))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    page.body
}

fn section(html: &str) -> &str {
    let (_, rest) = html
        .split_once(r#"<section id="issue-subtasks">"#)
        .unwrap_or_else(|| panic!("no subtasks: {html}"));
    rest.split_once("</section>").unwrap().0
}

#[tokio::test]
async fn the_page_lists_the_direct_children_and_their_progress() {
    let f = tracker_fixture(&[]).await;
    let (app, alice) = login(&f, "alice").await;
    let epic = file(&f, "Epic", "alice", Some("epic"), None).await;
    let done = file(&f, "Done", "alice", Some("task"), Some(epic)).await;
    let open = file(&f, "Open", "alice", Some("feature"), Some(epic)).await;
    let nested = file(&f, "Nested", "alice", Some("task"), Some(open)).await;
    change(&f, done, IssueChange::SetEstimate(Some(3))).await;
    change(&f, open, IssueChange::SetEstimate(Some(5))).await;
    close(&f, done).await;

    let html = page(&app, &alice, epic).await;
    let subtasks = section(&html);
    assert!(subtasks.contains("1/2 closed · 3/8 points"), "{subtasks}");
    assert!(subtasks.contains(&format!("#{done} Done</a> (closed)")), "{subtasks}");
    assert!(subtasks.contains(&format!("#{open} Open</a> (open)")), "{subtasks}");
    assert!(subtasks.contains("(0/1)"), "{subtasks}");
    assert!(!subtasks.contains(&format!("#{nested} ")), "{subtasks}");
}

#[tokio::test]
async fn a_kind_that_cannot_hang_there_is_not_offered() {
    let f = tracker_fixture(&[]).await;
    let (app, alice) = login(&f, "alice").await;
    let feature = file(&f, "Feature", "alice", Some("feature"), None).await;
    let subtask = file(&f, "Lowest", "alice", Some("subtask"), None).await;

    let html = page(&app, &alice, feature).await;
    let subtasks = section(&html);
    assert!(!subtasks.contains(r#"value="epic""#), "{subtasks}");
    assert!(!subtasks.contains(r#"value="feature""#), "{subtasks}");
    assert!(subtasks.contains(r#"value="task" selected"#), "{subtasks}");
    assert!(subtasks.contains(r#"value="subtask""#), "{subtasks}");
    assert!(!page(&app, &alice, subtask).await.contains(r#"id="issue-subtasks""#));
}

#[tokio::test]
async fn a_subtask_is_created_and_an_existing_issue_added() {
    let f = tracker_fixture(&[]).await;
    let (app, alice) = login(&f, "alice").await;
    let feature = file(&f, "Feature", "alice", Some("feature"), None).await;
    let loose = file(&f, "Loose", "alice", Some("bug"), None).await;
    let number = feature.to_string();

    let created = alice
        .post(
            &app,
            "/_issues/subtasks",
            &[
                ("repo", "team/proj"),
                ("number", &number),
                ("title", "New"),
                ("kind", "task"),
            ],
        )
        .await;
    assert_eq!(created.status, StatusCode::SEE_OTHER, "{}", created.body);
    let new = stored(&f, loose + 1).await.unwrap();
    assert_eq!(
        (new.title.as_str(), new.kind.as_deref(), new.parent),
        ("New", Some("task"), Some(feature))
    );

    let child = format!(" #{loose} ");
    let added = alice
        .post(
            &app,
            "/_issues/subtasks/add",
            &[("repo", "team/proj"), ("number", &number), ("child", &child)],
        )
        .await;
    assert_eq!(added.status, StatusCode::SEE_OTHER, "{}", added.body);
    assert_eq!(stored(&f, loose).await.unwrap().parent, Some(feature));
}

#[tokio::test]
async fn a_refused_subtask_goes_back_to_the_page_and_writes_nothing() {
    let f = tracker_fixture(&[]).await;
    let (app, alice) = login(&f, "alice").await;
    let feature = file(&f, "Feature", "alice", Some("feature"), None).await;
    let epic = file(&f, "Epic", "alice", Some("epic"), None).await;
    let (number, child) = (feature.to_string(), epic.to_string());
    let base = [("repo", "team/proj"), ("number", number.as_str())];

    for (route, fields) in [
        ("/_issues/subtasks", [("title", "New"), ("kind", "epic")]),
        ("/_issues/subtasks", [("title", "  "), ("kind", "task")]),
        ("/_issues/subtasks/add", [("child", child.as_str()), ("title", "")]),
        ("/_issues/subtasks/add", [("child", number.as_str()), ("title", "")]),
    ] {
        let refused = alice.post(&app, route, &[base, fields].concat()).await;
        assert_eq!(refused.status, StatusCode::SEE_OTHER, "{route}: {}", refused.body);
        assert!(refused.location().contains(&format!("number={number}")), "{route}");
    }
    assert_eq!(stored(&f, epic).await.unwrap().parent, None);
    assert!(stored(&f, epic + 1).await.is_none());

    for typed in ["x", "99"] {
        let refused = alice
            .post(
                &app,
                "/_issues/subtasks/add",
                &[base, [("child", typed), ("title", "")]].concat(),
            )
            .await;
        assert_eq!(refused.status, StatusCode::SEE_OTHER, "{typed}: {}", refused.body);
        let back = after(&app, &alice, &refused).await;
        assert!(back.contains("flash-err"), "{back}");
        assert!(
            back.contains(&format!(r#"name="child" size="8" value="{typed}""#)),
            "{back}"
        );
    }
}

/// The page a refusal goes back to, fetched with the cookies it set.
async fn after(app: &axum::Router, session: &Session, refused: &gitquarry_test_support::Page) -> String {
    let cookies = format!(
        "{}; {}; {}",
        session.cookie,
        refused.cookie("gq_flash"),
        refused.cookie("gq_kept")
    );
    let page = Session::get_as(app, refused.location(), Some(&cookies)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    page.body
}

#[tokio::test]
async fn a_loop_refusal_names_both_issues() {
    let f = tracker_fixture(&[]).await;
    let (app, alice) = login(&f, "alice").await;
    let epic = file(&f, "Epic", "alice", Some("epic"), None).await;
    let under = file(&f, "Under", "alice", Some("feature"), Some(epic)).await;

    let (number, child) = (under.to_string(), epic.to_string());
    let refused = alice
        .post(
            &app,
            "/_issues/subtasks/add",
            &[("repo", "team/proj"), ("number", &number), ("child", &child)],
        )
        .await;

    assert_eq!(refused.status, StatusCode::SEE_OTHER, "{}", refused.body);
    let back = after(&app, &alice, &refused).await;
    assert!(back.contains(&format!("#{under} already sits under #{epic}")), "{back}");
}

#[tokio::test]
async fn both_the_parent_and_the_existing_child_must_be_editable() {
    let f = tracker_fixture(&[]).await;
    let (app, bob) = login(&f, "bob").await;
    let hers = file(&f, "Hers", "alice", Some("feature"), None).await;
    let her_task = file(&f, "Her task", "alice", Some("task"), None).await;
    let his = file(&f, "His", "bob", Some("feature"), None).await;
    let his_task = file(&f, "His task", "bob", Some("task"), None).await;

    assert!(!page(&app, &bob, hers).await.contains(r#"id="issue-subtasks""#));
    for (parent, child) in [(hers, his_task), (his, her_task)] {
        let (parent, child) = (parent.to_string(), child.to_string());
        let refused = bob
            .post(
                &app,
                "/_issues/subtasks/add",
                &[("repo", "team/proj"), ("number", &parent), ("child", &child)],
            )
            .await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    }
    let parent = hers.to_string();
    let refused = bob
        .post(
            &app,
            "/_issues/subtasks",
            &[("repo", "team/proj"), ("number", &parent), ("title", "Mine")],
        )
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    for number in [his_task, her_task] {
        assert_eq!(stored(&f, number).await.unwrap().parent, None);
    }
    assert!(stored(&f, his_task + 1).await.is_none());
}

#[tokio::test]
async fn closing_over_open_subtasks_warns_and_is_allowed() {
    let f = tracker_fixture(&[]).await;
    let (app, alice) = login(&f, "alice").await;
    let feature = file(&f, "Feature", "alice", Some("feature"), None).await;
    let child = file(&f, "Child", "alice", Some("task"), Some(feature)).await;
    let notice = r#"id="issue-open-subtasks""#;

    let html = page(&app, &alice, feature).await;
    assert!(html.contains(notice), "{html}");
    assert!(html.contains("open subtasks: 1. close this task anyway?"), "{html}");
    assert!(!page(&app, &alice, child).await.contains(notice));

    let number = feature.to_string();
    let act = |route: &'static str| {
        let form = format!("csrf={}&repo=team/proj&number={number}", alice.csrf);
        let request = Request::post(route)
            .header(header::COOKIE, &alice.cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header("x-gq-async", "1")
            .body(Body::from(form))
            .unwrap();
        send(&app, request)
    };
    let closed = act("/_issues/close").await;
    assert_eq!(closed.status, StatusCode::OK, "{}", closed.body);
    assert!(!closed.body.contains(notice), "{}", closed.body);
    assert!(stored(&f, child).await.unwrap().closed_at.is_none());

    let reopened = act("/_issues/reopen").await;
    assert_eq!(reopened.status, StatusCode::OK, "{}", reopened.body);
    assert!(reopened.body.contains(notice), "{}", reopened.body);

    close(&f, child).await;
    assert!(!page(&app, &alice, feature).await.contains(notice));
}

/// The columns stack on a narrow screen, where each takes the page's width
/// and no wider.
#[tokio::test]
async fn the_stacked_issue_columns_take_the_width_of_the_screen() {
    let f = tracker_fixture(&[]).await;
    let (app, alice) = login(&f, "alice").await;

    let css = alice.get(&app, "/_assets/style.css").await.body;

    assert!(css.contains(
        r#".issue-layout { grid-template-columns: minmax(0, 1fr); grid-template-areas: "head" "side" "main"; }"#
    ));
}

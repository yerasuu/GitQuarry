#![cfg(feature = "tracker")]
//! Task lists in an issue body: the page draws them as boxes with an `n/m`
//! count, and an editor's box toggles the body through `POST /_issues/task`
//! under the same version check as the edit form. Driven through
//! `webui::router` against a real tracker.

use axum::http::StatusCode;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Session, TrackerFixture, tracker_fixture};
use gitquarry_tracker::domain::issue;
use gitquarry_wire::tracker::Viewer;
use std::sync::Arc;

const BODY: &str = "- [ ] first\n- [x] second\n- [ ] third\n";

async fn sessions(f: &TrackerFixture) -> (axum::Router, Session, Session) {
    gitquarry_test_support::user(&f.ctx, "alice", false).await;
    gitquarry_test_support::user(&f.ctx, "carol", false).await;
    let _ = user::set_repo_perm(&f.ctx, "alice", "team/proj", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let alice = Session::login(&app, "alice").await;
    let carol = Session::login(&app, "carol").await;
    (app, alice, carol)
}

async fn issue_page(app: &axum::Router, session: &Session, number: u64) -> String {
    let page = session
        .get(app, &format!("/team/proj?view=issue&number={number}"))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    page.body
}

fn version_of(html: &str) -> String {
    let marker = r#"name="version" value=""#;
    let at = html.find(marker).expect("a version field") + marker.len();
    html[at..at + html[at..].find('"').unwrap()].replace("&quot;", "\"")
}

async fn toggle(app: &axum::Router, session: &Session, number: u64, index: usize, version: &str) -> Page {
    let number = number.to_string();
    let index = index.to_string();
    let mut fields = vec![("repo", "team/proj"), ("number", &number), ("index", &index)];
    if !version.is_empty() {
        fields.push(("version", version));
    }
    session.post(app, "/_issues/task", &fields).await
}

async fn stored_body(f: &TrackerFixture, number: u64) -> String {
    issue::get_unfiltered(&f.tracker, &f.target, number)
        .await
        .unwrap()
        .unwrap()
        .body
}

#[tokio::test]
async fn the_page_counts_tasks_and_gives_an_editor_toggle_buttons() {
    let f = tracker_fixture(&[]).await;
    let created = issue::create(&f.tracker, &f.target, "Plan", BODY, "bob").await.unwrap();
    let (app, alice, _) = sessions(&f).await;

    let html = issue_page(&app, &alice, created.number).await;
    assert!(html.contains("1/3 tasks"), "{html}");
    for n in 0..3 {
        assert!(html.contains(&format!(r#"id="issue-task-{n}""#)), "{n}");
    }
    assert_eq!(html.matches(r#"action="/_issues/task""#).count(), 3);
    assert_eq!(html.matches(r#"aria-checked="true""#).count(), 1);
}

#[tokio::test]
async fn a_viewer_who_cannot_edit_gets_disabled_boxes_and_no_form() {
    let f = tracker_fixture(&[]).await;
    let created = issue::create(&f.tracker, &f.target, "Plan", BODY, "bob").await.unwrap();
    let (app, _, carol) = sessions(&f).await;

    let html = issue_page(&app, &carol, created.number).await;
    assert!(html.contains("1/3 tasks"), "{html}");
    assert!(
        html.contains(r#"<input type="checkbox" id="issue-task-1" disabled checked>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<input type="checkbox" id="issue-task-0" disabled>"#),
        "{html}"
    );
    assert!(!html.contains("/_issues/task"), "{html}");
}

#[tokio::test]
async fn posting_a_toggle_flips_only_that_box() {
    let f = tracker_fixture(&[]).await;
    let created = issue::create(&f.tracker, &f.target, "Plan", BODY, "bob").await.unwrap();
    let (app, alice, _) = sessions(&f).await;
    let version = version_of(&issue_page(&app, &alice, created.number).await);

    let page = toggle(&app, &alice, created.number, 2, &version).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(
        stored_body(&f, created.number).await,
        "- [ ] first\n- [x] second\n- [x] third\n"
    );

    let version = version_of(&issue_page(&app, &alice, created.number).await);
    toggle(&app, &alice, created.number, 1, &version).await;
    assert_eq!(
        stored_body(&f, created.number).await,
        "- [ ] first\n- [ ] second\n- [x] third\n"
    );
}

#[tokio::test]
async fn a_toggle_against_a_stale_version_is_refused() {
    let f = tracker_fixture(&[]).await;
    let created = issue::create(&f.tracker, &f.target, "Plan", BODY, "bob").await.unwrap();
    let (app, alice, _) = sessions(&f).await;
    let version = version_of(&issue_page(&app, &alice, created.number).await);

    let edit = issue::IssueEdit {
        actor: "bob",
        title: "Plan",
        body: "- [ ] only\n",
        labels_csv: "",
        assignees_csv: "",
        milestone: None,
        fields: Default::default(),
        expected_version: None,
    };
    let _ = issue::edit(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        created.number,
        edit,
        Locale::En,
    )
    .await
    .unwrap();

    let page = toggle(&app, &alice, created.number, 0, &version).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert!(page.cookie("gq_flash").starts_with("gq_flash=e"));
    assert_eq!(stored_body(&f, created.number).await, "- [ ] only\n");
}

#[tokio::test]
async fn someone_who_cannot_edit_the_issue_cannot_toggle_it() {
    let f = tracker_fixture(&[]).await;
    let created = issue::create(&f.tracker, &f.target, "Plan", BODY, "bob").await.unwrap();
    let (app, _, carol) = sessions(&f).await;

    let page = toggle(&app, &carol, created.number, 0, "").await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert_eq!(stored_body(&f, created.number).await, BODY);
}

#[tokio::test]
async fn markers_in_code_are_neither_counted_nor_toggled() {
    let body = "```\n- [ ] fenced\n```\n\n`- [ ] inline`\n\n- [ ] real\n";
    let f = tracker_fixture(&[]).await;
    let created = issue::create(&f.tracker, &f.target, "Plan", body, "bob").await.unwrap();
    let (app, alice, _) = sessions(&f).await;
    let html = issue_page(&app, &alice, created.number).await;
    assert!(html.contains(">0/1 task<"), "{html}");
    let version = version_of(&html);

    let page = toggle(&app, &alice, created.number, 1, &version).await;
    assert!(page.cookie("gq_flash").starts_with("gq_flash=e"));
    assert_eq!(stored_body(&f, created.number).await, body);

    toggle(&app, &alice, created.number, 0, &version).await;
    assert_eq!(
        stored_body(&f, created.number).await,
        "```\n- [ ] fenced\n```\n\n`- [ ] inline`\n\n- [x] real\n"
    );
}

#[tokio::test]
async fn comment_tasks_are_read_only_and_the_list_shows_the_count() {
    let f = tracker_fixture(&[]).await;
    let created = issue::create(&f.tracker, &f.target, "Plan", BODY, "bob").await.unwrap();
    issue::add_comment(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        created.number,
        "bob",
        "- [ ] c",
        Locale::En,
    )
    .await
    .unwrap();
    let (app, alice, _) = sessions(&f).await;

    let html = issue_page(&app, &alice, created.number).await;
    assert_eq!(html.matches(r#"action="/_issues/task""#).count(), 3, "{html}");
    assert!(html.contains("disabled"), "{html}");

    let list = alice.get(&app, "/team/proj?view=issues").await;
    assert!(list.body.contains("1/3 tasks"), "{}", list.body);
}

#![cfg(feature = "tracker")]
//! Filing a task from the board and the issue list: the dialog they carry, the
//! column a task is filed into, and what happens when either half is refused.

use axum::http::{StatusCode, header};
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Session, TrackerFixture, blank_board, post_form, tracker_fixture};
use gitquarry_tracker::domain::{board, issue};
use gitquarry_tracker::storage::board::CardRef;
use gitquarry_wire::tracker::Viewer;
use s3db::Collection;
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::Arc;

const COLUMN: &str = "Doing <b>";

async fn session_as(f: &TrackerFixture, name: &str, perm: Option<Permission>) -> (axum::Router, Session) {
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

/// Columns `Backlog` and [`COLUMN`], the second bound to the state `doing`, and
/// a developer signed in.
async fn setup() -> (TrackerFixture, axum::Router, Session) {
    let f = tracker_fixture(&[]).await;
    let workflow = "todo | To do\ndoing | In progress\ndone | Done | terminal";
    let _ = gitquarry_core::domain::workflow::set_states(&f.ctx, &f.repo, workflow, &BTreeSet::new(), Locale::En)
        .await
        .unwrap();
    blank_board(&f.ctx, &f.target.uid).await;
    let _ = board::add_column(&f.tracker, &f.target, "Backlog").await.unwrap();
    let _ = board::add_column(&f.tracker, &f.target, COLUMN).await.unwrap();
    let _ = board::set_column_settings(&f.tracker, &f.target, 1, Some("doing"), None, Locale::En)
        .await
        .unwrap();
    let (app, dev) = session_as(&f, "dev", Some(Permission::Developer)).await;
    (f, app, dev)
}

async fn get(app: &axum::Router, session: &Session, query: &str) -> String {
    let page = session.get(app, &format!("/team/proj?{query}")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    page.body
}

async fn create(app: &axum::Router, session: &Session, fields: &[(&str, &str)]) -> Page {
    let fields: Vec<(&str, &str)> = std::iter::once(("repo", "team/proj"))
        .chain(fields.iter().copied())
        .collect();
    session.post(app, "/_issues", &fields).await
}

/// What the dialog sends for a task filed into column `index` called `name`.
fn from_dialog<'a>(title: &'a str, index: &'a str, name: &'a str) -> [(&'a str, &'a str); 4] {
    [
        ("dialog", "1"),
        ("title", title),
        ("column", index),
        ("column_name", name),
    ]
}

async fn cards_of(f: &TrackerFixture, column: usize) -> Vec<CardRef> {
    let (stored, _etag) = board::get(&f.tracker, &f.target, &Viewer::public()).await.unwrap();
    stored.columns[column].cards.iter().map(|c| c.card.clone()).collect()
}

async fn filed(f: &TrackerFixture, number: u64) -> bool {
    issue::get_unfiltered(&f.tracker, &f.target, number)
        .await
        .unwrap()
        .is_some()
}

fn answer(page: &Page) -> Value {
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    serde_json::from_str(&page.body).unwrap()
}

fn assert_refused(page: &Page, status: StatusCode) {
    assert_eq!(page.status, status, "{}", page.body);
    assert!(page.body.contains("flash-err"), "{}", page.body);
}

#[tokio::test]
async fn each_column_offers_a_task_and_keeps_the_add_card_form() {
    let (_f, app, dev) = setup().await;
    let html = get(&app, &dev, "view=board").await;

    assert_eq!(html.matches(r#"<dialog id="task-dialog""#).count(), 1, "{html}");
    assert!(
        html.contains(r#"href="/team/proj?view=new_issue&amp;column=1""#),
        "{html}"
    );
    assert!(
        html.contains(r#"data-task-heading="new task in Doing &lt;b&gt;""#),
        "{html}"
    );
    assert!(!html.contains("Doing <b>"), "{html}");
    assert_eq!(html.matches(r#"action="/_board/add_card""#).count(), 2, "{html}");
    assert!(html.contains("/_assets/task-dialog.js"), "{html}");

    let script = dev.get(&app, "/_assets/task-dialog.js").await;
    assert_eq!(script.status, StatusCode::OK);
}

#[tokio::test]
async fn who_cannot_edit_the_board_is_offered_no_dialog_there_but_has_it_on_the_list() {
    let (f, app, _dev) = setup().await;
    let (_, reporter) = session_as(&f, "rep", Some(Permission::Reporter)).await;

    let board_page = get(&app, &reporter, "view=board").await;
    assert!(!board_page.contains("task-dialog"), "{board_page}");
    assert!(!board_page.contains("data-task-new"), "{board_page}");

    let list = get(&app, &reporter, "view=issues").await;
    assert!(list.contains(r#"<dialog id="task-dialog""#), "{list}");
    assert!(list.contains("data-task-new"), "{list}");

    let anonymous = Session::get_as(&app, "/team/proj?view=issues", None).await;
    assert!(!anonymous.body.contains("task-dialog"), "{}", anonymous.body);
}

#[tokio::test]
async fn the_dialog_files_the_task_into_the_column_and_applies_its_state() {
    let (f, app, dev) = setup().await;

    let page = create(&app, &dev, &from_dialog("Fix it", "1", COLUMN)).await;
    let content_type = page.headers.get(header::CONTENT_TYPE).unwrap().to_str().unwrap();
    assert!(content_type.starts_with("application/json"), "{content_type}");
    let body = answer(&page);
    assert_eq!(body["message"], "created task #1");
    assert_eq!(body["warning"], Value::Null);

    assert_eq!(cards_of(&f, 1).await, [CardRef::Issue(1)]);
    let stored = issue::get_unfiltered(&f.tracker, &f.target, 1).await.unwrap().unwrap();
    assert_eq!(stored.state_id(), "doing");
}

#[tokio::test]
async fn without_scripts_the_page_files_into_the_column_and_returns_to_the_board() {
    let (f, app, dev) = setup().await;

    let form = get(&app, &dev, "view=new_issue&column=1").await;
    assert!(form.contains("new task in Doing &lt;b&gt;"), "{form}");
    assert!(
        form.contains(r#"<input type="hidden" name="column" value="1">"#),
        "{form}"
    );
    assert!(
        form.contains(r#"<input type="hidden" name="column_name" value="Doing &lt;b&gt;">"#),
        "{form}"
    );

    let done = create(
        &app,
        &dev,
        &[("title", "One"), ("column", "1"), ("column_name", COLUMN)],
    )
    .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert!(done.location().contains("view=board"), "{}", done.location());

    let another = create(
        &app,
        &dev,
        &[
            ("title", "Two"),
            ("column", "1"),
            ("column_name", COLUMN),
            ("another", "1"),
        ],
    )
    .await;
    assert!(
        another.location().contains("view=new_issue&column=1"),
        "{}",
        another.location()
    );
    assert_eq!(cards_of(&f, 1).await, [CardRef::Issue(1), CardRef::Issue(2)]);
}

#[tokio::test]
async fn filing_into_a_column_needs_the_right_to_edit_the_board() {
    let (f, app, _dev) = setup().await;
    let (_, reporter) = session_as(&f, "rep", Some(Permission::Reporter)).await;

    let refused = create(&app, &reporter, &from_dialog("No", "1", COLUMN)).await;
    assert_refused(&refused, StatusCode::FORBIDDEN);
    let page = reporter.get(&app, "/team/proj?view=new_issue&column=1").await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert!(!filed(&f, 1).await);
    assert!(cards_of(&f, 1).await.is_empty());

    // The task alone needs only the repo to be visible.
    let plain = create(&app, &reporter, &[("dialog", "1"), ("title", "Yes")]).await;
    assert_eq!(answer(&plain)["message"], "created task #1");
}

#[tokio::test]
async fn a_column_that_is_not_the_one_the_form_showed_files_nothing() {
    let (f, app, dev) = setup().await;

    for (index, name, status) in [
        ("1", "Backlog", StatusCode::BAD_REQUEST),
        ("7", COLUMN, StatusCode::BAD_REQUEST),
        ("x", COLUMN, StatusCode::BAD_REQUEST),
        ("-1", COLUMN, StatusCode::BAD_REQUEST),
    ] {
        let refused = create(&app, &dev, &from_dialog("No", index, name)).await;
        assert_refused(&refused, status);
    }
    let page = create(
        &app,
        &dev,
        &[("title", "Typed title"), ("column", "1"), ("column_name", "Backlog")],
    )
    .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("the board has changed"), "{}", page.body);
    assert!(page.body.contains(r#"value="Typed title""#), "{}", page.body);
    assert!(!filed(&f, 1).await);
}

#[tokio::test]
async fn a_refused_task_answers_the_dialog_with_the_reason_and_files_nothing() {
    let (f, app, dev) = setup().await;

    let untitled = create(&app, &dev, &from_dialog("  ", "1", COLUMN)).await;
    assert_refused(&untitled, StatusCode::BAD_REQUEST);
    let bad_estimate = create(&app, &dev, &[("dialog", "1"), ("title", "t"), ("estimate", "lots")]).await;
    assert_refused(&bad_estimate, StatusCode::BAD_REQUEST);
    assert!(!filed(&f, 1).await);
    assert!(cards_of(&f, 1).await.is_empty());
}

#[tokio::test]
async fn a_forged_dialog_submit_files_nothing() {
    let (f, app, dev) = setup().await;
    let fields = [
        ("repo", "team/proj"),
        ("dialog", "1"),
        ("title", "t"),
        ("csrf", "forged"),
    ];
    let refused = post_form(&app, "/_issues", Some(&dev.cookie), &fields).await;
    assert_refused(&refused, StatusCode::BAD_REQUEST);
    assert!(!filed(&f, 1).await);
}

#[tokio::test]
async fn a_damaged_board_refuses_the_task_before_filing_it() {
    let (f, app, dev) = setup().await;
    let backend = f.ctx.backend();
    let records = Collection::new_owned(format!("repos/{}/board", f.repo.uid));
    let (record, etag) = records
        .get::<Value>(backend.as_ref(), &f.ctx.cipher, "board")
        .await
        .unwrap();
    let mut record = record.unwrap();
    record["columns"] = Value::from("broken");
    let _ = records
        .put(backend.as_ref(), &f.ctx.cipher, "board", &record, etag.as_deref())
        .await
        .unwrap();

    let refused = create(&app, &dev, &from_dialog("No", "1", COLUMN)).await;
    assert!(refused.status.is_client_error() || refused.status.is_server_error());
    assert!(refused.body.contains("flash-err"), "{}", refused.body);
    assert!(!filed(&f, 1).await);
}

#[tokio::test]
async fn a_task_that_cannot_be_placed_is_reported_as_created_once() {
    let (f, app, dev) = setup().await;
    // Fills the board, so that only the card is refused.
    for n in 0..200 {
        let note = CardRef::Note(format!("note {n}"));
        let _ = board::add_card(&f.tracker, &f.target, &Viewer::public(), 0, note, "dev", Locale::En)
            .await
            .unwrap();
    }

    let body = answer(&create(&app, &dev, &from_dialog("Full", "1", COLUMN)).await);
    assert_eq!(body["message"], "created task #1");
    let warning = body["warning"].as_str().unwrap();
    assert!(
        warning.starts_with("created task #1, but it couldn't be placed in Doing <b>: too many cards"),
        "{warning}"
    );
    assert!(filed(&f, 1).await);
    assert!(!filed(&f, 2).await);

    let page = create(
        &app,
        &dev,
        &[("title", "Full"), ("column", "1"), ("column_name", COLUMN)],
    )
    .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert!(page.location().contains("view=board"), "{}", page.location());
    assert!(page.cookie("gq_flash").starts_with("gq_flash=e"), "{:?}", page.headers);
}

#[tokio::test]
async fn the_full_editor_holds_what_was_typed_and_files_nothing() {
    let (f, app, dev) = setup().await;

    let page = create(
        &app,
        &dev,
        &[
            ("dialog", "1"),
            ("editor", "1"),
            ("title", "Half <i>"),
            ("body", "some </textarea><script>x</script>"),
            ("column", "1"),
            ("column_name", COLUMN),
        ],
    )
    .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains(r#"value="Half &lt;i&gt;""#), "{}", page.body);
    assert!(
        page.body
            .contains("some &lt;/textarea&gt;&lt;script&gt;x&lt;/script&gt;"),
        "{}",
        page.body
    );
    assert!(
        page.body.contains(r#"<input type="hidden" name="column" value="1">"#),
        "{}",
        page.body
    );
    assert!(!filed(&f, 1).await);
}

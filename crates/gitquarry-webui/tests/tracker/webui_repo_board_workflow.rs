#![cfg(feature = "tracker")]
//! Board columns bound to workflow states, driven through `webui::router`
//! against a real tracker and core: the column settings form, moves that
//! transition the issue, and how a card whose issue moved elsewhere shows.

use axum::http::StatusCode;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, TrackerFixture, blank_board, tracker_fixture};
use gitquarry_tracker::domain::{board, issue};
use gitquarry_tracker::storage::board::CardRef;
use gitquarry_wire::tracker::Viewer;
use std::collections::BTreeSet;
use std::sync::Arc;

const WORKFLOW: &str = "todo | To do\ndoing | In progress\ndone | Done | terminal";

async fn customize(f: &TrackerFixture, workflow: &str) {
    let _ = gitquarry_core::domain::workflow::set_states(&f.ctx, &f.repo, workflow, &BTreeSet::new(), Locale::En)
        .await
        .unwrap();
}

async fn session_as(f: &TrackerFixture, name: &str, perm: Permission) -> (axum::Router, Session) {
    gitquarry_test_support::user(&f.ctx, name, false).await;
    let _ = user::set_repo_perm(&f.ctx, name, "team/proj", Some(perm), Locale::En)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, name).await;
    (app, session)
}

async fn page(app: &axum::Router, session: &Session) -> String {
    let page = session.get(app, "/team/proj?view=board").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    page.body
}

async fn state_of(f: &TrackerFixture, number: u64) -> String {
    issue::get_unfiltered(&f.tracker, &f.target, number)
        .await
        .unwrap()
        .unwrap()
        .state_id()
        .to_string()
}

async fn column_of(f: &TrackerFixture, card_id: u64) -> usize {
    let (b, _etag) = board::get(&f.tracker, &f.target, &Viewer::public()).await.unwrap();
    b.columns
        .iter()
        .position(|c| c.cards.iter().any(|card| card.id == card_id))
        .unwrap()
}

/// Columns `Backlog` (unbound) and `Doing`, one issue card (id 0) in
/// `Backlog`; `Doing` is left unbound for the test to bind.
async fn board_with_an_issue(f: &TrackerFixture) -> u64 {
    customize(f, WORKFLOW).await;
    blank_board(&f.ctx, &f.target.uid).await;
    let _ = board::add_column(&f.tracker, &f.target, "Backlog").await.unwrap();
    let _ = board::add_column(&f.tracker, &f.target, "Doing").await.unwrap();
    let number = issue::create(&f.tracker, &f.target, "Bug", "b", "alice")
        .await
        .unwrap()
        .number;
    board::add_card(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        0,
        CardRef::Issue(number),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    number
}

async fn bind(f: &TrackerFixture, column: usize, state: &str) {
    let _ = board::set_column_settings(&f.tracker, &f.target, column, Some(state), None, Locale::En)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_developer_binds_a_column_from_its_settings_form() {
    let f = tracker_fixture(&[]).await;
    board_with_an_issue(&f).await;
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;

    let html = page(&app, &dev).await;
    assert!(html.contains(r#"action="/_board/column_settings""#), "{html}");
    assert!(html.contains(r#"<option value="doing">In progress</option>"#), "{html}");

    let resp = dev
        .post(
            &app,
            "/_board/column_settings",
            &[("repo", "team/proj"), ("column", "1"), ("bound_state", "doing")],
        )
        .await;
    assert!(resp.status.is_redirection(), "{}: {}", resp.status, resp.body);
    let html = page(&app, &dev).await;
    assert!(html.contains("moves tasks to: In progress"), "{html}");
    assert!(
        html.contains(r#"<option value="doing" selected>In progress</option>"#),
        "{html}"
    );

    dev.post(
        &app,
        "/_board/column_settings",
        &[("repo", "team/proj"), ("column", "1"), ("bound_state", "")],
    )
    .await;
    let (b, _etag) = board::get(&f.tracker, &f.target, &Viewer::public()).await.unwrap();
    assert_eq!(b.columns[1].bound_state, None);
}

#[tokio::test]
async fn binding_a_state_the_repo_does_not_have_is_a_400() {
    let f = tracker_fixture(&[]).await;
    board_with_an_issue(&f).await;
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;
    let resp = dev
        .post(
            &app,
            "/_board/column_settings",
            &[("repo", "team/proj"), ("column", "1"), ("bound_state", "closed")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{}", resp.body);
    let (b, _etag) = board::get(&f.tracker, &f.target, &Viewer::public()).await.unwrap();
    assert_eq!(b.columns[1].bound_state, None);
}

#[tokio::test]
async fn moving_a_card_into_a_bound_column_moves_its_issue() {
    let f = tracker_fixture(&[]).await;
    let number = board_with_an_issue(&f).await;
    bind(&f, 1, "doing").await;
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;

    let resp = dev
        .post(
            &app,
            "/_board/move_to_column",
            &[("repo", "team/proj"), ("card_id", "0"), ("to_column", "1")],
        )
        .await;
    assert!(resp.status.is_redirection(), "{}: {}", resp.status, resp.body);
    assert_eq!(column_of(&f, 0).await, 1);
    assert_eq!(state_of(&f, number).await, "doing");
}

async fn audited(f: &TrackerFixture) -> Vec<(String, String, Option<String>)> {
    gitquarry_core::storage::audit::list_recent(&f.ctx.backend(), &f.ctx.cipher)
        .await
        .unwrap()
        .into_iter()
        .map(|e| (e.action, e.target, e.detail))
        .collect()
}

#[tokio::test]
async fn a_bound_move_is_audited_as_a_move_and_as_an_issue_transition() {
    let f = tracker_fixture(&[]).await;
    let number = board_with_an_issue(&f).await;
    bind(&f, 1, "doing").await;
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;

    dev.post(
        &app,
        "/_board/move_to_column",
        &[("repo", "team/proj"), ("card_id", "0"), ("to_column", "1")],
    )
    .await;
    let entries = audited(&f).await;
    assert!(entries.iter().any(|(a, ..)| a == "board.move_card"), "{entries:?}");
    assert!(
        entries.contains(&(
            "issue.transition".to_string(),
            format!("team/proj#{number}"),
            Some("doing".to_string())
        )),
        "{entries:?}"
    );
}

#[tokio::test]
async fn a_plain_move_is_not_audited_as_a_transition() {
    let f = tracker_fixture(&[]).await;
    board_with_an_issue(&f).await;
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;

    dev.post(
        &app,
        "/_board/move_to_column",
        &[("repo", "team/proj"), ("card_id", "0"), ("to_column", "1")],
    )
    .await;
    let entries = audited(&f).await;
    assert!(entries.iter().any(|(a, ..)| a == "board.move_card"), "{entries:?}");
    assert!(!entries.iter().any(|(a, ..)| a == "issue.transition"), "{entries:?}");
}

#[tokio::test]
async fn adding_an_issue_card_to_a_bound_column_moves_its_issue() {
    let f = tracker_fixture(&[]).await;
    board_with_an_issue(&f).await;
    bind(&f, 1, "doing").await;
    let other = issue::create(&f.tracker, &f.target, "Other", "b", "alice")
        .await
        .unwrap()
        .number;
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;

    let other_field = other.to_string();
    let resp = dev
        .post(
            &app,
            "/_board/add_card",
            &[
                ("repo", "team/proj"),
                ("column", "1"),
                ("kind", "issue"),
                ("value", &other_field),
            ],
        )
        .await;
    assert!(resp.status.is_redirection(), "{}: {}", resp.status, resp.body);
    assert_eq!(state_of(&f, other).await, "doing");
}

async fn add_issue_card(f: &TrackerFixture, column: &str, number: u64) -> Vec<(String, String, Option<String>)> {
    let (app, dev) = session_as(f, "dev", Permission::Developer).await;
    let value = number.to_string();
    let resp = dev
        .post(
            &app,
            "/_board/add_card",
            &[
                ("repo", "team/proj"),
                ("column", column),
                ("kind", "issue"),
                ("value", &value),
            ],
        )
        .await;
    assert!(resp.status.is_redirection(), "{}: {}", resp.status, resp.body);
    audited(f).await
}

#[tokio::test]
async fn adding_a_card_to_a_bound_column_is_audited_as_an_issue_transition() {
    let f = tracker_fixture(&[]).await;
    board_with_an_issue(&f).await;
    bind(&f, 1, "doing").await;
    let other = issue::create(&f.tracker, &f.target, "Other", "b", "alice")
        .await
        .unwrap()
        .number;

    let entries = add_issue_card(&f, "1", other).await;
    assert!(entries.iter().any(|(a, ..)| a == "board.add_card"), "{entries:?}");
    assert!(
        entries.contains(&(
            "issue.transition".to_string(),
            format!("team/proj#{other}"),
            Some("doing".to_string())
        )),
        "{entries:?}"
    );
}

#[tokio::test]
async fn adding_a_card_to_an_unbound_column_is_not_audited_as_a_transition() {
    let f = tracker_fixture(&[]).await;
    board_with_an_issue(&f).await;
    let other = issue::create(&f.tracker, &f.target, "Other", "b", "alice")
        .await
        .unwrap()
        .number;

    let entries = add_issue_card(&f, "1", other).await;
    assert!(entries.iter().any(|(a, ..)| a == "board.add_card"), "{entries:?}");
    assert!(!entries.iter().any(|(a, ..)| a == "issue.transition"), "{entries:?}");
}

#[tokio::test]
async fn a_reporter_can_neither_move_the_card_nor_its_issue() {
    let f = tracker_fixture(&[]).await;
    let number = board_with_an_issue(&f).await;
    bind(&f, 1, "doing").await;
    let (app, reporter) = session_as(&f, "rita", Permission::Reporter).await;

    let resp = reporter
        .post(
            &app,
            "/_board/move_to_column",
            &[("repo", "team/proj"), ("card_id", "0"), ("to_column", "1")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::FORBIDDEN, "{}", resp.body);
    let resp = reporter
        .post(
            &app,
            "/_board/column_settings",
            &[("repo", "team/proj"), ("column", "0"), ("bound_state", "done")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::FORBIDDEN, "{}", resp.body);
    assert_eq!(column_of(&f, 0).await, 0);
    assert_eq!(state_of(&f, number).await, "todo");
}

/// The issue moved from its own page while its card sat in a bound column:
/// the card stays where it is and says where the issue really is.
#[tokio::test]
async fn a_card_whose_issue_moved_elsewhere_is_marked() {
    let f = tracker_fixture(&[]).await;
    let number = board_with_an_issue(&f).await;
    bind(&f, 1, "doing").await;
    board::move_card_to_column(&f.tracker, &f.target, &Viewer::public(), 0, 1, "alice", Locale::En)
        .await
        .unwrap();
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;
    assert!(!page(&app, &dev).await.contains("task is in:"));

    let _ = issue::transition(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        number,
        "done",
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    let html = page(&app, &dev).await;
    assert!(
        html.contains(r#"<span class="badge warn">task is in: Done</span>"#),
        "{html}"
    );
    assert_eq!(column_of(&f, 0).await, 1);

    // Moving it back into its bound column puts the issue back too.
    dev.post(
        &app,
        "/_board/move_to_column",
        &[("repo", "team/proj"), ("card_id", "0"), ("to_column", "0")],
    )
    .await;
    dev.post(
        &app,
        "/_board/move_to_column",
        &[("repo", "team/proj"), ("card_id", "0"), ("to_column", "1")],
    )
    .await;
    assert_eq!(state_of(&f, number).await, "doing");
    assert!(!page(&app, &dev).await.contains("task is in:"));
}

#[tokio::test]
async fn a_card_in_an_unbound_column_is_never_marked() {
    let f = tracker_fixture(&[]).await;
    let number = board_with_an_issue(&f).await;
    let _ = issue::transition(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        number,
        "done",
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;
    assert!(!page(&app, &dev).await.contains("task is in:"));
}

#[tokio::test]
async fn a_column_bound_to_a_deleted_state_says_so_and_still_renders() {
    let f = tracker_fixture(&[]).await;
    board_with_an_issue(&f).await;
    bind(&f, 1, "doing").await;
    customize(&f, "todo | To do\ndone | Done | terminal").await;
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;

    let html = page(&app, &dev).await;
    assert!(html.contains("no longer exists; this column doesn"), "{html}");
    assert!(html.contains("doing"), "{html}");
    assert!(!html.contains(r#"value="doing""#), "{html}");
}

async fn set_wip(f: &TrackerFixture, column: usize, limit: Option<u32>) {
    let _ = board::set_column_settings(&f.tracker, &f.target, column, None, limit, Locale::En)
        .await
        .unwrap();
}

#[tokio::test]
async fn each_column_shows_its_card_count_and_wip_limit() {
    let f = tracker_fixture(&[]).await;
    board_with_an_issue(&f).await;
    board::add_card(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        0,
        CardRef::Note("x".to_string()),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;
    let html = page(&app, &dev).await;
    assert!(html.contains(r#"Backlog <span class="badge">2</span>"#), "{html}");
    assert!(html.contains(r#"Doing <span class="badge">0</span>"#), "{html}");

    set_wip(&f, 0, Some(3)).await;
    set_wip(&f, 1, Some(1)).await;
    let html = page(&app, &dev).await;
    assert!(html.contains(r#"Backlog <span class="badge">2 / 3</span>"#), "{html}");
    assert!(html.contains(r#"Doing <span class="badge">0 / 1</span>"#), "{html}");
    assert!(
        html.contains(r#"name="wip_limit" min="1" max="999" value="3""#),
        "{html}"
    );
}

#[tokio::test]
async fn a_column_over_its_wip_limit_is_flagged_and_still_takes_cards() {
    let f = tracker_fixture(&[]).await;
    board_with_an_issue(&f).await;
    set_wip(&f, 1, Some(1)).await;
    board::add_card(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        1,
        CardRef::Note("x".to_string()),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;

    let resp = dev
        .post(
            &app,
            "/_board/move_to_column",
            &[("repo", "team/proj"), ("card_id", "0"), ("to_column", "1")],
        )
        .await;
    assert!(resp.status.is_redirection(), "{}: {}", resp.status, resp.body);
    let html = page(&app, &dev).await;
    assert!(
        html.contains(r#"Doing <span class="badge danger" title="this column is over its WIP limit">2 / 1</span>"#),
        "{html}"
    );
}

#[tokio::test]
async fn the_settings_form_sets_and_clears_the_wip_limit_and_refuses_bad_ones() {
    let f = tracker_fixture(&[]).await;
    board_with_an_issue(&f).await;
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;
    let post = |limit: &'static str| {
        let (app, dev) = (&app, &dev);
        async move {
            dev.post(
                app,
                "/_board/column_settings",
                &[("repo", "team/proj"), ("column", "1"), ("wip_limit", limit)],
            )
            .await
        }
    };
    let limit = || async {
        let (b, _etag) = board::get(&f.tracker, &f.target, &Viewer::public()).await.unwrap();
        b.columns[1].wip_limit
    };

    assert!(post("4").await.status.is_redirection());
    assert_eq!(limit().await, Some(4));
    for bad in ["0", "1000", "four", "-1"] {
        assert_eq!(post(bad).await.status, StatusCode::BAD_REQUEST, "{bad}");
        assert_eq!(limit().await, Some(4), "{bad}");
    }
    assert!(post("").await.status.is_redirection());
    assert_eq!(limit().await, None);
}

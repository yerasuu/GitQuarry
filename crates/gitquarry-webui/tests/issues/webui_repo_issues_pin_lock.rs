#![cfg(feature = "tracker")]
//! Locking and pinning from the issue page (`/_issues/lock`, `/_issues/pin`),
//! what a locked issue shows to whom, and the pinned issues heading the
//! list, driven through `webui::router` against a real tracker and core.

use axum::http::StatusCode;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, TrackerFixture, tracker_fixture};
use gitquarry_tracker::domain::issue::{self, FlagChange, IssueFlag};
use gitquarry_wire::tracker::Viewer;
use std::sync::Arc;

async fn session_as(f: &TrackerFixture, name: &str, perm: Permission) -> (axum::Router, Session) {
    gitquarry_test_support::user(&f.ctx, name, false).await;
    let _ = user::set_repo_perm(&f.ctx, name, "team/proj", Some(perm), Locale::En)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, name).await;
    (app, session)
}

async fn new_issue(f: &TrackerFixture, title: &str) -> u64 {
    issue::create(&f.tracker, &f.target, title, "body", "rita")
        .await
        .unwrap()
        .number
}

async fn set(f: &TrackerFixture, number: u64, flag: IssueFlag, enabled: bool) {
    let change = FlagChange {
        actor: "dev",
        is_moderator: true,
        flag,
        enabled,
        expected_version: None,
    };
    let _ = issue::set_flag(&f.tracker, &f.target, &Viewer::public(), number, change, Locale::En)
        .await
        .unwrap();
}

async fn stored(f: &TrackerFixture, number: u64) -> gitquarry_tracker::storage::issues::IssueMeta {
    issue::get_unfiltered(&f.tracker, &f.target, number)
        .await
        .unwrap()
        .unwrap()
}

fn issue_page(number: u64) -> String {
    format!("/team/proj?view=issue&number={number}")
}

#[tokio::test]
async fn a_developer_locks_and_pins_from_the_issue_page() {
    let f = tracker_fixture(&[]).await;
    let number = new_issue(&f, "flaky test").await;
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;
    let page = dev.get(&app, &issue_page(number)).await;
    assert!(page.body.contains("id=\"issue-lock-form\""), "{}", page.body);
    assert!(page.body.contains("id=\"issue-pin-form\""), "{}", page.body);
    assert!(!page.body.contains("issue-locked-badge"));

    let n = number.to_string();
    for route in ["/_issues/lock", "/_issues/pin"] {
        let done = dev
            .post(&app, route, &[("repo", "team/proj"), ("number", &n), ("enabled", "1")])
            .await;
        assert_eq!(done.status, StatusCode::SEE_OTHER, "{route}: {}", done.body);
    }
    let issue = stored(&f, number).await;
    assert!(issue.locked && issue.pinned);

    let page = dev.get(&app, &issue_page(number)).await;
    assert!(page.body.contains("id=\"issue-locked-badge\""), "{}", page.body);
    assert!(page.body.contains("id=\"issue-pinned-badge\""), "{}", page.body);
    assert!(
        page.body
            .contains(&gitquarry_i18n::web::repo::issues::unlock_button(Locale::En))
    );
    // A developer still gets the comment box on a locked issue.
    assert!(page.body.contains("action=\"/_issues/comment\""), "{}", page.body);
    assert!(!page.body.contains("issue-locked-notice"));
    assert!(
        page.body
            .contains(&gitquarry_i18n::web::repo::issues::event_locked(Locale::En))
    );

    let done = dev
        .post(
            &app,
            "/_issues/lock",
            &[("repo", "team/proj"), ("number", &n), ("enabled", "0")],
        )
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert!(!stored(&f, number).await.locked);
}

#[tokio::test]
async fn a_reporter_can_neither_lock_nor_pin_and_gets_no_buttons() {
    let f = tracker_fixture(&[]).await;
    let number = new_issue(&f, "flaky test").await;
    let (app, rita) = session_as(&f, "rita", Permission::Reporter).await;
    let page = rita.get(&app, &issue_page(number)).await;
    assert!(!page.body.contains("issue-lock-form"), "{}", page.body);
    assert!(!page.body.contains("issue-pin-form"));

    let n = number.to_string();
    for route in ["/_issues/lock", "/_issues/pin"] {
        let refused = rita
            .post(&app, route, &[("repo", "team/proj"), ("number", &n), ("enabled", "1")])
            .await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{route}: {}", refused.body);
    }
    let issue = stored(&f, number).await;
    assert!(!issue.locked && !issue.pinned);
}

#[tokio::test]
async fn a_locked_issue_shows_a_reporter_the_notice_and_refuses_their_comment() {
    let f = tracker_fixture(&[]).await;
    let number = new_issue(&f, "flaky test").await;
    set(&f, number, IssueFlag::Locked, true).await;
    let (app, rita) = session_as(&f, "rita", Permission::Reporter).await;

    let page = rita.get(&app, &issue_page(number)).await;
    assert!(page.body.contains("id=\"issue-locked-badge\""), "{}", page.body);
    assert!(page.body.contains("id=\"issue-locked-notice\""), "{}", page.body);
    assert!(!page.body.contains("action=\"/_issues/comment\""), "{}", page.body);

    let n = number.to_string();
    let refused = rita
        .post(
            &app,
            "/_issues/comment",
            &[("repo", "team/proj"), ("number", &n), ("body", "hi")],
        )
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    assert!(
        issue::list_comments_unfiltered(&f.tracker, &f.target, number)
            .await
            .unwrap()
            .is_empty()
    );

    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;
    let done = dev
        .post(
            &app,
            "/_issues/comment",
            &[("repo", "team/proj"), ("number", &n), ("body", "hi")],
        )
        .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert_eq!(
        issue::list_comments_unfiltered(&f.tracker, &f.target, number)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn a_fourth_pin_goes_back_to_the_issue_with_a_notice() {
    let f = tracker_fixture(&[]).await;
    for title in ["one", "two", "three"] {
        let number = new_issue(&f, title).await;
        set(&f, number, IssueFlag::Pinned, true).await;
    }
    let fourth = new_issue(&f, "four").await;
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;
    let refused = dev
        .post(
            &app,
            "/_issues/pin",
            &[("repo", "team/proj"), ("number", &fourth.to_string()), ("enabled", "1")],
        )
        .await;
    assert_eq!(refused.status, StatusCode::SEE_OTHER, "{}", refused.body);
    assert_eq!(refused.location(), issue_page(fourth));
    let cookie = refused.cookie("gq_flash");
    let (tag, encoded) = cookie.trim_start_matches("gq_flash=").split_at(1);
    assert_eq!(tag, "e");
    let flash: String = form_urlencoded::parse(format!("x={encoded}").as_bytes())
        .map(|(_, v)| v.into_owned())
        .collect();
    let notice = gitquarry_i18n::web::repo::issues::pin_limit_reached(Locale::En, 3);
    assert_eq!(flash, notice);
    assert!(!stored(&f, fourth).await.pinned);
}

#[tokio::test]
async fn the_list_heads_with_open_pinned_issues_only() {
    let f = tracker_fixture(&[]).await;
    let open = new_issue(&f, "pinned and open").await;
    let closed = new_issue(&f, "pinned but closed").await;
    let plain = new_issue(&f, "not pinned").await;
    set(&f, open, IssueFlag::Pinned, true).await;
    set(&f, closed, IssueFlag::Pinned, true).await;
    let _ = issue::close(&f.tracker, &f.target, &Viewer::public(), closed, "dev", Locale::En)
        .await
        .unwrap();

    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let page = Session::get_as(&app, "/team/proj?view=issues", None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let heading = page
        .body
        .find("id=\"issue-pinned\"")
        .unwrap_or_else(|| panic!("no pinned section in {}", page.body));
    let entry = page.body.find(&format!("id=\"issue-pinned-{open}\"")).unwrap();
    let table = page.body.find("id=\"issue-count\"").unwrap();
    assert!(heading < entry && entry < table);
    assert!(!page.body.contains(&format!("issue-pinned-{closed}")));
    assert!(!page.body.contains(&format!("issue-pinned-{plain}")));
}

#[tokio::test]
async fn no_pinned_issue_means_no_pinned_section() {
    let f = tracker_fixture(&[]).await;
    new_issue(&f, "plain").await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let page = Session::get_as(&app, "/team/proj?view=issues", None).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!page.body.contains("issue-pinned"), "{}", page.body);
}

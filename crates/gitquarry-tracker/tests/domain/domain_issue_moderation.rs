//! Locking and pinning issues (`domain::issue::set_flag`): the `Developer`
//! bar, the pin cap, the events each change records, and what a lock does
//! to comments.

use crate::common;
use crate::signed;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{test_state, test_target};
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::DomainError;
use gitquarry_tracker::domain::issue::{self, CommentEdit, FlagChange, IssueFlag, MAX_PINNED, events};
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::issue_events::IssueEventKind;
use gitquarry_wire::tracker::{
    IssueFlagDto, IssueFlagRequest, IssueSummary, TrackerErrorBody, TrackerErrorCode, Viewer,
};
use http_body_util::BodyExt;
use s3db::Cas;
use std::sync::Arc;
use tower::ServiceExt;

fn flag(flag: IssueFlag, enabled: bool, is_moderator: bool) -> FlagChange<'static> {
    FlagChange {
        actor: "dev",
        is_moderator,
        flag,
        enabled,
        expected_version: None,
    }
}

async fn new_issue(state: &TrackerState, target: &TrackerTarget) -> u64 {
    issue::create(state, target, "title", "body", "reporter")
        .await
        .unwrap()
        .number
}

fn refusal(e: &anyhow::Error) -> &DomainError {
    e.downcast_ref::<DomainError>()
        .unwrap_or_else(|| panic!("not a refusal: {e:#}"))
}

async fn event_kinds(state: &TrackerState, target: &TrackerTarget, number: u64) -> Vec<IssueEventKind> {
    let listed = events::list(state, target, &Viewer::public(), number)
        .await
        .unwrap()
        .unwrap()
        .events;
    listed.into_iter().map(|(_id, event)| event.kind).collect()
}

#[tokio::test]
async fn below_developer_neither_locks_nor_pins() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let number = new_issue(&state, &target).await;
    for which in [IssueFlag::Locked, IssueFlag::Pinned] {
        let err = issue::set_flag(
            &state,
            &target,
            &Viewer::public(),
            number,
            flag(which, true, false),
            Locale::En,
        )
        .await
        .unwrap_err();
        assert!(matches!(refusal(&err), DomainError::Forbidden(_)), "{err:#}");
    }
    let stored = issue::get_unfiltered(&state, &target, number).await.unwrap().unwrap();
    assert!(!stored.locked && !stored.pinned);
    assert!(event_kinds(&state, &target, number).await.is_empty());
}

#[tokio::test]
async fn lock_and_pin_round_trip_and_record_one_event_each() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let number = new_issue(&state, &target).await;
    for (which, enabled) in [
        (IssueFlag::Locked, true),
        (IssueFlag::Pinned, true),
        // Already pinned: nothing written, no event.
        (IssueFlag::Pinned, true),
        (IssueFlag::Locked, false),
        (IssueFlag::Pinned, false),
    ] {
        let cas = issue::set_flag(
            &state,
            &target,
            &Viewer::public(),
            number,
            flag(which, enabled, true),
            Locale::En,
        )
        .await
        .unwrap();
        assert_eq!(cas, Cas::Ok);
    }
    let stored = issue::get_unfiltered(&state, &target, number).await.unwrap().unwrap();
    assert!(!stored.locked && !stored.pinned);
    assert_eq!(
        event_kinds(&state, &target, number).await,
        vec![
            IssueEventKind::Locked,
            IssueEventKind::Pinned,
            IssueEventKind::Unlocked,
            IssueEventKind::Unpinned,
        ]
    );
    let listed = events::list(&state, &target, &Viewer::public(), number)
        .await
        .unwrap()
        .unwrap()
        .events;
    assert!(listed.iter().all(|(_, e)| e.actor.as_deref() == Some("dev")));
}

#[tokio::test]
async fn a_stale_version_is_a_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let number = new_issue(&state, &target).await;
    let change = FlagChange {
        expected_version: Some("stale"),
        ..flag(IssueFlag::Locked, true, true)
    };
    let err = issue::set_flag(&state, &target, &Viewer::public(), number, change, Locale::En)
        .await
        .unwrap_err();
    assert!(matches!(refusal(&err), DomainError::Conflict(_)), "{err:#}");
}

#[tokio::test]
async fn a_missing_issue_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let err = issue::set_flag(
        &state,
        &test_target(),
        &Viewer::public(),
        99,
        flag(IssueFlag::Pinned, true, true),
        Locale::En,
    )
    .await
    .unwrap_err();
    assert!(matches!(refusal(&err), DomainError::NotFound(_)), "{err:#}");
}

/// Closed issues count against the cap, so pinning one is allowed but
/// takes a slot.
#[tokio::test]
async fn a_pin_past_the_cap_is_refused_naming_the_pinned_ones() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let mut pinned = Vec::new();
    for _ in 0..MAX_PINNED {
        let number = new_issue(&state, &target).await;
        pinned.push(number);
    }
    let _ = issue::close(&state, &target, &Viewer::public(), pinned[0], "dev", Locale::En)
        .await
        .unwrap();
    for &number in &pinned {
        let _ = issue::set_flag(
            &state,
            &target,
            &Viewer::public(),
            number,
            flag(IssueFlag::Pinned, true, true),
            Locale::En,
        )
        .await
        .unwrap();
    }
    let fourth = new_issue(&state, &target).await;
    let err = issue::set_flag(
        &state,
        &target,
        &Viewer::public(),
        fourth,
        flag(IssueFlag::Pinned, true, true),
        Locale::En,
    )
    .await
    .unwrap_err();
    let DomainError::LimitReached(message) = refusal(&err) else {
        panic!("not a limit refusal: {err:#}");
    };
    for number in &pinned {
        assert!(message.contains(&format!("#{number}")), "{message}");
    }
    assert!(
        !issue::get_unfiltered(&state, &target, fourth)
            .await
            .unwrap()
            .unwrap()
            .pinned
    );
    assert!(event_kinds(&state, &target, fourth).await.is_empty());

    let _ = issue::set_flag(
        &state,
        &target,
        &Viewer::public(),
        pinned[1],
        flag(IssueFlag::Pinned, false, true),
        Locale::En,
    )
    .await
    .unwrap();
    let _ = issue::set_flag(
        &state,
        &target,
        &Viewer::public(),
        fourth,
        flag(IssueFlag::Pinned, true, true),
        Locale::En,
    )
    .await
    .unwrap();
    assert!(
        issue::get_unfiltered(&state, &target, fourth)
            .await
            .unwrap()
            .unwrap()
            .pinned
    );
}

#[tokio::test]
async fn a_locked_issue_refuses_a_reporters_comment_but_takes_a_developers() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    let (reporter, dev) = (signed::account(&fake, "reporter"), signed::account(&fake, "dev"));
    let target = test_target();
    let number = new_issue(&state, &target).await;
    issue::add_comment(
        &state,
        &target,
        &Viewer::public(),
        number,
        "reporter",
        "before the lock",
        Locale::En,
    )
    .await
    .unwrap();
    let _ = issue::set_flag(
        &state,
        &target,
        &Viewer::public(),
        number,
        flag(IssueFlag::Locked, true, true),
        Locale::En,
    )
    .await
    .unwrap();

    let err = issue::add_comment(
        &state,
        &target,
        &Viewer::public(),
        number,
        "reporter",
        "after",
        Locale::En,
    )
    .await
    .unwrap_err();
    assert!(matches!(refusal(&err), DomainError::Forbidden(_)), "{err:#}");
    issue::add_comment_as(
        &state,
        &target,
        &Viewer::public(),
        number,
        signed::moderator("dev", &dev),
        "still open to us",
        Locale::En,
    )
    .await
    .unwrap();

    let comments = issue::list_comments_unfiltered(&state, &target, number).await.unwrap();
    let bodies: Vec<&str> = comments.iter().map(|(_, c)| c.body.as_str()).collect();
    assert_eq!(bodies, ["before the lock", "still open to us"]);

    let (id, _) = &comments[0];
    let edit = || CommentEdit {
        body: "edited",
        expected_version: None,
    };
    let err = issue::edit_comment(
        &state,
        &target,
        &Viewer::public(),
        issue::CommentRef { issue: number, id },
        signed::requester("reporter", &reporter),
        edit(),
        Locale::En,
    )
    .await
    .unwrap_err();
    assert!(matches!(refusal(&err), DomainError::Forbidden(_)), "{err:#}");
    // `is_moderator` lifts the lock, never the author-only bar.
    let err = issue::edit_comment(
        &state,
        &target,
        &Viewer::public(),
        issue::CommentRef { issue: number, id },
        signed::moderator("dev", &dev),
        edit(),
        Locale::En,
    )
    .await
    .unwrap_err();
    assert!(matches!(refusal(&err), DomainError::Forbidden(_)), "{err:#}");

    let _ = issue::set_flag(
        &state,
        &target,
        &Viewer::public(),
        number,
        flag(IssueFlag::Locked, false, true),
        Locale::En,
    )
    .await
    .unwrap();
    let _ = issue::edit_comment(
        &state,
        &target,
        &Viewer::public(),
        issue::CommentRef { issue: number, id },
        signed::requester("reporter", &reporter),
        edit(),
        Locale::En,
    )
    .await
    .unwrap();
    issue::add_comment(
        &state,
        &target,
        &Viewer::public(),
        number,
        "reporter",
        "after the unlock",
        Locale::En,
    )
    .await
    .unwrap();
}

async fn post(state: &Arc<TrackerState>, uri: &str, body: &impl serde::Serialize) -> (StatusCode, Vec<u8>) {
    let req = Request::post(uri)
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(body).unwrap()))
        .unwrap();
    let resp = gitquarry_tracker::web::router(Arc::clone(state))
        .oneshot(req)
        .await
        .unwrap();
    let status = resp.status();
    (status, resp.into_body().collect().await.unwrap().to_bytes().to_vec())
}

#[tokio::test]
async fn the_flag_route_sets_flags_and_answers_the_cap_with_its_code() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let pin = |is_moderator| IssueFlagRequest {
        actor: "dev".to_string(),
        is_moderator,
        flag: IssueFlagDto::Pinned,
        enabled: true,
        expected_version: None,
    };
    let mut numbers = Vec::new();
    for _ in 0..=MAX_PINNED {
        numbers.push(new_issue(&state, &target).await);
    }
    let uri = |number: u64| format!("/_internal/issues/{number}/flag?uid={}", target.uid);

    let (status, _) = post(&state, &uri(numbers[0]), &pin(false)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    for &number in &numbers[..MAX_PINNED] {
        let (status, body) = post(&state, &uri(number), &pin(true)).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    }
    let (status, body) = post(&state, &uri(numbers[MAX_PINNED]), &pin(true)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let refusal: TrackerErrorBody = serde_json::from_slice(&body).unwrap();
    assert_eq!(refusal.code, Some(TrackerErrorCode::LimitReached));

    let resp = gitquarry_tracker::web::router(Arc::clone(&state))
        .oneshot(
            Request::get(format!("/_internal/issues/{}?uid={}", numbers[0], target.uid))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let summary: IssueSummary = serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(summary.pinned);
    assert!(!summary.locked);
}

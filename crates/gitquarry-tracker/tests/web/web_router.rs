//! `web::router` driven in-process with `tower::ServiceExt::oneshot`: the
//! status each domain outcome maps to, and the core -> tracker merge push.
//! `web.rs` covers the same mapping over a socket for issues; these cover
//! the board and milestone routes and the merge notification.

use crate::common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use common::{test_state, test_target};
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::issue;
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::issue_events::{IssueEventKind, list_issue_events};
use gitquarry_tracker::storage::issues::IssueStatus;
use gitquarry_wire::tracker::Viewer;
use http_body_util::BodyExt;
use std::sync::Arc;
use tower::ServiceExt;

fn set_workflow(fake: &common::FakeCore, states: &[(&str, bool)]) {
    *fake.workflow_states.lock().unwrap() = states
        .iter()
        .map(|(id, terminal)| gitquarry_wire::tracker::WorkflowState {
            id: (*id).to_string(),
            name: id.to_uppercase(),
            terminal: *terminal,
        })
        .collect();
}

async fn call(
    state: &Arc<TrackerState>,
    method: Method,
    uri: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, String) {
    let mut req = Request::builder().method(method).uri(uri);
    let body = match body {
        Some(json) => {
            req = req.header("content-type", "application/json");
            Body::from(json.to_string())
        }
        None => Body::empty(),
    };
    let resp = gitquarry_tracker::web::router(Arc::clone(state))
        .oneshot(req.body(body).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn an_invalid_milestone_is_a_400_with_its_message() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let uid = test_target().uid;
    let (status, body) = call(
        &state,
        Method::POST,
        &format!("/_internal/milestones?uid={uid}"),
        Some(serde_json::json!({ "title": " ", "description": "", "due_date": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("error"), "{body}");
}

#[tokio::test]
async fn a_missing_milestone_is_a_404() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let uid = test_target().uid;
    let (status, _) = call(
        &state,
        Method::POST,
        &format!("/_internal/milestones/42/close?uid={uid}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_missing_board_column_is_a_404() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let uid = test_target().uid;
    let (status, _) = call(
        &state,
        Method::POST,
        &format!("/_internal/board/columns/9/remove?uid={uid}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn editing_a_comment_that_is_not_yours_is_a_403() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let created = issue::create(&state, &target, "Bug", "b", "alice").await.unwrap();
    issue::add_comment(
        &state,
        &target,
        &Viewer::public(),
        created.number,
        "alice",
        "mine",
        Locale::En,
    )
    .await
    .unwrap();
    let (comment_id, _) = issue::list_comments_unfiltered(&state, &target, created.number)
        .await
        .unwrap()
        .remove(0);
    let uid = target.uid;
    let (status, _) = call(
        &state,
        Method::POST,
        &format!(
            "/_internal/issues/{}/comments/{comment_id}/edit?uid={uid}",
            created.number
        ),
        Some(serde_json::json!({ "actor": "mallory", "body": "theirs" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_request_without_uid_is_a_400() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let (status, body) = call(&state, Method::GET, "/_internal/milestones", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("missing ?uid="), "{body}");
}

#[tokio::test]
async fn an_unknown_route_is_a_404() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let (status, _) = call(&state, Method::GET, "/_internal/nope", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

async fn merge_notification(state: &Arc<TrackerState>, uid: &str, title: &str, description: &str) -> StatusCode {
    call(
        state,
        Method::POST,
        "/_internal/tracker/merge-request-merged",
        Some(serde_json::json!({
            "repo_uid": uid, "mr_number": 7, "actor": "bob", "title": title, "description": description,
        })),
    )
    .await
    .0
}

#[tokio::test]
async fn a_merge_closes_the_issues_its_title_and_description_reference() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    for title in ["one", "two", "three"] {
        issue::create(&state, &target, title, "", "alice").await.unwrap();
    }
    let status = merge_notification(&state, target.uid.as_str(), "Fixes #1", "also closes #3").await;
    assert_eq!(status, StatusCode::OK);
    let open = |n| {
        let (state, target) = (Arc::clone(&state), target.clone());
        async move { issue::get_unfiltered(&state, &target, n).await.unwrap().unwrap().status }
    };
    assert_eq!(open(1).await, IssueStatus::Closed);
    assert_eq!(open(2).await, IssueStatus::Open);
    assert_eq!(open(3).await, IssueStatus::Closed);
}

#[tokio::test]
async fn a_merge_referencing_a_missing_issue_still_answers_200() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let status = merge_notification(&state, target.uid.as_str(), "Fixes #99", "").await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_malformed_merge_body_is_rejected_before_the_handler() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let (status, _) = call(
        &state,
        Method::POST,
        "/_internal/tracker/merge-request-merged",
        Some(serde_json::json!({ "title": "Fixes #1" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn a_transition_moves_the_issue_and_its_summary_carries_the_state_and_derived_status() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, &[("todo", false), ("done", true)]);
    let target = test_target();
    let created = issue::create(&state, &target, "Bug", "b", "alice").await.unwrap();
    let uid = target.uid;

    let (status, body) = call(
        &state,
        Method::POST,
        &format!("/_internal/issues/{}/transition?uid={uid}", created.number),
        Some(serde_json::json!({ "actor": "alice", "state": "done" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, "true");

    let (status, body) = call(
        &state,
        Method::GET,
        &format!("/_internal/issues/{}?uid={uid}", created.number),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let summary: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(summary["state"], "done");
    assert_eq!(summary["status"], "Closed");
    assert_eq!(summary["closed_by"], "alice");
    assert_eq!(summary["close_reason"], serde_json::json!({ "type": "manual" }));

    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/_internal/issues/{}/events?uid={uid}", created.number),
        None,
    )
    .await;
    let events: gitquarry_wire::tracker::IssueEventsDto = serde_json::from_str(&body).unwrap();
    assert_eq!(events.events.len(), 1);
    assert_eq!(events.events[0].actor.as_deref(), Some("alice"));
}

/// The actor is stored as given, so one that core's username rules would
/// refuse is turned away before anything is written.
#[tokio::test]
async fn a_write_with_a_malformed_actor_is_a_400_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let created = issue::create(&state, &target, "Bug", "b", "alice").await.unwrap();
    let uid = target.uid.clone();
    for actor in ["", " ", "a/b", "a\nb", &"x".repeat(129)] {
        for (route, json) in [
            ("close", serde_json::json!({ "actor": actor })),
            ("transition", serde_json::json!({ "actor": actor, "state": "closed" })),
            (
                "change",
                serde_json::json!({ "actor": actor, "change": { "op": "set_estimate", "value": 3 } }),
            ),
        ] {
            let (status, body) = call(
                &state,
                Method::POST,
                &format!("/_internal/issues/{}/{route}?uid={uid}", created.number),
                Some(json),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{route} {actor:?}: {body}");
        }
    }
    let stored = issue::get_unfiltered(&state, &target, created.number)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, IssueStatus::Open);
    assert_eq!(stored.estimate, None);
}

#[tokio::test]
async fn a_merge_records_who_merged_it_on_the_closing_event() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    issue::create(&state, &target, "one", "", "alice").await.unwrap();
    let status = merge_notification(&state, target.uid.as_str(), "Fixes #1", "").await;
    assert_eq!(status, StatusCode::OK);
    let closed = issue::get_unfiltered(&state, &target, 1).await.unwrap().unwrap();
    assert_eq!(closed.closed_by.as_deref(), Some("!7"));
    let listed = issue::events::list(&state, &target, &Viewer::public(), 1)
        .await
        .unwrap()
        .unwrap()
        .events;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].1.actor.as_deref(), Some("bob"));
}

#[tokio::test]
async fn a_transition_to_an_unknown_state_is_a_400() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let created = issue::create(&state, &target, "Bug", "b", "alice").await.unwrap();
    let uid = target.uid;
    let (status, body) = call(
        &state,
        Method::POST,
        &format!("/_internal/issues/{}/transition?uid={uid}", created.number),
        Some(serde_json::json!({ "actor": "alice", "state": "nope" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("nope"), "{body}");
}

#[tokio::test]
async fn a_created_issue_carries_its_priority_and_kind_in_the_summary() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let uid = test_target().uid;
    let (status, body) = call(
        &state,
        Method::POST,
        &format!("/_internal/issues?uid={uid}"),
        Some(serde_json::json!({ "title": "Bug", "body": "b", "actor": "alice", "priority": "high", "kind": "bug" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let summary: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(summary["priority"], "high");
    assert_eq!(summary["kind"], "bug");
}

#[tokio::test]
async fn an_edit_with_an_unknown_kind_is_a_400_with_its_message() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let created = issue::create(&state, &target, "Bug", "b", "alice").await.unwrap();
    let uid = target.uid;
    let (status, body) = call(
        &state,
        Method::POST,
        &format!("/_internal/issues/{}/edit?uid={uid}", created.number),
        Some(serde_json::json!({
            "actor": "alice", "title": "Bug", "body": "b", "labels_csv": "", "assignees_csv": "", "milestone": null,
            "kind": "nope",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("nope"), "{body}");
}

#[tokio::test]
async fn the_issue_list_reads_only_the_numbers_asked_for() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    for title in ["one", "two", "three"] {
        issue::create(&state, &target, title, "", "alice").await.unwrap();
    }
    let uid = &target.uid;

    let (status, body) = call(
        &state,
        Method::GET,
        &format!("/_internal/issues?uid={uid}&numbers=3,1,99,3"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let listed: Vec<gitquarry_wire::tracker::IssueSummary> = serde_json::from_str(&body).unwrap();
    assert_eq!(listed.iter().map(|i| i.number).collect::<Vec<_>>(), vec![3, 1]);

    let (status, _) = call(
        &state,
        Method::GET,
        &format!("/_internal/issues?uid={uid}&numbers=1,x"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let too_many = (1..=201).map(|n| n.to_string()).collect::<Vec<_>>().join(",");
    let (status, _) = call(
        &state,
        Method::GET,
        &format!("/_internal/issues?uid={uid}&numbers={too_many}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

async fn reference(state: &Arc<TrackerState>, uid: &str, mr_number: u64, actor: &str, issues: &[u64]) -> StatusCode {
    call(
        state,
        Method::POST,
        "/_internal/tracker/merge-request-referenced",
        Some(serde_json::json!({ "repo_uid": uid, "mr_number": mr_number, "actor": actor, "issues": issues })),
    )
    .await
    .0
}

/// Actor and merge request of every event on `number`; any other kind fails.
async fn references(state: &TrackerState, target: &TrackerTarget, number: u64) -> Vec<(String, u64)> {
    // From storage, where one left on a number with no issue would show.
    let listed = list_issue_events(&state.backend, &state.cipher, &target.uid, number)
        .await
        .unwrap()
        .events;
    listed
        .into_iter()
        .map(|(_, event)| match event.kind {
            IssueEventKind::ReferencedByMergeRequest { number } => (event.actor.unwrap(), number),
            other => panic!("{other:?}"),
        })
        .collect()
}

#[tokio::test]
async fn a_reference_is_recorded_once_per_merge_request_on_each_issue_there_is() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    for title in ["one", "two", "three"] {
        issue::create(&state, &target, title, "", "alice").await.unwrap();
    }
    let uid = target.uid.as_str();
    assert_eq!(reference(&state, uid, 7, "bob", &[1, 3, 99]).await, StatusCode::OK);
    assert_eq!(reference(&state, uid, 7, "carol", &[1, 2]).await, StatusCode::OK);
    assert_eq!(reference(&state, uid, 8, "carol", &[1]).await, StatusCode::OK);

    let by = |actor: &str, number| (actor.to_string(), number);
    assert_eq!(references(&state, &target, 1).await, [by("bob", 7), by("carol", 8)]);
    assert_eq!(references(&state, &target, 2).await, [by("carol", 7)]);
    assert_eq!(references(&state, &target, 3).await, [by("bob", 7)]);
    assert!(references(&state, &target, 99).await.is_empty());
}

#[tokio::test]
async fn a_reference_with_a_malformed_actor_or_repo_is_a_400_and_records_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    issue::create(&state, &target, "one", "", "alice").await.unwrap();
    let uid = target.uid.as_str();
    for (uid, actor) in [(uid, ""), (uid, "a/b"), (uid, "a\nb"), ("../x", "bob")] {
        assert_eq!(
            reference(&state, uid, 7, actor, &[1]).await,
            StatusCode::BAD_REQUEST,
            "{uid} {actor:?}"
        );
    }
    assert!(references(&state, &target, 1).await.is_empty());
}

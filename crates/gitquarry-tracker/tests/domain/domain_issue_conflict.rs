//! Optimistic concurrency on tracker edits: an edit carrying the version it
//! was made against is refused once the entity has moved on, through the
//! domain functions and through the loopback routes.

use crate::common;
use crate::signed;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use common::{test_state, test_target};
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::{DomainError, issue, milestone};
use gitquarry_tracker::state::TrackerState;
use gitquarry_wire::tracker::{
    IssueCommentDto, IssueSummary, MilestoneSummaryDto, TrackerErrorBody, TrackerErrorCode, Viewer,
};
use http_body_util::BodyExt;
use s3db::Cas;
use std::sync::Arc;
use tower::ServiceExt;

fn issue_edit<'a>(title: &'a str, expected_version: Option<&'a str>) -> issue::IssueEdit<'a> {
    issue::IssueEdit {
        actor: "alice",
        title,
        body: "b",
        labels_csv: "",
        assignees_csv: "",
        milestone: None,
        fields: Default::default(),
        expected_version,
    }
}

fn milestone_edit<'a>(title: &'a str, expected_version: Option<&'a str>) -> milestone::MilestoneEdit<'a> {
    milestone::MilestoneEdit {
        title,
        description: "",
        due_date: "",
        start_date: "",
        expected_version,
    }
}

fn is_conflict(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref::<DomainError>(), Some(DomainError::Conflict(_)))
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
async fn an_issue_edit_against_a_stale_version_is_refused_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let created = issue::create(&state, &target, "Bug", "b", "alice").await.unwrap();
    let (_, seen) = issue::get_versioned(&state, &target, &Viewer::public(), created.number)
        .await
        .unwrap()
        .unwrap();

    let first = issue::edit(
        &state,
        &target,
        &Viewer::public(),
        created.number,
        issue_edit("Theirs", Some(&seen)),
        Locale::En,
    )
    .await
    .unwrap();
    assert_eq!(first, Cas::Ok);

    let err = issue::edit(
        &state,
        &target,
        &Viewer::public(),
        created.number,
        issue_edit("Mine", Some(&seen)),
        Locale::En,
    )
    .await
    .unwrap_err();
    assert!(is_conflict(&err), "{err:#}");
    let stored = issue::get_unfiltered(&state, &target, created.number)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.title, "Theirs");
}

#[tokio::test]
async fn an_issue_edit_against_the_current_version_lands_and_moves_it() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let created = issue::create(&state, &target, "Bug", "b", "alice").await.unwrap();
    let (_, before) = issue::get_versioned(&state, &target, &Viewer::public(), created.number)
        .await
        .unwrap()
        .unwrap();

    let cas = issue::edit(
        &state,
        &target,
        &Viewer::public(),
        created.number,
        issue_edit("Fixed", Some(&before)),
        Locale::En,
    )
    .await
    .unwrap();
    assert_eq!(cas, Cas::Ok);
    let (stored, after) = issue::get_versioned(&state, &target, &Viewer::public(), created.number)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.title, "Fixed");
    assert_ne!(before, after);
}

#[tokio::test]
async fn an_issue_edit_without_a_version_still_writes_over_a_newer_one() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let created = issue::create(&state, &target, "Bug", "b", "alice").await.unwrap();
    let _ = issue::edit(
        &state,
        &target,
        &Viewer::public(),
        created.number,
        issue_edit("Theirs", None),
        Locale::En,
    )
    .await
    .unwrap();

    let cas = issue::edit(
        &state,
        &target,
        &Viewer::public(),
        created.number,
        issue_edit("Mine", None),
        Locale::En,
    )
    .await
    .unwrap();
    assert_eq!(cas, Cas::Ok);
}

#[tokio::test]
async fn a_comment_edit_against_a_stale_version_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    let alice = signed::account(&fake, "alice");
    let target = test_target();
    let created = issue::create(&state, &target, "Bug", "b", "alice").await.unwrap();
    issue::add_comment(
        &state,
        &target,
        &Viewer::public(),
        created.number,
        "alice",
        "first",
        Locale::En,
    )
    .await
    .unwrap();
    let (id, _, seen) = issue::list_readable_comments(&state, &target, &Viewer::public(), created.number)
        .await
        .unwrap()
        .unwrap()
        .items
        .remove(0);
    let edit = |body| issue::CommentEdit {
        body,
        expected_version: seen.as_deref(),
    };

    let first = issue::edit_comment(
        &state,
        &target,
        &Viewer::public(),
        issue::CommentRef {
            issue: created.number,
            id: &id,
        },
        signed::requester("alice", &alice),
        edit("second"),
        Locale::En,
    )
    .await
    .unwrap();
    assert_eq!(first, Cas::Ok);
    let err = issue::edit_comment(
        &state,
        &target,
        &Viewer::public(),
        issue::CommentRef {
            issue: created.number,
            id: &id,
        },
        signed::requester("alice", &alice),
        edit("third"),
        Locale::En,
    )
    .await
    .unwrap_err();
    assert!(is_conflict(&err), "{err:#}");
    let comments = issue::list_comments_unfiltered(&state, &target, created.number)
        .await
        .unwrap();
    assert_eq!(comments[0].1.body, "second");
}

#[tokio::test]
async fn a_milestone_edit_against_a_stale_version_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let created = milestone::create(&state, &target, "v1", "", "", "").await.unwrap();
    let seen = milestone::version(&created);

    let _ = milestone::edit(
        &state,
        &target,
        created.number,
        milestone_edit("v1.0", Some(&seen)),
        Locale::En,
    )
    .await
    .unwrap();
    let err = milestone::edit(
        &state,
        &target,
        created.number,
        milestone_edit("v1.1", Some(&seen)),
        Locale::En,
    )
    .await
    .unwrap_err();
    assert!(is_conflict(&err), "{err:#}");
    let stored = milestone::get(&state, &target, created.number).await.unwrap().unwrap();
    assert_eq!(stored.title, "v1.0");
}

#[tokio::test]
async fn a_milestone_version_survives_its_issue_counts_moving() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let created = milestone::create(&state, &target, "v1", "", "", "").await.unwrap();
    let seen = milestone::version(&created);
    let bug = issue::create(&state, &target, "Bug", "b", "alice").await.unwrap();
    let assign = issue::IssueEdit {
        actor: "alice",
        milestone: Some(created.number),
        ..issue_edit("Bug", None)
    };
    let _ = issue::edit(&state, &target, &Viewer::public(), bug.number, assign, Locale::En)
        .await
        .unwrap();
    assert_eq!(
        milestone::get(&state, &target, created.number)
            .await
            .unwrap()
            .unwrap()
            .open_issues,
        1
    );

    let cas = milestone::edit(
        &state,
        &target,
        created.number,
        milestone_edit("v1.0", Some(&seen)),
        Locale::En,
    )
    .await
    .unwrap();
    assert_eq!(cas, Cas::Ok);
}

#[tokio::test]
async fn the_routes_hand_out_versions_and_answer_a_stale_edit_with_a_typed_409() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    let alice = signed::account(&fake, "alice");
    let target = test_target();
    let uid = target.uid.clone();
    let created = issue::create(&state, &target, "Bug", "b", "alice").await.unwrap();
    let n = created.number;
    let (_, added) = call(
        &state,
        Method::POST,
        &format!("/_internal/issues/{n}/comments?uid={uid}"),
        Some(serde_json::json!({ "actor": "alice", "body": "first" })),
    )
    .await;
    milestone::create(&state, &target, "v1", "", "", "").await.unwrap();

    let (_, body) = call(&state, Method::GET, &format!("/_internal/issues/{n}?uid={uid}"), None).await;
    let issue_version = serde_json::from_str::<IssueSummary>(&body).unwrap().version.unwrap();
    let (_, body) = call(
        &state,
        Method::GET,
        &format!("/_internal/issues/{n}/comments?uid={uid}"),
        None,
    )
    .await;
    let comment = serde_json::from_str::<Vec<IssueCommentDto>>(&body).unwrap().remove(0);
    let added = serde_json::from_str::<IssueCommentDto>(&added).unwrap();
    assert_eq!((&added.id, &added.version), (&comment.id, &comment.version));
    assert!(added.version.is_some());
    let (_, body) = call(&state, Method::GET, &format!("/_internal/milestones/1?uid={uid}"), None).await;
    let milestone_version = serde_json::from_str::<MilestoneSummaryDto>(&body)
        .unwrap()
        .version
        .unwrap();

    let _ = issue::edit(
        &state,
        &target,
        &Viewer::public(),
        n,
        issue_edit("Theirs", None),
        Locale::En,
    )
    .await
    .unwrap();
    let _ = issue::edit_comment(
        &state,
        &target,
        &Viewer::public(),
        issue::CommentRef {
            issue: n,
            id: &comment.id,
        },
        signed::requester("alice", &alice),
        issue::CommentEdit {
            body: "theirs",
            expected_version: None,
        },
        Locale::En,
    )
    .await
    .unwrap();
    let _ = milestone::edit(&state, &target, 1, milestone_edit("v1.0", None), Locale::En)
        .await
        .unwrap();

    let stale = [
        (
            format!("/_internal/issues/{n}/edit?uid={uid}"),
            serde_json::json!({
                "actor": "alice", "title": "Mine", "body": "b", "labels_csv": "", "assignees_csv": "",
                "milestone": null, "expected_version": issue_version,
            }),
        ),
        (
            format!("/_internal/issues/{n}/comments/{}/edit?uid={uid}", comment.id),
            serde_json::json!({
                "actor": "alice", "actor_uid": alice, "body": "mine", "expected_version": comment.version,
            }),
        ),
        (
            format!("/_internal/milestones/1/edit?uid={uid}"),
            serde_json::json!({
                "title": "v2", "description": "", "due_date": "", "expected_version": milestone_version,
            }),
        ),
    ];
    for (uri, json) in stale {
        let (status, body) = call(&state, Method::POST, &uri, Some(json)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{uri}: {body}");
        let refusal: TrackerErrorBody = serde_json::from_str(&body).unwrap();
        assert_eq!(refusal.code, Some(TrackerErrorCode::EditConflict), "{uri}: {body}");
    }
}

#[tokio::test]
async fn a_malformed_expected_version_is_a_400() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let created = issue::create(&state, &target, "Bug", "b", "alice").await.unwrap();
    for version in [String::new(), "x".repeat(257), "a\nb".to_string()] {
        let (status, body) = call(
            &state,
            Method::POST,
            &format!("/_internal/issues/{}/edit?uid={}", created.number, target.uid),
            Some(serde_json::json!({
                "actor": "alice", "title": "Mine", "body": "b", "labels_csv": "", "assignees_csv": "",
                "milestone": null, "expected_version": version,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
}

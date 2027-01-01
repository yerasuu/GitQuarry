//! The issue event thread: `domain::issue::events::diff`, what `edit` and
//! `change` record, the read cap, unknown kinds, and the read route.

use crate::common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{test_state, test_target};
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::issue::{self, IssueChange, events};
use gitquarry_tracker::storage::issue_events::{self, IssueEvent, IssueEventKind, IssueEvents, MAX_EVENTS_READ};
use gitquarry_tracker::storage::issues::IssueMeta;
use gitquarry_wire::tracker::Viewer;
use http_body_util::BodyExt;
use std::sync::Arc;
use tower::ServiceExt;

fn kinds(events: Vec<(String, IssueEvent)>) -> Vec<IssueEventKind> {
    events.into_iter().map(|(_id, event)| event.kind).collect()
}

#[test]
fn diff_names_each_changed_field_and_ignores_reordering() {
    let before = IssueMeta {
        title: "old".to_string(),
        labels: vec!["bug".to_string(), "docs".to_string()],
        assignees: vec!["alice".to_string()],
        milestone: Some(1),
        body: "one".to_string(),
        ..IssueMeta::default()
    };
    let after = IssueMeta {
        title: "new".to_string(),
        labels: vec!["ui".to_string(), "docs".to_string()],
        assignees: vec!["alice".to_string(), "bob".to_string()],
        milestone: None,
        priority: Some("high".to_string()),
        estimate: Some(3),
        time_estimate: Some(90),
        body: "two".to_string(),
        ..IssueMeta::default()
    };
    assert_eq!(
        events::diff(&before, &after),
        [
            IssueEventKind::Renamed {
                from: "old".to_string(),
                to: "new".to_string()
            },
            IssueEventKind::Labeled {
                label: "ui".to_string()
            },
            IssueEventKind::Unlabeled {
                label: "bug".to_string()
            },
            IssueEventKind::Assigned {
                user: "bob".to_string()
            },
            IssueEventKind::MilestoneChanged {
                from: Some(1),
                to: None
            },
            IssueEventKind::PriorityChanged {
                from: None,
                to: Some("high".to_string())
            },
            IssueEventKind::EstimateChanged {
                from: None,
                to: Some(3)
            },
            IssueEventKind::TimeEstimateChanged {
                from: None,
                to: Some(90)
            },
        ]
    );

    let reordered = IssueMeta {
        labels: vec!["docs".to_string(), "bug".to_string()],
        ..before.clone()
    };
    assert!(events::diff(&before, &reordered).is_empty());
}

#[tokio::test]
async fn edit_and_change_record_what_they_changed_and_a_no_op_records_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    fake.labels.lock().unwrap().insert("bug".to_string());
    let target = test_target();
    let number = issue::create(&state, &target, "title", "body", "alice")
        .await
        .unwrap()
        .number;

    let edit = issue::IssueEdit {
        actor: "alice",
        title: "renamed",
        body: "body",
        labels_csv: "bug",
        assignees_csv: "",
        milestone: None,
        fields: Default::default(),
        expected_version: None,
    };
    let _ = issue::edit(&state, &target, &Viewer::public(), number, edit, Locale::En)
        .await
        .unwrap();
    let _ = issue::change(
        &state,
        &target,
        &Viewer::public(),
        number,
        "alice",
        IssueChange::AddLabel("bug"),
        Locale::En,
    )
    .await
    .unwrap();
    let _ = issue::change(
        &state,
        &target,
        &Viewer::public(),
        number,
        "alice",
        IssueChange::SetEstimate(Some(5)),
        Locale::En,
    )
    .await
    .unwrap();

    let IssueEvents {
        events: listed,
        partial,
        ..
    } = events::list(&state, &target, &Viewer::public(), number)
        .await
        .unwrap()
        .unwrap();
    assert!(!partial);
    assert!(
        listed
            .iter()
            .all(|(_id, event)| event.actor.as_deref() == Some("alice"))
    );
    assert_eq!(
        kinds(listed),
        [
            IssueEventKind::Renamed {
                from: "title".to_string(),
                to: "renamed".to_string()
            },
            IssueEventKind::Labeled {
                label: "bug".to_string()
            },
            IssueEventKind::EstimateChanged {
                from: None,
                to: Some(5)
            },
        ]
    );
}

#[tokio::test]
async fn a_relations_edit_records_each_link_it_changed_on_both_issues() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let mut numbers = Vec::new();
    for title in ["epic", "edited", "blocked", "blocker"] {
        numbers.push(issue::create(&state, &target, title, "", "alice").await.unwrap().number);
    }
    let [epic, edited, blocked, blocker] = numbers[..] else {
        unreachable!()
    };
    let linked = issue::RelationsEdit {
        actor: "alice",
        parent: Some(epic),
        blocks: &[blocked],
        blocked_by: &[blocker],
        estimate: None,
        is_moderator: true,
    };
    let _ = issue::edit_relations(&state, &target, &Viewer::public(), edited, linked, Locale::En)
        .await
        .unwrap();
    let unlinked = issue::RelationsEdit {
        actor: "alice",
        parent: None,
        blocks: &[],
        blocked_by: &[blocker],
        estimate: None,
        is_moderator: true,
    };
    let _ = issue::edit_relations(&state, &target, &Viewer::public(), edited, unlinked, Locale::En)
        .await
        .unwrap();

    let listed = events::list(&state, &target, &Viewer::public(), edited)
        .await
        .unwrap()
        .unwrap()
        .events;
    assert_eq!(
        kinds(listed),
        [
            IssueEventKind::ParentChanged {
                from: None,
                to: Some(epic)
            },
            IssueEventKind::BlocksAdded { issue: blocked },
            IssueEventKind::BlockedByAdded { issue: blocker },
            IssueEventKind::ParentChanged {
                from: Some(epic),
                to: None
            },
            IssueEventKind::BlocksRemoved { issue: blocked },
        ]
    );
    let mirrored = events::list(&state, &target, &Viewer::public(), blocked)
        .await
        .unwrap()
        .unwrap()
        .events;
    assert_eq!(
        kinds(mirrored),
        [
            IssueEventKind::BlockedByAdded { issue: edited },
            IssueEventKind::BlockedByRemoved { issue: edited },
        ]
    );
    let mirrored = events::list(&state, &target, &Viewer::public(), blocker)
        .await
        .unwrap()
        .unwrap()
        .events;
    assert_eq!(kinds(mirrored), [IssueEventKind::BlocksAdded { issue: edited }]);
}

#[tokio::test]
async fn a_refused_edit_records_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let number = issue::create(&state, &target, "title", "body", "alice")
        .await
        .unwrap()
        .number;
    let edit = issue::IssueEdit {
        actor: "alice",
        title: "renamed",
        body: "body",
        labels_csv: "",
        assignees_csv: "",
        milestone: None,
        fields: Default::default(),
        expected_version: Some("stale"),
    };
    issue::edit(&state, &target, &Viewer::public(), number, edit, Locale::En)
        .await
        .unwrap_err();
    let listed = events::list(&state, &target, &Viewer::public(), number)
        .await
        .unwrap()
        .unwrap()
        .events;
    assert!(listed.is_empty());
}

#[tokio::test]
async fn an_event_of_an_unknown_type_reads_as_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    issue::create(&state, &target, "Bug", "b", "alice").await.unwrap();
    let raw = serde_json::json!({
        "actor": "alice",
        "created_at": "2026-01-01T00:00:00Z",
        "kind": { "type": "pinned_by_a_newer_tracker", "extra": 1 },
    });
    let _ = s3db::Collection::new_owned(format!("repos/{}/issues/1/events", target.uid))
        .put(
            state.backend.as_ref(),
            &state.cipher,
            "00000000000000000000000000000001-00000000",
            &raw,
            None,
        )
        .await
        .unwrap();
    let listed = events::list(&state, &target, &Viewer::public(), 1)
        .await
        .unwrap()
        .unwrap()
        .events;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].1.kind, IssueEventKind::Unknown);
    assert_eq!(listed[0].1.actor.as_deref(), Some("alice"));
}

#[tokio::test]
async fn a_read_keeps_only_the_newest_events_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    issue::create(&state, &target, "Bug", "b", "alice").await.unwrap();
    for n in 0..=MAX_EVENTS_READ as u32 {
        let event = IssueEvent {
            kind: IssueEventKind::EstimateChanged {
                from: None,
                to: Some(n),
            },
            ..IssueEvent::default()
        };
        issue_events::add_issue_event(state.backend.as_ref(), &state.cipher, &target.uid, 1, &event)
            .await
            .unwrap();
    }
    let IssueEvents {
        events: listed,
        partial,
        ..
    } = events::list(&state, &target, &Viewer::public(), 1)
        .await
        .unwrap()
        .unwrap();
    assert!(partial);
    assert_eq!(listed.len(), MAX_EVENTS_READ);
    assert_eq!(
        listed[0].1.kind,
        IssueEventKind::EstimateChanged {
            from: None,
            to: Some(1)
        }
    );
    assert_eq!(
        listed[MAX_EVENTS_READ - 1].1.kind,
        IssueEventKind::EstimateChanged {
            from: None,
            to: Some(MAX_EVENTS_READ as u32)
        }
    );
}

async fn get(state: &Arc<gitquarry_tracker::state::TrackerState>, uri: &str) -> (StatusCode, Vec<u8>) {
    let resp = gitquarry_tracker::web::router(Arc::clone(state))
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    (status, resp.into_body().collect().await.unwrap().to_bytes().to_vec())
}

#[tokio::test]
async fn the_events_route_answers_the_thread_and_refuses_a_bad_uid() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let number = issue::create(&state, &target, "title", "body", "alice")
        .await
        .unwrap()
        .number;
    let _ = issue::change(
        &state,
        &target,
        &Viewer::public(),
        number,
        "alice",
        IssueChange::SetEstimate(Some(2)),
        Locale::En,
    )
    .await
    .unwrap();

    let (status, body) = get(&state, &format!("/_internal/issues/{number}/events?uid={}", target.uid)).await;
    assert_eq!(status, StatusCode::OK);
    let dto: gitquarry_wire::tracker::IssueEventsDto = serde_json::from_slice(&body).unwrap();
    assert!(!dto.partial);
    assert_eq!(dto.events.len(), 1);
    assert!(!dto.events[0].id.is_empty());
    assert_eq!(
        dto.events[0].kind,
        gitquarry_wire::tracker::IssueEventKindDto::EstimateChanged {
            from: None,
            to: Some(2)
        }
    );

    let (status, _) = get(&state, &format!("/_internal/issues/{number}/events?uid=../x")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

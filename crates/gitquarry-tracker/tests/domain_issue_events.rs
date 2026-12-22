//! The issue event thread: `domain::issue::events::diff`, what `edit` and
//! `change` record, the read cap, unknown kinds, and the read route.

mod common;

use common::{test_state, test_target};
use gitquarry_tracker::domain::issue::events;
use gitquarry_tracker::storage::issue_events::{self, IssueEvent, IssueEventKind, MAX_EVENTS_READ};
use gitquarry_tracker::storage::issues::IssueMeta;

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
        ]
    );

    let reordered = IssueMeta {
        labels: vec!["docs".to_string(), "bug".to_string()],
        ..before.clone()
    };
    assert!(events::diff(&before, &reordered).is_empty());
}

#[tokio::test]
async fn an_event_of_an_unknown_type_reads_as_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let raw = serde_json::json!({
        "actor": "alice",
        "created_at": "2026-01-01T00:00:00Z",
        "kind": { "type": "pinned_by_a_newer_tracker", "extra": 1 },
    });
    s3db::Collection::new_owned(format!("repos/{}/issues/1/events", target.uid))
        .put(
            state.backend.as_ref(),
            &state.cipher,
            "00000000000000000000000000000001-00000000",
            &raw,
            None,
        )
        .await
        .unwrap();
    let (listed, _) = events::list(&state, &target, 1).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].1.kind, IssueEventKind::Unknown);
    assert_eq!(listed[0].1.actor.as_deref(), Some("alice"));
}

#[tokio::test]
async fn a_read_keeps_only_the_newest_events_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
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
    let (listed, partial) = events::list(&state, &target, 1).await.unwrap();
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

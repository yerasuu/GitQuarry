//! An issue's priority and kind: set through `create_with_fields`/`edit`,
//! checked against the repo's effective sets.

use crate::common;

use common::{test_state, test_target};
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::DomainError;
use gitquarry_tracker::domain::issue::*;
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_wire::tracker::{IssueChoice, Viewer};
use s3db::Cas;

fn fields<'a>(priority: Option<&'a str>, kind: Option<&'a str>) -> IssueFields<'a> {
    IssueFields { priority, kind }
}

async fn edit_fields(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    fields: IssueFields<'_>,
) -> anyhow::Result<Cas> {
    let request = IssueEdit {
        actor: "alice",
        title: "Bug",
        body: "b",
        labels_csv: "",
        assignees_csv: "",
        expected_version: None,
        milestone: None,
        fields,
    };
    edit(state, target, &Viewer::public(), number, request, Locale::En).await
}

fn assert_invalid(result: anyhow::Result<impl std::fmt::Debug>, needle: &str) {
    let err = result.expect_err("an unknown id must be refused");
    match err.downcast_ref::<DomainError>() {
        Some(DomainError::Invalid(m)) => assert!(m.contains(needle), "{m}"),
        other => panic!("expected DomainError::Invalid, got {other:?}"),
    }
}

#[tokio::test]
async fn a_new_issue_takes_a_default_priority_and_kind() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let issue = create_with_fields(
        &state,
        &target,
        "Bug",
        "b",
        "alice",
        fields(Some("urgent"), Some("bug")),
        Locale::En,
    )
    .await
    .unwrap();
    let read = get_unfiltered(&state, &target, issue.number).await.unwrap().unwrap();
    assert_eq!(read.priority.as_deref(), Some("urgent"));
    assert_eq!(read.kind.as_deref(), Some("bug"));
}

#[tokio::test]
async fn an_unknown_priority_or_kind_is_refused_and_nothing_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    assert_invalid(
        create_with_fields(
            &state,
            &target,
            "Bug",
            "b",
            "alice",
            fields(Some("p9"), None),
            Locale::En,
        )
        .await,
        "p9",
    );
    assert_invalid(
        create_with_fields(
            &state,
            &target,
            "Bug",
            "b",
            "alice",
            fields(None, Some("nope")),
            Locale::En,
        )
        .await,
        "nope",
    );
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();
    assert_invalid(
        edit_fields(&state, &target, issue.number, fields(Some("p9"), None)).await,
        "p9",
    );
    let read = get_unfiltered(&state, &target, issue.number).await.unwrap().unwrap();
    assert_eq!(read.priority, None);
}

#[tokio::test]
async fn a_repo_with_its_own_sets_accepts_only_those() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    let target = test_target();
    fake.issue_fields.lock().unwrap().priorities = vec![IssueChoice {
        id: "p0".to_string(),
        name: "P0".to_string(),
        level: None,
    }];
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();
    assert_invalid(
        edit_fields(&state, &target, issue.number, fields(Some("urgent"), None)).await,
        "urgent",
    );
    assert_eq!(
        edit_fields(&state, &target, issue.number, fields(Some("p0"), Some("task")))
            .await
            .unwrap(),
        Cas::Ok
    );
    let read = get_unfiltered(&state, &target, issue.number).await.unwrap().unwrap();
    assert_eq!(read.priority.as_deref(), Some("p0"));
    assert_eq!(read.kind.as_deref(), Some("task"));
}

#[tokio::test]
async fn an_edit_replaces_and_clears_both_fields() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();
    let _ = edit_fields(&state, &target, issue.number, fields(Some("high"), Some("feature")))
        .await
        .unwrap();
    let _ = edit_fields(&state, &target, issue.number, fields(None, None))
        .await
        .unwrap();
    let read = get_unfiltered(&state, &target, issue.number).await.unwrap().unwrap();
    assert_eq!(read.priority, None);
    assert_eq!(read.kind, None);
}

/// Its priority left the set after it was written: saving the issue with
/// that priority untouched still works, but nothing can newly pick it.
#[tokio::test]
async fn an_issue_keeps_a_priority_removed_from_the_set_when_edited() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    let target = test_target();
    let issue = create_with_fields(
        &state,
        &target,
        "Bug",
        "b",
        "alice",
        fields(Some("low"), None),
        Locale::En,
    )
    .await
    .unwrap();
    fake.issue_fields.lock().unwrap().priorities = vec![IssueChoice {
        id: "p0".to_string(),
        name: "P0".to_string(),
        level: None,
    }];
    assert_eq!(
        edit_fields(&state, &target, issue.number, fields(Some("low"), None))
            .await
            .unwrap(),
        Cas::Ok
    );
    let other = create(&state, &target, "Other", "b", "alice").await.unwrap();
    assert_invalid(
        edit_fields(&state, &target, other.number, fields(Some("low"), None)).await,
        "low",
    );
}

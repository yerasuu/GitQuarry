//! `domain::issue::change`: one field of an issue changed on its own, as a
//! bulk action applies it.

use crate::common;

use common::{test_state, test_target};
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::DomainError;
use gitquarry_tracker::domain::{issue, milestone};
use gitquarry_wire::tracker::Viewer;
use issue::IssueChange;
use s3db::Cas;

fn refusal(e: &anyhow::Error) -> &DomainError {
    e.downcast_ref::<DomainError>().expect("a domain refusal")
}

#[tokio::test]
async fn labels_are_added_once_and_removed_leaving_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    fake.labels
        .lock()
        .unwrap()
        .extend(["bug".to_string(), "docs".to_string()]);
    let target = test_target();
    let created = issue::create(&state, &target, "title", "the body", "alice")
        .await
        .unwrap();
    let number = created.number;

    for _ in 0..2 {
        let cas = issue::change(
            &state,
            &target,
            &Viewer::public(),
            number,
            "alice",
            IssueChange::AddLabel("bug"),
            Locale::En,
        )
        .await;
        assert_eq!(cas.unwrap(), Cas::Ok);
    }
    let _ = issue::change(
        &state,
        &target,
        &Viewer::public(),
        number,
        "alice",
        IssueChange::AddLabel("docs"),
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
        IssueChange::RemoveLabel("bug"),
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
        IssueChange::RemoveLabel("gone"),
        Locale::En,
    )
    .await
    .unwrap();

    let stored = issue::get_unfiltered(&state, &target, number).await.unwrap().unwrap();
    assert_eq!(stored.labels, ["docs"]);
    assert_eq!((stored.title.as_str(), stored.body.as_str()), ("title", "the body"));

    let e = issue::change(
        &state,
        &target,
        &Viewer::public(),
        number,
        "alice",
        IssueChange::AddLabel("nope"),
        Locale::En,
    )
    .await
    .unwrap_err();
    assert!(matches!(refusal(&e), DomainError::Invalid(_)), "{e:#}");
}

#[tokio::test]
async fn the_assignee_is_replaced_or_cleared_and_must_exist() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    fake.users
        .lock()
        .unwrap()
        .extend(["bob".to_string(), "carol".to_string()]);
    let target = test_target();
    let number = issue::create(&state, &target, "title", "", "alice")
        .await
        .unwrap()
        .number;

    for (assignee, expected) in [
        (Some("bob"), vec!["bob"]),
        (Some("carol"), vec!["carol"]),
        (None, vec![]),
    ] {
        let _ = issue::change(
            &state,
            &target,
            &Viewer::public(),
            number,
            "alice",
            IssueChange::SetAssignee(assignee),
            Locale::En,
        )
        .await
        .unwrap();
        let stored = issue::get_unfiltered(&state, &target, number).await.unwrap().unwrap();
        assert_eq!(stored.assignees, expected);
    }
    let e = issue::change(
        &state,
        &target,
        &Viewer::public(),
        number,
        "alice",
        IssueChange::SetAssignee(Some("mallory")),
        Locale::En,
    )
    .await
    .unwrap_err();
    assert!(matches!(refusal(&e), DomainError::Invalid(_)), "{e:#}");
}

#[tokio::test]
async fn the_milestone_moves_its_counts_and_a_closed_one_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let number = issue::create(&state, &target, "title", "", "alice")
        .await
        .unwrap()
        .number;
    let first = milestone::create(&state, &target, "v1", "", "", "")
        .await
        .unwrap()
        .number;
    let second = milestone::create(&state, &target, "v2", "", "", "")
        .await
        .unwrap()
        .number;

    let _ = issue::change(
        &state,
        &target,
        &Viewer::public(),
        number,
        "alice",
        IssueChange::SetMilestone(Some(first)),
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
        IssueChange::SetMilestone(Some(second)),
        Locale::En,
    )
    .await
    .unwrap();
    let open_issues = |m: Option<gitquarry_tracker::storage::milestones::MilestoneMeta>| m.unwrap().open_issues;
    assert_eq!(open_issues(milestone::get(&state, &target, first).await.unwrap()), 0);
    assert_eq!(open_issues(milestone::get(&state, &target, second).await.unwrap()), 1);

    let _ = milestone::close(&state, &target, first, Locale::En).await.unwrap();
    let e = issue::change(
        &state,
        &target,
        &Viewer::public(),
        number,
        "alice",
        IssueChange::SetMilestone(Some(first)),
        Locale::En,
    )
    .await
    .unwrap_err();
    assert!(matches!(refusal(&e), DomainError::Invalid(_)), "{e:#}");
    let e = issue::change(
        &state,
        &target,
        &Viewer::public(),
        number,
        "alice",
        IssueChange::SetMilestone(Some(99)),
        Locale::En,
    )
    .await
    .unwrap_err();
    assert!(matches!(refusal(&e), DomainError::Invalid(_)), "{e:#}");

    let _ = issue::change(
        &state,
        &target,
        &Viewer::public(),
        number,
        "alice",
        IssueChange::SetMilestone(None),
        Locale::En,
    )
    .await
    .unwrap();
    assert_eq!(open_issues(milestone::get(&state, &target, second).await.unwrap()), 0);
    let stored = issue::get_unfiltered(&state, &target, number).await.unwrap().unwrap();
    assert_eq!(stored.milestone, None);
}

#[tokio::test]
async fn a_missing_issue_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let e = issue::change(
        &state,
        &test_target(),
        &Viewer::public(),
        7,
        "alice",
        IssueChange::SetAssignee(None),
        Locale::En,
    )
    .await
    .unwrap_err();
    assert!(matches!(refusal(&e), DomainError::NotFound(_)), "{e:#}");
}

#[tokio::test]
async fn the_label_set_is_replaced_whole_keeping_a_label_the_repo_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    fake.labels
        .lock()
        .unwrap()
        .extend(["bug".to_string(), "docs".to_string()]);
    let target = test_target();
    let number = issue::create(&state, &target, "title", "", "alice")
        .await
        .unwrap()
        .number;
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
    fake.labels.lock().unwrap().remove("bug");

    let wanted = ["bug".to_string(), "docs".to_string(), "docs".to_string()];
    let cas = issue::change(
        &state,
        &target,
        &Viewer::public(),
        number,
        "alice",
        IssueChange::SetLabels(&wanted),
        Locale::En,
    )
    .await;
    assert_eq!(cas.unwrap(), Cas::Ok);
    let stored = issue::get_unfiltered(&state, &target, number).await.unwrap().unwrap();
    assert_eq!(stored.labels, ["bug", "docs"]);

    let unknown = ["nope".to_string()];
    let e = issue::change(
        &state,
        &target,
        &Viewer::public(),
        number,
        "alice",
        IssueChange::SetLabels(&unknown),
        Locale::En,
    )
    .await
    .unwrap_err();
    assert!(matches!(refusal(&e), DomainError::Invalid(_)), "{e:#}");
    let _ = issue::change(
        &state,
        &target,
        &Viewer::public(),
        number,
        "alice",
        IssueChange::SetLabels(&[]),
        Locale::En,
    )
    .await
    .unwrap();
    let stored = issue::get_unfiltered(&state, &target, number).await.unwrap().unwrap();
    assert!(stored.labels.is_empty());
}

#[tokio::test]
async fn priority_kind_estimate_and_assignees_change_one_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    fake.users
        .lock()
        .unwrap()
        .extend(["bob".to_string(), "carol".to_string()]);
    let target = test_target();
    let number = issue::create(&state, &target, "title", "", "alice")
        .await
        .unwrap()
        .number;

    let both = ["bob".to_string(), "carol".to_string()];
    for change in [
        IssueChange::SetPriority(Some("high")),
        IssueChange::SetKind(Some("bug")),
        IssueChange::SetEstimate(Some(5)),
        IssueChange::SetAssignees(&both),
    ] {
        let cas = issue::change(&state, &target, &Viewer::public(), number, "alice", change, Locale::En).await;
        assert_eq!(cas.unwrap(), Cas::Ok);
    }
    let stored = issue::get_unfiltered(&state, &target, number).await.unwrap().unwrap();
    assert_eq!(stored.priority.as_deref(), Some("high"));
    assert_eq!(stored.kind.as_deref(), Some("bug"));
    assert_eq!(stored.estimate, Some(5));
    assert_eq!(stored.assignees, ["bob", "carol"]);

    for refused in [
        IssueChange::SetPriority(Some("nope")),
        IssueChange::SetKind(Some("nope")),
        IssueChange::SetEstimate(Some(1_000_000)),
        IssueChange::SetAssignees(&["ghost".to_string()]),
    ] {
        let e = issue::change(&state, &target, &Viewer::public(), number, "alice", refused, Locale::En)
            .await
            .unwrap_err();
        assert!(matches!(refusal(&e), DomainError::Invalid(_)), "{e:#}");
    }

    for cleared in [
        IssueChange::SetPriority(None),
        IssueChange::SetKind(None),
        IssueChange::SetEstimate(None),
        IssueChange::SetAssignees(&[]),
    ] {
        let _ = issue::change(&state, &target, &Viewer::public(), number, "alice", cleared, Locale::En)
            .await
            .unwrap();
    }
    let stored = issue::get_unfiltered(&state, &target, number).await.unwrap().unwrap();
    assert_eq!(
        (stored.priority, stored.kind, stored.estimate, stored.assignees.len()),
        (None, None, None, 0)
    );
}

#[tokio::test]
async fn assigning_keeps_stored_assignees_who_lost_the_grant() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    let target = test_target();
    let number = issue::create(&state, &target, "title", "the body", "alice")
        .await
        .unwrap()
        .number;
    let anyone = Viewer::public();
    let apply = |change| issue::change(&state, &target, &anyone, number, "alice", change, Locale::En);
    fake.users
        .lock()
        .unwrap()
        .extend(["dave".to_string(), "erin".to_string()]);
    let both = ["dave".to_string(), "erin".to_string()];
    let _ = apply(IssueChange::SetAssignees(&both)).await.unwrap();
    fake.users.lock().unwrap().remove("dave");

    let reordered = ["erin".to_string(), "dave".to_string()];
    assert_eq!(apply(IssueChange::SetAssignees(&reordered)).await.unwrap(), Cas::Ok);
    assert_eq!(apply(IssueChange::SetAssignee(Some("dave"))).await.unwrap(), Cas::Ok);
    let added = ["dave".to_string(), "nobody".to_string()];
    let e = apply(IssueChange::SetAssignees(&added)).await.unwrap_err();
    assert!(matches!(refusal(&e), DomainError::Invalid(_)), "{e:#}");
    assert!(apply(IssueChange::SetAssignee(Some("nobody"))).await.is_err());
    assert_eq!(
        issue::get_unfiltered(&state, &target, number)
            .await
            .unwrap()
            .unwrap()
            .assignees,
        ["dave"]
    );
}

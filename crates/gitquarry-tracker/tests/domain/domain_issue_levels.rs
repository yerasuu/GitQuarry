//! The levels of a repo's kinds: which parent an issue may take, and which kind
//! it may take between its parent and its children.

use crate::common;

use common::{FakeCore, test_state, test_target};
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::DomainError;
use gitquarry_tracker::domain::issue::*;
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_wire::tracker::{IssueChoice, default_issue_kinds};
use s3db::Cas;

async fn of_kind(state: &TrackerState, target: &TrackerTarget, kind: Option<&str>) -> u64 {
    let fields = IssueFields { priority: None, kind };
    create_with_fields(state, target, "One", "", "alice", fields, Locale::En)
        .await
        .unwrap()
        .number
}

async fn hang(
    state: &TrackerState,
    target: &TrackerTarget,
    child: u64,
    parent: Option<u64>,
    estimate: Option<u32>,
) -> anyhow::Result<Cas> {
    let edit = RelationsEdit {
        actor: "alice",
        is_moderator: true,
        parent,
        blocks: &[],
        blocked_by: &[],
        estimate,
    };
    edit_relations(state, target, child, edit, Locale::En).await
}

async fn set_kind(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    kind: Option<&str>,
) -> anyhow::Result<Cas> {
    change(state, target, number, "alice", IssueChange::SetKind(kind), Locale::En).await
}

/// The whole-issue edit, which the API and the edit form send.
async fn edit_kind(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    title: &str,
    kind: Option<&str>,
) -> anyhow::Result<Cas> {
    let request = IssueEdit {
        actor: "alice",
        title,
        body: "",
        labels_csv: "",
        assignees_csv: "",
        expected_version: None,
        milestone: None,
        fields: IssueFields { priority: None, kind },
    };
    edit(state, target, number, request, Locale::En).await
}

fn refused(result: anyhow::Result<Cas>) -> String {
    match result.expect_err("expected a refusal").downcast::<DomainError>() {
        Ok(DomainError::Invalid(message)) => message,
        other => panic!("expected DomainError::Invalid, got {other:?}"),
    }
}

/// `None` puts the repo on kinds with no level at all, as a list saved before
/// levels existed.
fn use_kinds(fake: &FakeCore, kinds: Option<Vec<IssueChoice>>) {
    let without_levels = || {
        default_issue_kinds()
            .into_iter()
            .map(|kind| IssueChoice { level: None, ..kind })
            .collect()
    };
    fake.issue_fields.lock().unwrap().kinds = kinds.unwrap_or_else(without_levels);
}

async fn kind_of(state: &TrackerState, target: &TrackerTarget, number: u64) -> Option<String> {
    get(state, target, number).await.unwrap().unwrap().kind
}

#[tokio::test]
async fn a_parent_needs_a_higher_level_than_its_child() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    for (parent, child, fits) in [
        (Some("epic"), Some("feature"), true),
        (Some("feature"), Some("task"), true),
        (Some("task"), Some("subtask"), true),
        (Some("epic"), Some("issue"), true),
        (Some("epic"), Some("subtask"), true),
        (Some("task"), Some("task"), false),
        (Some("bug"), Some("issue"), false),
        (Some("subtask"), Some("subtask"), false),
        (Some("task"), Some("epic"), false),
        (Some("subtask"), None, true),
        (None, Some("epic"), true),
    ] {
        let above = of_kind(&state, &target, parent).await;
        let below = of_kind(&state, &target, child).await;
        let result = hang(&state, &target, below, Some(above), None).await;
        let stored = get(&state, &target, below).await.unwrap().unwrap().parent;
        if fits {
            assert_eq!(result.unwrap(), Cas::Ok, "{child:?} under {parent:?}");
            assert_eq!(stored, Some(above));
        } else {
            let message = refused(result);
            assert!(
                message.contains(&format!("#{below} ")) && message.contains(&format!("#{above} ")),
                "{message}"
            );
            assert_eq!(stored, None, "{child:?} under {parent:?}");
        }
    }
}

#[tokio::test]
async fn a_new_kind_must_fit_between_the_parent_and_the_children() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let top = of_kind(&state, &target, Some("feature")).await;
    let middle = of_kind(&state, &target, Some("task")).await;
    let bottom = of_kind(&state, &target, Some("subtask")).await;
    let _ = hang(&state, &target, middle, Some(top), None).await.unwrap();
    let _ = hang(&state, &target, bottom, Some(middle), None).await.unwrap();

    for (kind, other) in [("feature", top), ("epic", top), ("subtask", bottom)] {
        let changed = refused(set_kind(&state, &target, middle, Some(kind)).await);
        let edited = refused(edit_kind(&state, &target, middle, "One", Some(kind)).await);
        assert_eq!(changed, edited);
        assert!(changed.contains(&format!("#{other} ")), "{kind}: {changed}");
    }
    assert_eq!(kind_of(&state, &target, middle).await.as_deref(), Some("task"));

    for kind in [Some("bug"), None, Some("issue")] {
        assert_eq!(set_kind(&state, &target, middle, kind).await.unwrap(), Cas::Ok);
        assert_eq!(kind_of(&state, &target, middle).await.as_deref(), kind);
    }
}

/// With the index built the children come from it and not from a scan.
#[tokio::test]
async fn the_children_are_checked_with_the_index_built_too() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let parent = of_kind(&state, &target, Some("feature")).await;
    let child = of_kind(&state, &target, Some("task")).await;
    let _ = hang(&state, &target, child, Some(parent), None).await.unwrap();
    // The first view asks for the index; the attempts below run before and
    // after it is there, and all have to answer alike.
    relations(&state, &target, parent).await.unwrap().unwrap();
    for _ in 0..20 {
        let message = refused(set_kind(&state, &target, parent, Some("bug")).await);
        assert!(message.contains(&format!("#{child} ")), "{message}");
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn a_hierarchy_older_than_the_levels_stays_until_its_parent_or_kind_changes() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    let target = test_target();
    use_kinds(&fake, None);
    let parent = of_kind(&state, &target, Some("task")).await;
    let child = of_kind(&state, &target, Some("task")).await;
    let other = of_kind(&state, &target, Some("task")).await;
    let _ = hang(&state, &target, child, Some(parent), None).await.unwrap();

    use_kinds(&fake, Some(default_issue_kinds()));
    let cas = edit_kind(&state, &target, child, "Renamed", Some("task"))
        .await
        .unwrap();
    assert_eq!(cas, Cas::Ok);
    let cas = hang(&state, &target, child, Some(parent), Some(3)).await.unwrap();
    assert_eq!(cas, Cas::Ok);
    let stored = get(&state, &target, child).await.unwrap().unwrap();
    assert_eq!((stored.parent, stored.estimate), (Some(parent), Some(3)));
    assert_eq!(stored.title, "Renamed");

    refused(hang(&state, &target, child, Some(other), None).await);
    refused(set_kind(&state, &target, child, Some("bug")).await);
    refused(set_kind(&state, &target, parent, Some("bug")).await);
    assert_eq!(
        set_kind(&state, &target, child, Some("subtask")).await.unwrap(),
        Cas::Ok
    );
    assert_eq!(hang(&state, &target, child, None, None).await.unwrap(), Cas::Ok);
}

#[tokio::test]
async fn kinds_with_no_level_nest_freely() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    let target = test_target();
    use_kinds(&fake, None);
    let parent = of_kind(&state, &target, Some("task")).await;
    let child = of_kind(&state, &target, Some("epic")).await;
    assert_eq!(hang(&state, &target, child, Some(parent), None).await.unwrap(), Cas::Ok);
    assert_eq!(
        set_kind(&state, &target, parent, Some("subtask")).await.unwrap(),
        Cas::Ok
    );
}

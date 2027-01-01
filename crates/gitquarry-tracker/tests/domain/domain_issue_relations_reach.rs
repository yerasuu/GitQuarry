//! Which other issues a relations edit may rewrite (`edit_relations` with
//! `is_moderator`), and the event each mirror write leaves on the other
//! issue's thread.

use crate::common;

use crate::signed::{opened_by, viewer_of};
use common::{test_state, test_target};
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::DomainError;
use gitquarry_tracker::domain::issue::{self, FlagChange, IssueFlag, RelatedEdit, RelationsEdit, events};
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::issue_events::IssueEventKind;
use gitquarry_tracker::storage::issues::IssueMeta;
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::Viewer;
use s3db::Cas;

async fn link(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    actor: &str,
    is_moderator: bool,
    blocks: &[u64],
) -> anyhow::Result<Cas> {
    link_as(state, target, &viewer_of(actor), number, actor, is_moderator, blocks).await
}

async fn link_as(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
    actor: &str,
    is_moderator: bool,
    blocks: &[u64],
) -> anyhow::Result<Cas> {
    let edit = RelationsEdit {
        actor,
        is_moderator,
        parent: None,
        blocks,
        blocked_by: &[],
        estimate: None,
    };
    issue::edit_relations(state, target, viewer, number, edit, Locale::En).await
}

async fn stored(state: &TrackerState, target: &TrackerTarget, number: u64) -> IssueMeta {
    issue::get_unfiltered(state, target, number).await.unwrap().unwrap()
}

async fn timeline(state: &TrackerState, target: &TrackerTarget, number: u64) -> Vec<(Option<String>, IssueEventKind)> {
    let listed = events::list(state, target, &Viewer::public(), number)
        .await
        .unwrap()
        .unwrap()
        .events;
    listed
        .into_iter()
        .map(|(_id, event)| (event.actor, event.kind))
        .collect()
}

fn assert_forbidden(result: anyhow::Result<Cas>) {
    let err = result.expect_err("expected a refusal");
    assert!(
        matches!(err.downcast_ref::<DomainError>(), Some(DomainError::Forbidden(_))),
        "{err:#}"
    );
}

async fn lock(state: &TrackerState, target: &TrackerTarget, number: u64) {
    let change = FlagChange {
        actor: "dev",
        is_moderator: true,
        flag: IssueFlag::Locked,
        enabled: true,
        expected_version: None,
    };
    let _ = issue::set_flag(state, target, &Viewer::public(), number, change, Locale::En)
        .await
        .unwrap();
}

#[tokio::test]
async fn below_developer_an_issue_someone_else_opened_is_not_linked() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let mine = opened_by(&state, &target, "reporter").await;
    let theirs = opened_by(&state, &target, "alice").await;
    let before = stored(&state, &target, theirs).await;

    assert_forbidden(link(&state, &target, mine, "reporter", false, &[theirs]).await);

    assert!(stored(&state, &target, mine).await.blocks.is_empty());
    let after = stored(&state, &target, theirs).await;
    assert!(after.blocked_by.is_empty());
    assert_eq!(after.updated_at, before.updated_at);
    assert!(timeline(&state, &target, mine).await.is_empty());
    assert!(timeline(&state, &target, theirs).await.is_empty());
}

#[tokio::test]
async fn a_developer_links_onto_someone_elses_issue_and_both_timelines_name_them() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let mine = opened_by(&state, &target, "reporter").await;
    let theirs = opened_by(&state, &target, "alice").await;

    let _ = link(&state, &target, mine, "dev", true, &[theirs]).await.unwrap();
    assert_eq!(stored(&state, &target, theirs).await.blocked_by, [mine]);
    assert_eq!(
        timeline(&state, &target, mine).await,
        [(Some("dev".to_string()), IssueEventKind::BlocksAdded { issue: theirs })]
    );
    assert_eq!(
        timeline(&state, &target, theirs).await,
        [(Some("dev".to_string()), IssueEventKind::BlockedByAdded { issue: mine })]
    );

    let _ = link(&state, &target, mine, "dev", true, &[]).await.unwrap();
    assert!(stored(&state, &target, theirs).await.blocked_by.is_empty());
    assert_eq!(
        timeline(&state, &target, theirs).await.last(),
        Some(&(
            Some("dev".to_string()),
            IssueEventKind::BlockedByRemoved { issue: mine }
        ))
    );
}

#[tokio::test]
async fn below_developer_two_issues_of_ones_own_are_linked() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let first = opened_by(&state, &target, "reporter").await;
    let second = opened_by(&state, &target, "reporter").await;

    let _ = link(&state, &target, first, "reporter", false, &[second])
        .await
        .unwrap();
    assert_eq!(stored(&state, &target, second).await.blocked_by, [first]);
    assert_eq!(
        timeline(&state, &target, second).await,
        [(
            Some("reporter".to_string()),
            IssueEventKind::BlockedByAdded { issue: first }
        )]
    );
}

#[tokio::test]
async fn a_locked_issue_is_linked_only_by_a_developer_even_for_its_author() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let first = opened_by(&state, &target, "reporter").await;
    let locked = opened_by(&state, &target, "reporter").await;
    lock(&state, &target, locked).await;

    assert_forbidden(link(&state, &target, first, "reporter", false, &[locked]).await);
    assert!(stored(&state, &target, locked).await.blocked_by.is_empty());

    let _ = link(&state, &target, first, "dev", true, &[locked]).await.unwrap();
    assert_eq!(stored(&state, &target, locked).await.blocked_by, [first]);
}

#[tokio::test]
async fn below_developer_a_link_onto_someone_elses_issue_is_kept_but_not_removed() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let mine = opened_by(&state, &target, "reporter").await;
    let theirs = opened_by(&state, &target, "alice").await;
    let _ = link(&state, &target, mine, "dev", true, &[theirs]).await.unwrap();

    // Re-saving what is already there rewrites nothing on the other side.
    assert_eq!(
        link(&state, &target, mine, "reporter", false, &[theirs]).await.unwrap(),
        Cas::Ok
    );
    assert_forbidden(link(&state, &target, mine, "reporter", false, &[]).await);
    assert_eq!(stored(&state, &target, mine).await.blocks, [theirs]);
    assert_eq!(stored(&state, &target, theirs).await.blocked_by, [mine]);
}

/// Editing one's own issue doesn't reach those that somebody else of the same
/// name had filed.
#[tokio::test]
async fn below_developer_an_issue_of_an_earlier_account_of_the_name_is_not_linked() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let mine = opened_by(&state, &target, "reporter").await;
    let theirs = opened_by(&state, &target, "reporter").await;

    for viewer in [Viewer::account(Uid::new(), false), Viewer::public()] {
        assert_forbidden(link_as(&state, &target, &viewer, mine, "reporter", false, &[theirs]).await);
        let related = RelatedEdit {
            actor: "reporter",
            is_moderator: false,
            add: &[theirs],
            remove: &[],
            dry_run: false,
        };
        let refused = issue::edit_related(&state, &target, &viewer, mine, related, Locale::En).await;
        let err = refused.expect_err("it was related");
        assert!(matches!(err.downcast_ref(), Some(DomainError::Forbidden(_))), "{err:#}");
    }
    assert!(stored(&state, &target, theirs).await.blocked_by.is_empty());
}

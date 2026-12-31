//! "Related to": what an edit checks, what it stores and what both issues of a
//! link show.

use crate::common;

use common::{test_state, test_target};
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::DomainError;
use gitquarry_tracker::domain::issue::{self, FlagChange, IssueFlag, RelatedEdit, RelatedIssues, events};
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::issue_events::IssueEventKind;
use gitquarry_tracker::storage::issue_links::{self, IssueLink};
use gitquarry_tracker::storage::issues::{IssueMeta, put_issue};
use gitquarry_wire::tracker::Viewer;

async fn opened_by(state: &TrackerState, target: &TrackerTarget, author: &str) -> u64 {
    issue::create(state, target, "title", "", author).await.unwrap().number
}

const DEV: RelatedEdit<'static> = RelatedEdit {
    actor: "dev",
    is_moderator: true,
    add: &[],
    remove: &[],
    dry_run: false,
};

async fn edit(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    edit: RelatedEdit<'_>,
) -> anyhow::Result<RelatedIssues> {
    issue::edit_related(state, target, &Viewer::public(), number, edit, Locale::En).await
}

fn numbers(related: &RelatedIssues) -> Vec<u64> {
    related.issues.iter().map(|issue| issue.number).collect()
}

async fn stored(state: &TrackerState, target: &TrackerTarget, number: u64) -> Vec<u64> {
    let direct = numbers(
        &issue::related(state, target, &Viewer::public(), number)
            .await
            .unwrap()
            .unwrap(),
    );
    let page = issue::relations(state, target, &Viewer::public(), number)
        .await
        .unwrap()
        .unwrap();
    let shown: Vec<u64> = page.related.iter().map(|issue| issue.number).collect();
    assert_eq!(shown, direct, "the page and the list disagree about #{number}");
    direct
}

async fn timeline(state: &TrackerState, target: &TrackerTarget, number: u64) -> Vec<(Option<String>, IssueEventKind)> {
    let listed = events::list(state, target, &Viewer::public(), number)
        .await
        .unwrap()
        .unwrap()
        .events;
    listed.into_iter().map(|(_, event)| (event.actor, event.kind)).collect()
}

fn assert_refused(result: anyhow::Result<RelatedIssues>, forbidden: bool) {
    let err = result.expect_err("expected a refusal");
    let matches = match err.downcast_ref::<DomainError>() {
        Some(DomainError::Forbidden(_)) => forbidden,
        Some(DomainError::Invalid(_)) => !forbidden,
        _ => false,
    };
    assert!(matches, "{err:#}");
}

#[tokio::test]
async fn a_link_shows_on_both_sides_and_in_both_histories_until_removed() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let first = opened_by(&state, &target, "alice").await;
    let second = opened_by(&state, &target, "alice").await;
    let third = opened_by(&state, &target, "alice").await;

    let add = [third, first];
    let after = edit(&state, &target, second, RelatedEdit { add: &add, ..DEV })
        .await
        .unwrap();
    assert_eq!(numbers(&after), [first, third]);
    assert_eq!(stored(&state, &target, first).await, [second]);
    assert_eq!(stored(&state, &target, second).await, [first, third]);

    // From the other side, and once more what is already so.
    for _ in 0..2 {
        let remove = [second];
        let after = edit(&state, &target, first, RelatedEdit { remove: &remove, ..DEV })
            .await
            .unwrap();
        assert!(after.issues.is_empty());
    }
    assert_eq!(stored(&state, &target, second).await, [third]);
    let dev = |kind| (Some("dev".to_string()), kind);
    assert_eq!(
        timeline(&state, &target, first).await,
        [
            dev(IssueEventKind::RelatedAdded { issue: second }),
            dev(IssueEventKind::RelatedRemoved { issue: second }),
        ]
    );
    assert_eq!(timeline(&state, &target, second).await.len(), 3);
}

#[tokio::test]
async fn a_dry_run_answers_the_result_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let first = opened_by(&state, &target, "alice").await;
    let second = opened_by(&state, &target, "alice").await;

    let dry = RelatedEdit {
        add: &[second],
        dry_run: true,
        ..DEV
    };
    let after = edit(&state, &target, first, dry).await.unwrap();
    assert_eq!(numbers(&after), [second]);
    assert!(stored(&state, &target, first).await.is_empty());
    assert!(timeline(&state, &target, first).await.is_empty());
}

#[tokio::test]
async fn a_bad_edit_is_refused_whole() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let first = opened_by(&state, &target, "alice").await;
    let second = opened_by(&state, &target, "alice").await;

    let lists: [(&[u64], &[u64]); 4] = [
        (&[second, first], &[]),
        (&[second, second], &[]),
        (&[second], &[second]),
        (&[second, 99], &[]),
    ];
    for (add, remove) in lists {
        assert_refused(
            edit(&state, &target, first, RelatedEdit { add, remove, ..DEV }).await,
            false,
        );
    }
    assert!(stored(&state, &target, first).await.is_empty());
    let missing = edit(&state, &target, 99, RelatedEdit { add: &[first], ..DEV })
        .await
        .unwrap_err();
    assert!(
        matches!(missing.downcast_ref(), Some(DomainError::NotFound(_))),
        "{missing:#}"
    );
}

#[tokio::test]
async fn neither_issue_of_a_link_goes_over_the_maximum() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let full = opened_by(&state, &target, "alice").await;
    let other = opened_by(&state, &target, "alice").await;
    for number in 1001..=1050 {
        let issue = IssueMeta {
            number,
            ..IssueMeta::default()
        };
        let put = put_issue(state.backend.as_ref(), &state.cipher, &target.uid, &issue, None).await;
        assert_eq!(put.unwrap(), s3db::Cas::Ok);
        let link = IssueLink::default();
        let added = issue_links::add_related(state.backend.as_ref(), &state.cipher, &target.uid, full, number, &link)
            .await
            .unwrap();
        assert!(added);
    }

    assert_refused(
        edit(&state, &target, full, RelatedEdit { add: &[other], ..DEV }).await,
        false,
    );
    assert_refused(
        edit(&state, &target, other, RelatedEdit { add: &[full], ..DEV }).await,
        false,
    );
    let swap = RelatedEdit {
        add: &[other],
        remove: &[1001],
        ..DEV
    };
    let _ = edit(&state, &target, full, swap).await.unwrap();
    assert_eq!(stored(&state, &target, other).await, [full]);
}

#[tokio::test]
async fn below_developer_both_issues_must_be_ones_own_and_unlocked() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let mine = opened_by(&state, &target, "reporter").await;
    let also_mine = opened_by(&state, &target, "reporter").await;
    let theirs = opened_by(&state, &target, "alice").await;
    let reporter = RelatedEdit {
        actor: "reporter",
        is_moderator: false,
        ..DEV
    };

    for (number, other) in [(mine, theirs), (theirs, mine)] {
        let add = [other];
        assert_refused(
            edit(&state, &target, number, RelatedEdit { add: &add, ..reporter }).await,
            true,
        );
    }
    let add = [also_mine];
    let _ = edit(&state, &target, mine, RelatedEdit { add: &add, ..reporter })
        .await
        .unwrap();

    let lock = FlagChange {
        actor: "dev",
        is_moderator: true,
        flag: IssueFlag::Locked,
        enabled: true,
        expected_version: None,
    };
    let _ = issue::set_flag(&state, &target, &Viewer::public(), also_mine, lock, Locale::En)
        .await
        .unwrap();
    let remove = [also_mine];
    assert_refused(
        edit(
            &state,
            &target,
            mine,
            RelatedEdit {
                remove: &remove,
                ..reporter
            },
        )
        .await,
        true,
    );
    assert_eq!(stored(&state, &target, mine).await, [also_mine]);
}

#[tokio::test]
async fn a_link_that_does_not_decrypt_is_not_removed() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let first = opened_by(&state, &target, "alice").await;
    let second = opened_by(&state, &target, "alice").await;
    let _ = edit(&state, &target, first, RelatedEdit { add: &[second], ..DEV })
        .await
        .unwrap();
    let key = format!("repos/{}/issue-links/related/{first}-{second}.json", target.uid);
    let (_, etag) = state.backend.get(&key).await.unwrap();
    let _ = state
        .backend
        .put_cas(&key, b"tampered".to_vec(), etag.as_deref())
        .await
        .unwrap();

    let remove = [second];
    let refused = edit(&state, &target, first, RelatedEdit { remove: &remove, ..DEV }).await;
    assert!(refused.is_err());
    assert_eq!(stored(&state, &target, first).await, [second]);
}

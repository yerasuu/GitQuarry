//! Issues linked to a merge request: what an edit checks and stores, what both
//! sides show, and which issues the merge then closes.

use crate::common;

use common::{FakeCore, test_state, test_target};
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::DomainError;
use gitquarry_tracker::domain::issue::{
    self, IssueFields, MergeLinksEdit, MergeRequestIssues, RelationsEdit, close_referenced_by_merge_request, events,
};
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::issue_events::IssueEventKind;
use gitquarry_tracker::storage::issue_links::{self, MergeLink};
use gitquarry_tracker::storage::issues::{IssueMeta, IssueStatus, put_issue};
use gitquarry_wire::tracker::{IssueMergeRequestDto, LinkIssueDto, Viewer};
use serde_json::json;

const MR: u64 = 41;

const DEV: MergeLinksEdit<'static> = MergeLinksEdit {
    actor: "dev",
    add: &[],
    remove: &[],
    dry_run: false,
};

/// A repo with merge request [`MR`], whose description is `text`.
async fn with_mr(dir: &tempfile::TempDir, text: &str) -> (TrackerState, TrackerTarget, FakeCore) {
    let (state, fake) = test_state(dir.path()).await;
    fake.merge_requests.lock().unwrap().insert(MR);
    describe(&fake, text);
    ((*state).clone(), test_target(), fake)
}

fn describe(fake: &FakeCore, text: &str) {
    fake.merge_request_texts.lock().unwrap().insert(MR, text.to_string());
}

async fn opened(state: &TrackerState, target: &TrackerTarget, kind: Option<&str>) -> u64 {
    let fields = IssueFields {
        kind,
        ..IssueFields::default()
    };
    issue::create_with_fields(state, target, "title", "", "alice", fields, Locale::En)
        .await
        .unwrap()
        .number
}

fn link(number: u64, closes: Option<bool>) -> LinkIssueDto {
    LinkIssueDto { number, closes }
}

async fn edit(
    state: &TrackerState,
    target: &TrackerTarget,
    edit: MergeLinksEdit<'_>,
) -> anyhow::Result<MergeRequestIssues> {
    issue::edit_merge_request_issues(state, target, &Viewer::public(), MR, edit, Locale::En).await
}

async fn add(state: &TrackerState, target: &TrackerTarget, add: &[LinkIssueDto]) -> MergeRequestIssues {
    edit(state, target, MergeLinksEdit { add, ..DEV }).await.unwrap()
}

/// Number, linked, by keyword and closes of each issue.
fn rows(issues: &MergeRequestIssues) -> Vec<(u64, bool, bool, bool)> {
    issues
        .issues
        .iter()
        .map(|entry| (entry.issue.number, entry.linked, entry.by_keyword, entry.closes))
        .collect()
}

async fn stored(state: &TrackerState, target: &TrackerTarget) -> Vec<(u64, bool, bool, bool)> {
    rows(
        &issue::merge_request_issues(state, target, &Viewer::public(), MR)
            .await
            .unwrap()
            .unwrap(),
    )
}

async fn linked_to(state: &TrackerState, target: &TrackerTarget, number: u64) -> Vec<IssueMergeRequestDto> {
    issue::linked_merge_requests(state, target, &Viewer::public(), number)
        .await
        .unwrap()
        .unwrap()
}

async fn timeline(state: &TrackerState, target: &TrackerTarget, number: u64) -> Vec<IssueEventKind> {
    let listed = events::list(state, target, &Viewer::public(), number)
        .await
        .unwrap()
        .unwrap()
        .events;
    listed.into_iter().map(|(_, event)| event.kind).collect()
}

async fn merge(state: &TrackerState, target: &TrackerTarget, text: &str) -> anyhow::Result<()> {
    close_referenced_by_merge_request(state, target, MR, "title", text, "dev", Locale::En).await
}

async fn is_closed(state: &TrackerState, target: &TrackerTarget, number: u64) -> bool {
    issue::get_unfiltered(state, target, number)
        .await
        .unwrap()
        .unwrap()
        .status
        == IssueStatus::Closed
}

fn assert_invalid(result: anyhow::Result<MergeRequestIssues>) {
    let err = result.expect_err("expected a refusal");
    assert!(matches!(err.downcast_ref(), Some(DomainError::Invalid(_))), "{err:#}");
}

#[tokio::test]
async fn a_link_shows_on_both_sides_and_in_the_history_until_removed() {
    let dir = tempfile::tempdir().unwrap();
    let (state, target, _fake) = with_mr(&dir, "").await;
    let (first, second) = (opened(&state, &target, None).await, opened(&state, &target, None).await);

    let both = [link(second, Some(false)), link(first, None)];
    let after = add(&state, &target, &both).await;
    let expected = [(first, true, false, true), (second, true, false, false)];
    assert_eq!(rows(&after), expected);
    // Neither saying it again nor saying nothing changes a link.
    let _ = add(&state, &target, &[link(second, Some(false)), link(first, None)]).await;
    let _ = add(&state, &target, &[link(second, None)]).await;
    assert_eq!(stored(&state, &target).await, expected);
    let on = |closes| [IssueMergeRequestDto { number: MR, closes }];
    assert_eq!(linked_to(&state, &target, first).await, on(true));
    assert_eq!(linked_to(&state, &target, second).await, on(false));

    let _ = add(&state, &target, &[link(second, Some(true))]).await;
    assert_eq!(linked_to(&state, &target, second).await, on(true));
    for _ in 0..2 {
        let remove = [second];
        let after = edit(&state, &target, MergeLinksEdit { remove: &remove, ..DEV })
            .await
            .unwrap();
        assert_eq!(rows(&after), [(first, true, false, true)]);
    }
    assert!(linked_to(&state, &target, second).await.is_empty());
    assert_eq!(
        timeline(&state, &target, second).await,
        [
            IssueEventKind::MergeRequestLinked {
                number: MR,
                closes: false
            },
            IssueEventKind::MergeRequestLinked {
                number: MR,
                closes: true
            },
            IssueEventKind::MergeRequestUnlinked { number: MR },
        ]
    );
}

#[tokio::test]
async fn a_dry_run_answers_the_result_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (state, target, _fake) = with_mr(&dir, "").await;
    let number = opened(&state, &target, None).await;
    let links = [link(number, None)];
    let dry = MergeLinksEdit {
        add: &links,
        dry_run: true,
        ..DEV
    };
    assert_eq!(
        rows(&edit(&state, &target, dry).await.unwrap()),
        [(number, true, false, true)]
    );
    assert!(stored(&state, &target).await.is_empty());
    assert!(timeline(&state, &target, number).await.is_empty());
}

#[tokio::test]
async fn an_unanswered_choice_follows_the_kind_and_the_text() {
    let dir = tempfile::tempdir().unwrap();
    let (state, target, fake) = with_mr(&dir, "").await;
    let epic = opened(&state, &target, Some("epic")).await;
    let feature = opened(&state, &target, Some("feature")).await;
    let named_epic = opened(&state, &target, Some("epic")).await;
    let subtask = opened(&state, &target, Some("subtask")).await;
    describe(&fake, &format!("closes #{named_epic}"));

    let links = [epic, feature, named_epic, subtask].map(|number| link(number, None));
    assert_eq!(
        rows(&add(&state, &target, &links).await),
        [
            (epic, true, false, false),
            (feature, true, false, false),
            (named_epic, true, true, true),
            (subtask, true, false, true),
        ]
    );
}

#[tokio::test]
async fn a_merge_closes_what_the_links_say_over_what_the_text_says() {
    let dir = tempfile::tempdir().unwrap();
    let (state, target, fake) = with_mr(&dir, "").await;
    let ticked = opened(&state, &target, None).await;
    let unticked = opened(&state, &target, None).await;
    let vetoed = opened(&state, &target, None).await;
    let by_text = opened(&state, &target, None).await;
    let mentioned = opened(&state, &target, None).await;
    let of_another = opened(&state, &target, None).await;
    let text = format!("closes #{vetoed}, fixes #{by_text}, see #{mentioned}");
    describe(&fake, &text);
    let links = [
        link(ticked, Some(true)),
        link(unticked, Some(false)),
        link(vetoed, Some(false)),
    ];
    let _ = add(&state, &target, &links).await;
    let other = MergeLink {
        closes: true,
        ..MergeLink::default()
    };
    let pair = (MR + 1, of_another);
    assert!(
        issue_links::set_merge_link(state.backend.as_ref(), &state.cipher, &target.uid, pair, &other)
            .await
            .unwrap()
    );

    merge(&state, &target, &text).await.unwrap();
    for (number, closed) in [
        (ticked, true),
        (unticked, false),
        (vetoed, false),
        (by_text, true),
        (mentioned, false),
        (of_another, false),
    ] {
        assert_eq!(is_closed(&state, &target, number).await, closed, "#{number}");
    }
}

#[tokio::test]
async fn a_bad_edit_is_refused_whole() {
    let dir = tempfile::tempdir().unwrap();
    let (state, target, _fake) = with_mr(&dir, "").await;
    let number = opened(&state, &target, None).await;
    let one = link(number, None);
    let lists: [(&[LinkIssueDto], &[u64]); 3] = [
        (&[one, one], &[]),
        (&[one], &[number]),
        (&[one, link(99, Some(true))], &[]),
    ];
    for (add, remove) in lists {
        assert_invalid(edit(&state, &target, MergeLinksEdit { add, remove, ..DEV }).await);
    }
    assert!(stored(&state, &target).await.is_empty());

    let add = [one];
    let missing = issue::edit_merge_request_issues(
        &state,
        &target,
        &Viewer::public(),
        7,
        MergeLinksEdit { add: &add, ..DEV },
        Locale::En,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(missing.downcast_ref(), Some(DomainError::NotFound(_))),
        "{missing:#}"
    );
    assert!(
        issue::merge_request_issues(&state, &target, &Viewer::public(), 7)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        issue::linked_merge_requests(&state, &target, &Viewer::public(), 99)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn neither_side_goes_over_the_maximum() {
    let dir = tempfile::tempdir().unwrap();
    let (state, target, _fake) = with_mr(&dir, "").await;
    let busy = opened(&state, &target, None).await;
    let other = opened(&state, &target, None).await;
    let seed = async |pair| {
        let link = MergeLink::default();
        issue_links::set_merge_link(state.backend.as_ref(), &state.cipher, &target.uid, pair, &link)
            .await
            .unwrap()
    };
    for number in 1001..=1050 {
        assert!(seed((number, busy)).await);
    }
    assert_invalid(
        edit(
            &state,
            &target,
            MergeLinksEdit {
                add: &[link(busy, None)],
                ..DEV
            },
        )
        .await,
    );
    for number in 1001..=1050 {
        let issue = IssueMeta {
            number,
            ..IssueMeta::default()
        };
        let put = put_issue(state.backend.as_ref(), &state.cipher, &target.uid, &issue, None).await;
        assert_eq!(put.unwrap(), s3db::Cas::Ok);
        assert!(seed((MR, number)).await);
    }
    let add = [link(other, None)];
    assert_invalid(edit(&state, &target, MergeLinksEdit { add: &add, ..DEV }).await);
    let swap = MergeLinksEdit {
        add: &add,
        remove: &[1001],
        ..DEV
    };
    let _ = edit(&state, &target, swap).await.unwrap();
    assert_eq!(linked_to(&state, &target, other).await.len(), 1);
}

#[tokio::test]
async fn what_is_around_an_issue_comes_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let (state, target, _fake) = with_mr(&dir, "").await;
    let blocker = opened(&state, &target, None).await;
    let parent = opened(&state, &target, Some("feature")).await;
    let child = opened(&state, &target, None).await;
    let relations = RelationsEdit {
        actor: "alice",
        is_moderator: true,
        parent: None,
        blocks: &[],
        blocked_by: &[],
        estimate: None,
    };
    let under = RelationsEdit {
        parent: Some(parent),
        ..relations
    };
    let _ = issue::edit_relations(&state, &target, &Viewer::public(), child, under, Locale::En)
        .await
        .unwrap();
    let blocked = RelationsEdit {
        blocked_by: &[blocker],
        ..relations
    };
    let _ = issue::edit_relations(&state, &target, &Viewer::public(), parent, blocked, Locale::En)
        .await
        .unwrap();

    let after = add(&state, &target, &[link(parent, Some(true))]).await;
    let around = after.issues[0].issue.child.as_ref().unwrap().around.as_ref().unwrap();
    assert!(around.blocked);
    assert_eq!((around.closed, around.total), (0, 1));
    // Neither keeps it open.
    merge(&state, &target, "").await.unwrap();
    assert!(is_closed(&state, &target, parent).await);
}

/// Closing by the text alone could close an issue somebody chose to keep open.
#[tokio::test]
async fn a_link_that_does_not_decrypt_closes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (state, target, _fake) = with_mr(&dir, "").await;
    let number = opened(&state, &target, None).await;
    let _ = add(&state, &target, &[link(number, Some(false))]).await;
    let key = format!("repos/{}/issue-links/merge/{MR}-{number}.json", target.uid);
    let (_, etag) = state.backend.get(&key).await.unwrap();
    let _ = state
        .backend
        .put_cas(&key, b"tampered".to_vec(), etag.as_deref())
        .await
        .unwrap();

    assert!(merge(&state, &target, &format!("closes #{number}")).await.is_err());
    assert!(!is_closed(&state, &target, number).await);
}

#[tokio::test]
async fn a_damaged_link_does_not_close_its_issue_and_can_be_made_again() {
    let dir = tempfile::tempdir().unwrap();
    let (state, target, _fake) = with_mr(&dir, "").await;
    let damaged = opened(&state, &target, None).await;
    let sound = opened(&state, &target, None).await;
    let _ = add(&state, &target, &[link(damaged, None), link(sound, None)]).await;
    let links = s3db::Collection::new_owned(format!("repos/{}/issue-links/merge", target.uid));
    let name = format!("{MR}-{damaged}");
    let (_, etag) = links
        .get::<serde_json::Value>(state.backend.as_ref(), &state.cipher, &name)
        .await
        .unwrap();
    let _ = links
        .put(
            state.backend.as_ref(),
            &state.cipher,
            &name,
            &json!({ "closes": "maybe" }),
            etag.as_deref(),
        )
        .await
        .unwrap();

    merge(&state, &target, &format!("closes #{damaged}")).await.unwrap();
    assert!(!is_closed(&state, &target, damaged).await);
    assert!(is_closed(&state, &target, sound).await);

    let after = add(&state, &target, &[link(damaged, Some(true))]).await;
    assert!(rows(&after).contains(&(damaged, true, false, true)));
}

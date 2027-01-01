use crate::common;
use crate::signed;

use common::{test_state, test_target};
use gitquarry_tracker::domain::issue::*;
use gitquarry_tracker::storage::issues::{self, IssueStatus};
use gitquarry_wire::tracker::Viewer;
use s3db::Cas;

#[tokio::test]
async fn create_then_get_roundtrips_and_numbers_increment() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();

    let first = create(&state, &target, "First bug", "body", "alice").await.unwrap();
    let second = create(&state, &target, "Second bug", "body", "alice").await.unwrap();
    assert_eq!(first.number, 1);
    assert_eq!(second.number, 2);

    let fetched = get_unfiltered(&state, &target, 1).await.unwrap().unwrap();
    assert_eq!(fetched.title, "First bug");
    assert_eq!(fetched.status, IssueStatus::Open);
}

#[tokio::test]
async fn create_rejects_an_empty_title() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    assert!(create(&state, &target, "   ", "body", "alice").await.is_err());
}

#[tokio::test]
async fn list_filters_by_status() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();

    let first = create(&state, &target, "Open one", "b", "alice").await.unwrap();
    create(&state, &target, "Also open", "b", "alice").await.unwrap();
    let _ = close(
        &state,
        &target,
        &Viewer::public(),
        first.number,
        "tester",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();

    let open = list_unfiltered(&state, &target, Some(IssueStatus::Open)).await.unwrap();
    let closed = list_unfiltered(&state, &target, Some(IssueStatus::Closed))
        .await
        .unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].number, first.number);
}

#[tokio::test]
async fn close_then_reopen_roundtrips_status() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();

    let _ = close(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        "tester",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    assert_eq!(
        get_unfiltered(&state, &target, issue.number)
            .await
            .unwrap()
            .unwrap()
            .status,
        IssueStatus::Closed
    );

    let _ = reopen(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        "alice",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    assert_eq!(
        get_unfiltered(&state, &target, issue.number)
            .await
            .unwrap()
            .unwrap()
            .status,
        IssueStatus::Open
    );
}

#[tokio::test]
async fn closing_an_already_closed_issue_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();

    let _ = close(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        "tester",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    assert!(
        close(
            &state,
            &target,
            &Viewer::public(),
            issue.number,
            "tester",
            gitquarry_i18n::Locale::En
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn add_comment_fails_for_a_nonexistent_issue() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    assert!(
        add_comment(
            &state,
            &target,
            &Viewer::public(),
            99,
            "alice",
            "hi",
            gitquarry_i18n::Locale::En
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn add_comment_then_list_roundtrips_chronologically() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();

    add_comment(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        "alice",
        "first",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    add_comment(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        "bob",
        "second",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();

    let comments = list_comments_unfiltered(&state, &target, issue.number).await.unwrap();
    assert_eq!(
        comments.iter().map(|(_id, c)| c.body.as_str()).collect::<Vec<_>>(),
        vec!["first", "second"]
    );
}

#[tokio::test]
async fn edit_rejects_an_unknown_label() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();

    let result = edit(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        IssueEdit {
            actor: "alice",
            title: "Bug",
            body: "b",
            labels_csv: "nonexistent",
            assignees_csv: "",
            expected_version: None,
            milestone: None,
            fields: Default::default(),
        },
        gitquarry_i18n::Locale::En,
    )
    .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn edit_rejects_an_unknown_assignee() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();

    let result = edit(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        IssueEdit {
            actor: "alice",
            title: "Bug",
            body: "b",
            labels_csv: "",
            assignees_csv: "nobody",
            expected_version: None,
            milestone: None,
            fields: Default::default(),
        },
        gitquarry_i18n::Locale::En,
    )
    .await;
    let message = format!("{:#}", result.unwrap_err());
    assert!(message.contains("can't be assigned"), "{message}");
    assert!(!message.contains("no such user"), "{message}");
}

#[tokio::test]
async fn edit_rejects_an_assignee_that_smuggles_a_second_query_parameter() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    let target = test_target();
    fake.users.lock().unwrap().insert("admin".to_string());
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();

    let result = edit(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        IssueEdit {
            actor: "alice",
            title: "Bug",
            body: "b",
            labels_csv: "",
            assignees_csv: "x&username=admin",
            expected_version: None,
            milestone: None,
            fields: Default::default(),
        },
        gitquarry_i18n::Locale::En,
    )
    .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn edit_updates_title_body_labels_and_assignees() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    let target = test_target();
    fake.labels.lock().unwrap().insert("bug".to_string());
    fake.users.lock().unwrap().insert("bob".to_string());
    let issue = create(&state, &target, "Old title", "old body", "alice").await.unwrap();

    let cas = edit(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        IssueEdit {
            actor: "alice",
            title: "New title",
            body: "new body",
            labels_csv: "bug",
            assignees_csv: "bob",
            expected_version: None,
            milestone: None,
            fields: Default::default(),
        },
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    assert_eq!(cas, Cas::Ok);

    let updated = get_unfiltered(&state, &target, issue.number).await.unwrap().unwrap();
    assert_eq!(updated.title, "New title");
    assert_eq!(updated.body, "new body");
    assert_eq!(updated.labels, vec!["bug".to_string()]);
    assert_eq!(updated.assignees, vec!["bob".to_string()]);
}

#[tokio::test]
async fn edit_rejects_an_unknown_milestone() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();

    let result = edit(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        IssueEdit {
            actor: "alice",
            title: "Bug",
            body: "b",
            labels_csv: "",
            assignees_csv: "",
            expected_version: None,
            milestone: Some(999),
            fields: Default::default(),
        },
        gitquarry_i18n::Locale::En,
    )
    .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn edit_assigns_and_clears_a_milestone() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let milestone = gitquarry_tracker::domain::milestone::create(&state, &target, "v1.0", "", "", "")
        .await
        .unwrap();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();

    let _ = edit(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        IssueEdit {
            actor: "alice",
            title: "Bug",
            body: "b",
            labels_csv: "",
            assignees_csv: "",
            expected_version: None,
            milestone: Some(milestone.number),
            fields: Default::default(),
        },
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    assert_eq!(
        get_unfiltered(&state, &target, issue.number)
            .await
            .unwrap()
            .unwrap()
            .milestone,
        Some(milestone.number)
    );

    let _ = edit(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        IssueEdit {
            actor: "alice",
            title: "Bug",
            body: "b",
            labels_csv: "",
            assignees_csv: "",
            expected_version: None,
            milestone: None,
            fields: Default::default(),
        },
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    assert_eq!(
        get_unfiltered(&state, &target, issue.number)
            .await
            .unwrap()
            .unwrap()
            .milestone,
        None
    );
}

#[tokio::test]
async fn milestone_counts_track_assignment_status_and_reassignment() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let m1 = gitquarry_tracker::domain::milestone::create(&state, &target, "v1.0", "", "", "")
        .await
        .unwrap();
    let m2 = gitquarry_tracker::domain::milestone::create(&state, &target, "v2.0", "", "", "")
        .await
        .unwrap();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();

    async fn get_milestone(
        state: &gitquarry_tracker::state::TrackerState,
        target: &gitquarry_tracker::state::TrackerTarget,
        n: u64,
    ) -> gitquarry_tracker::storage::milestones::MilestoneMeta {
        gitquarry_tracker::domain::milestone::get(state, target, n)
            .await
            .unwrap()
            .unwrap()
    }

    let _ = edit(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        IssueEdit {
            actor: "alice",
            title: "Bug",
            body: "b",
            labels_csv: "",
            assignees_csv: "",
            expected_version: None,
            milestone: Some(m1.number),
            fields: Default::default(),
        },
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    let m1_after = get_milestone(&state, &target, m1.number).await;
    assert_eq!((m1_after.open_issues, m1_after.closed_issues), (1, 0));

    let _ = close(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        "tester",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    let m1_after = get_milestone(&state, &target, m1.number).await;
    assert_eq!((m1_after.open_issues, m1_after.closed_issues), (0, 1));

    let _ = reopen(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        "alice",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    let m1_after = get_milestone(&state, &target, m1.number).await;
    assert_eq!((m1_after.open_issues, m1_after.closed_issues), (1, 0));

    // Reassign to a different milestone: old one drops to zero, new one
    // picks up the same open/closed bucket the issue was actually in.
    let _ = edit(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        IssueEdit {
            actor: "alice",
            title: "Bug",
            body: "b",
            labels_csv: "",
            assignees_csv: "",
            expected_version: None,
            milestone: Some(m2.number),
            fields: Default::default(),
        },
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    let m1_after = get_milestone(&state, &target, m1.number).await;
    let m2_after = get_milestone(&state, &target, m2.number).await;
    assert_eq!((m1_after.open_issues, m1_after.closed_issues), (0, 0));
    assert_eq!((m2_after.open_issues, m2_after.closed_issues), (1, 0));

    // Clearing the milestone entirely drops it back to zero too.
    let _ = edit(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        IssueEdit {
            actor: "alice",
            title: "Bug",
            body: "b",
            labels_csv: "",
            assignees_csv: "",
            expected_version: None,
            milestone: None,
            fields: Default::default(),
        },
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    let m2_after = get_milestone(&state, &target, m2.number).await;
    assert_eq!((m2_after.open_issues, m2_after.closed_issues), (0, 0));
}

#[tokio::test]
async fn edit_comment_updates_the_body_but_rejects_a_non_author() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    let alice = signed::account(&fake, "alice");
    let bob = signed::account(&fake, "bob");
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();
    add_comment(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        "alice",
        "first",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    let (comment_id, _) = &list_comments_unfiltered(&state, &target, issue.number).await.unwrap()[0];

    assert!(
        edit_comment(
            &state,
            &target,
            &Viewer::public(),
            CommentRef {
                issue: issue.number,
                id: comment_id
            },
            signed::requester("bob", &bob),
            CommentEdit {
                body: "hijacked",
                expected_version: None,
            },
            gitquarry_i18n::Locale::En,
        )
        .await
        .is_err()
    );

    assert_eq!(
        edit_comment(
            &state,
            &target,
            &Viewer::public(),
            CommentRef {
                issue: issue.number,
                id: comment_id
            },
            signed::requester("alice", &alice),
            CommentEdit {
                body: "edited",
                expected_version: None,
            },
            gitquarry_i18n::Locale::En,
        )
        .await
        .unwrap(),
        Cas::Ok
    );
    let comments = list_comments_unfiltered(&state, &target, issue.number).await.unwrap();
    assert_eq!(comments[0].1.body, "edited");
}

#[tokio::test]
async fn delete_comment_removes_it_but_rejects_a_non_author() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    let alice = signed::account(&fake, "alice");
    let bob = signed::account(&fake, "bob");
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();
    add_comment(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        "alice",
        "first",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    let (comment_id, _) = &list_comments_unfiltered(&state, &target, issue.number).await.unwrap()[0];

    assert!(
        delete_comment(
            &state,
            &target,
            &Viewer::public(),
            CommentRef {
                issue: issue.number,
                id: comment_id
            },
            signed::requester("bob", &bob),
            gitquarry_i18n::Locale::En,
        )
        .await
        .is_err()
    );

    delete_comment(
        &state,
        &target,
        &Viewer::public(),
        CommentRef {
            issue: issue.number,
            id: comment_id,
        },
        signed::requester("alice", &alice),
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    assert!(
        list_comments_unfiltered(&state, &target, issue.number)
            .await
            .unwrap()
            .is_empty()
    );
}

/// What used to be `pull_request_auto_close.rs`'s own event-bus-consumer
/// tests before the tracker binary split — `merge`'s side of the push (that
/// it actually reaches `POST /_internal/tracker/merge-request-merged` with
/// the right title/description) is covered on `gitquarry-core`'s own side
/// now; this only needs to prove `close_referenced_by_merge_request`'s own
/// "closes #N" keyword parse, given a notification payload directly.
#[tokio::test]
async fn close_referenced_by_merge_request_closes_on_a_closing_keyword() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();

    close_referenced_by_merge_request(
        &state,
        &target,
        5,
        "Add widget",
        &format!("Closes: #{}", issue.number),
        "alice",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();

    let closed = get_unfiltered(&state, &target, issue.number).await.unwrap().unwrap();
    assert_eq!(closed.status, IssueStatus::Closed);
}

#[tokio::test]
async fn close_referenced_by_merge_request_ignores_a_bare_hash_mention() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();

    close_referenced_by_merge_request(
        &state,
        &target,
        5,
        "Add widget",
        &format!("see #{} for context", issue.number),
        "alice",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();

    let untouched = get_unfiltered(&state, &target, issue.number).await.unwrap().unwrap();
    assert_eq!(untouched.status, IssueStatus::Open);
}

/// The parse walks the text byte by byte, so a multibyte character before,
/// around or instead of a keyword must neither panic nor hide the reference.
#[tokio::test]
async fn close_referenced_by_merge_request_reads_text_that_is_not_ascii() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();

    close_referenced_by_merge_request(
        &state,
        &target,
        5,
        "Primera versión 🚀",
        &format!("Revisión de la interacción — closes #{} ñ", issue.number),
        "alice",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();

    let closed = get_unfiltered(&state, &target, issue.number).await.unwrap().unwrap();
    assert_eq!(closed.status, IssueStatus::Closed);
}

/// A racing edit holds a stale etag for the auto-close: the merged MR's
/// "Closes #N" must survive it — one bounded CAS retry re-reads and
/// closes anyway, instead of the `let _ =` silently leaving the issue open.
#[tokio::test]
async fn close_referenced_by_merge_request_retries_past_a_conflicting_edit() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();

    // One stale writer between the close's read and its write: the first
    // attempt conflicts, the retry (fresh read, same body) lands it.
    let (mut stale, stale_etag) = gitquarry_tracker::storage::issues::get_issue_unfiltered(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        issue.number,
    )
    .await
    .unwrap();
    stale.as_mut().unwrap().title = "Renamed mid-merge".to_string();
    let _ = gitquarry_tracker::storage::issues::put_issue(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        stale.as_ref().unwrap(),
        stale_etag.as_deref(),
    )
    .await
    .unwrap();

    close_referenced_by_merge_request(
        &state,
        &target,
        5,
        "Add widget",
        &format!("Closes #{}", issue.number),
        "alice",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();

    let closed = get_unfiltered(&state, &target, issue.number).await.unwrap().unwrap();
    assert_eq!(closed.title, "Renamed mid-merge", "the edit survived the retry");
    assert_eq!(closed.status, IssueStatus::Closed, "the auto-close won on retry");
}

/// `!N` is a merge request (kb #169), so a closing keyword before one closes
/// nothing, not even the issue that happens to share the number.
#[tokio::test]
async fn close_referenced_by_merge_request_ignores_a_bang_mention() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();

    close_referenced_by_merge_request(
        &state,
        &target,
        5,
        "Add widget",
        &format!("Closes !{}", issue.number),
        "alice",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();

    let untouched = get_unfiltered(&state, &target, issue.number).await.unwrap().unwrap();
    assert_eq!(untouched.status, IssueStatus::Open);
}

#[tokio::test]
async fn delete_comment_allows_a_moderator_to_remove_someone_elses() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    let bob = signed::account(&fake, "bob");
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();
    add_comment(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        "alice",
        "first",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    let (comment_id, _) = &list_comments_unfiltered(&state, &target, issue.number).await.unwrap()[0];

    // Not the author, but the caller vouches `bob` is Developer+ on the repo.
    delete_comment(
        &state,
        &target,
        &Viewer::public(),
        CommentRef {
            issue: issue.number,
            id: comment_id,
        },
        signed::moderator("bob", &bob),
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    assert!(
        list_comments_unfiltered(&state, &target, issue.number)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_body_or_comment_past_64_kib_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    let alice = signed::account(&fake, "alice");
    let target = test_target();
    let fits = "a".repeat(64 * 1024);
    let too_long = "a".repeat(64 * 1024 + 1);

    assert!(create(&state, &target, "Bug", &too_long, "alice").await.is_err());
    let issue = create(&state, &target, "Bug", &fits, "alice").await.unwrap();

    let locale = gitquarry_i18n::Locale::En;
    assert!(
        add_comment(
            &state,
            &target,
            &Viewer::public(),
            issue.number,
            "alice",
            &too_long,
            locale
        )
        .await
        .is_err()
    );
    add_comment(&state, &target, &Viewer::public(), issue.number, "alice", &fits, locale)
        .await
        .unwrap();
    let (comment_id, _) = list_comments_unfiltered(&state, &target, issue.number)
        .await
        .unwrap()
        .remove(0);
    assert!(
        edit_comment(
            &state,
            &target,
            &Viewer::public(),
            CommentRef {
                issue: issue.number,
                id: &comment_id
            },
            signed::requester("alice", &alice),
            CommentEdit {
                body: &too_long,
                expected_version: None,
            },
            locale,
        )
        .await
        .is_err()
    );

    let edit_body = |body| IssueEdit {
        actor: "alice",
        title: "Bug",
        body,
        labels_csv: "",
        assignees_csv: "",
        expected_version: None,
        milestone: None,
        fields: Default::default(),
    };
    assert!(
        edit(
            &state,
            &target,
            &Viewer::public(),
            issue.number,
            edit_body(&too_long),
            locale
        )
        .await
        .is_err()
    );
    assert_eq!(
        edit(
            &state,
            &target,
            &Viewer::public(),
            issue.number,
            edit_body(&fits),
            locale
        )
        .await
        .unwrap(),
        Cas::Ok
    );
}

#[tokio::test]
async fn edit_caps_the_number_of_labels_and_assignees() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();
    let labels: Vec<String> = (0..33).map(|i| format!("l{i}")).collect();
    let users: Vec<String> = (0..17).map(|i| format!("u{i}")).collect();
    fake.labels.lock().unwrap().extend(labels.iter().cloned());
    fake.users.lock().unwrap().extend(users.iter().cloned());
    let locale = gitquarry_i18n::Locale::En;

    let attempt = |labels_csv: String, assignees_csv: String| {
        let state = &state;
        let target = &target;
        async move {
            edit(
                state,
                target,
                &Viewer::public(),
                issue.number,
                IssueEdit {
                    actor: "alice",
                    title: "Bug",
                    body: "b",
                    labels_csv: &labels_csv,
                    assignees_csv: &assignees_csv,
                    expected_version: None,
                    milestone: None,
                    fields: Default::default(),
                },
                locale,
            )
            .await
        }
    };
    let is_invalid = |err: anyhow::Error| {
        matches!(
            err.downcast_ref::<gitquarry_tracker::domain::DomainError>(),
            Some(gitquarry_tracker::domain::DomainError::Invalid(_))
        )
    };

    assert!(is_invalid(attempt(labels.join(","), String::new()).await.unwrap_err()));
    assert!(is_invalid(attempt(String::new(), users.join(",")).await.unwrap_err()));
    assert_eq!(
        attempt(labels[..32].join(","), users[..16].join(",")).await.unwrap(),
        Cas::Ok
    );
}

#[tokio::test]
async fn crossing_the_terminal_boundary_pushes_closed_or_reopened_and_staying_pushes_nothing() {
    use gitquarry_wire::tracker::{TrackerEventKind, WorkflowState};
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    let target = test_target();
    let state_of = |id: &str, terminal| WorkflowState {
        id: id.to_string(),
        name: id.to_string(),
        terminal,
    };
    *fake.workflow_states.lock().unwrap() = vec![
        state_of("open", false),
        state_of("doing", false),
        state_of("done", true),
        state_of("wontfix", true),
    ];
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();
    let en = gitquarry_i18n::Locale::En;
    let n = issue.number;

    let _ = transition(&state, &target, &Viewer::public(), n, "doing", "alice", en)
        .await
        .unwrap();
    assert_eq!(fake.events.lock().unwrap().len(), 1, "only the IssueOpened from create");
    let _ = transition(&state, &target, &Viewer::public(), n, "done", "alice", en)
        .await
        .unwrap();
    let _ = transition(&state, &target, &Viewer::public(), n, "wontfix", "alice", en)
        .await
        .unwrap();
    let _ = transition(&state, &target, &Viewer::public(), n, "doing", "alice", en)
        .await
        .unwrap();
    let _ = close(&state, &target, &Viewer::public(), n, "tester", en)
        .await
        .unwrap();
    let _ = reopen(&state, &target, &Viewer::public(), n, "alice", en)
        .await
        .unwrap();

    assert_eq!(
        *fake.events.lock().unwrap(),
        [
            TrackerEventKind::IssueOpened { number: n },
            TrackerEventKind::IssueClosed { number: n },
            TrackerEventKind::IssueReopened { number: n },
            TrackerEventKind::IssueClosed { number: n },
            TrackerEventKind::IssueReopened { number: n },
        ]
    );
}

fn edit_with_milestone(title: &str, milestone: Option<u64>) -> IssueEdit<'_> {
    IssueEdit {
        actor: "alice",
        title,
        body: "b",
        labels_csv: "",
        assignees_csv: "",
        milestone,
        fields: Default::default(),
        expected_version: None,
    }
}

#[tokio::test]
async fn edit_refuses_a_closed_milestone_and_leaves_the_issue_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let locale = gitquarry_i18n::Locale::En;
    let milestone = gitquarry_tracker::domain::milestone::create(&state, &target, "v1.0", "", "", "")
        .await
        .unwrap();
    let _ = gitquarry_tracker::domain::milestone::close(&state, &target, milestone.number, locale)
        .await
        .unwrap();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();

    let err = edit(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        edit_with_milestone("Renamed", Some(milestone.number)),
        locale,
    )
    .await
    .unwrap_err();

    assert!(matches!(
        err.downcast_ref::<gitquarry_tracker::domain::DomainError>(),
        Some(gitquarry_tracker::domain::DomainError::Invalid(message)) if message.contains("closed")
    ));
    let unchanged = get_unfiltered(&state, &target, issue.number).await.unwrap().unwrap();
    assert_eq!((unchanged.title.as_str(), unchanged.milestone), ("Bug", None));
}

#[tokio::test]
async fn an_issue_keeps_its_closed_milestone_through_an_edit_that_does_not_move_it() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let locale = gitquarry_i18n::Locale::En;
    let milestone = gitquarry_tracker::domain::milestone::create(&state, &target, "v1.0", "", "", "")
        .await
        .unwrap();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();
    let _ = edit(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        edit_with_milestone("Bug", Some(milestone.number)),
        locale,
    )
    .await
    .unwrap();
    let _ = gitquarry_tracker::domain::milestone::close(&state, &target, milestone.number, locale)
        .await
        .unwrap();

    let _ = edit(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        edit_with_milestone("Renamed", Some(milestone.number)),
        locale,
    )
    .await
    .unwrap();
    let kept = get_unfiltered(&state, &target, issue.number).await.unwrap().unwrap();
    assert_eq!(
        (kept.title.as_str(), kept.milestone),
        ("Renamed", Some(milestone.number))
    );

    // Moving off the closed milestone is still allowed.
    let _ = edit(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        edit_with_milestone("Renamed", None),
        locale,
    )
    .await
    .unwrap();
    assert_eq!(
        get_unfiltered(&state, &target, issue.number)
            .await
            .unwrap()
            .unwrap()
            .milestone,
        None
    );
}

#[tokio::test]
async fn edit_keeps_a_stored_assignee_who_lost_the_grant() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();
    let anyone = Viewer::public();
    let save = |title, assignees_csv| {
        edit(
            &state,
            &target,
            &anyone,
            issue.number,
            IssueEdit {
                actor: "alice",
                title,
                body: "b",
                labels_csv: "",
                assignees_csv,
                expected_version: None,
                milestone: None,
                fields: Default::default(),
            },
            gitquarry_i18n::Locale::En,
        )
    };
    fake.users.lock().unwrap().insert("dave".to_string());
    let _ = save("Bug", "dave").await.unwrap();
    fake.users.lock().unwrap().clear();

    assert_eq!(save("Renamed", "dave").await.unwrap(), Cas::Ok);
    assert!(save("Renamed", "dave, nobody").await.is_err());
    assert_eq!(
        get_unfiltered(&state, &target, issue.number)
            .await
            .unwrap()
            .unwrap()
            .assignees,
        ["dave"]
    );
}

/// A comment the bucket keeps is still shown, so its author must not be told
/// it is gone (#861).
#[tokio::test]
async fn a_comment_the_bucket_keeps_is_not_reported_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let (healthy, fake) = test_state(dir.path()).await;
    let state = gitquarry_tracker::state::TrackerState {
        backend: gitquarry_test_support::undeletable::Undeletable::over(healthy.backend.clone(), "repos/"),
        ..healthy.as_ref().clone()
    };
    let alice = signed::account(&fake, "alice");
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();
    add_comment(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        "alice",
        "first",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    let (comment_id, _) = &list_comments_unfiltered(&state, &target, issue.number).await.unwrap()[0];

    let deleted = delete_comment(
        &state,
        &target,
        &Viewer::public(),
        CommentRef {
            issue: issue.number,
            id: comment_id,
        },
        signed::requester("alice", &alice),
        gitquarry_i18n::Locale::En,
    )
    .await;

    assert!(deleted.is_err());
    assert_eq!(
        list_comments_unfiltered(&state, &target, issue.number)
            .await
            .unwrap()
            .len(),
        1
    );
}

/// As a restore of an earlier release left a repo: its counter at a number
/// taken long ago.
#[tokio::test]
async fn create_goes_past_the_numbers_a_rewound_counter_forgot() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    // Two digits, since the bucket lists 10 before 9.
    for number in 1..=10 {
        let made = create(&state, &target, &format!("old {number}"), "b", "alice").await;
        assert_eq!(made.unwrap().number, number);
    }
    let collection = issues::issues_collection(&target.uid);
    let (backend, cipher) = (state.backend.as_ref(), state.cipher.as_ref());
    let (_, etag) = collection
        .get::<serde_json::Value>(backend, cipher, "_counter")
        .await
        .unwrap();
    let rewound = serde_json::json!({ "next": 2 });
    let _ = collection
        .put(backend, cipher, "_counter", &rewound, etag.as_deref())
        .await
        .unwrap();

    let made = futures::future::join_all((0..4).map(|_| create(&state, &target, "new", "b", "alice"))).await;

    let mut numbers: Vec<_> = made.into_iter().map(|made| made.unwrap().number).collect();
    numbers.sort_unstable();
    numbers.dedup();
    assert_eq!(numbers.len(), 4, "{numbers:?}");
    assert!(numbers[0] > 10, "{numbers:?}");
    for number in 1..=10 {
        let kept = get_unfiltered(&state, &target, number).await.unwrap().unwrap();
        assert_eq!(kept.title, format!("old {number}"));
    }
    let next = create(&state, &target, "next", "b", "alice").await.unwrap();
    assert!(next.number > numbers[3]);
}

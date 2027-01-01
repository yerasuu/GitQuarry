#![cfg(feature = "tracker")]
//! A fork and a repo made from a template start with an empty tracker: the
//! source's issues, comments, board and milestones, and what the bucket keeps
//! of the deleted ones, belong to the source. A move takes them all along.
//! Seeded through a real tracker, so a key it starts writing elsewhere shows.

use gitquarry_core::app::ResolvedRepo;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig};
use gitquarry_core::storage::settings::put_repo_config;
use gitquarry_core::tracker_client::{ask_question, log_time};
use gitquarry_i18n::Locale;
use gitquarry_test_support::{TrackerFixture, account, blank_board, tracker_fixture};
use gitquarry_tracker::domain::{board, issue, milestone};
use gitquarry_tracker::state::TrackerTarget;
use gitquarry_tracker::storage::board::CardRef;
use gitquarry_tracker::storage::issue_index;
use gitquarry_wire::tracker::{AskQuestionRequest, LogTimeRequest, QuestionActor, Viewer};
use std::collections::BTreeSet;

const TRACKER_DIRS: [&str; 7] = [
    "board",
    "issue-index",
    "issue-links",
    "issue-questions",
    "issue-time",
    "issues",
    "milestones",
];

async fn fixture_with_tracker_data() -> TrackerFixture {
    let f = tracker_fixture(&[("README.md", "hi\n")]).await;
    let (config, etag) = f.repo.remote.get_repo_config().await.unwrap();
    let config = RepoConfig {
        is_template: true,
        ..config
    };
    let backend = f.ctx.backend();
    let stored = put_repo_config(
        backend.as_ref(),
        f.repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &f.ctx.cipher,
    )
    .await
    .unwrap();
    assert_eq!(stored, Cas::Ok);

    let filed = issue::create(&f.tracker, &f.target, "Leaked key", "rotate it", "alice")
        .await
        .unwrap();
    issue::add_comment(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        filed.number,
        "alice",
        "the key is k",
        Locale::En,
    )
    .await
    .unwrap();
    let comments = issue::list_comments_unfiltered(&f.tracker, &f.target, filed.number)
        .await
        .unwrap();
    issue::delete_comment(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        issue::CommentRef {
            issue: filed.number,
            id: &comments[0].0,
        },
        issue::Requester {
            username: "developer",
            uid: None,
            is_moderator: true,
        },
        Locale::En,
    )
    .await
    .unwrap();
    let other = issue::create(&f.tracker, &f.target, "Audit keys", "", "alice")
        .await
        .unwrap();
    let relate = issue::RelatedEdit {
        actor: "alice",
        is_moderator: true,
        add: &[other.number],
        remove: &[],
        dry_run: false,
    };
    let _ = issue::edit_related(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        filed.number,
        relate,
        Locale::En,
    )
    .await
    .unwrap();
    let alice = account(&f.ctx, "alice", None).await;
    let actor = QuestionActor {
        username: "alice".to_string(),
        uid: alice.uid,
        is_moderator: true,
    };
    let question = AskQuestionRequest {
        actor: actor.clone(),
        to: "alice".to_string(),
        body: "is the key still in use?".to_string(),
        dry_run: false,
    };
    let link = f.ctx.tracker.as_ref().unwrap();
    ask_question(&f.ctx, link, &f.target.uid, &Viewer::public(), filed.number, &question)
        .await
        .unwrap();
    let time = LogTimeRequest {
        actor,
        minutes: 30,
        day: "2026-12-30".to_string(),
        note: "rotated the key".to_string(),
        dry_run: false,
    };
    log_time(&f.ctx, link, &f.target.uid, &Viewer::public(), filed.number, &time)
        .await
        .unwrap();
    // The issue's own links may leave nothing in the index; this marker is there
    // once a view has rebuilt it.
    issue_index::set_built(f.tracker.backend.as_ref(), &f.tracker.cipher, &f.target.uid, true)
        .await
        .unwrap();
    milestone::create(&f.tracker, &f.target, "v1.0", "", "", "")
        .await
        .unwrap();
    blank_board(&f.ctx, &f.target.uid).await;
    let _ = board::add_column(&f.tracker, &f.target, "Doing").await.unwrap();
    board::add_card(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        0,
        CardRef::Note("call the client".to_string()),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    assert_eq!(
        tracker_dirs(&f, &f.repo).await,
        BTreeSet::from(TRACKER_DIRS.map(str::to_string))
    );
    f
}

/// Which of the tracker's directories, or a sibling of one, `repo` has.
async fn tracker_dirs(f: &TrackerFixture, repo: &ResolvedRepo) -> BTreeSet<String> {
    let prefix = format!("repos/{}/", repo.uid);
    f.ctx
        .backend
        .list_prefix(&prefix)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|(key, _)| Some(key.strip_prefix(&prefix)?.split_once('/')?.0.to_string()))
        .filter(|dir| TRACKER_DIRS.iter().any(|known| dir.starts_with(known)))
        .collect()
}

async fn assert_empty_tracker(f: &TrackerFixture, copy: &ResolvedRepo) {
    assert_eq!(tracker_dirs(f, copy).await, BTreeSet::new());
    let target = TrackerTarget { uid: copy.uid.clone() };
    assert!(
        issue::list_unfiltered(&f.tracker, &target, None)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(milestone::list(&f.tracker, &target).await.unwrap().items.is_empty());
    let (copied, etag) = board::get(&f.tracker, &target, &Viewer::public()).await.unwrap();
    assert!(etag.is_none(), "the copy has no stored board");
    assert!(copied.columns.iter().all(|column| column.cards.is_empty()));
    // Not only empty: usable, and numbered from the start.
    let first = issue::create(&f.tracker, &target, "First", "", "bob").await.unwrap();
    assert_eq!(first.number, 1);
}

#[tokio::test]
async fn a_fork_starts_with_an_empty_tracker() {
    let f = fixture_with_tracker_data().await;
    let owner = OwnerRef::User(gitquarry_test_support::account(&f.ctx, "bob", None).await.uid);
    let fork = repo::fork(&f.ctx, &f.repo, "bob/proj", None, owner, "bob", Locale::En)
        .await
        .unwrap()
        .unwrap();
    assert_empty_tracker(&f, &fork).await;
    assert_eq!(
        issue::list_unfiltered(&f.tracker, &f.target, None).await.unwrap().len(),
        2
    );
}

#[tokio::test]
async fn a_repo_from_a_template_starts_with_an_empty_tracker() {
    let f = fixture_with_tracker_data().await;
    let owner = OwnerRef::User(gitquarry_test_support::account(&f.ctx, "bob", None).await.uid);
    let made = repo::create_from_template(&f.ctx, &f.repo, "bob/made", None, owner, "bob", Locale::En)
        .await
        .unwrap()
        .unwrap();
    assert_empty_tracker(&f, &made).await;
}

#[tokio::test]
async fn a_move_to_another_owner_keeps_the_tracker_data() {
    let f = fixture_with_tracker_data().await;
    let owner = OwnerRef::User(gitquarry_test_support::account(&f.ctx, "bob", None).await.uid);
    let prefix = format!("repos/{}/", f.repo.uid);
    let keys = async || -> Vec<String> {
        let listed = f.ctx.backend.list_prefix(&prefix).await.unwrap();
        let mut keys: Vec<String> = listed.into_iter().map(|(key, _)| key).collect();
        keys.sort();
        keys
    };
    let before = keys().await;
    let moved = repo::rename(&f.ctx, &f.repo, "team/proj", "bob/proj", owner, None, Locale::En)
        .await
        .unwrap();
    assert_eq!(moved.as_deref(), Some("bob/proj"));
    let resolved = f.ctx.resolve_repo("bob/proj").await.unwrap().unwrap();
    assert_eq!(resolved.uid, f.repo.uid);
    assert_eq!(keys().await, before);
    assert_eq!(
        issue::list_unfiltered(&f.tracker, &f.target, None).await.unwrap().len(),
        2
    );
}

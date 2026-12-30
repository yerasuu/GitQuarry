//! `domain::repo::update_search_index` — builds/updates a repo's stored
//! `storage::search_index::SearchIndex` from real git history.

use gitquarry_core::app::AppContext;
use gitquarry_core::domain::repo::{self as repos, update_search_index};
use gitquarry_core::storage::list_all_keys;
use gitquarry_core::storage::search_index::get_search_index;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{Work, ctx, repo};
use std::sync::Arc;

#[tokio::test]
async fn first_build_indexes_the_current_tree_and_history() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let uid = repo(&ctx, "team/proj").await.uid;

    let work = Work::new().await;
    work.commit(&[("a.txt", "hello\n")], "add a.txt").await;
    work.commit(&[("b.txt", "world\n")], "add b.txt").await;
    let git_dir = work.git_dir();

    update_search_index(&ctx, &uid, &git_dir).await;

    let (index, _etag) = get_search_index(ctx.backend().as_ref(), &ctx.cipher, &uid)
        .await
        .unwrap();
    let index = index.unwrap();
    assert!(index.last_indexed_sha.is_some());
    assert!(index.files.contains(&"a.txt".to_string()));
    assert!(index.files.contains(&"b.txt".to_string()));
    assert_eq!(index.commits.len(), 2);
    // Newest-first.
    assert_eq!(index.commits[0].subject, "add b.txt");
    assert_eq!(index.commits[1].subject, "add a.txt");
}

#[tokio::test]
async fn a_later_push_appends_only_the_new_commits_and_refreshes_the_file_list() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let uid = repo(&ctx, "team/proj").await.uid;

    let work = Work::new().await;
    work.commit(&[("a.txt", "hello\n")], "add a.txt").await;
    let git_dir = work.git_dir();
    update_search_index(&ctx, &uid, &git_dir).await;

    work.commit(&[("b.txt", "world\n")], "add b.txt").await;
    update_search_index(&ctx, &uid, &git_dir).await;

    let (index, _etag) = get_search_index(ctx.backend().as_ref(), &ctx.cipher, &uid)
        .await
        .unwrap();
    let index = index.unwrap();
    assert!(index.files.contains(&"a.txt".to_string()));
    assert!(index.files.contains(&"b.txt".to_string()));
    // Both commits present — the second call only had to walk the new one,
    // but the old one's already-stored entry is retained, not dropped.
    assert_eq!(index.commits.len(), 2);
    assert_eq!(index.commits[0].subject, "add b.txt");
    assert_eq!(index.commits[1].subject, "add a.txt");
}

#[tokio::test]
async fn re_indexing_at_the_same_head_is_a_noop() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let uid = repo(&ctx, "team/proj").await.uid;

    let work = Work::new().await;
    work.commit(&[("a.txt", "hello\n")], "add a.txt").await;
    let git_dir = work.git_dir();
    update_search_index(&ctx, &uid, &git_dir).await;
    let (_index, etag_after_first) = get_search_index(ctx.backend().as_ref(), &ctx.cipher, &uid)
        .await
        .unwrap();

    // No new commits since the last build — must not touch storage again.
    update_search_index(&ctx, &uid, &git_dir).await;
    let (_index, etag_after_second) = get_search_index(ctx.backend().as_ref(), &ctx.cipher, &uid)
        .await
        .unwrap();
    assert_eq!(etag_after_first, etag_after_second);
}

/// As in a fork that got the index of a push made while it was copied.
#[tokio::test]
async fn an_index_of_a_commit_the_repo_lacks_is_built_again() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let uid = repo(&ctx, "team/proj").await.uid;
    let gone = Work::new().await;
    gone.commit(&[("gone.txt", "gone\n")], "add gone.txt").await;
    update_search_index(&ctx, &uid, &gone.git_dir()).await;

    let work = Work::new().await;
    let head = work.commit(&[("a.txt", "hello\n")], "add a.txt").await;
    update_search_index(&ctx, &uid, &work.git_dir()).await;

    let (index, _etag) = get_search_index(ctx.backend().as_ref(), &ctx.cipher, &uid)
        .await
        .unwrap();
    let index = index.unwrap();
    assert_eq!(index.last_indexed_sha, Some(head));
    assert_eq!(index.files, ["a.txt"]);
    let subjects: Vec<_> = index.commits.iter().map(|commit| commit.subject.as_str()).collect();
    assert_eq!(subjects, ["add a.txt"]);
}

#[tokio::test]
async fn empty_repo_is_left_unindexed() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let uid = repo(&ctx, "team/proj").await.uid;

    let work = Work::new().await;
    let git_dir = work.git_dir();

    update_search_index(&ctx, &uid, &git_dir).await;

    let (index, _etag) = get_search_index(ctx.backend().as_ref(), &ctx.cipher, &uid)
        .await
        .unwrap();
    assert!(index.is_none());
}

/// The push is answered before its index is written, and the repo goes in between.
#[tokio::test]
async fn a_repo_purged_while_it_is_indexed_keeps_no_index() {
    let dir = tempfile::tempdir().unwrap();
    let calm = Arc::new(ctx(dir.path()));
    let doomed = repo(&calm, "team/proj").await;
    let uid = doomed.uid.clone();
    let work = Work::new().await;
    work.commit(&[("a.txt", "hello\n")], "add a.txt").await;
    let purging = Arc::clone(&calm);
    let index = format!("repos/{uid}/search-index/index.json");
    let bucket = Arc::new(Interrupted::new(
        Arc::clone(&calm.backend),
        Before::Put,
        index,
        async move {
            repos::delete(&purging, &doomed, "team/proj").await.unwrap();
            repos::purge(&purging, &doomed, "team/proj").await.unwrap();
        },
    ));
    let busy = AppContext {
        backend: Arc::clone(&bucket) as _,
        ..ctx(&dir.path().join("busy"))
    };

    update_search_index(&busy, &uid, &work.git_dir()).await;

    assert!(bucket.happened().await);
    let left = list_all_keys(calm.backend.as_ref(), &format!("repos/{uid}/")).await;
    assert_eq!(left.unwrap(), Vec::<String>::new());
}

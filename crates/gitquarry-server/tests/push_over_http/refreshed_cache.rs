//! A push during which the server's read cache takes in the refs of just before
//! it: another instance on the bucket had moved some, and something else in this
//! process asked the bucket for them.

use super::abandoned_push::{stall_hook, stalled};
use super::refused_refs::{manifest, mirror_path};
use super::repo_with_trunk_and_side;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::remote::Remote;
use gitquarry_test_support::git;
use std::sync::Arc;

#[tokio::test]
async fn the_served_mirror_keeps_a_push_the_cache_was_refreshed_during() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, url, work) = repo_with_trunk_and_side(dir.path()).await;
    let old = git(work.path(), &["rev-parse", "trunk"]).await;
    git(work.path(), &["switch", "-q", "trunk"]).await;
    let new = work.commit(&[("a.txt", "two\n")], "second").await;
    let mirror = mirror_path(&ctx).await;
    let resolved = ctx.resolve_repo("alice/proj").await.unwrap().unwrap();

    let bucket = gitquarry_test_support::files_backend(&dir.path().join("bucket"));
    let elsewhere = Remote::new(bucket, format!("repos/{}", resolved.uid), Arc::clone(&ctx.cipher));
    let (mut refs, etag) = elsewhere.get_manifest().await.unwrap();
    refs.refs.insert("refs/heads/other".to_string(), old.clone());
    let cas = elsewhere.put_manifest(&refs, etag.as_deref()).await.unwrap();
    assert_eq!(cas, Cas::Ok);

    let gate = stall_hook(&mirror);
    let path = work.path().to_path_buf();
    let push = tokio::spawn(async move { git(&path, &["push", "-q", &url, "trunk"]).await });
    stalled(&mirror).await;
    let (during, _) = resolved.remote.get_latest_manifest().await.unwrap();
    assert_eq!(during.refs["refs/heads/trunk"], old, "the push has already landed");
    std::fs::remove_file(&gate).unwrap();
    push.await.unwrap();
    assert_eq!(manifest(dir.path(), &ctx).await.refs["refs/heads/trunk"], new);

    let mirror = ctx.open_mirror_read(&resolved).await.unwrap();
    let served = git(&mirror.path, &["for-each-ref", "--format=%(refname) %(objectname)"]).await;
    let expected = [
        format!("refs/heads/other {old}"),
        format!("refs/heads/side {old}"),
        format!("refs/heads/trunk {new}"),
    ];
    assert_eq!(served.lines().collect::<Vec<_>>(), expected);
}

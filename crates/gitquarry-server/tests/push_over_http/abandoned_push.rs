//! A push whose client leaves: `receive-pack` is killed, but the hook it
//! started, and the git that hook runs, go on without it.

use super::refused_refs::{mirror_path, raw_push};
use super::repo_with_trunk_and_side;
use gitquarry_core::storage::Cas;
use gitquarry_test_support::git;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// Holds a ref transaction, its locks taken, for as long as `gate` exists.
const STALL: &str = "#!/bin/sh
dir=$(dirname \"$0\")/..
if [ \"$1\" = prepared ] && [ -e \"$dir/gate\" ]; then
    : > \"$dir/stalled\"
    while [ -e \"$dir/gate\" ]; do sleep 0.05; done
fi
exit 0
";

#[tokio::test]
async fn the_ref_locks_of_a_hook_that_outlived_its_push_are_not_removed() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, url, work) = repo_with_trunk_and_side(dir.path()).await;
    let mirror = mirror_path(&ctx).await;
    let stall = mirror.join("hooks/reference-transaction");
    std::fs::write(&stall, STALL).unwrap();
    std::fs::set_permissions(&stall, std::fs::Permissions::from_mode(0o755)).unwrap();
    let gate = mirror.join("gate");
    std::fs::write(&gate, "").unwrap();

    let sha = git(work.path(), &["rev-parse", "HEAD"]).await;
    let command = format!("{} {sha} refs/heads/new", "0".repeat(sha.len()));
    let push = tokio::spawn(async move { raw_push(&work, &url, &[command]).await });
    let stalled = tokio::time::timeout(Duration::from_secs(30), async {
        while !mirror.join("stalled").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    stalled.await.expect("the hook never checked the refs");
    push.abort();
    assert!(push.await.is_err_and(|e| e.is_cancelled()), "the push ended");
    let lock = mirror.join("refs/heads/new.lock");
    std::fs::File::open(&lock)
        .and_then(|lock| lock.set_modified(SystemTime::now() - Duration::from_secs(60)))
        .unwrap();

    // Moved in the bucket, so that opening the mirror has to sync it.
    let resolved = ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
    // The hook that pushed `side` left this process with an older manifest
    // cached, until a write on it is refused.
    let mut moved = Cas::Conflict;
    for _ in 0..3 {
        let (mut manifest, etag) = resolved.remote.get_manifest().await.unwrap();
        manifest.refs.remove("refs/heads/side");
        moved = resolved.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
        if moved == Cas::Ok {
            break;
        }
    }
    assert_eq!(moved, Cas::Ok);
    let open = tokio::spawn({
        let ctx = Arc::clone(&ctx);
        async move { ctx.open_mirror(&resolved).await.map(drop) }
    });
    tokio::time::sleep(Duration::from_secs(3)).await;
    let kept = lock.exists();
    let waited = !open.is_finished();
    std::fs::remove_file(&gate).unwrap();

    assert!(kept, "a lock was taken from a git still at work");
    assert!(waited, "the mirror was synced while a git was at work in it");
    open.await.unwrap().unwrap();
    let refs = git(&mirror, &["for-each-ref", "--format=%(refname)"]).await;
    assert!(!refs.contains("refs/heads/side"), "{refs}");
}

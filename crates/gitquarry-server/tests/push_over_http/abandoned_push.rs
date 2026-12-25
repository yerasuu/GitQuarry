//! A push that nobody waits for any more. If only its client left, it is
//! finished as any other. If the server went down, `receive-pack` is killed,
//! but the hook it started, and the git that hook runs, go on without it.

use super::refused_refs::{manifest, mirror_path, raw_push};
use super::{repo_with_trunk_and_side, serve};
use gitquarry_core::app::AppContext;
use gitquarry_core::events::RepoEvent;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::search_index::get_search_index;
use gitquarry_test_support::git;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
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

/// Installs [`STALL`] in `mirror` and returns its gate, closed.
pub(super) fn stall_hook(mirror: &Path) -> PathBuf {
    let stall = mirror.join("hooks/reference-transaction");
    std::fs::write(&stall, STALL).unwrap();
    std::fs::set_permissions(&stall, std::fs::Permissions::from_mode(0o755)).unwrap();
    let gate = mirror.join("gate");
    std::fs::write(&gate, "").unwrap();
    gate
}

pub(super) async fn stalled(mirror: &Path) {
    let stalled = tokio::time::timeout(Duration::from_secs(30), async {
        while !mirror.join("stalled").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    stalled.await.expect("the hook never checked the refs");
}

/// The events raised from now on.
pub(super) fn watch_pushes(ctx: &AppContext) -> mpsc::Receiver<RepoEvent> {
    let (events, raised) = mpsc::channel();
    let events = Mutex::new(events);
    ctx.events.register(Arc::new(move |event| {
        let _ = events.lock().unwrap().send(event);
    }));
    raised
}

/// Waits for alice's push of `new` to `trunk` to land, be announced among
/// `raised` and be indexed.
pub(super) async fn assert_announced_and_indexed(
    root: &Path,
    ctx: &AppContext,
    raised: mpsc::Receiver<RepoEvent>,
    new: &str,
) {
    let landed = tokio::time::timeout(Duration::from_secs(30), async {
        while manifest(root, ctx).await.refs["refs/heads/trunk"] != *new {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    landed.await.expect("the push never landed");

    let raised = tokio::task::spawn_blocking(move || {
        let to_trunk = |event: &RepoEvent| match event {
            RepoEvent::Push { refs, .. } => refs.iter().any(|r| r.refname == "refs/heads/trunk"),
            _ => false,
        };
        std::iter::from_fn(|| raised.recv_timeout(Duration::from_secs(30)).ok()).find(to_trunk)
    });
    let Some(RepoEvent::Push { refs, pusher, .. }) = raised.await.unwrap() else {
        panic!("no push event");
    };
    assert_eq!(refs[0].new.as_deref(), Some(new));
    assert_eq!(pusher.as_deref(), Some("alice"));
    let uid = ctx.resolve_repo("alice/proj").await.unwrap().unwrap().uid;
    let indexed = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let (index, _) = get_search_index(ctx.backend.as_ref(), &ctx.cipher, &uid).await.unwrap();
            if index.is_some_and(|index| index.last_indexed_sha.as_deref() == Some(new)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    indexed.await.expect("the push was never indexed");
}

#[tokio::test]
async fn a_push_whose_client_left_is_announced_and_indexed() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, url, work) = repo_with_trunk_and_side(dir.path()).await;
    let old = git(work.path(), &["rev-parse", "trunk"]).await;
    git(work.path(), &["switch", "-q", "trunk"]).await;
    let new = work.commit(&[("b.rs", "fn b() {}\n")], "second").await;
    // Its objects first, since `raw_push` sends none.
    git(work.path(), &["push", "-q", &url, "trunk:refs/heads/next"]).await;
    let mirror = mirror_path(&ctx).await;
    let gate = stall_hook(&mirror);
    let pushes = watch_pushes(&ctx);

    let command = format!("{old} {new} refs/heads/trunk");
    let push = tokio::spawn(async move { raw_push(&work, &url, &[command]).await });
    stalled(&mirror).await;
    push.abort();
    assert!(push.await.is_err_and(|e| e.is_cancelled()), "the push ended");
    // The time to notice the closed connection, which nothing here can see.
    tokio::time::sleep(Duration::from_millis(500)).await;
    std::fs::remove_file(&gate).unwrap();

    assert_announced_and_indexed(dir.path(), &ctx, pushes, &new).await;
}

#[tokio::test]
async fn the_ref_locks_of_a_hook_that_outlived_its_server_are_not_removed() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, _, work) = repo_with_trunk_and_side(dir.path()).await;
    let mirror = mirror_path(&ctx).await;
    let gate = stall_hook(&mirror);
    // On a runtime of its own, whose end drops the push as the end of the
    // process would.
    let server = tokio::runtime::Runtime::new().unwrap();
    let base = server.spawn(serve(Arc::clone(&ctx))).await.unwrap();
    let url = format!("{base}/alice/proj");

    let sha = git(work.path(), &["rev-parse", "HEAD"]).await;
    let command = format!("{} {sha} refs/heads/new", "0".repeat(sha.len()));
    let push = tokio::spawn(async move { raw_push(&work, &url, &[command]).await });
    stalled(&mirror).await;
    push.abort();
    assert!(push.await.is_err_and(|e| e.is_cancelled()), "the push ended");
    server.shutdown_background();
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

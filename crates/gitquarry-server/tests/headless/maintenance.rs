//! `[maintenance]` in the config of a running server.

use crate::instance::{Instance, Server};
use gitquarry_test_support::module_process::free_port;
use gitquarry_test_support::{PASSWORD, Work, git};
use std::time::Duration;

/// Three real pushes, whose hooks write the bucket from processes of their own.
#[tokio::test]
async fn pushes_get_the_repo_repacked_once_it_has_the_configured_packs() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), "[maintenance]\nrepack_at_packs = 3\n");
    instance.ok(&["init"], "");
    let ctx = instance.ctx().await;
    gitquarry_test_support::user(&ctx, "alice", false).await;
    instance.ok(&["repo", "create", "alice/proj"], "");
    let repo = ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
    let server = Server::start(&instance, free_port());
    let url = format!(
        "http://alice:{}@127.0.0.1:{}/alice/proj",
        PASSWORD.replace(' ', "%20"),
        server.web_port
    );
    let work = Work::new().await;

    let mut head = String::new();
    for (file, packs) in [("a", 1), ("b", 2), ("c", 1)] {
        head = work.commit(&[(file, file)], file).await;
        git(work.path(), &["push", "-q", &url, "main"]).await;
        let reached = tokio::time::timeout(Duration::from_secs(60), async {
            while repo.remote.list_pack_names().await.unwrap().len() != packs {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        reached.await.unwrap_or_else(|_| panic!("never {packs} pack(s)"));
    }

    git(work.path(), &["clone", "-q", &url, "copy"]).await;
    assert_eq!(git(&work.path().join("copy"), &["rev-parse", "HEAD"]).await, head);
}

#[tokio::test(flavor = "multi_thread")]
async fn repack_deletes_an_index_without_its_pack_with_nothing_to_consolidate() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::new(dir.path(), "");
    instance.ok(&["init"], "");
    let ctx = instance.ctx().await;
    gitquarry_test_support::user(&ctx, "alice", false).await;
    instance.ok(&["repo", "create", "alice/proj"], "");
    let repo = ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
    let prefix = format!("repos/{}/objects/pack/", repo.uid);
    let idx = format!("{prefix}pack-{}.idx", "a".repeat(40));
    let _ = ctx.backend.put_cas(&idx, b"index".to_vec(), None).await.unwrap();

    for (args, left) in [
        (&["repack", "alice/proj"][..], 1),
        (&["repack", "alice/proj", "--apply"], 0),
    ] {
        instance.ok(args, "");
        let listed = ctx.backend.list_prefix(&prefix).await.unwrap();
        assert_eq!(listed.len(), left, "{args:?}: {listed:?}");
    }
}

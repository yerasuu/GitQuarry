use gitquarry_core::git::{self, ObjectFormat};
use gitquarry_core::storage::remote::Manifest;
use gitquarry_test_support::git as run_git;
use std::path::Path;

/// The server's git defaulting to SHA-256 (`init.defaultObjectFormat`, the
/// default git 3.0 ships) must not decide a new repo's format: the test
/// binary runs itself again with that default injected through
/// `GIT_CONFIG_COUNT`, which every git the server spawns inherits.
#[tokio::test]
async fn a_new_repo_is_sha1_when_the_servers_git_defaults_to_sha256() {
    let out = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "--ignored",
            "--nocapture",
            "object_format::new_repo_under_a_sha256_default",
        ])
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "init.defaultObjectFormat")
        .env("GIT_CONFIG_VALUE_0", "sha256")
        .output()
        .await
        .unwrap();

    let report = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{report}{}", String::from_utf8_lossy(&out.stderr));
    assert!(report.contains("1 passed"), "the child test didn't run: {report}");
}

#[tokio::test]
#[ignore = "run by a_new_repo_is_sha1_when_the_servers_git_defaults_to_sha256, in the environment it sets"]
async fn new_repo_under_a_sha256_default() {
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("plain.git");
    run_git(dir.path(), &["init", "--quiet", "--bare", &plain.to_string_lossy()]).await;
    assert_eq!(
        git::object_format(&plain).await.unwrap(),
        ObjectFormat::Sha256,
        "the injected default must bite, or this test proves nothing"
    );

    let ctx = gitquarry_test_support::ctx(dir.path());
    let resolved = ctx.create_repo("acme/demo").await.unwrap().unwrap();
    let mirror = ctx.open_mirror(&resolved).await.unwrap();

    assert_eq!(git::object_format(&mirror.path).await.unwrap(), ObjectFormat::Sha1);
}

/// A repo whose bucket data is SHA-256 (created before formats were pinned,
/// by a server whose git defaulted to it) keeps working: a mirror created
/// for it later, by a git defaulting to SHA-1, takes the stored format and
/// can hold its objects and refs.
#[tokio::test]
async fn a_stored_sha256_repo_is_materialised_as_sha256() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let resolved = ctx.create_repo("acme/legacy").await.unwrap().unwrap();
    let work = tempfile::tempdir().unwrap();
    let sha = seed_sha256_repo(work.path()).await;
    let packs = tempfile::tempdir().unwrap();
    let pack = git::pack_all_objects(
        &work.path().join(".git"),
        packs.path(),
        git::PeerFetchLimits::default().max_memory_bytes,
    )
    .await
    .unwrap()
    .unwrap();
    resolved
        .remote
        .upload_pack(&pack.base_name, &pack.pack_path, &pack.idx_path)
        .await
        .unwrap();
    let (_, etag) = resolved.remote.get_manifest().await.unwrap();
    let manifest = Manifest {
        refs: [("refs/heads/main".to_string(), sha.clone())].into(),
        head: Some("refs/heads/main".to_string()),
    };
    let _ = resolved.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();

    assert_eq!(
        gitquarry_core::mirror::stored_object_format(&resolved.remote)
            .await
            .unwrap(),
        ObjectFormat::Sha256
    );
    let mirror = ctx.open_mirror(&resolved).await.unwrap();
    assert_eq!(git::object_format(&mirror.path).await.unwrap(), ObjectFormat::Sha256);
    assert_eq!(
        run_git(&mirror.path, &["--git-dir=.", "rev-parse", "refs/heads/main"]).await,
        sha
    );
}

/// Every branch deleted leaves no ids in `refs.json`, but the packs keep the
/// repo's objects and so its format.
#[tokio::test]
async fn a_sha256_repo_without_refs_is_still_read_as_sha256_from_its_packs() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let resolved = ctx.create_repo("acme/emptied").await.unwrap().unwrap();
    let work = tempfile::tempdir().unwrap();
    seed_sha256_repo(work.path()).await;
    let packs = tempfile::tempdir().unwrap();
    let pack = git::pack_all_objects(
        &work.path().join(".git"),
        packs.path(),
        git::PeerFetchLimits::default().max_memory_bytes,
    )
    .await
    .unwrap()
    .unwrap();
    resolved
        .remote
        .upload_pack(&pack.base_name, &pack.pack_path, &pack.idx_path)
        .await
        .unwrap();

    assert_eq!(
        gitquarry_core::mirror::stored_object_format(&resolved.remote)
            .await
            .unwrap(),
        ObjectFormat::Sha256
    );
}

async fn seed_sha256_repo(work: &Path) -> String {
    run_git(work, &["init", "-q", "--object-format=sha256", "--initial-branch=main"]).await;
    std::fs::write(work.join("README.md"), "hello\n").unwrap();
    run_git(work, &["add", "-A"]).await;
    run_git(work, &["commit", "-q", "-m", "init"]).await;
    run_git(work, &["rev-parse", "HEAD"]).await
}

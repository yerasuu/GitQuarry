use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::storage::remote::Manifest;
use gitquarry_mirror_external::engine::sync_one_mirror_now;
use gitquarry_mirror_external::{access, domain};
use gitquarry_test_support::{ctx, git};
use std::path::{Path, PathBuf};

/// A gitquarry repo whose bucket data is SHA-256, opened on local disk, plus
/// its `main` sha.
async fn sha256_source(ctx: &AppContext) -> (ResolvedRepo, String) {
    let repo = ctx.create_repo("alice/legacy").await.unwrap().unwrap();
    let work = tempfile::tempdir().unwrap();
    let sha = commit_in_new_repo(work.path(), "sha256").await;
    let packs = tempfile::tempdir().unwrap();
    let pack = gitquarry_core::git::pack_all_objects(
        &work.path().join(".git"),
        packs.path(),
        gitquarry_core::git::PeerFetchLimits::default().max_memory_bytes,
    )
    .await
    .unwrap()
    .unwrap();
    repo.remote
        .upload_pack(&pack.base_name, &pack.pack_path, &pack.idx_path)
        .await
        .unwrap();
    let manifest = Manifest {
        refs: [("refs/heads/main".to_string(), sha.clone())].into(),
        head: Some("refs/heads/main".to_string()),
    };
    let _ = repo.remote.put_manifest(&manifest, None).await.unwrap();
    // Scoped: the guard holds the repo lock the sync retakes.
    {
        ctx.open_mirror(&repo).await.unwrap();
    }
    (repo, sha)
}

async fn commit_in_new_repo(work: &Path, format: &str) -> String {
    let format = format!("--object-format={format}");
    git(work, &["init", "-q", &format, "--initial-branch=main"]).await;
    std::fs::write(work.join("README.md"), "hello\n").unwrap();
    git(work, &["add", "-A"]).await;
    git(work, &["commit", "-q", "-m", "init"]).await;
    git(work, &["rev-parse", "HEAD"]).await
}

/// The stand-in for the forge: a bare repo in `format`, empty or holding a
/// pushed `main` of its own.
async fn target(dir: &Path, format: &str, populated: bool) -> PathBuf {
    let path = dir.join("target.git");
    let format_arg = format!("--object-format={format}");
    git(dir, &["init", "-q", "--bare", &format_arg, "target.git"]).await;
    if populated {
        let work = dir.join("work");
        std::fs::create_dir(&work).unwrap();
        commit_in_new_repo(&work, format).await;
        git(&work, &["push", "-q", &path.to_string_lossy(), "main"]).await;
    }
    path
}

async fn github_mirror(ctx: &AppContext, repo: &ResolvedRepo, target: &Path) -> access::ExternalMirror {
    let (mut settings, etag) = gitquarry_core::storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher)
        .await
        .unwrap();
    settings.mirror_extra_hosts.push("example.invalid".to_string());
    let _ = gitquarry_core::storage::settings::put_settings(
        ctx.backend().as_ref(),
        &settings,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
    let mut mirror = domain::create(
        ctx,
        &repo.uid,
        access::ExternalMirror {
            remote_url: "https://example.invalid/acme/target.git".to_string(),
            token: gitquarry_mirror_external::publish::MirrorToken::new(
                "ghp_OBJECT_FORMAT_FIXTURE_0123456789".to_string(),
            ),
            provider: access::ExternalMirrorProvider::GitHub,
            direction: access::SyncDirection::PushOnly,
            enabled: true,
            label: "github".to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    mirror.remote_url = target.to_string_lossy().to_string();
    store_as_is(ctx, repo, &mirror).await;
    mirror
}

/// Writes the mirror's record as given, past the validation that only lets a
/// real forge's URL in.
async fn store_as_is(ctx: &AppContext, repo: &ResolvedRepo, mirror: &access::ExternalMirror) {
    let mirrors = s3db::Collection::new_owned(format!("repos/{}/mirrors", repo.uid));
    let (_, etag) = domain::get(ctx, &repo.uid, &mirror.id).await.unwrap().unwrap();
    let cas = mirrors
        .put(ctx.backend().as_ref(), &ctx.cipher, &mirror.id, mirror, Some(&etag))
        .await
        .unwrap();
    assert_eq!(cas, gitquarry_core::storage::Cas::Ok);
}

fn refs_of(target: &Path) -> String {
    let out = std::process::Command::new("git")
        .args(["--git-dir", &target.to_string_lossy(), "for-each-ref"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The reported failure: GitHub refusing a SHA-256 push. Every sweep must
/// stop at the same clear `last_error`, with no push attempted, rather than
/// git's own message once per ref.
#[tokio::test]
async fn a_sha256_repo_is_not_pushed_to_an_empty_target_and_says_why() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let (repo, _sha) = sha256_source(&ctx).await;
    let target_dir = tempfile::tempdir().unwrap();
    let target = target(target_dir.path(), "sha1", false).await;
    let mirror = github_mirror(&ctx, &repo, &target).await;

    for _ in 0..2 {
        let err = sync_one_mirror_now(&ctx, &repo, &mirror).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("this repo uses sha256 object format and GitHub only accepts sha1"),
            "{err:#}"
        );
    }

    let (persisted, _) = domain::get(&ctx, &repo.uid, &mirror.id).await.unwrap().unwrap();
    let last_error = persisted.last_error.unwrap();
    assert!(
        last_error.contains("this repo uses sha256 object format and GitHub only accepts sha1"),
        "{last_error}"
    );
    assert!(persisted.ref_status.is_empty(), "{:?}", persisted.ref_status);
    assert!(persisted.last_synced.is_empty());
    assert_eq!(refs_of(&target), "");
}

#[tokio::test]
async fn a_sha256_repo_is_not_pushed_to_a_sha1_target_either() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let (repo, _sha) = sha256_source(&ctx).await;
    let target_dir = tempfile::tempdir().unwrap();
    let target = target(target_dir.path(), "sha1", true).await;
    let before = refs_of(&target);
    let mirror = github_mirror(&ctx, &repo, &target).await;

    let err = sync_one_mirror_now(&ctx, &repo, &mirror).await.unwrap_err();

    assert!(format!("{err:#}").contains("only accepts sha1"), "{err:#}");
    assert_eq!(refs_of(&target), before);
}

/// A target that already holds SHA-256 ids proves the forge takes them
/// (GitHub's preview, a self-hosted Forgejo), so the mirror runs as usual.
#[tokio::test]
async fn a_sha256_repo_is_pushed_to_a_target_that_is_sha256_too() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let (repo, sha) = sha256_source(&ctx).await;
    let target_dir = tempfile::tempdir().unwrap();
    let target = target(target_dir.path(), "sha256", true).await;
    git(
        &target,
        &[
            "--git-dir=.",
            "update-ref",
            "-m",
            "rename",
            "refs/heads/other",
            "refs/heads/main",
        ],
    )
    .await;
    git(&target, &["--git-dir=.", "update-ref", "-d", "refs/heads/main"]).await;
    let mirror = github_mirror(&ctx, &repo, &target).await;

    sync_one_mirror_now(&ctx, &repo, &mirror).await.unwrap();

    assert!(refs_of(&target).contains(&format!("{sha} commit\trefs/heads/main")));
}

//! What one sync run downloads from the remote, and how much: nothing for a
//! mirror that can't pull, and a bounded number of refs for one that can.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_mirror_external::engine::{SyncTrigger, sync_mirror_once};
use gitquarry_mirror_external::{access, domain};
use gitquarry_test_support::{Work, ctx, git, work_remote};
use std::io::Write;
use std::path::Path;

async fn mirror_to(
    ctx: &AppContext,
    repo: &ResolvedRepo,
    target: &Path,
    direction: access::SyncDirection,
) -> access::ExternalMirror {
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
            token: gitquarry_mirror_external::publish::MirrorToken::new("t".to_string()),
            enabled: true,
            direction,
            label: "target".to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    // A local path: `domain::create` refuses one, the sync takes it.
    mirror.remote_url = target.to_string_lossy().to_string();
    mirror
}

fn has_object(git_dir: &Path, sha: &str) -> bool {
    std::process::Command::new("git")
        .env("GIT_DIR", git_dir)
        .args(["cat-file", "-e", sha])
        .status()
        .unwrap()
        .success()
}

/// A bare repo with `count` branches `refs/heads/bNNN`, each on a root
/// commit of its own.
fn bare_repo_with_branches(dir: &Path, count: usize) -> std::path::PathBuf {
    let bare = dir.join("target.git");
    std::fs::create_dir_all(&bare).unwrap();
    let init = std::process::Command::new("git")
        .args(["init", "--quiet", "--bare"])
        .arg(&bare)
        .status()
        .unwrap();
    assert!(init.success());
    let mut script = String::new();
    for i in 0..count {
        let message = format!("c{i}\n");
        script.push_str(&format!(
            "commit refs/heads/b{i:03}\ncommitter T <t@example.com> 0 +0000\ndata {}\n{message}\n",
            message.len()
        ));
    }
    let mut child = std::process::Command::new("git")
        .env("GIT_DIR", &bare)
        .args(["fast-import", "--quiet"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(script.as_bytes()).unwrap();
    assert!(child.wait().unwrap().success());
    bare
}

#[tokio::test]
async fn a_push_only_mirror_downloads_nothing_from_the_remote() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let repo = gitquarry_test_support::repo(&ctx, "alice/source").await;
    let work = Work::new().await;
    work.commit(&[("f.txt", "local\n")], "local\n").await;
    work.push(&repo, "refs/heads/main").await;

    // The remote's `main` shares nothing with the local one, and it has a
    // branch the local side never had.
    let target_dir = tempfile::tempdir().unwrap();
    let target = bare_repo_with_branches(target_dir.path(), 1);
    let theirs = git(&target, &["rev-parse", "refs/heads/b000"]).await;
    git(&target, &["update-ref", "refs/heads/main", &theirs]).await;

    let mirror = mirror_to(&ctx, &repo, &target, access::SyncDirection::PushOnly).await;
    let report = sync_mirror_once(&ctx, &repo, &mirror, SyncTrigger::Sweep)
        .await
        .unwrap();

    let served = ctx.open_mirror(&repo).await.unwrap();
    assert!(
        !has_object(&served.path, &theirs),
        "a push-only mirror fetched the remote's history"
    );
    // Never a fast-forward push without the remote's tip, and never forced
    // over a remote that may only be ahead.
    assert_eq!(report.diverged, ["refs/heads/main"]);
    assert_eq!((report.pushed, report.pulled), (0, 0));
    assert_eq!(git(&target, &["rev-parse", "refs/heads/main"]).await, theirs);
}

#[tokio::test]
async fn a_run_fetches_a_bounded_number_of_refs_and_the_next_one_the_rest() {
    let root = tempfile::tempdir().unwrap();
    let ctx = ctx(root.path());
    let repo = gitquarry_test_support::repo(&ctx, "alice/source").await;
    {
        ctx.open_mirror(&repo).await.unwrap();
    }
    let target_dir = tempfile::tempdir().unwrap();
    let target = bare_repo_with_branches(target_dir.path(), 300);
    let mirror = mirror_to(&ctx, &repo, &target, access::SyncDirection::PullOnly).await;

    let first = sync_mirror_once(&ctx, &repo, &mirror, SyncTrigger::Sweep)
        .await
        .unwrap();
    assert_eq!(first.pulled, 256);
    assert_eq!(first.errors.len(), 44);
    assert!(
        first.errors.iter().all(|(_, e)| e.contains("deferred")),
        "{:?}",
        first.errors
    );

    let (mut mirror, _) = domain::get(&ctx, &repo.uid, &mirror.id).await.unwrap().unwrap();
    mirror.remote_url = target.to_string_lossy().to_string();
    let second = sync_mirror_once(&ctx, &repo, &mirror, SyncTrigger::Sweep)
        .await
        .unwrap();
    assert_eq!(second.pulled, 44);
    assert_eq!(second.failure_summary(), None);
    let (manifest, _) = repo.remote.get_manifest().await.unwrap();
    assert_eq!(manifest.refs.len(), 300);
}

/// The operator's limit reaches the sync, which says why the branch isn't there,
/// and a later run with more memory brings it.
#[tokio::test]
async fn a_pull_over_the_configured_memory_fails_and_says_which_key_limits_it() {
    let root = tempfile::tempdir().unwrap();
    let mut ctx = ctx(root.path());
    let repo = gitquarry_test_support::repo(&ctx, "alice/source").await;
    let work = Work::new().await;
    let big: Vec<(String, String)> = (0..6)
        .map(|n| (format!("big{n}"), n.to_string().repeat(128 << 20)))
        .collect();
    let files: Vec<(&str, &str)> = big.iter().map(|(name, text)| (name.as_str(), text.as_str())).collect();
    work.commit(&files, "big").await;
    let url = format!("{}/acme/demo", work_remote(&work).await);
    let mirror = mirror_to(&ctx, &repo, Path::new(&url), access::SyncDirection::PullOnly).await;
    let (mut settings, etag) = gitquarry_core::storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher)
        .await
        .unwrap();
    settings.mirror_extra_hosts.push("http://127.0.0.1".to_string());
    let _ = gitquarry_core::storage::settings::put_settings(
        ctx.backend().as_ref(),
        &settings,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();

    ctx.mirror_pack_memory = Some(64 << 20);
    let limited = sync_mirror_once(&ctx, &repo, &mirror, SyncTrigger::Sweep)
        .await
        .unwrap();
    assert_eq!(limited.pulled, 0);
    assert_eq!(limited.errors.len(), 1, "{:?}", limited.errors);
    let (name, error) = &limited.errors[0];
    assert_eq!(name, "refs/heads/main");
    assert!(error.contains("pack_max_memory_mib"), "{error}");

    ctx.mirror_pack_memory = None;
    let unlimited = sync_mirror_once(&ctx, &repo, &mirror, SyncTrigger::Sweep)
        .await
        .unwrap();
    assert_eq!(unlimited.pulled, 1, "{:?}", unlimited.errors);
}

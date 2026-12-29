//! The real binary's `gitquarry mirror diff` and `gitquarry mirror force`
//! (#297) over a repo whose `main` (the default branch) and `dev` both
//! diverged from a plain bare repo standing in for the forge: each side has
//! one commit of its own on each branch, on top of a shared base.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::crypto::bootstrap;
use gitquarry_mirror_external::access::ExternalMirror;
use gitquarry_mirror_external::domain;
use gitquarry_mirror_external::force::list_forced;
use gitquarry_test_support::{Work, ctx, git};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

const PASSPHRASE: &str = "hunter2";
const REPO: &str = "alice/diverged";
const MAIN: &str = "refs/heads/main";
const DEV: &str = "refs/heads/dev";
const TOKEN: &str = "test-token-297";

async fn instance(dir: &Path, mirrors: &str) -> AppContext {
    let base = ctx(dir);
    let cipher = bootstrap::get_or_create_cipher(base.backend.as_ref(), PASSPHRASE)
        .await
        .unwrap();
    AppContext {
        cipher: Arc::new(cipher),
        mirrors_root: dir.join(mirrors),
        ..base
    }
}

async fn resolve(ctx: &AppContext) -> ResolvedRepo {
    ctx.resolve_repo(REPO).await.unwrap().unwrap()
}

struct Fixture {
    dir: tempfile::TempDir,
    config: PathBuf,
    mirror_id: String,
    target: PathBuf,
    base: String,
    local_main: String,
    remote_main: String,
    local_dev: String,
    remote_dev: String,
    _work: Work,
    _target_dir: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("gitquarry.toml");
        gitquarry_test_support::private_file::write_private(
            &config,
            format!(
                "[buckets.main]\ndriver = \"local\"\nengine = \"redb\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n",
                dir.path().join("bucket").to_string_lossy()
            ),
        )
        .unwrap();
        let ctx = instance(dir.path(), "mirrors").await;
        let repo = gitquarry_test_support::repo(&ctx, REPO).await;
        let work = Work::new().await;
        let base = work.commit(&[("f.txt", "base\n")], "base").await;
        git(work.path(), &["branch", "dev"]).await;

        let target_dir = tempfile::tempdir().unwrap();
        let target = target_dir.path().join("target.git");
        git(
            target_dir.path(),
            &["clone", "-q", "--bare", &work.path().to_string_lossy(), "target.git"],
        )
        .await;
        let remote_work = target_dir.path().join("remote-work");
        git(
            target_dir.path(),
            &["clone", "-q", &target.to_string_lossy(), "remote-work"],
        )
        .await;
        let mut remote = Vec::new();
        for branch in ["main", "dev"] {
            git(
                &remote_work,
                &["checkout", "-q", "-B", branch, &format!("origin/{branch}")],
            )
            .await;
            std::fs::write(remote_work.join("r.txt"), format!("remote only {branch}\n")).unwrap();
            git(&remote_work, &["add", "-A"]).await;
            git(&remote_work, &["commit", "-q", "-m", &format!("remote {branch}")]).await;
            git(
                &remote_work,
                &["push", "-q", "origin", &format!("HEAD:refs/heads/{branch}")],
            )
            .await;
            remote.push(git(&remote_work, &["rev-parse", "HEAD"]).await);
        }

        git(work.path(), &["checkout", "-q", "dev"]).await;
        let local_dev = work.commit(&[("f.txt", "local dev\n")], "local dev").await;
        git(work.path(), &["checkout", "-q", "main"]).await;
        let local_main = work.commit(&[("f.txt", "local main\n")], "local main").await;
        work.push(&repo, MAIN).await;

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
        let created = domain::create(
            &ctx,
            &repo.uid,
            ExternalMirror {
                remote_url: "https://example.invalid/acme/target.git".to_string(),
                token: gitquarry_mirror_external::publish::MirrorToken::new(TOKEN.to_string()),
                enabled: true,
                label: "target".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        // The stored URL must be https; the bare repo is swapped in under the
        // same record so the binary reads it from the bucket.
        let (stored, etag) = domain::get(&ctx, &repo.uid, &created.id).await.unwrap().unwrap();
        let _ = s3db::Collection::new_owned(format!(
            "{}/{}/mirrors",
            gitquarry_core::storage::REPOS_PREFIX,
            repo.uid
        ))
        .put(
            ctx.backend().as_ref(),
            &ctx.cipher,
            &created.id,
            &ExternalMirror {
                remote_url: target.to_string_lossy().to_string(),
                ..stored
            },
            Some(etag.as_str()),
        )
        .await
        .unwrap();

        let [remote_main, remote_dev]: [String; 2] = remote.try_into().unwrap();
        Fixture {
            dir,
            config,
            mirror_id: created.id,
            target,
            base,
            local_main,
            remote_main,
            local_dev,
            remote_dev,
            _work: work,
            _target_dir: target_dir,
        }
    }

    /// The binary's output; no run may print the mirror's token.
    fn run(&self, args: &[&str]) -> Output {
        let out = Command::new(env!("CARGO_BIN_EXE_gitquarry"))
            .arg("mirror")
            .args(args)
            .args(["--repo", REPO, "--mirror", &self.mirror_id])
            .env("GITQUARRY_CONFIG", &self.config)
            .output()
            .unwrap();
        for stream in [&out.stdout, &out.stderr] {
            assert!(!String::from_utf8_lossy(stream).contains(TOKEN));
        }
        out
    }

    fn force(&self, ref_name: &str, direction: &str, extra: &[&str]) -> Output {
        let mut args = vec!["force", "--ref", ref_name, "--direction", direction];
        args.extend(extra);
        self.run(&args)
    }

    async fn local(&self, ref_name: &str) -> Option<String> {
        let ctx = instance(self.dir.path(), "mirrors-state").await;
        let (manifest, _etag) = resolve(&ctx).await.remote.get_manifest().await.unwrap();
        manifest.refs.get(ref_name).cloned()
    }

    async fn remote(&self, ref_name: &str) -> String {
        git(&self.target, &["rev-parse", ref_name]).await
    }

    async fn records(&self) -> usize {
        let ctx = instance(self.dir.path(), "mirrors-records").await;
        let repo = resolve(&ctx).await;
        list_forced(&ctx, &repo.uid, &self.mirror_id).await.unwrap().len()
    }

    /// Nothing was overwritten, nothing recorded.
    async fn untouched(&self) {
        assert_eq!(self.local(MAIN).await.as_deref(), Some(self.local_main.as_str()));
        assert_eq!(self.local(DEV).await.as_deref(), Some(self.local_dev.as_str()));
        assert_eq!(self.remote(MAIN).await, self.remote_main);
        assert_eq!(self.remote(DEV).await, self.remote_dev);
        assert_eq!(self.records().await, 0);
    }
}

fn text(stream: &[u8]) -> String {
    String::from_utf8_lossy(stream).into_owned()
}

fn refused(out: &Output, needle: &str) {
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stdout));
    assert!(out.stdout.is_empty(), "{}", text(&out.stdout));
    let stderr = text(&out.stderr);
    assert!(stderr.contains(needle), "{needle:?} not in {stderr}");
}

#[tokio::test]
async fn diff_shows_the_base_the_commits_and_the_files_of_each_side() {
    let f = Fixture::new().await;

    let out = f.run(&["diff", "--ref", MAIN]);

    assert!(out.status.success(), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    for expected in [
        format!("local: {}", f.local_main),
        format!("remote: {}", f.remote_main),
        format!("merge base: {}", f.base),
        "local commits (1 in total):".to_string(),
        "remote commits (1 in total):".to_string(),
        "local main".to_string(),
        "remote main".to_string(),
        "M f.txt".to_string(),
        "A r.txt".to_string(),
    ] {
        assert!(stdout.contains(&expected), "{expected:?} not in {stdout}");
    }
    f.untouched().await;
}

#[tokio::test]
async fn diff_with_a_file_shows_its_patch_on_each_side() {
    let f = Fixture::new().await;

    let out = f.run(&["diff", "--ref", DEV, "--file", "r.txt"]);

    assert!(out.status.success(), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(stdout.contains("== local r.txt"), "{stdout}");
    assert!(stdout.contains("(this side didn't change that path)"), "{stdout}");
    assert!(stdout.contains("== remote r.txt"), "{stdout}");
    assert!(stdout.contains("+remote only dev"), "{stdout}");
}

#[tokio::test]
async fn diff_of_a_ref_the_remote_lacks_fails() {
    let f = Fixture::new().await;

    let out = f.run(&["diff", "--ref", "refs/heads/nope"]);

    refused(&out, "no such ref");
}

#[tokio::test]
async fn a_force_without_apply_only_previews_either_way() {
    let f = Fixture::new().await;
    for direction in ["remote", "local"] {
        let out = f.force(DEV, direction, &[]);

        assert!(out.status.success(), "{}", text(&out.stderr));
        let stdout = text(&out.stdout);
        assert!(stdout.contains("preview only"), "{stdout}");
        assert!(stdout.contains("would lose 1 commit(s)"), "{stdout}");
        let (side, from, to) = match direction {
            "remote" => ("remote", &f.remote_dev, &f.local_dev),
            _ => ("local", &f.local_dev, &f.remote_dev),
        };
        assert!(
            stdout.contains(&format!("the {side} ref {DEV} would go from {from} to {to}")),
            "{stdout}"
        );
        f.untouched().await;
    }
}

#[tokio::test]
async fn direction_remote_overwrites_the_remote_with_the_local_ref() {
    let f = Fixture::new().await;

    let out = f.force(DEV, "remote", &["--apply", "--confirm-ref", DEV]);

    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(text(&out.stdout).contains("forced: remote"), "{}", text(&out.stdout));
    assert_eq!(f.remote(DEV).await, f.local_dev);
    assert_eq!(f.local(DEV).await.as_deref(), Some(f.local_dev.as_str()));
    assert_eq!(f.remote(MAIN).await, f.remote_main);
    assert_eq!(f.records().await, 1);
}

#[tokio::test]
async fn direction_local_overwrites_this_repos_ref_with_the_remote_one() {
    let f = Fixture::new().await;

    let out = f.force(DEV, "local", &["--apply", "--confirm-ref", DEV]);

    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(text(&out.stdout).contains("forced: local"), "{}", text(&out.stdout));
    assert_eq!(f.local(DEV).await.as_deref(), Some(f.remote_dev.as_str()));
    assert_eq!(f.remote(DEV).await, f.remote_dev);
    assert_eq!(f.local(MAIN).await.as_deref(), Some(f.local_main.as_str()));
    assert_eq!(f.records().await, 1);
}

#[tokio::test]
async fn an_apply_without_the_exact_ref_name_changes_nothing() {
    let f = Fixture::new().await;
    for confirm in [&[][..], &["--confirm-ref", "dev"], &["--confirm-ref", MAIN]] {
        let mut extra = vec!["--apply"];
        extra.extend(confirm);

        let out = f.force(DEV, "remote", &extra);

        refused(&out, "--confirm-ref");
    }
    f.untouched().await;
}

#[tokio::test]
async fn the_default_branch_needs_confirm_head() {
    let f = Fixture::new().await;

    let out = f.force(MAIN, "remote", &["--apply", "--confirm-ref", MAIN]);

    refused(&out, "default branch needs its own confirmation");
    f.untouched().await;

    let out = f.force(MAIN, "remote", &["--apply", "--confirm-ref", MAIN, "--confirm-head"]);

    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(f.remote(MAIN).await, f.local_main);
}

#[tokio::test]
async fn a_protected_branch_is_never_forced() {
    let f = Fixture::new().await;
    {
        let ctx = instance(f.dir.path(), "mirrors-protect").await;
        let repo = resolve(&ctx).await;
        let (mut config, etag) = repo.remote.get_repo_config().await.unwrap();
        config.protected_branches.insert("dev".to_string());
        let _ = gitquarry_core::storage::settings::put_repo_config(
            ctx.backend().as_ref(),
            repo.uid.as_str(),
            &config,
            etag.as_deref(),
            &ctx.cipher,
        )
        .await
        .unwrap();
    }

    for direction in ["remote", "local"] {
        let out = f.force(DEV, direction, &["--apply", "--confirm-ref", DEV]);

        refused(&out, "protected branch or tag is never forced");
    }
    f.untouched().await;
}

#[tokio::test]
async fn bad_arguments_exit_non_zero() {
    let f = Fixture::new().await;
    for args in [
        &["force", "--ref", DEV][..],
        &["force", "--ref", DEV, "--direction", "both"],
        &["force", "--ref", DEV, "--direction", "remote", "--confirm-ref", DEV],
        &["force", "--ref", "main", "--direction", "remote"],
        &["diff", "--ref", DEV, "--direction", "remote"],
    ] {
        let out = f.run(args);

        assert_eq!(out.status.code(), Some(1), "{args:?}");
    }
    f.untouched().await;
}

#[tokio::test]
async fn an_archived_repo_is_forced_neither_way() {
    let f = Fixture::new().await;
    {
        let ctx = instance(f.dir.path(), "mirrors-archive").await;
        gitquarry_test_support::set_archived(&ctx, &resolve(&ctx).await, true).await;
    }
    for direction in ["remote", "local"] {
        for extra in [&[][..], &["--apply", "--confirm-ref", DEV]] {
            refused(&f.force(DEV, direction, extra), "unarchive it first");
        }
    }
    f.untouched().await;
}

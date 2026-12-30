//! Snapshot publish runs end to end: real private history pushed into a real
//! repo, published into a plain bare repo standing in for the public forge.
//! The cases are the ones that leak, or rewrite somebody's public history,
//! when the run gets its order wrong.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_mirror_external::access::RefSyncStatus;
use gitquarry_mirror_external::publish::filter::{FilterConfig, FilterMode};
use gitquarry_mirror_external::publish::log::{self, RunOutcome};
use gitquarry_mirror_external::publish::preview::{PublicSide, RefPreview, preview};
use gitquarry_mirror_external::publish::run::{publish_mirror_now, publish_repo_mirrors};
use gitquarry_mirror_external::publish::{self, MirrorToken, PublishMirror, Publisher, UnmappedPolicy};
use gitquarry_test_support::interrupted::{archived_meanwhile, changed_meanwhile, deleted_meanwhile};
use gitquarry_test_support::{Work, ctx, git, set_archived};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const MIT: &str = "SPDX-License-Identifier: MIT\n\nPermission is hereby granted...\n";
const TOKEN: &str = "s3cr3t-publish-token";
/// Content that must never reach the public side, in any object.
const PRIVATE: &str = "internal-only: customer acme pays 42\n";

struct Fixture {
    _root: tempfile::TempDir,
    _public_dir: tempfile::TempDir,
    ctx: AppContext,
    repo: ResolvedRepo,
    work: Work,
    public: PathBuf,
    mirror: PublishMirror,
}

impl Fixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let ctx = ctx(root.path());
        let repo = gitquarry_test_support::repo(&ctx, "alice/private").await;
        let public_dir = tempfile::tempdir().unwrap();
        let public = public_dir.path().join("public.git");
        std::fs::create_dir_all(&public).unwrap();
        git(&public, &["init", "--quiet", "--bare"]).await;

        allow_host(&ctx, "example.invalid").await;
        let wanted = PublishMirror {
            label: "public".to_string(),
            remote_url: "https://example.invalid/acme/public.git".to_string(),
            token: MirrorToken::new(TOKEN.to_string()),
            publisher: Some(Publisher {
                name: "Acme Publisher".to_string(),
                email: "publish@acme.example".to_string(),
            }),
            filter: FilterConfig {
                mode: FilterMode::Exclude,
                exclude: vec!["deploy/**".to_string()],
                ..Default::default()
            },
            publish_branches: ["main".to_string()].into(),
            unmapped: UnmappedPolicy::Passthrough,
            ..Default::default()
        };
        let mirror = crate::create_at(&ctx, &repo.uid, wanted, &public).await;
        Self {
            _root: root,
            _public_dir: public_dir,
            ctx,
            repo,
            work: Work::new().await,
            public,
            mirror,
        }
    }

    async fn publish(&self) -> anyhow::Result<log::PublishRun> {
        self.work.push(&self.repo, "refs/heads/main").await;
        publish_mirror_now(&self.ctx, &self.repo, &self.mirror).await
    }

    async fn public_head(&self) -> Option<String> {
        public_ref(&self.public, "refs/heads/main").await
    }

    /// Stores the mirror as the test left it.
    async fn store(&self) {
        crate::store(&self.ctx, &self.repo.uid, &self.mirror).await;
    }

    async fn log(&self) -> log::PublishLog {
        log::get(&self.ctx, &self.repo.uid, &self.mirror.id).await.unwrap()
    }
}

async fn previewed_main(fx: &Fixture) -> RefPreview {
    let mut preview = preview(&fx.ctx, &fx.repo, &fx.mirror).await.unwrap();
    assert_eq!(preview.refs.len(), 1, "{:?}", preview.refs);
    preview.refs.remove(0)
}

async fn allow_host(ctx: &AppContext, host: &str) {
    let (mut settings, etag) = gitquarry_core::storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher)
        .await
        .unwrap();
    settings.mirror_extra_hosts.push(host.to_string());
    let _ = gitquarry_core::storage::settings::put_settings(
        ctx.backend().as_ref(),
        &settings,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
}

async fn public_ref(public: &Path, name: &str) -> Option<String> {
    let out = git(public, &["for-each-ref", "--format=%(objectname)", name]).await;
    (!out.is_empty()).then_some(out)
}

/// Every object id in `repo`, reachable or not.
async fn all_objects(repo: &Path) -> Vec<String> {
    git(
        repo,
        &["cat-file", "--batch-all-objects", "--batch-check=%(objectname)"],
    )
    .await
    .lines()
    .map(str::to_string)
    .collect()
}

/// Fails if any object of `repo`, of any type, contains `needle`.
async fn assert_nowhere(repo: &Path, needle: &str) {
    for oid in all_objects(repo).await {
        let kind = git(repo, &["cat-file", "-t", &oid]).await;
        let body = git(repo, &["cat-file", &kind, &oid]).await;
        assert!(!body.contains(needle), "{kind} {oid} carries private content: {body}");
    }
}

async fn start(fx: &Fixture) -> String {
    fx.work
        .commit(
            &[
                ("LICENSE", MIT),
                ("src/main.rs", "fn main() {}\n"),
                ("deploy/prod.env", PRIVATE),
            ],
            "start\n",
        )
        .await
}

#[tokio::test]
async fn a_failing_gate_leaves_the_remote_untouched() {
    let fx = Fixture::new().await;
    fx.work
        .commit(
            &[("src/main.rs", "fn main() {}\n"), ("deploy/prod.env", PRIVATE)],
            "no licence\n",
        )
        .await;

    let err = fx.publish().await.unwrap_err();

    assert!(err.to_string().contains("blocked by the gates"), "{err:#}");
    assert!(err.to_string().contains("License"), "{err:#}");
    assert_eq!(fx.public_head().await, None);
    assert!(all_objects(&fx.public).await.is_empty(), "not even an object was sent");
    let log = fx.log().await;
    assert_eq!(log.runs[0].outcome, RunOutcome::Blocked);
    assert!(log.heads.is_empty() && log.pending.is_empty());
    assert!(matches!(
        log.ref_status.get("refs/heads/main"),
        Some(RefSyncStatus::Error(_))
    ));
}

#[tokio::test]
async fn an_excluded_blob_never_exists_in_the_remote_across_publishes() {
    let fx = Fixture::new().await;
    start(&fx).await;
    // Refs that must never be a source or a target, whatever they hold.
    let head = git(fx.work.path(), &["rev-parse", "HEAD"]).await;
    git(fx.work.path(), &["update-ref", "refs/merge-requests/1/head", &head]).await;
    git(fx.work.path(), &["update-ref", "refs/notes/commits", &head]).await;
    git(fx.work.path(), &["branch", "fix/acme-corp-outage", &head]).await;
    let first = fx.publish().await.unwrap();
    assert_eq!(first.outcome, RunOutcome::Published);

    fx.work
        .commit(
            &[
                ("src/main.rs", "fn main() { run() }\n"),
                ("deploy/prod.env", "internal-only: acme renewed\n"),
            ],
            "second\n",
        )
        .await;
    fx.publish().await.unwrap();

    let refs = git(&fx.public, &["for-each-ref", "--format=%(refname)"]).await;
    assert_eq!(refs, "refs/heads/main");
    let excluded = git(fx.work.path(), &["rev-parse", "HEAD~1:deploy/prod.env"]).await;
    let objects = all_objects(&fx.public).await;
    assert!(!objects.contains(&excluded), "{objects:?}");
    assert_nowhere(&fx.public, "internal-only").await;
    assert_nowhere(&fx.public, "deploy").await;
    let published = git(&fx.public, &["rev-list", "--objects", "refs/heads/main"]).await;
    assert!(!published.contains("deploy"), "{published}");
    // No private commit id and no private message on the public side.
    assert_nowhere(&fx.public, &head).await;
    assert_nowhere(&fx.public, "start").await;
}

#[tokio::test]
async fn an_unchanged_tree_publishes_nothing_the_second_time() {
    let fx = Fixture::new().await;
    start(&fx).await;
    fx.publish().await.unwrap();
    let published = fx.public_head().await.unwrap();
    let objects = all_objects(&fx.public).await;

    let again = fx.publish().await.unwrap();
    // A private commit that only touches excluded paths changes nothing
    // public either.
    fx.work
        .commit(&[("deploy/prod.env", "internal-only: rotated\n")], "rotate\n")
        .await;
    let after_private_only = fx.publish().await.unwrap();

    assert_eq!(again.outcome, RunOutcome::Unchanged);
    assert_eq!(after_private_only.outcome, RunOutcome::Unchanged);
    assert_eq!(fx.public_head().await.as_deref(), Some(published.as_str()));
    assert_eq!(all_objects(&fx.public).await.len(), objects.len());
    let log = fx.log().await;
    assert_eq!(log.runs.len(), 3);
    assert_eq!(log.runs[0].refs[0].public_head.as_deref(), Some(published.as_str()));
    assert_eq!(log.ref_status.get("refs/heads/main"), Some(&RefSyncStatus::InSync));
}

#[tokio::test]
async fn a_changed_tree_publishes_one_fast_forward_child() {
    let fx = Fixture::new().await;
    start(&fx).await;
    fx.publish().await.unwrap();
    let first = fx.public_head().await.unwrap();

    fx.work
        .commit(&[("src/lib.rs", "pub fn run() {}\n")], "add lib\n")
        .await;
    fx.work
        .commit(&[("src/main.rs", "fn main() { run() }\n")], "use lib\n")
        .await;
    let run = fx.publish().await.unwrap();

    let second = fx.public_head().await.unwrap();
    assert_eq!(run.outcome, RunOutcome::Published);
    assert_eq!(run.refs[0].previous_public_head.as_deref(), Some(first.as_str()));
    assert_eq!(run.refs[0].public_head.as_deref(), Some(second.as_str()));
    assert_eq!(git(&fx.public, &["rev-parse", &format!("{second}^")]).await, first);
    assert_eq!(
        git(&fx.public, &["rev-list", "--count", &second]).await,
        "2",
        "one commit per publish, however many private commits"
    );
    let files = git(&fx.public, &["ls-tree", "-r", "--name-only", &second]).await;
    assert_eq!(files, "LICENSE\nsrc/lib.rs\nsrc/main.rs");
    let author = git(&fx.public, &["log", "-1", "--format=%an <%ae>|%cn <%ce>|%s", &second]).await;
    assert_eq!(
        author,
        "Acme Publisher <publish@acme.example>|Acme Publisher <publish@acme.example>|Publish snapshot of main"
    );
    assert_eq!(run.refs[0].published_files, 3);
    assert_eq!(run.refs[0].excluded_entries, 1);
}

#[tokio::test]
async fn a_public_branch_moved_by_somebody_else_is_an_error_and_never_forced() {
    let fx = Fixture::new().await;
    start(&fx).await;
    fx.publish().await.unwrap();
    // An out-of-band rewrite of the public branch, onto unrelated history.
    let other = Work::new().await;
    let foreign = other.commit(&[("README", "somebody else\n")], "elsewhere\n").await;
    git(
        other.path(),
        &[
            "push",
            "-q",
            "--force",
            &fx.public.to_string_lossy(),
            "HEAD:refs/heads/main",
        ],
    )
    .await;
    git(&fx.public, &["config", "receive.denyNonFastForwards", "true"]).await;

    fx.work
        .commit(&[("src/main.rs", "fn main() { changed() }\n")], "change\n")
        .await;
    let err = fx.publish().await.unwrap_err();

    assert!(err.to_string().contains("didn't publish"), "{err:#}");
    assert_eq!(fx.public_head().await.as_deref(), Some(foreign.as_str()));
    let log = fx.log().await;
    assert_eq!(log.runs[0].outcome, RunOutcome::Diverged);
    assert_eq!(log.ref_status.get("refs/heads/main"), Some(&RefSyncStatus::Diverged));
}

#[tokio::test]
async fn a_first_publish_into_a_branch_with_history_is_refused() {
    let fx = Fixture::new().await;
    let other = Work::new().await;
    let existing = other.commit(&[("README", "created by the forge\n")], "init\n").await;
    git(
        other.path(),
        &["push", "-q", &fx.public.to_string_lossy(), "HEAD:refs/heads/main"],
    )
    .await;
    start(&fx).await;

    let err = fx.publish().await.unwrap_err();

    assert!(err.to_string().contains("didn't publish"), "{err:#}");
    assert_eq!(fx.public_head().await.as_deref(), Some(existing.as_str()));
}

#[tokio::test]
async fn a_remote_that_rejects_the_push_is_an_error_and_nothing_is_recorded_as_published() {
    let fx = Fixture::new().await;
    start(&fx).await;
    fx.publish().await.unwrap();
    let first = fx.public_head().await.unwrap();
    let hook = fx.public.join("hooks").join("pre-receive");
    std::fs::write(&hook, "#!/bin/sh\necho 'rejected by policy' >&2\nexit 1\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fx.work
        .commit(&[("src/main.rs", "fn main() { changed() }\n")], "change\n")
        .await;
    let err = fx.publish().await.unwrap_err();

    assert!(err.to_string().contains("rejected"), "{err:#}");
    assert_eq!(fx.public_head().await.as_deref(), Some(first.as_str()));
    let log = fx.log().await;
    assert_eq!(log.runs[0].outcome, RunOutcome::Failed);
    assert_eq!(
        log.heads["refs/heads/main"].commit, first,
        "the head the next run builds on"
    );

    std::fs::remove_file(&hook).unwrap();
    let retried = fx.publish().await.unwrap();
    assert_eq!(retried.outcome, RunOutcome::Published);
    let second = fx.public_head().await.unwrap();
    assert_eq!(git(&fx.public, &["rev-parse", &format!("{second}^")]).await, first);
}

#[tokio::test]
async fn the_token_never_shows_in_an_error_or_a_run_record() {
    let mut fx = Fixture::new().await;
    start(&fx).await;
    fx.mirror.remote_url = fx.public.with_file_name("nowhere.git").to_string_lossy().to_string();
    fx.store().await;
    fx.work.push(&fx.repo, "refs/heads/main").await;

    let err = publish_mirror_now(&fx.ctx, &fx.repo, &fx.mirror).await.unwrap_err();

    assert!(!format!("{err:#} {err:?}").contains(TOKEN), "{err:#}");
    let log = fx.log().await;
    assert!(log.last_error.is_some());
    assert!(!format!("{log:?}").contains(TOKEN));
    assert!(!format!("{:?}", fx.mirror).contains(TOKEN), "Debug redacts the token");
    let stored = publish::get(&fx.ctx, &fx.repo.uid, &fx.mirror.id)
        .await
        .unwrap()
        .unwrap()
        .0;
    assert_eq!(stored.token.expose(), TOKEN, "stored for the push, sealed by s3db");
}

#[tokio::test]
async fn a_mirror_without_a_publisher_is_blocked_before_any_push() {
    let mut fx = Fixture::new().await;
    start(&fx).await;
    fx.mirror.publisher = None;
    fx.store().await;
    fx.work.push(&fx.repo, "refs/heads/main").await;

    let err = publish_mirror_now(&fx.ctx, &fx.repo, &fx.mirror).await.unwrap_err();

    assert!(err.to_string().contains("Identity"), "{err:#}");
    assert_eq!(fx.public_head().await, None);
}

#[tokio::test]
async fn the_preview_shows_the_sha_the_next_publish_pushes() {
    let fx = Fixture::new().await;
    start(&fx).await;
    fx.work.push(&fx.repo, "refs/heads/main").await;
    let first_preview = previewed_main(&fx).await;
    fx.publish().await.unwrap();
    let first = fx.public_head().await.unwrap();
    assert_eq!(first_preview.public_head.as_deref(), Some(first.as_str()));
    assert!(!first_preview.unchanged);
    assert_eq!(first_preview.published_commits, 1);

    let unchanged = previewed_main(&fx).await;
    assert_eq!(unchanged.public_head.as_deref(), Some(first.as_str()));
    assert!(unchanged.unchanged);
    assert_eq!(unchanged.published_commits, 0);

    fx.work
        .commit(&[("src/lib.rs", "pub fn run() {}\n")], "add lib\n")
        .await;
    fx.work.push(&fx.repo, "refs/heads/main").await;
    let second_preview = previewed_main(&fx).await;
    assert!(!second_preview.unchanged);
    fx.publish().await.unwrap();
    let second = fx.public_head().await.unwrap();
    assert_ne!(second, first);
    assert_eq!(second_preview.public_head.as_deref(), Some(second.as_str()));
}

/// The verdict of a dry run, and whether the run that follows it publishes.
async fn preview_and_run(fx: &Fixture) -> (bool, anyhow::Result<log::PublishRun>) {
    fx.work.push(&fx.repo, "refs/heads/main").await;
    fx.store().await;
    let passed = preview(&fx.ctx, &fx.repo, &fx.mirror).await.unwrap().passed();
    (passed, publish_mirror_now(&fx.ctx, &fx.repo, &fx.mirror).await)
}

#[tokio::test]
async fn a_snapshot_preview_passes_what_a_run_accepts_whatever_history_holds() {
    let mut fx = Fixture::new().await;
    fx.mirror.unmapped = UnmappedPolicy::Block;
    fx.work
        .commit(
            &[("LICENSE", MIT), ("config.py", "aws = \"AKIAABCDEFGHIJKLMNOP\"\n")],
            "start AKIAABCDEFGHIJKLMNOP\n",
        )
        .await;
    // The old content also lived under `deploy/`, but the head holds neither.
    fx.work
        .commit(&[("deploy/copy.py", "aws = \"AKIAABCDEFGHIJKLMNOP\"\n")], "copy\n")
        .await;
    std::fs::remove_file(fx.work.path().join("config.py")).unwrap();
    std::fs::remove_file(fx.work.path().join("deploy/copy.py")).unwrap();
    fx.work.commit(&[], "drop both\n").await;

    let (passed, run) = preview_and_run(&fx).await;

    assert_eq!(run.unwrap().outcome, RunOutcome::Published);
    assert!(passed);
}

#[tokio::test]
async fn a_snapshot_preview_without_a_publisher_blocks_like_the_run() {
    let mut fx = Fixture::new().await;
    fx.mirror.publisher = None;
    start(&fx).await;

    let (passed, run) = preview_and_run(&fx).await;

    assert!(run.is_err());
    assert!(!passed);
}

/// `main` and an unrelated `dev`, the latter excluding under `deploy/` a
/// content that `main` publishes.
async fn two_branches(fx: &mut Fixture, content: &str) {
    fx.mirror.publish_branches = ["main".to_string(), "dev".to_string()].into();
    fx.work
        .commit(&[("LICENSE", MIT), ("src/a.txt", content)], "main\n")
        .await;
    let dir = fx.work.path();
    git(dir, &["checkout", "-q", "--orphan", "dev"]).await;
    git(dir, &["rm", "-qrf", "."]).await;
    fx.work
        .commit(&[("LICENSE", MIT), ("deploy/a.txt", content)], "dev\n")
        .await;
    fx.work.push(&fx.repo, "refs/heads/dev").await;
    git(fx.work.path(), &["checkout", "-q", "main"]).await;
}

#[tokio::test]
async fn content_one_branch_excludes_and_another_publishes_blocks_preview_and_run() {
    let mut fx = Fixture::new().await;
    two_branches(&mut fx, PRIVATE).await;

    let (passed, run) = preview_and_run(&fx).await;

    let err = run.unwrap_err();
    assert!(err.to_string().contains("BlobSet"), "{err:#}");
    assert_eq!(fx.log().await.runs[0].outcome, RunOutcome::Blocked);
    assert_eq!(fx.public_head().await, None);
    assert!(!passed);
}

#[tokio::test]
async fn an_empty_file_excluded_by_one_branch_blocks_neither_preview_nor_run() {
    let mut fx = Fixture::new().await;
    two_branches(&mut fx, "").await;

    let (passed, run) = preview_and_run(&fx).await;

    assert_eq!(run.unwrap().outcome, RunOutcome::Published);
    assert!(passed);
}

#[tokio::test]
async fn a_snapshot_preview_judges_only_the_branches_a_run_publishes() {
    let mut fx = Fixture::new().await;
    fx.mirror.publish_tags = ["v1".to_string()].into();
    start(&fx).await;
    let dir = fx.work.path();
    git(dir, &["checkout", "-q", "--detach"]).await;
    fx.work
        .commit(&[("key.py", "aws = \"AKIAABCDEFGHIJKLMNOP\"\n")], "tagged only\n")
        .await;
    git(fx.work.path(), &["tag", "v1"]).await;
    git(fx.work.path(), &["checkout", "-q", "main"]).await;

    let (passed, run) = preview_and_run(&fx).await;
    assert_eq!(run.unwrap().outcome, RunOutcome::Published);
    assert!(passed);

    fx.mirror.publish_branches = Default::default();
    let (passed, run) = preview_and_run(&fx).await;
    assert!(run.is_err());
    assert!(!passed, "a run with no branch publishes nothing");
}

/// A run that starts leaves a record, if only of its failure.
#[tokio::test]
async fn a_mirror_or_repo_another_process_has_just_turned_off_is_not_published() {
    type Change = fn(&mut RepoConfig);
    let changes: [(&str, Option<Change>); 3] = [
        ("disabled", None),
        ("deleted", Some(|config| config.deleted_at = Some(1))),
        ("archived", Some(|config| config.archived = true)),
    ];
    for (what, change) in changes {
        let fx = Fixture::new().await;
        let uid = &fx.repo.uid;
        let (mut mirror, _) = publish::get(&fx.ctx, uid, &fx.mirror.id).await.unwrap().unwrap();
        mirror.enabled = true;
        crate::store(&fx.ctx, uid, &mirror).await;
        let server = AppContext {
            backend: Arc::new(s3db::CachedBackend::new(fx.ctx.backend(), s3db::CacheConfig::default())),
            ..ctx(&fx._root.path().join("server"))
        };
        let repo = server.resolve_repo("alice/private").await.unwrap().unwrap();
        repo.remote.get_repo_config().await.unwrap();
        publish::list_with_etags(&server, uid).await.unwrap();
        if let Some(change) = change {
            let (mut config, etag) = fx.repo.remote.get_repo_config().await.unwrap();
            change(&mut config);
            let backend = fx.ctx.backend();
            let cipher = &fx.ctx.cipher;
            let _ = gitquarry_core::storage::settings::put_repo_config(
                backend.as_ref(),
                uid.as_str(),
                &config,
                etag.as_deref(),
                cipher,
            )
            .await
            .unwrap();
        } else {
            mirror.enabled = false;
            crate::store(&fx.ctx, uid, &mirror).await;
        }

        publish_repo_mirrors(&server, &repo).await.unwrap();

        assert!(fx.log().await.runs.is_empty(), "{what}");
        if what == "deleted" {
            gitquarry_core::domain::repo::restore(&fx.ctx, &fx.repo).await.unwrap();
            publish_repo_mirrors(&fx.ctx, &fx.repo).await.unwrap();
            assert!(!fx.log().await.runs.is_empty(), "restoring the repo resumes it");
        }
    }
}

#[tokio::test]
async fn the_preview_says_somebody_else_moved_the_public_branch() {
    let fx = Fixture::new().await;
    fx.work.commit(&[("LICENSE", MIT)], "start\n").await;
    fx.publish().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    // The bare repository's HEAD may name another branch than the published one.
    let url = fx.public.to_string_lossy();
    git(dir.path(), &["clone", "-q", "-b", "main", &url, "theirs"]).await;
    let theirs = dir.path().join("theirs");
    git(&theirs, &["commit", "-q", "--allow-empty", "-m", "edited on the forge"]).await;
    git(&theirs, &["push", "-q", "origin", "HEAD:refs/heads/main"]).await;
    let moved = fx.public_head().await.unwrap();

    let dry = preview(&fx.ctx, &fx.repo, &fx.mirror).await.unwrap();

    assert_eq!(dry.public_side, PublicSide::Listed);
    assert_eq!(dry.refs[0].foreign_head.as_deref(), Some(moved.as_str()));
    assert!(!dry.passed(), "{dry:?}");
    assert!(fx.publish().await.is_err());
}

#[tokio::test]
async fn the_preview_does_not_pass_without_a_token_or_a_remote_that_answers() {
    let mut fx = Fixture::new().await;
    fx.work.commit(&[("LICENSE", MIT)], "start\n").await;
    fx.work.push(&fx.repo, "refs/heads/main").await;
    assert!(preview(&fx.ctx, &fx.repo, &fx.mirror).await.unwrap().passed());

    fx.mirror.token = MirrorToken::new(String::new());
    let dry = preview(&fx.ctx, &fx.repo, &fx.mirror).await.unwrap();
    assert_eq!(dry.public_side, PublicSide::NoToken);
    assert!(!dry.passed());

    fx.mirror.token = MirrorToken::new(TOKEN.to_string());
    fx.mirror.remote_url = fx.public.with_file_name("nowhere.git").to_string_lossy().to_string();
    let dry = preview(&fx.ctx, &fx.repo, &fx.mirror).await.unwrap();
    let PublicSide::Unreachable(error) = &dry.public_side else {
        panic!("{:?}", dry.public_side);
    };
    assert!(!error.contains(TOKEN), "{error}");
    assert!(!dry.passed());
}

#[tokio::test]
async fn the_preview_says_a_deleted_public_branch_would_be_published_again() {
    let fx = Fixture::new().await;
    fx.work.commit(&[("LICENSE", MIT)], "start\n").await;
    fx.publish().await.unwrap();
    // A second snapshot, so that the recreated one differs from the recorded
    // head: it has no parent.
    fx.work.commit(&[("src/lib.rs", "pub fn run() {}\n")], "lib\n").await;
    fx.publish().await.unwrap();
    git(&fx.public, &["update-ref", "-d", "refs/heads/main"]).await;

    let dry = previewed_main(&fx).await;

    assert!(dry.public_missing && !dry.unchanged, "{dry:?}");
    assert_eq!(dry.published_commits, 1);
    assert_eq!(fx.publish().await.unwrap().outcome, RunOutcome::Published);
    assert_eq!(dry.public_head, fx.public_head().await);
}

#[tokio::test]
async fn an_archived_repo_publishes_nothing_until_it_is_unarchived() {
    let fx = Fixture::new().await;
    start(&fx).await;
    set_archived(&fx.ctx, &fx.repo, true).await;

    let refused = fx.publish().await.unwrap_err().to_string();

    assert!(refused.contains("unarchive it first"), "{refused}");
    assert_eq!(fx.public_head().await, None);
    assert!(fx.log().await.runs.is_empty());

    set_archived(&fx.ctx, &fx.repo, false).await;
    assert_eq!(fx.publish().await.unwrap().outcome, RunOutcome::Published);
}

#[tokio::test]
async fn a_repo_archived_while_a_snapshot_is_built_is_not_published() {
    let fx = Fixture::new().await;
    start(&fx).await;
    fx.work.push(&fx.repo, "refs/heads/main").await;
    let scratch = tempfile::tempdir().unwrap();
    // The first look is the one that lets the run start.
    let looks = AtomicUsize::new(0);
    let (server, repo, archiving) = archived_meanwhile(&fx.ctx, &fx.repo.uid, scratch.path(), move || {
        looks.fetch_add(1, Ordering::SeqCst) > 0
    });

    let refused = publish_mirror_now(&server, &repo, &fx.mirror).await.unwrap_err();

    assert!(archiving.happened().await);
    assert!(refused.to_string().contains("unarchive it first"), "{refused:#}");
    assert_eq!(fx.public_head().await, None);
    assert_eq!(fx.log().await.runs[0].outcome, RunOutcome::Failed);

    set_archived(&fx.ctx, &fx.repo, false).await;
    assert_eq!(fx.publish().await.unwrap().outcome, RunOutcome::Published);
}

#[tokio::test]
async fn a_deleted_repo_publishes_nothing_until_it_is_restored() {
    let fx = Fixture::new().await;
    start(&fx).await;
    fx.work.push(&fx.repo, "refs/heads/main").await;
    gitquarry_core::domain::repo::delete(&fx.ctx, &fx.repo, "alice/private")
        .await
        .unwrap();

    let refused = publish_mirror_now(&fx.ctx, &fx.repo, &fx.mirror).await.unwrap_err();

    assert!(refused.to_string().contains("restore it first"), "{refused:#}");
    assert_eq!(fx.public_head().await, None);
    assert!(fx.log().await.runs.is_empty());

    gitquarry_core::domain::repo::restore(&fx.ctx, &fx.repo).await.unwrap();
    assert_eq!(fx.publish().await.unwrap().outcome, RunOutcome::Published);
}

#[tokio::test]
async fn a_repo_deleted_while_a_snapshot_is_built_is_not_published() {
    let fx = Fixture::new().await;
    start(&fx).await;
    fx.work.push(&fx.repo, "refs/heads/main").await;
    let scratch = tempfile::tempdir().unwrap();
    // The first look is the one that lets the run start.
    let looks = AtomicUsize::new(0);
    let (server, repo, deleting) = deleted_meanwhile(&fx.ctx, &fx.repo.uid, scratch.path(), move || {
        looks.fetch_add(1, Ordering::SeqCst) > 0
    });

    let refused = publish_mirror_now(&server, &repo, &fx.mirror).await.unwrap_err();

    assert!(deleting.happened().await);
    assert!(refused.to_string().contains("restore it first"), "{refused:#}");
    assert_eq!(fx.public_head().await, None);

    gitquarry_core::domain::repo::restore(&fx.ctx, &fx.repo).await.unwrap();
    assert_eq!(fx.publish().await.unwrap().outcome, RunOutcome::Published);
}

/// What "publish now" answers when it is asked for during a sweep of the repo,
/// with the mirror as it is then, and `change` happens before the sweep ends.
async fn asked_before(fx: &Fixture, change: impl Future<Output = ()>) -> anyhow::Result<log::PublishRun> {
    let sweep = fx.ctx.locks.lock(&format!("mirror-sweep/{}", fx.repo.uid)).await;
    let mut publish = std::pin::pin!(publish_mirror_now(&fx.ctx, &fx.repo, &fx.mirror));
    tokio::select! {
        biased;
        _ = &mut publish => panic!("the publish didn't wait for the sweep"),
        () = change => {}
    }
    drop(sweep);
    publish.await
}

/// A mirror that publishes `docs/`, and the same one excluding it.
async fn with_private_docs() -> (Fixture, PublishMirror) {
    let fx = Fixture::new().await;
    start(&fx).await;
    fx.work
        .commit(&[("docs/plan.md", "internal-only: plans\n")], "plan\n")
        .await;
    fx.work.push(&fx.repo, "refs/heads/main").await;
    let mut excluding = fx.mirror.clone();
    excluding.filter.exclude.push("docs/**".to_string());
    (fx, excluding)
}

#[tokio::test]
async fn a_path_excluded_while_a_publish_waits_is_not_published() {
    let (fx, excluding) = with_private_docs().await;

    let run = asked_before(&fx, crate::store(&fx.ctx, &fx.repo.uid, &excluding)).await;

    assert_eq!(run.unwrap().outcome, RunOutcome::Published);
    assert_nowhere(&fx.public, "internal-only").await;
}

#[tokio::test]
async fn a_mirror_turned_off_or_deleted_while_a_publish_waits_publishes_nothing() {
    for delete in [false, true] {
        let mut fx = Fixture::new().await;
        fx.mirror.enabled = true;
        fx.store().await;
        start(&fx).await;
        fx.work.push(&fx.repo, "refs/heads/main").await;
        let uid = &fx.repo.uid;

        let refused = asked_before(&fx, async {
            if delete {
                publish::delete(&fx.ctx, uid, &fx.mirror.id).await.unwrap();
            } else {
                let mut disabled = fx.mirror.clone();
                disabled.enabled = false;
                crate::store(&fx.ctx, uid, &disabled).await;
            }
        })
        .await
        .unwrap_err()
        .to_string();

        let why = if delete {
            "no such publish mirror"
        } else {
            "was disabled"
        };
        assert!(refused.contains(why), "{refused}");
        assert_eq!(fx.public_head().await, None);
        assert!(fx.log().await.runs.is_empty());
    }
}

/// The user sees that it is off, and asks for it anyway.
#[tokio::test]
async fn a_mirror_that_was_off_already_is_published_when_asked_for() {
    let fx = Fixture::new().await;
    assert!(!fx.mirror.enabled);
    start(&fx).await;

    assert_eq!(fx.publish().await.unwrap().outcome, RunOutcome::Published);
}

#[tokio::test]
async fn a_path_excluded_while_a_snapshot_is_built_is_not_published() {
    let (fx, excluding) = with_private_docs().await;
    let scratch = tempfile::tempdir().unwrap();
    // The first look is the one that lets the run start.
    let looks = AtomicUsize::new(0);
    let (server, repo, excluded) = changed_meanwhile(
        &fx.ctx,
        &fx.repo.uid,
        scratch.path(),
        move || looks.fetch_add(1, Ordering::SeqCst) > 0,
        |ctx, repo| async move { crate::store(&ctx, &repo.uid, &excluding).await },
    );

    let refused = publish_mirror_now(&server, &repo, &fx.mirror).await;

    assert!(excluded.happened().await);
    assert_nowhere(&fx.public, "internal-only").await;
    let refused = refused.unwrap_err().to_string();
    assert!(refused.contains("changed during this run"), "{refused}");
    assert_eq!(fx.log().await.runs[0].outcome, RunOutcome::Failed);

    assert_eq!(fx.publish().await.unwrap().outcome, RunOutcome::Published);
    assert_nowhere(&fx.public, "internal-only").await;
}

#[tokio::test]
async fn a_mirror_deleted_while_a_snapshot_is_built_publishes_nothing_and_leaves_no_log() {
    let fx = Fixture::new().await;
    start(&fx).await;
    fx.work.push(&fx.repo, "refs/heads/main").await;
    let scratch = tempfile::tempdir().unwrap();
    let looks = AtomicUsize::new(0);
    let id = fx.mirror.id.clone();
    let (server, repo, deleted) = changed_meanwhile(
        &fx.ctx,
        &fx.repo.uid,
        scratch.path(),
        move || looks.fetch_add(1, Ordering::SeqCst) > 0,
        |ctx, repo| async move { publish::delete(&ctx, &repo.uid, &id).await.unwrap() },
    );

    let refused = publish_mirror_now(&server, &repo, &fx.mirror).await;

    assert!(deleted.happened().await);
    assert_eq!(fx.public_head().await, None);
    let refused = refused.unwrap_err().to_string();
    assert!(refused.contains("deleted during this run"), "{refused}");
    assert!(fx.log().await.runs.is_empty());
}

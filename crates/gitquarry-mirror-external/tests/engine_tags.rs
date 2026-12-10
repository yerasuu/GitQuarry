//! Tag planning in the external mirror's ref sync (#257): tags are matched by
//! `tag_patterns`, never ordered by ancestry, and moved only by the side
//! still at `last_synced`, with a lease, when the mirror allows it.
//!
//! Every case runs a real [`sync_mirror_once`] against a plain bare repo
//! standing in for the forge, both sides holding every object of
//! [`Objects`] so only the refs differ between cases.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_mirror_external::access::{self, ExternalMirror, RefStatusReason, RefSyncStatus, SyncDirection};
use gitquarry_mirror_external::domain;
use gitquarry_mirror_external::engine::{SyncReport, SyncTrigger, sync_mirror_once};
use gitquarry_test_support::{Work, ctx, git};
use std::path::PathBuf;

const V1: &str = "refs/tags/v1";

/// Commits `a` and its child `b`, and the tag objects the cases need, each
/// kept under a ref of its own so a bare clone carries it.
struct Objects {
    work: Work,
    a: String,
    b: String,
    tree_a: String,
    tree_b: String,
    blob_a: String,
}

async fn objects() -> Objects {
    let work = Work::new().await;
    let a = work.commit(&[("f.txt", "a\n")], "a").await;
    let b = work.commit(&[("f.txt", "b\n")], "b").await;
    let dir = work.path();
    let tree_a = git(dir, &["rev-parse", &format!("{a}^{{tree}}")]).await;
    let tree_b = git(dir, &["rev-parse", &format!("{b}^{{tree}}")]).await;
    let blob_a = git(dir, &["rev-parse", &format!("{a}:f.txt")]).await;
    git(dir, &["tag", "keep-tree-a", &tree_a]).await;
    git(dir, &["tag", "keep-tree-b", &tree_b]).await;
    git(dir, &["tag", "keep-blob-a", &blob_a]).await;
    Objects {
        work,
        a,
        b,
        tree_a,
        tree_b,
        blob_a,
    }
}

/// The state one fixture starts from. Ref lists are `(full ref name, sha)`.
struct Case<'a> {
    local: Vec<(&'a str, &'a str)>,
    remote: Vec<(&'a str, &'a str)>,
    last_synced: Vec<(&'a str, &'a str)>,
    direction: SyncDirection,
    move_tags: bool,
    tag_patterns: Vec<&'a str>,
    protected_tags: Vec<&'a str>,
}

impl<'a> Case<'a> {
    /// `refs/tags/v1` alone, at `local`/`remote`, last synced at `last`.
    fn v1(local: Option<&'a str>, remote: Option<&'a str>, last: Option<&'a str>) -> Self {
        Case {
            local: local.map(|sha| (V1, sha)).into_iter().collect(),
            remote: remote.map(|sha| (V1, sha)).into_iter().collect(),
            last_synced: last.map(|sha| (V1, sha)).into_iter().collect(),
            direction: SyncDirection::Bidirectional,
            move_tags: false,
            tag_patterns: Vec::new(),
            protected_tags: Vec::new(),
        }
    }
}

/// One repo with one mirror whose target is a local bare repo.
struct Fixture {
    _root: tempfile::TempDir,
    ctx: AppContext,
    repo: ResolvedRepo,
    mirror_id: String,
    _target_dir: tempfile::TempDir,
    target: PathBuf,
}

impl Fixture {
    async fn new(o: &Objects, case: Case<'_>) -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let ctx = ctx(root.path());
        let repo = ctx.create_repo("alice/tags").await.unwrap().unwrap();
        o.work.push(&repo, "refs/heads/main").await;
        let (mut manifest, etag) = repo.remote.get_manifest().await.unwrap();
        manifest.refs = case
            .local
            .iter()
            .map(|(name, sha)| (name.to_string(), sha.to_string()))
            .collect();
        repo.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
        if !case.protected_tags.is_empty() {
            let (mut config, etag) = repo.remote.get_repo_config().await.unwrap();
            config.protected_tags = case.protected_tags.iter().map(ToString::to_string).collect();
            gitquarry_core::storage::settings::put_repo_config(
                ctx.backend().as_ref(),
                repo.uid.as_str(),
                &config,
                etag.as_deref(),
                &ctx.cipher,
            )
            .await
            .unwrap();
        }
        // Scoped: the guard holds the repo lock that `sync_mirror_once` retakes.
        {
            ctx.open_mirror(&repo).await.unwrap();
        }

        let target_dir = tempfile::tempdir().unwrap();
        let target = target_dir.path().join("target.git");
        git(
            target_dir.path(),
            &["clone", "-q", "--bare", &o.work.path().to_string_lossy(), "target.git"],
        )
        .await;
        let every_ref = git(&target, &["for-each-ref", "--format=%(refname)"]).await;
        for name in every_ref.lines() {
            git(&target, &["update-ref", "-d", name]).await;
        }
        for (name, sha) in &case.remote {
            git(&target, &["update-ref", name, sha]).await;
        }

        let (mut settings, etag) = gitquarry_core::storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher)
            .await
            .unwrap();
        settings.mirror_extra_hosts.push("example.invalid".to_string());
        gitquarry_core::storage::settings::put_settings(
            ctx.backend().as_ref(),
            &settings,
            etag.as_deref(),
            &ctx.cipher,
        )
        .await
        .unwrap();
        let mirror = domain::create(
            &ctx,
            &repo.uid,
            ExternalMirror {
                remote_url: "https://example.invalid/acme/target.git".to_string(),
                token: "t".to_string(),
                enabled: true,
                direction: case.direction,
                label: "target".to_string(),
                move_tags: case.move_tags,
                tag_patterns: case.tag_patterns.iter().map(ToString::to_string).collect(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        for (name, sha) in &case.last_synced {
            access::update_last_synced(ctx.backend().as_ref(), &ctx.cipher, &repo.uid, &mirror.id, name, sha)
                .await
                .unwrap();
        }
        Fixture {
            _root: root,
            ctx,
            repo,
            mirror_id: mirror.id,
            _target_dir: target_dir,
            target,
        }
    }

    /// One tick as `trigger`, with the mirror as stored, the way a sweep
    /// reads it, pointed at the local target.
    async fn sync_as(&self, trigger: SyncTrigger) -> SyncReport {
        let mut mirror = self.stored().await;
        mirror.remote_url = self.target.to_string_lossy().to_string();
        sync_mirror_once(&self.ctx, &self.repo, &mirror, trigger).await.unwrap()
    }

    async fn sync(&self) -> SyncReport {
        self.sync_as(SyncTrigger::Sweep).await
    }

    async fn stored(&self) -> ExternalMirror {
        domain::get(&self.ctx, &self.repo.uid, &self.mirror_id)
            .await
            .unwrap()
            .unwrap()
            .0
    }

    async fn local(&self, name: &str) -> Option<String> {
        let (manifest, _) = self.repo.remote.get_manifest().await.unwrap();
        manifest.refs.get(name).cloned()
    }

    async fn remote(&self, name: &str) -> Option<String> {
        gitquarry_mirror_external::git_remote::list_refs_with_sha(&self.target)
            .await
            .unwrap()
            .remove(name)
    }

    /// `name`'s stored status and reason.
    async fn state(&self, name: &str) -> (Option<RefSyncStatus>, Option<RefStatusReason>) {
        let stored = self.stored().await;
        (
            stored.ref_status.get(name).cloned(),
            stored.ref_status_reasons.get(name).copied(),
        )
    }
}

#[tokio::test]
async fn only_tags_matching_the_patterns_are_synced_and_branches_are_untouched() {
    let o = objects().await;
    let mut case = Case::v1(Some(&o.a), None, None);
    case.local
        .extend([("refs/tags/nightly", o.a.as_str()), ("refs/heads/main", o.b.as_str())]);
    // Gone from both sides: in scope it would be forgotten.
    case.last_synced.push(("refs/tags/old", o.a.as_str()));
    case.tag_patterns = vec!["v*"];
    let f = Fixture::new(&o, case).await;

    let report = f.sync().await;

    assert_eq!(report.pushed, 2, "v1 and main, never nightly");
    assert_eq!(report.failure_summary(), None);
    assert_eq!(f.remote(V1).await.as_deref(), Some(o.a.as_str()));
    assert_eq!(f.remote("refs/heads/main").await.as_deref(), Some(o.b.as_str()));
    assert_eq!(f.remote("refs/tags/nightly").await, None);
    assert_eq!(f.local("refs/tags/nightly").await.as_deref(), Some(o.a.as_str()));
    let stored = f.stored().await;
    assert!(!stored.ref_status.contains_key("refs/tags/nightly"));
    assert!(!stored.last_synced.contains_key("refs/tags/nightly"));
    assert_eq!(
        stored.last_synced.get("refs/tags/old").map(String::as_str),
        Some(o.a.as_str()),
        "a tag outside the patterns keeps whatever entry it had"
    );
}

#[tokio::test]
async fn empty_tag_patterns_sync_every_tag() {
    let o = objects().await;
    let mut case = Case::v1(Some(&o.a), None, None);
    case.local.push(("refs/tags/nightly", o.b.as_str()));
    let f = Fixture::new(&o, case).await;

    let report = f.sync().await;

    assert_eq!(report.pushed, 2);
    assert_eq!(f.remote("refs/tags/nightly").await.as_deref(), Some(o.b.as_str()));
}

#[tokio::test]
async fn a_tag_on_a_tree_or_a_blob_at_the_same_object_on_both_sides_is_in_sync() {
    let o = objects().await;
    for object in [&o.tree_a, &o.blob_a] {
        let f = Fixture::new(&o, Case::v1(Some(object), Some(object), None)).await;

        let report = f.sync().await;

        assert_eq!(report.failure_summary(), None, "{object}");
        assert_eq!(f.state(V1).await, (Some(RefSyncStatus::InSync), None));
        assert_eq!(f.stored().await.last_synced.get(V1), Some(object));
    }
}

/// `merge-base` refuses anything but commits, so ordering these by ancestry
/// failed every tick; compared by object id they are a plain divergence.
#[tokio::test]
async fn a_tag_on_a_tree_or_a_blob_that_differs_diverges_without_an_error() {
    let o = objects().await;
    for (local, remote) in [(&o.tree_a, &o.tree_b), (&o.blob_a, &o.tree_a), (&o.a, &o.tree_b)] {
        let f = Fixture::new(&o, Case::v1(Some(local), Some(remote), Some(local))).await;

        for _ in 0..2 {
            let report = f.sync().await;
            assert_eq!(report.errors, [], "{local} -> {remote}");
            assert_eq!(report.diverged, [V1]);
        }

        assert_eq!(
            f.state(V1).await,
            (Some(RefSyncStatus::Diverged), Some(RefStatusReason::NotACommit))
        );
        assert_eq!(f.local(V1).await.as_ref(), Some(local));
        assert_eq!(f.remote(V1).await.as_ref(), Some(remote));
    }
}

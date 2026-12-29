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
use gitquarry_mirror_external::engine::{AUDIT_REF_MOVED, SyncReport, SyncTrigger, sync_mirror_once};
use gitquarry_test_support::{Work, ctx, git};
use std::path::PathBuf;

const V1: &str = "refs/tags/v1";

/// Commits `a` and its child `b`, and the tag objects the cases need, each
/// kept under a ref of its own so a bare clone carries it.
struct Objects {
    work: Work,
    a: String,
    b: String,
    /// Annotated tag object on `a`.
    ann_a: String,
    /// A second annotated tag object on `a`, another message: `a` tagged
    /// again.
    ann_a2: String,
    tree_a: String,
    tree_b: String,
    blob_a: String,
}

async fn objects() -> Objects {
    let work = Work::new().await;
    let a = work.commit(&[("f.txt", "a\n")], "a").await;
    let b = work.commit(&[("f.txt", "b\n")], "b").await;
    let dir = work.path();
    git(dir, &["tag", "-a", "keep-ann-a", "-m", "first", &a]).await;
    git(dir, &["tag", "-a", "keep-ann-a2", "-m", "second", &a]).await;
    let tree_a = git(dir, &["rev-parse", &format!("{a}^{{tree}}")]).await;
    let tree_b = git(dir, &["rev-parse", &format!("{b}^{{tree}}")]).await;
    let blob_a = git(dir, &["rev-parse", &format!("{a}:f.txt")]).await;
    git(dir, &["tag", "keep-tree-a", &tree_a]).await;
    git(dir, &["tag", "keep-tree-b", &tree_b]).await;
    git(dir, &["tag", "keep-blob-a", &blob_a]).await;
    Objects {
        ann_a: git(dir, &["rev-parse", "refs/tags/keep-ann-a"]).await,
        ann_a2: git(dir, &["rev-parse", "refs/tags/keep-ann-a2"]).await,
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
        let repo = gitquarry_test_support::repo(&ctx, "alice/tags").await;
        o.work.push(&repo, "refs/heads/main").await;
        let (mut manifest, etag) = repo.remote.get_manifest().await.unwrap();
        manifest.refs = case
            .local
            .iter()
            .map(|(name, sha)| (name.to_string(), sha.to_string()))
            .collect();
        let _ = repo.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
        if !case.protected_tags.is_empty() {
            let (mut config, etag) = repo.remote.get_repo_config().await.unwrap();
            config.protected_tags = case.protected_tags.iter().map(ToString::to_string).collect();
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
        let _ = gitquarry_core::storage::settings::put_settings(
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
                token: gitquarry_mirror_external::publish::MirrorToken::new("t".to_string()),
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

    /// Makes the forge run `script` (sh) before it applies any push.
    fn pre_receive(&self, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let hook = self.target.join("hooks").join("pre-receive");
        std::fs::write(&hook, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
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

fn moving(mut case: Case<'_>) -> Case<'_> {
    case.move_tags = true;
    case
}

const TAG_MOVED: (Option<RefSyncStatus>, Option<RefStatusReason>) =
    (Some(RefSyncStatus::Diverged), Some(RefStatusReason::TagMoved));

/// git refuses to replace an existing tag on push without a force, so
/// planning a plain push for a moved tag was an error on every tick.
#[tokio::test]
async fn with_move_tags_off_a_moved_tag_is_reported_and_never_pushed_or_pulled() {
    let o = objects().await;
    for (local, remote) in [(&o.b, &o.a), (&o.a, &o.b)] {
        let f = Fixture::new(&o, Case::v1(Some(local), Some(remote), Some(&o.a))).await;

        for _ in 0..2 {
            let report = f.sync().await;
            assert_eq!(report.errors, []);
            assert_eq!((report.pushed, report.pulled), (0, 0));
            assert_eq!(report.diverged, [V1]);
        }

        assert_eq!(f.state(V1).await, TAG_MOVED);
        assert_eq!(f.local(V1).await.as_ref(), Some(local));
        assert_eq!(f.remote(V1).await.as_ref(), Some(remote));
        assert_eq!(f.stored().await.last_synced.get(V1), Some(&o.a));
    }
}

/// The release sync reads this status: left at `Diverged`, it would hold the
/// tag's release back for ever.
#[tokio::test]
async fn a_moved_tag_put_back_where_it_was_is_in_sync_again() {
    let o = objects().await;
    let f = Fixture::new(&o, Case::v1(Some(&o.a), Some(&o.b), Some(&o.a))).await;
    f.sync().await;
    assert_eq!(f.state(V1).await, TAG_MOVED);

    git(&f.target, &["update-ref", V1, &o.a]).await;
    let report = f.sync().await;
    assert_eq!((report.pushed, report.pulled, report.failure_summary()), (0, 0, None));
    assert_eq!(f.state(V1).await, (Some(RefSyncStatus::InSync), None));
}

#[tokio::test]
async fn with_move_tags_on_the_side_still_at_last_synced_follows_the_other() {
    let o = objects().await;

    let f = Fixture::new(&o, moving(Case::v1(Some(&o.b), Some(&o.a), Some(&o.a)))).await;
    let report = f.sync().await;
    assert_eq!((report.pushed, report.failure_summary()), (1, None));
    assert_eq!(f.remote(V1).await.as_ref(), Some(&o.b));
    assert_eq!(f.stored().await.last_synced.get(V1), Some(&o.b));
    assert_eq!(f.state(V1).await, (Some(RefSyncStatus::InSync), None));

    let f = Fixture::new(&o, moving(Case::v1(Some(&o.a), Some(&o.b), Some(&o.a)))).await;
    let report = f.sync().await;
    assert_eq!((report.pulled, report.failure_summary()), (1, None));
    assert_eq!(f.local(V1).await.as_ref(), Some(&o.b));
    assert_eq!(f.stored().await.last_synced.get(V1), Some(&o.b));
    assert_eq!(f.state(V1).await, (Some(RefSyncStatus::InSync), None));
}

/// A tag move the sweep applies, on either side, is audited under the mirror's
/// actor with the old and the new sha, and nothing of the token or the URL.
#[tokio::test]
async fn a_moved_tag_is_audited_with_both_shas_on_either_side() {
    let o = objects().await;
    for (local, remote, side, old, new) in [(&o.b, &o.a, "remote", &o.a, &o.b), (&o.a, &o.b, "local", &o.a, &o.b)] {
        let f = Fixture::new(&o, moving(Case::v1(Some(local), Some(remote), Some(&o.a)))).await;

        f.sync().await;

        let moves: Vec<_> = gitquarry_core::storage::audit::list_recent(&f.ctx.backend(), &f.ctx.cipher)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.action == AUDIT_REF_MOVED)
            .collect();
        assert_eq!(moves.len(), 1, "{moves:?}");
        assert_eq!(moves[0].actor, format!("mirror:{}", f.mirror_id));
        assert_eq!(moves[0].target, "alice/tags");
        let detail = moves[0].detail.as_deref().unwrap();
        assert_eq!(detail, format!("{}: {side} {V1} {old} -> {new}", f.mirror_id));
        assert!(!detail.contains("example.invalid"), "{detail}");

        f.sync().await;
        let count = gitquarry_core::storage::audit::list_recent(&f.ctx.backend(), &f.ctx.cipher)
            .await
            .unwrap()
            .iter()
            .filter(|e| e.action == AUDIT_REF_MOVED)
            .count();
        assert_eq!(count, 1, "a settled tag is not audited again");
    }
}

#[tokio::test]
async fn a_protected_tag_is_never_moved_on_either_side() {
    let o = objects().await;
    for (local, remote) in [(&o.b, &o.a), (&o.a, &o.b)] {
        let mut case = moving(Case::v1(Some(local), Some(remote), Some(&o.a)));
        case.protected_tags = vec!["v1"];
        let f = Fixture::new(&o, case).await;

        let report = f.sync().await;

        assert_eq!((report.pushed, report.pulled, report.errors.len()), (0, 0, 0));
        assert_eq!(f.state(V1).await, TAG_MOVED);
        assert_eq!(f.local(V1).await.as_ref(), Some(local));
        assert_eq!(f.remote(V1).await.as_ref(), Some(remote));
    }
}

#[tokio::test]
async fn a_pre_serve_sync_never_moves_a_tag() {
    let o = objects().await;
    for (local, remote) in [(&o.b, &o.a), (&o.a, &o.b)] {
        let f = Fixture::new(&o, moving(Case::v1(Some(local), Some(remote), Some(&o.a)))).await;

        let report = f.sync_as(SyncTrigger::PreServe).await;

        assert_eq!((report.pushed, report.pulled, report.errors.len()), (0, 0, 0));
        assert_eq!(f.state(V1).await, TAG_MOVED);
        assert_eq!(f.local(V1).await.as_ref(), Some(local));
        assert_eq!(f.remote(V1).await.as_ref(), Some(remote));
    }
}

/// Neither side can be told to be the one that moved, so neither is moved,
/// whatever the settings.
#[tokio::test]
async fn a_tag_that_moved_on_both_sides_or_was_never_synced_is_left_alone() {
    let o = objects().await;
    for last in [Some(o.a.as_str()), None] {
        let f = Fixture::new(&o, moving(Case::v1(Some(&o.b), Some(&o.ann_a2), last))).await;

        let report = f.sync().await;

        assert_eq!((report.pushed, report.pulled, report.errors.len()), (0, 0, 0));
        assert_eq!(f.state(V1).await, TAG_MOVED);
        assert_eq!(f.local(V1).await.as_ref(), Some(&o.b));
        assert_eq!(f.remote(V1).await.as_ref(), Some(&o.ann_a2));
    }
}

/// A direction that can't write the side that stayed reports the move
/// instead of ignoring it.
#[tokio::test]
async fn a_one_way_mirror_reports_a_tag_moved_on_the_side_it_only_reads() {
    let o = objects().await;
    for (direction, local, remote) in [
        (SyncDirection::PushOnly, &o.a, &o.b),
        (SyncDirection::PullOnly, &o.b, &o.a),
    ] {
        let mut case = moving(Case::v1(Some(local), Some(remote), Some(&o.a)));
        case.direction = direction;
        let f = Fixture::new(&o, case).await;

        let report = f.sync().await;

        assert_eq!((report.pushed, report.pulled, report.errors.len()), (0, 0, 0));
        assert_eq!(f.state(V1).await, TAG_MOVED, "{direction:?}");
        assert_eq!(f.local(V1).await.as_ref(), Some(local));
        assert_eq!(f.remote(V1).await.as_ref(), Some(remote));
    }
}

/// The same commit under a new tag object (lightweight to annotated, or a
/// new message) is a move. By ancestry it looked like a fast-forward: a
/// push-only mirror never synced it and left no state, and one that pulls
/// replaced the local tag object without a word.
#[tokio::test]
async fn a_commit_tagged_again_with_a_new_tag_object_follows_the_moved_side_rule() {
    let o = objects().await;
    let cases = [
        // Re-tagged here, push-only: pushed with a lease, or reported.
        (SyncDirection::PushOnly, &o.ann_a2, &o.ann_a),
        (SyncDirection::PushOnly, &o.ann_a, &o.a),
        // Re-tagged on the forge, both ways: pulled, or reported.
        (SyncDirection::Bidirectional, &o.ann_a, &o.ann_a2),
        (SyncDirection::Bidirectional, &o.a, &o.ann_a),
    ];
    for (direction, local, remote) in cases {
        let stationary_is_local = direction == SyncDirection::Bidirectional;
        let synced = if stationary_is_local { local } else { remote };
        for move_tags in [false, true] {
            let mut case = Case::v1(Some(local), Some(remote), Some(synced));
            case.direction = direction;
            case.move_tags = move_tags;
            let f = Fixture::new(&o, case).await;

            let report = f.sync().await;

            assert_eq!(report.errors, [], "{direction:?} {local} {remote} {move_tags}");
            let (now_local, now_remote) = (f.local(V1).await, f.remote(V1).await);
            if move_tags {
                let moved = if stationary_is_local { remote } else { local };
                assert_eq!((now_local.as_ref(), now_remote.as_ref()), (Some(moved), Some(moved)));
                assert_eq!(f.state(V1).await, (Some(RefSyncStatus::InSync), None));
                assert_eq!(f.stored().await.last_synced.get(V1), Some(moved));
            } else {
                assert_eq!((now_local.as_ref(), now_remote.as_ref()), (Some(local), Some(remote)));
                assert_eq!(f.state(V1).await, TAG_MOVED);
            }
        }
    }
}

/// The lease is the sha the sync planned against: a forge whose tag moves
/// between `ls-remote` and the push keeps what it has.
#[tokio::test]
async fn a_tag_moved_on_the_forge_during_the_push_is_not_overwritten() {
    let o = objects().await;
    let f = Fixture::new(&o, moving(Case::v1(Some(&o.b), Some(&o.a), Some(&o.a)))).await;
    // Runs after the forge advertised `a` and before it applies the push.
    // git forbids ref updates from a pre-receive hook while the pushed
    // objects are quarantined; leaving the quarantine is what lets this
    // stand in for a second pusher.
    f.pre_receive(&format!("unset GIT_QUARANTINE_PATH\ngit update-ref {V1} {}", o.ann_a2));

    let report = f.sync().await;

    assert_eq!(report.pushed, 0);
    assert_eq!(report.errors.len(), 1, "{report:?}");
    assert_eq!(f.remote(V1).await.as_ref(), Some(&o.ann_a2));
    assert_eq!(f.local(V1).await.as_ref(), Some(&o.b));
    assert_eq!(f.stored().await.last_synced.get(V1), Some(&o.a));
    assert!(matches!(f.state(V1).await, (Some(RefSyncStatus::Error(_)), None)));
}

#[tokio::test]
async fn a_moved_tag_waits_while_the_repo_is_archived() {
    let o = objects().await;
    let mut case = Case::v1(Some(&o.b), Some(&o.a), Some(&o.a));
    case.move_tags = true;
    let f = Fixture::new(&o, case).await;
    gitquarry_test_support::set_archived(&f.ctx, &f.repo, true).await;

    let report = f.sync().await;
    assert!(report.archived, "{report:?}");
    assert_eq!(f.remote(V1).await, Some(o.a.clone()));

    gitquarry_test_support::set_archived(&f.ctx, &f.repo, false).await;
    let report = f.sync().await;
    assert_eq!(report.pushed, 1, "{report:?}");
    assert_eq!(f.remote(V1).await, Some(o.b.clone()));
}

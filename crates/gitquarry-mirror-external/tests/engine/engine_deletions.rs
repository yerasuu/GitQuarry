//! Deletion propagation in the external mirror's ref sync (#258): a ref
//! deleted on one side is deleted on the other only in a run that may delete,
//! under the mirror's `deletions` mode, within the circuit breakers, with a
//! lease on its `last_synced` sha, and with a record that can restore it.
//!
//! Every case runs a real [`sync_mirror_once`] against a plain bare repo
//! standing in for the forge, both sides holding every object of [`History`]
//! so only the refs differ between cases.

use crate::force_repack_race::{DIES_BEFORE_ANSWERING, GOES_AWAY_BEFORE_ANSWERING, Twist, Twisted};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::repo as core_repo;
use gitquarry_core::storage::Backend;
use gitquarry_core::storage::audit::AuditEntry;
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_mirror_external::access::{
    self, ExternalMirror, RefDeletionMode, RefStatusReason, RefSyncStatus, SyncDirection,
};
use gitquarry_mirror_external::deletion::{
    AUDIT_DELETION_APPLIED, AUDIT_DELETION_BLOCKED, AUDIT_DELETION_PENDING, DecisionRefused, DeletionClass,
    DeletionSide, PendingDeletion, PendingRef, PendingStatus, approve, cancel, list_pending,
};
use gitquarry_mirror_external::domain;
use gitquarry_mirror_external::engine::{SyncReport, SyncTrigger, sync_mirror_once, sync_repo_mirrors};
use gitquarry_mirror_external::force::{ForcedOverwrite, list_forced};
use gitquarry_mirror_external::notice::SyncNotice;
use gitquarry_test_support::interrupted::{archived_meanwhile, changed_meanwhile, deleted_meanwhile};
use gitquarry_test_support::{Work, ctx, git, set_archived};
use s3db::{CacheConfig, CachedBackend, Collection, SpooledBackend};
use std::path::PathBuf;
use std::sync::Arc;

const MAIN: &str = "refs/heads/main";
/// Deleted here, still on the forge.
const DELETED_HERE: &str = "refs/heads/deleted-here";
/// Deleted on the forge, still here.
const DELETED_THERE: &str = "refs/heads/deleted-there";
const TAG: &str = "refs/tags/v2";
/// A sync takes them in this order.
const NEW_ONE: &str = "refs/heads/new-1";
const NEW_TWO: &str = "refs/heads/new-2";
const REPO: &str = "alice/deletions";

/// Commit `a` with two children, `b` and `c`.
struct History {
    work: Work,
    a: String,
    b: String,
    c: String,
}

async fn history() -> History {
    let work = Work::new().await;
    let a = work.commit(&[("f.txt", "a\n")], "a").await;
    let b = work.commit(&[("f.txt", "b\n")], "b").await;
    git(work.path(), &["checkout", "-q", &a]).await;
    let c = work.commit(&[("g.txt", "c\n")], "c").await;
    git(work.path(), &["branch", "-f", "keep-b", &b]).await;
    git(work.path(), &["branch", "-f", "keep-c", &c]).await;
    History { work, a, b, c }
}

/// The state one fixture starts from. Ref lists are `(full ref name, sha)`.
/// `main` is the repo's `HEAD`.
struct Case<'a> {
    local: Vec<(&'a str, &'a str)>,
    remote: Vec<(&'a str, &'a str)>,
    last_synced: Vec<(&'a str, &'a str)>,
    direction: SyncDirection,
    deletions: RefDeletionMode,
    max_deletions_per_run: Option<u32>,
    protected_branches: Vec<&'a str>,
    protected_tags: Vec<&'a str>,
    archived: bool,
}

impl<'a> Case<'a> {
    /// `main` at `a` on both sides and synced, so the forge is never empty.
    fn new(h: &'a History, deletions: RefDeletionMode) -> Self {
        Case {
            local: vec![(MAIN, &h.a)],
            remote: vec![(MAIN, &h.a)],
            last_synced: vec![(MAIN, &h.a)],
            direction: SyncDirection::Bidirectional,
            deletions,
            max_deletions_per_run: None,
            protected_branches: Vec::new(),
            protected_tags: Vec::new(),
            archived: false,
        }
    }

    /// `name` synced at `sha`, still at `local`/`remote` on each side.
    fn with(mut self, name: &'a str, sha: &'a str, local: Option<&'a str>, remote: Option<&'a str>) -> Self {
        self.last_synced.push((name, sha));
        self.local.extend(local.map(|s| (name, s)));
        self.remote.extend(remote.map(|s| (name, s)));
        self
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
    async fn new(h: &History, case: Case<'_>) -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let ctx = ctx(root.path());
        let repo = gitquarry_test_support::repo(&ctx, REPO).await;
        h.work.push(&repo, MAIN).await;
        let (mut manifest, etag) = repo.remote.get_manifest().await.unwrap();
        manifest.refs = case
            .local
            .iter()
            .map(|(name, sha)| (name.to_string(), sha.to_string()))
            .collect();
        let _ = repo.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
        let (mut config, etag) = repo.remote.get_repo_config().await.unwrap();
        config.protected_branches = case.protected_branches.iter().map(ToString::to_string).collect();
        config.protected_tags = case.protected_tags.iter().map(ToString::to_string).collect();
        config.archived = case.archived;
        config.full_name = REPO.to_string();
        let _ = gitquarry_core::storage::settings::put_repo_config(
            ctx.backend().as_ref(),
            repo.uid.as_str(),
            &config,
            etag.as_deref(),
            &ctx.cipher,
        )
        .await
        .unwrap();
        // Scoped: the guard holds the repo lock that `sync_mirror_once` retakes.
        {
            ctx.open_mirror(&repo).await.unwrap();
        }

        let target_dir = tempfile::tempdir().unwrap();
        let target = target_dir.path().join("target.git");
        git(
            target_dir.path(),
            &["clone", "-q", "--bare", &h.work.path().to_string_lossy(), "target.git"],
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
                token: gitquarry_mirror_external::publish::MirrorToken::new("test-token-258".to_string()),
                enabled: true,
                direction: case.direction,
                label: "target".to_string(),
                deletions: case.deletions,
                max_deletions_per_run: case.max_deletions_per_run,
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
        crate::point_at(&ctx, &repo, &mirror.id, &target).await;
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
    /// reads it.
    async fn sync_as(&self, trigger: SyncTrigger) -> SyncReport {
        let mirror = self.stored().await;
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

    /// Makes the forge run `script` (sh) before it applies any push.
    fn pre_receive(&self, script: &str) {
        self.hook("pre-receive", &format!("#!/bin/sh\n{script}\n"));
    }

    /// Makes `script` the forge's hook `name`.
    fn hook(&self, name: &str, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let hook = self.target.join("hooks").join(name);
        std::fs::write(&hook, script).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn actor(&self) -> String {
        format!("mirror:{}", self.mirror_id)
    }

    async fn set_retention(&self, days: u32) {
        let (mut mirror, _etag) = domain::get(&self.ctx, &self.repo.uid, &self.mirror_id)
            .await
            .unwrap()
            .unwrap();
        mirror.applied_retention_days = Some(days);
        crate::store(&self.ctx, &self.repo, &mirror).await;
    }

    /// The records of applied deletions.
    async fn applied(&self) -> Vec<PendingDeletion> {
        let mut applied = self.queue().await;
        applied.retain(|e| e.status == PendingStatus::Applied);
        applied
    }

    /// The commits those records can bring back.
    async fn applied_shas(&self) -> Vec<String> {
        self.applied().await.into_iter().map(|r| r.expected_sha).collect()
    }

    async fn queue(&self) -> Vec<PendingDeletion> {
        list_pending(&self.ctx, &self.repo.uid, &self.mirror_id).await.unwrap()
    }

    /// The audit entries recorded under `action`.
    async fn audited(&self, action: &str) -> Vec<AuditEntry> {
        gitquarry_core::storage::audit::list_recent(&self.ctx.backend(), &self.ctx.cipher)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.action == action)
            .collect()
    }

    /// Stores an applied-deletion record the way the sync writes one.
    async fn store_applied(&self, name: &str, created_at: &str) {
        let collection = Collection::new_owned(format!(
            "{}/{}/mirrors/{}/pending-deletions",
            gitquarry_core::storage::REPOS_PREFIX,
            self.repo.uid,
            self.mirror_id
        ));
        let record = PendingDeletion {
            ref_name: DELETED_HERE.to_string(),
            side: DeletionSide::Local,
            expected_sha: "1111111111111111111111111111111111111111".to_string(),
            class: DeletionClass::Branch,
            created_at: created_at.to_string(),
            status: PendingStatus::Applied,
            decided_by: Some(format!("mirror:{}", self.mirror_id)),
            decided_at: Some(created_at.to_string()),
            ..Default::default()
        };
        let _ = collection
            .put(self.ctx.backend().as_ref(), &self.ctx.cipher, name, &record, None)
            .await
            .unwrap();
    }
}

/// The record of an applied deletion is kept for the default retention (30
/// days) and purged by the first run that may delete after that, whatever
/// the mirror's mode is by then; a pre-serve run leaves it.
#[tokio::test]
async fn applied_records_are_purged_once_the_retention_is_over() {
    let h = history().await;
    let f = Fixture::new(&h, Case::new(&h, RefDeletionMode::Off)).await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let at = |days_ago: u64| gitquarry_core::storage::audit::format_unix_secs(now - days_ago * 24 * 60 * 60);
    f.store_applied("applied-old", &at(31)).await;
    f.store_applied("applied-recent", &at(29)).await;

    f.sync_as(SyncTrigger::PreServe).await;
    assert_eq!(f.queue().await.len(), 2);

    f.sync().await;
    let left: Vec<_> = f.queue().await.into_iter().map(|r| r.created_at).collect();
    assert_eq!(left, [at(29)]);
}

/// `applied_retention_days` replaces the default 30 days for that mirror's
/// records.
#[tokio::test]
async fn applied_records_follow_the_mirrors_own_retention() {
    let h = history().await;
    let f = Fixture::new(&h, Case::new(&h, RefDeletionMode::Off)).await;
    let (mut mirror, _etag) = domain::get(&f.ctx, &f.repo.uid, &f.mirror_id).await.unwrap().unwrap();
    mirror.applied_retention_days = Some(7);
    crate::store(&f.ctx, &f.repo, &mirror).await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let at = |days_ago: u64| gitquarry_core::storage::audit::format_unix_secs(now - days_ago * 24 * 60 * 60);
    f.store_applied("applied-old", &at(8)).await;
    f.store_applied("applied-recent", &at(6)).await;

    f.sync().await;
    let left: Vec<_> = f.queue().await.into_iter().map(|r| r.created_at).collect();
    assert_eq!(left, [at(6)]);
}

/// A sync goes on for minutes with the mirror it read when it started, and the settings
/// change meanwhile, here or from a command.
#[tokio::test]
async fn a_retention_raised_during_a_sync_keeps_the_records() {
    let h = history().await;
    let mut f = Fixture::new(&h, Case::new(&h, RefDeletionMode::Off)).await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let created_at = gitquarry_core::storage::audit::format_unix_secs(now - 10 * 24 * 60 * 60);
    f.store_applied("applied-old", &created_at).await;
    let forced = ForcedOverwrite {
        ref_name: DELETED_HERE.to_string(),
        created_at,
        ..Default::default()
    };
    let _ = Collection::new_owned(format!(
        "repos/{}/mirrors/{}/forced-overwrites",
        f.repo.uid, f.mirror_id
    ))
    .put(f.ctx.backend.as_ref(), &f.ctx.cipher, "remote-old", &forced, None)
    .await
    .unwrap();
    f.set_retention(7).await;
    let bucket = Arc::clone(&f.ctx.backend);
    let server = Arc::new(CachedBackend::new(Arc::clone(&bucket), CacheConfig::default()));
    f.ctx.backend = server.clone();
    let mirror = f.stored().await;
    f.ctx.backend = bucket;
    f.set_retention(30).await;
    f.ctx.backend = server;

    sync_mirror_once(&f.ctx, &f.repo, &mirror, SyncTrigger::Sweep)
        .await
        .unwrap();

    assert_eq!(f.applied().await.len(), 1);
    assert_eq!(list_forced(&f.ctx, &f.repo.uid, &f.mirror_id).await.unwrap().len(), 1);
}

fn deleted(sides: &[(&str, &str)]) -> Vec<String> {
    sides.iter().map(|(name, _)| name.to_string()).collect()
}

/// `Off` is what every mirror did before #258: a deletion on either side is
/// reported, never propagated, and carries no reason.
#[tokio::test]
async fn off_leaves_deletions_on_both_sides_alone() {
    let h = history().await;
    let case = Case::new(&h, RefDeletionMode::Off)
        .with(DELETED_HERE, &h.b, None, Some(&h.b))
        .with(DELETED_THERE, &h.b, Some(&h.b), None);
    let f = Fixture::new(&h, case).await;

    let report = f.sync().await;

    assert_eq!(report.deleted, deleted(&[(DELETED_HERE, ""), (DELETED_THERE, "")]));
    assert!(report.deletions_applied.is_empty() && report.deletions_pending.is_empty());
    assert_eq!(report.failure_summary(), None);
    assert_eq!(f.remote(DELETED_HERE).await, Some(h.b.clone()));
    assert_eq!(f.local(DELETED_THERE).await, Some(h.b.clone()));
    for name in [DELETED_HERE, DELETED_THERE] {
        assert_eq!(f.state(name).await, (Some(RefSyncStatus::Diverged), None), "{name}");
    }
    assert!(f.queue().await.is_empty());
    assert!(f.audited(AUDIT_DELETION_APPLIED).await.is_empty());
}

/// `Auto`, deleted here: pushed as a deletion with a lease, recorded before
/// it lands with the sha it had, audited, forgotten, and never repeated.
#[tokio::test]
async fn auto_deletes_on_the_forge_and_records_how_to_restore_it() {
    let h = history().await;
    let case = Case::new(&h, RefDeletionMode::Auto).with(DELETED_HERE, &h.b, None, Some(&h.b));
    let f = Fixture::new(&h, case).await;

    let report = f.sync().await;

    assert_eq!(report.deletions_applied, [DELETED_HERE]);
    assert_eq!(report.failure_summary(), None);
    assert_eq!(f.remote(DELETED_HERE).await, None);
    assert_eq!(f.remote(MAIN).await, Some(h.a.clone()));
    let stored = f.stored().await;
    assert!(!stored.last_synced.contains_key(DELETED_HERE));
    assert!(!stored.ref_status.contains_key(DELETED_HERE));
    let applied = f.applied().await;
    assert_eq!(applied.len(), 1, "{applied:?}");
    assert_eq!(applied[0].ref_name, DELETED_HERE);
    assert_eq!(applied[0].side, DeletionSide::Remote);
    assert_eq!(applied[0].class, DeletionClass::Branch);
    assert_eq!(applied[0].expected_sha, h.b);
    assert_eq!(applied[0].decided_by, Some(f.actor()));
    assert!(applied[0].decided_at.is_some() && !applied[0].created_at.is_empty());
    let audit = f.audited(AUDIT_DELETION_APPLIED).await;
    assert_eq!(audit.len(), 1, "{audit:?}");
    assert_eq!(audit[0].actor, f.actor());
    assert_eq!(audit[0].target, REPO);
    assert_eq!(
        audit[0].detail.as_deref(),
        Some(format!("{}: remote {DELETED_HERE} at {}", f.mirror_id, h.b).as_str())
    );

    let again = f.sync().await;

    assert!(
        again.deletions_applied.is_empty() && again.deleted.is_empty(),
        "{again:?}"
    );
    assert_eq!(f.audited(AUDIT_DELETION_APPLIED).await.len(), 1);
    assert_eq!(f.applied().await.len(), 1, "the record outlives the deletion");
}

/// `Auto`, deleted on the forge: a branch and a tag leave the manifest and
/// the bare repo, each with its record, while their objects stay in the
/// repo's packs, which is what a restore recreates them from.
#[tokio::test]
async fn auto_deletes_here_and_the_objects_stay_in_the_packs() {
    let h = history().await;
    let mut case = Case::new(&h, RefDeletionMode::Auto)
        .with(DELETED_THERE, &h.b, Some(&h.b), None)
        .with(TAG, &h.c, Some(&h.c), None);
    case.max_deletions_per_run = Some(5);
    let f = Fixture::new(&h, case).await;

    let report = f.sync().await;

    assert_eq!(report.deletions_applied, [DELETED_THERE, TAG]);
    assert_eq!(report.failure_summary(), None);
    assert_eq!(f.local(DELETED_THERE).await, None);
    assert_eq!(f.local(TAG).await, None);
    assert_eq!(f.local(MAIN).await, Some(h.a.clone()));
    let applied = f.applied().await;
    let recorded: Vec<_> = applied
        .iter()
        .map(|r| (r.ref_name.as_str(), r.side, r.class, r.expected_sha.as_str()))
        .collect();
    assert_eq!(
        recorded,
        [
            (DELETED_THERE, DeletionSide::Local, DeletionClass::Branch, h.b.as_str()),
            (TAG, DeletionSide::Local, DeletionClass::Tag, h.c.as_str()),
        ]
    );
    let mirror = f.ctx.open_mirror(&f.repo).await.unwrap();
    let refs = gitquarry_mirror_external::git_remote::list_refs_with_sha(&mirror.path)
        .await
        .unwrap();
    assert!(!refs.contains_key(DELETED_THERE) && !refs.contains_key(TAG), "{refs:?}");
    for sha in [&h.b, &h.c] {
        assert_eq!(git(&mirror.path, &["cat-file", "-t", sha]).await, "commit");
    }
}

/// `Confirm`: queued and audited as pending, applied by the first run after
/// a user approves it, with the user as the one who decided.
#[tokio::test]
async fn confirm_queues_and_applies_only_after_approval() {
    let h = history().await;
    let case = Case::new(&h, RefDeletionMode::Confirm).with(DELETED_HERE, &h.b, None, Some(&h.b));
    let f = Fixture::new(&h, case).await;

    for _ in 0..2 {
        let report = f.sync().await;
        assert_eq!(report.deletions_pending, [DELETED_HERE]);
        assert!(report.deletions_applied.is_empty());
        assert_eq!(report.failure_summary(), None);
    }
    assert_eq!(f.remote(DELETED_HERE).await, Some(h.b.clone()));
    assert_eq!(
        f.state(DELETED_HERE).await,
        (Some(RefSyncStatus::Diverged), Some(RefStatusReason::DeletionPending))
    );
    let pending = f.audited(AUDIT_DELETION_PENDING).await;
    assert_eq!(pending.len(), 1, "queued once, not every run: {pending:?}");
    assert_eq!(pending[0].actor, f.actor());

    // A pre-serve run plans nothing and keeps the reason the sweep wrote.
    f.sync_as(SyncTrigger::PreServe).await;
    assert_eq!(f.state(DELETED_HERE).await.1, Some(RefStatusReason::DeletionPending));

    let entry = PendingRef {
        side: DeletionSide::Remote,
        ref_name: DELETED_HERE,
        expected_sha: &h.b,
    };
    approve(&f.ctx, &f.repo.uid, REPO, &f.mirror_id, entry, "alice")
        .await
        .unwrap();
    let report = f.sync().await;

    assert_eq!(report.deletions_applied, [DELETED_HERE]);
    assert_eq!(f.remote(DELETED_HERE).await, None);
    let queue = f.queue().await;
    assert_eq!(queue.len(), 1, "only the applied record is left: {queue:?}");
    assert_eq!(queue[0].status, PendingStatus::Applied);
    assert_eq!(queue[0].decided_by.as_deref(), Some("alice"));
    let audit = f.audited(AUDIT_DELETION_APPLIED).await;
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].actor, "alice");
}

/// An approval counts for the sha it was given for: the ref synced again at
/// another sha since is queued afresh and left alone.
#[tokio::test]
async fn an_approval_for_another_sha_is_never_applied() {
    let h = history().await;
    let case = Case::new(&h, RefDeletionMode::Confirm).with(DELETED_HERE, &h.b, None, Some(&h.b));
    let f = Fixture::new(&h, case).await;
    f.sync().await;
    let entry = PendingRef {
        side: DeletionSide::Remote,
        ref_name: DELETED_HERE,
        expected_sha: &h.b,
    };
    approve(&f.ctx, &f.repo.uid, REPO, &f.mirror_id, entry, "alice")
        .await
        .unwrap();
    git(&f.target, &["update-ref", DELETED_HERE, &h.c]).await;
    access::update_last_synced(
        f.ctx.backend().as_ref(),
        &f.ctx.cipher,
        &f.repo.uid,
        &f.mirror_id,
        DELETED_HERE,
        &h.c,
    )
    .await
    .unwrap();

    let report = f.sync().await;

    assert!(report.deletions_applied.is_empty());
    assert_eq!(report.deletions_pending, [DELETED_HERE]);
    assert_eq!(f.remote(DELETED_HERE).await, Some(h.c.clone()));
    let queue = f.queue().await;
    assert_eq!(queue.len(), 1);
    assert_eq!(
        (queue[0].status, queue[0].expected_sha.as_str()),
        (PendingStatus::Pending, h.c.as_str())
    );
    assert!(f.audited(AUDIT_DELETION_APPLIED).await.is_empty());
}

/// Deleted on one side, changed on the other since the last sync: a
/// conflict, never a deletion.
#[tokio::test]
async fn a_ref_changed_on_the_surviving_side_is_never_deleted() {
    let h = history().await;
    let mut case = Case::new(&h, RefDeletionMode::Auto)
        .with(DELETED_HERE, &h.b, None, Some(&h.c))
        .with(DELETED_THERE, &h.b, Some(&h.c), None);
    case.max_deletions_per_run = Some(5);
    let f = Fixture::new(&h, case).await;

    let report = f.sync().await;

    assert!(report.deletions_applied.is_empty());
    assert_eq!(f.remote(DELETED_HERE).await, Some(h.c.clone()));
    assert_eq!(f.local(DELETED_THERE).await, Some(h.c.clone()));
    for name in [DELETED_HERE, DELETED_THERE] {
        assert_eq!(
            f.state(name).await,
            (Some(RefSyncStatus::Diverged), Some(RefStatusReason::DeleteConflict)),
            "{name}"
        );
    }
}

/// Protected branches and tags and the branch `HEAD` points at are never
/// deleted, on either side.
#[tokio::test]
async fn protected_refs_and_head_are_never_deleted() {
    let h = history().await;
    let mut case = Case::new(&h, RefDeletionMode::Auto)
        .with("refs/heads/keep", &h.b, None, Some(&h.b))
        .with("refs/tags/v1", &h.c, Some(&h.c), None);
    case.remote.retain(|(name, _)| *name != MAIN);
    case.protected_branches = vec!["keep"];
    case.protected_tags = vec!["v1"];
    case.max_deletions_per_run = Some(5);
    let f = Fixture::new(&h, case).await;

    let report = f.sync().await;

    assert!(report.deletions_applied.is_empty());
    assert_eq!(report.failure_summary(), None);
    assert_eq!(f.remote("refs/heads/keep").await, Some(h.b.clone()));
    assert_eq!(f.local("refs/tags/v1").await, Some(h.c.clone()));
    assert_eq!(f.local(MAIN).await, Some(h.a.clone()));
    for name in ["refs/heads/keep", "refs/tags/v1", MAIN] {
        assert_eq!(f.state(name).await.1, Some(RefStatusReason::Protected), "{name}");
    }
}

/// A forge that lists no ref at all looks exactly like one where everything
/// was deleted: nothing is, and the mirror says why, once per run.
#[tokio::test]
async fn an_empty_forge_deletes_nothing_and_says_so() {
    let h = history().await;
    let mut case = Case::new(&h, RefDeletionMode::Auto).with(DELETED_THERE, &h.b, Some(&h.b), None);
    case.remote.clear();
    case.max_deletions_per_run = Some(5);
    let f = Fixture::new(&h, case).await;

    let report = f.sync().await;

    assert!(report.deletions_applied.is_empty());
    let summary = report.failure_summary().unwrap();
    assert!(
        summary.contains("deletions blocked") && summary.contains("local refs/heads/deleted-there"),
        "{summary}"
    );
    assert_eq!(f.local(DELETED_THERE).await, Some(h.b.clone()));
    assert_eq!(f.state(DELETED_THERE).await.1, Some(RefStatusReason::RemoteEmpty));
    let blocked = f.audited(AUDIT_DELETION_BLOCKED).await;
    assert_eq!(blocked.len(), 1);
    assert_eq!(blocked[0].actor, f.actor());
    assert!(f.applied().await.is_empty());
}

/// A breaker that stays tripped is audited when it trips, not on every sweep:
/// the sweep stores the message as `last_error`, and an identical one is not
/// audited again. No audit entry of the run carries the mirror's token.
#[tokio::test]
async fn a_breaker_that_stays_tripped_is_audited_once_and_no_entry_has_the_token() {
    let h = history().await;
    let mut case = Case::new(&h, RefDeletionMode::Auto).with(DELETED_THERE, &h.b, Some(&h.b), None);
    case.remote.clear();
    let f = Fixture::new(&h, case).await;

    let first = f.sync().await;
    access::set_mirror_error(
        f.ctx.backend().as_ref(),
        &f.ctx.cipher,
        &f.repo.uid,
        &f.mirror_id,
        first.failure_summary(),
    )
    .await
    .unwrap();
    let second = f.sync().await;

    assert_eq!(second.deletions_blocked, first.deletions_blocked);
    assert_eq!(f.audited(AUDIT_DELETION_BLOCKED).await.len(), 1);
    let every = gitquarry_core::storage::audit::list_recent(&f.ctx.backend(), &f.ctx.cipher)
        .await
        .unwrap();
    assert!(!every.is_empty());
    for entry in every {
        let text = format!("{} {} {} {:?}", entry.actor, entry.action, entry.target, entry.detail);
        assert!(!text.contains("test-token-258"), "{text}");
    }
}

/// More deletions than the per-run cap: none is applied, all are listed.
#[tokio::test]
async fn deletions_over_the_cap_are_all_held_back() {
    let h = history().await;
    // Three synced refs: the default cap is a tenth of them rounded up, 1.
    let case = Case::new(&h, RefDeletionMode::Auto)
        .with(DELETED_THERE, &h.b, Some(&h.b), None)
        .with(TAG, &h.c, Some(&h.c), None);
    let f = Fixture::new(&h, case).await;

    let report = f.sync().await;

    assert!(report.deletions_applied.is_empty());
    let summary = report.failure_summary().unwrap();
    assert!(summary.contains("cap of 1"), "{summary}");
    assert!(summary.contains(DELETED_THERE) && summary.contains(TAG), "{summary}");
    assert_eq!(f.local(DELETED_THERE).await, Some(h.b.clone()));
    assert_eq!(f.local(TAG).await, Some(h.c.clone()));
    assert_eq!(f.state(TAG).await.1, Some(RefStatusReason::DeletionCapped));
    assert_eq!(f.audited(AUDIT_DELETION_BLOCKED).await.len(), 1);
}

/// The pre-serve path has a timeout that could cut a deletion half way, so
/// it never deletes, whatever the mode.
#[tokio::test]
async fn a_pre_serve_run_never_deletes() {
    let h = history().await;
    let case = Case::new(&h, RefDeletionMode::Auto).with(DELETED_HERE, &h.b, None, Some(&h.b));
    let f = Fixture::new(&h, case).await;

    let report = f.sync_as(SyncTrigger::PreServe).await;

    assert!(report.deletions_applied.is_empty());
    assert_eq!(report.deleted, [DELETED_HERE]);
    assert_eq!(f.remote(DELETED_HERE).await, Some(h.b.clone()));
    assert!(f.queue().await.is_empty());

    let report = f.sync_as(SyncTrigger::Manual).await;
    assert_eq!(report.deletions_applied, [DELETED_HERE]);
}

/// The direction decides which side a deletion may reach.
#[tokio::test]
async fn a_one_way_mirror_deletes_only_on_the_side_it_writes() {
    let h = history().await;
    for direction in [SyncDirection::PushOnly, SyncDirection::PullOnly] {
        let mut case = Case::new(&h, RefDeletionMode::Auto)
            .with(DELETED_HERE, &h.b, None, Some(&h.b))
            .with(DELETED_THERE, &h.b, Some(&h.b), None);
        case.direction = direction;
        case.max_deletions_per_run = Some(5);
        let f = Fixture::new(&h, case).await;

        let report = f.sync().await;

        let (applied, kept) = match direction {
            SyncDirection::PushOnly => (DELETED_HERE, DELETED_THERE),
            _ => (DELETED_THERE, DELETED_HERE),
        };
        assert_eq!(report.deletions_applied, [applied], "{direction:?}");
        assert_eq!(
            f.state(kept).await.1,
            Some(RefStatusReason::DeletedOneSide),
            "{direction:?}"
        );
        assert_eq!(
            f.remote(DELETED_HERE).await.is_some(),
            direction == SyncDirection::PullOnly
        );
        assert_eq!(
            f.local(DELETED_THERE).await.is_some(),
            direction == SyncDirection::PushOnly
        );
    }
}

/// The lease is the sha the run planned against: a forge whose ref moves
/// between `ls-remote` and the push keeps it, and no record claims a
/// deletion that didn't happen.
#[tokio::test]
async fn a_ref_moved_on_the_forge_during_the_push_is_not_deleted() {
    let h = history().await;
    let case = Case::new(&h, RefDeletionMode::Auto).with(DELETED_HERE, &h.b, None, Some(&h.b));
    let f = Fixture::new(&h, case).await;
    // Leaving the quarantine is what lets the hook stand in for a second
    // pusher; git forbids ref updates from inside it.
    f.pre_receive(&format!(
        "unset GIT_QUARANTINE_PATH\ngit update-ref {DELETED_HERE} {}",
        h.c
    ));

    let report = f.sync().await;

    assert!(report.deletions_applied.is_empty(), "{report:?}");
    assert_eq!(f.remote(DELETED_HERE).await, Some(h.c.clone()));
    assert_eq!(
        f.state(DELETED_HERE).await,
        (Some(RefSyncStatus::Diverged), Some(RefStatusReason::DeleteConflict))
    );
    assert_eq!(f.stored().await.last_synced.get(DELETED_HERE), Some(&h.b));
    assert!(f.applied().await.is_empty());
    assert!(f.audited(AUDIT_DELETION_APPLIED).await.is_empty());
}

/// Whatever a sync would do to the forge, or here, waits: a push, and a
/// deletion of either side. No ref is marked for it, and the first sync after
/// unarchiving does it all.
#[tokio::test]
async fn an_archived_repo_syncs_no_ref_until_it_is_unarchived() {
    let h = history().await;
    let mut case = Case::new(&h, RefDeletionMode::Auto)
        .with(DELETED_HERE, &h.b, None, Some(&h.b))
        .with(DELETED_THERE, &h.b, Some(&h.b), None);
    case.local.push((NEW_ONE, &h.c));
    case.archived = true;
    case.max_deletions_per_run = Some(5);
    let f = Fixture::new(&h, case).await;
    let statuses = f.stored().await.ref_status;

    for trigger in [SyncTrigger::PreServe, SyncTrigger::Sweep, SyncTrigger::Manual] {
        let report = f.sync_as(trigger).await;

        assert!(report.archived, "{trigger:?}: {report:?}");
        assert_eq!((report.pushed, report.pulled), (0, 0), "{trigger:?}");
        assert!(report.errors.is_empty() && report.deletions_applied.is_empty());
        let told = report.failure_summary().unwrap_or_default();
        assert!(told.contains("archived"), "{told}");
        assert_eq!(f.remote(NEW_ONE).await, None, "{trigger:?}");
        assert_eq!(f.remote(DELETED_HERE).await, Some(h.b.clone()), "{trigger:?}");
        assert_eq!(f.local(DELETED_THERE).await, Some(h.b.clone()), "{trigger:?}");
        assert_eq!(f.stored().await.ref_status, statuses, "{trigger:?}");
        assert!(f.applied().await.is_empty(), "{trigger:?}");
    }

    set_archived(&f.ctx, &f.repo, false).await;
    let report = f.sync().await;
    assert!(!report.archived);
    assert_eq!(report.failure_summary(), None, "{report:?}");
    assert_eq!(f.remote(NEW_ONE).await, Some(h.c.clone()));
    assert_eq!(f.remote(DELETED_HERE).await, None);
    assert_eq!(f.local(DELETED_THERE).await, None);
}

/// The mirror's first sync that may delete holds its deletions back; one of an
/// archived repo does nothing and isn't it.
#[tokio::test]
async fn a_sync_of_an_archived_repo_does_not_make_the_mirror_ready_to_delete() {
    let h = history().await;
    let f = Fixture::new(&h, Case::new(&h, RefDeletionMode::Auto)).await;
    let (mut mirror, _etag) = domain::get(&f.ctx, &f.repo.uid, &f.mirror_id).await.unwrap().unwrap();
    mirror.deletions_ready = false;
    crate::store(&f.ctx, &f.repo, &mirror).await;
    set_archived(&f.ctx, &f.repo, true).await;

    sync_repo_mirrors(&f.ctx, &f.repo, SyncTrigger::Sweep).await.unwrap();

    let stored = f.stored().await;
    assert!(!stored.deletions_ready);
    assert_eq!(stored.last_notice, Some(SyncNotice::Archived));
}

/// Approved before the repo was archived: it stays approved, and is applied
/// once the repo is unarchived. Meanwhile none can be approved, only cancelled.
#[tokio::test]
async fn an_approved_deletion_waits_while_the_repo_is_archived() {
    let h = history().await;
    let mut case = Case::new(&h, RefDeletionMode::Confirm)
        .with(DELETED_HERE, &h.b, None, Some(&h.b))
        .with(TAG, &h.c, None, Some(&h.c));
    case.max_deletions_per_run = Some(5);
    let f = Fixture::new(&h, case).await;
    f.sync().await;
    let branch = PendingRef {
        side: DeletionSide::Remote,
        ref_name: DELETED_HERE,
        expected_sha: &h.b,
    };
    let tag = PendingRef {
        side: DeletionSide::Remote,
        ref_name: TAG,
        expected_sha: &h.c,
    };
    let uid = &f.repo.uid;
    approve(&f.ctx, uid, REPO, &f.mirror_id, branch, "alice").await.unwrap();
    set_archived(&f.ctx, &f.repo, true).await;

    let refused = approve(&f.ctx, uid, REPO, &f.mirror_id, tag, "alice").await;
    assert_eq!(
        refused.unwrap_err().downcast_ref::<DecisionRefused>(),
        Some(&DecisionRefused::Archived)
    );
    f.sync().await;
    assert_eq!(f.remote(DELETED_HERE).await, Some(h.b.clone()));
    assert_eq!(f.remote(TAG).await, Some(h.c.clone()));
    let status = async |name: &str| {
        let queue = f.queue().await;
        queue.iter().find(|entry| entry.ref_name == name).unwrap().status
    };
    assert_eq!(status(DELETED_HERE).await, PendingStatus::Approved);
    assert_eq!(status(TAG).await, PendingStatus::Pending);
    cancel(&f.ctx, uid, REPO, &f.mirror_id, tag, "alice").await.unwrap();

    set_archived(&f.ctx, &f.repo, false).await;
    let report = f.sync().await;
    assert_eq!(report.deletions_applied, [DELETED_HERE], "{report:?}");
    assert_eq!(f.remote(DELETED_HERE).await, None);
    assert_eq!(f.remote(TAG).await, Some(h.c.clone()));
}

/// Syncs `f` on a server that finds the repo archived once `when` holds.
async fn archived_during(f: &Fixture, when: impl Fn() -> bool + Send + Sync + 'static) -> SyncReport {
    let scratch = tempfile::tempdir().unwrap();
    let (server, repo, archiving) = archived_meanwhile(&f.ctx, &f.repo.uid, scratch.path(), when);
    let mirror = f.stored().await;
    let report = sync_mirror_once(&server, &repo, &mirror, SyncTrigger::Sweep)
        .await
        .unwrap();
    assert!(archiving.happened().await);
    report
}

#[tokio::test]
async fn a_repo_archived_during_a_sync_gets_no_further_push() {
    let h = history().await;
    let mut case = Case::new(&h, RefDeletionMode::Off);
    case.local.extend([(NEW_ONE, h.b.as_str()), (NEW_TWO, h.c.as_str())]);
    let f = Fixture::new(&h, case).await;
    let first = f.target.join(NEW_ONE);

    let report = archived_during(&f, move || first.exists()).await;

    assert!(report.archived, "{report:?}");
    assert_eq!(report.pushed, 1);
    assert_eq!(report.errors, []);
    assert_eq!(f.remote(NEW_ONE).await, Some(h.b.clone()));
    assert_eq!(f.remote(NEW_TWO).await, None);
    assert_eq!(f.state(NEW_ONE).await.0, Some(RefSyncStatus::InSync));
    assert_eq!(f.state(NEW_TWO).await, (None, None));

    set_archived(&f.ctx, &f.repo, false).await;
    f.sync().await;
    assert_eq!(f.remote(NEW_TWO).await, Some(h.c.clone()));
}

#[tokio::test]
async fn a_repo_archived_during_a_sync_has_no_further_ref_deleted() {
    let h = history().await;
    let mut case = Case::new(&h, RefDeletionMode::Auto)
        .with(NEW_ONE, &h.b, None, Some(&h.b))
        .with(NEW_TWO, &h.c, None, Some(&h.c));
    case.max_deletions_per_run = Some(5);
    let f = Fixture::new(&h, case).await;
    let first = f.target.join(NEW_ONE);

    let report = archived_during(&f, move || !first.exists()).await;

    assert!(report.archived, "{report:?}");
    assert_eq!(report.deletions_applied, [NEW_ONE]);
    assert_eq!(report.errors, []);
    assert_eq!(f.remote(NEW_TWO).await, Some(h.c.clone()));
    let applied = f.applied().await;
    assert_eq!(applied.len(), 1, "the deletion that waits left a record: {applied:?}");
    assert_eq!(applied[0].ref_name, NEW_ONE);

    set_archived(&f.ctx, &f.repo, false).await;
    f.sync().await;
    assert_eq!(f.remote(NEW_TWO).await, None);
}

/// The same for a deleted repo, whoever asks: its remote stays as it was until
/// the repo is restored, which picks up everything that waited.
#[tokio::test]
async fn a_deleted_repo_syncs_no_ref_until_it_is_restored() {
    let h = history().await;
    let mut case = Case::new(&h, RefDeletionMode::Auto)
        .with(DELETED_HERE, &h.b, None, Some(&h.b))
        .with(DELETED_THERE, &h.b, Some(&h.b), None);
    case.local.push((NEW_ONE, &h.c));
    case.max_deletions_per_run = Some(5);
    let f = Fixture::new(&h, case).await;
    let statuses = f.stored().await.ref_status;
    core_repo::delete(&f.ctx, &f.repo, REPO).await.unwrap();

    for trigger in [SyncTrigger::PreServe, SyncTrigger::Sweep, SyncTrigger::Manual] {
        let report = f.sync_as(trigger).await;

        assert_eq!((report.pushed, report.pulled), (0, 0), "{trigger:?}");
        assert!(report.errors.is_empty() && report.deletions_applied.is_empty());
        let told = report.failure_summary().unwrap_or_default();
        assert!(told.contains("repo is deleted"), "{told}");
        assert_eq!(f.remote(NEW_ONE).await, None, "{trigger:?}");
        assert_eq!(f.remote(DELETED_HERE).await, Some(h.b.clone()), "{trigger:?}");
        assert_eq!(f.local(DELETED_THERE).await, Some(h.b.clone()), "{trigger:?}");
        assert_eq!(f.stored().await.ref_status, statuses, "{trigger:?}");
    }

    core_repo::restore(&f.ctx, &f.repo).await.unwrap();
    let report = f.sync().await;
    assert_eq!(report.failure_summary(), None, "{report:?}");
    assert_eq!(f.remote(NEW_ONE).await, Some(h.c.clone()));
    assert_eq!(f.remote(DELETED_HERE).await, None);
    assert_eq!(f.local(DELETED_THERE).await, None);
}

/// Syncs `f` on a server that finds the repo deleted once `when` holds.
async fn deleted_during(f: &Fixture, when: impl Fn() -> bool + Send + Sync + 'static) -> SyncReport {
    let scratch = tempfile::tempdir().unwrap();
    let (server, repo, deleting) = deleted_meanwhile(&f.ctx, &f.repo.uid, scratch.path(), when);
    let mirror = f.stored().await;
    let report = sync_mirror_once(&server, &repo, &mirror, SyncTrigger::Sweep)
        .await
        .unwrap();
    assert!(deleting.happened().await);
    report
}

#[tokio::test]
async fn a_repo_deleted_during_a_sync_gets_no_further_push() {
    let h = history().await;
    let mut case = Case::new(&h, RefDeletionMode::Off);
    case.local.extend([(NEW_ONE, h.b.as_str()), (NEW_TWO, h.c.as_str())]);
    let f = Fixture::new(&h, case).await;
    let first = f.target.join(NEW_ONE);

    let report = deleted_during(&f, move || first.exists()).await;

    assert_eq!((report.pushed, report.errors.len()), (1, 0), "{report:?}");
    assert_eq!(f.remote(NEW_ONE).await, Some(h.b.clone()));
    assert_eq!(f.remote(NEW_TWO).await, None);
    assert_eq!(f.state(NEW_TWO).await, (None, None));

    core_repo::restore(&f.ctx, &f.repo).await.unwrap();
    f.sync().await;
    assert_eq!(f.remote(NEW_TWO).await, Some(h.c.clone()));
}

#[tokio::test]
async fn a_repo_deleted_during_a_sync_has_no_further_ref_deleted_on_the_forge() {
    let h = history().await;
    let mut case = Case::new(&h, RefDeletionMode::Auto)
        .with(NEW_ONE, &h.b, None, Some(&h.b))
        .with(NEW_TWO, &h.c, None, Some(&h.c));
    case.max_deletions_per_run = Some(5);
    let f = Fixture::new(&h, case).await;
    let first = f.target.join(NEW_ONE);

    let report = deleted_during(&f, move || !first.exists()).await;

    assert_eq!(report.deletions_applied, [NEW_ONE], "{report:?}");
    assert_eq!(report.errors, []);
    assert_eq!(f.remote(NEW_TWO).await, Some(h.c.clone()));
    assert_eq!(f.applied().await.len(), 1, "the deletion that waits left a record");

    core_repo::restore(&f.ctx, &f.repo).await.unwrap();
    f.sync().await;
    assert_eq!(f.remote(NEW_TWO).await, None);
}

type Edit = fn(&mut ExternalMirror);

/// Syncs `f` on a server that finds the mirror changed by `edit` once `when` holds.
async fn edited_during(f: &Fixture, when: impl Fn() -> bool + Send + Sync + 'static, edit: Edit) -> SyncReport {
    let scratch = tempfile::tempdir().unwrap();
    let mirror = f.stored().await;
    let id = mirror.id.clone();
    let (server, repo, editing) =
        changed_meanwhile(&f.ctx, &f.repo.uid, scratch.path(), when, |ctx, repo| async move {
            // As it is by then: the run records in it what it has done so far.
            let (mut mirror, _etag) = domain::get(&ctx, &repo.uid, &id).await.unwrap().unwrap();
            edit(&mut mirror);
            crate::store(&ctx, &repo, &mirror).await;
        });
    let report = sync_mirror_once(&server, &repo, &mirror, SyncTrigger::Sweep)
        .await
        .unwrap();
    assert!(editing.happened().await);
    report
}

#[tokio::test]
async fn a_mirror_changed_during_a_sync_pushes_nothing_more_by_what_it_was() {
    let edits: [(&str, Edit); 4] = [
        ("disabled", |m| m.enabled = false),
        ("pull only", |m| m.direction = SyncDirection::PullOnly),
        ("out of scope", |m| m.branch_patterns = ["main".to_string()].into()),
        ("elsewhere", |m| m.remote_url = "/nowhere/else.git".to_string()),
    ];
    for (what, edit) in edits {
        let h = history().await;
        let mut case = Case::new(&h, RefDeletionMode::Off);
        case.local.extend([(NEW_ONE, h.b.as_str()), (NEW_TWO, h.c.as_str())]);
        let f = Fixture::new(&h, case).await;
        let first = f.target.join(NEW_ONE);

        let report = edited_during(&f, move || first.exists(), edit).await;

        assert_eq!(f.remote(NEW_ONE).await, Some(h.b.clone()), "{what}");
        assert_eq!(f.remote(NEW_TWO).await, None, "{what}");
        assert_eq!((report.pushed, report.errors.len()), (1, 0), "{what}: {report:?}");
        let told = report.failure_summary().unwrap_or_default();
        assert!(told.contains("the mirror was changed"), "{what}: {told}");
        assert_eq!(f.state(NEW_TWO).await, (None, None), "{what}");
    }
}

/// What a label or a priority says changes no write.
#[tokio::test]
async fn a_mirror_renamed_during_a_sync_goes_on() {
    let h = history().await;
    let mut case = Case::new(&h, RefDeletionMode::Off);
    case.local.extend([(NEW_ONE, h.b.as_str()), (NEW_TWO, h.c.as_str())]);
    let f = Fixture::new(&h, case).await;
    let first = f.target.join(NEW_ONE);

    let report = edited_during(&f, move || first.exists(), |m| m.label = "renamed".to_string()).await;

    assert_eq!(report.failure_summary(), None);
    assert_eq!(f.remote(NEW_TWO).await, Some(h.c.clone()));
    assert_eq!(f.stored().await.label, "renamed");
}

#[tokio::test]
async fn deletions_turned_off_during_a_sync_delete_nothing_more_on_the_forge() {
    let h = history().await;
    let mut case = Case::new(&h, RefDeletionMode::Auto)
        .with(NEW_ONE, &h.b, None, Some(&h.b))
        .with(NEW_TWO, &h.c, None, Some(&h.c));
    case.max_deletions_per_run = Some(5);
    let f = Fixture::new(&h, case).await;
    let first = f.target.join(NEW_ONE);

    let report = edited_during(&f, move || !first.exists(), |m| m.deletions = RefDeletionMode::Off).await;

    assert_eq!(f.remote(NEW_TWO).await, Some(h.c.clone()));
    assert_eq!(report.deletions_applied, [NEW_ONE], "{report:?}");
    assert_eq!(f.applied().await.len(), 1, "the deletion left undone has a record");
}

/// Decision #278: a tag the forge deleted isn't deleted here while its
/// release exists. It is reported as kept, not as an error, nothing is
/// recorded as applied, and both the tag and the release survive every run;
/// once the release is deleted, the next run deletes the tag.
#[tokio::test]
async fn a_tag_with_a_release_is_not_deleted_here() {
    let h = history().await;
    let case = Case::new(&h, RefDeletionMode::Auto).with(TAG, &h.c, Some(&h.c), None);
    let f = Fixture::new(&h, case).await;
    let release = gitquarry_core::storage::remote::ReleaseMeta {
        tag: "v2".to_string(),
        title: "v2".to_string(),
        ..Default::default()
    };
    let _ = f.repo.remote.put_release(&release, None).await.unwrap();

    for _ in 0..2 {
        let report = f.sync().await;
        assert!(report.deletions_applied.is_empty(), "{report:?}");
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(report.failure_summary(), None);
        assert_eq!(report.deleted, [TAG.to_string()]);
        assert_eq!(f.local(TAG).await, Some(h.c.clone()));
        assert_eq!(
            f.state(TAG).await,
            (Some(RefSyncStatus::Diverged), Some(RefStatusReason::Protected))
        );
        assert!(f.applied().await.is_empty());
        let (_release, etag) = f.repo.remote.get_release("v2").await.unwrap();
        assert!(etag.is_some(), "the release survives");
    }

    f.repo.remote.delete_release("v2").await.unwrap();
    let report = f.sync().await;
    assert_eq!(report.deletions_applied, [TAG.to_string()], "{report:?}");
    assert_eq!(f.local(TAG).await, None);
}

/// A user's cancellation holds even after the mirror is switched to `Auto`.
#[tokio::test]
async fn a_cancelled_deletion_stays_cancelled_under_auto() {
    let h = history().await;
    let case = Case::new(&h, RefDeletionMode::Confirm).with(DELETED_HERE, &h.b, None, Some(&h.b));
    let f = Fixture::new(&h, case).await;
    f.sync().await;
    let entry = PendingRef {
        side: DeletionSide::Remote,
        ref_name: DELETED_HERE,
        expected_sha: &h.b,
    };
    cancel(&f.ctx, &f.repo.uid, REPO, &f.mirror_id, entry, "alice")
        .await
        .unwrap();
    let (mut mirror, _etag) = domain::get(&f.ctx, &f.repo.uid, &f.mirror_id).await.unwrap().unwrap();
    mirror.deletions = RefDeletionMode::Auto;
    crate::store(&f.ctx, &f.repo, &mirror).await;

    let report = f.sync().await;

    assert!(report.deletions_applied.is_empty());
    assert_eq!(f.remote(DELETED_HERE).await, Some(h.b.clone()));
    assert_eq!(f.state(DELETED_HERE).await.1, Some(RefStatusReason::DeletedOneSide));
}

/// git writes no branch that isn't a commit, so the served mirror lacks a ref
/// the manifest has. Twice, because only the second run writes to the served
/// mirror when it opens it: the pull of the first one changed the manifest.
#[tokio::test]
async fn a_ref_git_refuses_here_is_neither_deleted_on_the_forge_nor_pulled_over() {
    let h = history().await;
    let blob = git(h.work.path(), &["rev-parse", &format!("{}:f.txt", h.a)]).await;
    let mut case = Case::new(&h, RefDeletionMode::Auto).with(DELETED_HERE, &h.a, Some(&blob), Some(&h.a));
    let never_synced = "refs/heads/never-synced";
    case.local.push((never_synced, &blob));
    case.remote.push((never_synced, &h.b));
    let new_there = "refs/heads/new-there";
    case.remote.push((new_there, &h.c));
    let f = Fixture::new(&h, case).await;

    for run in 0..2 {
        let report = f.sync().await;

        assert!(report.deletions_applied.is_empty(), "{report:?}");
        assert!(report.deleted.is_empty(), "{report:?}");
        let failed: Vec<_> = report.errors.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(failed, [DELETED_HERE, never_synced], "run {run}");
        assert_eq!(git(&f.target, &["rev-parse", DELETED_HERE]).await, h.a);
        let (manifest, _) = f.repo.remote.get_manifest().await.unwrap();
        assert_eq!(manifest.refs[DELETED_HERE], blob);
        assert_eq!(manifest.refs[never_synced], blob);
        assert_eq!(manifest.refs[new_there], h.c);
    }
}

/// The served mirror keeps such a ref at the commit it had, which is not a
/// pull that was never stored: taking it for one would have git refuse the ref
/// again and end the run there.
#[tokio::test]
async fn a_synced_branch_that_became_a_blob_here_fails_alone() {
    let h = history().await;
    let blob = git(h.work.path(), &["rev-parse", &format!("{}:f.txt", h.a)]).await;
    let turned = "refs/heads/turned";
    let new_there = "refs/heads/new-there";
    let mut case = Case::new(&h, RefDeletionMode::Auto).with(turned, &h.a, Some(&h.a), Some(&h.a));
    case.remote.push((new_there, &h.c));
    let f = Fixture::new(&h, case).await;
    let (mut manifest, etag) = f.repo.remote.get_manifest().await.unwrap();
    manifest.refs.insert(turned.to_string(), blob.clone());
    let _ = f.repo.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();

    for run in 0..2 {
        let report = f.sync().await;

        let failed: Vec<_> = report.errors.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(failed, [turned], "run {run}");
        assert_eq!(f.local(turned).await, Some(blob.clone()));
        assert_eq!(f.remote(turned).await, Some(h.a.clone()));
        assert_eq!(f.local(new_there).await, Some(h.c.clone()));
        assert_eq!(f.stored().await.last_synced.get(turned), Some(&h.a));
    }
}

/// The first run that may delete forgets what it last synced of the refs
/// missing here, and one that git refuses is only missing from the served
/// mirror.
#[tokio::test]
async fn the_first_deleting_run_remembers_a_ref_git_refuses_here() {
    let h = history().await;
    let blob = git(h.work.path(), &["rev-parse", &format!("{}:f.txt", h.a)]).await;
    let case = Case::new(&h, RefDeletionMode::Auto).with(DELETED_HERE, &h.a, Some(&blob), Some(&h.a));
    let f = Fixture::new(&h, case).await;
    let (mut mirror, _etag) = domain::get(&f.ctx, &f.repo.uid, &f.mirror_id).await.unwrap().unwrap();
    mirror.deletions_ready = false;
    crate::store(&f.ctx, &f.repo, &mirror).await;

    f.sync().await;

    assert_eq!(f.stored().await.last_synced.get(DELETED_HERE), Some(&h.a));
}

/// The hook of a push stores it from a process of its own, so for a while the
/// server's cache still answers with the manifest from before.
#[tokio::test]
async fn a_branch_just_pushed_here_is_deleted_when_the_forge_deleted_it() {
    let h = history().await;
    let case = Case::new(&h, RefDeletionMode::Auto).with(DELETED_THERE, &h.b, Some(&h.a), None);
    let f = Fixture::new(&h, case).await;
    let cached = AppContext {
        backend: Arc::new(CachedBackend::new(f.ctx.backend(), CacheConfig::default())),
        mirrors_root: f.ctx.mirrors_root.clone(),
        ..ctx(&f._root.path().join("cached"))
    };
    let repo = cached.resolve_repo(REPO).await.unwrap().unwrap();
    let served = cached.open_mirror(&repo).await.unwrap().path.clone();
    let (mut manifest, etag) = f.repo.remote.get_manifest().await.unwrap();
    manifest.refs.insert(DELETED_THERE.to_string(), h.b.clone());
    let _ = f.repo.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
    git(&served, &["update-ref", DELETED_THERE, &h.b]).await;
    assert_eq!(repo.remote.get_manifest().await.unwrap().0.refs[DELETED_THERE], h.a);
    assert_eq!(f.local(DELETED_THERE).await.as_ref(), Some(&h.b));
    let mirror = f.stored().await;

    let report = sync_mirror_once(&cached, &repo, &mirror, SyncTrigger::Sweep)
        .await
        .unwrap();

    assert_eq!(report.failure_summary(), None);
    assert_eq!(report.deletions_applied, [DELETED_THERE]);
    assert_eq!(f.local(DELETED_THERE).await, None);
}

/// `f` as a server sees it that has just read the repo, its mirror and its queue: its
/// cache goes on answering with them, whatever another process writes.
async fn server_of(f: &Fixture) -> (AppContext, ResolvedRepo) {
    let mut cache = CacheConfig::default();
    cache.ttl = std::time::Duration::from_secs(60 * 60);
    let server = AppContext {
        backend: Arc::new(CachedBackend::new(f.ctx.backend(), cache)),
        ..ctx(&f._root.path().join("server"))
    };
    let repo = server.resolve_repo(REPO).await.unwrap().unwrap();
    repo.remote.get_repo_config().await.unwrap();
    server.open_mirror(&repo).await.unwrap();
    domain::get(&server, &repo.uid, &f.mirror_id).await.unwrap().unwrap();
    list_pending(&server, &repo.uid, &f.mirror_id).await.unwrap();
    (server, repo)
}

async fn synced_by_server(f: &Fixture, (server, repo): &(AppContext, ResolvedRepo)) -> SyncReport {
    let mirror = f.stored().await;
    sync_mirror_once(server, repo, &mirror, SyncTrigger::Sweep)
        .await
        .unwrap()
}

async fn change_config(f: &Fixture, change: impl FnOnce(&mut RepoConfig)) {
    let (mut config, etag) = f.repo.remote.get_repo_config().await.unwrap();
    change(&mut config);
    let backend = f.ctx.backend();
    let uid = f.repo.uid.as_str();
    let stored = gitquarry_core::storage::settings::put_repo_config(
        backend.as_ref(),
        uid,
        &config,
        etag.as_deref(),
        &f.ctx.cipher,
    )
    .await;
    assert_eq!(stored.unwrap(), gitquarry_core::storage::Cas::Ok);
}

#[tokio::test]
async fn refs_another_process_has_just_protected_are_not_deleted() {
    let h = history().await;
    let mut case = Case::new(&h, RefDeletionMode::Auto)
        .with(DELETED_HERE, &h.b, None, Some(&h.b))
        .with(DELETED_THERE, &h.c, Some(&h.c), None);
    case.max_deletions_per_run = Some(5);
    let f = Fixture::new(&h, case).await;
    let server = server_of(&f).await;
    change_config(&f, |config| {
        config
            .protected_branches
            .extend(["deleted-here", "deleted-there"].map(str::to_string));
    })
    .await;

    let report = synced_by_server(&f, &server).await;

    assert!(report.deletions_applied.is_empty(), "{report:?}");
    assert_eq!(f.remote(DELETED_HERE).await, Some(h.b));
    assert_eq!(f.local(DELETED_THERE).await, Some(h.c));
    assert!(f.applied().await.is_empty());
}

#[tokio::test]
async fn an_approval_another_process_has_just_cancelled_deletes_nothing() {
    let h = history().await;
    let case = Case::new(&h, RefDeletionMode::Confirm).with(DELETED_HERE, &h.b, None, Some(&h.b));
    let f = Fixture::new(&h, case).await;
    f.sync().await;
    let entry = || PendingRef {
        side: DeletionSide::Remote,
        ref_name: DELETED_HERE,
        expected_sha: &h.b,
    };
    approve(&f.ctx, &f.repo.uid, REPO, &f.mirror_id, entry(), "alice")
        .await
        .unwrap();
    let server = server_of(&f).await;
    cancel(&f.ctx, &f.repo.uid, REPO, &f.mirror_id, entry(), "alice")
        .await
        .unwrap();

    let report = synced_by_server(&f, &server).await;

    assert!(report.deletions_applied.is_empty(), "{report:?}");
    assert_eq!(f.remote(DELETED_HERE).await, Some(h.b));
}

/// Another server pushed the branch to the forge and recorded it as synced: missing from
/// the refs this one still has cached, it looks deleted here.
#[tokio::test]
async fn a_branch_another_process_has_just_pushed_here_is_not_deleted_on_the_forge() {
    let h = history().await;
    let case = Case::new(&h, RefDeletionMode::Auto).with(DELETED_HERE, &h.b, None, Some(&h.b));
    let f = Fixture::new(&h, case).await;
    let server = server_of(&f).await;
    let (mut manifest, etag) = f.repo.remote.get_manifest().await.unwrap();
    manifest.refs.insert(DELETED_HERE.to_string(), h.b.clone());
    let _ = f.repo.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();

    let report = synced_by_server(&f, &server).await;

    assert!(report.deletions_applied.is_empty(), "{report:?}");
    assert_eq!(f.remote(DELETED_HERE).await, Some(h.b));
    assert!(f.applied().await.is_empty());
}

/// The forge of the mirror isn't there, so a sync that starts leaves its error.
#[tokio::test]
async fn a_mirror_or_repo_another_process_has_just_turned_off_is_not_synced() {
    for delete_repo in [false, true] {
        let h = history().await;
        let f = Fixture::new(&h, Case::new(&h, RefDeletionMode::Auto)).await;
        crate::point_at(&f.ctx, &f.repo, &f.mirror_id, &f.target.with_file_name("nowhere.git")).await;
        let (server, repo) = server_of(&f).await;
        if delete_repo {
            change_config(&f, |config| config.deleted_at = Some(1)).await;
        } else {
            let mut mirror = f.stored().await;
            mirror.enabled = false;
            crate::store(&f.ctx, &f.repo, &mirror).await;
        }

        sync_repo_mirrors(&server, &repo, SyncTrigger::Sweep).await.unwrap();

        assert_eq!(f.stored().await.last_error, None, "delete_repo: {delete_repo}");
    }
}

/// One run of a mirror that deletes [`DELETED_THERE`] here, in a server whose
/// bucket does `twist` and which has a spool. The run's report, and that server's parts.
async fn deleted_behind(f: &Fixture, twist: Twist) -> (SyncReport, Arc<Twisted>, Arc<SpooledBackend>) {
    let bucket = Twisted::new(f.ctx.backend(), twist);
    let spool = Arc::new(SpooledBackend::new(
        Arc::clone(&bucket) as Arc<dyn Backend>,
        f._root.path().join("spool"),
    ));
    let server = AppContext {
        backend: Arc::clone(&spool) as Arc<dyn Backend>,
        ..ctx(&f._root.path().join("server"))
    };
    let repo = server.resolve_repo(REPO).await.unwrap().unwrap();
    let report = synced_by_server(f, &(server, repo)).await;
    (report, bucket, spool)
}

#[tokio::test]
async fn a_deletion_here_that_failed_never_lands_later() {
    let h = history().await;
    let case = Case::new(&h, RefDeletionMode::Auto).with(DELETED_THERE, &h.b, Some(&h.b), None);
    let f = Fixture::new(&h, case).await;

    let (report, _bucket, spool) = deleted_behind(&f, Twist::Fails).await;

    assert!(report.deletions_applied.is_empty(), "{report:?}");
    assert!(f.applied().await.is_empty());
    let recovered = spool.recover_pending().await.unwrap();
    assert_eq!((recovered.resolved, recovered.still_pending), (1, 0));
    assert_eq!(f.local(DELETED_THERE).await, Some(h.b));
}

#[tokio::test]
async fn a_deletion_here_that_may_land_later_keeps_its_record() {
    let h = history().await;
    let case = Case::new(&h, RefDeletionMode::Auto).with(DELETED_THERE, &h.b, Some(&h.b), None);
    let f = Fixture::new(&h, case).await;

    let (report, bucket, spool) = deleted_behind(&f, Twist::KeepsFailing).await;

    assert!(report.deletions_applied.is_empty(), "{report:?}");
    bucket.heal();
    let recovered = spool.recover_pending().await.unwrap();
    assert_eq!(recovered.still_pending, 0);
    assert_eq!(f.applied_shas().await, [h.b]);
}

#[tokio::test]
async fn a_deletion_here_whose_answer_was_lost_is_applied() {
    let h = history().await;
    let case = Case::new(&h, RefDeletionMode::Auto).with(DELETED_THERE, &h.b, Some(&h.b), None);
    let f = Fixture::new(&h, case).await;
    let server = AppContext {
        backend: Twisted::new(f.ctx.backend(), Twist::LandsThenFails),
        ..ctx(&f._root.path().join("server"))
    };
    let repo = server.resolve_repo(REPO).await.unwrap().unwrap();

    let report = synced_by_server(&f, &(server, repo)).await;

    assert_eq!(report.deletions_applied, [DELETED_THERE]);
    assert_eq!(f.local(DELETED_THERE).await, None);
    assert_eq!(f.applied().await.len(), 1);
}

#[tokio::test]
async fn a_deletion_on_the_forge_whose_answer_was_lost_is_applied() {
    let h = history().await;
    let case = Case::new(&h, RefDeletionMode::Auto).with(DELETED_HERE, &h.b, None, Some(&h.b));
    let f = Fixture::new(&h, case).await;
    f.hook("reference-transaction", DIES_BEFORE_ANSWERING);

    let report = f.sync().await;

    assert_eq!(f.remote(DELETED_HERE).await, None);
    assert_eq!(report.deletions_applied, [DELETED_HERE]);
    assert_eq!(f.applied_shas().await, [h.b]);
    assert_eq!(f.audited(AUDIT_DELETION_APPLIED).await.len(), 1);
}

#[tokio::test]
async fn a_deletion_on_a_forge_that_goes_away_keeps_its_record() {
    let h = history().await;
    let case = Case::new(&h, RefDeletionMode::Auto).with(DELETED_HERE, &h.b, None, Some(&h.b));
    let f = Fixture::new(&h, case).await;
    f.hook("reference-transaction", GOES_AWAY_BEFORE_ANSWERING);

    let report = f.sync().await;

    assert!(report.deletions_applied.is_empty(), "{report:?}");
    std::fs::rename(f.target.join("HEAD.away"), f.target.join("HEAD")).unwrap();
    assert_eq!(f.remote(DELETED_HERE).await, None);
    assert_eq!(f.applied_shas().await, [h.b]);
}

/// The deletion landed unanswered, and somebody pushed another commit under
/// that name before the forge was asked about it.
#[tokio::test]
async fn a_deletion_on_the_forge_of_a_ref_since_pushed_again_keeps_its_record() {
    let h = history().await;
    let case = Case::new(&h, RefDeletionMode::Auto).with(DELETED_HERE, &h.b, None, Some(&h.b));
    let f = Fixture::new(&h, case).await;
    // Written by hand: `git update-ref` would run this hook again.
    f.hook(
        "reference-transaction",
        &format!(
            "#!/bin/sh\nif [ \"$1\" = committed ]; then echo {} >{DELETED_HERE}; kill -9 $PPID; fi\n",
            h.c
        ),
    );

    let report = f.sync().await;

    assert!(report.deletions_applied.is_empty(), "{report:?}");
    assert_eq!(f.remote(DELETED_HERE).await, Some(h.c));
    assert_eq!(f.applied_shas().await, [h.b]);
}

#[tokio::test]
async fn a_deletion_the_forge_did_not_make_leaves_no_record() {
    for script in ["exit 1", "kill -9 $PPID"] {
        let h = history().await;
        let case = Case::new(&h, RefDeletionMode::Auto).with(DELETED_HERE, &h.b, None, Some(&h.b));
        let f = Fixture::new(&h, case).await;
        f.pre_receive(script);

        let report = f.sync().await;

        assert_eq!(report.errors.len(), 1, "{script}: {report:?}");
        assert_eq!(f.remote(DELETED_HERE).await, Some(h.b), "{script}");
        assert!(f.applied().await.is_empty(), "{script}");
    }
}

/// What expired is still there for whoever restores the repo.
#[tokio::test]
async fn a_repo_deleted_during_a_sync_pulls_nothing_and_purges_nothing() {
    let h = history().await;
    let mut case = Case::new(&h, RefDeletionMode::Off);
    case.local.push((NEW_ONE, &h.b));
    case.remote.push((NEW_TWO, &h.c));
    let f = Fixture::new(&h, case).await;
    let long_ago = gitquarry_core::storage::audit::format_unix_secs(1_600_000_000);
    f.store_applied("applied-old", &long_ago).await;
    let first = f.target.join(NEW_ONE);

    deleted_during(&f, move || first.exists()).await;

    assert_eq!(f.local(NEW_TWO).await, None);
    assert_eq!(f.applied().await.len(), 1);

    core_repo::restore(&f.ctx, &f.repo).await.unwrap();
    f.sync().await;
    assert_eq!(f.local(NEW_TWO).await, Some(h.c.clone()));
    assert!(f.applied().await.is_empty());
}

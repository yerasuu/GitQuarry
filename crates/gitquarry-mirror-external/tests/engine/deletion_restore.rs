//! Restoring a ref a mirror deleted (#286): recreated on the side it was
//! deleted from, at the sha of its record, never over a ref that exists
//! again, and never deleted again by the next runs.
//!
//! Each case lets a real [`sync_mirror_once`] apply the deletion first, against
//! a plain bare repo standing in for the forge, so the record restored from
//! is the one the sync writes.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::backup::report::{BackupRun, Outcome, Trigger};
use gitquarry_core::backup::schedule;
use gitquarry_core::storage::Backend;
use gitquarry_core::storage::audit::{AuditEntry, format_unix_secs};
use gitquarry_core::storage::remote::MANIFEST_SUFFIX;
use gitquarry_core::storage::settings::{get_settings, put_settings};
use gitquarry_mirror_external::access::{self, ExternalMirror, RefDeletionMode, SyncDirection};
use gitquarry_mirror_external::deletion::{
    AUDIT_DELETION_RESTORED, DeletionSide, PendingDeletion, PendingStatus, RestoreRefused, RestoreRequest,
    list_pending, preview_restore, restorable, restore_deleted_ref,
};
use gitquarry_mirror_external::divergence::MirrorRefName;
use gitquarry_mirror_external::domain;
use gitquarry_mirror_external::engine::{SyncReport, SyncTrigger, sync_mirror_once};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{Work, ctx, git};
use s3db::{CacheConfig, CachedBackend};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const MAIN: &str = "refs/heads/main";
const BRANCH: &str = "refs/heads/topic";
const TAG: &str = "refs/tags/v2";
const REPO: &str = "alice/restore";

/// Commit `a` on `main`, with two children only `topic` (`b`) and `v2`
/// (`c`) reach.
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

/// One repo with one `Auto` mirror whose target is a local bare repo. Both
/// sides start with `main`, `topic` and `v2` synced.
struct Fixture {
    root: tempfile::TempDir,
    ctx: AppContext,
    repo: ResolvedRepo,
    mirror_id: String,
    _target_dir: tempfile::TempDir,
    target: PathBuf,
}

impl Fixture {
    async fn new(h: &History, direction: SyncDirection) -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let ctx = ctx(root.path());
        let repo = gitquarry_test_support::repo(&ctx, REPO).await;
        h.work.push(&repo, MAIN).await;
        let synced = [(MAIN, &h.a), (BRANCH, &h.b), (TAG, &h.c)];
        let (mut manifest, etag) = repo.remote.get_manifest().await.unwrap();
        manifest.refs = synced.iter().map(|(n, s)| (n.to_string(), s.to_string())).collect();
        let _ = repo.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
        let (mut config, etag) = repo.remote.get_repo_config().await.unwrap();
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
        for (name, sha) in synced {
            git(&target, &["update-ref", name, sha]).await;
        }

        let (mut settings, etag) = get_settings(ctx.backend().as_ref(), &ctx.cipher).await.unwrap();
        settings.mirror_extra_hosts.push("example.invalid".to_string());
        let _ = put_settings(ctx.backend().as_ref(), &settings, etag.as_deref(), &ctx.cipher)
            .await
            .unwrap();
        let mirror = domain::create(
            &ctx,
            &repo.uid,
            ExternalMirror {
                remote_url: "https://example.invalid/acme/target.git".to_string(),
                token: gitquarry_mirror_external::publish::MirrorToken::new("test-token-286".to_string()),
                enabled: true,
                direction,
                label: "target".to_string(),
                deletions: RefDeletionMode::Auto,
                max_deletions_per_run: Some(5),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        for (name, sha) in synced {
            access::update_last_synced(ctx.backend().as_ref(), &ctx.cipher, &repo.uid, &mirror.id, name, sha)
                .await
                .unwrap();
        }
        crate::point_at(&ctx, &repo, &mirror.id, &target).await;
        Fixture {
            root,
            ctx,
            repo,
            mirror_id: mirror.id,
            _target_dir: target_dir,
            target,
        }
    }

    /// The mirror as stored.
    async fn mirror(&self) -> ExternalMirror {
        let (mirror, _etag) = domain::get(&self.ctx, &self.repo.uid, &self.mirror_id)
            .await
            .unwrap()
            .unwrap();
        mirror
    }

    async fn sync(&self) -> SyncReport {
        let report = sync_mirror_once(&self.ctx, &self.repo, &self.mirror().await, SyncTrigger::Sweep)
            .await
            .unwrap();
        assert_eq!(report.failure_summary(), None, "{report:?}");
        report
    }

    /// Deletes `names` on the forge and lets one run apply the deletions
    /// here.
    async fn deleted_on_the_forge(&self, names: &[&str]) {
        for name in names {
            git(&self.target, &["update-ref", "-d", name]).await;
        }
        let report = self.sync().await;
        assert_eq!(report.deletions_applied, names, "{report:?}");
    }

    /// Deletes `names` here and lets one run apply the deletions on the
    /// forge.
    async fn deleted_here(&self, names: &[&str]) {
        let (mut manifest, etag) = self.repo.remote.get_manifest().await.unwrap();
        for name in names {
            manifest.refs.remove(*name);
        }
        let _ = self.repo.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
        let report = self.sync().await;
        assert_eq!(report.deletions_applied, names, "{report:?}");
    }

    async fn restore(
        &self,
        side: DeletionSide,
        ref_name: &str,
    ) -> anyhow::Result<gitquarry_mirror_external::deletion::RestorePlan> {
        let request = RestoreRequest {
            side,
            ref_name,
            expected_sha: None,
            new_name: None,
        };
        restore_deleted_ref(&self.ctx, &self.repo, &self.mirror().await, request, "alice").await
    }

    async fn restore_as(
        &self,
        side: DeletionSide,
        ref_name: &str,
        new_name: &str,
    ) -> anyhow::Result<gitquarry_mirror_external::deletion::RestorePlan> {
        let new_name: MirrorRefName = new_name.parse().unwrap();
        let request = RestoreRequest {
            side,
            ref_name,
            expected_sha: None,
            new_name: Some(&new_name),
        };
        restore_deleted_ref(&self.ctx, &self.repo, &self.mirror().await, request, "alice").await
    }

    /// `BRANCH` exists again on both sides, at `sha`.
    async fn branch_is_back_at(&self, sha: &str) {
        let (mut manifest, etag) = self.repo.remote.get_manifest().await.unwrap();
        manifest.refs.insert(BRANCH.to_string(), sha.to_string());
        let _ = self.repo.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
        git(&self.target, &["update-ref", BRANCH, sha]).await;
        self.sync().await;
        assert_eq!(self.last_synced(BRANCH).await.as_deref(), Some(sha));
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

    async fn records(&self) -> Vec<PendingDeletion> {
        list_pending(&self.ctx, &self.repo.uid, &self.mirror_id).await.unwrap()
    }

    async fn last_synced(&self, name: &str) -> Option<String> {
        self.mirror().await.last_synced.get(name).cloned()
    }

    async fn set_retention(&self, days: u32) {
        let (mut mirror, _etag) = domain::get(&self.ctx, &self.repo.uid, &self.mirror_id)
            .await
            .unwrap()
            .unwrap();
        mirror.applied_retention_days = Some(days);
        crate::store(&self.ctx, &self.repo, &mirror).await;
    }

    /// Backdates the only record there is.
    async fn record_is_days_old(&self, days: u64) {
        let records = s3db::Collection::new_owned(format!(
            "repos/{}/mirrors/{}/pending-deletions",
            self.repo.uid, self.mirror_id
        ));
        let (backend, cipher) = (self.ctx.backend.as_ref(), &self.ctx.cipher);
        let name = records.list_names(backend).await.unwrap().remove(0);
        let (record, etag) = records.get::<PendingDeletion>(backend, cipher, &name).await.unwrap();
        let at = gitquarry_wire::time::unix_secs() - days * 24 * 60 * 60;
        let record = PendingDeletion {
            created_at: format_unix_secs(at),
            ..record.unwrap()
        };
        let _ = records
            .put(backend, cipher, &name, &record, etag.as_deref())
            .await
            .unwrap();
    }

    /// Turns on backups to `replica`, which forget what is gone here by the next run.
    async fn back_up_to(&self, replica: &Path) {
        let (backend, cipher) = (self.ctx.backend.as_ref(), &self.ctx.cipher);
        let _ = backend
            .put_cas(".conf/encryption.json", b"{\"salt\":\"abc\"}".to_vec(), None)
            .await
            .unwrap();
        let (mut settings, etag) = get_settings(backend, cipher).await.unwrap();
        settings.backup_dest = Some(format!("path:{}", replica.display()));
        settings.backup_snapshot = Some(false);
        settings.backup_delete_grace_days = Some(0);
        let _ = put_settings(backend, &settings, etag.as_deref(), cipher).await.unwrap();
    }

    async fn audited(&self, action: &str) -> Vec<AuditEntry> {
        gitquarry_core::storage::audit::list_recent(&self.ctx.backend(), &self.ctx.cipher)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.action == action)
            .collect()
    }
}

fn refused(result: anyhow::Result<impl std::fmt::Debug>) -> RestoreRefused {
    result
        .expect_err("refused")
        .downcast::<RestoreRefused>()
        .expect("a RestoreRefused")
}

/// A branch and a tag the forge deleted and `Auto` deleted here come back
/// here at their recorded shas, readable, with their records marked restored
/// and audited as the acting user.
#[tokio::test]
async fn a_branch_and_a_tag_deleted_here_are_restored_here() {
    let h = history().await;
    let f = Fixture::new(&h, SyncDirection::Bidirectional).await;
    f.deleted_on_the_forge(&[BRANCH, TAG]).await;
    assert_eq!(f.local(BRANCH).await, None);

    for (name, sha) in [(BRANCH, &h.b), (TAG, &h.c)] {
        let plan = f.restore(DeletionSide::Local, name).await.unwrap();
        assert!(!plan.already_there);
        assert_eq!(plan.record.expected_sha, *sha);
        assert_eq!(f.local(name).await.as_ref(), Some(sha));
    }

    let mirror = f.ctx.open_mirror(&f.repo).await.unwrap();
    assert_eq!(git(&mirror.path, &["rev-parse", TAG]).await, h.c);
    assert_eq!(git(&mirror.path, &["cat-file", "-t", &h.b]).await, "commit");
    drop(mirror);
    let records = f.records().await;
    assert_eq!(records.len(), 2, "{records:?}");
    for record in &records {
        assert_eq!(record.status, PendingStatus::Restored);
        assert_eq!(record.restored_by.as_deref(), Some("alice"));
        assert!(record.restored_at.is_some());
        assert!(!restorable(&f.mirror().await, record));
    }
    let audit = f.audited(AUDIT_DELETION_RESTORED).await;
    assert_eq!(audit.len(), 2, "{audit:?}");
    assert!(audit.iter().all(|e| e.actor == "alice" && e.target == REPO));
    assert!(
        audit
            .iter()
            .any(|e| e.detail.as_deref() == Some(format!("{}: local {TAG} at {}", f.mirror_id, h.c).as_str()))
    );

    let again = f.restore(DeletionSide::Local, TAG).await;
    assert_eq!(refused(again), RestoreRefused::NoRecord);
}

/// Restored here while the forge still lacks it, the tag isn't recorded as
/// synced: the next run sees a tag new to the forge, which a bidirectional
/// mirror pushes, and no run deletes it again.
#[tokio::test]
async fn a_tag_restored_into_a_repo_without_head_does_not_become_it() {
    let h = history().await;
    let f = Fixture::new(&h, SyncDirection::Bidirectional).await;
    f.deleted_on_the_forge(&[TAG]).await;
    let (mut manifest, etag) = f.repo.remote.get_manifest().await.unwrap();
    manifest.head = None;
    let _ = f.repo.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();

    f.restore(DeletionSide::Local, TAG).await.unwrap();

    let (manifest, _) = f.repo.remote.get_manifest().await.unwrap();
    assert_eq!(manifest.refs.get(TAG), Some(&h.c));
    assert_eq!(manifest.head, None);
}

#[tokio::test]
async fn a_bidirectional_mirror_pushes_a_tag_restored_here_and_never_deletes_it() {
    let h = history().await;
    let f = Fixture::new(&h, SyncDirection::Bidirectional).await;
    f.deleted_on_the_forge(&[TAG]).await;
    f.restore(DeletionSide::Local, TAG).await.unwrap();
    assert_eq!(f.last_synced(TAG).await, None);

    for _ in 0..2 {
        let report = f.sync().await;
        assert!(report.deletions_applied.is_empty(), "{report:?}");
    }

    assert_eq!(f.local(TAG).await, Some(h.c.clone()));
    assert_eq!(f.remote(TAG).await, Some(h.c.clone()));
    assert_eq!(f.last_synced(TAG).await, Some(h.c.clone()));
    let records = f.records().await;
    assert_eq!(records.len(), 1, "no new deletion: {records:?}");
}

/// A pull-only mirror can't push the restored tag, so it stays here only,
/// and is still never deleted again.
#[tokio::test]
async fn a_pull_only_mirror_leaves_a_tag_restored_here_on_this_side_only() {
    let h = history().await;
    let f = Fixture::new(&h, SyncDirection::PullOnly).await;
    f.deleted_on_the_forge(&[TAG]).await;
    f.restore(DeletionSide::Local, TAG).await.unwrap();

    for _ in 0..2 {
        let report = f.sync().await;
        assert!(report.deletions_applied.is_empty(), "{report:?}");
    }

    assert_eq!(f.local(TAG).await, Some(h.c.clone()));
    assert_eq!(f.remote(TAG).await, None);
    assert_eq!(f.last_synced(TAG).await, None);
    assert_eq!(f.records().await.len(), 1);
}

/// A ref of that name made since is never overwritten; the record stays
/// restorable.
#[tokio::test]
async fn a_local_restore_refuses_a_ref_that_exists_again_at_another_sha() {
    let h = history().await;
    let f = Fixture::new(&h, SyncDirection::PullOnly).await;
    f.deleted_on_the_forge(&[TAG]).await;
    let (mut manifest, etag) = f.repo.remote.get_manifest().await.unwrap();
    manifest.refs.insert(TAG.to_string(), h.b.clone());
    let _ = f.repo.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();

    let result = f.restore(DeletionSide::Local, TAG).await;

    assert_eq!(refused(result), RestoreRefused::RefExists { sha: h.b.clone() });
    assert_eq!(f.local(TAG).await, Some(h.b.clone()));
    assert_eq!(f.records().await[0].status, PendingStatus::Applied);
}

/// git can't hold a ref inside the name of another: with both in the
/// manifest no mirror of the repo could be synced again.
#[tokio::test]
async fn a_local_restore_refuses_a_ref_nested_with_one_made_since() {
    let h = history().await;
    for (deleted, made) in [(TAG, "refs/tags/v2/rc1"), (BRANCH, "refs/heads/topic/a")] {
        let f = Fixture::new(&h, SyncDirection::PullOnly).await;
        f.deleted_on_the_forge(&[deleted]).await;
        let (mut manifest, etag) = f.repo.remote.get_manifest().await.unwrap();
        manifest.refs.insert(made.to_string(), h.a.clone());
        let _ = f.repo.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();

        let request = RestoreRequest {
            side: DeletionSide::Local,
            ref_name: deleted,
            expected_sha: None,
            new_name: None,
        };
        let previewed = preview_restore(&f.ctx, &f.repo, &f.mirror().await, request).await;
        let result = f.restore(DeletionSide::Local, deleted).await;

        for refusal in [refused(previewed), refused(result)] {
            assert!(refusal.to_string().contains(&format!("'{made}'")), "{refusal}");
        }
        assert_eq!(f.repo.remote.get_manifest().await.unwrap().0, manifest);
        assert_eq!(f.records().await[0].status, PendingStatus::Applied);
        f.ctx.open_mirror(&f.repo).await.expect("the mirror still syncs");
    }
}

/// A record whose objects are gone can't be restored.
#[tokio::test]
async fn a_restore_refuses_when_the_objects_are_gone() {
    let h = history().await;
    let f = Fixture::new(&h, SyncDirection::PullOnly).await;
    f.deleted_on_the_forge(&[TAG]).await;
    let collection = s3db::Collection::new_owned(format!(
        "{}/{}/mirrors/{}/pending-deletions",
        gitquarry_core::storage::REPOS_PREFIX,
        f.repo.uid,
        f.mirror_id
    ));
    let names = collection.list_names(f.ctx.backend().as_ref()).await.unwrap();
    let (record, etag) = collection
        .get::<PendingDeletion>(f.ctx.backend().as_ref(), &f.ctx.cipher, &names[0])
        .await
        .unwrap();
    let record = PendingDeletion {
        expected_sha: "1".repeat(40),
        ..record.unwrap()
    };
    let _ = collection
        .put(
            f.ctx.backend().as_ref(),
            &f.ctx.cipher,
            &names[0],
            &record,
            etag.as_deref(),
        )
        .await
        .unwrap();

    let result = f.restore(DeletionSide::Local, TAG).await;

    assert_eq!(refused(result), RestoreRefused::ObjectsMissing);
    assert_eq!(f.local(TAG).await, None);
}

/// The repo's own policy still applies to a restore here.
#[tokio::test]
async fn a_local_restore_goes_through_the_repos_policy() {
    let h = history().await;
    let f = Fixture::new(&h, SyncDirection::PullOnly).await;
    f.deleted_on_the_forge(&[TAG]).await;
    let (mut config, etag) = f.repo.remote.get_repo_config().await.unwrap();
    config.archived = true;
    let _ = gitquarry_core::storage::settings::put_repo_config(
        f.ctx.backend().as_ref(),
        f.repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &f.ctx.cipher,
    )
    .await
    .unwrap();

    let result = f.restore(DeletionSide::Local, TAG).await;

    assert_eq!(refused(result), RestoreRefused::Archived);
    assert_eq!(f.local(TAG).await, None);
}

/// A preview makes every check and writes nothing.
#[tokio::test]
async fn a_preview_writes_nothing() {
    let h = history().await;
    let f = Fixture::new(&h, SyncDirection::PullOnly).await;
    f.deleted_on_the_forge(&[TAG]).await;
    let request = RestoreRequest {
        side: DeletionSide::Local,
        ref_name: TAG,
        expected_sha: Some(&h.c),
        new_name: None,
    };

    let plan = preview_restore(&f.ctx, &f.repo, &f.mirror().await, request)
        .await
        .unwrap();

    assert_eq!(plan.record.expected_sha, h.c);
    assert!(!plan.already_there);
    assert_eq!(f.local(TAG).await, None);
    assert_eq!(f.records().await[0].status, PendingStatus::Applied);
    let other_sha = RestoreRequest {
        expected_sha: Some(&h.b),
        ..request
    };
    let result = preview_restore(&f.ctx, &f.repo, &f.mirror().await, other_sha).await;
    assert_eq!(refused(result), RestoreRefused::NoRecord);
}

/// A branch deleted on the forge because it was deleted here goes back to
/// the forge only, under a lease that the forge has no such ref; the next
/// runs neither delete it there again nor, push-only, bring it back here.
#[tokio::test]
async fn a_branch_deleted_on_the_forge_is_restored_there() {
    let h = history().await;
    let f = Fixture::new(&h, SyncDirection::PushOnly).await;
    f.deleted_here(&[BRANCH]).await;
    assert_eq!(f.remote(BRANCH).await, None);

    let plan = f.restore(DeletionSide::Remote, BRANCH).await.unwrap();

    assert!(!plan.already_there);
    assert_eq!(f.remote(BRANCH).await, Some(h.b.clone()));
    assert_eq!(f.local(BRANCH).await, None);
    assert_eq!(f.last_synced(BRANCH).await, None);
    assert_eq!(f.records().await[0].status, PendingStatus::Restored);
    for _ in 0..2 {
        let report = f.sync().await;
        assert!(report.deletions_applied.is_empty(), "{report:?}");
    }
    assert_eq!(f.remote(BRANCH).await, Some(h.b.clone()));
    assert_eq!(f.local(BRANCH).await, None);
}

#[tokio::test]
async fn an_archived_repo_gets_no_deleted_ref_put_back_on_the_forge() {
    let h = history().await;
    let f = Fixture::new(&h, SyncDirection::PushOnly).await;
    f.deleted_here(&[BRANCH]).await;
    gitquarry_test_support::set_archived(&f.ctx, &f.repo, true).await;

    let result = f.restore(DeletionSide::Remote, BRANCH).await;

    assert_eq!(refused(result), RestoreRefused::Archived);
    assert_eq!(f.remote(BRANCH).await, None);
    assert_eq!(f.records().await[0].status, PendingStatus::Applied);
}

/// Restored on the forge while this repo holds the same sha again, the
/// branch is recorded as synced at once.
#[tokio::test]
async fn a_remote_restore_records_the_ref_when_both_sides_agree() {
    let h = history().await;
    let f = Fixture::new(&h, SyncDirection::PushOnly).await;
    f.deleted_here(&[BRANCH]).await;
    let (mut manifest, etag) = f.repo.remote.get_manifest().await.unwrap();
    manifest.refs.insert(BRANCH.to_string(), h.b.clone());
    let _ = f.repo.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();

    f.restore(DeletionSide::Remote, BRANCH).await.unwrap();

    assert_eq!(f.remote(BRANCH).await, Some(h.b.clone()));
    assert_eq!(f.last_synced(BRANCH).await, Some(h.b.clone()));
}

/// A ref of that name on the forge is never overwritten.
#[tokio::test]
async fn a_remote_restore_refuses_a_ref_that_exists_there_again() {
    let h = history().await;
    let f = Fixture::new(&h, SyncDirection::PushOnly).await;
    f.deleted_here(&[BRANCH]).await;
    git(&f.target, &["update-ref", BRANCH, &h.c]).await;

    let result = f.restore(DeletionSide::Remote, BRANCH).await;

    assert_eq!(refused(result), RestoreRefused::RefExists { sha: h.c.clone() });
    assert_eq!(f.remote(BRANCH).await, Some(h.c.clone()));
    assert_eq!(f.records().await[0].status, PendingStatus::Applied);
}

/// The ref the forge creates between the check and the push loses the
/// lease: the push is refused and nothing is overwritten.
#[tokio::test]
async fn a_remote_restore_loses_its_lease_to_a_ref_created_meanwhile() {
    let h = history().await;
    let f = Fixture::new(&h, SyncDirection::PushOnly).await;
    f.deleted_here(&[BRANCH]).await;
    // The forge's own hook stands in for a second pusher; leaving the
    // quarantine is what lets it update a ref at all.
    let hook = f.target.join("hooks").join("pre-receive");
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\nunset GIT_QUARANTINE_PATH\ngit update-ref {BRANCH} {}\n",
            h.c
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let result = f.restore(DeletionSide::Remote, BRANCH).await;

    assert!(result.is_err());
    assert_eq!(f.remote(BRANCH).await, Some(h.c.clone()));
    assert_eq!(f.records().await[0].status, PendingStatus::Applied);
}

#[tokio::test]
async fn a_restore_across_a_purge_does_not_bring_the_repo_back() {
    let h = history().await;
    let f = Fixture::new(&h, SyncDirection::Bidirectional).await;
    f.deleted_on_the_forge(&[BRANCH]).await;
    let prefix = format!("repos/{}/", f.repo.uid);
    let purged = f.ctx.remote_for_uid(&f.repo.uid);
    let racing = Arc::new(Interrupted::new(
        Arc::clone(&f.ctx.backend),
        Before::Put,
        format!("{prefix}{MANIFEST_SUFFIX}"),
        async move { purged.delete_all().await.unwrap() },
    ));
    let scratch = tempfile::tempdir().unwrap();
    let server = AppContext {
        backend: Arc::clone(&racing) as Arc<dyn Backend>,
        ..ctx(scratch.path())
    };
    let repo = ResolvedRepo {
        remote: server.remote_for_uid(&f.repo.uid),
        uid: f.repo.uid.clone(),
    };
    let request = RestoreRequest {
        side: DeletionSide::Local,
        ref_name: BRANCH,
        expected_sha: None,
        new_name: None,
    };

    let restored = restore_deleted_ref(&server, &repo, &f.mirror().await, request, "alice").await;

    assert!(racing.happened().await, "nothing was written");
    let left = f.ctx.backend().list_prefix(&prefix).await.unwrap();
    assert_eq!(left, [], "{restored:?}");
    let error = restored.unwrap_err().to_string();
    assert!(error.contains("purged"), "{error}");
}

#[tokio::test]
async fn a_branch_whose_name_is_taken_again_is_restored_under_another() {
    const RESCUED: &str = "refs/heads/rescued";
    for side in [DeletionSide::Local, DeletionSide::Remote] {
        let h = history().await;
        let f = Fixture::new(&h, SyncDirection::Bidirectional).await;
        match side {
            DeletionSide::Local => f.deleted_on_the_forge(&[BRANCH]).await,
            DeletionSide::Remote => f.deleted_here(&[BRANCH]).await,
        }
        f.branch_is_back_at(&h.a).await;
        let taken = f.restore(side, BRANCH).await;
        assert_eq!(refused(taken), RestoreRefused::RefExists { sha: h.a.clone() });

        let plan = f.restore_as(side, BRANCH, RESCUED).await.unwrap();

        assert_eq!((plan.ref_name.as_str(), plan.already_there), (RESCUED, false));
        let restored = match side {
            DeletionSide::Local => f.local(RESCUED).await,
            DeletionSide::Remote => f.remote(RESCUED).await,
        };
        assert_eq!(restored.as_ref(), Some(&h.b), "{side:?}");
        // The mirror still knows the branch that kept the name.
        assert_eq!(f.last_synced(BRANCH).await.as_ref(), Some(&h.a), "{side:?}");
        assert_eq!(f.records().await[0].status, PendingStatus::Restored);
        let audit = f.audited(AUDIT_DELETION_RESTORED).await;
        let detail = format!("{}: {} {BRANCH} at {} as {RESCUED}", f.mirror_id, side.as_str(), h.b);
        assert_eq!(audit[0].detail.as_deref(), Some(detail.as_str()));

        let report = f.sync().await;
        assert!(report.deletions_applied.is_empty(), "{report:?}");
        for (name, sha) in [(BRANCH, &h.a), (RESCUED, &h.b)] {
            assert_eq!(f.local(name).await.as_ref(), Some(sha), "{side:?} {name}");
            assert_eq!(f.remote(name).await.as_ref(), Some(sha), "{side:?} {name}");
        }
    }
}

#[tokio::test]
async fn another_name_must_be_free_and_of_the_same_kind() {
    let h = history().await;
    let f = Fixture::new(&h, SyncDirection::Bidirectional).await;
    f.deleted_on_the_forge(&[BRANCH]).await;
    let (before, _) = f.repo.remote.get_manifest().await.unwrap();

    for (name, expected) in [
        (MAIN, RestoreRefused::RefExists { sha: h.a.clone() }),
        (
            "refs/heads/main/rescued",
            RestoreRefused::Nested {
                other: MAIN.to_string(),
            },
        ),
        ("refs/tags/rescued", RestoreRefused::OtherKind),
    ] {
        let result = f.restore_as(DeletionSide::Local, BRANCH, name).await;
        assert_eq!(refused(result), expected, "{name}");
    }

    let (after, _) = f.repo.remote.get_manifest().await.unwrap();
    assert_eq!(after.refs, before.refs);
    assert_eq!(f.records().await[0].status, PendingStatus::Applied);
}

/// The server's cache still has the retention that had let the record expire when a
/// scheduled backup prunes the last copy of what it restores.
#[tokio::test]
async fn a_scheduled_backup_obeys_a_retention_another_process_has_just_raised() {
    let h = history().await;
    let f = Fixture::new(&h, SyncDirection::Bidirectional).await;
    f.deleted_on_the_forge(&[BRANCH]).await;
    f.record_is_days_old(10).await;
    f.set_retention(7).await;
    let whole = f.repo.remote.list_pack_names().await.unwrap().remove(0);
    let packs = tempfile::tempdir().unwrap();
    let rest = gitquarry_core::git::pack_objects_for_push(&h.work.git_dir(), &h.c, &[], packs.path())
        .await
        .unwrap()
        .unwrap();
    f.repo
        .remote
        .upload_pack(&rest.base_name, &rest.pack_path, &rest.idx_path)
        .await
        .unwrap();
    let replica = tempfile::tempdir().unwrap();
    f.back_up_to(replica.path()).await;
    scheduled_backup(&f.ctx).await;
    f.repo.remote.delete_pack(&whole).await.unwrap();
    scheduled_backup(&f.ctx).await;
    let mut cache = CacheConfig::default();
    cache.ttl = Duration::from_secs(60 * 60);
    let server = AppContext {
        backend: Arc::new(CachedBackend::new(Arc::clone(&f.ctx.backend), cache)),
        ..ctx(&f.root.path().join("server"))
    };
    domain::get(&server, &f.repo.uid, &f.mirror_id).await.unwrap().unwrap();

    f.set_retention(30).await;
    let run = scheduled_backup(&server).await;

    assert_eq!(run.kept_total, 2, "{:?}", run.kept);
    let replica = gitquarry_test_support::backend(replica.path());
    let kept = replica
        .list_prefix(&format!("repos/{}/objects/pack/{whole}", f.repo.uid))
        .await
        .unwrap();
    assert_eq!(kept.len(), 2);
}

async fn scheduled_backup(server: &AppContext) -> BackupRun {
    let run = schedule::run_once(server, Trigger::Scheduled, gitquarry_mirror_external::kept_objects)
        .await
        .unwrap();
    assert_eq!(run.outcome, Outcome::Ok, "{:?} {:?}", run.error, run.failures);
    run
}

/// `f` as a server sees it that has just read the repo's config and refs: its cache goes
/// on answering with them, whatever another process writes.
async fn server_of(f: &Fixture) -> (AppContext, ResolvedRepo) {
    let mut cache = CacheConfig::default();
    cache.ttl = Duration::from_secs(60 * 60);
    let server = AppContext {
        backend: Arc::new(CachedBackend::new(f.ctx.backend(), cache)),
        ..ctx(&f.root.path().join("server"))
    };
    let repo = server.resolve_repo(REPO).await.unwrap().unwrap();
    repo.remote.get_repo_config().await.unwrap();
    repo.remote.get_manifest().await.unwrap();
    (server, repo)
}

const DELETED_BRANCH: RestoreRequest<'static> = RestoreRequest {
    side: DeletionSide::Local,
    ref_name: BRANCH,
    expected_sha: None,
    new_name: None,
};

#[tokio::test]
async fn a_ref_is_not_restored_into_a_repo_another_process_has_just_archived() {
    let h = history().await;
    let f = Fixture::new(&h, SyncDirection::Bidirectional).await;
    f.deleted_on_the_forge(&[BRANCH]).await;
    let (server, repo) = server_of(&f).await;
    let (mut config, etag) = f.repo.remote.get_repo_config().await.unwrap();
    config.archived = true;
    let uid = f.repo.uid.as_str();
    let _ = gitquarry_core::storage::settings::put_repo_config(
        f.ctx.backend().as_ref(),
        uid,
        &config,
        etag.as_deref(),
        &f.ctx.cipher,
    )
    .await
    .unwrap();

    let restored = restore_deleted_ref(&server, &repo, &f.mirror().await, DELETED_BRANCH, "alice").await;

    assert_eq!(refused(restored), RestoreRefused::Archived);
    assert_eq!(f.local(BRANCH).await, None);
}

/// Taken for already there, the record would be settled and the next repack would drop the
/// history that only it keeps.
#[tokio::test]
async fn a_ref_another_process_has_just_deleted_is_restored() {
    let h = history().await;
    let f = Fixture::new(&h, SyncDirection::Bidirectional).await;
    let (server, repo) = server_of(&f).await;
    f.deleted_on_the_forge(&[BRANCH]).await;

    let plan = restore_deleted_ref(&server, &repo, &f.mirror().await, DELETED_BRANCH, "alice")
        .await
        .unwrap();

    assert!(!plan.already_there);
    assert_eq!(f.local(BRANCH).await, Some(h.b));
}

/// Recorded as synced with the ref this server still has cached, it would be deleted from
/// the forge again by the next run.
#[tokio::test]
async fn a_ref_restored_on_the_forge_stays_when_this_repo_has_just_lost_it() {
    let h = history().await;
    let f = Fixture::new(&h, SyncDirection::Bidirectional).await;
    let (server, repo) = server_of(&f).await;
    f.deleted_here(&[BRANCH]).await;
    let request = RestoreRequest {
        side: DeletionSide::Remote,
        ..DELETED_BRANCH
    };

    restore_deleted_ref(&server, &repo, &f.mirror().await, request, "alice")
        .await
        .unwrap();

    assert_eq!(f.last_synced(BRANCH).await, None);
    assert!(f.sync().await.deletions_applied.is_empty());
    assert_eq!(f.remote(BRANCH).await, Some(h.b));
}

#[tokio::test]
async fn a_deleted_repo_gets_no_deleted_ref_put_back_on_the_forge() {
    let h = history().await;
    let f = Fixture::new(&h, SyncDirection::PushOnly).await;
    f.deleted_here(&[BRANCH]).await;
    gitquarry_core::domain::repo::delete(&f.ctx, &f.repo, "").await.unwrap();

    assert_eq!(
        refused(f.restore(DeletionSide::Remote, BRANCH).await),
        RestoreRefused::Deleted
    );
    assert_eq!(f.remote(BRANCH).await, None);

    gitquarry_core::domain::repo::restore(&f.ctx, &f.repo).await.unwrap();
    f.restore(DeletionSide::Remote, BRANCH).await.unwrap();
    assert_eq!(f.remote(BRANCH).await, Some(h.b.clone()));
}

/// The page it is asked from shows the mirror as it was: the ref would go to a
/// forge the mirror no longer names.
#[tokio::test]
async fn a_ref_is_not_put_back_by_a_mirror_changed_since() {
    let h = history().await;
    let f = Fixture::new(&h, SyncDirection::PushOnly).await;
    f.deleted_here(&[BRANCH]).await;
    let seen = f.mirror().await;
    crate::point_at(&f.ctx, &f.repo, &f.mirror_id, Path::new("/nowhere/else.git")).await;
    let request = RestoreRequest {
        side: DeletionSide::Remote,
        ref_name: BRANCH,
        expected_sha: None,
        new_name: None,
    };

    let result = restore_deleted_ref(&f.ctx, &f.repo, &seen, request, "alice").await;

    assert_eq!(f.remote(BRANCH).await, None);
    let refused = format!("{:?}", result.unwrap_err());
    assert!(refused.contains("the mirror was changed"), "{refused}");
    assert_eq!(f.records().await[0].status, PendingStatus::Applied);
}

/// The next remote may be another project, where the ref was never deleted. What
/// was deleted here is restorable all the same, and the commits of both stay kept.
#[tokio::test]
async fn a_deletion_on_a_former_remote_is_not_restored_on_the_one_after() {
    let h = history().await;
    let f = Fixture::new(&h, SyncDirection::Bidirectional).await;
    f.deleted_here(&[BRANCH]).await;
    f.deleted_on_the_forge(&[TAG]).await;
    let mut mirror = f.mirror().await;
    mirror.remote_generation = "next".to_string();
    crate::store(&f.ctx, &f.repo, &mirror).await;

    let kept = gitquarry_mirror_external::deletion::restore_points(f.ctx.backend.as_ref(), &f.ctx.cipher, &f.repo.uid)
        .await
        .unwrap();
    assert_eq!(kept.len(), 2, "{kept:?}");
    let refused_there = f.restore(DeletionSide::Remote, BRANCH).await;
    assert_eq!(refused(refused_there), RestoreRefused::NoRecord);
    assert_eq!(f.remote(BRANCH).await, None);

    f.restore(DeletionSide::Local, TAG).await.unwrap();
    assert_eq!(f.local(TAG).await, Some(h.c.clone()));
}

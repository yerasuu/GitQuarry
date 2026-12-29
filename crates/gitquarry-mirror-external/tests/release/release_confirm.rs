//! Release deletions under `Confirm` (§9.5, #523), against `FakeGitHub`: a
//! release or asset deleted on one side waits in the mirror's deletion queue,
//! beside the refs and never in their place, and is deleted by a later pass
//! only once a user approved it at the precondition it was judged on.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::release;
use gitquarry_core::storage::remote::TrashKind;
use gitquarry_forge_clients::github::GitHubForge;
use gitquarry_forge_clients::{Pacing, ReleaseApi};
use gitquarry_i18n::Locale;
use gitquarry_mirror_external::access::{ExternalMirror, ExternalMirrorProvider, RefDeletionMode, SyncDirection};
use gitquarry_mirror_external::deletion::{
    self, DecisionRefused, DeletionCandidate, DeletionClass, DeletionDecision, DeletionPlan, DeletionSide,
    PendingDeletion, PendingKind, PendingRelease, PendingStatus, ReleaseDeletion,
};
use gitquarry_mirror_external::domain;
use gitquarry_mirror_external::engine::{self, SyncTrigger};
use gitquarry_mirror_external::publish::MirrorToken;
use gitquarry_mirror_external::releases::{
    self, AssetSkip, ReleaseDeletionBlock, ReleaseDeletionPreview, ReleaseSide, ReleaseSkip,
};
use gitquarry_test_support::fake_github::FakeGitHub;
use gitquarry_test_support::{Work, ctx, git};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::time::Duration;

const REPO: &str = "team/proj";

struct World {
    _dir: tempfile::TempDir,
    _work: Work,
    ctx: AppContext,
    repo: ResolvedRepo,
    mirror: ExternalMirror,
    fake: FakeGitHub,
}

/// A repo with `main` and tags `v1` to `v3`, mirrored both ways to the fake
/// with release sync on, `Confirm` deletions and the given cap.
async fn world(cap: Option<u32>) -> World {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let repo = gitquarry_test_support::repo(&ctx, REPO).await;
    let work = Work::new().await;
    work.commit(&[("f.txt", "one\n")], "one").await;
    for tag in ["v1", "v2", "v3"] {
        git(work.path(), &["tag", tag]).await;
    }
    work.push(&repo, "refs/heads/main").await;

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

    let fake = FakeGitHub::start("acme", "demo").await;
    let mirror = domain::create(
        &ctx,
        &repo.uid,
        ExternalMirror {
            remote_url: fake.repo_url("acme", "demo"),
            token: MirrorToken::new(fake.token.clone()),
            provider: ExternalMirrorProvider::GitHub,
            direction: SyncDirection::Bidirectional,
            enabled: true,
            sync_releases: true,
            label: "github".to_string(),
            deletions: RefDeletionMode::Confirm,
            max_deletions_per_run: cap,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    World {
        _dir: dir,
        _work: work,
        ctx,
        repo,
        mirror,
        fake,
    }
}

impl World {
    async fn sweep(&self) {
        engine::sync_repo_mirrors(&self.ctx, &self.repo, SyncTrigger::Sweep)
            .await
            .unwrap();
    }

    async fn pass(&self) -> releases::ReleaseReport {
        releases::sync_releases_once(&self.ctx, &self.repo, &self.mirror, SyncTrigger::Sweep, 0)
            .await
            .unwrap()
    }

    /// Local releases on `tags`, published by one sweep.
    async fn synced(&self, tags: &[&str]) {
        for tag in tags {
            let _ = release::create(
                &self.ctx,
                &self.repo,
                tag,
                "One",
                "notes of One",
                false,
                false,
                "alice",
                Locale::En,
            )
            .await
            .unwrap();
        }
        self.sweep().await;
        assert_eq!(self.fake.releases().len(), tags.len());
    }

    async fn local_etag(&self, tag: &str) -> Option<String> {
        self.repo.remote.get_release(tag).await.unwrap().1
    }

    fn forge(&self) -> GitHubForge {
        let pacing = Pacing {
            min_write_gap: Duration::ZERO,
            max_attempts: 1,
            max_inline_wait: Duration::from_secs(5),
        };
        GitHubForge::with_pacing(&self.fake.repo_url("acme", "demo"), &self.fake.token, pacing).unwrap()
    }

    fn forge_id(&self, tag: &str) -> u64 {
        self.fake.releases().into_iter().find(|r| r.tag_name == tag).unwrap().id
    }

    async fn delete_on_forge(&self, tag: &str) {
        self.forge().delete_release(self.forge_id(tag)).await.unwrap();
    }

    async fn queue(&self) -> Vec<PendingDeletion> {
        deletion::list_pending(&self.ctx, &self.repo.uid, &self.mirror.id)
            .await
            .unwrap()
    }

    async fn approve(&self, entry: PendingRelease<'_>) -> anyhow::Result<()> {
        deletion::approve_release(&self.ctx, &self.repo.uid, REPO, &self.mirror.id, entry, "alice").await
    }

    async fn cancel(&self, entry: PendingRelease<'_>) -> anyhow::Result<()> {
        deletion::cancel_release(&self.ctx, &self.repo.uid, REPO, &self.mirror.id, entry, "alice").await
    }

    async fn audited(&self, action: &str) -> Vec<String> {
        gitquarry_core::storage::audit::list_recent(&self.ctx.backend(), &self.ctx.cipher)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.action == action)
            .map(|e| format!("{} {}", e.actor, e.detail.unwrap_or_default()))
            .collect()
    }

    async fn add_local_asset(&self, tag: &str, name: &str, bytes: &[u8]) {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        let sha256: String = Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect();
        let cas = release::add_asset(
            &self.ctx,
            &self.repo,
            release::NewAsset {
                tag,
                filename: name,
                source: file.path(),
                size: bytes.len() as u64,
                sha256: &sha256,
                uploaded_by: "alice",
                signature: None,
                locale: Locale::En,
            },
        )
        .await
        .unwrap();
        assert_eq!(cas, gitquarry_core::storage::Cas::Ok);
    }
}

fn refused(result: anyhow::Result<()>) -> DecisionRefused {
    match result.unwrap_err().downcast::<DecisionRefused>() {
        Ok(refused) => refused,
        Err(other) => panic!("expected a refusal, got {other:#}"),
    }
}

fn only_release(queue: &[PendingDeletion]) -> &PendingDeletion {
    let releases: Vec<_> = queue.iter().filter(|e| e.kind == PendingKind::Release).collect();
    assert_eq!(releases.len(), 1, "{queue:?}");
    releases[0]
}

#[tokio::test]
async fn a_release_deleted_on_the_forge_waits_in_the_queue_until_approved() {
    let w = world(None).await;
    w.synced(&["v1"]).await;
    w.delete_on_forge("v1").await;
    let etag = w.local_etag("v1").await.unwrap();

    let report = w.pass().await;
    assert!(report.deleted.is_empty(), "{report:?}");
    assert_eq!(
        report.skipped,
        vec![("v1".to_string(), ReleaseSkip::DeletionNeedsConfirm)]
    );
    let queue = w.queue().await;
    let entry = only_release(&queue);
    assert_eq!(
        (
            entry.side,
            entry.tag.as_str(),
            entry.asset.as_deref(),
            entry.class,
            entry.status
        ),
        (
            DeletionSide::Local,
            "v1",
            None,
            DeletionClass::Release,
            PendingStatus::Pending
        )
    );
    assert_eq!(entry.precondition, etag);
    assert!(entry.ref_name.is_empty() && entry.expected_sha.is_empty());
    let queued = w.audited(deletion::AUDIT_DELETION_PENDING).await;
    assert_eq!(queued.len(), 1, "{queued:?}");
    assert!(queued[0].contains("local release v1 at"), "{queued:?}");

    w.pass().await;
    assert_eq!(w.queue().await, queue, "a second pass changed the queue");
    assert_eq!(w.audited(deletion::AUDIT_DELETION_PENDING).await.len(), 1);
    assert!(w.local_etag("v1").await.is_some());

    w.approve(entry.release_target().unwrap()).await.unwrap();
    let approved = w.audited(deletion::AUDIT_DELETION_APPROVED).await;
    assert!(
        approved.len() == 1 && approved[0].starts_with("alice ") && approved[0].contains("release v1"),
        "{approved:?}"
    );

    let report = w.pass().await;
    assert_eq!(
        report.deleted,
        vec![("v1".to_string(), ReleaseSide::Local)],
        "{report:?}"
    );
    assert!(w.local_etag("v1").await.is_none());
    let trash = w.repo.remote.list_release_trash(Some("v1")).await.unwrap();
    assert_eq!(trash.len(), 1);
    assert_eq!(trash[0].record.deleted_by, "alice");
    assert_eq!(
        trash[0].record.origin,
        format!("mirror:{}", w.mirror.id),
        "an approved deletion is still the mirror's, so its retention applies"
    );
    let deleted = w.audited(releases::AUDIT_RELEASE_DELETED).await;
    assert!(deleted.len() == 1 && deleted[0].starts_with("alice "), "{deleted:?}");
    assert!(w.queue().await.is_empty(), "the spent approval stayed queued");
}

#[tokio::test]
async fn a_release_deleted_here_is_deleted_on_the_forge_once_approved() {
    let w = world(None).await;
    w.synced(&["v1"]).await;
    w.sweep().await;
    let id = w.forge_id("v1");
    release::delete(&w.repo, "v1").await.unwrap();

    w.pass().await;
    let queue = w.queue().await;
    let entry = only_release(&queue);
    assert_eq!(entry.side, DeletionSide::Remote);
    assert_eq!(entry.precondition, id.to_string());
    assert_eq!(w.fake.releases().len(), 1);

    w.approve(entry.release_target().unwrap()).await.unwrap();
    let report = w.pass().await;
    assert_eq!(
        report.deleted,
        vec![("v1".to_string(), ReleaseSide::Remote)],
        "{report:?}"
    );
    assert!(w.fake.releases().is_empty());
    assert!(w.queue().await.is_empty());
}

#[tokio::test]
async fn a_discarded_release_deletion_keeps_both_sides() {
    let w = world(None).await;
    w.synced(&["v1"]).await;
    w.delete_on_forge("v1").await;
    w.pass().await;
    let queue = w.queue().await;
    let target = only_release(&queue).release_target().unwrap();

    w.cancel(target).await.unwrap();
    assert_eq!(w.audited(deletion::AUDIT_DELETION_CANCELLED).await.len(), 1);
    let report = w.pass().await;
    assert!(report.deleted.is_empty(), "{report:?}");
    assert_eq!(report.skipped, vec![("v1".to_string(), ReleaseSkip::DeletionCancelled)]);
    assert!(w.local_etag("v1").await.is_some());
    assert_eq!(only_release(&w.queue().await).status, PendingStatus::Cancelled);
    assert_eq!(refused(w.approve(target).await), DecisionRefused::Cancelled);
}

#[tokio::test]
async fn an_approval_never_applies_to_a_release_that_moved_on() {
    let w = world(None).await;
    w.synced(&["v1"]).await;
    w.delete_on_forge("v1").await;
    w.pass().await;
    let queue = w.queue().await;
    let target = only_release(&queue).release_target().unwrap();
    let stale = PendingRelease {
        precondition: "\"not-the-etag\"",
        ..target
    };
    assert_eq!(refused(w.approve(stale).await), DecisionRefused::ReleaseChanged);
    w.approve(target).await.unwrap();

    let (mut meta, etag) = w.repo.remote.get_release("v1").await.unwrap();
    meta.title = "Edited here".to_string();
    let _ = w.repo.remote.put_release(&meta, etag.as_deref()).await.unwrap();
    let report = w.pass().await;
    assert!(report.deleted.is_empty(), "{report:?}");
    assert_eq!(report.conflicts, vec!["v1".to_string()]);
    assert!(w.local_etag("v1").await.is_some());
    assert!(
        w.queue().await.is_empty(),
        "an entry for a release no longer deleted stayed"
    );
    assert_eq!(refused(w.approve(target).await), DecisionRefused::NotFound);
}

#[tokio::test]
async fn more_release_deletions_than_the_cap_queue_none() {
    let w = world(Some(1)).await;
    w.synced(&["v1", "v2"]).await;
    w.delete_on_forge("v1").await;
    w.delete_on_forge("v2").await;

    let report = w.pass().await;
    assert!(report.deletions_blocked.is_some(), "{report:?}");
    assert_eq!(
        report.skipped,
        vec![
            ("v1".to_string(), ReleaseSkip::DeletionBlocked),
            ("v2".to_string(), ReleaseSkip::DeletionBlocked)
        ]
    );
    assert!(w.queue().await.is_empty());
}

#[tokio::test]
async fn an_asset_deleted_on_the_forge_is_trashed_here_once_approved() {
    let w = world(None).await;
    w.synced(&["v1"]).await;
    w.add_local_asset("v1", "app.bin", b"local bytes").await;
    w.sweep().await;
    let id = w.fake.assets().into_iter().find(|a| a.name == "app.bin").unwrap().id;
    w.forge().delete_asset(id).await.unwrap();

    let report = w.pass().await;
    assert_eq!(
        report.assets_skipped,
        vec![("v1".to_string(), "app.bin".to_string(), AssetSkip::DeletionNeedsConfirm)]
    );
    let queue = w.queue().await;
    let entry = only_release(&queue);
    assert_eq!(
        (entry.side, entry.asset.as_deref(), entry.class),
        (DeletionSide::Local, Some("app.bin"), DeletionClass::Asset)
    );
    assert_eq!(entry.precondition.len(), 64);

    w.approve(entry.release_target().unwrap()).await.unwrap();
    let report = w.pass().await;
    assert_eq!(
        report.assets_deleted,
        vec![("v1".to_string(), "app.bin".to_string(), ReleaseSide::Local)],
        "{report:?}"
    );
    let trash = w.repo.remote.list_release_trash(Some("v1")).await.unwrap();
    assert!(trash.len() == 1 && trash[0].record.kind == TrashKind::Asset);
    assert!(w.local_etag("v1").await.is_some(), "the release went with its asset");
    assert!(w.queue().await.is_empty());
}

#[tokio::test]
async fn a_tag_and_its_release_have_separate_queue_entries() {
    let w = world(None).await;
    w.synced(&["v1"]).await;
    w.delete_on_forge("v1").await;
    w.pass().await;
    let sha = "1111111111111111111111111111111111111111";
    let tag = DeletionCandidate {
        ref_name: "refs/tags/v1".to_string(),
        side: DeletionSide::Local,
        expected_sha: sha.to_string(),
        class: DeletionClass::Tag,
    };
    let plan = |decision, candidates| DeletionPlan {
        candidates,
        decision,
        excluded: BTreeMap::new(),
    };

    deletion::record_pending(
        &w.ctx,
        &w.repo.uid,
        &w.mirror.id,
        &plan(DeletionDecision::Queue, vec![tag]),
    )
    .await
    .unwrap();
    let queue = w.queue().await;
    assert_eq!(queue.len(), 2, "{queue:?}");
    assert!(
        queue
            .iter()
            .any(|e| e.kind == PendingKind::Ref && e.ref_name == "refs/tags/v1")
    );
    only_release(&queue);

    let update = deletion::record_pending(
        &w.ctx,
        &w.repo.uid,
        &w.mirror.id,
        &plan(DeletionDecision::Nothing, vec![]),
    )
    .await
    .unwrap();
    assert_eq!(update.dropped.len(), 1, "{update:?}");
    assert_eq!(update.dropped[0].kind, PendingKind::Ref);
    only_release(&w.queue().await);
    let kept = deletion::restore_points(w.ctx.backend().as_ref(), &w.ctx.cipher, &w.repo.uid)
        .await
        .unwrap();
    assert!(kept.is_empty(), "a release entry asked repack to keep objects");
}

#[tokio::test]
async fn an_entry_stored_before_release_deletions_loads_as_a_ref() {
    let w = world(None).await;
    let collection = s3db::Collection::new_owned(format!(
        "{}/{}/mirrors/{}/pending-deletions",
        gitquarry_core::storage::REPOS_PREFIX,
        w.repo.uid,
        w.mirror.id
    ));
    let old = serde_json::json!({
        "ref_name": "refs/tags/v1",
        "side": "local",
        "expected_sha": "1111111111111111111111111111111111111111",
        "class": "tag",
        "created_at": "2026-01-01T00:00:00Z",
        "status": "pending",
    });
    let _ = collection
        .put(
            w.ctx.backend().as_ref(),
            &w.ctx.cipher,
            "local-726566732f746167732f7631",
            &old,
            None,
        )
        .await
        .unwrap();

    let queue = w.queue().await;
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].kind, PendingKind::Ref);
    assert_eq!(queue[0].release_target().map(|t| t.tag.to_string()), None);
}

#[tokio::test]
async fn an_approval_never_covers_an_asset_added_after_it() {
    for side in [DeletionSide::Local, DeletionSide::Remote] {
        let w = world(None).await;
        w.synced(&["v1"]).await;
        match side {
            DeletionSide::Local => w.delete_on_forge("v1").await,
            DeletionSide::Remote => release::delete(&w.repo, "v1").await.unwrap(),
        }
        w.pass().await;
        let queue = w.queue().await;
        let target = only_release(&queue).release_target().unwrap();
        assert_eq!(target.side, side);
        w.approve(target).await.unwrap();
        match side {
            DeletionSide::Local => w.add_local_asset("v1", "late.bin", b"only here").await,
            DeletionSide::Remote => {
                w.forge()
                    .upload_asset(w.forge_id("v1"), "late.bin", Box::new(std::io::Cursor::new(b"late")), 4)
                    .await
                    .unwrap();
            }
        }

        for _ in 0..2 {
            let report = w.pass().await;
            assert!(report.deleted.is_empty(), "{side:?}: {report:?}");
            assert_eq!(report.conflicts, vec!["v1".to_string()], "{side:?}: {report:?}");
            assert!(
                w.queue().await.is_empty(),
                "{side:?}: a deletion that no longer holds stayed queued"
            );
        }
        match side {
            DeletionSide::Local => assert!(w.local_etag("v1").await.is_some()),
            DeletionSide::Remote => assert_eq!(w.fake.assets().len(), 1),
        }
    }
}

#[tokio::test]
async fn a_discarded_asset_deletion_outlives_passes_that_do_not_reach_the_assets() {
    let w = world(None).await;
    w.synced(&["v1"]).await;
    w.add_local_asset("v1", "app.bin", b"local bytes").await;
    w.sweep().await;
    w.forge().delete_asset(w.fake.assets()[0].id).await.unwrap();
    w.pass().await;
    let queue = w.queue().await;
    w.cancel(only_release(&queue).release_target().unwrap()).await.unwrap();

    // The tag on the forge moves away, then the release's text conflicts.
    let tag = "refs/tags/v1";
    let synced_sha = git(&w.fake.git_dir, &["rev-parse", tag]).await;
    let tree = git(&w.fake.git_dir, &["mktree"]).await;
    let other = git(&w.fake.git_dir, &["commit-tree", tree.trim(), "-m", "elsewhere"]).await;
    git(&w.fake.git_dir, &["update-ref", tag, other.trim()]).await;
    w.sweep().await;
    assert_eq!(only_release(&w.queue().await).status, PendingStatus::Cancelled);

    git(&w.fake.git_dir, &["update-ref", tag, synced_sha.trim()]).await;
    w.fake
        .set_release_field(w.forge_id("v1"), "name", serde_json::json!("Edited there"));
    let _ = release::edit(&w.repo, "v1", "Edited here", "notes", false, false, Locale::En)
        .await
        .unwrap();
    w.sweep().await;
    assert_eq!(only_release(&w.queue().await).status, PendingStatus::Cancelled);
}

fn gone(side: DeletionSide, tag: &str, asset: Option<&str>) -> ReleaseDeletion {
    ReleaseDeletion {
        side,
        tag: tag.to_string(),
        asset: asset.map(str::to_string),
    }
}

impl World {
    async fn preview(&self) -> ReleaseDeletionPreview {
        deletion::preview_deletions(&self.ctx, &self.repo.uid, &self.mirror.id)
            .await
            .unwrap()
            .releases
    }

    async fn set_mirror(&self, edit: impl FnOnce(&mut ExternalMirror)) {
        let (mut mirror, etag) = domain::get(&self.ctx, &self.repo.uid, &self.mirror.id)
            .await
            .unwrap()
            .unwrap();
        edit(&mut mirror);
        let cas = domain::update(&self.ctx, &self.repo.uid, &mirror, &etag).await.unwrap();
        assert_eq!(cas, gitquarry_core::storage::Cas::Ok);
    }
}

#[tokio::test]
async fn the_preview_names_the_releases_and_assets_a_run_would_queue_and_changes_nothing() {
    let w = world(Some(5)).await;
    w.synced(&["v1", "v2"]).await;
    w.add_local_asset("v2", "app.bin", b"bytes").await;
    w.sweep().await;
    assert_eq!(w.preview().await, ReleaseDeletionPreview::default());

    w.delete_on_forge("v1").await;
    let _ = release::remove_asset(&w.repo, "v2", "app.bin", Locale::En)
        .await
        .unwrap();
    // Off the API, `ls-remote` posts to `git-upload-pack` and writes nothing.
    let writes = |w: &World| {
        let requests = w.fake.requests();
        let writes = requests
            .iter()
            .filter(|r| r.method != "GET" && r.path.starts_with("/api/"));
        writes.count()
    };
    let before = writes(&w);
    let preview = w.preview().await;
    assert_eq!(
        preview,
        ReleaseDeletionPreview {
            delete: Vec::new(),
            queue: vec![
                gone(DeletionSide::Local, "v1", None),
                gone(DeletionSide::Remote, "v2", Some("app.bin")),
            ],
            blocked: None,
        }
    );
    assert_eq!(writes(&w), before, "a preview wrote to the forge");
    assert!(w.queue().await.is_empty(), "a preview queued something");
    assert!(w.local_etag("v1").await.is_some());

    // A run then queues exactly that; what a user decides moves the entry.
    w.sweep().await;
    let queue = w.queue().await;
    assert_eq!(queue.len(), 2, "{queue:?}");
    for entry in &queue {
        let target = entry.release_target().unwrap();
        match target.asset {
            None => w.approve(target).await.unwrap(),
            Some(_) => w.cancel(target).await.unwrap(),
        }
    }
    let preview = w.preview().await;
    assert_eq!(preview.delete, vec![gone(DeletionSide::Local, "v1", None)]);
    assert!(preview.queue.is_empty(), "{preview:?}");
}

#[tokio::test]
async fn the_preview_says_when_the_cap_or_a_mass_vanish_would_hold_releases_back() {
    let w = world(Some(1)).await;
    w.synced(&["v1", "v2", "v3"]).await;
    w.set_mirror(|m| m.deletions = RefDeletionMode::Auto).await;
    release::delete(&w.repo, "v1").await.unwrap();
    release::delete(&w.repo, "v2").await.unwrap();
    let preview = w.preview().await;
    assert_eq!(
        preview.blocked,
        Some(ReleaseDeletionBlock::Capped { left: 1 }),
        "{preview:?}"
    );
    assert_eq!(preview.delete.len(), 2);

    let w = world(None).await;
    w.synced(&["v1", "v2", "v3"]).await;
    w.sweep().await;
    for tag in ["v1", "v2", "v3"] {
        w.delete_on_forge(tag).await;
    }
    assert_eq!(
        w.preview().await.blocked,
        Some(ReleaseDeletionBlock::MassVanish { vanished: 3, linked: 3 })
    );
}

#[tokio::test]
async fn the_preview_leaves_out_what_a_run_would_not_delete() {
    let w = world(None).await;
    w.synced(&["v1"]).await;
    w.sweep().await;
    w.set_mirror(|m| m.deletions = RefDeletionMode::Auto).await;
    // Only on this side, never synced: the run calls it a conflict.
    w.add_local_asset("v1", "new.bin", b"never synced").await;
    w.delete_on_forge("v1").await;
    assert_eq!(w.preview().await, ReleaseDeletionPreview::default());

    w.set_mirror(|m| m.sync_releases = false).await;
    let asked = w.fake.requests().len();
    assert_eq!(w.preview().await, ReleaseDeletionPreview::default());
    let api_calls = w.fake.requests()[asked..]
        .iter()
        .filter(|r| r.path.contains("/releases"))
        .count();
    assert_eq!(api_calls, 0, "the preview asked for releases a mirror doesn't sync");
}

#[tokio::test]
async fn an_approved_release_deletion_waits_while_the_repo_is_archived() {
    let w = world(Some(5)).await;
    w.synced(&["v1", "v2"]).await;
    for tag in ["v1", "v2"] {
        w.repo.remote.delete_release(tag).await.unwrap();
    }
    w.sweep().await;
    let queue = w.queue().await;
    assert_eq!(queue.len(), 2, "{queue:?}");
    w.approve(queue[0].release_target().unwrap()).await.unwrap();
    gitquarry_test_support::set_archived(&w.ctx, &w.repo, true).await;

    let second = queue[1].release_target().unwrap();
    assert_eq!(refused(w.approve(second).await), DecisionRefused::Archived);
    w.sweep().await;
    assert_eq!(w.fake.releases().len(), 2);
    w.cancel(second).await.unwrap();

    gitquarry_test_support::set_archived(&w.ctx, &w.repo, false).await;
    w.sweep().await;
    let left: Vec<_> = w.fake.releases().into_iter().map(|r| r.tag_name).collect();
    assert_eq!(left, ["v2"]);
}

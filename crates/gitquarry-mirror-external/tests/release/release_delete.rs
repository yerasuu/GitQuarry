//! Release deletions (§9.5) through the sweep, against `FakeGitHub`: a
//! release synced once and then deleted on one side is deleted on the other
//! only under `Auto`, within the cap, audited, and into the release trash
//! when the deletion lands here.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::remote::TrashStatus;
use gitquarry_forge_clients::github::GitHubForge;
use gitquarry_forge_clients::{Pacing, ReleaseApi, ReleaseFields};
use gitquarry_i18n::Locale;
use gitquarry_mirror_external::access::{
    ExternalMirror, ExternalMirrorProvider, RefDeletionMode, ReleaseSyncState, SyncDirection,
};
use gitquarry_mirror_external::domain;
use gitquarry_mirror_external::engine::{self, SyncTrigger};
use gitquarry_mirror_external::notice::SyncNotice;
use gitquarry_mirror_external::publish::MirrorToken;
use gitquarry_mirror_external::release_link;
use gitquarry_mirror_external::releases::{self, ReleaseSide, ReleaseSkip};
use gitquarry_test_support::fake_github::FakeGitHub;
use gitquarry_test_support::{Work, ctx, git};
use sha2::{Digest, Sha256};
use std::time::Duration;

struct World {
    _dir: tempfile::TempDir,
    _work: Work,
    ctx: AppContext,
    repo: ResolvedRepo,
    mirror: ExternalMirror,
    fake: FakeGitHub,
}

/// A repo with `main` and tags `v1` to `v6`, mirrored to the fake with
/// release sync on and `deletions`/`direction`/cap as given.
async fn world(deletions: RefDeletionMode, direction: SyncDirection, cap: Option<u32>) -> World {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let repo = gitquarry_test_support::repo(&ctx, "team/proj").await;
    let work = Work::new().await;
    work.commit(&[("f.txt", "one\n")], "one").await;
    for tag in ["v1", "v2", "v3", "v4", "v5", "v6"] {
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
            direction,
            enabled: true,
            sync_releases: true,
            label: "github".to_string(),
            deletions,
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

fn fields(title: &str) -> ReleaseFields {
    ReleaseFields {
        title: title.to_string(),
        notes: format!("notes of {title}"),
        draft: false,
        prerelease: false,
    }
}

impl World {
    async fn sweep(&self) {
        engine::sync_repo_mirrors(&self.ctx, &self.repo, SyncTrigger::Sweep)
            .await
            .unwrap();
    }

    async fn pass(&self, trigger: SyncTrigger) -> releases::ReleaseReport {
        releases::sync_releases_once(&self.ctx, &self.repo, &self.mirror, trigger, 0)
            .await
            .unwrap()
    }

    async fn stored(&self) -> ExternalMirror {
        domain::get(&self.ctx, &self.repo.uid, &self.mirror.id)
            .await
            .unwrap()
            .unwrap()
            .0
    }

    /// Local releases on `tags`, published by one sweep.
    async fn synced(&self, tags: &[&str]) {
        for tag in tags {
            let _ = gitquarry_core::domain::release::create(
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

    async fn has_local(&self, tag: &str) -> bool {
        self.repo.remote.get_release(tag).await.unwrap().1.is_some()
    }

    fn forge(&self) -> GitHubForge {
        let pacing = Pacing {
            min_write_gap: Duration::ZERO,
            max_attempts: 1,
            max_inline_wait: Duration::from_secs(5),
        };
        GitHubForge::with_pacing(&self.fake.repo_url("acme", "demo"), &self.fake.token, pacing).unwrap()
    }

    async fn delete_on_forge(&self, tag: &str) {
        let id = self.fake.releases().into_iter().find(|r| r.tag_name == tag).unwrap().id;
        self.forge().delete_release(id).await.unwrap();
    }

    fn forge_id(&self, tag: &str) -> u64 {
        self.fake.releases().into_iter().find(|r| r.tag_name == tag).unwrap().id
    }

    async fn add_local_asset(&self, tag: &str, name: &str, bytes: &[u8]) {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        let sha256: String = Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect();
        let cas = gitquarry_core::domain::release::add_asset(
            &self.ctx,
            &self.repo,
            gitquarry_core::domain::release::NewAsset {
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
        assert_eq!(cas, Cas::Ok);
    }

    async fn upload_forge_asset(&self, tag: &str, name: &str, bytes: &[u8]) {
        self.forge()
            .upload_asset(
                self.forge_id(tag),
                name,
                Box::new(std::io::Cursor::new(bytes.to_vec())),
                bytes.len() as u64,
            )
            .await
            .unwrap();
    }

    fn forge_deletes(&self) -> usize {
        self.fake
            .requests()
            .iter()
            .filter(|r| r.method == "DELETE" && r.path.contains("/releases/"))
            .count()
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

    async fn link(&self, tag: &str) -> release_link::ExternalReleaseLink {
        release_link::get_release_link(
            self.ctx.backend().as_ref(),
            &self.ctx.cipher,
            &self.repo.uid,
            &self.mirror.id,
            tag,
        )
        .await
        .unwrap()
        .0
        .unwrap()
    }

    async fn edit_link(&self, tag: &str, edit: impl Fn(&mut release_link::ExternalReleaseLink)) {
        release_link::merge_release_link(
            self.ctx.backend().as_ref(),
            &self.ctx.cipher,
            &self.repo.uid,
            &self.mirror.id,
            tag,
            edit,
        )
        .await
        .unwrap();
    }

    async fn has_link(&self, tag: &str) -> bool {
        release_link::get_release_link(
            self.ctx.backend().as_ref(),
            &self.ctx.cipher,
            &self.repo.uid,
            &self.mirror.id,
            tag,
        )
        .await
        .unwrap()
        .0
        .is_some()
    }
}

#[tokio::test]
async fn a_release_deleted_on_the_forge_goes_to_the_trash_here_and_can_be_restored() {
    let w = world(RefDeletionMode::Auto, SyncDirection::Bidirectional, None).await;
    w.synced(&["v1"]).await;
    w.delete_on_forge("v1").await;

    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(
        report.deleted,
        vec![("v1".to_string(), ReleaseSide::Local)],
        "{report:?}"
    );
    assert!(!w.has_local("v1").await);
    assert!(!w.has_link("v1").await);
    assert_eq!(w.stored().await.release_status.get("v1"), None);
    let audited = w.audited(releases::AUDIT_RELEASE_DELETED).await;
    assert_eq!(audited.len(), 1, "{audited:?}");
    assert!(
        audited[0].starts_with(&format!("mirror:{} ", w.mirror.id)),
        "{audited:?}"
    );
    assert!(audited[0].contains("release v1 on local"), "{audited:?}");
    assert!(!audited[0].contains(&w.fake.token));

    let trash = w.repo.remote.list_release_trash(Some("v1")).await.unwrap();
    assert_eq!(trash.len(), 1);
    assert_eq!(trash[0].record.status, TrashStatus::Trashed);
    assert_eq!(trash[0].record.deleted_by, format!("mirror:{}", w.mirror.id));
    assert_eq!(w.repo.remote.restore_release(&trash[0].id).await.unwrap(), Cas::Ok);
    assert!(w.has_local("v1").await, "the trashed release did not come back");
}

#[tokio::test]
async fn the_first_sweep_after_upgrading_deletes_no_release() {
    for deletions in [RefDeletionMode::Auto, RefDeletionMode::Confirm] {
        let w = world(deletions, SyncDirection::Bidirectional, None).await;
        w.synced(&["v1"]).await;
        let (mut mirror, etag) = domain::get(&w.ctx, &w.repo.uid, &w.mirror.id).await.unwrap().unwrap();
        mirror.deletions_ready = false;
        assert_eq!(
            domain::update(&w.ctx, &w.repo.uid, &mirror, &etag).await.unwrap(),
            Cas::Ok
        );
        w.delete_on_forge("v1").await;

        w.sweep().await;

        assert!(w.has_local("v1").await, "{deletions:?}");
        let last_error = w.stored().await.last_error.unwrap();
        assert!(last_error.contains("first sync"), "{last_error}");
        assert_eq!(
            w.stored().await.last_notice,
            Some(SyncNotice::ReleaseDeletionsFirstRun {
                releases: ["v1".to_string()].into_iter().collect()
            })
        );

        w.sweep().await;

        assert_eq!(w.has_local("v1").await, deletions == RefDeletionMode::Confirm);
        assert_eq!(w.stored().await.last_error, None, "{deletions:?}");
        assert_eq!(w.stored().await.last_notice, None, "{deletions:?}");
    }
}

#[tokio::test]
async fn a_release_deleted_here_is_deleted_on_the_forge_from_a_fresh_listing() {
    let w = world(RefDeletionMode::Auto, SyncDirection::Bidirectional, None).await;
    w.synced(&["v1"]).await;
    w.sweep().await;
    assert!(w.stored().await.release_list_etag.is_some());
    gitquarry_core::domain::release::delete(&w.repo, "v1").await.unwrap();

    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(report.deleted, vec![("v1".to_string(), ReleaseSide::Remote)]);
    assert!(w.fake.releases().is_empty());
    let last_list = w
        .fake
        .requests()
        .into_iter()
        .rfind(|r| r.method == "GET" && r.path.ends_with("/releases"))
        .unwrap();
    assert_eq!(
        last_list.headers.get("if-none-match"),
        None,
        "a forge deletion was planned from a conditional listing"
    );
    let audited = w.audited(releases::AUDIT_RELEASE_DELETED).await;
    assert!(
        audited.len() == 1 && audited[0].contains("release v1 on remote"),
        "{audited:?}"
    );
    assert!(!w.has_link("v1").await);
}

#[tokio::test]
async fn deletions_off_or_confirm_keep_both_sides() {
    for (mode, skip) in [
        (RefDeletionMode::Off, ReleaseSkip::DeletedOn(ReleaseSide::Remote)),
        (RefDeletionMode::Confirm, ReleaseSkip::DeletionNeedsConfirm),
    ] {
        let w = world(mode, SyncDirection::Bidirectional, None).await;
        w.synced(&["v1"]).await;
        w.delete_on_forge("v1").await;

        let report = w.pass(SyncTrigger::Sweep).await;
        assert!(report.deleted.is_empty(), "{report:?}");
        assert_eq!(report.skipped, vec![("v1".to_string(), skip)]);
        assert!(w.has_local("v1").await);
        assert!(w.has_link("v1").await);
    }
}

#[tokio::test]
async fn a_direction_that_does_not_push_never_deletes_on_the_forge() {
    let w = world(RefDeletionMode::Auto, SyncDirection::Bidirectional, None).await;
    w.synced(&["v1"]).await;
    let (mut mirror, etag) = domain::get(&w.ctx, &w.repo.uid, &w.mirror.id).await.unwrap().unwrap();
    mirror.direction = SyncDirection::PullOnly;
    assert_eq!(
        domain::update(&w.ctx, &w.repo.uid, &mirror, &etag).await.unwrap(),
        Cas::Ok
    );
    gitquarry_core::domain::release::delete(&w.repo, "v1").await.unwrap();

    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(
        report.skipped,
        vec![("v1".to_string(), ReleaseSkip::Direction(ReleaseSide::Remote))]
    );
    assert_eq!(w.forge_deletes(), 0);
    assert_eq!(w.fake.releases().len(), 1);
}

#[tokio::test]
async fn a_release_edited_here_after_the_forge_deleted_it_is_a_conflict() {
    let w = world(RefDeletionMode::Auto, SyncDirection::Bidirectional, None).await;
    w.synced(&["v1"]).await;
    w.delete_on_forge("v1").await;
    let _ = gitquarry_core::domain::release::edit(&w.repo, "v1", "Edited", "notes", false, false, Locale::En)
        .await
        .unwrap();

    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(report.conflicts, vec!["v1".to_string()]);
    assert!(report.deleted.is_empty());
    assert!(w.has_local("v1").await);
    assert!(w.repo.remote.list_release_trash(None).await.unwrap().is_empty());
}

#[tokio::test]
async fn more_deletions_than_the_cap_delete_none() {
    let w = world(RefDeletionMode::Auto, SyncDirection::Bidirectional, Some(1)).await;
    w.synced(&["v1", "v2"]).await;
    w.delete_on_forge("v1").await;
    w.delete_on_forge("v2").await;

    w.sweep().await;
    assert!(w.has_local("v1").await && w.has_local("v2").await);
    let stored = w.stored().await;
    let error = stored.last_error.unwrap_or_default();
    assert!(error.contains("release deletions blocked"), "{error}");
    assert!(error.contains("local v1") && error.contains("local v2"), "{error}");
    assert_eq!(w.audited(engine_blocked()).await.len(), 1);

    w.sweep().await;
    assert_eq!(
        w.audited(engine_blocked()).await.len(),
        1,
        "an unchanged block was audited again"
    );
    assert!(w.audited(releases::AUDIT_RELEASE_DELETED).await.is_empty());
}

fn engine_blocked() -> &'static str {
    gitquarry_mirror_external::deletion::AUDIT_DELETION_BLOCKED
}

#[tokio::test]
async fn the_cap_left_by_the_ref_phase_is_shared_with_releases() {
    let w = world(RefDeletionMode::Auto, SyncDirection::Bidirectional, Some(1)).await;
    w.synced(&["v1"]).await;
    w.delete_on_forge("v1").await;

    let report = releases::sync_releases_once(&w.ctx, &w.repo, &w.mirror, SyncTrigger::Sweep, 1)
        .await
        .unwrap();
    assert!(report.deletions_blocked.is_some(), "{report:?}");
    assert!(w.has_local("v1").await);
}

#[tokio::test]
async fn an_immutable_forge_release_is_a_lasting_state_until_a_manual_sync() {
    let w = world(RefDeletionMode::Auto, SyncDirection::Bidirectional, None).await;
    w.synced(&["v1"]).await;
    w.fake.immutable(true);
    gitquarry_core::domain::release::delete(&w.repo, "v1").await.unwrap();

    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(report.skipped, vec![("v1".to_string(), ReleaseSkip::Immutable)]);
    assert!(report.errors.is_empty(), "{report:?}");
    assert!(matches!(
        w.stored().await.release_status.get("v1"),
        Some(ReleaseSyncState::Skipped(_))
    ));
    assert_eq!(w.forge_deletes(), 1);

    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(report.skipped, vec![("v1".to_string(), ReleaseSkip::Immutable)]);
    assert_eq!(w.forge_deletes(), 1, "a sweep asked an immutable release again");

    w.fake.immutable(false);
    let report = w.pass(SyncTrigger::Manual).await;
    assert_eq!(report.deleted, vec![("v1".to_string(), ReleaseSide::Remote)]);
    assert!(w.fake.releases().is_empty());
}

#[tokio::test]
async fn a_forge_release_recreated_under_another_id_is_never_deleted() {
    let w = world(RefDeletionMode::Auto, SyncDirection::Bidirectional, None).await;
    w.synced(&["v1"]).await;
    w.delete_on_forge("v1").await;
    w.forge().create_release("v1", &fields("One")).await.unwrap();
    gitquarry_core::domain::release::delete(&w.repo, "v1").await.unwrap();

    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(report.conflicts, vec!["v1".to_string()], "{report:?}");
    assert_eq!(w.forge_deletes(), 1, "only the test's own deletion");
    assert_eq!(w.fake.releases().len(), 1);
}

#[tokio::test]
async fn a_draft_the_forge_stops_listing_is_never_taken_for_deleted() {
    let w = world(RefDeletionMode::Auto, SyncDirection::Bidirectional, None).await;
    let _ = gitquarry_core::domain::release::create(
        &w.ctx,
        &w.repo,
        "v1",
        "One",
        "notes",
        false,
        true,
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    w.sweep().await;
    assert_eq!(w.fake.releases().len(), 1);
    assert_eq!(w.link("v1").await.remote_draft, Some(true));

    // What a token that lost push access sees.
    w.fake.hide_drafts(true);
    let report = w.pass(SyncTrigger::Sweep).await;
    assert!(report.deleted.is_empty(), "{report:?}");
    assert_eq!(report.skipped, vec![("v1".to_string(), ReleaseSkip::HiddenDraft)]);
    assert!(w.has_local("v1").await);
    assert!(w.has_link("v1").await);
    assert!(w.repo.remote.list_release_trash(None).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_link_without_the_draft_flag_deletes_only_when_its_digests_tell() {
    let w = world(RefDeletionMode::Auto, SyncDirection::Bidirectional, None).await;
    w.synced(&["v1", "v2"]).await;
    assert_eq!(w.link("v1").await.remote_draft, Some(false));
    w.edit_link("v1", |link| link.remote_draft = None).await;
    w.edit_link("v2", |link| {
        link.remote_draft = None;
        // As a forge that rewrote the notes on creation leaves it.
        link.remote_digest = "normalised".to_string();
    })
    .await;
    w.delete_on_forge("v1").await;
    w.delete_on_forge("v2").await;

    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(
        report.deleted,
        vec![("v1".to_string(), ReleaseSide::Local)],
        "{report:?}"
    );
    assert_eq!(report.skipped, vec![("v2".to_string(), ReleaseSkip::HiddenDraft)]);
    assert!(w.has_local("v2").await);
}

#[tokio::test]
async fn a_link_without_the_draft_flag_gets_it_once_the_forge_lists_the_release() {
    let w = world(RefDeletionMode::Auto, SyncDirection::Bidirectional, None).await;
    w.synced(&["v1"]).await;
    w.edit_link("v1", |link| link.remote_draft = None).await;

    // The sweep that created the forge release dropped the list ETag, so
    // this pass reads a fresh listing.
    assert_eq!(w.stored().await.release_list_etag, None);
    w.pass(SyncTrigger::Sweep).await;
    assert_eq!(w.link("v1").await.remote_draft, Some(false));
}

#[tokio::test]
async fn most_linked_releases_vanishing_from_one_listing_delete_none() {
    let w = world(RefDeletionMode::Auto, SyncDirection::Bidirectional, Some(10)).await;
    w.synced(&["v1", "v2", "v3", "v4"]).await;
    for tag in ["v1", "v2", "v3"] {
        w.delete_on_forge(tag).await;
    }

    w.sweep().await;
    for tag in ["v1", "v2", "v3"] {
        assert!(w.has_local(tag).await && w.has_link(tag).await, "{tag}");
    }
    assert!(w.repo.remote.list_release_trash(None).await.unwrap().is_empty());
    let error = w.stored().await.last_error.unwrap_or_default();
    assert!(error.contains("3 of the 4 releases"), "{error}");
    assert!(error.contains("local v1, local v2, local v3"), "{error}");
    assert_eq!(w.audited(engine_blocked()).await.len(), 1);

    w.sweep().await;
    assert_eq!(
        w.audited(engine_blocked()).await.len(),
        1,
        "an unchanged block was audited again"
    );
    assert!(w.audited(releases::AUDIT_RELEASE_DELETED).await.is_empty());
}

#[tokio::test]
async fn half_of_the_linked_releases_vanishing_still_deletes() {
    let w = world(RefDeletionMode::Auto, SyncDirection::Bidirectional, Some(10)).await;
    w.synced(&["v1", "v2", "v3", "v4", "v5", "v6"]).await;
    for tag in ["v1", "v2", "v3"] {
        w.delete_on_forge(tag).await;
    }

    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(report.deletions_blocked, None, "{report:?}");
    assert_eq!(report.deleted.len(), 3, "{report:?}");
}

/// Runs one pass over a release deleted on one side whose other side holds an
/// asset the last sync never recorded: a conflict, and nothing is deleted.
async fn assert_conflict_keeps_the_survivor(w: &World) {
    let deletes = w.forge_deletes();
    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(report.conflicts, vec!["v1".to_string()], "{report:?}");
    assert!(report.deleted.is_empty(), "{report:?}");
    assert_eq!(w.forge_deletes(), deletes);
    match w.stored().await.release_status.get("v1") {
        Some(ReleaseSyncState::Skipped(why)) => assert!(why.contains("changed on the other"), "{why}"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn an_asset_added_on_the_forge_after_the_last_sync_keeps_its_release() {
    let w = world(RefDeletionMode::Auto, SyncDirection::Bidirectional, None).await;
    w.synced(&["v1"]).await;
    w.upload_forge_asset("v1", "late.bin", b"only on the forge").await;
    gitquarry_core::domain::release::delete(&w.repo, "v1").await.unwrap();

    assert_conflict_keeps_the_survivor(&w).await;
    assert_eq!(w.fake.assets().len(), 1, "the asset only the forge had is gone");
}

#[tokio::test]
async fn an_asset_replaced_on_the_forge_after_the_last_sync_keeps_its_release() {
    let w = world(RefDeletionMode::Auto, SyncDirection::Bidirectional, None).await;
    w.synced(&["v1"]).await;
    w.add_local_asset("v1", "app.bin", b"first").await;
    w.sweep().await;
    let first = w.fake.assets()[0].id;
    w.forge().delete_asset(first).await.unwrap();
    w.upload_forge_asset("v1", "app.bin", b"other").await;
    gitquarry_core::domain::release::delete(&w.repo, "v1").await.unwrap();

    assert_conflict_keeps_the_survivor(&w).await;
    assert_eq!(w.fake.assets()[0].body, b"other");
}

#[tokio::test]
async fn an_asset_added_here_after_the_last_sync_keeps_its_release() {
    let w = world(RefDeletionMode::Auto, SyncDirection::Bidirectional, None).await;
    w.synced(&["v1"]).await;
    w.add_local_asset("v1", "late.bin", b"only here").await;
    w.delete_on_forge("v1").await;

    assert_conflict_keeps_the_survivor(&w).await;
    assert!(w.has_local("v1").await);
    assert!(w.repo.remote.list_release_trash(None).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_release_whose_assets_are_the_synced_ones_is_still_deleted() {
    for deleted_on in [ReleaseSide::Local, ReleaseSide::Remote] {
        let w = world(RefDeletionMode::Auto, SyncDirection::Bidirectional, None).await;
        w.synced(&["v1"]).await;
        w.add_local_asset("v1", "app.bin", b"local bytes").await;
        w.sweep().await;
        assert_eq!(w.fake.assets().len(), 1);
        let survivor = match deleted_on {
            ReleaseSide::Local => {
                gitquarry_core::domain::release::delete(&w.repo, "v1").await.unwrap();
                ReleaseSide::Remote
            }
            ReleaseSide::Remote => {
                w.delete_on_forge("v1").await;
                ReleaseSide::Local
            }
        };

        let report = w.pass(SyncTrigger::Sweep).await;
        assert_eq!(report.deleted, vec![("v1".to_string(), survivor)], "{report:?}");
    }
}

#[tokio::test]
async fn a_release_edited_on_the_forge_after_it_was_deleted_here_is_a_conflict() {
    let w = world(RefDeletionMode::Auto, SyncDirection::Bidirectional, None).await;
    w.synced(&["v1"]).await;
    gitquarry_core::domain::release::delete(&w.repo, "v1").await.unwrap();
    w.forge()
        .update_release(w.forge_id("v1"), &fields("Edited"))
        .await
        .unwrap();

    assert_conflict_keeps_the_survivor(&w).await;
    assert_eq!(w.fake.releases()[0].body["name"], "Edited");
}

#[tokio::test]
async fn a_forge_release_that_changes_between_the_listing_and_its_deletion_is_kept() {
    let asset = serde_json::json!([{"id": 77, "name": "late.bin", "size": 4, "state": "uploaded"}]);
    for (key, value) in [("assets", asset), ("body", serde_json::json!("edited meanwhile"))] {
        let w = world(RefDeletionMode::Auto, SyncDirection::Bidirectional, None).await;
        w.synced(&["v1"]).await;
        gitquarry_core::domain::release::delete(&w.repo, "v1").await.unwrap();
        w.fake.set_release_field_after_next_list(w.forge_id("v1"), key, value);

        let report = w.pass(SyncTrigger::Sweep).await;
        assert!(report.deleted.is_empty(), "{key}: {report:?}");
        assert_eq!(report.errors.len(), 1, "{key}: {report:?}");
        assert_eq!(w.forge_deletes(), 0, "{key}");

        assert_conflict_keeps_the_survivor(&w).await;
    }
}

/// The links say v1 was on the forge, but they are about the one before.
#[tokio::test]
async fn a_mirror_pointed_elsewhere_publishes_its_releases_there_and_deletes_none() {
    let w = world(RefDeletionMode::Auto, SyncDirection::Bidirectional, None).await;
    w.synced(&["v1"]).await;
    let other = FakeGitHub::start("acme", "other").await;
    let (mut mirror, etag) = domain::get(&w.ctx, &w.repo.uid, &w.mirror.id).await.unwrap().unwrap();
    mirror.remote_url = other.repo_url("acme", "other");
    mirror.token = MirrorToken::new(other.token.clone());
    let saved = domain::update(&w.ctx, &w.repo.uid, &mirror, &etag).await.unwrap();
    assert_eq!(saved, Cas::Ok);

    for _ in 0..2 {
        w.sweep().await;
        assert!(
            w.has_local("v1").await,
            "a release the new forge never had was taken for a deleted one"
        );
    }

    let published: Vec<_> = other.releases().into_iter().map(|r| r.tag_name).collect();
    assert_eq!(published, ["v1"]);
    assert_eq!(w.fake.releases().len(), 1, "the old forge was written to");
}

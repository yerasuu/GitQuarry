//! Forced sync of a diverged ref (#296), against a plain bare repo standing in
//! for the forge: both directions, the pins and the lease, protection, the
//! `HEAD` confirmation, the record and its restore, the audit, and that no
//! sync trigger forces the branch `HEAD` points at. The forces a conflict
//! level applies in a sync are `conflict_policy.rs`'s.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::crypto::Cipher;
use gitquarry_core::events::RepoEvent;
use gitquarry_core::storage::audit::AuditEntry;
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_mirror_external::access::{ExternalMirror, OnDiverge, RefSyncStatus, SyncDirection};
use gitquarry_mirror_external::divergence::{DiffLimits, DivergenceRefused, MirrorRefName, Pins, Side};
use gitquarry_mirror_external::domain;
use gitquarry_mirror_external::engine::{SyncTrigger, sync_mirror_once};
use gitquarry_mirror_external::force::{
    AUDIT_REF_FORCE, AUDIT_REF_FORCE_RESTORED, ForceConfirmation, ForceDirection, ForcePreview, ForceRefused,
    ForceRequest, ForceRestorePlan, ForceRestoreRefused, ForceRestoreRequest, ForcedOverwrite, ForcedStatus,
    apply_force, list_forced, preview_force, remote_recovery_command, restore_overwritten, restore_points,
};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{Work, ctx, git};
use s3db::{CacheConfig, CachedBackend};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const MAIN: &str = "refs/heads/main";
const TOKEN: &str = "ghp_SENTINEL_FORCE_TOKEN";

/// A repo whose `main` (its `HEAD`) is `base` plus one local commit, and a
/// remote whose `main` is `base` plus one commit of its own: a divergence.
struct Fixture {
    _root: tempfile::TempDir,
    ctx: AppContext,
    repo: ResolvedRepo,
    mirror: ExternalMirror,
    local_work: Work,
    _target_dir: tempfile::TempDir,
    target: PathBuf,
    remote_work: PathBuf,
    local: String,
    remote: String,
}

impl Fixture {
    async fn new() -> Fixture {
        Self::with(|_| {}).await
    }

    async fn with(configure: impl FnOnce(&mut ExternalMirror)) -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let ctx = ctx(root.path());
        let repo = gitquarry_test_support::repo(&ctx, "alice/forced").await;
        let local_work = Work::new().await;
        local_work.commit(&[("f.txt", "base\n")], "base").await;

        let target_dir = tempfile::tempdir().unwrap();
        let target = target_dir.path().join("target.git");
        git(
            target_dir.path(),
            &[
                "clone",
                "-q",
                "--bare",
                &local_work.path().to_string_lossy(),
                "target.git",
            ],
        )
        .await;
        let remote_work = target_dir.path().join("remote-work");
        git(
            target_dir.path(),
            &["clone", "-q", &target.to_string_lossy(), "remote-work"],
        )
        .await;

        let local = local_work.commit(&[("f.txt", "local\n")], "local change").await;
        local_work.push(&repo, MAIN).await;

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
        let mut mirror = ExternalMirror {
            remote_url: "https://example.invalid/acme/target.git".to_string(),
            token: gitquarry_mirror_external::publish::MirrorToken::new(TOKEN.to_string()),
            enabled: true,
            label: "target".to_string(),
            ..Default::default()
        };
        configure(&mut mirror);
        let stored = domain::create(&ctx, &repo.uid, mirror).await.unwrap();
        // The form only takes http(s) URLs.
        let mirror = crate::point_at(&ctx, &repo, &stored.id, &target).await;
        let mut f = Fixture {
            _root: root,
            ctx,
            repo,
            mirror,
            local_work,
            _target_dir: target_dir,
            target,
            remote_work,
            local,
            remote: String::new(),
        };
        f.remote = f.remote_commit("remote change").await;
        f
    }

    async fn remote_commit(&self, message: &str) -> String {
        std::fs::write(self.remote_work.join("r.txt"), message).unwrap();
        git(&self.remote_work, &["add", "-A"]).await;
        git(&self.remote_work, &["commit", "-q", "-m", message]).await;
        git(
            &self.remote_work,
            &["push", "-q", "-f", "origin", "HEAD:refs/heads/main"],
        )
        .await;
        git(&self.remote_work, &["rev-parse", "HEAD"]).await
    }

    async fn remote_main(&self) -> String {
        git(&self.target, &["rev-parse", MAIN]).await
    }

    async fn local_main(&self) -> Option<String> {
        self.repo.remote.get_manifest().await.unwrap().0.refs.get(MAIN).cloned()
    }

    fn ref_name() -> MirrorRefName {
        MAIN.parse().unwrap()
    }

    async fn preview(&self, direction: ForceDirection) -> anyhow::Result<ForcePreview> {
        let name = Self::ref_name();
        preview_force(
            &self.ctx,
            &self.repo,
            &self.mirror,
            &ForceRequest {
                ref_name: &name,
                direction,
                pins: None,
                limits: DiffLimits::default(),
            },
        )
        .await
    }

    /// Applies with the fixture's two shas as the pins, the exact name typed
    /// and the `HEAD` confirmation given.
    async fn apply(&self, direction: ForceDirection) -> anyhow::Result<ForcedOverwrite> {
        self.apply_with(direction, (&self.local, &self.remote), MAIN, true)
            .await
    }

    async fn apply_with(
        &self,
        direction: ForceDirection,
        (local, remote): (&str, &str),
        typed: &str,
        confirm_head: bool,
    ) -> anyhow::Result<ForcedOverwrite> {
        let name = Self::ref_name();
        apply_force(
            &self.ctx,
            &self.repo,
            &self.mirror,
            &ForceRequest {
                ref_name: &name,
                direction,
                pins: Some(Pins { local, remote }),
                limits: DiffLimits::default(),
            },
            ForceConfirmation {
                typed_ref_name: typed,
                confirm_head,
            },
            "alice",
        )
        .await
    }

    async fn restore(&self, side: Side, overwritten: &str) -> anyhow::Result<bool> {
        restore_overwritten(
            &self.ctx,
            &self.repo,
            &self.mirror,
            ForceRestoreRequest {
                side,
                ref_name: MAIN,
                overwritten_sha: overwritten,
            },
            "alice",
        )
        .await
        .map(|plan| plan.already_there)
    }

    async fn records(&self) -> Vec<ForcedOverwrite> {
        list_forced(&self.ctx, &self.repo.uid, &self.mirror.id).await.unwrap()
    }

    async fn audited(&self, action: &str) -> Vec<AuditEntry> {
        gitquarry_core::storage::audit::list_recent(&self.ctx.backend(), &self.ctx.cipher)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.action == action)
            .collect()
    }

    /// The mirror as the bucket holds it now.
    async fn stored_mirror(&self) -> ExternalMirror {
        let (stored, _etag) = domain::get(&self.ctx, &self.repo.uid, &self.mirror.id)
            .await
            .unwrap()
            .unwrap();
        stored
    }

    async fn protect_main(&self) {
        self.change_config(|config| {
            config.protected_branches.insert("main".to_string());
        })
        .await;
    }

    async fn change_config(&self, change: impl FnOnce(&mut RepoConfig)) {
        store_config(self.ctx.backend(), &self.ctx.cipher, &self.repo, change).await;
    }
}

async fn store_config(
    backend: Arc<dyn Backend>,
    cipher: &Cipher,
    repo: &ResolvedRepo,
    change: impl FnOnce(&mut RepoConfig),
) {
    let (mut config, etag) = repo.remote.get_repo_config().await.unwrap();
    change(&mut config);
    let _ = gitquarry_core::storage::settings::put_repo_config(
        backend.as_ref(),
        repo.uid.as_str(),
        &config,
        etag.as_deref(),
        cipher,
    )
    .await
    .unwrap();
}

fn force_refused(result: anyhow::Result<impl std::fmt::Debug>) -> ForceRefused {
    let error = result.expect_err("refused");
    error
        .downcast_ref::<ForceRefused>()
        .unwrap_or_else(|| panic!("not a ForceRefused: {error:#}"))
        .clone()
}

fn moved(result: anyhow::Result<impl std::fmt::Debug>) -> Side {
    let error = result.expect_err("refused");
    match error.downcast_ref::<DivergenceRefused>() {
        Some(DivergenceRefused::Moved(side)) => *side,
        _ => panic!("not a move: {error:#}"),
    }
}

#[tokio::test]
async fn the_preview_shows_both_shas_and_what_the_overwritten_side_loses() {
    let f = Fixture::new().await;
    let preview = f.preview(ForceDirection::LocalWins).await.unwrap();
    assert_eq!(preview.overwritten_sha(), f.remote);
    assert_eq!(preview.written_sha(), f.local);
    assert!(preview.is_head);
    let lost = preview.lost_commits().unwrap();
    assert_eq!(lost.total, 1);
    assert_eq!(lost.commits[0].sha, f.remote);

    let preview = f.preview(ForceDirection::RemoteWins).await.unwrap();
    assert_eq!(preview.overwritten_sha(), f.local);
    assert_eq!(preview.lost_commits().unwrap().commits[0].subject, "local change");

    // Nothing moved, nothing recorded.
    assert_eq!(f.remote_main().await, f.remote);
    assert_eq!(f.local_main().await.as_deref(), Some(f.local.as_str()));
    assert!(f.records().await.is_empty());
}

#[tokio::test]
async fn local_wins_overwrites_the_remote_records_it_and_audits_it() {
    let f = Fixture::new().await;
    let record = f.apply(ForceDirection::LocalWins).await.unwrap();

    assert_eq!(f.remote_main().await, f.local);
    assert_eq!(f.local_main().await.as_deref(), Some(f.local.as_str()));
    assert_eq!(record.side, Side::Remote);
    assert_eq!(record.overwritten_sha, f.remote);
    assert_eq!(record.written_sha, f.local);
    assert_eq!(record.forced_by, "alice");
    assert_eq!(f.records().await, vec![record.clone()]);
    let stored = f.stored_mirror().await;
    assert_eq!(stored.last_synced.get(MAIN), Some(&f.local));
    assert_eq!(stored.ref_status.get(MAIN), Some(&RefSyncStatus::InSync));

    let audit = f.audited(AUDIT_REF_FORCE).await;
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].actor, "alice");
    assert_eq!(audit[0].target, "alice/forced");
    let detail = audit[0].detail.clone().unwrap();
    assert_eq!(
        detail,
        format!("{}: remote {MAIN} {} -> {}", f.mirror.id, f.remote, f.local)
    );
    assert!(!detail.contains(TOKEN));

    let command = remote_recovery_command(&f.mirror, &record).unwrap();
    assert!(
        command.contains(&format!("--force-with-lease={MAIN}:{}", f.local)),
        "{command}"
    );
    assert!(command.ends_with(&format!("{}:{MAIN}", f.remote)), "{command}");
    assert!(!command.contains(TOKEN));
}

/// The remote's overwritten history goes into a pack here, although no ref moves.
#[tokio::test]
async fn both_directions_say_that_they_stored_a_pack() {
    for direction in [ForceDirection::LocalWins, ForceDirection::RemoteWins] {
        let f = Fixture::new().await;
        let (raise, raised) = std::sync::mpsc::channel();
        f.ctx.events.register(Arc::new(move |event| raise.send(event).unwrap()));

        f.apply(direction).await.unwrap();

        let events: Vec<_> = raised.try_iter().collect();
        assert!(
            matches!(events.as_slice(), [RepoEvent::PacksPulled { repo_uid }] if *repo_uid == f.repo.uid),
            "{direction:?}: {events:?}"
        );
    }
}

#[tokio::test]
async fn remote_wins_overwrites_this_repo_through_the_manifest() {
    let f = Fixture::new().await;
    let record = f.apply(ForceDirection::RemoteWins).await.unwrap();

    assert_eq!(f.local_main().await.as_deref(), Some(f.remote.as_str()));
    assert_eq!(f.remote_main().await, f.remote);
    assert_eq!(record.side, Side::Local);
    assert_eq!(record.overwritten_sha, f.local);
    let served = f.ctx.open_mirror(&f.repo).await.unwrap();
    assert_eq!(git(&served.path, &["rev-parse", MAIN]).await, f.remote);
    assert!(remote_recovery_command(&f.mirror, &record).is_none());
    let detail = f.audited(AUDIT_REF_FORCE).await[0].detail.clone().unwrap();
    assert_eq!(
        detail,
        format!("{}: local {MAIN} {} -> {}", f.mirror.id, f.local, f.remote)
    );
}

#[tokio::test]
async fn a_remote_that_moved_after_the_preview_is_never_overwritten() {
    let f = Fixture::new().await;
    f.preview(ForceDirection::LocalWins).await.unwrap();
    let newer = f.remote_commit("pushed meanwhile").await;

    assert_eq!(moved(f.apply(ForceDirection::LocalWins).await), Side::Remote);
    assert_eq!(f.remote_main().await, newer);
    assert!(f.records().await.is_empty());
    assert!(f.audited(AUDIT_REF_FORCE).await.is_empty());
}

#[tokio::test]
async fn a_local_side_that_moved_after_the_preview_is_never_overwritten() {
    let f = Fixture::new().await;
    let newer = f.local_work.commit(&[("g.txt", "more\n")], "local again").await;
    f.local_work.push(&f.repo, MAIN).await;

    assert_eq!(moved(f.apply(ForceDirection::RemoteWins).await), Side::Local);
    assert_eq!(f.local_main().await, Some(newer));
    assert!(f.records().await.is_empty());
}

#[tokio::test]
async fn a_protected_branch_is_never_forced_either_way() {
    let f = Fixture::new().await;
    f.protect_main().await;
    for direction in [ForceDirection::LocalWins, ForceDirection::RemoteWins] {
        assert_eq!(force_refused(f.preview(direction).await), ForceRefused::Protected);
        assert_eq!(force_refused(f.apply(direction).await), ForceRefused::Protected);
    }
    assert_eq!(f.remote_main().await, f.remote);
    assert_eq!(f.local_main().await.as_deref(), Some(f.local.as_str()));
    assert!(f.records().await.is_empty());
}

#[tokio::test]
async fn the_head_branch_needs_its_own_confirmation() {
    let f = Fixture::new().await;
    for direction in [ForceDirection::LocalWins, ForceDirection::RemoteWins] {
        let refused = f.apply_with(direction, (&f.local, &f.remote), MAIN, false).await;
        assert_eq!(force_refused(refused), ForceRefused::HeadNeedsConfirmation);
    }
    assert_eq!(f.remote_main().await, f.remote);
    assert_eq!(f.local_main().await.as_deref(), Some(f.local.as_str()));
    assert!(f.records().await.is_empty());
}

#[tokio::test]
async fn a_mistyped_name_or_a_missing_pin_changes_nothing() {
    let f = Fixture::new().await;
    for typed in ["main", "refs/heads/main ", "refs/heads/mai", ""] {
        let refused = f
            .apply_with(ForceDirection::LocalWins, (&f.local, &f.remote), typed, true)
            .await;
        assert_eq!(force_refused(refused), ForceRefused::ConfirmationMismatch, "{typed:?}");
    }
    let name = Fixture::ref_name();
    let unpinned = apply_force(
        &f.ctx,
        &f.repo,
        &f.mirror,
        &ForceRequest {
            ref_name: &name,
            direction: ForceDirection::LocalWins,
            pins: None,
            limits: DiffLimits::default(),
        },
        ForceConfirmation {
            typed_ref_name: MAIN,
            confirm_head: true,
        },
        "alice",
    )
    .await;
    assert_eq!(force_refused(unpinned), ForceRefused::NotPreviewed);
    assert_eq!(f.remote_main().await, f.remote);
    assert!(f.records().await.is_empty());
}

/// #405: a remote that is only ahead (this repo's commit is its ancestor) is
/// a fast-forward, not a divergence. Forcing it either way is refused, so
/// `LocalWins` never rewinds it.
#[tokio::test]
async fn a_remote_that_is_only_ahead_is_never_forced() {
    let mut f = Fixture::new().await;
    git(
        &f.remote_work,
        &["fetch", "-q", &f.local_work.path().to_string_lossy(), MAIN],
    )
    .await;
    git(&f.remote_work, &["reset", "-q", "--hard", "FETCH_HEAD"]).await;
    f.remote = f.remote_commit("ahead of local").await;

    for direction in [ForceDirection::LocalWins, ForceDirection::RemoteWins] {
        assert_eq!(force_refused(f.preview(direction).await), ForceRefused::NotDiverged);
        assert_eq!(force_refused(f.apply(direction).await), ForceRefused::NotDiverged);
    }
    assert_eq!(f.remote_main().await, f.remote);
    assert_eq!(f.local_main().await.as_deref(), Some(f.local.as_str()));
    assert!(f.records().await.is_empty());
    assert!(f.audited(AUDIT_REF_FORCE).await.is_empty());
}

#[tokio::test]
async fn a_direction_that_cant_write_the_side_refuses() {
    let f = Fixture::with(|m| m.direction = gitquarry_mirror_external::access::SyncDirection::PullOnly).await;
    assert_eq!(
        force_refused(f.apply(ForceDirection::LocalWins).await),
        ForceRefused::DirectionForbids
    );
    assert_eq!(f.remote_main().await, f.remote);
}

#[tokio::test]
async fn the_overwritten_remote_sha_is_restored_from_its_record() {
    let f = Fixture::new().await;
    f.apply(ForceDirection::LocalWins).await.unwrap();
    assert_eq!(
        restore_points(f.ctx.backend().as_ref(), &f.ctx.cipher, &f.repo.uid)
            .await
            .unwrap()
            .len(),
        1
    );

    assert!(!f.restore(Side::Remote, &f.remote).await.unwrap());
    assert_eq!(f.remote_main().await, f.remote);
    let records = f.records().await;
    assert_eq!(records[0].status, ForcedStatus::Restored);
    assert_eq!(records[0].restored_by.as_deref(), Some("alice"));
    assert!(
        restore_points(f.ctx.backend().as_ref(), &f.ctx.cipher, &f.repo.uid)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(!f.stored_mirror().await.last_synced.contains_key(MAIN));
    let audit = f.audited(AUDIT_REF_FORCE_RESTORED).await;
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].actor, "alice");

    let again = f.restore(Side::Remote, &f.remote).await.expect_err("restored already");
    assert_eq!(
        again.downcast_ref::<ForceRestoreRefused>(),
        Some(&ForceRestoreRefused::NoRecord)
    );
}

#[tokio::test]
async fn the_overwritten_local_sha_is_restored_from_its_record() {
    let f = Fixture::new().await;
    f.apply(ForceDirection::RemoteWins).await.unwrap();

    assert!(!f.restore(Side::Local, &f.local).await.unwrap());
    assert_eq!(f.local_main().await.as_deref(), Some(f.local.as_str()));
    let served = f.ctx.open_mirror(&f.repo).await.unwrap();
    assert_eq!(git(&served.path, &["rev-parse", MAIN]).await, f.local);
}

#[tokio::test]
async fn a_restore_never_overwrites_what_came_after_the_force() {
    let f = Fixture::new().await;
    f.apply(ForceDirection::LocalWins).await.unwrap();
    git(&f.remote_work, &["fetch", "-q", "origin"]).await;
    git(&f.remote_work, &["reset", "-q", "--hard", "origin/main"]).await;
    let newer = f.remote_commit("after the force").await;

    let refused = f.restore(Side::Remote, &f.remote).await.expect_err("moved");
    assert_eq!(
        refused.downcast_ref::<ForceRestoreRefused>(),
        Some(&ForceRestoreRefused::Moved {
            sha: Some(newer.clone())
        })
    );
    assert_eq!(f.remote_main().await, newer);
    assert_eq!(f.records().await[0].status, ForcedStatus::Applied);
}

/// The sweep, the pre-serve sync and "sync now" (each a `sync_mirror_once`
/// with its trigger) report the divergence of the branch `HEAD` points at
/// and leave both sides alone, even with a conflict level that names a
/// winner: nobody is there to give its separate confirmation.
#[tokio::test]
async fn no_sync_trigger_forces_the_head_branch() {
    let f = Fixture::with(|m| {
        m.on_diverge.branches = OnDiverge::LocalWins;
    })
    .await;
    for trigger in [SyncTrigger::Sweep, SyncTrigger::PreServe, SyncTrigger::Manual] {
        let report = sync_mirror_once(&f.ctx, &f.repo, &f.stored_mirror().await, trigger)
            .await
            .unwrap();
        assert_eq!(report.diverged, [MAIN], "{trigger:?}");
    }

    assert_eq!(f.remote_main().await, f.remote);
    assert_eq!(f.local_main().await.as_deref(), Some(f.local.as_str()));
    assert!(f.records().await.is_empty());
    assert!(f.audited(AUDIT_REF_FORCE).await.is_empty());
    assert_eq!(
        f.stored_mirror().await.ref_status.get(MAIN),
        Some(&RefSyncStatus::Diverged)
    );
}

/// `f` as a server sees it that has just read the repo's config and refs: its cache goes
/// on answering with them, whatever another process writes.
async fn server_of(f: &Fixture) -> (AppContext, ResolvedRepo) {
    let mut config = CacheConfig::default();
    config.ttl = Duration::from_secs(60 * 60);
    let server = AppContext {
        backend: Arc::new(CachedBackend::new(f.ctx.backend(), config)),
        ..ctx(&f._root.path().join("server"))
    };
    let repo = server.resolve_repo("alice/forced").await.unwrap().unwrap();
    repo.remote.get_repo_config().await.unwrap();
    repo.remote.get_manifest().await.unwrap();
    (server, repo)
}

/// What a preview and a force of the fixture's divergence by that server answer, the
/// default branch not confirmed.
async fn forced_by_server(
    f: &Fixture,
    (server, repo): &(AppContext, ResolvedRepo),
    direction: ForceDirection,
) -> (anyhow::Result<ForcePreview>, anyhow::Result<ForcedOverwrite>) {
    let name = Fixture::ref_name();
    let request = |pins| ForceRequest {
        ref_name: &name,
        direction,
        pins,
        limits: DiffLimits::default(),
    };
    let pins = Pins {
        local: &f.local,
        remote: &f.remote,
    };
    let confirmation = ForceConfirmation {
        typed_ref_name: MAIN,
        confirm_head: false,
    };
    (
        preview_force(server, repo, &f.mirror, &request(None)).await,
        apply_force(server, repo, &f.mirror, &request(Some(pins)), confirmation, "alice").await,
    )
}

/// Points `HEAD` at `branch`, created where `main` is.
async fn make_default(f: &Fixture, branch: &str) {
    point_head(&f.repo, branch, &f.local).await;
}

async fn point_head(repo: &ResolvedRepo, branch: &str, sha: &str) {
    let (mut manifest, etag) = repo.remote.get_manifest().await.unwrap();
    manifest.refs.insert(branch.to_string(), sha.to_string());
    manifest.head = Some(branch.to_string());
    let cas = repo.remote.put_manifest(&manifest, etag.as_deref()).await;
    assert_eq!(cas.unwrap(), Cas::Ok);
}

#[tokio::test]
async fn a_branch_another_process_has_just_protected_is_not_forced() {
    for direction in [ForceDirection::LocalWins, ForceDirection::RemoteWins] {
        let f = Fixture::new().await;
        make_default(&f, "refs/heads/other").await;
        let server = server_of(&f).await;
        f.protect_main().await;

        let (preview, forced) = forced_by_server(&f, &server, direction).await;

        assert_eq!(force_refused(preview), ForceRefused::Protected);
        assert_eq!(force_refused(forced), ForceRefused::Protected);
        assert_eq!(f.remote_main().await, f.remote);
        assert_eq!(f.local_main().await.as_deref(), Some(f.local.as_str()));
        assert!(f.records().await.is_empty());
    }
}

#[tokio::test]
async fn a_branch_another_process_has_just_made_the_default_needs_its_confirmation() {
    let f = Fixture::new().await;
    make_default(&f, "refs/heads/other").await;
    let server = server_of(&f).await;
    make_default(&f, MAIN).await;

    let (preview, forced) = forced_by_server(&f, &server, ForceDirection::LocalWins).await;

    assert!(preview.unwrap().is_head);
    assert_eq!(force_refused(forced), ForceRefused::HeadNeedsConfirmation);
    assert_eq!(f.remote_main().await, f.remote);
    assert!(f.records().await.is_empty());
}

/// The forge's side too.
#[tokio::test]
async fn a_repo_another_process_has_just_archived_is_not_overwritten() {
    let f = Fixture::new().await;
    make_default(&f, "refs/heads/other").await;
    let server = server_of(&f).await;
    f.change_config(|config| config.archived = true).await;

    for direction in [ForceDirection::LocalWins, ForceDirection::RemoteWins] {
        let (preview, forced) = forced_by_server(&f, &server, direction).await;

        assert_eq!(force_refused(preview), ForceRefused::Archived, "{direction:?}");
        assert_eq!(force_refused(forced), ForceRefused::Archived, "{direction:?}");
    }
    assert_eq!(f.local_main().await.as_deref(), Some(f.local.as_str()));
    assert_eq!(f.remote_main().await, f.remote);
    assert!(f.records().await.is_empty());
}

/// Undoes, on that server, a force of the fixture's divergence that `RemoteWins` made.
async fn restored_by_server(
    f: &Fixture,
    (server, repo): &(AppContext, ResolvedRepo),
) -> anyhow::Result<ForceRestorePlan> {
    let request = ForceRestoreRequest {
        side: Side::Local,
        ref_name: MAIN,
        overwritten_sha: &f.local,
    };
    restore_overwritten(server, repo, &f.mirror, request, "alice").await
}

#[tokio::test]
async fn a_restore_does_not_move_a_ref_another_process_has_just_protected() {
    for archive in [false, true] {
        let f = Fixture::new().await;
        f.apply(ForceDirection::RemoteWins).await.unwrap();
        let server = server_of(&f).await;
        match archive {
            true => f.change_config(|config| config.archived = true).await,
            false => f.protect_main().await,
        }

        let refused = restored_by_server(&f, &server).await.expect_err("refused");

        let refused = refused.downcast_ref::<ForceRestoreRefused>();
        match archive {
            true => assert_eq!(refused, Some(&ForceRestoreRefused::Archived)),
            false => assert!(matches!(refused, Some(ForceRestoreRefused::Policy(_))), "{refused:?}"),
        }
        assert_eq!(f.local_main().await.as_deref(), Some(f.remote.as_str()));
        assert_eq!(f.records().await[0].status, ForcedStatus::Applied);
    }
}

/// Taken for already restored, the record would be settled and the next repack would drop
/// the history that only it keeps.
#[tokio::test]
async fn a_restore_of_a_force_another_process_has_just_made_moves_the_ref_back() {
    let f = Fixture::new().await;
    let server = server_of(&f).await;
    f.apply(ForceDirection::RemoteWins).await.unwrap();

    let plan = restored_by_server(&f, &server).await.unwrap();

    assert!(!plan.already_there);
    assert_eq!(f.local_main().await.as_deref(), Some(f.local.as_str()));
}

/// The fixture's repo as another process holds it.
struct Elsewhere {
    backend: Arc<dyn Backend>,
    cipher: Arc<Cipher>,
    repo: ResolvedRepo,
    local: String,
}

impl Elsewhere {
    async fn change_config(self, change: impl FnOnce(&mut RepoConfig)) {
        store_config(self.backend, &self.cipher, &self.repo, change).await;
    }
}

/// Forces `f`'s divergence, the default branch not confirmed, on a server whose upload of
/// the history to keep or to pull takes as long as `change` to the repo does.
async fn forced_during<C: Future<Output = ()> + Send + 'static>(
    f: &Fixture,
    direction: ForceDirection,
    change: impl FnOnce(Elsewhere) -> C,
) -> anyhow::Result<ForcedOverwrite> {
    make_default(f, "refs/heads/other").await;
    let elsewhere = Elsewhere {
        backend: f.ctx.backend(),
        cipher: Arc::clone(&f.ctx.cipher),
        repo: f.ctx.resolve_repo("alice/forced").await.unwrap().unwrap(),
        local: f.local.clone(),
    };
    let racing = Arc::new(Interrupted::new(
        f.ctx.backend(),
        Before::Upload,
        format!("repos/{}/objects/pack/", f.repo.uid),
        change(elsewhere),
    ));
    let server = AppContext {
        backend: racing.clone(),
        ..ctx(&f._root.path().join("server"))
    };
    let repo = server.resolve_repo("alice/forced").await.unwrap().unwrap();
    let (_preview, forced) = forced_by_server(f, &(server, repo), direction).await;
    assert!(racing.happened().await);
    assert_eq!(f.remote_main().await, f.remote);
    assert_eq!(f.local_main().await.as_deref(), Some(f.local.as_str()));
    assert!(f.records().await.is_empty());
    forced
}

#[tokio::test]
async fn a_branch_protected_while_a_force_uploads_is_not_overwritten() {
    for direction in [ForceDirection::LocalWins, ForceDirection::RemoteWins] {
        let f = Fixture::new().await;
        let forced = forced_during(&f, direction, |elsewhere| {
            elsewhere.change_config(|config| {
                config.protected_branches.insert("main".to_string());
            })
        })
        .await;
        assert_eq!(force_refused(forced), ForceRefused::Protected);
    }
}

#[tokio::test]
async fn a_branch_made_the_default_while_a_force_uploads_needs_its_confirmation() {
    for direction in [ForceDirection::LocalWins, ForceDirection::RemoteWins] {
        let f = Fixture::new().await;
        let forced = forced_during(&f, direction, |elsewhere| async move {
            point_head(&elsewhere.repo, MAIN, &elsewhere.local).await;
        })
        .await;
        assert_eq!(force_refused(forced), ForceRefused::HeadNeedsConfirmation);
    }
}

#[tokio::test]
async fn a_repo_archived_while_a_force_uploads_is_not_written_to() {
    for direction in [ForceDirection::LocalWins, ForceDirection::RemoteWins] {
        let f = Fixture::new().await;
        let forced = forced_during(&f, direction, |elsewhere| {
            elsewhere.change_config(|config| config.archived = true)
        })
        .await;
        assert_eq!(force_refused(forced), ForceRefused::Archived, "{direction:?}");
    }
}

#[tokio::test]
async fn an_archived_repo_gets_no_overwrite_of_the_forge_put_back() {
    let f = Fixture::new().await;
    f.apply(ForceDirection::LocalWins).await.unwrap();
    f.change_config(|config| config.archived = true).await;

    let refused = f.restore(Side::Remote, &f.remote).await.expect_err("refused");

    assert_eq!(
        refused.downcast_ref::<ForceRestoreRefused>(),
        Some(&ForceRestoreRefused::Archived)
    );
    assert_eq!(f.remote_main().await, f.local);
    assert_eq!(f.records().await[0].status, ForcedStatus::Applied);
}

#[tokio::test]
async fn a_repo_deleted_while_a_force_uploads_is_not_written_to() {
    for direction in [ForceDirection::LocalWins, ForceDirection::RemoteWins] {
        let f = Fixture::new().await;
        let forced = forced_during(&f, direction, |elsewhere| {
            elsewhere.change_config(|config| config.deleted_at = Some(1))
        })
        .await;
        assert_eq!(force_refused(forced), ForceRefused::Deleted, "{direction:?}");
    }
}

#[tokio::test]
async fn a_deleted_repo_gets_no_overwrite_of_the_forge_put_back() {
    let f = Fixture::new().await;
    f.apply(ForceDirection::LocalWins).await.unwrap();
    f.change_config(|config| config.deleted_at = Some(1)).await;

    let refused = f.restore(Side::Remote, &f.remote).await.expect_err("refused");

    assert_eq!(
        refused.downcast_ref::<ForceRestoreRefused>(),
        Some(&ForceRestoreRefused::Deleted)
    );
    assert_eq!(f.remote_main().await, f.local);
    assert_eq!(f.records().await[0].status, ForcedStatus::Applied);
}

#[tokio::test]
async fn a_mirror_disabled_while_a_force_uploads_overwrites_neither_side() {
    for direction in [ForceDirection::LocalWins, ForceDirection::RemoteWins] {
        let f = Fixture::new().await;
        let mut disabled = f.mirror.clone();
        disabled.enabled = false;
        let elsewhere = ctx(&f._root.path().join("elsewhere"));

        let forced = forced_during(&f, direction, |there| async move {
            let elsewhere = AppContext {
                backend: there.backend,
                cipher: there.cipher,
                ..elsewhere
            };
            crate::store(&elsewhere, &there.repo, &disabled).await;
        })
        .await;

        assert_eq!(force_refused(forced), ForceRefused::MirrorChanged, "{direction:?}");
    }
}

/// A sweep's run of `f`'s mirror on a server where `change` to the stored mirror
/// lands right before the first `call` under `prefix`.
async fn synced_while_edited(f: &Fixture, call: Before, prefix: String, change: fn(&mut ExternalMirror)) {
    let elsewhere = ctx(&f._root.path().join("elsewhere"));
    let there = AppContext {
        backend: f.ctx.backend(),
        cipher: Arc::clone(&f.ctx.cipher),
        ..elsewhere
    };
    let repo = there.resolve_repo("alice/forced").await.unwrap().unwrap();
    let mut changed = f.stored_mirror().await;
    change(&mut changed);
    let racing = Arc::new(Interrupted::new(f.ctx.backend(), call, prefix, async move {
        crate::store(&there, &repo, &changed).await;
    }));
    let server = AppContext {
        backend: racing.clone(),
        ..ctx(&f._root.path().join("server"))
    };
    let repo = server.resolve_repo("alice/forced").await.unwrap().unwrap();
    sync_mirror_once(&server, &repo, &f.mirror, SyncTrigger::Sweep)
        .await
        .unwrap();
    assert!(racing.happened().await);
}

#[tokio::test]
async fn a_mirror_disabled_while_a_sync_uploads_pulls_nothing() {
    let f = Fixture::new().await;
    let local_work = f.local_work.path().to_string_lossy().into_owned();
    git(&f.remote_work, &["fetch", "-q", &local_work, &f.local]).await;
    git(&f.remote_work, &["reset", "-q", "--hard", &f.local]).await;
    f.remote_commit("ahead of this repo").await;

    let packs = format!("repos/{}/objects/pack/", f.repo.uid);
    synced_while_edited(&f, Before::Upload, packs, |mirror| mirror.enabled = false).await;

    assert_eq!(f.local_main().await.as_deref(), Some(f.local.as_str()));
}

/// The edit reset what had been agreed with the old remote.
#[tokio::test]
async fn a_sync_records_nothing_on_a_mirror_pointed_elsewhere_meanwhile() {
    let f = Fixture::new().await;
    let target = f.target.to_string_lossy().into_owned();
    git(
        f.local_work.path(),
        &["push", "-q", "-f", &target, &format!("{}:{MAIN}", f.local)],
    )
    .await;

    let record = format!("repos/{}/mirrors/{}", f.repo.uid, f.mirror.id);
    synced_while_edited(&f, Before::PutUnder, record, |mirror| {
        mirror.remote_url.push_str("-moved");
        mirror.last_synced.clear();
    })
    .await;

    assert!(f.stored_mirror().await.last_synced.is_empty());
}

/// As the page shows it, the mirror still pushes: that was turned off since.
#[tokio::test]
async fn nothing_is_overwritten_or_put_back_by_a_mirror_changed_since() {
    let f = Fixture::new().await;
    f.apply(ForceDirection::LocalWins).await.unwrap();
    let mut changed = f.stored_mirror().await;
    changed.direction = SyncDirection::PullOnly;
    crate::store(&f.ctx, &f.repo, &changed).await;

    let put_back = f.restore(Side::Remote, &f.remote).await;

    assert_eq!(f.remote_main().await, f.local);
    let refused = format!("{:?}", put_back.unwrap_err());
    assert!(refused.contains("the mirror was changed"), "{refused}");
    assert_eq!(f.records().await[0].status, ForcedStatus::Applied);

    let moved = f.remote_commit("moved again").await;
    let forced = f
        .apply_with(ForceDirection::LocalWins, (&f.local, &moved), MAIN, true)
        .await;
    assert_eq!(f.remote_main().await, moved);
    assert!(force_refused(forced).to_string().contains("the mirror was changed"));
}

/// Not even where the next remote holds the very sha that was forced, as a copy of
/// the first one does.
#[tokio::test]
async fn an_overwrite_on_a_former_remote_is_not_undone_on_the_one_after() {
    let mut f = Fixture::new().await;
    f.apply(ForceDirection::LocalWins).await.unwrap();
    f.mirror = f.stored_mirror().await;
    f.mirror.remote_generation = "next".to_string();
    crate::store(&f.ctx, &f.repo, &f.mirror).await;

    let refused = f.restore(Side::Remote, &f.remote).await.unwrap_err();

    assert_eq!(
        refused.downcast_ref(),
        Some(&ForceRestoreRefused::NoRecord),
        "{refused:#}"
    );
    assert_eq!(f.remote_main().await, f.local);
    let records = f.records().await;
    assert!(remote_recovery_command(&f.mirror, &records[0]).is_none());
    let kept = restore_points(f.ctx.backend.as_ref(), &f.ctx.cipher, &f.repo.uid)
        .await
        .unwrap();
    assert_eq!(kept.len(), 1, "a repack would drop what only this repo still has");
}

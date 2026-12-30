//! Release assets (§9.3) through the sweep that syncs them, against
//! `FakeGitHub`: pushed and pulled with their sha256 checked both ways,
//! replaced on a content change, deleted only under the mirror's deletion
//! rules, held at the owner's quota and the pass's budget.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::config::{AssetTrust, MirrorsSection};
use gitquarry_core::domain::{release, repo as core_repo};
use gitquarry_core::storage::entities::OwnerRef;
use gitquarry_core::storage::remote::TrashKind;
use gitquarry_core::storage::settings;
use gitquarry_forge_clients::github::GitHubForge;
use gitquarry_forge_clients::{Pacing, ReleaseApi, ReleaseFields};
use gitquarry_i18n::Locale;
use gitquarry_mirror_external::access::{
    ExternalMirror, ExternalMirrorProvider, RefDeletionMode, ReleaseSyncState, SyncDirection,
};
use gitquarry_mirror_external::domain;
use gitquarry_mirror_external::engine::{self, SyncTrigger};
use gitquarry_mirror_external::publish::MirrorToken;
use gitquarry_mirror_external::release_link;
use gitquarry_mirror_external::releases::{self, AssetSkip, ReleaseSide};
use gitquarry_test_support::fake_github::FakeGitHub;
use gitquarry_test_support::interrupted::archived_meanwhile;
use gitquarry_test_support::{Work, account, ctx, git};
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

/// A repo with `main` and tag `v1`, and a GitHub mirror of it on the fake
/// with release sync on and `deletions` as given.
async fn world(deletions: RefDeletionMode) -> World {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let repo = gitquarry_test_support::repo(&ctx, "team/proj").await;
    let work = Work::new().await;
    work.commit(&[("f.txt", "one\n")], "one").await;
    git(work.path(), &["tag", "v1"]).await;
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
            deletions,
            label: "github".to_string(),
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

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn fields(title: &str) -> ReleaseFields {
    ReleaseFields {
        title: title.to_string(),
        notes: String::new(),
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

    async fn asset_state(&self, name: &str) -> Option<ReleaseSyncState> {
        self.stored()
            .await
            .release_asset_status
            .get("v1")
            .and_then(|assets| assets.get(name))
            .cloned()
    }

    async fn local_release(&self) {
        let _ = release::create(
            &self.ctx,
            &self.repo,
            "v1",
            "One",
            "",
            false,
            false,
            "alice",
            Locale::En,
        )
        .await
        .unwrap();
    }

    async fn add_local_asset(&self, name: &str, bytes: &[u8]) {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        let cas = release::add_asset(
            &self.ctx,
            &self.repo,
            release::NewAsset {
                tag: "v1",
                filename: name,
                source: file.path(),
                size: bytes.len() as u64,
                sha256: &sha256(bytes),
                uploaded_by: "alice",
                signature: None,
                locale: Locale::En,
            },
        )
        .await
        .unwrap();
        assert_eq!(cas, gitquarry_core::storage::Cas::Ok);
    }

    /// Syncs once, then gives the repo an owner with `bytes` left of a quota.
    async fn leave_room(&self, bytes: u64) {
        let (backend, cipher) = (self.ctx.backend(), &self.ctx.cipher);
        let owner = OwnerRef::User(account(&self.ctx, "alice", None).await.uid);
        let (mut config, etag) = self.repo.remote.get_repo_config().await.unwrap();
        config.owner = Some(owner.clone());
        let _ = settings::put_repo_config(
            backend.as_ref(),
            self.repo.uid.as_str(),
            &config,
            etag.as_deref(),
            cipher,
        )
        .await
        .unwrap();
        settings::add_owner_index(backend.as_ref(), cipher, &owner, &self.repo.uid).await;
        self.sweep().await;
        let used = settings::sum_owner_repo_bytes(backend.as_ref(), cipher, &owner)
            .await
            .unwrap();
        let _ =
            gitquarry_core::auth::domain::user::set_storage_quota(&self.ctx, "alice", Some(used + bytes), Locale::En)
                .await
                .unwrap();
    }

    /// The local asset's bytes, decrypted, or `None` when there is none.
    async fn local_asset(&self, name: &str) -> Option<Vec<u8>> {
        let asset = release::find_asset(&self.repo, "v1", name, Locale::En).await.ok()?;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        self.repo
            .remote
            .download_asset("v1", asset.object_name(), &path)
            .await
            .unwrap();
        Some(std::fs::read(path).unwrap())
    }

    fn forge(&self) -> GitHubForge {
        let pacing = Pacing {
            min_write_gap: Duration::ZERO,
            max_attempts: 1,
            max_inline_wait: Duration::from_secs(5),
        };
        GitHubForge::with_pacing(&self.fake.repo_url("acme", "demo"), &self.fake.token, pacing).unwrap()
    }

    /// The forge's release for `v1`, created once the ref phase pushed the
    /// tag there.
    async fn forge_release(&self) -> u64 {
        self.forge().create_release("v1", &fields("One")).await.unwrap().id
    }

    async fn upload_forge_asset(&self, release_id: u64, name: &str, bytes: &[u8]) -> u64 {
        self.forge()
            .upload_asset(
                release_id,
                name,
                Box::new(std::io::Cursor::new(bytes.to_vec())),
                bytes.len() as u64,
            )
            .await
            .unwrap()
            .id
    }

    /// The forge's assets named `name`, as `(bytes, id)`.
    fn forge_assets(&self, name: &str) -> Vec<(Vec<u8>, u64)> {
        self.fake
            .assets()
            .into_iter()
            .filter(|a| a.name == name)
            .map(|a| (a.body, a.id))
            .collect()
    }

    fn uploads(&self) -> usize {
        self.fake
            .requests()
            .iter()
            .filter(|r| r.method == "POST" && r.path.starts_with("/api/uploads/"))
            .count()
    }

    fn downloads(&self) -> usize {
        self.fake.requests().iter().filter(|r| r.method == "DOWNLOAD").count()
    }

    async fn entry(&self, name: &str) -> Option<release_link::ExternalReleaseAsset> {
        release_link::get_release_link(
            self.ctx.backend().as_ref(),
            &self.ctx.cipher,
            &self.repo.uid,
            &self.mirror.id,
            "v1",
        )
        .await
        .unwrap()
        .0
        .and_then(|link| link.assets.get(name).cloned())
    }
}

#[tokio::test]
async fn a_local_asset_is_uploaded_verified_and_left_alone() {
    let w = world(RefDeletionMode::Off).await;
    w.local_release().await;
    w.add_local_asset("app.bin", b"local bytes").await;
    w.sweep().await;

    assert_eq!(w.forge_assets("app.bin").len(), 1);
    assert_eq!(w.forge_assets("app.bin")[0].0, b"local bytes");
    let entry = w.entry("app.bin").await.unwrap();
    assert_eq!(entry.sha256, sha256(b"local bytes"));
    assert_eq!(w.asset_state("app.bin").await, None);

    w.sweep().await;
    w.sweep().await;
    assert_eq!(w.uploads(), 1, "an unchanged asset was uploaded again");
    assert_eq!(w.downloads(), 0, "the forge's copy of a pushed asset was pulled back");
}

#[tokio::test]
async fn generated_source_archives_are_not_uploaded() {
    let w = world(RefDeletionMode::Off).await;
    let (mut config, etag) = w.repo.remote.get_repo_config().await.unwrap();
    config.full_name = "team/proj".to_string();
    let _ = gitquarry_core::storage::settings::put_repo_config(
        w.ctx.backend().as_ref(),
        w.repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &w.ctx.cipher,
    )
    .await
    .unwrap();
    w.local_release().await;
    w.add_local_asset("proj-v1.tar.gz", b"archive").await;
    w.add_local_asset("notes.txt", b"notes").await;
    w.sweep().await;

    assert!(w.forge_assets("proj-v1.tar.gz").is_empty());
    assert_eq!(w.forge_assets("notes.txt").len(), 1);
}

#[tokio::test]
async fn a_forge_asset_is_downloaded_into_the_local_release() {
    let w = world(RefDeletionMode::Off).await;
    w.sweep().await;
    let id = w.forge_release().await;
    w.upload_forge_asset(id, "tool.tgz", b"forge bytes").await;
    w.sweep().await;

    assert_eq!(w.local_asset("tool.tgz").await.as_deref(), Some(&b"forge bytes"[..]));
    let stored = release::find_asset(&w.repo, "v1", "tool.tgz", Locale::En)
        .await
        .unwrap();
    assert_eq!(stored.sha256, sha256(b"forge bytes"));
    assert_eq!(stored.uploaded_by, format!("mirror:{}", w.mirror.id));
    assert!(stored.signature.is_none());

    w.sweep().await;
    assert_eq!(w.downloads(), 1, "an unchanged asset was downloaded again");
    assert_eq!(w.uploads(), 1, "the pulled asset was pushed back");
}

#[tokio::test]
async fn a_local_change_replaces_the_forge_asset() {
    let w = world(RefDeletionMode::Off).await;
    w.local_release().await;
    w.add_local_asset("app.bin", b"v1 bytes").await;
    w.sweep().await;
    let old_id = w.forge_assets("app.bin")[0].1;

    let _ = release::remove_asset(&w.repo, "v1", "app.bin", Locale::En)
        .await
        .unwrap();
    w.add_local_asset("app.bin", b"v2 bytes").await;
    let report = w.pass(SyncTrigger::Sweep).await;

    assert_eq!(
        report.assets_written,
        vec![("v1".to_string(), "app.bin".to_string(), ReleaseSide::Remote)]
    );
    let forge = w.forge_assets("app.bin");
    assert_eq!(forge.len(), 1);
    assert_eq!(forge[0].0, b"v2 bytes");
    assert_ne!(forge[0].1, old_id);
}

#[tokio::test]
async fn a_forge_change_replaces_the_local_asset_and_trashes_the_old_one() {
    let w = world(RefDeletionMode::Off).await;
    w.sweep().await;
    let id = w.forge_release().await;
    let first = w.upload_forge_asset(id, "tool.tgz", b"old").await;
    w.sweep().await;
    assert_eq!(w.local_asset("tool.tgz").await.as_deref(), Some(&b"old"[..]));

    assert_eq!(
        w.forge().delete_asset(first).await.unwrap(),
        gitquarry_forge_clients::DeleteOutcome::Deleted
    );
    w.upload_forge_asset(id, "tool.tgz", b"new").await;
    w.sweep().await;

    assert_eq!(w.local_asset("tool.tgz").await.as_deref(), Some(&b"new"[..]));
    let trash = w.repo.remote.list_release_trash(Some("v1")).await.unwrap();
    assert_eq!(trash.len(), 1);
    assert_eq!(trash[0].record.kind, TrashKind::Asset);
    assert_eq!(trash[0].record.meta.assets[0].sha256, sha256(b"old"));
}

#[tokio::test]
async fn a_download_that_does_not_match_the_forge_digest_stores_nothing() {
    let w = world(RefDeletionMode::Off).await;
    w.sweep().await;
    let id = w.forge_release().await;
    w.upload_forge_asset(id, "tool.tgz", b"forge bytes").await;
    w.fake.download_override(Some(b"forged byte"));
    w.sweep().await;

    assert_eq!(w.local_asset("tool.tgz").await, None);
    match w.asset_state("tool.tgz").await {
        Some(ReleaseSyncState::Error(e)) => {
            assert!(e.contains("sha256"), "{e}");
            assert!(!e.contains(&sha256(b"forged byte")), "the body's digest leaked: {e}");
            assert!(!e.contains(&w.fake.signed_query()), "the signed URL leaked: {e}");
            assert!(!e.contains(&w.fake.token), "the token leaked: {e}");
        }
        other => panic!("expected an error state, got {other:?}"),
    }
    assert!(
        w.entry("tool.tgz")
            .await
            .is_some_and(|e| !e.synced() && e.attempts == 1)
    );

    w.fake.download_override(None);
    w.sweep().await;
    assert_eq!(w.local_asset("tool.tgz").await.as_deref(), Some(&b"forge bytes"[..]));
    assert_eq!(w.asset_state("tool.tgz").await, None);
}

#[tokio::test]
async fn an_upload_the_forge_digests_differently_is_deleted_again() {
    let w = world(RefDeletionMode::Off).await;
    w.local_release().await;
    w.add_local_asset("app.bin", b"local bytes").await;
    w.fake.misreport_digest(true);
    w.sweep().await;

    assert!(w.forge_assets("app.bin").is_empty(), "the mismatched upload was kept");
    assert!(matches!(w.asset_state("app.bin").await, Some(ReleaseSyncState::Error(e)) if e.contains("sha256")));
}

#[tokio::test]
async fn a_cut_upload_leaves_no_starter_asset_and_backs_off() {
    let w = world(RefDeletionMode::Off).await;
    w.local_release().await;
    w.add_local_asset("app.bin", b"local bytes").await;
    w.fake.cut_next_upload();
    w.sweep().await;

    assert!(
        w.forge_assets("app.bin").is_empty(),
        "the starter asset was left behind"
    );
    assert!(matches!(
        w.asset_state("app.bin").await,
        Some(ReleaseSyncState::Error(_))
    ));
    assert_eq!(w.uploads(), 1);

    // The first failure is retried at once, the second waits.
    w.fake.cut_next_upload();
    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
    assert!(w.forge_assets("app.bin").is_empty());
    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(
        report.assets_backing_off,
        vec![("v1".to_string(), "app.bin".to_string())]
    );
    assert_eq!(w.uploads(), 2);

    let report = w.pass(SyncTrigger::Manual).await;
    assert_eq!(
        report.assets_written,
        vec![("v1".to_string(), "app.bin".to_string(), ReleaseSide::Remote)]
    );
    assert_eq!(w.forge_assets("app.bin").len(), 1);
    let entry = w.entry("app.bin").await.unwrap();
    assert_eq!((entry.attempts, entry.retry_after, entry.last_error), (0, 0, None));
}

#[tokio::test]
async fn a_redirect_to_a_private_address_is_refused() {
    let w = world(RefDeletionMode::Off).await;
    w.sweep().await;
    let id = w.forge_release().await;
    w.upload_forge_asset(id, "tool.tgz", b"forge bytes").await;
    w.fake
        .redirect_override(Some("http://10.0.0.1/secret?X-Amz-Signature=s"));
    w.sweep().await;

    assert_eq!(w.local_asset("tool.tgz").await, None);
    assert_eq!(w.downloads(), 0);
    match w.asset_state("tool.tgz").await {
        Some(ReleaseSyncState::Error(e)) => {
            assert!(e.contains("refused"), "{e}");
            assert!(
                !e.contains("secret") && !e.contains("X-Amz"),
                "the redirect target leaked: {e}"
            );
        }
        other => panic!("expected an error state, got {other:?}"),
    }
}

/// Serves `body` at any path of a second loopback address, which stands for
/// a forge's private asset storage: the fake's own address is already
/// reachable to a mirror whose host is that IP literal.
async fn private_storage(body: &'static [u8]) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.2:0").await.unwrap();
    let url = format!("http://{}/tool.tgz", listener.local_addr().unwrap());
    let app = axum::Router::new().fallback(move || async move { body });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

fn trust(host: &str) -> AssetTrust {
    let section = format!("[forges.\"{host}\"]\nasset_trusted_cidrs = [\"127.0.0.2/32\"]\n");
    toml::from_str::<MirrorsSection>(&section).unwrap().asset_trust
}

#[tokio::test]
async fn a_range_trusted_for_one_forge_does_not_open_it_to_another() {
    let mut w = world(RefDeletionMode::Off).await;
    w.sweep().await;
    let id = w.forge_release().await;
    w.upload_forge_asset(id, "tool.tgz", b"forge bytes").await;
    let storage = private_storage(b"forge bytes").await;
    w.fake.redirect_override(Some(&storage));

    w.ctx.mirror_asset_trust = trust("ghes.example.com");
    w.pass(SyncTrigger::Manual).await;
    assert_eq!(w.local_asset("tool.tgz").await, None);
    assert!(matches!(w.asset_state("tool.tgz").await, Some(ReleaseSyncState::Error(e)) if e.contains("refused")));

    w.ctx.mirror_asset_trust = trust("127.0.0.1");
    w.pass(SyncTrigger::Manual).await;
    assert_eq!(w.local_asset("tool.tgz").await.as_deref(), Some(&b"forge bytes"[..]));
}

/// The status must not tell how long the body was, nor whether it was longer
/// or shorter than listed: either would let the forge measure a body only
/// this server can fetch.
#[tokio::test]
async fn a_size_mismatch_reads_the_same_whatever_the_body_length() {
    let mut states = Vec::new();
    for body in [&b"forge bytes and 13 more"[..], b"forge"] {
        let w = world(RefDeletionMode::Off).await;
        w.sweep().await;
        let id = w.forge_release().await;
        w.upload_forge_asset(id, "tool.tgz", b"forge bytes").await;
        w.fake.download_override(Some(body));
        w.sweep().await;
        match w.asset_state("tool.tgz").await {
            Some(ReleaseSyncState::Error(e)) => states.push(e),
            other => panic!("expected an error state, got {other:?}"),
        }
    }
    assert_eq!(states[0], states[1]);
}

#[tokio::test]
async fn an_import_over_the_owner_quota_is_refused_until_there_is_room() {
    let w = world(RefDeletionMode::Off).await;
    w.leave_room(100).await;

    let id = w.forge_release().await;
    w.upload_forge_asset(id, "small.txt", &[b's'; 60]).await;
    w.upload_forge_asset(id, "zbig.bin", &[b'b'; 60]).await;
    let report = w.pass(SyncTrigger::Sweep).await;

    assert_eq!(w.local_asset("small.txt").await.map(|b| b.len()), Some(60));
    assert_eq!(
        w.local_asset("zbig.bin").await,
        None,
        "the import that crosses the quota was stored"
    );
    assert!(
        report
            .assets_skipped
            .contains(&("v1".to_string(), "zbig.bin".to_string(), AssetSkip::OverQuota))
    );
    assert!(matches!(w.asset_state("zbig.bin").await, Some(ReleaseSyncState::Skipped(t)) if t.contains("quota")));

    let _ = gitquarry_core::auth::domain::user::set_storage_quota(&w.ctx, "alice", None, Locale::En)
        .await
        .unwrap();
    w.sweep().await;
    assert_eq!(w.local_asset("zbig.bin").await.map(|b| b.len()), Some(60));
    assert_eq!(w.asset_state("zbig.bin").await, None);
}

/// An upload to the same owner, or another mirror's pass, may be storing
/// something the pass can't see in the bucket yet.
#[tokio::test]
async fn an_import_does_not_take_the_quota_another_upload_holds() {
    let w = world(RefDeletionMode::Off).await;
    w.leave_room(100).await;
    let id = w.forge_release().await;
    w.upload_forge_asset(id, "tool.bin", &[b't'; 60]).await;

    let other = release::hold_asset_room(&w.ctx, &w.repo, 60, Locale::En).await.unwrap();
    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(w.local_asset("tool.bin").await, None);
    let skipped = ("v1".to_string(), "tool.bin".to_string(), AssetSkip::OverQuota);
    assert!(report.assets_skipped.contains(&skipped));

    drop(other);
    w.sweep().await;
    assert_eq!(w.local_asset("tool.bin").await.map(|b| b.len()), Some(60));
}

#[tokio::test]
async fn a_pass_moves_a_bounded_number_of_assets_and_resumes() {
    let w = world(RefDeletionMode::Off).await;
    w.sweep().await;
    let id = w.forge_release().await;
    let total = releases::MAX_ASSET_TRANSFERS_PER_PASS + 1;
    for n in 0..total {
        w.upload_forge_asset(id, &format!("a{n:03}.txt"), format!("asset {n}").as_bytes())
            .await;
    }
    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(
        report.assets_written.len() as u32,
        releases::MAX_ASSET_TRANSFERS_PER_PASS
    );
    assert_eq!(
        report.assets_skipped,
        vec![("v1".to_string(), format!("a{:03}.txt", total - 1), AssetSkip::Deferred)]
    );

    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(report.assets_written.len(), 1);
    assert!(w.stored().await.release_asset_status.is_empty());
}

#[tokio::test]
async fn an_asset_deleted_on_the_forge_stays_here_unless_deletions_are_auto() {
    let w = world(RefDeletionMode::Off).await;
    w.local_release().await;
    w.add_local_asset("app.bin", b"local bytes").await;
    w.sweep().await;
    let id = w.forge_assets("app.bin")[0].1;
    w.forge().delete_asset(id).await.unwrap();
    let report = w.pass(SyncTrigger::Sweep).await;

    assert_eq!(w.local_asset("app.bin").await.as_deref(), Some(&b"local bytes"[..]));
    assert!(
        w.forge_assets("app.bin").is_empty(),
        "the deleted asset was uploaded again"
    );
    assert_eq!(
        report.assets_skipped,
        vec![(
            "v1".to_string(),
            "app.bin".to_string(),
            AssetSkip::DeletedOn(ReleaseSide::Remote)
        )]
    );
}

#[tokio::test]
async fn an_asset_deleted_on_the_forge_goes_to_the_trash_here_under_auto() {
    let w = world(RefDeletionMode::Auto).await;
    w.local_release().await;
    w.add_local_asset("app.bin", b"local bytes").await;
    w.sweep().await;
    let id = w.forge_assets("app.bin")[0].1;
    w.forge().delete_asset(id).await.unwrap();
    let report = w.pass(SyncTrigger::Sweep).await;

    assert_eq!(
        report.assets_deleted,
        vec![("v1".to_string(), "app.bin".to_string(), ReleaseSide::Local)]
    );
    assert_eq!(w.local_asset("app.bin").await, None);
    let trash = w.repo.remote.list_release_trash(Some("v1")).await.unwrap();
    assert_eq!(trash.len(), 1);
    assert_eq!(trash[0].record.kind, TrashKind::Asset);
    assert_eq!(w.entry("app.bin").await, None);
    let audited = gitquarry_core::storage::audit::list_recent(&w.ctx.backend(), &w.ctx.cipher)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.action == releases::AUDIT_RELEASE_ASSET_DELETED)
        .count();
    assert_eq!(audited, 1);
}

#[tokio::test]
async fn a_local_signature_is_pushed_as_asc_and_never_pulled_back() {
    let w = world(RefDeletionMode::Off).await;
    w.local_release().await;
    w.add_local_asset("app.bin", b"local bytes").await;
    let (mut meta, etag) = w.repo.remote.get_release("v1").await.unwrap();
    meta.assets[0].signature = Some("-----BEGIN PGP SIGNATURE-----\nabc\n-----END PGP SIGNATURE-----\n".to_string());
    let _ = w.repo.remote.put_release(&meta, etag.as_deref()).await.unwrap();
    w.sweep().await;

    assert_eq!(w.forge_assets("app.bin").len(), 1);
    assert_eq!(w.forge_assets("app.bin.asc").len(), 1);
    w.sweep().await;
    w.sweep().await;
    assert_eq!(w.uploads(), 2);
    assert_eq!(w.downloads(), 0);
    assert_eq!(
        w.local_asset("app.bin.asc").await,
        None,
        "the pushed signature came back as an asset"
    );
}

#[tokio::test]
async fn a_forge_listing_far_over_the_cap_leaves_the_mirror_object_bounded() {
    let w = world(RefDeletionMode::Off).await;
    w.sweep().await;
    let id = w.forge_release().await;
    let total = releases::MAX_ASSETS_PER_RELEASE + 50;
    for n in 0..total {
        w.upload_forge_asset(id, &format!("a{n:04}.txt"), b"x").await;
    }
    let report = w.pass(SyncTrigger::Sweep).await;
    assert_eq!(
        report.assets_written.len() as u32,
        releases::MAX_ASSET_TRANSFERS_PER_PASS
    );

    let status = w.stored().await.release_asset_status;
    let assets = status.get("v1").expect("the release keeps a status map");
    assert!(assets.len() <= releases::MAX_ASSET_STATUS_PER_RELEASE + 1);
    assert!(assets.contains_key(releases::OMITTED_KEY));
    assert_eq!(w.asset_state("a1049.txt").await, None);
}

impl World {
    fn asset_deletes(&self) -> usize {
        self.fake
            .requests()
            .iter()
            .filter(|r| r.method == "DELETE" && r.path.contains("/releases/assets/"))
            .count()
    }

    /// Rewrites what the local release records about its only asset.
    async fn edit_asset_record(&self, edit: impl Fn(&mut gitquarry_core::storage::remote::AssetMeta)) {
        let (mut meta, etag) = self.repo.remote.get_release("v1").await.unwrap();
        edit(&mut meta.assets[0]);
        let _ = self.repo.remote.put_release(&meta, etag.as_deref()).await.unwrap();
    }
}

#[tokio::test]
async fn an_asset_an_immutable_release_keeps_is_not_asked_again_until_a_manual_sync() {
    let w = world(RefDeletionMode::Off).await;
    w.local_release().await;
    w.add_local_asset("app.bin", b"v1 bytes").await;
    w.sweep().await;
    w.fake.immutable(true);
    let _ = release::remove_asset(&w.repo, "v1", "app.bin", Locale::En)
        .await
        .unwrap();
    w.add_local_asset("app.bin", b"v2 bytes").await;

    let refused = vec![("v1".to_string(), "app.bin".to_string(), AssetSkip::Immutable)];
    for _ in 0..3 {
        let report = w.pass(SyncTrigger::Sweep).await;
        assert_eq!(report.assets_skipped, refused, "{report:?}");
    }
    assert_eq!(w.asset_deletes(), 1, "a sweep asked an immutable release again");
    w.pass(SyncTrigger::Manual).await;
    assert_eq!(w.asset_deletes(), 2);

    w.fake.immutable(false);
    w.pass(SyncTrigger::Manual).await;
    assert_eq!(w.forge_assets("app.bin")[0].0, b"v2 bytes");
    assert_eq!(w.asset_state("app.bin").await, None);
}

#[tokio::test]
async fn a_new_asset_an_immutable_release_refuses_is_a_lasting_state_not_an_error() {
    let w = world(RefDeletionMode::Off).await;
    w.local_release().await;
    w.sweep().await;
    w.fake.immutable(true);
    w.add_local_asset("late.bin", b"too late").await;

    let refused = vec![("v1".to_string(), "late.bin".to_string(), AssetSkip::Immutable)];
    for _ in 0..3 {
        let report = w.pass(SyncTrigger::Sweep).await;
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(report.assets_skipped, refused, "{report:?}");
    }
    assert_eq!(w.uploads(), 1, "a sweep asked an immutable release again");
    assert!(matches!(w.asset_state("late.bin").await, Some(ReleaseSyncState::Skipped(t)) if t.contains("immutable")));
    assert_eq!(w.entry("late.bin").await, None);

    w.fake.immutable(false);
    w.pass(SyncTrigger::Manual).await;
    assert_eq!(w.forge_assets("late.bin").len(), 1);
}

#[tokio::test]
async fn a_local_asset_that_is_not_what_its_record_says_never_leaves() {
    let w = world(RefDeletionMode::Off).await;
    w.local_release().await;
    w.add_local_asset("app.bin", b"local bytes").await;
    w.edit_asset_record(|a| a.sha256 = sha256(b"other bytes")).await;
    w.sweep().await;

    assert_eq!(w.uploads(), 0);
    match w.asset_state("app.bin").await {
        Some(ReleaseSyncState::Error(e)) => assert!(e.contains("does not match the sha256"), "{e}"),
        other => panic!("expected an error state, got {other:?}"),
    }
}

#[tokio::test]
async fn an_asset_over_the_size_limit_moves_neither_way() {
    const OVER: u64 = gitquarry_forge_clients::MAX_ASSET_BYTES + 1;
    let too_large = vec![("v1".to_string(), "huge.iso".to_string(), AssetSkip::TooLarge)];

    let w = world(RefDeletionMode::Off).await;
    w.local_release().await;
    w.add_local_asset("huge.iso", b"small stand-in").await;
    w.edit_asset_record(|a| a.size = OVER).await;
    w.sweep().await;
    assert_eq!(w.pass(SyncTrigger::Sweep).await.assets_skipped, too_large);
    assert_eq!(w.uploads(), 0);

    let w = world(RefDeletionMode::Off).await;
    w.sweep().await;
    let id = w.forge_release().await;
    let listed = serde_json::json!([{"id": 9, "name": "huge.iso", "size": OVER, "state": "uploaded"}]);
    w.fake.set_release_field(id, "assets", listed);
    w.sweep().await;
    assert_eq!(w.pass(SyncTrigger::Sweep).await.assets_skipped, too_large);
    assert_eq!(w.downloads(), 0);
    assert_eq!(w.local_asset("huge.iso").await, None);
}

/// The forge's asset is gone by the time the upload is refused: the next sync
/// has to put the new one there, not take the old one for deleted by someone.
#[tokio::test]
async fn an_asset_replacement_cut_by_archiving_is_finished_after_unarchiving() {
    let w = world(RefDeletionMode::Auto).await;
    w.local_release().await;
    w.add_local_asset("app.bin", b"v1 bytes").await;
    w.sweep().await;
    let _ = release::remove_asset(&w.repo, "v1", "app.bin", Locale::En)
        .await
        .unwrap();
    w.add_local_asset("app.bin", b"v2 bytes").await;
    let scratch = tempfile::tempdir().unwrap();
    let fake = w.fake.clone();
    let (server, repo, archiving) = archived_meanwhile(&w.ctx, &w.repo.uid, scratch.path(), move || {
        fake.requests().iter().any(|r| r.method == "DELETE")
    });

    let report = releases::sync_releases_once(&server, &repo, &w.mirror, SyncTrigger::Sweep, 0)
        .await
        .unwrap();

    assert!(archiving.happened().await);
    assert!(report.archived && report.errors.is_empty(), "{report:?}");
    assert!(w.forge_assets("app.bin").is_empty());

    gitquarry_test_support::set_archived(&w.ctx, &w.repo, false).await;
    w.sweep().await;
    assert_eq!(w.forge_assets("app.bin")[0].0, b"v2 bytes");
    assert_eq!(w.local_asset("app.bin").await.as_deref(), Some(&b"v2 bytes"[..]));
}

impl World {
    /// Has another process delete the repo while the forge answers the next
    /// request to a path that ends in `end`, and sweeps.
    async fn swept_while_deleted(&self, end: &'static str) {
        let elsewhere = AppContext {
            backend: self.ctx.backend(),
            cipher: std::sync::Arc::clone(&self.ctx.cipher),
            ..ctx(&self._dir.path().join("elsewhere"))
        };
        self.fake.meanwhile(end, async move {
            let repo = elsewhere.resolve_repo("team/proj").await.unwrap().unwrap();
            core_repo::delete(&elsewhere, &repo, "team/proj").await.unwrap();
        });
        self.sweep().await;
        let config = self.repo.remote.get_repo_config().await.unwrap().0;
        assert!(config.deleted_at.is_some(), "nothing was asked of {end}");
    }

    async fn restore(&self) {
        core_repo::restore(&self.ctx, &self.repo).await.unwrap();
        self.sweep().await;
    }

    async fn local_title(&self) -> Option<String> {
        let (release, etag) = self.repo.remote.get_release("v1").await.unwrap();
        etag.map(|_| release.title)
    }
}

#[tokio::test]
async fn a_repo_deleted_during_the_sweep_imports_no_release_nor_its_edits() {
    let w = world(RefDeletionMode::Off).await;
    w.sweep().await;
    let id = w.forge_release().await;

    w.swept_while_deleted("/releases").await;

    assert_eq!(w.local_title().await, None);
    assert_eq!(w.stored().await.release_status.get("v1"), None);
    w.restore().await;
    assert_eq!(w.local_title().await.as_deref(), Some("One"));

    w.forge().update_release(id, &fields("Two")).await.unwrap();
    w.swept_while_deleted("/releases").await;

    assert_eq!(w.local_title().await.as_deref(), Some("One"));
    w.restore().await;
    assert_eq!(w.local_title().await.as_deref(), Some("Two"));
}

#[tokio::test]
async fn a_repo_deleted_while_an_asset_downloads_keeps_the_one_it_had() {
    let w = world(RefDeletionMode::Off).await;
    w.sweep().await;
    let id = w.forge_release().await;
    let first = w.upload_forge_asset(id, "tool.tgz", b"old").await;
    w.sweep().await;
    w.forge().delete_asset(first).await.unwrap();
    let second = w.upload_forge_asset(id, "tool.tgz", b"new").await;
    let end: &'static str = format!("/releases/assets/{second}").leak();

    w.swept_while_deleted(end).await;

    assert_eq!(w.local_asset("tool.tgz").await.as_deref(), Some(&b"old"[..]));
    assert!(w.repo.remote.list_release_trash(Some("v1")).await.unwrap().is_empty());
    assert_eq!(w.asset_state("tool.tgz").await, None);

    w.restore().await;
    assert_eq!(w.local_asset("tool.tgz").await.as_deref(), Some(&b"new"[..]));
}

#[tokio::test]
async fn a_repo_deleted_during_the_sweep_trashes_nothing_the_forge_deleted() {
    let w = world(RefDeletionMode::Auto).await;
    w.local_release().await;
    w.add_local_asset("app.bin", b"local bytes").await;
    w.sweep().await;
    let id = w.forge_assets("app.bin")[0].1;
    w.forge().delete_asset(id).await.unwrap();

    w.swept_while_deleted("/releases").await;

    assert!(w.local_asset("app.bin").await.is_some());
    w.restore().await;
    assert_eq!(w.local_asset("app.bin").await, None);
}

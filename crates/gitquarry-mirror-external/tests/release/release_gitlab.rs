//! Releases synced with a GitLab mirror, through the real sweep against
//! `FakeGitLab`: published and edited from here, imported and pulled from
//! the forge, and a draft or prerelease left alone because GitLab cannot
//! hold the flag. Assets are never moved: GitLab's are links.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::release;
use gitquarry_forge_clients::gitlab::GitLabForge;
use gitquarry_forge_clients::{Pacing, ReleaseApi, ReleaseFields};
use gitquarry_i18n::Locale;
use gitquarry_mirror_external::access::{
    ExternalMirror, ExternalMirrorProvider, RefDeletionMode, ReleaseSyncState, SyncDirection,
};
use gitquarry_mirror_external::domain;
use gitquarry_mirror_external::engine::{self, SyncTrigger};
use gitquarry_mirror_external::publish::MirrorToken;
use gitquarry_mirror_external::releases::{self, AssetSkip, ReleaseSide, ReleaseSkip};
use gitquarry_test_support::fake_gitlab::FakeGitLab;
use gitquarry_test_support::{Work, ctx, git};
use sha2::{Digest, Sha256};
use std::time::Duration;

const RELEASES: &str = "/api/v4/projects/acme%2Fdemo/releases";

struct World {
    _dir: tempfile::TempDir,
    _work: Work,
    ctx: AppContext,
    repo: ResolvedRepo,
    mirror: ExternalMirror,
    fake: FakeGitLab,
}

/// A repo with `main` and tag `v1`, and a GitLab-provider mirror of it on
/// the fake GitLab with release sync on.
async fn world() -> World {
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

    let fake = FakeGitLab::start("acme/demo").await;
    let mirror = domain::create(
        &ctx,
        &repo.uid,
        ExternalMirror {
            remote_url: fake.repo_url(),
            token: MirrorToken::new(fake.token.clone()),
            provider: ExternalMirrorProvider::GitLab,
            direction: SyncDirection::Bidirectional,
            enabled: true,
            sync_releases: true,
            label: "gitlab".to_string(),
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

    async fn pass(&self) -> releases::ReleaseReport {
        releases::sync_releases_once(&self.ctx, &self.repo, &self.mirror, SyncTrigger::Sweep, 0)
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

    async fn deletions(&self, mode: RefDeletionMode) {
        let (mut mirror, etag) = domain::get(&self.ctx, &self.repo.uid, &self.mirror.id)
            .await
            .unwrap()
            .unwrap();
        mirror.deletions = mode;
        assert_eq!(
            domain::update(&self.ctx, &self.repo.uid, &mirror, &etag).await.unwrap(),
            gitquarry_core::storage::Cas::Ok
        );
    }

    async fn local_release(&self, title: &str, prerelease: bool, draft: bool) {
        let _ = release::create(
            &self.ctx,
            &self.repo,
            "v1",
            title,
            &format!("notes of {title}"),
            prerelease,
            draft,
            "alice",
            Locale::En,
        )
        .await
        .unwrap();
    }

    async fn edit_local(&self, title: &str, prerelease: bool, draft: bool) {
        let _ = release::edit(
            &self.repo,
            "v1",
            title,
            &format!("notes of {title}"),
            prerelease,
            draft,
            Locale::En,
        )
        .await
        .unwrap();
    }

    async fn local_title(&self) -> String {
        self.repo.remote.get_release("v1").await.unwrap().0.title
    }

    async fn add_local_asset(&self, name: &str, bytes: &[u8]) {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        let _ = release::add_asset(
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
    }

    fn forge(&self) -> GitLabForge {
        let pacing = Pacing {
            min_write_gap: Duration::ZERO,
            max_attempts: 1,
            max_inline_wait: Duration::from_secs(5),
        };
        GitLabForge::with_pacing(&self.fake.repo_url(), &self.fake.token, pacing).unwrap()
    }

    /// Release creates and edits the forge received.
    fn release_writes(&self) -> usize {
        self.fake
            .requests()
            .iter()
            .filter(|r| {
                (r.method == "POST" && r.path == RELEASES) || (r.method == "PUT" && r.path.starts_with(RELEASES))
            })
            .count()
    }
}

#[tokio::test]
async fn a_local_release_is_created_on_gitlab_edited_and_then_left_alone() {
    let w = world().await;
    w.local_release("One", false, false).await;
    w.sweep().await;

    let remote = w.fake.releases();
    assert_eq!(remote.len(), 1);
    assert_eq!(remote[0].body["tag_name"], "v1");
    assert_eq!(remote[0].body["name"], "One");
    assert_eq!(remote[0].body["description"], "notes of One");
    let stored = w.stored().await;
    assert_eq!(stored.release_status.get("v1"), Some(&ReleaseSyncState::InSync));
    assert_eq!(stored.last_error, None);
    assert_eq!(w.release_writes(), 1);

    w.edit_local("Uno", false, false).await;
    let report = w.pass().await;
    assert_eq!(report.updated, vec![("v1".to_string(), ReleaseSide::Remote)]);
    assert_eq!(w.fake.releases()[0].body["name"], "Uno");

    let writes = w.release_writes();
    w.sweep().await;
    w.sweep().await;
    assert_eq!(w.release_writes(), writes, "an unchanged release was written again");
    assert_eq!(w.fake.releases().len(), 1);
}

#[tokio::test]
async fn a_gitlab_release_is_pulled_and_its_edits_flow_back() {
    let w = world().await;
    w.sweep().await;
    let forge = w.forge();
    let created = forge.create_release("v1", &fields("From gitlab")).await.unwrap();

    w.sweep().await;
    let (imported, _etag) = w.repo.remote.get_release("v1").await.unwrap();
    assert_eq!(imported.title, "From gitlab");
    assert_eq!(imported.notes, "notes of From gitlab");
    assert!(!imported.is_draft && !imported.is_prerelease);
    assert_eq!(imported.created_by, format!("mirror:{}", w.mirror.id));
    let writes = w.release_writes();

    forge
        .update_release(created.id, &fields("Edited on gitlab"))
        .await
        .unwrap();
    let report = w.pass().await;
    assert_eq!(report.updated, vec![("v1".to_string(), ReleaseSide::Local)]);
    assert_eq!(w.local_title().await, "Edited on gitlab");
    assert_eq!(
        w.release_writes(),
        writes + 1,
        "only the test's own edit reached the forge"
    );
}

#[tokio::test]
async fn a_draft_or_prerelease_is_skipped_with_its_reason_and_never_sent() {
    for (prerelease, draft) in [(false, true), (true, false)] {
        let w = world().await;
        w.sweep().await;
        w.local_release("One", prerelease, draft).await;

        let report = w.pass().await;

        assert_eq!(
            report.skipped,
            vec![("v1".to_string(), ReleaseSkip::Unrepresentable)],
            "{report:?}"
        );
        assert!(report.errors.is_empty() && report.created.is_empty(), "{report:?}");
        assert!(w.fake.releases().is_empty());
        assert_eq!(w.release_writes(), 0);
        let stored = w.stored().await;
        let Some(ReleaseSyncState::Skipped(reason)) = stored.release_status.get("v1") else {
            panic!("{:?}", stored.release_status);
        };
        assert!(reason.contains("draft or prerelease"), "{reason}");
    }
}

#[tokio::test]
async fn a_release_later_marked_prerelease_keeps_the_forge_copy_untouched() {
    let w = world().await;
    w.local_release("One", false, false).await;
    w.sweep().await;
    let writes = w.release_writes();

    w.edit_local("One", true, false).await;
    let report = w.pass().await;

    assert_eq!(
        report.skipped,
        vec![("v1".to_string(), ReleaseSkip::Unrepresentable)],
        "{report:?}"
    );
    assert_eq!(w.release_writes(), writes);
    assert_eq!(w.fake.releases().len(), 1);
}

#[tokio::test]
async fn local_assets_are_reported_skipped_and_gitlab_links_are_not_imported() {
    let w = world().await;
    w.sweep().await;
    w.local_release("One", false, false).await;
    w.add_local_asset("app.bin", b"local bytes").await;

    let report = w.pass().await;

    assert_eq!(
        report.assets_skipped,
        vec![("v1".to_string(), "app.bin".to_string(), AssetSkip::NoBinaryAssets)],
        "{report:?}"
    );
    assert_eq!(report.created, vec![("v1".to_string(), ReleaseSide::Remote)]);
    w.fake
        .add_link("v1", "installer", "https://cdn.example.com/installer.exe");

    w.sweep().await;

    let stored = release::find_asset(&w.repo, "v1", "installer", Locale::En).await;
    assert!(stored.is_err(), "a link was imported as an asset");
    assert!(
        w.fake.requests().iter().all(|r| !r.path.contains("cdn.example.com")),
        "a link was fetched"
    );
    assert_eq!(w.fake.releases()[0].body["assets"]["links"][0]["name"], "installer");
}

/// GitLab's links and this side's files are never synced, so neither is known
/// to exist anywhere but on the release that survives.
#[tokio::test]
async fn a_surviving_release_with_links_or_files_the_sync_never_copied_is_kept() {
    let w = world().await;
    w.local_release("One", false, false).await;
    w.deletions(RefDeletionMode::Auto).await;
    w.sweep().await;
    w.fake
        .add_link("v1", "installer", "https://cdn.example.com/installer.exe");
    release::delete(&w.repo, "v1").await.unwrap();

    let report = w.pass().await;
    assert_eq!(report.conflicts, vec!["v1".to_string()], "{report:?}");
    assert_eq!(w.fake.releases().len(), 1);

    let w = world().await;
    w.local_release("One", false, false).await;
    w.deletions(RefDeletionMode::Auto).await;
    w.sweep().await;
    w.add_local_asset("app.bin", b"local bytes").await;
    let id = w.forge().get_release_by_tag("v1").await.unwrap().unwrap().id;
    let forge = w.forge();
    forge.list_releases(None).await.unwrap();
    forge.delete_release(id).await.unwrap();

    let report = w.pass().await;
    assert_eq!(report.conflicts, vec!["v1".to_string()], "{report:?}");
    assert!(w.repo.remote.get_release("v1").await.unwrap().1.is_some());
}

#[tokio::test]
async fn a_local_edit_reaches_gitlab_after_a_sweep_that_got_a_304() {
    let w = world().await;
    w.local_release("One", false, false).await;
    // The first sweep writes to the forge and drops the list's etag, the
    // second stores it, the third is answered 304.
    for _ in 0..3 {
        w.sweep().await;
    }
    let last_list = w
        .fake
        .requests()
        .into_iter()
        .rfind(|r| r.method == "GET" && r.path == RELEASES)
        .unwrap();
    assert!(last_list.headers.contains_key("if-none-match"));

    w.edit_local("Uno", false, false).await;
    let report = w.pass().await;

    assert_eq!(
        report.updated,
        vec![("v1".to_string(), ReleaseSide::Remote)],
        "{report:?}"
    );
    assert_eq!(w.fake.releases()[0].body["name"], "Uno");
}

#[tokio::test]
async fn a_release_deleted_on_one_side_is_deleted_on_the_other_under_auto() {
    let w = world().await;
    w.deletions(RefDeletionMode::Auto).await;
    w.local_release("One", false, false).await;
    for _ in 0..3 {
        w.sweep().await;
    }
    release::delete(&w.repo, "v1").await.unwrap();
    let report = w.pass().await;
    assert_eq!(
        report.deleted,
        vec![("v1".to_string(), ReleaseSide::Remote)],
        "{report:?}"
    );
    assert!(w.fake.releases().is_empty());
    let tag = git(&w.fake.git_dir, &["tag", "--list"]).await;
    assert_eq!(tag.trim(), "v1", "the tag went with its release");

    w.local_release("Two", false, false).await;
    for _ in 0..3 {
        w.sweep().await;
    }
    let forge = w.forge();
    let id = forge.get_release_by_tag("v1").await.unwrap().unwrap().id;
    forge.delete_release(id).await.unwrap();
    let report = w.pass().await;
    assert_eq!(
        report.deleted,
        vec![("v1".to_string(), ReleaseSide::Local)],
        "{report:?}"
    );
    assert_eq!(w.repo.remote.list_release_trash(Some("v1")).await.unwrap().len(), 1);
}

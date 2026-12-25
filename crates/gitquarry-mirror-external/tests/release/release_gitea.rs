//! Releases and attachments synced with a Gitea/Forgejo mirror, through the
//! real sweep against `FakeGitea`: published and edited from here, imported
//! and pulled from the forge, attachments moved both ways with their sha256
//! checked, the forge reporting none.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::release;
use gitquarry_forge_clients::codeberg::CodebergForge;
use gitquarry_forge_clients::{Pacing, ReleaseApi, ReleaseFields};
use gitquarry_i18n::Locale;
use gitquarry_mirror_external::access::{ExternalMirror, ExternalMirrorProvider, ReleaseSyncState, SyncDirection};
use gitquarry_mirror_external::domain;
use gitquarry_mirror_external::engine::{self, SyncTrigger};
use gitquarry_mirror_external::publish::MirrorToken;
use gitquarry_mirror_external::releases::{self, ReleaseSide};
use gitquarry_test_support::fake_gitea::FakeGitea;
use gitquarry_test_support::{Work, ctx, git};
use sha2::{Digest, Sha256};
use std::time::Duration;

const RELEASES: &str = "/api/v1/repos/acme/demo/releases";

struct World {
    _dir: tempfile::TempDir,
    _work: Work,
    ctx: AppContext,
    repo: ResolvedRepo,
    mirror: ExternalMirror,
    fake: FakeGitea,
}

/// A repo with `main` and tag `v1`, and a Codeberg-provider mirror of it on
/// the fake Gitea with release sync on.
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

    let fake = FakeGitea::start("acme", "demo").await;
    let mirror = domain::create(
        &ctx,
        &repo.uid,
        ExternalMirror {
            remote_url: fake.repo_url("acme", "demo"),
            token: MirrorToken::new(fake.token.clone()),
            provider: ExternalMirrorProvider::Codeberg,
            direction: SyncDirection::Bidirectional,
            enabled: true,
            sync_releases: true,
            label: "gitea".to_string(),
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

    async fn local_release(&self, title: &str) {
        let _ = release::create(
            &self.ctx,
            &self.repo,
            "v1",
            title,
            &format!("notes of {title}"),
            false,
            false,
            "alice",
            Locale::En,
        )
        .await
        .unwrap();
    }

    async fn edit_local(&self, title: &str) {
        let _ = release::edit(
            &self.repo,
            "v1",
            title,
            &format!("notes of {title}"),
            false,
            false,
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

    fn forge(&self) -> CodebergForge {
        let pacing = Pacing {
            min_write_gap: Duration::ZERO,
            max_attempts: 1,
            max_inline_wait: Duration::from_secs(5),
        };
        CodebergForge::with_pacing(&self.fake.repo_url("acme", "demo"), &self.fake.token, pacing).unwrap()
    }

    /// Release creates and edits the forge received.
    fn release_writes(&self) -> usize {
        self.fake
            .requests()
            .iter()
            .filter(|r| {
                (r.method == "POST" && r.path == RELEASES) || (r.method == "PATCH" && r.path.starts_with(RELEASES))
            })
            .count()
    }

    fn uploads(&self) -> usize {
        self.fake
            .requests()
            .iter()
            .filter(|r| r.method == "POST" && r.path.ends_with("/assets"))
            .count()
    }

    fn downloads(&self) -> usize {
        self.fake.requests().iter().filter(|r| r.method == "DOWNLOAD").count()
    }
}

#[tokio::test]
async fn a_local_release_is_created_on_gitea_edited_and_then_left_alone() {
    let w = world().await;
    w.local_release("One").await;
    w.sweep().await;

    let remote = w.fake.releases();
    assert_eq!(remote.len(), 1);
    assert_eq!(remote[0].body["tag_name"], "v1");
    assert_eq!(remote[0].body["name"], "One");
    assert_eq!(remote[0].body["body"], "notes of One");
    let stored = w.stored().await;
    assert_eq!(stored.release_status.get("v1"), Some(&ReleaseSyncState::InSync));
    assert_eq!(stored.last_error, None);
    assert_eq!(w.release_writes(), 1);

    w.edit_local("Uno").await;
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
async fn a_gitea_release_is_pulled_and_its_edits_flow_back() {
    let w = world().await;
    w.sweep().await;
    let created = w.forge().create_release("v1", &fields("From gitea")).await.unwrap();

    w.sweep().await;
    let (imported, _etag) = w.repo.remote.get_release("v1").await.unwrap();
    assert_eq!(imported.title, "From gitea");
    assert_eq!(imported.notes, "notes of From gitea");
    assert_eq!(imported.created_by, format!("mirror:{}", w.mirror.id));
    let writes = w.release_writes();

    w.forge()
        .update_release(created.id, &fields("Edited on gitea"))
        .await
        .unwrap();
    let report = w.pass().await;
    assert_eq!(report.updated, vec![("v1".to_string(), ReleaseSide::Local)]);
    assert_eq!(w.local_title().await, "Edited on gitea");
    assert_eq!(
        w.release_writes(),
        writes + 1,
        "only the test's own edit reached the forge"
    );
}

#[tokio::test]
async fn a_local_asset_is_uploaded_as_multipart_and_left_alone() {
    let w = world().await;
    w.local_release("One").await;
    w.add_local_asset("app.bin", b"local bytes").await;
    w.sweep().await;

    let assets = w.fake.assets();
    assert_eq!(assets.len(), 1);
    assert_eq!(assets[0].name, "app.bin");
    assert_eq!(assets[0].body, b"local bytes");
    let post = w
        .fake
        .requests()
        .into_iter()
        .find(|r| r.method == "POST" && r.path.ends_with("/assets"))
        .unwrap();
    assert!(post.headers["content-type"].starts_with("multipart/form-data"));

    w.sweep().await;
    w.sweep().await;
    assert_eq!(w.uploads(), 1, "an unchanged asset was uploaded again");
    assert_eq!(w.fake.assets().len(), 1);
}

#[tokio::test]
async fn a_gitea_attachment_is_downloaded_with_its_sha256_computed_here() {
    let w = world().await;
    w.sweep().await;
    let id = w.forge().create_release("v1", &fields("One")).await.unwrap().id;
    w.forge()
        .upload_asset(
            id,
            "tool.tgz",
            Box::new(std::io::Cursor::new(b"forge bytes".to_vec())),
            11,
        )
        .await
        .unwrap();
    w.sweep().await;

    assert_eq!(w.local_asset("tool.tgz").await.as_deref(), Some(&b"forge bytes"[..]));
    let stored = release::find_asset(&w.repo, "v1", "tool.tgz", Locale::En)
        .await
        .unwrap();
    assert_eq!(stored.sha256, sha256(b"forge bytes"));
    assert_eq!(stored.uploaded_by, format!("mirror:{}", w.mirror.id));
    let storage = w.fake.requests().into_iter().rfind(|r| r.method == "DOWNLOAD").unwrap();
    assert!(
        !storage.headers.contains_key("authorization"),
        "token sent to the storage host"
    );

    let (downloads, uploads) = (w.downloads(), w.uploads());
    w.sweep().await;
    assert_eq!(w.downloads(), downloads, "an unchanged attachment was downloaded again");
    assert_eq!(w.uploads(), uploads, "the pulled attachment was pushed back");
}

#[tokio::test]
async fn a_local_change_replaces_the_gitea_attachment() {
    let w = world().await;
    w.local_release("One").await;
    w.add_local_asset("app.bin", b"first").await;
    w.sweep().await;
    assert_eq!(w.fake.assets()[0].body, b"first");

    let _ = release::remove_asset(&w.repo, "v1", "app.bin", Locale::En)
        .await
        .unwrap();
    w.add_local_asset("app.bin", b"second").await;
    w.sweep().await;

    let assets = w.fake.assets();
    assert_eq!(assets.len(), 1, "the old attachment was left next to the new one");
    assert_eq!(assets[0].body, b"second");
}

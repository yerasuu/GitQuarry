//! The real binary against a repo whose releases sit in the trash:
//! `gitquarry mirror releases-trash list|restore|purge` and its spelling
//! `mirror restore --release`. Nothing changes without `--apply`, a purge by id
//! needs the id repeated, and every change is audited as `operator`.

use gitquarry_core::app::AppContext;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::storage::remote::{ReleaseMeta, TrashCause, TrashId, TrashStatus};
use gitquarry_test_support::ctx;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

const PASSPHRASE: &str = "hunter2";
const REPO: &str = "alice/keep";
const CAUSE: TrashCause<'static> = TrashCause {
    deleted_by: "mirror:m1",
    reason: "gone from the forge",
    origin: "mirror:m1",
};

struct Fixture {
    dir: tempfile::TempDir,
    config: PathBuf,
}

async fn instance(dir: &Path) -> AppContext {
    let base = ctx(dir);
    let cipher = bootstrap::get_or_create_cipher(base.backend.as_ref(), PASSPHRASE)
        .await
        .unwrap();
    AppContext {
        cipher: Arc::new(cipher),
        mirrors_root: dir.join("mirrors"),
        ..base
    }
}

impl Fixture {
    /// [`REPO`] with the releases `tags`, all trashed.
    async fn new(tags: &[&str]) -> (Fixture, Vec<TrashId>) {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("gitquarry.toml");
        gitquarry_test_support::private_file::write_private(
            &config,
            format!(
                "[buckets.main]\ndriver = \"local\"\nengine = \"redb\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n",
                dir.path().join("bucket").to_string_lossy()
            ),
        )
        .unwrap();
        let ctx = instance(dir.path()).await;
        let repo = gitquarry_test_support::repo(&ctx, REPO).await;
        let mut ids = Vec::new();
        for tag in tags {
            let release = ReleaseMeta {
                tag: (*tag).to_string(),
                title: format!("Release {tag}"),
                ..Default::default()
            };
            let _ = repo.remote.put_release(&release, None).await.unwrap();
            ids.push(repo.remote.trash_release(tag, CAUSE).await.unwrap());
        }
        drop(repo);
        drop(ctx);
        (Fixture { dir, config }, ids)
    }

    fn run_any(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_gitquarry"))
            .args(args)
            .env("GITQUARRY_CONFIG", &self.config)
            .output()
            .unwrap()
    }

    fn run(&self, args: &[&str]) -> String {
        let out = self.run_any(args);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn fail(&self, args: &[&str]) -> String {
        let out = self.run_any(args);
        assert!(!out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
        String::from_utf8_lossy(&out.stderr).into_owned()
    }

    async fn state(&self) -> (Vec<(TrashId, TrashStatus)>, Vec<String>, Vec<String>) {
        let ctx = instance(self.dir.path()).await;
        let repo = ctx.resolve_repo(REPO).await.unwrap().unwrap();
        let trash = repo.remote.list_release_trash(None).await.unwrap();
        let live = repo.remote.list_release_tags().await.unwrap();
        let audit = gitquarry_core::storage::audit::list_recent(&ctx.backend(), &ctx.cipher)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.actor == "operator")
            .map(|e| format!("{} {}", e.action, e.target))
            .collect();
        (
            trash.into_iter().map(|e| (e.id, e.record.status)).collect(),
            live,
            audit,
        )
    }
}

#[tokio::test]
async fn list_shows_each_record_with_its_cause() {
    let (gq, ids) = Fixture::new(&["v1", "v2"]).await;
    let out = gq.run(&["mirror", "releases-trash", "list", "--repo", REPO]);
    for id in &ids {
        assert!(out.contains(id.as_str()), "{out}");
    }
    assert!(out.contains("trashed"), "{out}");
    assert!(out.contains("mirror:m1: gone from the forge"), "{out}");
    let one = gq.run(&["mirror", "releases-trash", "list", "--repo", REPO, "--release", "v2"]);
    assert!(one.contains("v2") && !one.contains(" v1 "), "{one}");
}

#[tokio::test]
async fn restore_only_says_what_it_would_do_until_apply() {
    let (gq, ids) = Fixture::new(&["v1"]).await;
    let dry = gq.run(&["mirror", "restore", "--repo", REPO, "--release", "v1"]);
    assert!(dry.contains("would restore"), "{dry}");
    let (trash, live, audit) = gq.state().await;
    assert_eq!(trash, vec![(ids[0].clone(), TrashStatus::Trashed)]);
    assert!(live.is_empty() && audit.is_empty());

    let done = gq.run(&["mirror", "restore", "--repo", REPO, "--release", "v1", "--apply"]);
    assert!(done.contains("restored."), "{done}");
    let (trash, live, audit) = gq.state().await;
    assert_eq!(trash, vec![(ids[0].clone(), TrashStatus::Restored)]);
    assert_eq!(live, vec!["v1".to_string()]);
    assert_eq!(audit, vec![format!("release.trash.restore {REPO}")]);
}

#[tokio::test]
async fn restoring_over_a_live_release_is_refused() {
    let (gq, ids) = Fixture::new(&["v1"]).await;
    gq.run(&[
        "mirror",
        "releases-trash",
        "restore",
        "--repo",
        REPO,
        "--id",
        ids[0].as_str(),
        "--apply",
    ]);
    // A second trash record of the same tag, while the tag is live.
    let ctx = instance(gq.dir.path()).await;
    let repo = ctx.resolve_repo(REPO).await.unwrap().unwrap();
    let again = repo.remote.trash_release("v1", CAUSE).await.unwrap();
    let _ = repo
        .remote
        .put_release(
            &ReleaseMeta {
                tag: "v1".into(),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    drop((repo, ctx));

    let err = gq.fail(&[
        "mirror",
        "releases-trash",
        "restore",
        "--repo",
        REPO,
        "--id",
        again.as_str(),
        "--apply",
    ]);
    assert!(err.contains("not restored"), "{err}");
}

#[tokio::test]
async fn a_release_with_several_records_asks_for_an_id() {
    let (gq, _) = Fixture::new(&["v1"]).await;
    let ctx = instance(gq.dir.path()).await;
    let repo = ctx.resolve_repo(REPO).await.unwrap().unwrap();
    let _ = repo
        .remote
        .put_release(
            &ReleaseMeta {
                tag: "v1".into(),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    repo.remote
        .trash_release(
            "v1",
            TrashCause {
                reason: "again",
                ..CAUSE
            },
        )
        .await
        .unwrap();
    drop((repo, ctx));
    let err = gq.fail(&["mirror", "restore", "--repo", REPO, "--release", "v1"]);
    assert!(err.contains("--id"), "{err}");
}

#[tokio::test]
async fn purge_by_id_needs_apply_and_the_id_repeated() {
    let (gq, ids) = Fixture::new(&["v1", "v2"]).await;
    let id = ids[0].as_str();
    let dry = gq.run(&["mirror", "releases-trash", "purge", "--repo", REPO, "--id", id]);
    assert!(dry.contains("would purge"), "{dry}");
    let err = gq.fail(&[
        "mirror",
        "releases-trash",
        "purge",
        "--repo",
        REPO,
        "--id",
        id,
        "--apply",
    ]);
    assert!(err.contains("--confirm-id"), "{err}");
    let wrong = gq.fail(&[
        "mirror",
        "releases-trash",
        "purge",
        "--repo",
        REPO,
        "--id",
        id,
        "--apply",
        "--confirm-id",
        ids[1].as_str(),
    ]);
    assert!(wrong.contains("--confirm-id"), "{wrong}");
    assert_eq!(gq.state().await.0.len(), 2);

    gq.run(&[
        "mirror",
        "releases-trash",
        "purge",
        "--repo",
        REPO,
        "--id",
        id,
        "--apply",
        "--confirm-id",
        id,
    ]);
    let (trash, _, audit) = gq.state().await;
    assert_eq!(trash, vec![(ids[1].clone(), TrashStatus::Trashed)]);
    assert_eq!(audit, vec![format!("release.trash.purge {REPO}")]);
}

#[tokio::test]
async fn purge_older_than_takes_only_what_is_old_enough() {
    let (gq, _) = Fixture::new(&["v1", "v2"]).await;
    let young = gq.run(&[
        "mirror",
        "releases-trash",
        "purge",
        "--repo",
        REPO,
        "--older-than-days",
        "1",
        "--apply",
    ]);
    assert!(young.contains("nothing to purge"), "{young}");
    assert_eq!(gq.state().await.0.len(), 2);

    // The cutoff is whole seconds: a record of this second is not older than 0 days.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let dry = gq.run(&[
        "mirror",
        "releases-trash",
        "purge",
        "--repo",
        REPO,
        "--older-than-days",
        "0",
    ]);
    assert_eq!(dry.matches("would purge").count(), 2, "{dry}");
    assert_eq!(gq.state().await.0.len(), 2);
    gq.run(&[
        "mirror",
        "releases-trash",
        "purge",
        "--repo",
        REPO,
        "--older-than-days",
        "0",
        "--apply",
    ]);
    assert!(gq.state().await.0.is_empty());
}

/// A restore puts a release back, which an archived repo takes from nobody
/// (#1167), the operator included; a dry run says so too.
#[tokio::test]
async fn an_archived_repo_restores_no_release() {
    let (gq, ids) = Fixture::new(&["v1"]).await;
    let set_archived = async |archived| {
        let ctx = instance(gq.dir.path()).await;
        let repo = ctx.resolve_repo(REPO).await.unwrap().unwrap();
        gitquarry_test_support::set_archived(&ctx, &repo, archived).await;
    };
    set_archived(true).await;
    let restore = ["mirror", "restore", "--repo", REPO, "--release", "v1"];
    let apply = [&restore[..], &["--apply"]].concat();
    for args in [&restore[..], &apply] {
        let err = gq.fail(args);
        assert!(err.contains("archiv"), "{err}");
    }
    let (trash, live, _) = gq.state().await;
    assert_eq!(trash, vec![(ids[0].clone(), TrashStatus::Trashed)]);
    assert!(live.is_empty());

    set_archived(false).await;
    gq.run(&apply);
    assert_eq!(gq.state().await.1, ["v1"]);
}

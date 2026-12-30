//! The real binary's `gitquarry repack --apply` after a forced mirror sync
//! (#296): the overwritten sha's objects survive while its record is
//! restorable, on either side, and the restore puts the sha back afterwards;
//! once the mirror is deleted with its records (#333) they don't.
//!
//! The overwritten commit is reachable from nothing but the record: the
//! local one only from `main` before the force, the remote one only from the
//! forge's `main` before the force.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::storage::Backend;
use gitquarry_mirror_external::access::ExternalMirror;
use gitquarry_mirror_external::divergence::{DiffLimits, Pins, Side};
use gitquarry_mirror_external::domain::{self, DeleteConfirmation};
use gitquarry_mirror_external::force::{
    ForceConfirmation, ForceDirection, ForceRequest, ForceRestoreRequest, apply_force, restore_overwritten,
};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{Work, ctx, git};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

const PASSPHRASE: &str = "hunter2";
const REPO: &str = "alice/forced";
const MAIN: &str = "refs/heads/main";

/// An instance over the fixture's bucket. `mirrors` names a fresh cache
/// directory, so what it reads comes from the bucket.
async fn instance(dir: &Path, mirrors: &str) -> AppContext {
    let base = ctx(dir);
    let cipher = bootstrap::get_or_create_cipher(base.backend.as_ref(), PASSPHRASE)
        .await
        .unwrap();
    AppContext {
        cipher: Arc::new(cipher),
        mirrors_root: dir.join(mirrors),
        ..base
    }
}

async fn resolve(ctx: &AppContext) -> ResolvedRepo {
    ctx.resolve_repo(REPO).await.unwrap().unwrap()
}

struct Fixture {
    dir: tempfile::TempDir,
    config: PathBuf,
    mirror: ExternalMirror,
    target: PathBuf,
    local: String,
    remote: String,
    _work: Work,
    _target_dir: tempfile::TempDir,
}

impl Fixture {
    /// `main` is `base` plus `local` here and `base` plus `remote` on the
    /// forge, and the repo has two packs; then `direction` is forced.
    async fn forced(direction: ForceDirection) -> Fixture {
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
        let ctx = instance(dir.path(), "mirrors").await;
        let repo = gitquarry_test_support::repo(&ctx, REPO).await;
        let work = Work::new().await;
        work.commit(&[("f.txt", "base\n")], "base").await;
        work.push(&repo, MAIN).await;

        let target_dir = tempfile::tempdir().unwrap();
        let target = target_dir.path().join("target.git");
        git(
            target_dir.path(),
            &["clone", "-q", "--bare", &work.path().to_string_lossy(), "target.git"],
        )
        .await;
        let remote_work = target_dir.path().join("remote-work");
        git(
            target_dir.path(),
            &["clone", "-q", &target.to_string_lossy(), "remote-work"],
        )
        .await;
        std::fs::write(remote_work.join("r.txt"), "remote only\n").unwrap();
        git(&remote_work, &["add", "-A"]).await;
        git(&remote_work, &["commit", "-q", "-m", "remote"]).await;
        git(&remote_work, &["push", "-q", "origin", "HEAD:refs/heads/main"]).await;
        let remote = git(&remote_work, &["rev-parse", "HEAD"]).await;

        let local = work.commit(&[("f.txt", "local only\n")], "local").await;
        work.push(&repo, MAIN).await;
        assert!(repo.remote.list_pack_names().await.unwrap().len() >= 2);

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
        let stored = domain::create(
            &ctx,
            &repo.uid,
            ExternalMirror {
                remote_url: "https://example.invalid/acme/target.git".to_string(),
                token: gitquarry_mirror_external::publish::MirrorToken::new("test-token-296".to_string()),
                enabled: true,
                label: "target".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mirror = ExternalMirror {
            remote_url: target.to_string_lossy().to_string(),
            ..stored
        };
        gitquarry_test_support::store_mirror(&ctx, &repo.uid, &mirror.id, &mirror).await;
        let name = MAIN.parse().unwrap();
        apply_force(
            &ctx,
            &repo,
            &mirror,
            &ForceRequest {
                ref_name: &name,
                direction,
                pins: Some(Pins {
                    local: &local,
                    remote: &remote,
                }),
                limits: DiffLimits::default(),
            },
            ForceConfirmation {
                typed_ref_name: MAIN,
                confirm_head: true,
            },
            "alice",
        )
        .await
        .unwrap();
        Fixture {
            dir,
            config,
            mirror,
            target,
            local,
            remote,
            _work: work,
            _target_dir: target_dir,
        }
    }

    /// Deletes the mirror, confirming the purge of its restorable record.
    async fn delete_mirror(&self) {
        let ctx = instance(self.dir.path(), "mirrors-delete").await;
        let repo = resolve(&ctx).await;
        let purged = domain::delete(&ctx, &repo.uid, &self.mirror.id, DeleteConfirmation::PurgeRestorable)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(purged.restorable_forces, 1);
    }

    fn repack(&self) -> String {
        repack(&self.config)
    }

    /// Whether `sha` and its history can be read from the bucket's packs.
    async fn readable(&self, sha: &str, mirrors: &str) -> bool {
        let ctx = instance(self.dir.path(), mirrors).await;
        let repo = resolve(&ctx).await;
        let mirror = ctx.open_mirror(&repo).await.unwrap();
        gitquarry_core::git::objects_complete(&mirror.path, sha).await.unwrap()
    }

    async fn restore(&self, side: Side, overwritten: &str) {
        let ctx = instance(self.dir.path(), "mirrors-restore").await;
        self.restore_in(&ctx, side, overwritten).await;
    }

    async fn restore_in(&self, ctx: &AppContext, side: Side, overwritten: &str) {
        let repo = resolve(ctx).await;
        restore_overwritten(
            ctx,
            &repo,
            &self.mirror,
            ForceRestoreRequest {
                side,
                ref_name: MAIN,
                overwritten_sha: overwritten,
            },
            "alice",
        )
        .await
        .unwrap();
    }
}

fn repack(config: &Path) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .args(["repack", REPO, "--apply"])
        .env("GITQUARRY_CONFIG", config)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{stderr}");
    stderr
}

#[tokio::test]
async fn repack_keeps_an_overwritten_local_sha_and_it_is_restored_after() {
    let f = Fixture::forced(ForceDirection::RemoteWins).await;

    let stderr = f.repack();

    assert!(
        stderr.contains("keeping the objects of 1 deleted or overwritten ref(s)"),
        "{stderr}"
    );
    assert!(f.readable(&f.local, "mirrors-after").await);
    f.restore(Side::Local, &f.local).await;
    let ctx = instance(f.dir.path(), "mirrors-check").await;
    let (manifest, _etag) = resolve(&ctx).await.remote.get_manifest().await.unwrap();
    assert_eq!(manifest.refs.get(MAIN), Some(&f.local));
}

#[tokio::test]
async fn repack_keeps_an_overwritten_remote_sha_and_it_is_restored_after() {
    let f = Fixture::forced(ForceDirection::LocalWins).await;
    assert_eq!(git(&f.target, &["rev-parse", MAIN]).await, f.local);

    let stderr = f.repack();

    assert!(
        stderr.contains("keeping the objects of 1 deleted or overwritten ref(s)"),
        "{stderr}"
    );
    assert!(f.readable(&f.remote, "mirrors-after").await);
    f.restore(Side::Remote, &f.remote).await;
    assert_eq!(git(&f.target, &["rev-parse", MAIN]).await, f.remote);
}

#[tokio::test]
async fn repack_drops_an_overwritten_sha_once_its_mirror_is_deleted() {
    let f = Fixture::forced(ForceDirection::RemoteWins).await;
    f.delete_mirror().await;

    let stderr = f.repack();

    assert!(!stderr.contains("keeping the objects"), "{stderr}");
    assert!(!f.readable(&f.local, "mirrors-after").await);
}

/// The mirror is in line with the refs, but lacks the packs: only the restore
/// itself looks for them.
#[tokio::test]
async fn an_overwritten_sha_is_restored_although_its_pack_is_replaced_meanwhile() {
    let f = Fixture::forced(ForceDirection::RemoteWins).await;
    let ctx = instance(f.dir.path(), "mirrors-restore").await;
    let repo = resolve(&ctx).await;
    let served = ctx.open_mirror(&repo).await.unwrap().path.clone();
    let packs = gitquarry_core::git::objects_pack_dir(&served);
    std::fs::remove_dir_all(&packs).unwrap();
    std::fs::create_dir(&packs).unwrap();
    let first = repo.remote.list_pack_names().await.unwrap().swap_remove(0);
    let config = f.config.clone();
    let bucket = Arc::new(Interrupted::new(
        ctx.backend(),
        Before::Download,
        format!("repos/{}/objects/pack/{first}.idx", repo.uid),
        async move {
            tokio::task::spawn_blocking(move || repack(&config)).await.unwrap();
        },
    ));
    let ctx = AppContext {
        backend: Arc::clone(&bucket) as Arc<dyn Backend>,
        ..ctx
    };

    f.restore_in(&ctx, Side::Local, &f.local).await;

    assert!(bucket.happened().await);
    let (manifest, _etag) = repo.remote.get_latest_manifest().await.unwrap();
    assert_eq!(manifest.refs.get(MAIN), Some(&f.local));
}

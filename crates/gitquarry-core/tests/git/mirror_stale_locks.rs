//! A git that is killed leaves its lock files in the mirror, where they fail
//! every later write of the same ref or file.

use gitquarry_core::app::AppContext;
use gitquarry_core::domain::repo;
use gitquarry_core::git::fetch_local;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_test_support::{Work, ctx, git};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Leaves `lock` as a git killed a minute ago would.
fn abandon(lock: PathBuf) {
    std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
    std::fs::File::create(lock)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(60))
        .unwrap();
}

struct Lab {
    _dir: tempfile::TempDir,
    ctx: AppContext,
    repo: gitquarry_core::app::ResolvedRepo,
    work: Work,
}

impl Lab {
    async fn new() -> Lab {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        let repo = repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
            .await
            .unwrap()
            .unwrap();
        let work = Work::new().await;
        Lab {
            _dir: dir,
            ctx,
            repo,
            work,
        }
    }

    async fn push(&self, content: &str) -> String {
        let sha = self.work.commit(&[("README.md", content)], "c").await;
        self.work.push(&self.repo, "refs/heads/main").await;
        sha
    }

    async fn open(&self) -> PathBuf {
        self.ctx.open_mirror(&self.repo).await.unwrap().path.clone()
    }
}

async fn rev(bare: &Path, name: &str) -> String {
    git(bare, &["rev-parse", name]).await.trim().to_string()
}

#[tokio::test]
async fn a_mirror_with_abandoned_locks_is_brought_up_to_date() {
    let lab = Lab::new().await;
    lab.push("one\n").await;
    let mirror = lab.open().await;
    for lock in ["refs/heads/main.lock", "packed-refs.lock", "HEAD.lock"] {
        abandon(mirror.join(lock));
    }

    let sha = lab.push("two\n").await;
    lab.open().await;

    assert_eq!(rev(&mirror, "refs/heads/main").await, sha);
}

/// A git outlives a request whose client left, so its lock may be in use.
#[tokio::test]
async fn a_lock_just_taken_is_waited_for() {
    let lab = Lab::new().await;
    lab.push("one\n").await;
    let mirror = lab.open().await;
    let sha = lab.push("two\n").await;
    let lock = mirror.join("refs/heads/main.lock");
    std::fs::write(&lock, "").unwrap();

    let held = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(lock.exists(), "a lock in use was removed");
        std::fs::remove_file(&lock).unwrap();
    };
    tokio::join!(lab.open(), held);

    assert_eq!(rev(&mirror, "refs/heads/main").await, sha);
}

/// Killed while it configured a mirror it had just created.
#[tokio::test]
async fn a_mirror_left_half_configured_is_finished() {
    let lab = Lab::new().await;
    lab.push("one\n").await;
    let mirror = lab.ctx.mirrors_root.join(lab.repo.uid.as_str());
    std::fs::create_dir_all(&mirror).unwrap();
    git(&mirror, &["init", "--bare", "--quiet", "."]).await;
    abandon(mirror.join("config.lock"));

    lab.open().await;

    assert_eq!(git(&mirror, &["config", "--local", "gc.auto"]).await.trim(), "0");
    assert_eq!(git(&mirror, &["config", "--local", "gpg.format"]).await.trim(), "ssh");
}

/// The objects of a merge request from a fork go into a mirror that needs no
/// sync, so nothing clears its locks first.
#[tokio::test]
async fn an_abandoned_lock_does_not_stop_a_local_fetch() {
    let lab = Lab::new().await;
    let sha = lab.push("one\n").await;
    let mirror = lab.open().await;
    let dest = lab.ctx.mirrors_root.join("dest");
    std::fs::create_dir_all(&dest).unwrap();
    git(&dest, &["init", "--bare", "--quiet", "."]).await;
    for lock in ["packed-refs.lock", "HEAD.lock", "FETCH_HEAD.lock"] {
        abandon(dest.join(lock));
    }

    assert_eq!(fetch_local(&dest, &mirror, "refs/heads/main").await.unwrap(), sha);

    assert_eq!(rev(&dest, &format!("{sha}^{{commit}}")).await, sha);
}

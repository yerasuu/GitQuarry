//! What a killed fork leaves in the bucket is deleted only once it has stayed
//! the same for a day, and nothing that is or was a repo ever is.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::backup::replica_mark;
use gitquarry_core::domain::repo;
use gitquarry_core::domain::unfinished_creation::{Action, Leftover, MIN_QUIET_SECS, State, sweep};
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::{Backend, Cas, list_all_keys};
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Work, ctx};
use std::path::Path;
use std::sync::Arc;

const T0: u64 = 1_800_000_000;
const LATER: u64 = T0 + 1000 * MIN_QUIET_SECS;
const NOTES: &str = ".conf/unfinished-creations/";

struct Lab {
    _dir: tempfile::TempDir,
    ctx: AppContext,
    source: ResolvedRepo,
    dead: ResolvedRepo,
    /// The `refs.json` and `config.json` the dead fork never got to write.
    missing: [(String, Vec<u8>); 2],
}

impl Lab {
    /// `team/proj` with a commit, and a fork of it that was killed after its
    /// last object was copied: the two objects written next are taken away.
    async fn new() -> Lab {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        let source = repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
            .await
            .unwrap()
            .unwrap();
        let work = Work::new().await;
        work.commit(&[("README.md", "hello\n")], "c").await;
        work.push(&source, "refs/heads/main").await;
        let owner = OwnerRef::User("alice-uid".to_string().into());
        let dead = repo::fork(&ctx, &source, "alice/proj", None, owner, "alice", Locale::En)
            .await
            .unwrap()
            .unwrap();
        let mut missing = Vec::with_capacity(2);
        for tail in ["refs.json", ".conf/config.json"] {
            let key = format!("repos/{}/{tail}", dead.uid);
            let (body, etag) = ctx.backend.get(&key).await.unwrap();
            assert!(etag.is_some(), "{key}");
            let _ = ctx.backend.delete(&key).await.unwrap();
            missing.push((key, body));
        }
        let lab = Lab {
            _dir: dir,
            ctx,
            source,
            dead,
            missing: missing.try_into().unwrap(),
        };
        assert!(!lab.left().await.is_empty(), "the fork copied nothing");
        lab
    }

    async fn sweep(&self, action: Action, now: u64) -> Vec<Leftover> {
        sweep(&self.ctx.backend, &self.ctx.cipher, action, now).await.unwrap()
    }

    /// The state of the dead fork, the only leftover there may be.
    async fn state(&self, action: Action, now: u64) -> State {
        let mut found = self.sweep(action, now).await;
        assert_eq!(found.len(), 1, "{found:?}");
        let found = found.remove(0);
        assert_eq!(found.uid, self.dead.uid);
        found.state
    }

    async fn keys(&self, prefix: &str) -> Vec<String> {
        list_all_keys(self.ctx.backend.as_ref(), prefix).await.unwrap()
    }

    async fn left(&self) -> Vec<String> {
        self.keys(&format!("repos/{}/", self.dead.uid)).await
    }

    async fn put(&self, tail: &str) {
        let key = format!("repos/{}/{tail}", self.dead.uid);
        let cas = self.ctx.backend.put_cas(&key, b"data".to_vec(), None).await.unwrap();
        assert_eq!(cas, Cas::Ok, "{key}");
    }
}

#[tokio::test]
async fn a_dead_fork_is_deleted_a_day_after_it_was_noted() {
    let lab = Lab::new().await;
    let left = lab.left().await;
    let source = lab.keys(&format!("repos/{}/", lab.source.uid)).await;

    let first = lab.sweep(Action::Apply, T0).await;
    assert_eq!(first[0].objects, left.len());
    assert!(first[0].bytes > 0);
    assert_eq!(first[0].state, State::Waiting { secs: MIN_QUIET_SECS });
    assert_eq!(
        lab.state(Action::Apply, T0 + MIN_QUIET_SECS - 1).await,
        State::Waiting { secs: 1 }
    );
    assert_eq!(lab.left().await, left, "deleted before its day was over");

    let due = T0 + MIN_QUIET_SECS;
    assert_eq!(lab.state(Action::Report, due).await, State::Removable);
    assert_eq!(lab.left().await, left, "a report deleted it");
    assert_eq!(lab.state(Action::Apply, due).await, State::Removed);
    assert_eq!(lab.left().await, Vec::<String>::new());
    assert_eq!(lab.keys(NOTES).await, Vec::<String>::new());
    assert_eq!(lab.keys(&format!("repos/{}/", lab.source.uid)).await, source);
    assert!(lab.sweep(Action::Apply, LATER).await.is_empty());
}

#[tokio::test]
async fn a_report_writes_nothing_and_starts_no_wait() {
    let lab = Lab::new().await;
    let before = lab.keys("").await;
    for now in [T0, LATER] {
        assert_eq!(lab.state(Action::Report, now).await, State::NotNoted);
    }
    assert_eq!(lab.keys("").await, before);
    assert_eq!(
        lab.state(Action::Apply, LATER).await,
        State::Waiting { secs: MIN_QUIET_SECS }
    );
}

#[tokio::test]
async fn a_copy_that_goes_on_starts_the_wait_again() {
    let lab = Lab::new().await;
    lab.state(Action::Apply, T0).await;
    lab.put("lfs/0123abcd").await;
    let left = lab.left().await;

    assert_eq!(lab.state(Action::Report, LATER).await, State::NotNoted);
    assert_eq!(
        lab.state(Action::Apply, LATER).await,
        State::Waiting { secs: MIN_QUIET_SECS }
    );
    assert_eq!(lab.left().await, left);
    assert_eq!(lab.state(Action::Apply, LATER + MIN_QUIET_SECS).await, State::Removed);
}

#[tokio::test]
async fn a_clock_set_back_does_not_shorten_the_wait() {
    let lab = Lab::new().await;
    lab.state(Action::Apply, T0).await;
    assert_eq!(
        lab.state(Action::Apply, T0 - 10 * MIN_QUIET_SECS).await,
        State::Waiting { secs: MIN_QUIET_SECS }
    );
}

#[tokio::test]
async fn a_slow_fork_that_ends_is_a_repo_like_any_other() {
    let lab = Lab::new().await;
    lab.state(Action::Apply, T0).await;
    for (key, body) in &lab.missing {
        let _ = lab.ctx.backend.put_cas(key, body.clone(), None).await.unwrap();
    }
    let whole = lab.left().await;

    assert!(lab.sweep(Action::Apply, LATER).await.is_empty());
    assert_eq!(lab.left().await, whole);
    assert_eq!(lab.keys(NOTES).await, Vec::<String>::new(), "its note stayed");
}

/// Its packs may be all that is left of someone's work.
#[tokio::test]
async fn a_repo_that_lost_its_refs_is_listed_and_never_deleted() {
    for tail in [
        ".conf/config.json",
        "merges/1.json",
        "webhooks/w1.json",
        "publish/m1/3/refs.json",
        "a-store-added-later/1.json",
    ] {
        let lab = Lab::new().await;
        lab.put(tail).await;
        let left = lab.left().await;
        for now in [T0, LATER] {
            assert_eq!(lab.state(Action::Apply, now).await, State::WasARepo, "{tail}");
        }
        assert_eq!(lab.left().await, left, "{tail}");
    }
}

/// A repo that lost both its `refs.json` and its config looks like a fork that
/// an old version was killed making, and these may be all that is left of it.
#[tokio::test]
async fn what_holds_issues_boards_milestones_or_trash_is_listed_and_never_deleted() {
    for tail in [
        "release-trash/v1.json",
        "issues/1.json",
        "issue-index/1.json",
        "issue-links/related/1-2.json",
        "issue-links/merge/1-2.json",
        "issue-questions/1-2-3.json",
        "issue-time/1-2-3.json",
        "board/columns.json",
        "milestones/1.json",
    ] {
        let lab = Lab::new().await;
        lab.put(tail).await;
        let left = lab.left().await;
        for now in [T0, LATER] {
            assert_eq!(lab.state(Action::Report, now).await, State::HoldsData, "{tail}");
            assert_eq!(lab.state(Action::Apply, now).await, State::HoldsData, "{tail}");
        }
        assert_eq!(lab.left().await, left, "{tail}");
    }
}

#[tokio::test]
async fn data_that_shows_up_after_it_was_noted_keeps_it() {
    let lab = Lab::new().await;
    lab.state(Action::Apply, T0).await;
    lab.put("issues/1.json").await;
    let left = lab.left().await;

    assert_eq!(lab.state(Action::Apply, LATER).await, State::HoldsData);
    assert_eq!(lab.left().await, left);
    assert_eq!(lab.keys(NOTES).await, Vec::<String>::new(), "its note stayed");
}

#[tokio::test]
async fn a_dead_fork_with_releases_is_deleted_too() {
    let lab = Lab::new().await;
    lab.put("releases/v1/meta.json").await;
    lab.state(Action::Apply, T0).await;
    assert_eq!(lab.state(Action::Apply, LATER).await, State::Removed);
    assert_eq!(lab.left().await, Vec::<String>::new());
}

/// Before `repos/<uid>/`, the owner's name was where the uid is now.
#[tokio::test]
async fn a_prefix_not_named_like_a_uid_is_not_looked_at() {
    let lab = Lab::new().await;
    let foreign = [
        "repos/alice/proj/refs.json",
        "repos/alice/proj/objects/pack/pack-1.pack",
    ];
    for key in foreign {
        let _ = lab.ctx.backend.put_cas(key, b"data".to_vec(), None).await.unwrap();
    }
    lab.state(Action::Apply, T0).await;
    assert_eq!(lab.state(Action::Apply, LATER).await, State::Removed);
    let mut kept = lab.keys("repos/alice/").await;
    kept.sort();
    assert_eq!(
        kept,
        [
            "repos/alice/proj/objects/pack/pack-1.pack",
            "repos/alice/proj/refs.json"
        ]
    );
}

/// A replica holds on purpose what its source no longer has.
#[tokio::test]
async fn nothing_is_deleted_from_a_replica() {
    let lab = Lab::new().await;
    lab.state(Action::Apply, T0).await;
    let mark = lab.ctx.backend.put_cas(replica_mark::KEY, b"mark".to_vec(), None);
    let _ = mark.await.unwrap();
    let left = lab.left().await;

    assert_eq!(lab.state(Action::Report, LATER).await, State::Removable);
    let refused = sweep(&lab.ctx.backend, &lab.ctx.cipher, Action::Apply, LATER).await;
    assert!(refused.unwrap_err().to_string().contains(replica_mark::KEY));
    assert_eq!(lab.left().await, left);
}

/// The cache still says that there is no mark.
#[tokio::test]
async fn nothing_is_deleted_from_a_bucket_just_marked_as_a_replica() {
    let lab = Lab::new().await;
    lab.state(Action::Apply, T0).await;
    let left = lab.left().await;
    let server: Arc<dyn Backend> = Arc::new(s3db::CachedBackend::new(
        Arc::clone(&lab.ctx.backend),
        s3db::CacheConfig::default(),
    ));
    assert_eq!(server.get(replica_mark::KEY).await.unwrap().1, None);
    let mark = lab.ctx.backend.put_cas(replica_mark::KEY, b"mark".to_vec(), None);
    let _ = mark.await.unwrap();

    let refused = sweep(&server, &lab.ctx.cipher, Action::Apply, LATER).await;

    assert!(refused.unwrap_err().to_string().contains(replica_mark::KEY));
    assert_eq!(lab.left().await, left);
}

/// The real backend, where `late` is written when the objects of its repo are
/// listed on their own: after the scan of the bucket, before the delete.
#[derive(Debug)]
struct Late {
    inner: Arc<dyn Backend>,
    prefix: String,
    late: String,
}

#[async_trait::async_trait]
impl Backend for Late {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.inner.get(key).await
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        self.inner.put_cas(key, body, expected_etag).await
    }

    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }

    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        self.inner.delete_cas(key, expected_etag).await
    }

    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete_many(keys).await
    }

    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }

    async fn list_page(&self, prefix: &str, after: Option<&str>, limit: usize) -> anyhow::Result<s3db::ListPage> {
        let page = self.inner.list_page(prefix, after, limit).await?;
        if prefix == self.prefix {
            // After the listing, which then can't show it.
            let _ = self.inner.put_cas(&self.late, b"late".to_vec(), None).await?;
        }
        Ok(page)
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }

    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.inner.put_stream(key, source).await
    }

    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[tokio::test]
async fn a_repo_that_comes_to_exist_during_the_sweep_is_left_whole() {
    for tail in [".conf/config.json", "refs.json"] {
        let lab = Lab::new().await;
        lab.state(Action::Apply, T0).await;
        let left = lab.left().await;
        let prefix = format!("repos/{}/", lab.dead.uid);
        let racing: Arc<dyn Backend> = Arc::new(Late {
            inner: Arc::clone(&lab.ctx.backend),
            late: format!("{prefix}{tail}"),
            prefix,
        });

        let found = sweep(&racing, &lab.ctx.cipher, Action::Apply, LATER).await.unwrap();
        assert_eq!(found[0].state, State::Changed, "{tail}");
        let after = lab.left().await;
        assert!(left.iter().all(|key| after.contains(key)), "{tail}: {after:?}");
    }
}

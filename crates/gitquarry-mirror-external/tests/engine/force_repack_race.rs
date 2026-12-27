//! A forced sync and a repack of the same repo by another process: the
//! overwritten commit must stay restorable, also when the repack runs while
//! the force uploads that commit's pack, or when the bucket's or the
//! forge's answer to the force is lost, or the bucket gets the force later from
//! s3db's spool. And a purge of the repo meanwhile, which
//! the force must leave nothing behind of. A backend or a hook of the forge
//! brings each case about on demand, not by timing.

use gitquarry_core::app::{AppContext, Locks, ResolvedRepo};
use gitquarry_core::domain::repo::purge;
use gitquarry_core::git as core_git;
use gitquarry_core::maintenance::repack::{KeptObject, RepackOutcome, repack_repo};
use gitquarry_core::storage::remote::MANIFEST_SUFFIX;
use gitquarry_core::storage::settings::put_repo_config;
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_mirror_external::access::ExternalMirror;
use gitquarry_mirror_external::divergence::{DiffLimits, Pins, Side};
use gitquarry_mirror_external::domain;
use gitquarry_mirror_external::force::{
    ForceConfirmation, ForceDirection, ForceRequest, ForceRestoreRequest, ForcedOverwrite, apply_force,
    restore_overwritten, restore_points,
};
use gitquarry_test_support::{Work, ctx, git};
use s3db::SpooledBackend;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

const MAIN: &str = "refs/heads/main";
const TOPIC: &str = "refs/heads/topic";

/// Kills the forge's `receive-pack` once it has moved the ref and before it
/// says so.
pub(crate) const DIES_BEFORE_ANSWERING: &str = "#!/bin/sh\nif [ \"$1\" = committed ]; then kill -9 $PPID; fi\n";

/// The same, and the forge then answers nothing at all: without its `HEAD` the
/// directory is no repository.
pub(crate) const GOES_AWAY_BEFORE_ANSWERING: &str =
    "#!/bin/sh\nif [ \"$1\" = committed ]; then mv HEAD HEAD.away && kill -9 $PPID; fi\n";

/// What happens once, to the first operation it applies to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Twist {
    /// A pack upload waits: `reached` is notified, then `resume` lets it go on.
    PauseBeforeThePack,
    PauseAfterTheIndex,
    /// The same for a batch of deletes: a purge has claimed the repo and listed
    /// what it deletes.
    PauseBeforeDeleting,
    /// A `refs.json` write lands but answers `Conflict`, as one does when the
    /// S3 client resends a request whose response was lost.
    LandsAsConflict,
    /// A `refs.json` write lands, and then reports a failure.
    LandsThenFails,
    /// A `refs.json` write fails without landing.
    Fails,
    /// The same for every one of them, until [`Twisted::heal`].
    KeepsFailing,
}

/// The real backend with a [`Twist`].
#[derive(Debug)]
pub(crate) struct Twisted {
    inner: Arc<dyn Backend>,
    twist: Twist,
    done: AtomicBool,
    reached: Notify,
    resume: Notify,
}

impl Twisted {
    pub(crate) fn new(inner: Arc<dyn Backend>, twist: Twist) -> Arc<Self> {
        Arc::new(Self {
            inner,
            twist,
            done: AtomicBool::new(false),
            reached: Notify::new(),
            resume: Notify::new(),
        })
    }

    /// Ends [`Twist::KeepsFailing`].
    pub(crate) fn heal(&self) {
        self.done.store(true, Ordering::SeqCst);
    }

    /// Whether `twist` is to happen now: it is this backend's, for the first time.
    fn springs(&self, twist: Twist) -> bool {
        self.twist == twist && !self.done.swap(true, Ordering::SeqCst)
    }

    async fn pause(&self) {
        self.reached.notify_one();
        self.resume.notified().await;
    }
}

#[async_trait::async_trait]
impl Backend for Twisted {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.inner.get(key).await
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        if key.ends_with(MANIFEST_SUFFIX)
            && (self.springs(Twist::Fails) || (self.twist == Twist::KeepsFailing && !self.done.load(Ordering::SeqCst)))
        {
            anyhow::bail!("the write of {key} was not taken");
        }
        let answer = self.inner.put_cas(key, body, expected_etag).await?;
        if !key.ends_with(MANIFEST_SUFFIX) {
            return Ok(answer);
        }
        if self.springs(Twist::LandsAsConflict) {
            assert_eq!(answer, Cas::Ok);
            return Ok(Cas::Conflict);
        }
        if self.springs(Twist::LandsThenFails) {
            assert_eq!(answer, Cas::Ok);
            anyhow::bail!("no answer to the write of {key}");
        }
        Ok(answer)
    }

    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }

    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        self.inner.delete_cas(key, expected_etag).await
    }

    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        if self.springs(Twist::PauseBeforeDeleting) {
            self.pause().await;
        }
        self.inner.delete_many(keys).await
    }

    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }

    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        if key.ends_with(".pack") && self.springs(Twist::PauseBeforeThePack) {
            self.pause().await;
        }
        self.inner.put_stream(key, source).await?;
        if key.ends_with(".idx") && self.springs(Twist::PauseAfterTheIndex) {
            self.pause().await;
        }
        Ok(())
    }

    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// A repo whose `main` is `base` plus a local commit and whose `topic` is
/// `base` plus the forge's first commit, and a forge whose `main` is one
/// commit past that: `remote`, which only the forge has.
struct Fixture {
    root: tempfile::TempDir,
    ctx: AppContext,
    repo: ResolvedRepo,
    mirror: ExternalMirror,
    target: PathBuf,
    local: String,
    remote: String,
}

impl Fixture {
    async fn new() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let ctx = ctx(&root.path().join("instance"));
        let repo = gitquarry_test_support::repo(&ctx, "alice/forced").await;
        let work = Work::new().await;
        work.commit(&[("f.txt", "base\n")], "base").await;
        let target = root.path().join("target.git");
        let source = work.path().to_string_lossy().to_string();
        git(root.path(), &["clone", "-q", "--bare", &source, "target.git"]).await;

        git(work.path(), &["checkout", "-q", "-b", "topic"]).await;
        work.commit(&[("r.txt", "1\n")], "remote 1").await;
        git(work.path(), &["checkout", "-q", "main"]).await;
        let local = work.commit(&[("f.txt", "local\n")], "local").await;
        work.push(&repo, MAIN).await;

        git(work.path(), &["checkout", "-q", "--detach", "topic"]).await;
        let remote = work.commit(&[("r.txt", "2\n")], "remote 2").await;
        let to = target.to_string_lossy().to_string();
        git(work.path(), &["push", "-q", "-f", &to, "HEAD:refs/heads/main"]).await;

        // A repack leaves a repo of one pack alone.
        let packs = tempfile::tempdir().unwrap();
        let spare = Work::new().await;
        spare.commit(&[("spare.txt", "1\n")], "spare").await;
        let pack = core_git::pack_all_objects(
            &spare.git_dir(),
            packs.path(),
            core_git::PeerFetchLimits::default().max_memory_bytes,
        )
        .await
        .unwrap()
        .unwrap();
        repo.remote
            .upload_pack(&pack.base_name, &pack.pack_path, &pack.idx_path)
            .await
            .unwrap();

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
        let mirror = ExternalMirror {
            remote_url: "https://example.invalid/acme/target.git".to_string(),
            token: gitquarry_mirror_external::publish::MirrorToken::new("test-token-834".to_string()),
            enabled: true,
            label: "target".to_string(),
            ..Default::default()
        };
        let stored = domain::create(&ctx, &repo.uid, mirror).await.unwrap();
        // The form only takes http(s) URLs; every call below gets the mirror
        // as stored but pointed at the local bare repo.
        let mirror = ExternalMirror {
            remote_url: to,
            ..stored
        };
        Fixture {
            root,
            ctx,
            repo,
            mirror,
            target,
            local,
            remote,
        }
    }

    fn twisted(&self, twist: Twist) -> Arc<Twisted> {
        Twisted::new(Arc::clone(&self.ctx.backend), twist)
    }

    /// `backend` behind a spool, as a remote driver has it: a write that failed
    /// is sent again by `recover_pending`.
    fn spooled(&self, backend: &Arc<Twisted>) -> Arc<SpooledBackend> {
        let backend = Arc::clone(backend) as Arc<dyn Backend>;
        Arc::new(SpooledBackend::new(backend, self.root.path().join("spool")))
    }

    /// Forces `main` from another process, which sees the bucket through
    /// `backend`.
    async fn force(&self, backend: Arc<dyn Backend>, direction: ForceDirection) -> anyhow::Result<ForcedOverwrite> {
        let forcing = AppContext {
            backend,
            ..ctx(&self.root.path().join("forcing"))
        };
        let resolved = ResolvedRepo {
            uid: self.repo.uid.clone(),
            remote: forcing.remote_for_uid(&self.repo.uid),
        };
        let name = MAIN.parse().unwrap();
        let request = ForceRequest {
            ref_name: &name,
            direction,
            pins: Some(Pins {
                local: &self.local,
                remote: &self.remote,
            }),
            limits: DiffLimits::default(),
        };
        let confirmation = ForceConfirmation {
            typed_ref_name: MAIN,
            confirm_head: true,
        };
        apply_force(&forcing, &resolved, &self.mirror, &request, confirmation, "alice").await
    }

    /// Overwrites the forge's `main`, and runs `meanwhile` while the upload of
    /// its history waits at `pause`.
    async fn force_the_forge(&self, pause: Twist, meanwhile: impl Future<Output = ()>) {
        let backend = self.twisted(pause);
        let (forced, ()) = tokio::join!(self.force(backend.clone(), ForceDirection::LocalWins), async {
            backend.reached.notified().await;
            meanwhile.await;
            backend.resume.notify_one();
        });
        forced.unwrap();
        assert_eq!(self.remote_main().await, self.local);
    }

    /// Purges the repo from another process, which sees the bucket through
    /// `backend`.
    async fn purge(&self, backend: Arc<dyn Backend>) {
        let purging = AppContext {
            backend,
            ..ctx(&self.root.path().join("purging"))
        };
        let resolved = ResolvedRepo {
            uid: self.repo.uid.clone(),
            remote: purging.remote_for_uid(&self.repo.uid),
        };
        let (mut config, etag) = resolved.remote.get_repo_config().await.unwrap();
        config.deleted_at = Some(1);
        let (backend, uid) = (purging.backend(), resolved.uid.as_str());
        let deleted = put_repo_config(backend.as_ref(), uid, &config, etag.as_deref(), &purging.cipher).await;
        assert_eq!(deleted.unwrap(), Cas::Ok);
        purge(&purging, &resolved, "alice/forced").await.unwrap();
    }

    /// Whatever the bucket still holds of the repo.
    async fn left_in_the_bucket(&self) -> Vec<(String, u64)> {
        let prefix = format!("repos/{}/", self.repo.uid);
        self.ctx.backend.list_prefix(&prefix).await.unwrap()
    }

    /// Makes `script` the forge's `reference-transaction` hook.
    fn hook_the_forge(&self, script: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let hook = self.target.join("hooks").join("reference-transaction");
        std::fs::write(&hook, script).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        hook
    }

    async fn local_main(&self) -> String {
        self.repo.remote.get_manifest().await.unwrap().0.refs[MAIN].clone()
    }

    async fn remote_main(&self) -> String {
        git(&self.target, &["rev-parse", MAIN]).await
    }

    /// Repacks as `gitquarry repack` does beside a running server: under
    /// locks of its own, keeping what the records of forces name.
    async fn repack(&self) {
        let outcome = repack_repo(
            &self.ctx.backend,
            &self.ctx.cipher,
            &self.repo.uid,
            core_git::DEFAULT_MAX_PACK_SIZE_BYTES,
            &Locks::default(),
            async |backend, cipher, uid| {
                let points = restore_points(backend, cipher, uid).await?;
                Ok(points
                    .into_iter()
                    .map(|point| KeptObject {
                        sha: point.record.overwritten_sha,
                        reason: "forced".to_string(),
                    })
                    .collect())
            },
        )
        .await
        .unwrap();
        assert!(matches!(outcome, RepackOutcome::Repacked { .. }), "{outcome:?}");
    }

    async fn delete_topic(&self) {
        let (mut manifest, etag) = self.repo.remote.get_manifest().await.unwrap();
        manifest.refs.remove(TOPIC).expect("topic is there");
        let deleted = self.repo.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
        assert_eq!(deleted, Cas::Ok);
    }

    /// Restores the commit overwritten on `side` from what the bucket holds:
    /// this instance has no mirror of the repo yet.
    async fn assert_restorable(&self, side: Side) {
        let overwritten_sha = match side {
            Side::Local => &self.local,
            Side::Remote => &self.remote,
        };
        let request = ForceRestoreRequest {
            side,
            ref_name: MAIN,
            overwritten_sha,
        };
        restore_overwritten(&self.ctx, &self.repo, &self.mirror, request, "alice")
            .await
            .unwrap();
        let restored = match side {
            Side::Local => self.local_main().await,
            Side::Remote => self.remote_main().await,
        };
        assert_eq!(restored, *overwritten_sha);
    }
}

#[tokio::test]
async fn a_repack_that_lists_the_overwritten_history_keeps_it() {
    let f = Fixture::new().await;

    f.force_the_forge(Twist::PauseAfterTheIndex, f.repack()).await;

    f.assert_restorable(Side::Remote).await;
}

/// The pack leaves out the forge's first commit because `topic` reaches it,
/// and `topic` and its objects are gone before that pack is in the bucket.
#[tokio::test]
async fn a_repack_that_drops_what_the_overwritten_history_builds_on_loses_nothing() {
    let f = Fixture::new().await;

    f.force_the_forge(Twist::PauseBeforeThePack, async {
        f.delete_topic().await;
        f.repack().await;
    })
    .await;

    f.assert_restorable(Side::Remote).await;
}

#[tokio::test]
async fn a_force_here_whose_answer_was_lost_keeps_the_overwritten_history() {
    for twist in [Twist::LandsAsConflict, Twist::LandsThenFails] {
        let f = Fixture::new().await;
        let backend = f.twisted(twist);

        let record = f.force(backend.clone(), ForceDirection::RemoteWins).await.unwrap();

        assert!(backend.done.load(Ordering::SeqCst), "{twist:?}");
        assert_eq!(record.overwritten_sha, f.local);
        assert_eq!(f.local_main().await, f.remote);
        f.repack().await;
        f.assert_restorable(Side::Local).await;
    }
}

/// The spool must not deliver later a force that was given up as failed, whose
/// record is gone.
#[tokio::test]
async fn a_force_here_that_failed_never_lands_later() {
    let f = Fixture::new().await;
    let backend = f.twisted(Twist::Fails);
    let spool = f.spooled(&backend);

    f.force(spool.clone(), ForceDirection::RemoteWins).await.unwrap_err();

    assert!(backend.done.load(Ordering::SeqCst));
    let points = restore_points(f.ctx.backend.as_ref(), &f.ctx.cipher, &f.repo.uid)
        .await
        .unwrap();
    assert!(points.is_empty(), "{points:?}");
    let report = spool.recover_pending().await.unwrap();
    assert_eq!((report.resolved, report.still_pending), (1, 0));
    assert_eq!(f.local_main().await, f.local);
}

#[tokio::test]
async fn a_force_here_that_may_land_later_keeps_the_overwritten_history() {
    let f = Fixture::new().await;
    let backend = f.twisted(Twist::KeepsFailing);
    let spool = f.spooled(&backend);

    f.force(spool.clone(), ForceDirection::RemoteWins).await.unwrap_err();

    backend.heal();
    let report = spool.recover_pending().await.unwrap();
    assert_eq!(report.still_pending, 0);
    f.repack().await;
    f.assert_restorable(Side::Local).await;
}

#[tokio::test]
async fn a_force_on_the_forge_whose_answer_was_lost_keeps_the_overwritten_history() {
    let f = Fixture::new().await;
    let hook = f.hook_the_forge(DIES_BEFORE_ANSWERING);

    let record = f
        .force(Arc::clone(&f.ctx.backend), ForceDirection::LocalWins)
        .await
        .unwrap();

    std::fs::remove_file(hook).unwrap();
    assert_eq!(record.overwritten_sha, f.remote);
    assert_eq!(f.remote_main().await, f.local);
    f.repack().await;
    f.assert_restorable(Side::Remote).await;
}

#[tokio::test]
async fn a_force_on_a_forge_that_goes_away_keeps_the_overwritten_history() {
    let f = Fixture::new().await;
    let hook = f.hook_the_forge(GOES_AWAY_BEFORE_ANSWERING);

    f.force(Arc::clone(&f.ctx.backend), ForceDirection::LocalWins)
        .await
        .unwrap_err();

    std::fs::remove_file(hook).unwrap();
    std::fs::rename(f.target.join("HEAD.away"), f.target.join("HEAD")).unwrap();
    assert_eq!(f.remote_main().await, f.local);
    f.repack().await;
    f.assert_restorable(Side::Remote).await;
}

/// A force the forge refused leaves no record of an overwrite.
#[tokio::test]
async fn a_force_the_forge_refuses_leaves_no_record() {
    let f = Fixture::new().await;
    f.hook_the_forge("#!/bin/sh\n[ \"$1\" != prepared ]\n");

    f.force(Arc::clone(&f.ctx.backend), ForceDirection::LocalWins)
        .await
        .unwrap_err();

    assert_eq!(f.remote_main().await, f.remote);
    let points = restore_points(f.ctx.backend.as_ref(), &f.ctx.cipher, &f.repo.uid)
        .await
        .unwrap();
    assert!(points.is_empty(), "{points:?}");
}

#[tokio::test]
async fn a_force_across_a_purge_leaves_nothing_of_the_repo() {
    for direction in [ForceDirection::LocalWins, ForceDirection::RemoteWins] {
        let f = Fixture::new().await;
        let forcing = f.twisted(Twist::PauseBeforeThePack);

        let (forced, ()) = tokio::join!(f.force(forcing.clone(), direction), async {
            forcing.reached.notified().await;
            f.purge(Arc::clone(&f.ctx.backend)).await;
            forcing.resume.notify_one();
        });

        let left = f.left_in_the_bucket().await;
        assert_eq!(left, [], "{direction:?}: {forced:?}");
        forced.unwrap_err();
        assert_eq!(f.remote_main().await, f.remote, "{direction:?}");
    }
}

/// The purge deletes what it listed, which was before the force uploaded its
/// pack.
#[tokio::test]
async fn a_force_while_a_purge_deletes_leaves_nothing_of_the_repo() {
    for direction in [ForceDirection::LocalWins, ForceDirection::RemoteWins] {
        let f = Fixture::new().await;
        let forcing = f.twisted(Twist::PauseBeforeThePack);
        let purging = f.twisted(Twist::PauseBeforeDeleting);

        let (forced, ()) = tokio::join!(
            async {
                let forced = f.force(forcing.clone(), direction).await;
                purging.resume.notify_one();
                forced
            },
            async {
                forcing.reached.notified().await;
                tokio::join!(f.purge(purging.clone()), async {
                    purging.reached.notified().await;
                    forcing.resume.notify_one();
                });
            }
        );

        let left = f.left_in_the_bucket().await;
        assert_eq!(left, [], "{direction:?}: {forced:?}");
        forced.unwrap_err();
        assert_eq!(f.remote_main().await, f.remote, "{direction:?}");
    }
}

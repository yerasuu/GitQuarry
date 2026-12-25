//! A merge, a pushed commit and a new tag whose `refs.json` write loses its
//! compare-and-swap: what the winner wrote must survive the retry. And any of
//! them against a repack, which must never delete a pack they still need, and
//! against a purge of the repo, after which nothing of theirs may stay. The race
//! is run on demand by a backend, inside the loser's window, not by timing.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::app::{AppContext, Locks, ResolvedRepo};
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::domain::merge_request::{
    self, MergeOutcome, NewMergeRequest, Rejection, RejectionKind, create, merge, merge_and_delete_source,
};
use gitquarry_core::domain::repo;
use gitquarry_core::maintenance::repack::{RepackOutcome, repack_repo};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::merge_requests::{MergeStrategy, MrStatus};
use gitquarry_core::storage::remote::{MANIFEST_SUFFIX, Manifest, Remote};
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_core::{git as core_git, mirror};
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Work, account, cipher, git, send};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::sync::Notify;

const NAME: &str = "alice/proj";
const MAIN: &str = "refs/heads/main";
const FEATURE: &str = "refs/heads/feature";
const OTHER: &str = "refs/heads/other";
const OLD_TAG: &str = "refs/tags/old";

enum Race {
    /// Another writer's change lands just before the armed write.
    Before(Box<dyn FnOnce(&mut Manifest) + Send>),
    /// The armed write lands but answers `Conflict`, as one does when the S3
    /// client resends a request whose response was lost.
    LandsAsConflict,
    /// The armed write lands, and then reports a failure.
    LandsThenFails,
    /// The armed write waits: whoever makes it has its pack in the bucket
    /// and its refs not yet.
    Held { reached: Arc<Notify>, go: Arc<Notify> },
    /// The armed write never reaches the bucket.
    Fails,
    /// The repo is purged just before the armed write.
    Purged,
    /// The repo is purged just before the next pack is uploaded.
    PurgedBeforeUpload,
    /// The next upload of a pack waits, and the manifest write that follows it
    /// loses `then`.
    HeldUpload {
        reached: Arc<Notify>,
        go: Arc<Notify>,
        then: Option<Box<Race>>,
    },
    /// The next batch of deletes waits: a purge has claimed the repo and listed
    /// what it deletes.
    HeldDeletes { reached: Arc<Notify>, go: Arc<Notify> },
    /// The armed write goes through, and the one after it loses this race.
    Next(Box<Race>),
}

/// The real backend, except that the first `refs.json` write after
/// [`Self::arm`] loses the given race.
struct Racing {
    inner: Arc<dyn Backend>,
    armed: Mutex<Option<Race>>,
}

impl std::fmt::Debug for Racing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Racing").field("inner", &self.inner).finish()
    }
}

impl Racing {
    fn arm(&self, race: Race) {
        *self.armed.lock().unwrap() = Some(race);
    }

    fn arm_change(&self, change: impl FnOnce(&mut Manifest) + Send + 'static) {
        self.arm(Race::Before(Box::new(change)));
    }

    fn fired(&self) -> bool {
        self.armed.lock().unwrap().is_none()
    }
}

#[async_trait::async_trait]
impl Backend for Racing {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.inner.get(key).await
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        let Some(prefix) = key.strip_suffix(MANIFEST_SUFFIX) else {
            return self.inner.put_cas(key, body, expected_etag).await;
        };
        let race = self.armed.lock().unwrap().take();
        match race {
            None => self.inner.put_cas(key, body, expected_etag).await,
            Some(Race::Before(change)) => {
                let winner = Remote::new(self.inner.clone(), prefix.trim_end_matches('/').to_string(), cipher());
                let (mut manifest, etag) = winner.get_manifest().await?;
                change(&mut manifest);
                assert_eq!(winner.put_manifest(&manifest, etag.as_deref()).await?, Cas::Ok);
                self.inner.put_cas(key, body, expected_etag).await
            }
            Some(Race::LandsAsConflict) => {
                assert_eq!(self.inner.put_cas(key, body, expected_etag).await?, Cas::Ok);
                Ok(Cas::Conflict)
            }
            Some(Race::LandsThenFails) => {
                assert_eq!(self.inner.put_cas(key, body, expected_etag).await?, Cas::Ok);
                anyhow::bail!("no answer to the write of {key}")
            }
            Some(Race::Held { reached, go }) => {
                reached.notify_one();
                go.notified().await;
                self.inner.put_cas(key, body, expected_etag).await
            }
            Some(Race::Purged) => {
                let purged = Remote::new(self.inner.clone(), prefix.trim_end_matches('/').to_string(), cipher());
                purged.delete_all().await?;
                self.inner.put_cas(key, body, expected_etag).await
            }
            // Another call runs these.
            Some(race @ (Race::PurgedBeforeUpload | Race::HeldUpload { .. } | Race::HeldDeletes { .. })) => {
                self.arm(race);
                self.inner.put_cas(key, body, expected_etag).await
            }
            Some(Race::Fails) => anyhow::bail!("the bucket is unreachable"),
            Some(Race::Next(race)) => {
                self.arm(*race);
                self.inner.put_cas(key, body, expected_etag).await
            }
        }
    }

    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }

    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        self.inner.delete_cas(key, expected_etag).await
    }

    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        let held = self
            .armed
            .lock()
            .unwrap()
            .take_if(|race| matches!(race, Race::HeldDeletes { .. }));
        if let Some(Race::HeldDeletes { reached, go }) = held {
            reached.notify_one();
            go.notified().await;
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
        let purges = matches!(*self.armed.lock().unwrap(), Some(Race::PurgedBeforeUpload));
        if purges && let Some((prefix, _)) = key.split_once("/objects/pack/") {
            self.armed.lock().unwrap().take();
            let purged = Remote::new(self.inner.clone(), prefix.to_string(), cipher());
            purged.delete_all().await?;
        }
        let held = self
            .armed
            .lock()
            .unwrap()
            .take_if(|race| key.contains("/objects/pack/") && matches!(race, Race::HeldUpload { .. }));
        if let Some(Race::HeldUpload { reached, go, then }) = held {
            *self.armed.lock().unwrap() = then.map(|race| *race);
            reached.notify_one();
            go.notified().await;
        }
        self.inner.put_stream(key, source).await
    }

    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// When a write held by [`Fixture::race_repack`] goes on.
#[derive(Clone, Copy, PartialEq)]
enum Resume {
    BeforeTheDeletes,
    AfterTheRepack,
}

struct Fixture {
    ctx: Arc<AppContext>,
    racing: Arc<Racing>,
    repo: ResolvedRepo,
    base: String,
    feature: String,
    dir: tempfile::TempDir,
}

impl Fixture {
    /// `alice/proj`: `main` (the default branch), `other` and the tag `old`
    /// at one commit, `feature` one commit ahead with a merge request open
    /// into `main`.
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let plain = gitquarry_test_support::ctx(dir.path());
        let racing = Arc::new(Racing {
            inner: plain.backend(),
            armed: Mutex::new(None),
        });
        let ctx = Arc::new(AppContext {
            backend: racing.clone(),
            ..plain
        });
        account(&ctx, "alice", Some("alice@example.com")).await;
        let repo = repo::create(&ctx, NAME, None, None, None, Visibility::Private)
            .await
            .unwrap()
            .unwrap();
        let work = Work::new().await;
        let base = work.commit(&[("README.md", "# proj\n")], "base").await;
        git(work.path(), &["branch", "other"]).await;
        git(work.path(), &["tag", "old"]).await;
        git(work.path(), &["checkout", "-q", "-b", "feature"]).await;
        let feature = work.commit(&[("feature.txt", "1\n")], "feature").await;
        work.push(&repo, MAIN).await;
        let new = NewMergeRequest {
            source_repo: &repo.uid,
            source_branch: "feature",
            target_branch: "main",
            title: "Add feature",
            description: "",
            author: "alice",
        };
        create(&ctx, &repo, new, Locale::En).await.unwrap();
        Fixture {
            ctx,
            racing,
            repo,
            base,
            feature,
            dir,
        }
    }

    async fn manifest(&self) -> Manifest {
        self.repo.remote.get_manifest().await.unwrap().0
    }

    async fn merge(&self, strategy: MergeStrategy) -> anyhow::Result<String> {
        match merge(&self.ctx, &self.repo, 1, "alice", strategy, Locale::En).await? {
            MergeOutcome::Merged(sha) => Ok(sha),
            MergeOutcome::Conflict(paths) => panic!("unexpected merge conflict in {paths:?}"),
        }
    }

    async fn mr_status(&self) -> MrStatus {
        let mr = merge_request::get(&self.ctx, &self.repo, 1).await.unwrap().unwrap();
        mr.status
    }

    /// Repacks as `gitquarry repack` does beside a running server: straight
    /// on the bucket, under locks of its own.
    async fn repack(&self, midway: impl AsyncFn()) -> RepackOutcome {
        repack_repo(
            &self.racing.inner,
            &cipher(),
            &self.repo.uid,
            core_git::DEFAULT_MAX_PACK_SIZE_BYTES,
            &Locks::default(),
            async |_, _, _| {
                midway().await;
                Ok(Vec::new())
            },
        )
        .await
        .unwrap()
    }

    /// Runs `write` against a repack that lists the packs once `write` has
    /// uploaded its own, and lets it write its refs at `resume`.
    async fn race_repack<T>(&self, resume: Resume, write: impl Future<Output = T>) -> T {
        let (reached, go, done) = (Arc::new(Notify::new()), Arc::new(Notify::new()), Notify::new());
        self.racing.arm(Race::Held {
            reached: Arc::clone(&reached),
            go: Arc::clone(&go),
        });
        let write = async {
            let out = write.await;
            done.notify_one();
            out
        };
        let repack = async {
            reached.notified().await;
            let outcome = self
                .repack(async || {
                    if resume == Resume::BeforeTheDeletes {
                        go.notify_one();
                        done.notified().await;
                    }
                })
                .await;
            assert!(matches!(outcome, RepackOutcome::Repacked { .. }), "{outcome:?}");
            go.notify_one();
        };
        tokio::join!(write, repack).0
    }

    /// Runs `write` against a purge by another host that lists the repo right
    /// before `write` uploads its pack, and deletes what it listed once `write`
    /// is done. The manifest write of `write` loses `then`.
    async fn race_purge<T>(&self, then: Option<Race>, write: impl Future<Output = T>) -> T {
        let (reached, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        self.racing.arm(Race::HeldUpload {
            reached: Arc::clone(&reached),
            go: Arc::clone(&go),
            then: then.map(Box::new),
        });
        let (listed, deletes) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let bucket = Arc::new(Racing {
            inner: self.racing.inner.clone(),
            armed: Mutex::new(None),
        });
        let other_host = AppContext {
            backend: bucket.clone(),
            ..gitquarry_test_support::ctx(&self.dir.path().join("purging"))
        };
        let resolved = ResolvedRepo {
            uid: self.repo.uid.clone(),
            remote: other_host.remote_for_uid(&self.repo.uid),
        };
        let write = async {
            let out = write.await;
            deletes.notify_one();
            out
        };
        let purge = async {
            reached.notified().await;
            repo::delete(&other_host, &resolved, NAME).await.unwrap();
            bucket.arm(Race::HeldDeletes {
                reached: Arc::clone(&listed),
                go: Arc::clone(&deletes),
            });
            let (purged, ()) = tokio::join!(repo::purge(&other_host, &resolved, NAME), async {
                listed.notified().await;
                go.notify_one();
            });
            purged.unwrap();
        };
        tokio::join!(write, purge).0
    }

    /// The bucket alone still holds everything its refs reach.
    async fn assert_sound(&self) {
        let remote = Remote::new(self.racing.inner.clone(), format!("repos/{}", self.repo.uid), cipher());
        let copy = tempfile::tempdir().unwrap();
        let format = mirror::stored_object_format(&remote).await.unwrap();
        core_git::init_bare(copy.path(), format).await.unwrap();
        mirror::sync_bare_repo_from_s3(&remote, copy.path())
            .await
            .expect("the bucket lacks an object a ref names");
        let problems = core_git::fsck_connectivity(copy.path(), Duration::from_secs(60))
            .await
            .unwrap();
        assert!(problems.is_empty(), "{problems:?}");
    }

    /// `POST`s `body` to `path` under the repo's API, as its owner.
    async fn post(&self, path: &str, body: serde_json::Value) -> Page {
        let (user, _) = gitquarry_core::auth::access::get_user(self.ctx.backend().as_ref(), &self.ctx.cipher, "alice")
            .await
            .unwrap();
        let grant = ApiGrant {
            scopes: [ApiScope::RepoRead, ApiScope::RepoWrite].into(),
            paths: BTreeMap::new(),
        };
        let repos = BTreeMap::from([(self.repo.uid.clone(), Permission::Owner)]);
        let (_, secret) = pat::create_api(&self.ctx, &user.unwrap().uid, "agent", repos, grant, Lifetime::Default)
            .await
            .unwrap()
            .unwrap();
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let request = Request::builder()
            .method(Method::POST)
            .uri(format!("/_api/v1/repos/{}/{path}", self.repo.uid))
            .header(header::HOST, "gq.example:8080")
            .header(header::AUTHORIZATION, format!("Bearer {secret}"))
            .body(Body::from(body.to_string()))
            .unwrap();
        send(&app, request).await
    }

    async fn commit_to_feature(&self) -> Page {
        let body = json!({
            "branch": "feature",
            "base_sha": self.feature,
            "message": "Change things",
            "changes": [{"op": "put", "path": "new.txt", "content": "new\n"}],
        });
        self.post("commits", body).await
    }
}

/// What a concurrent writer can do to the refs a merge or push doesn't touch.
fn change_everything_else(manifest: &mut Manifest, sha: &str) {
    manifest.refs.insert("refs/heads/pushed".to_string(), sha.to_string());
    manifest.refs.insert("refs/tags/v1".to_string(), sha.to_string());
    manifest.refs.insert(OTHER.to_string(), sha.to_string());
    manifest.refs.remove(OLD_TAG);
    manifest.head = Some(OTHER.to_string());
}

#[tokio::test]
async fn a_merge_that_loses_the_cas_keeps_every_concurrent_ref_change() {
    for strategy in [MergeStrategy::Merge, MergeStrategy::FastForward] {
        let fx = Fixture::new().await;
        let mut expected = fx.manifest().await;
        change_everything_else(&mut expected, &fx.feature);
        let sha = fx.feature.clone();
        fx.racing.arm_change(move |m| change_everything_else(m, &sha));

        let merged = fx.merge(strategy).await.unwrap();

        assert!(fx.racing.fired());
        expected.refs.insert(MAIN.to_string(), merged);
        assert_eq!(fx.manifest().await, expected);
        assert_eq!(fx.mr_status().await, MrStatus::Merged);
    }
}

#[tokio::test]
async fn a_merge_whose_target_moved_meanwhile_reports_the_race_and_writes_nothing() {
    for deleted in [false, true] {
        let fx = Fixture::new().await;
        let moved_to = (!deleted).then(|| fx.feature.clone());
        let mut expected = fx.manifest().await;
        let change = move |m: &mut Manifest| {
            match &moved_to {
                Some(sha) => m.refs.insert(MAIN.to_string(), sha.clone()),
                None => m.refs.remove(MAIN),
            };
        };
        change(&mut expected);
        fx.racing.arm_change(change);

        let err = fx.merge(MergeStrategy::Merge).await.unwrap_err();

        assert!(fx.racing.fired());
        let rejection = err.downcast_ref::<Rejection>().expect("a rejection, not a failure");
        assert_eq!(rejection.kind(), RejectionKind::Raced);
        assert_eq!(fx.manifest().await, expected);
        assert_eq!(fx.mr_status().await, MrStatus::Open);
    }
}

#[tokio::test]
async fn a_merge_whose_write_landed_but_answered_conflict_is_merged() {
    let fx = Fixture::new().await;
    fx.racing.arm(Race::LandsAsConflict);

    let merged = fx.merge(MergeStrategy::Merge).await.unwrap();

    assert!(fx.racing.fired());
    assert_eq!(fx.manifest().await.refs[MAIN], merged);
    assert_eq!(fx.mr_status().await, MrStatus::Merged);
}

#[tokio::test]
async fn a_source_branch_deletion_that_answered_conflict_is_reported_as_deleted() {
    let fx = Fixture::new().await;
    fx.racing.arm(Race::Next(Box::new(Race::LandsAsConflict)));

    let (_, deleted) = merge_and_delete_source(&fx.ctx, &fx.repo, 1, "alice", MergeStrategy::Merge, true, Locale::En)
        .await
        .unwrap();

    assert!(fx.racing.fired());
    assert!(!fx.manifest().await.refs.contains_key(FEATURE));
    assert!(deleted);
}

#[tokio::test]
async fn a_source_branch_that_moved_since_the_merged_commit_is_not_deleted() {
    // Moved before the merge lands, and between the read and the write of the
    // deletion itself.
    for during_the_deletion in [false, true] {
        let fx = Fixture::new().await;
        let pushed = fx.base.clone();
        let push = Race::Before(Box::new(move |m| {
            m.refs.insert(FEATURE.to_string(), pushed);
        }));
        fx.racing.arm(if during_the_deletion {
            Race::Next(Box::new(push))
        } else {
            push
        });

        let (outcome, deleted) =
            merge_and_delete_source(&fx.ctx, &fx.repo, 1, "alice", MergeStrategy::Merge, true, Locale::En)
                .await
                .unwrap();

        assert!(fx.racing.fired());
        let MergeOutcome::Merged(merged) = outcome else {
            panic!("unexpected merge conflict")
        };
        assert!(!deleted, "during the deletion: {during_the_deletion}");
        let refs = fx.manifest().await.refs;
        assert_eq!(refs[MAIN], merged);
        assert_eq!(
            refs.get(FEATURE),
            Some(&fx.base),
            "during the deletion: {during_the_deletion}"
        );
        assert_eq!(fx.mr_status().await, MrStatus::Merged);
    }
}

#[tokio::test]
async fn a_source_branch_still_at_the_merged_commit_is_deleted_despite_other_pushes() {
    let fx = Fixture::new().await;
    let sha = fx.base.clone();
    fx.racing.arm(Race::Next(Box::new(Race::Before(Box::new(move |m| {
        m.refs.insert("refs/heads/pushed".to_string(), sha);
    })))));

    let (_, deleted) = merge_and_delete_source(&fx.ctx, &fx.repo, 1, "alice", MergeStrategy::Merge, true, Locale::En)
        .await
        .unwrap();

    assert!(fx.racing.fired());
    assert!(deleted);
    let refs = fx.manifest().await.refs;
    assert_eq!(refs.get(FEATURE), None);
    assert_eq!(refs.get("refs/heads/pushed"), Some(&fx.base));
}

/// Told that its base is stale, a client fetches and redoes the change, which
/// can't help while the bucket is down.
#[tokio::test]
async fn a_pushed_commit_whose_write_fails_is_a_server_error_and_not_a_lost_race() {
    let fx = Fixture::new().await;
    let before = fx.manifest().await;
    fx.racing.arm(Race::Fails);

    let page = fx.commit_to_feature().await;

    assert!(fx.racing.fired());
    assert_eq!(page.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", page.body);
    assert_eq!(fx.manifest().await, before);
}

#[tokio::test]
async fn a_pushed_commit_that_loses_the_cas_keeps_every_concurrent_ref_change() {
    let fx = Fixture::new().await;
    let mut expected = fx.manifest().await;
    change_everything_else(&mut expected, &fx.base);
    let sha = fx.base.clone();
    fx.racing.arm_change(move |m| change_everything_else(m, &sha));

    let page = fx.commit_to_feature().await;

    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert!(fx.racing.fired());
    let after = fx.manifest().await;
    assert_ne!(after.refs[FEATURE], fx.feature);
    expected.refs.insert(FEATURE.to_string(), after.refs[FEATURE].clone());
    assert_eq!(after, expected);
}

#[tokio::test]
async fn a_pushed_commit_survives_a_repack_that_saw_its_pack_but_not_its_ref() {
    for resume in [Resume::BeforeTheDeletes, Resume::AfterTheRepack] {
        let fx = Fixture::new().await;

        let page = fx.race_repack(resume, fx.commit_to_feature()).await;

        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
        assert_ne!(fx.manifest().await.refs[FEATURE], fx.feature);
        fx.assert_sound().await;
    }
}

#[tokio::test]
async fn a_merge_survives_a_repack_that_saw_its_pack_but_not_its_ref() {
    for resume in [Resume::BeforeTheDeletes, Resume::AfterTheRepack] {
        let fx = Fixture::new().await;

        let merged = fx.race_repack(resume, fx.merge(MergeStrategy::Merge)).await.unwrap();

        assert_eq!(fx.manifest().await.refs[MAIN], merged);
        fx.assert_sound().await;
    }
}

#[tokio::test]
async fn a_pushed_commit_whose_write_landed_unanswered_is_accepted() {
    for race in [Race::LandsAsConflict, Race::LandsThenFails] {
        let fx = Fixture::new().await;
        fx.racing.arm(race);

        let page = fx.commit_to_feature().await;

        assert!(fx.racing.fired());
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
        assert_ne!(fx.manifest().await.refs[FEATURE], fx.feature);
        fx.assert_sound().await;
    }
}

#[tokio::test]
async fn a_release_whose_tag_landed_but_answered_conflict_is_created() {
    let fx = Fixture::new().await;
    fx.racing.arm(Race::LandsAsConflict);

    let page = fx.post("releases", json!({"tag": "v1", "target": "feature"})).await;

    assert!(fx.racing.fired());
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert_eq!(fx.manifest().await.refs["refs/tags/v1"], fx.feature);
    let (_release, etag) = fx.repo.remote.get_release("v1").await.unwrap();
    assert!(etag.is_some(), "the tag has no release");
}

/// The branch the tag is made from is deleted, and a repack drops its
/// commits, between the tag's read of the refs and its write.
#[tokio::test]
async fn a_tag_survives_the_loss_of_its_source_branch_and_a_repack() {
    let fx = Fixture::new().await;
    // A second pack, without which there is nothing to repack, and a commit
    // no other ref reaches.
    let page = fx.commit_to_feature().await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let tagged = fx.manifest().await.refs[FEATURE].clone();
    let (reached, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    fx.racing.arm(Race::Held {
        reached: Arc::clone(&reached),
        go: Arc::clone(&go),
    });

    let (page, ()) = tokio::join!(fx.post("releases", json!({"tag": "v1", "target": "feature"})), async {
        reached.notified().await;
        let other_host = Remote::new(fx.racing.inner.clone(), format!("repos/{}", fx.repo.uid), cipher());
        let (mut manifest, etag) = other_host.get_manifest().await.unwrap();
        manifest.refs.remove(FEATURE);
        let deleted = other_host.put_manifest(&manifest, etag.as_deref()).await.unwrap();
        assert_eq!(deleted, Cas::Ok);
        let outcome = fx.repack(async || {}).await;
        assert!(matches!(outcome, RepackOutcome::Repacked { .. }), "{outcome:?}");
        go.notify_one();
    });

    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert_eq!(fx.manifest().await.refs["refs/tags/v1"], tagged);
    fx.assert_sound().await;
}

/// A push whose `refs.json` write failed stays in the spool, and the server
/// replays it at its next start: after an offline repack dropped its objects,
/// the replay must not land.
#[tokio::test]
async fn a_spooled_manifest_write_does_not_outlive_a_repack() {
    let fx = Fixture::new().await;
    let work = Work::new().await;
    let sha = work.commit(&[("spooled.txt", "1\n")], "spooled").await;
    let packs = tempfile::tempdir().unwrap();
    let pack = core_git::pack_all_objects(
        &work.git_dir(),
        packs.path(),
        core_git::PeerFetchLimits::default().max_memory_bytes,
    )
    .await
    .unwrap()
    .unwrap();
    let spool = tempfile::tempdir().unwrap();
    {
        let spooled = Arc::new(s3db::SpooledBackend::new(fx.racing.clone(), spool.path()));
        let remote = Remote::new(spooled, format!("repos/{}", fx.repo.uid), cipher());
        let (mut manifest, etag) = remote.get_manifest().await.unwrap();
        manifest.refs.insert("refs/heads/spooled".to_string(), sha);
        remote
            .upload_pack(&pack.base_name, &pack.pack_path, &pack.idx_path)
            .await
            .unwrap();
        fx.racing.arm(Race::Fails);
        assert!(remote.put_manifest(&manifest, etag.as_deref()).await.is_err());
    }
    let before = fx.manifest().await;
    fx.repack(async || {}).await;

    // Past the minimum age s3db adopts another process's spool file at.
    for file in std::fs::read_dir(spool.path()).unwrap() {
        let file = std::fs::File::options().write(true).open(file.unwrap().path()).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(600)).unwrap();
    }
    let started = s3db::SpooledBackend::new(fx.racing.inner.clone(), spool.path());
    let report = started.recover_pending().await.unwrap();

    assert_eq!((report.resolved, report.still_pending), (1, 0));
    assert_eq!(fx.manifest().await, before);
    fx.assert_sound().await;
}

/// What the bucket holds under the repo's prefix.
async fn left_of(fx: &Fixture) -> Vec<String> {
    let prefix = format!("repos/{}/", fx.repo.uid);
    let left = fx.racing.inner.list_prefix(&prefix).await.unwrap();
    left.into_iter().map(|(key, _)| key).collect()
}

#[tokio::test]
async fn a_commit_pushed_across_a_purge_leaves_nothing_behind() {
    for race in [Race::Purged, Race::PurgedBeforeUpload] {
        let fx = Fixture::new().await;
        fx.racing.arm(race);

        let page = fx.commit_to_feature().await;

        assert!(fx.racing.fired());
        assert!(page.status.is_client_error(), "{} {}", page.status, page.body);
        assert_eq!(left_of(&fx).await, [""; 0]);
    }
}

#[tokio::test]
async fn a_tag_created_across_a_purge_does_not_bring_the_repo_back() {
    let fx = Fixture::new().await;
    let mirror = fx.ctx.open_mirror(&fx.repo).await.unwrap().path.clone();
    fx.racing.arm(Race::Purged);

    let created = repo::create_tag(&fx.repo, &mirror, "v1", &fx.feature, Locale::En).await;

    assert!(fx.racing.fired());
    assert!(created.is_err(), "{created:?}");
    assert_eq!(left_of(&fx).await, [""; 0]);
}

#[tokio::test]
async fn a_merge_across_a_purge_leaves_nothing_behind() {
    for race in [Race::Purged, Race::PurgedBeforeUpload] {
        let fx = Fixture::new().await;
        fx.racing.arm(race);

        let merged = fx.merge(MergeStrategy::Merge).await;

        assert!(fx.racing.fired());
        let refused = merged.unwrap_err();
        let kind = Rejection::of(&refused).map(Rejection::kind);
        assert_eq!(kind, Some(RejectionKind::Raced), "{refused:#}");
        assert_eq!(left_of(&fx).await, [""; 0]);
    }
}

/// The purge deletes what it listed, which was before the pack got there.
#[tokio::test]
async fn a_commit_pushed_while_a_purge_deletes_leaves_no_pack_behind() {
    for then in [None, Some(Race::Fails)] {
        let fx = Fixture::new().await;

        let page = fx.race_purge(then, fx.commit_to_feature()).await;

        assert!(fx.racing.fired());
        assert_eq!(left_of(&fx).await, [""; 0], "{} {}", page.status, page.body);
        assert!(page.status.is_client_error(), "{} {}", page.status, page.body);
    }
}

#[tokio::test]
async fn a_tag_created_while_a_purge_deletes_leaves_no_pack_behind() {
    let fx = Fixture::new().await;
    let work = Work::new().await;
    let sha = work.commit(&[("tagged.txt", "1\n")], "tagged").await;

    let created = fx
        .race_purge(
            None,
            repo::create_tag(&fx.repo, &work.git_dir(), "v1", &sha, Locale::En),
        )
        .await;

    assert!(fx.racing.fired());
    assert_eq!(left_of(&fx).await, [""; 0], "{created:?}");
    created.unwrap_err();
}

#[tokio::test]
async fn a_merge_while_a_purge_deletes_leaves_no_pack_behind() {
    let fx = Fixture::new().await;

    let merged = fx.race_purge(None, fx.merge(MergeStrategy::Merge)).await;

    assert!(fx.racing.fired());
    assert_eq!(left_of(&fx).await, [""; 0], "{merged:?}");
    let refused = merged.unwrap_err();
    let kind = Rejection::of(&refused).map(Rejection::kind);
    assert_eq!(kind, Some(RejectionKind::Raced), "{refused:#}");
}

/// Whoever creates the tag opened the repo's mirror before the purge.
#[tokio::test]
async fn a_tag_created_after_a_purge_does_not_bring_the_repo_back() {
    let fx = Fixture::new().await;
    let mirror = fx.ctx.open_mirror(&fx.repo).await.unwrap().path.clone();
    fx.repo.remote.delete_all().await.unwrap();

    let created = repo::create_tag(&fx.repo, &mirror, "v1", &fx.feature, Locale::En).await;

    assert_eq!(left_of(&fx).await, [""; 0], "{created:?}");
    created.unwrap_err();
}

//! Retention against a source that lost an object instead of deleting it: the
//! backup's copy is the last good one for as long as something at the source
//! still needs it, and goes like any other once nothing does.

use futures::future::BoxFuture;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user;
use gitquarry_core::backup::inventory::Selection;
use gitquarry_core::backup::prune::{self, PruneOutcome};
use gitquarry_core::backup::replica;
use gitquarry_core::backup::replica_floor::ReplicaFloor;
use gitquarry_core::backup::report::{BackupRun, Trigger};
use gitquarry_core::backup::snapshot::{self, Blobs};
use gitquarry_core::crypto::{Cipher, CompressionStrategy};
use gitquarry_core::maintenance::repack::{KeptObject, ReadKeptObjects};
use gitquarry_core::storage::Backend;
use gitquarry_core::storage::remote::{AssetMeta, ReleaseMeta, TrashCause};
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::{Work, backend, ctx, no_kept_objects};
use s3db::{CacheConfig, CachedBackend};
use std::sync::Arc;
use std::time::Duration;

const DAY: u64 = 86400;
const GRACE: u64 = 7 * DAY;
/// The first pass; any time will do.
const START: u64 = 1_000_000;

const NAMED: &str = "artifacts/blobs/aaaa";
const UNNAMED: &str = "artifacts/blobs/bbbb";
const VERSION: &str = "artifacts/pkg/raw/tool/versions/1.0.0.json";

/// A live instance and its replica.
struct Lab {
    ctx: AppContext,
    live: Arc<dyn Backend>,
    replica: Arc<dyn Backend>,
    _dir: tempfile::TempDir,
}

impl Lab {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(&dir.path().join("live"));
        let live = ctx.backend();
        let _ = live
            .put_cas(".conf/encryption.json", b"{\"salt\":\"abc\"}".to_vec(), None)
            .await
            .unwrap();
        Lab {
            live,
            replica: backend(&dir.path().join("replica")),
            ctx,
            _dir: dir,
        }
    }

    async fn put(&self, key: &str, body: &[u8]) {
        let sealed = self.ctx.cipher.seal(key, body, CompressionStrategy::None).unwrap();
        let (_, etag) = self.live.get(key).await.unwrap();
        let _ = self.live.put_cas(key, sealed, etag.as_deref()).await.unwrap();
    }

    async fn publish(&self, blobs: &[&str]) {
        let files: Vec<_> = blobs
            .iter()
            .map(|blob| serde_json::json!({ "sha256": blob.strip_prefix("artifacts/blobs/").unwrap() }))
            .collect();
        let record = rmp_serde::to_vec_named(&serde_json::json!({ "files": files })).unwrap();
        self.put(VERSION, &record).await;
    }

    /// The live bucket as a server sees it that has just read `keys`: its cache goes
    /// on answering with what they held, whatever another process writes.
    async fn server_that_read(&self, keys: &[&str]) -> Arc<dyn Backend> {
        let mut config = CacheConfig::default();
        config.ttl = Duration::from_secs(60 * 60);
        let server = Arc::new(CachedBackend::new(Arc::clone(&self.live), config));
        for key in keys {
            server.get(key).await.unwrap();
        }
        server
    }

    async fn lose(&self, keys: &[&str]) {
        for key in keys {
            assert!(held(&self.live, key).await, "{key}");
            let _ = self.live.delete(key).await.unwrap();
        }
    }

    async fn copy(&self) {
        let mut run = BackupRun::starting("path:/tmp/replica", Trigger::Cli);
        replica::sync(
            &self.live,
            &self.ctx.cipher,
            &self.replica,
            Selection::default(),
            2,
            ReplicaFloor::Keep,
            &mut run,
        )
        .await
        .unwrap();
        assert_eq!(run.failures_total, 0, "{:?}", run.failures);
    }

    /// What a backup run does at `now`: the copy, then the retention.
    async fn back_up(&self, now: u64) -> PruneOutcome {
        self.copy().await;
        self.prune(&self.live, now).await
    }

    async fn prune(&self, live: &Arc<dyn Backend>, now: u64) -> PruneOutcome {
        self.prune_keeping(live, now, no_kept_objects).await
    }

    async fn prune_keeping(&self, live: &Arc<dyn Backend>, now: u64, kept_objects: ReadKeptObjects) -> PruneOutcome {
        prune::prune_replica(
            live,
            &self.replica,
            &self.ctx.cipher,
            Selection::default(),
            GRACE,
            now,
            kept_objects,
        )
        .await
        .unwrap()
    }

    /// Two runs, the second one past the grace period of the first.
    async fn back_up_past_grace(&self) -> PruneOutcome {
        self.back_up(START).await;
        self.back_up(START + GRACE).await
    }

    async fn at_replica(&self, key: &str) -> bool {
        held(&self.replica, key).await
    }
}

async fn held(backend: &Arc<dyn Backend>, key: &str) -> bool {
    backend.get(key).await.unwrap().1.is_some()
}

fn assert_kept(outcome: &PruneOutcome, key: &str, why: &str) {
    assert!(
        outcome
            .kept
            .iter()
            .any(|line| line.starts_with(&format!("{key}: ")) && line.contains(why)),
        "{key} ({why}): {:?}",
        outcome.kept
    );
}

#[tokio::test]
async fn a_package_file_a_published_version_names_is_kept_and_the_rest_goes() {
    let lab = Lab::new().await;
    for blob in [NAMED, UNNAMED] {
        lab.put(blob, b"content").await;
    }
    lab.publish(&[NAMED]).await;
    lab.copy().await;
    lab.lose(&[NAMED, UNNAMED]).await;

    let outcome = lab.back_up_past_grace().await;

    assert_kept(&outcome, NAMED, &format!("{VERSION} still names it"));
    assert_eq!((outcome.kept_total, outcome.deleted), (1, 1));
    assert!(lab.at_replica(NAMED).await);
    assert!(!lab.at_replica(UNNAMED).await);
}

/// The grace period is there to undo a deletion, so the file outlives the
/// version by all of it, however long the source had been without the file.
#[tokio::test]
async fn a_kept_package_file_gets_the_whole_grace_period_once_its_version_is_deleted() {
    let lab = Lab::new().await;
    lab.put(NAMED, b"content").await;
    lab.publish(&[NAMED]).await;
    lab.copy().await;
    lab.lose(&[NAMED]).await;
    lab.back_up_past_grace().await;

    lab.lose(&[VERSION]).await;
    let deleted_at = START + 2 * GRACE;
    lab.back_up(deleted_at).await;
    lab.back_up(deleted_at + GRACE - 1).await;
    assert!(lab.at_replica(NAMED).await);

    let outcome = lab.back_up(deleted_at + GRACE).await;
    assert_eq!((outcome.kept_total, outcome.deleted), (0, 2));
    assert!(!lab.at_replica(NAMED).await);
}

#[tokio::test]
async fn a_version_that_is_not_readable_keeps_every_package_file_and_nothing_else() {
    const AVATAR: &str = "avatars/nobody";
    let lab = Lab::new().await;
    for key in [NAMED, UNNAMED, AVATAR] {
        lab.put(key, b"content").await;
    }
    lab.publish(&[NAMED]).await;
    // It decrypts, so the copy has nothing against it.
    lab.put("artifacts/pkg/raw/tool/versions/2.0.0.json", b"not a record")
        .await;
    lab.copy().await;
    lab.lose(&[NAMED, UNNAMED, AVATAR]).await;

    let outcome = lab.back_up_past_grace().await;

    for blob in [NAMED, UNNAMED] {
        assert_kept(&outcome, blob, "can't tell whether it is still needed");
        assert_kept(&outcome, blob, "versions/2.0.0.json");
        assert!(lab.at_replica(blob).await);
    }
    assert!(!lab.at_replica(AVATAR).await);
}

/// The live bucket, but listing the packages fails.
#[derive(Debug)]
struct Unlistable(Arc<dyn Backend>);

#[async_trait::async_trait]
impl Backend for Unlistable {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.0.get(key).await
    }

    async fn put_cas(
        &self,
        key: &str,
        body: Vec<u8>,
        etag: Option<&str>,
    ) -> anyhow::Result<gitquarry_core::storage::Cas> {
        self.0.put_cas(key, body, etag).await
    }

    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.0.delete(key).await
    }

    async fn delete_cas(&self, key: &str, etag: &str) -> anyhow::Result<gitquarry_core::storage::Cas> {
        self.0.delete_cas(key, etag).await
    }

    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.0.delete_many(keys).await
    }

    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.0.list_prefix(prefix).await
    }

    async fn list_page(&self, prefix: &str, after: Option<&str>, limit: usize) -> anyhow::Result<s3db::ListPage> {
        anyhow::ensure!(!prefix.starts_with("artifacts/pkg/"), "the store is having a bad day");
        self.0.list_page(prefix, after, limit).await
    }

    async fn get_range(&self, key: &str, start: u64, end: u64) -> anyhow::Result<Vec<u8>> {
        self.0.get_range(key, start, end).await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    async fn get_stream(&self, key: &str, dest: &std::path::Path) -> anyhow::Result<()> {
        self.0.get_stream(key, dest).await
    }

    async fn put_stream(&self, key: &str, src: &std::path::Path) -> anyhow::Result<()> {
        self.0.put_stream(key, src).await
    }
}

#[tokio::test]
async fn package_files_are_kept_while_the_versions_do_not_list() {
    let lab = Lab::new().await;
    lab.put(UNNAMED, b"content").await;
    lab.copy().await;
    lab.lose(&[UNNAMED]).await;
    lab.back_up(START).await;

    let failing: Arc<dyn Backend> = Arc::new(Unlistable(Arc::clone(&lab.live)));
    let outcome = lab.prune(&failing, START + GRACE).await;

    assert_kept(&outcome, UNNAMED, "the store is having a bad day");
    assert!(lab.at_replica(UNNAMED).await);
}

async fn pushed_repo(lab: &Lab, name: &str) -> (ResolvedRepo, Work) {
    let repo = gitquarry_test_support::repo(&lab.ctx, name).await;
    let work = Work::new().await;
    work.commit(&[("a.txt", "a\n")], "first").await;
    work.push(&repo, "refs/heads/main").await;
    (repo, work)
}

#[tokio::test]
async fn an_lfs_object_is_kept_until_its_repo_is_purged() {
    let lab = Lab::new().await;
    let (standing, _) = pushed_repo(&lab, "alice/standing").await;
    let (purged, _) = pushed_repo(&lab, "alice/purged").await;
    let [kept, gone] = [&standing, &purged].map(|repo| format!("repos/{}/lfs/{}", repo.uid, "a".repeat(64)));
    for key in [&kept, &gone] {
        lab.put(key, b"content").await;
    }
    lab.copy().await;
    lab.lose(&[&kept]).await;
    purged.remote.delete_all().await.unwrap();

    let outcome = lab.back_up_past_grace().await;

    assert_kept(&outcome, &kept, "still exists");
    assert_eq!(outcome.kept_total, 1, "{:?}", outcome.kept);
    assert!(lab.at_replica(&kept).await);
    let left = lab
        .replica
        .list_prefix(&format!("repos/{}/", purged.uid))
        .await
        .unwrap();
    assert!(left.is_empty(), "{left:?}");
}

#[tokio::test]
async fn a_repo_that_lost_its_refs_or_its_config_keeps_them_and_its_packs() {
    for suffix in ["refs.json", ".conf/config.json"] {
        let lab = Lab::new().await;
        let (repo, _) = pushed_repo(&lab, "alice/repo").await;
        let head = format!("repos/{}/{suffix}", repo.uid);
        let pack = format!(
            "repos/{}/objects/pack/{}.pack",
            repo.uid,
            repo.remote.list_pack_names().await.unwrap()[0]
        );
        lab.copy().await;
        lab.lose(&[&head, &pack]).await;

        let outcome = lab.back_up_past_grace().await;

        assert_kept(&outcome, &head, "still exists");
        assert!(lab.at_replica(&head).await, "{head}");
        assert!(lab.at_replica(&pack).await, "without {head}");
    }
}

fn asset(object: &str) -> AssetMeta {
    AssetMeta {
        filename: object.to_string(),
        size: 1,
        sha256: "a".repeat(64),
        uploaded_at: String::new(),
        uploaded_by: "alice".to_string(),
        signature: None,
        signature_verified: false,
        object: Some(object.to_string()),
    }
}

#[tokio::test]
async fn a_release_file_is_kept_while_a_release_or_the_trash_lists_it() {
    let lab = Lab::new().await;
    let (repo, _) = pushed_repo(&lab, "alice/repo").await;
    for (tag, object) in [("v1", "listed"), ("v2", "trashed")] {
        let release = ReleaseMeta {
            tag: tag.to_string(),
            assets: vec![asset(object)],
            ..Default::default()
        };
        let _ = repo.remote.put_release(&release, None).await.unwrap();
    }
    let cause = TrashCause {
        deleted_by: "alice",
        reason: "test",
        origin: "test",
    };
    repo.remote.trash_release("v2", cause).await.unwrap();
    let assets = ["v1/assets/listed", "v2/assets/trashed", "v1/assets/unlisted"]
        .map(|tail| format!("repos/{}/releases/{tail}", repo.uid));
    for key in &assets {
        lab.put(key, b"content").await;
    }
    lab.copy().await;
    let [listed, trashed, unlisted] = assets.each_ref().map(String::as_str);
    lab.lose(&[listed, trashed, unlisted]).await;

    let outcome = lab.back_up_past_grace().await;

    assert_kept(&outcome, listed, "release v1 still lists it");
    assert_kept(&outcome, trashed, "trashed release v2 still lists it");
    assert_eq!(outcome.kept_total, 2);
    assert!(lab.at_replica(listed).await && lab.at_replica(trashed).await);
    assert!(!lab.at_replica(unlisted).await);
}

#[tokio::test]
async fn a_release_that_is_not_readable_keeps_the_release_files_of_its_repo() {
    let lab = Lab::new().await;
    let (repo, _) = pushed_repo(&lab, "alice/repo").await;
    let file = format!("repos/{}/releases/v1/assets/tool", repo.uid);
    lab.put(&file, b"content").await;
    lab.put(&format!("repos/{}/releases/v2/meta.json", repo.uid), b"not a release")
        .await;
    lab.copy().await;
    lab.lose(&[&file]).await;

    let outcome = lab.back_up_past_grace().await;

    assert_kept(
        &outcome,
        &file,
        "can't tell whether it is still needed: reading release v2",
    );
    assert!(lab.at_replica(&file).await);
}

#[tokio::test]
async fn an_avatar_is_kept_while_its_user_has_one() {
    let locale = gitquarry_i18n::Locale::En;
    let lab = Lab::new().await;
    gitquarry_test_support::user(&lab.ctx, "alice", false).await;
    let picture = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(picture.path(), b"png").unwrap();
    let upload = async || {
        let _ = user::set_avatar(&lab.ctx, "alice", "image/png", picture.path(), locale)
            .await
            .unwrap();
        avatar_key(&lab, "alice").await
    };
    let replaced = upload().await;
    lab.copy().await;
    let avatar = upload().await;
    lab.copy().await;
    lab.lose(&[&avatar]).await;

    let outcome = lab.back_up_past_grace().await;
    assert_kept(&outcome, &avatar, "user alice still has an avatar");
    assert!(lab.at_replica(&avatar).await);
    assert!(!lab.at_replica(&replaced).await);

    let _ = user::remove_avatar(&lab.ctx, "alice", locale).await.unwrap();
    lab.back_up_past_grace().await;
    assert!(!lab.at_replica(&avatar).await);
}

/// The only image `username` has stored.
async fn avatar_key(lab: &Lab, username: &str) -> String {
    let mut stored = lab.live.list_prefix("avatars/").await.unwrap();
    assert_eq!(stored.len(), 1, "{stored:?}");
    let (key, _size) = stored.remove(0);
    assert!(key.ends_with(&format!("/{username}")), "{key}");
    key
}

/// As 0.7.0 stored it: named after the user, whose record doesn't say.
#[tokio::test]
async fn an_avatar_of_an_earlier_version_is_kept_while_its_user_has_one() {
    const AVATAR: &str = "avatars/alice";
    let lab = Lab::new().await;
    gitquarry_test_support::user(&lab.ctx, "alice", false).await;
    let (backend, cipher) = (lab.live.as_ref(), &lab.ctx.cipher);
    let (user, etag) = access::get_user(backend, cipher, "alice").await.unwrap();
    let mut user = user.unwrap();
    user.avatar_content_type = Some("image/png".to_string());
    let _ = access::put_user(backend, cipher, &user, etag.as_deref()).await.unwrap();
    lab.put(AVATAR, b"png").await;
    lab.copy().await;
    lab.lose(&[AVATAR]).await;

    let outcome = lab.back_up_past_grace().await;
    assert_kept(&outcome, AVATAR, "user alice still has an avatar");
    assert!(lab.at_replica(AVATAR).await);
}

#[tokio::test]
async fn packs_are_kept_only_when_the_ones_left_lack_what_the_refs_need() {
    let lab = Lab::new().await;
    let (repo, work) = pushed_repo(&lab, "alice/repo").await;
    let key = |name: &str| format!("repos/{}/objects/pack/{name}.pack", repo.uid);
    let first = repo.remote.list_pack_names().await.unwrap().remove(0);
    work.commit(&[("b.txt", "b\n")], "second").await;
    work.push(&repo, "refs/heads/main").await;
    let mut names = repo.remote.list_pack_names().await.unwrap();
    names.retain(|name| *name != first);
    let second = names.remove(0);
    lab.copy().await;

    // Each push packs everything, so the first pack is one a repack drops.
    repo.remote.delete_pack(&first).await.unwrap();
    let outcome = lab.back_up_past_grace().await;
    assert_eq!((outcome.kept_total, outcome.deleted), (0, 2), "{:?}", outcome.kept);
    assert!(!lab.at_replica(&key(&first)).await);

    repo.remote.delete_pack(&second).await.unwrap();
    for _ in 0..2 {
        let outcome = lab.back_up_past_grace().await;
        assert_kept(
            &outcome,
            &key(&second),
            "can't tell whether it is still needed: rebuilding",
        );
        assert!(lab.at_replica(&key(&second)).await);
    }
}

/// The tip is there, so the repo rebuilds, and only its history has a hole.
#[tokio::test]
async fn a_pack_with_old_history_is_kept_when_the_rest_still_syncs() {
    let lab = Lab::new().await;
    let (repo, work) = pushed_repo(&lab, "alice/repo").await;
    let first = repo.remote.list_pack_names().await.unwrap().remove(0);
    work.commit(&[("b.txt", "b\n")], "second").await;
    // A pack of the new commit alone, as a client's push sends.
    let (manifest, etag) = repo.remote.get_manifest().await.unwrap();
    let mut uploaded = manifest.clone();
    let head = gitquarry_test_support::git(work.path(), &["rev-parse", "HEAD"]).await;
    let packs = tempfile::tempdir().unwrap();
    let base = packs.path().join("pack");
    std::fs::write(packs.path().join("revs"), format!("{head}\n^{head}~1\n")).unwrap();
    let hash = {
        let out = std::process::Command::new("git")
            .current_dir(work.path())
            .args(["pack-objects", "-q", "--revs"])
            .arg(&base)
            .stdin(std::fs::File::open(packs.path().join("revs")).unwrap())
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    let name = format!("pack-{hash}");
    repo.remote
        .upload_pack(
            &name,
            &packs.path().join(format!("{name}.pack")),
            &packs.path().join(format!("{name}.idx")),
        )
        .await
        .unwrap();
    uploaded.refs.insert("refs/heads/main".to_string(), head);
    let _ = repo.remote.put_manifest(&uploaded, etag.as_deref()).await.unwrap();
    lab.copy().await;
    repo.remote.delete_pack(&first).await.unwrap();

    let outcome = lab.back_up_past_grace().await;

    let key = format!("repos/{}/objects/pack/{first}.pack", repo.uid);
    assert_kept(&outcome, &key, "the packs left lack objects its refs need");
    assert!(lab.at_replica(&key).await);
}

#[tokio::test]
async fn the_packs_of_a_publish_epoch_are_kept_until_the_epoch_is_deleted() {
    const PACK: &str = "repos/r1/publish/m1/1/objects/pack/pack-aa.pack";
    const MAP: &str = "repos/r1/publish/m1/1/map/ab";
    let lab = Lab::new().await;
    for key in [PACK, MAP, "repos/r1/publish/m1/10/map/ab"] {
        lab.put(key, b"content").await;
    }
    lab.copy().await;
    lab.lose(&[PACK]).await;

    let outcome = lab.back_up_past_grace().await;
    assert_kept(&outcome, PACK, "is still there");
    assert!(lab.at_replica(PACK).await);

    lab.lose(&[MAP]).await;
    lab.back_up_past_grace().await;
    assert!(!lab.at_replica(PACK).await);
}

async fn capture(lab: &Lab, id: &str) {
    let classes = snapshot::classes(&Selection::default(), Blobs::Capture);
    let mut run = BackupRun::starting("self", Trigger::Cli);
    let cipher = &lab.ctx.cipher;
    let manifest = snapshot::capture(&lab.live, cipher, &lab.live, cipher, id, &classes, 2, &mut run)
        .await
        .unwrap();
    assert!(manifest.complete, "{:?}", run.failures);
}

async fn prune_to_one(lab: &Lab, kept_objects: ReadKeptObjects) -> (PruneOutcome, Vec<String>) {
    let cipher = &lab.ctx.cipher;
    let outcome = prune::prune_snapshots(&lab.live, cipher, &lab.live, cipher, 1, kept_objects)
        .await
        .unwrap();
    let left = snapshot::list(&lab.live, cipher).await.unwrap();
    (outcome, left.into_iter().map(|manifest| manifest.id).collect())
}

#[tokio::test]
async fn the_newest_snapshot_with_the_last_copy_of_a_needed_file_is_kept() {
    let lab = Lab::new().await;
    lab.put(NAMED, b"content").await;
    lab.publish(&[NAMED]).await;
    for id in ["snap1", "snap2"] {
        capture(&lab, id).await;
    }
    lab.lose(&[NAMED]).await;
    for id in ["snap3", "snap4"] {
        capture(&lab, id).await;
    }

    let (outcome, left) = prune_to_one(&lab, no_kept_objects).await;
    assert_eq!(left, ["snap4", "snap2"]);
    assert_eq!((outcome.deleted, outcome.kept_total), (2, 1));
    assert_kept(&outcome, ".conf/backups/snap2", &format!("the first {NAMED}"));

    lab.lose(&[VERSION]).await;
    let (outcome, left) = prune_to_one(&lab, no_kept_objects).await;
    assert_eq!(left, ["snap4"]);
    assert_eq!((outcome.deleted, outcome.kept_total), (1, 0));
}

#[tokio::test]
async fn a_snapshot_is_not_kept_for_what_the_replica_beside_it_holds() {
    let lab = Lab::new().await;
    lab.put(NAMED, b"content").await;
    lab.publish(&[NAMED]).await;
    lab.copy().await;
    let cipher = &lab.ctx.cipher;
    let classes = snapshot::classes(&Selection::default(), Blobs::Capture);
    for id in ["snap1", "snap2"] {
        let mut run = BackupRun::starting("path:/tmp/replica", Trigger::Cli);
        snapshot::capture(&lab.live, cipher, &lab.replica, cipher, id, &classes, 2, &mut run)
            .await
            .unwrap();
        if id == "snap1" {
            lab.lose(&[NAMED]).await;
        }
    }

    let outcome = prune::prune_snapshots(&lab.live, cipher, &lab.replica, cipher, 1, no_kept_objects)
        .await
        .unwrap();

    assert_eq!((outcome.deleted, outcome.kept_total), (1, 0), "{:?}", outcome.kept);
}

/// Stands for the records a mirror leaves, which core can't read: the sha a test
/// stored in the repo.
fn restorable<'a>(
    backend: &'a dyn Backend,
    cipher: &'a Cipher,
    uid: &'a Uid,
) -> BoxFuture<'a, anyhow::Result<Vec<KeptObject>>> {
    Box::pin(async move {
        let key = restorable_key(uid);
        let (body, etag) = backend.get(&key).await?;
        if etag.is_none() {
            return Ok(Vec::new());
        }
        let sha = String::from_utf8(cipher.open(&key, &body)?)?;
        let reason = "a deleted branch".to_string();
        Ok(vec![KeptObject { sha, reason }])
    })
}

fn restorable_key(uid: &Uid) -> String {
    format!("repos/{uid}/restorable")
}

/// A repo whose only branch was deleted and can be restored. Returns the key of
/// its one pack.
async fn repo_with_its_branch_deleted(lab: &Lab) -> (ResolvedRepo, String) {
    let (repo, _) = pushed_repo(lab, "alice/repo").await;
    let (mut manifest, etag) = repo.remote.get_manifest().await.unwrap();
    let sha = manifest.refs.remove("refs/heads/main").unwrap();
    lab.put(&restorable_key(&repo.uid), sha.as_bytes()).await;
    let _ = repo.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
    let name = repo.remote.list_pack_names().await.unwrap().remove(0);
    let pack = format!("repos/{}/objects/pack/{name}.pack", repo.uid);
    (repo, pack)
}

#[tokio::test]
async fn a_pack_is_kept_for_a_restorable_ref_of_a_repo_left_without_refs() {
    let lab = Lab::new().await;
    let (repo, pack) = repo_with_its_branch_deleted(&lab).await;
    lab.copy().await;
    lab.lose(&[&pack]).await;
    lab.prune_keeping(&lab.live, START, restorable).await;

    let outcome = lab.prune_keeping(&lab.live, START + GRACE, restorable).await;
    assert_kept(
        &outcome,
        &pack,
        "the packs left lack objects that restoring a ref needs: a deleted branch",
    );
    assert!(lab.at_replica(&pack).await);

    lab.lose(&[&restorable_key(&repo.uid)]).await;
    lab.prune_keeping(&lab.live, START + GRACE, restorable).await;
    assert!(!lab.at_replica(&pack).await);
}

#[tokio::test]
async fn a_snapshot_with_the_last_copy_of_a_restorable_ref_is_kept() {
    let lab = Lab::new().await;
    let (repo, pack) = repo_with_its_branch_deleted(&lab).await;
    capture(&lab, "snap1").await;
    lab.lose(&[&pack]).await;
    capture(&lab, "snap2").await;

    let (outcome, left) = prune_to_one(&lab, restorable).await;
    assert_eq!(left, ["snap2", "snap1"]);
    assert_kept(&outcome, ".conf/backups/snap1", "a deleted branch");

    lab.lose(&[&restorable_key(&repo.uid)]).await;
    let (_, left) = prune_to_one(&lab, restorable).await;
    assert_eq!(left, ["snap2"]);
}

#[tokio::test]
async fn a_restorable_ref_another_process_has_just_recorded_keeps_its_pack() {
    let lab = Lab::new().await;
    let (repo, pack) = repo_with_its_branch_deleted(&lab).await;
    let record = restorable_key(&repo.uid);
    let (sealed, _) = lab.live.get(&record).await.unwrap();
    lab.copy().await;
    capture(&lab, "snap1").await;
    lab.lose(&[&record, &pack]).await;
    capture(&lab, "snap2").await;
    let server = lab.server_that_read(&[&record]).await;
    let _ = lab.live.put_cas(&record, sealed, None).await.unwrap();

    lab.prune_keeping(&server, START, restorable).await;
    let outcome = lab.prune_keeping(&server, START + GRACE, restorable).await;
    assert_kept(&outcome, &pack, "a deleted branch");
    assert!(lab.at_replica(&pack).await);

    let cipher = &lab.ctx.cipher;
    let outcome = prune::prune_snapshots(&server, cipher, &lab.live, cipher, 1, restorable)
        .await
        .unwrap();
    assert_kept(&outcome, ".conf/backups/snap1", "a deleted branch");
}

/// The push hook writes the refs from a process of its own.
#[tokio::test]
async fn a_branch_another_process_has_just_written_keeps_its_pack() {
    let lab = Lab::new().await;
    let (repo, _) = pushed_repo(&lab, "alice/repo").await;
    let refs = format!("repos/{}/refs.json", repo.uid);
    let name = repo.remote.list_pack_names().await.unwrap().remove(0);
    let pack = format!("repos/{}/objects/pack/{name}.pack", repo.uid);
    lab.copy().await;
    let (with_branch, etag) = repo.remote.get_manifest().await.unwrap();
    let _ = repo
        .remote
        .put_manifest(&Default::default(), etag.as_deref())
        .await
        .unwrap();
    let server = lab.server_that_read(&[&refs]).await;
    let (_, etag) = repo.remote.get_manifest().await.unwrap();
    let _ = repo.remote.put_manifest(&with_branch, etag.as_deref()).await.unwrap();
    lab.lose(&[&pack]).await;

    lab.prune(&server, START).await;
    let outcome = lab.prune(&server, START + GRACE).await;

    assert_kept(&outcome, &pack, "rebuilding the repo");
    assert!(lab.at_replica(&pack).await);
}

#[tokio::test]
async fn a_file_another_process_has_just_listed_in_a_record_is_kept() {
    let lab = Lab::new().await;
    let (repo, _) = pushed_repo(&lab, "alice/repo").await;
    gitquarry_test_support::user(&lab.ctx, "alice", false).await;
    lab.publish(&[UNNAMED]).await;
    let mut release = ReleaseMeta {
        tag: "v1".to_string(),
        ..Default::default()
    };
    let _ = repo.remote.put_release(&release, None).await.unwrap();
    let dir = format!("repos/{}/releases/v1", repo.uid);
    let file = format!("{dir}/assets/tool");
    for key in [NAMED, &file] {
        lab.put(key, b"content").await;
    }
    let server = lab
        .server_that_read(&[VERSION, &format!("{dir}/meta.json"), ".conf/users/alice"])
        .await;

    lab.publish(&[NAMED]).await;
    release.assets.push(asset("tool"));
    let (_, etag) = repo.remote.get_release("v1").await.unwrap();
    let _ = repo.remote.put_release(&release, etag.as_deref()).await.unwrap();
    let picture = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(picture.path(), b"png").unwrap();
    let locale = gitquarry_i18n::Locale::En;
    let _ = user::set_avatar(&lab.ctx, "alice", "image/png", picture.path(), locale)
        .await
        .unwrap();
    let avatar = avatar_key(&lab, "alice").await;
    lab.copy().await;
    lab.lose(&[NAMED, &file, &avatar]).await;
    lab.prune(&server, START).await;
    let outcome = lab.prune(&server, START + GRACE).await;

    assert_kept(&outcome, NAMED, "still names it");
    assert_kept(&outcome, &file, "release v1 still lists it");
    assert_kept(&outcome, &avatar, "user alice still has an avatar");
}

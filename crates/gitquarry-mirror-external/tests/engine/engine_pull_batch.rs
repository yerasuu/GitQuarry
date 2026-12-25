//! What a sweep that pulls many refs writes to the bucket: one pack, then one
//! manifest, and what happens to each ref when that write is raced or fails.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::events::RepoEvent;
use gitquarry_core::mirror::MirrorSyncHook;
use gitquarry_core::storage::remote::{MANIFEST_SUFFIX, Manifest};
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_mirror_external::engine::{
    SyncReport, SyncTrigger, sync_mirror_once, sync_one_mirror_now, sync_repo_mirrors,
};
use gitquarry_mirror_external::notice::SyncNotice;
use gitquarry_mirror_external::{access, deletion, domain};
use gitquarry_test_support::{Work, ctx, git};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

/// What happens to the next manifest write.
enum Trap {
    /// Another host writes this manifest first.
    Raced(ResolvedRepo, Manifest),
    /// Another host purges the repo first.
    Purged(ResolvedRepo),
    Fails,
}

/// A manifest another host writes once a sweep has opened the served mirror
/// for itself, right before the next time it reads the manifest.
struct RaceOnceOpened {
    /// Written on every such open.
    marker: PathBuf,
    before: SystemTime,
    repo: ResolvedRepo,
    manifest: Manifest,
}

/// Records the packs, manifests and mirror records written, and springs one
/// [`Trap`].
struct Watched {
    inner: Arc<dyn Backend>,
    writes: Mutex<Vec<&'static str>>,
    trap: Mutex<Option<Trap>>,
    once_opened: Mutex<Option<RaceOnceOpened>>,
    record_writes: AtomicUsize,
    /// Uploads of a pack fail while set.
    refuses_packs: AtomicBool,
    /// Another host purges it right before the next upload of a pack.
    purged_before_a_pack: Mutex<Option<ResolvedRepo>>,
}

impl Watched {
    async fn before_read(&self, key: &str) -> anyhow::Result<()> {
        if !key.ends_with(MANIFEST_SUFFIX) {
            return Ok(());
        }
        let race = self
            .once_opened
            .lock()
            .unwrap()
            .take_if(|race| modified(&race.marker) > race.before);
        if let Some(RaceOnceOpened { repo, manifest, .. }) = race {
            let (_, etag) = repo.remote.get_manifest().await?;
            assert_eq!(repo.remote.put_manifest(&manifest, etag.as_deref()).await?, Cas::Ok);
        }
        Ok(())
    }
}

fn modified(path: &Path) -> SystemTime {
    std::fs::metadata(path).unwrap().modified().unwrap()
}

impl std::fmt::Debug for Watched {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Watched")
    }
}

#[async_trait::async_trait]
impl Backend for Watched {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.before_read(key).await?;
        self.inner.get(key).await
    }
    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        if key.ends_with(MANIFEST_SUFFIX) {
            self.writes.lock().unwrap().push("manifest");
            let trap = self.trap.lock().unwrap().take();
            match trap {
                Some(Trap::Raced(repo, manifest)) => {
                    let (_, etag) = repo.remote.get_manifest().await?;
                    assert_eq!(repo.remote.put_manifest(&manifest, etag.as_deref()).await?, Cas::Ok);
                }
                Some(Trap::Purged(repo)) => repo.remote.delete_all().await?,
                Some(Trap::Fails) => anyhow::bail!("the bucket is down"),
                None => {}
            }
        }
        if key
            .rsplit_once("/mirrors/")
            .is_some_and(|(_, record)| !record.contains('/'))
        {
            self.record_writes.fetch_add(1, Ordering::Relaxed);
        }
        self.inner.put_cas(key, body, expected_etag).await
    }
    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }
    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete_many(keys).await
    }
    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }
    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        if key.ends_with(".pack") {
            if self.refuses_packs.load(Ordering::Relaxed) {
                anyhow::bail!("the bucket is down");
            }
            let purged = self.purged_before_a_pack.lock().unwrap().take();
            if let Some(repo) = purged {
                repo.remote.delete_all().await?;
            }
            self.writes.lock().unwrap().push("pack");
        }
        self.inner.put_stream(key, source).await
    }
    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.before_read(key).await?;
        self.inner.get_stream(key, dest).await
    }
    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// A repo with `refs/heads/main` at `base`, and a pulling mirror of a forge
/// that has the same and nothing else yet.
struct World {
    root: tempfile::TempDir,
    ctx: AppContext,
    /// The same bucket without the watch: another host's view of it.
    other_host: AppContext,
    watched: Arc<Watched>,
    repo: ResolvedRepo,
    mirror_id: String,
    work: Work,
    target: PathBuf,
    base: String,
}

impl World {
    async fn new() -> World {
        let root = tempfile::tempdir().unwrap();
        let other_host = ctx(root.path());
        let watched = Arc::new(Watched {
            inner: Arc::clone(&other_host.backend),
            writes: Mutex::default(),
            trap: Mutex::default(),
            once_opened: Mutex::default(),
            record_writes: AtomicUsize::default(),
            refuses_packs: AtomicBool::default(),
            purged_before_a_pack: Mutex::default(),
        });
        let ctx = AppContext {
            backend: Arc::clone(&watched) as Arc<dyn Backend>,
            mirrors_root: root.path().join("watched-mirrors"),
            ..ctx_over(&other_host, root.path())
        };
        let repo = gitquarry_test_support::repo(&ctx, "alice/source").await;
        let work = Work::new().await;
        let base = work.commit(&[("f.txt", "base\n")], "base\n").await;
        work.push(&repo, "refs/heads/main").await;

        let target = root.path().join("target.git");
        git(
            root.path(),
            &["clone", "-q", "--bare", &work.path().to_string_lossy(), "target.git"],
        )
        .await;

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
        let mirror = domain::create(
            &ctx,
            &repo.uid,
            access::ExternalMirror {
                remote_url: "https://example.invalid/acme/target.git".to_string(),
                token: gitquarry_mirror_external::publish::MirrorToken::new("t".to_string()),
                enabled: true,
                direction: access::SyncDirection::PullOnly,
                label: "target".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let world = World {
            root,
            ctx,
            other_host,
            watched,
            repo,
            mirror_id: mirror.id,
            work,
            target,
            base,
        };
        world.sync().await;
        world.take_writes();
        world.take_record_writes();
        world
    }

    /// A commit on top of `base`, pushed to the forge as each of `names`.
    async fn forge_gets(&self, names: &[&str], content: &str) -> String {
        let sha = self.commit(content).await;
        for name in names {
            git(
                self.work.path(),
                &["push", "-q", &self.target.to_string_lossy(), &format!("{sha}:{name}")],
            )
            .await;
        }
        sha
    }

    async fn commit(&self, content: &str) -> String {
        git(self.work.path(), &["checkout", "-q", &self.base]).await;
        self.work.commit(&[("f.txt", content)], content).await
    }

    async fn stored(&self) -> access::ExternalMirror {
        domain::get(&self.ctx, &self.repo.uid, &self.mirror_id)
            .await
            .unwrap()
            .unwrap()
            .0
    }

    async fn sync(&self) -> SyncReport {
        let mut mirror = self.stored().await;
        mirror.remote_url = self.target.to_string_lossy().to_string();
        sync_mirror_once(&self.ctx, &self.repo, &mirror, SyncTrigger::Sweep)
            .await
            .unwrap()
    }

    fn take_writes(&self) -> Vec<&'static str> {
        std::mem::take(&mut self.watched.writes.lock().unwrap())
    }

    /// How many times the mirror's own record was written since the last call.
    fn take_record_writes(&self) -> usize {
        self.watched.record_writes.swap(0, Ordering::Relaxed)
    }

    /// Changes the stored mirror's settings.
    async fn configure(&self, change: impl FnOnce(&mut access::ExternalMirror)) {
        let (mut mirror, etag) = domain::get(&self.ctx, &self.repo.uid, &self.mirror_id)
            .await
            .unwrap()
            .unwrap();
        change(&mut mirror);
        let cas = domain::update(&self.ctx, &self.repo.uid, &mirror, &etag).await.unwrap();
        assert_eq!(cas, Cas::Ok);
    }

    async fn edit_manifest(&self, change: impl FnOnce(&mut Manifest)) {
        let (mut manifest, etag) = self.repo.remote.get_manifest().await.unwrap();
        change(&mut manifest);
        let cas = self.repo.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
        assert_eq!(cas, Cas::Ok);
    }

    /// What versions that moved the served mirror before the manifest left
    /// behind when the manifest write failed: the forge's `name` in the
    /// served mirror and recorded as in sync, and not in the bucket.
    async fn pulled_but_never_stored(&self, name: &str, sha: &str) {
        let served = self.ctx.open_mirror(&self.repo).await.unwrap();
        git(
            &served.path,
            &[
                "fetch",
                "-q",
                &self.target.to_string_lossy(),
                &format!("+{name}:{name}"),
            ],
        )
        .await;
        access::update_last_synced(
            self.ctx.backend().as_ref(),
            &self.ctx.cipher,
            &self.repo.uid,
            &self.mirror_id,
            name,
            sha,
        )
        .await
        .unwrap();
    }

    /// Writes a mirror's record as given, past the validation that only lets
    /// a real forge's URL in, so that a whole sweep can reach a local target.
    async fn store(&self, id: &str, record: &impl serde::Serialize) {
        let mirrors = s3db::Collection::new_owned(format!("repos/{}/mirrors", self.repo.uid));
        let backend = self.ctx.backend();
        let (_, etag) = mirrors
            .get::<access::ExternalMirror>(backend.as_ref(), &self.ctx.cipher, id)
            .await
            .unwrap();
        let cas = mirrors
            .put(backend.as_ref(), &self.ctx.cipher, id, record, etag.as_deref())
            .await
            .unwrap();
        assert_eq!(cas, Cas::Ok);
    }

    /// Changes the first mirror's record and points it at the local forge.
    async fn store_local(&self, change: impl FnOnce(&mut access::ExternalMirror)) {
        let mut mirror = self.stored().await;
        mirror.remote_url = self.target.to_string_lossy().to_string();
        change(&mut mirror);
        self.store(&self.mirror_id, &mirror).await;
    }

    /// A second mirror, synced after the first, of a forge of its own that
    /// holds what the first one's does, `last_synced` as given. Deletes on
    /// that forge what is deleted here.
    async fn second_mirror(&self, last_synced: &[(&str, &str)]) -> (String, PathBuf) {
        let target = self.root.path().join("second.git");
        git(
            self.root.path(),
            &["clone", "-q", "--mirror", &self.target.to_string_lossy(), "second.git"],
        )
        .await;
        let mut mirror = access::ExternalMirror {
            label: "second".to_string(),
            direction: access::SyncDirection::Bidirectional,
            deletions: access::RefDeletionMode::Auto,
            sync_priority: access::SyncPriority(1),
            ..self.stored().await
        };
        mirror.remote_url = "https://example.invalid/acme/second.git".to_string();
        let mut mirror = domain::create(&self.ctx, &self.repo.uid, mirror).await.unwrap();
        mirror.remote_url = target.to_string_lossy().to_string();
        mirror.last_synced = last_synced
            .iter()
            .map(|(name, sha)| (name.to_string(), sha.to_string()))
            .collect();
        self.store(&mirror.id, &mirror).await;
        (mirror.id, target)
    }

    async fn sweep(&self) {
        sync_repo_mirrors(&self.ctx, &self.repo, SyncTrigger::Sweep)
            .await
            .unwrap();
    }

    async fn forge_holds(&self, name: &str) -> Option<String> {
        ref_of(&self.target, name).await
    }

    /// Makes another host push `name` at `sha`, objects and all, right before
    /// the sweep's next manifest write.
    async fn race(&self, name: &str, sha: &str) {
        let repo = self.other_host.resolve_repo("alice/source").await.unwrap().unwrap();
        let packs = tempfile::tempdir().unwrap();
        let pack = gitquarry_core::git::pack_objects_for_push(
            &self.work.git_dir(),
            sha,
            std::slice::from_ref(&self.base),
            packs.path(),
        )
        .await
        .unwrap()
        .unwrap();
        repo.remote
            .upload_pack(&pack.base_name, &pack.pack_path, &pack.idx_path)
            .await
            .unwrap();
        let (mut manifest, _) = repo.remote.get_manifest().await.unwrap();
        manifest.refs.insert(name.to_string(), sha.to_string());
        *self.watched.trap.lock().unwrap() = Some(Trap::Raced(repo, manifest));
    }

    async fn manifest(&self) -> Manifest {
        self.repo.remote.get_manifest().await.unwrap().0
    }

    async fn holds(&self, name: &str) -> Option<String> {
        self.manifest().await.refs.get(name).cloned()
    }

    /// Clones the repo's mirror from the bucket alone and walks every ref:
    /// fails if the manifest names an object no uploaded pack holds.
    async fn assert_bucket_is_whole(&self) {
        let fresh = AppContext {
            mirrors_root: tempfile::tempdir_in(self.root.path()).unwrap().keep(),
            ..ctx_over(&self.other_host, self.root.path())
        };
        let served = fresh.open_mirror(&self.repo).await.unwrap();
        git(&served.path, &["fsck", "--connectivity-only"]).await;
        let refs = gitquarry_mirror_external::git_remote::list_refs_with_sha(&served.path)
            .await
            .unwrap();
        assert_eq!(
            refs.into_iter().collect::<std::collections::BTreeMap<_, _>>(),
            self.manifest().await.refs
        );
    }
}

async fn ref_of(git_dir: &Path, name: &str) -> Option<String> {
    gitquarry_mirror_external::git_remote::list_refs_with_sha(git_dir)
        .await
        .unwrap()
        .remove(name)
}

/// Another process over `base`'s bucket: its own locks, the same redb handle,
/// which can't be opened twice.
fn ctx_over(base: &AppContext, root: &Path) -> AppContext {
    AppContext {
        bucket: base.bucket.clone(),
        ssh_bind: base.ssh_bind.clone(),
        mirrors_root: root.join("mirrors"),
        config_path: base.config_path.clone(),
        exe_path: base.exe_path.clone(),
        backend: Arc::clone(&base.backend),
        ..ctx(&root.join("unused"))
    }
}

#[tokio::test]
async fn many_new_refs_cost_one_pack_and_one_manifest_write() {
    let w = World::new().await;
    let mut expected = w.manifest().await;
    for i in 0..12 {
        let name = format!("refs/heads/b{i:02}");
        let sha = w.forge_gets(&[&name], &format!("{i}\n")).await;
        git(&w.target, &["update-ref", &format!("refs/tags/v{i}"), &sha]).await;
        expected.refs.insert(name, sha.clone());
        expected.refs.insert(format!("refs/tags/v{i}"), sha);
    }

    let report = w.sync().await;

    assert_eq!(report.failure_summary(), None);
    assert_eq!(report.pulled, 24);
    assert_eq!(w.take_writes(), ["pack", "manifest"]);
    assert_eq!(w.manifest().await, expected);
    w.assert_bucket_is_whole().await;
    let stored = w.stored().await;
    for (name, sha) in &expected.refs {
        assert_eq!(stored.last_synced.get(name), Some(sha), "{name}");
    }
    let (config, _) = w.repo.remote.get_repo_config().await.unwrap();
    assert!(config.pack_bytes > 0, "the pulled pack counts against the quota");
    assert_eq!(config.last_push_branch.as_deref(), Some("b00"));

    assert_eq!(w.sync().await.pulled, 0);
    assert!(w.take_writes().is_empty());
}

#[tokio::test]
async fn a_push_of_another_ref_during_the_write_is_kept() {
    let w = World::new().await;
    let pulled = w.forge_gets(&["refs/heads/one", "refs/heads/two"], "pulled\n").await;
    // Its objects never reach this host before the retry.
    let pushed = w.commit("pushed\n").await;
    w.race("refs/heads/pushed", &pushed).await;

    let report = w.sync().await;

    assert_eq!(report.failure_summary(), None);
    assert_eq!(report.pulled, 2);
    assert_eq!(w.holds("refs/heads/one").await, Some(pulled.clone()));
    assert_eq!(w.holds("refs/heads/two").await, Some(pulled));
    assert_eq!(w.holds("refs/heads/pushed").await, Some(pushed));
    w.assert_bucket_is_whole().await;
}

#[tokio::test]
async fn a_push_of_a_pulled_ref_during_the_write_wins_and_the_rest_still_land() {
    let w = World::new().await;
    let pulled = w.forge_gets(&["refs/heads/main", "refs/heads/new"], "pulled\n").await;
    let pushed = w.commit("pushed\n").await;
    w.race("refs/heads/main", &pushed).await;

    let report = w.sync().await;

    assert_eq!(report.pulled, 1);
    assert_eq!(report.errors.len(), 1, "{report:?}");
    assert_eq!(report.errors[0].0, "refs/heads/main");
    assert_eq!(w.holds("refs/heads/main").await, Some(pushed));
    assert_eq!(w.holds("refs/heads/new").await, Some(pulled));
    let stored = w.stored().await;
    assert_eq!(stored.last_synced.get("refs/heads/main"), Some(&w.base));
    assert!(matches!(
        stored.ref_status.get("refs/heads/main"),
        Some(access::RefSyncStatus::Error(_))
    ));
    w.assert_bucket_is_whole().await;

    assert_eq!(w.sync().await.diverged, ["refs/heads/main"]);
}

#[tokio::test]
async fn a_pull_across_a_purge_leaves_nothing_behind() {
    // A new ref fits in the manifest of a repo that has none, a moved one doesn't.
    for name in ["refs/heads/new", "refs/heads/main"] {
        let w = World::new().await;
        w.forge_gets(&[name], "pulled\n").await;
        let repo = w.other_host.resolve_repo("alice/source").await.unwrap().unwrap();
        *w.watched.trap.lock().unwrap() = Some(Trap::Purged(repo));

        let report = w.sync().await;

        assert!(w.watched.trap.lock().unwrap().is_none(), "nothing was written");
        assert_eq!(report.pulled, 0, "{name}");
        assert_eq!(report.errors.len(), 1, "{name}: {report:?}");
        let prefix = format!("repos/{}/", w.repo.uid);
        assert_eq!(w.watched.inner.list_prefix(&prefix).await.unwrap(), [], "{name}");
    }
}

#[tokio::test]
async fn a_failed_manifest_write_pulls_nothing_and_the_next_sweep_pulls_it_all() {
    let w = World::new().await;
    let pulled = w.forge_gets(&["refs/heads/main", "refs/heads/new"], "pulled\n").await;
    let before = w.manifest().await;
    *w.watched.trap.lock().unwrap() = Some(Trap::Fails);

    let report = w.sync().await;

    assert_eq!(report.pulled, 0);
    assert_eq!(report.errors.len(), 2, "{report:?}");
    assert_eq!(w.manifest().await, before);
    assert_eq!(w.stored().await.last_synced.get("refs/heads/new"), None);

    let report = w.sync().await;

    assert_eq!(report.failure_summary(), None);
    assert_eq!(report.pulled, 2);
    assert_eq!(w.holds("refs/heads/main").await, Some(pulled.clone()));
    assert_eq!(w.holds("refs/heads/new").await, Some(pulled));
    w.assert_bucket_is_whole().await;
}

#[tokio::test]
async fn a_ref_that_cannot_be_written_does_not_stop_the_others() {
    let w = World::new().await;
    let good = w.forge_gets(&["refs/heads/good", "refs/heads/dir/new"], "good\n").await;
    // `dir` here and `dir/new` there can't both exist in one repo.
    let (mut manifest, etag) = w.repo.remote.get_manifest().await.unwrap();
    manifest.refs.insert("refs/heads/dir".to_string(), w.base.clone());
    let _ = w.repo.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
    // The same commit without its tree on both sides, so nothing is fetched
    // and only packing it can tell.
    let broken = {
        let served = w.ctx.open_mirror(&w.repo).await.unwrap();
        let body = w.root.path().join("broken-commit");
        std::fs::write(
            &body,
            "tree 1111111111111111111111111111111111111111\nauthor T <t@example.com> 0 +0000\n\
             committer T <t@example.com> 0 +0000\n\nbroken\n",
        )
        .unwrap();
        let body = body.to_string_lossy();
        let args = ["hash-object", "-t", "commit", "-w", &body];
        git(&w.target, &args).await;
        git(&served.path, &args).await
    };
    git(&w.target, &["update-ref", "refs/heads/broken", &broken]).await;
    w.take_writes();

    let report = w.sync().await;

    assert_eq!(report.pulled, 1, "{report:?}");
    let failed: Vec<_> = report.errors.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(failed, ["refs/heads/dir/new", "refs/heads/broken"]);
    assert_eq!(w.take_writes(), ["pack", "manifest"]);
    manifest.refs.insert("refs/heads/good".to_string(), good);
    assert_eq!(w.manifest().await, manifest);
    w.assert_bucket_is_whole().await;
}

/// A served mirror left ahead of the manifest by a run cut short. The
/// manifest hasn't changed since, so opening the mirror doesn't correct it.
#[tokio::test]
async fn a_served_mirror_ahead_of_the_manifest_recovers_on_the_next_sweep() {
    let w = World::new().await;
    let pulled = w.forge_gets(&["refs/heads/stray"], "pulled\n").await;
    {
        let served = w.ctx.open_mirror(&w.repo).await.unwrap();
        git(&served.path, &["update-ref", "refs/heads/stray", &w.base]).await;
    }

    w.sync().await;
    let report = w.sync().await;

    assert_eq!(report.failure_summary(), None);
    assert_eq!(w.holds("refs/heads/stray").await, Some(pulled));
    w.assert_bucket_is_whole().await;
}

#[tokio::test]
async fn a_sweep_writes_the_mirror_record_once_and_only_when_something_changed() {
    let w = World::new().await;
    // One ref of each outcome: pulled, already agreed on, diverged, refused.
    let names: Vec<String> = (0..12).map(|i| format!("refs/heads/b{i:02}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let pulled = w.forge_gets(&names, "pulled\n").await;
    w.forge_gets(&["refs/heads/main"], "theirs\n").await;
    git(&w.target, &["update-ref", "refs/heads/dir/new", &w.base]).await;
    git(&w.target, &["update-ref", "refs/heads/agreed", &w.base]).await;
    w.commit("ours\n").await;
    w.work.push(&w.repo, "refs/heads/main").await;
    let ours = git(w.work.path(), &["rev-parse", "HEAD"]).await;
    let base = w.base.clone();
    w.edit_manifest(|m| {
        m.refs = [("main", &ours), ("dir", &base), ("agreed", &base)]
            .map(|(name, sha)| (format!("refs/heads/{name}"), sha.clone()))
            .into();
    })
    .await;
    w.take_record_writes();

    let report = w.sync().await;

    assert_eq!(report.pulled, 12, "{report:?}");
    assert_eq!(report.diverged, ["refs/heads/main"]);
    assert_eq!(report.errors.len(), 1, "{report:?}");
    assert_eq!(w.take_record_writes(), 1);
    let stored = w.stored().await;
    assert_eq!(stored.last_synced.get("refs/heads/b11"), Some(&pulled));
    assert_eq!(stored.last_synced.get("refs/heads/agreed"), Some(&w.base));
    assert_eq!(
        stored.ref_status.get("refs/heads/main"),
        Some(&access::RefSyncStatus::Diverged)
    );
    assert!(matches!(
        stored.ref_status.get("refs/heads/dir/new"),
        Some(access::RefSyncStatus::Error(_))
    ));

    w.sync().await;
    assert_eq!(w.take_record_writes(), 0, "nothing changed since");
}

#[tokio::test]
async fn a_pulled_tag_never_becomes_head() {
    let w = World::new().await;
    git(&w.target, &["update-ref", "-d", "refs/heads/main"]).await;
    git(&w.target, &["update-ref", "refs/tags/v1", &w.base]).await;
    w.edit_manifest(|m| *m = Manifest::default()).await;

    assert_eq!(w.sync().await.pulled, 1);
    assert_eq!(w.manifest().await.head, None);

    w.forge_gets(&["refs/heads/dev"], "dev\n").await;
    assert_eq!(w.sync().await.pulled, 1);
    assert_eq!(w.manifest().await.head.as_deref(), Some("refs/heads/dev"));
}

#[tokio::test]
async fn a_head_left_on_a_tag_moves_to_the_next_branch_pulled() {
    let w = World::new().await;
    let base = w.base.clone();
    w.edit_manifest(|m| {
        m.refs = [("refs/tags/v1".to_string(), base)].into();
        m.head = Some("refs/tags/v1".to_string());
    })
    .await;
    git(&w.target, &["update-ref", "-d", "refs/heads/main"]).await;
    w.forge_gets(&["refs/heads/dev"], "dev\n").await;

    assert_eq!(w.sync().await.pulled, 1);

    assert_eq!(w.manifest().await.head.as_deref(), Some("refs/heads/dev"));
}

/// A ref name of 200 characters, for reaching size limits with few refs.
fn long_name(kind: &str, i: usize) -> String {
    let name = format!("refs/{kind}/{i:04}");
    // Several components: no filesystem takes 200 characters in one.
    let padding = "/pppppppppppppppppppppppp".repeat(8);
    format!("{name}{}", &padding[..200 - name.len()])
}

async fn create_refs(git_dir: &Path, names: impl Iterator<Item = String>, sha: &str) {
    let names: Vec<String> = names.collect();
    for chunk in names.chunks(100) {
        let refspecs: Vec<String> = chunk.iter().map(|name| format!("{sha}:{name}")).collect();
        let dir = git_dir.to_string_lossy();
        let mut args = vec!["push", "-q", &*dir];
        args.extend(refspecs.iter().map(String::as_str));
        git(git_dir, &args).await;
    }
}

#[tokio::test]
async fn refs_past_the_manifest_size_limit_fail_alone() {
    let w = World::new().await;
    // 245 bytes a ref: a little over a thousand leave room for a few more.
    let base = w.base.clone();
    w.edit_manifest(|m| {
        m.refs
            .extend((0..1065).map(|i| (long_name("heads/local", i), base.clone())));
    })
    .await;
    let pulled = w.forge_gets(&["refs/heads/main", "refs/heads/new"], "pulled\n").await;
    create_refs(&w.target, (0..20).map(|i| long_name("tags", i)), &w.base).await;
    w.take_writes();

    let report = w.sync().await;

    assert_eq!(w.holds("refs/heads/main").await, Some(pulled.clone()));
    assert_eq!(w.holds("refs/heads/new").await, Some(pulled));
    assert!(report.pulled > 2, "the tags that fit land too: {report:?}");
    assert_eq!(report.pulled + report.errors.len(), 22);
    assert!(!report.errors.is_empty(), "{report:?}");
    for (name, error) in &report.errors {
        assert!(name.starts_with("refs/tags/"), "{name}");
        assert!(error.contains("limit"), "{error}");
        assert_eq!(w.holds(name).await, None);
    }
    assert_eq!(w.take_writes(), ["pack", "manifest"]);
    w.assert_bucket_is_whole().await;

    let again = w.sync().await;
    assert_eq!(again.pulled, 0);
    assert_eq!(again.errors, report.errors);
    assert!(w.take_writes().is_empty(), "nothing fits, so nothing is uploaded");
}

/// The record holds each ref's name twice, so it fills up before the manifest.
#[tokio::test]
async fn a_mirror_record_that_cannot_hold_every_ref_keeps_what_fits() {
    let w = World::new().await;
    create_refs(&w.target, (0..800).map(|i| long_name("tags", i)), &w.base).await;

    let report = w.sync().await;

    assert_eq!(report.pulled, 800);
    let stored = w.stored().await;
    assert!(stored.last_synced.len() > 400, "{}", stored.last_synced.len());
    let pulled = w.manifest().await.refs;
    let missing: Vec<&String> = pulled
        .keys()
        .filter(|name| !stored.last_synced.contains_key(*name))
        .collect();
    assert_eq!(report.unrecorded.iter().collect::<Vec<_>>(), missing);
    assert!(report.failure_summary().unwrap().contains(missing[0].as_str()));
    access::set_mirror_error(
        w.ctx.backend().as_ref(),
        &w.ctx.cipher,
        &w.repo.uid,
        &w.mirror_id,
        Some("e".repeat(500)),
    )
    .await
    .expect("the mirror's own state still has room");
}

#[tokio::test]
async fn a_branch_recorded_in_sync_but_never_stored_is_stored_not_deleted() {
    let w = World::new().await;
    w.configure(|m| {
        m.direction = access::SyncDirection::Bidirectional;
        m.deletions = access::RefDeletionMode::Auto;
    })
    .await;
    let pulled = w.forge_gets(&["refs/heads/main", "refs/heads/lost"], "pulled\n").await;
    w.pulled_but_never_stored("refs/heads/lost", &pulled).await;
    w.pulled_but_never_stored("refs/heads/main", &pulled).await;
    // A run that finds them and can't write them must not leave them looking
    // deleted here to the next one.
    *w.watched.trap.lock().unwrap() = Some(Trap::Fails);
    let failed = w.sync().await;
    assert_eq!(failed.errors.len(), 2, "{failed:?}");

    let report = w.sync().await;

    assert_eq!(report.failure_summary(), None);
    assert!(report.deletions_applied.is_empty(), "{report:?}");
    for name in ["refs/heads/lost", "refs/heads/main"] {
        assert_eq!(w.holds(name).await, Some(pulled.clone()), "{name}");
        assert_eq!(w.forge_holds(name).await, Some(pulled.clone()), "{name}");
        assert_eq!(w.stored().await.last_synced.get(name), Some(&pulled), "{name}");
    }
    w.assert_bucket_is_whole().await;
}

#[tokio::test]
async fn an_unsaved_ref_is_found_when_another_host_pushes_as_the_sweep_starts() {
    let w = World::new().await;
    w.configure(|m| {
        m.direction = access::SyncDirection::Bidirectional;
        m.deletions = access::RefDeletionMode::Auto;
    })
    .await;
    let pulled = w.forge_gets(&[LOST], "pulled\n").await;
    w.pulled_but_never_stored(LOST, &pulled).await;
    let marker = w
        .ctx
        .mirrors_root
        .join(w.repo.uid.as_str())
        .join(".gitquarry-last-access");
    // Recent enough for a read not to write it again.
    let before = SystemTime::now() - Duration::from_secs(60);
    let file = std::fs::File::options().write(true).open(&marker).unwrap();
    file.set_modified(before).unwrap();
    let repo = w.other_host.resolve_repo("alice/source").await.unwrap().unwrap();
    let mut manifest = w.manifest().await;
    manifest.refs.insert("refs/heads/other".to_string(), w.base.clone());
    *w.watched.once_opened.lock().unwrap() = Some(RaceOnceOpened {
        before: modified(&marker),
        marker,
        repo,
        manifest,
    });

    w.sync().await;
    assert!(w.watched.once_opened.lock().unwrap().is_none(), "nobody pushed");
    let report = w.sync().await;

    assert_eq!(report.failure_summary(), None);
    assert!(report.deletions_applied.is_empty(), "{report:?}");
    assert_eq!(w.forge_holds(LOST).await, Some(pulled.clone()));
    assert_eq!(w.holds(LOST).await, Some(pulled));
    assert_eq!(w.holds("refs/heads/other").await, Some(w.base.clone()));
    w.assert_bucket_is_whole().await;
}

#[tokio::test]
async fn a_tag_move_recorded_in_sync_but_never_stored_is_not_undone_on_the_forge() {
    let w = World::new().await;
    w.configure(|m| {
        m.direction = access::SyncDirection::Bidirectional;
        m.move_tags = true;
    })
    .await;
    git(&w.target, &["update-ref", "refs/tags/v1", &w.base]).await;
    w.sync().await;
    let moved = w.commit("moved\n").await;
    git(
        w.work.path(),
        &[
            "push",
            "-qf",
            &w.target.to_string_lossy(),
            &format!("{moved}:refs/tags/v1"),
        ],
    )
    .await;
    w.pulled_but_never_stored("refs/tags/v1", &moved).await;

    let report = w.sync().await;

    assert_eq!(report.failure_summary(), None);
    assert_eq!(w.forge_holds("refs/tags/v1").await, Some(moved.clone()));
    assert_eq!(w.holds("refs/tags/v1").await, Some(moved));
    w.assert_bucket_is_whole().await;
}

const LOST: &str = "refs/heads/lost";

#[tokio::test]
async fn a_failed_pull_of_an_unsaved_ref_never_has_the_next_mirror_delete_it() {
    let w = World::new().await;
    let pulled = w.forge_gets(&[LOST], "pulled\n").await;
    w.pulled_but_never_stored(LOST, &pulled).await;
    w.store_local(|_| {}).await;
    let (_, second) = w.second_mirror(&[("refs/heads/main", &w.base), (LOST, &pulled)]).await;
    // Only the first mirror's write: the second one starts from a served
    // mirror the first one already took the ref out of.
    *w.watched.trap.lock().unwrap() = Some(Trap::Fails);

    w.sweep().await;

    assert_eq!(ref_of(&second, LOST).await, Some(pulled.clone()));
    assert_eq!(w.holds(LOST).await, Some(pulled));
    w.assert_bucket_is_whole().await;
}

#[tokio::test]
async fn sync_now_runs_with_the_mirror_as_stored_not_as_the_page_read_it() {
    let w = World::new().await;
    git(&w.target, &["update-ref", LOST, &w.base]).await;
    w.store_local(|m| {
        m.direction = access::SyncDirection::Bidirectional;
        m.deletions = access::RefDeletionMode::Auto;
        m.last_synced.insert(LOST.to_string(), w.base.clone());
    })
    .await;
    let as_read = w.stored().await;
    w.store_local(|m| m.deletions = access::RefDeletionMode::Off).await;

    sync_one_mirror_now(&w.ctx, &w.repo, &as_read).await.unwrap();

    assert_eq!(w.forge_holds(LOST).await, Some(w.base.clone()));
}

#[tokio::test]
async fn an_unsaved_ref_only_a_later_mirror_tracks_survives_an_earlier_mirrors_write() {
    for direction in [access::SyncDirection::PullOnly, access::SyncDirection::Bidirectional] {
        let w = World::new().await;
        let pulled = w.forge_gets(&[LOST], "pulled\n").await;
        w.pulled_but_never_stored(LOST, &pulled).await;
        let (second_id, second) = w.second_mirror(&[("refs/heads/main", &w.base), (LOST, &pulled)]).await;
        git(&w.target, &["update-ref", "-d", LOST]).await;
        w.store_local(|m| {
            m.direction = direction;
            m.last_synced.remove(LOST);
        })
        .await;
        let new = w.forge_gets(&["refs/heads/new"], "new\n").await;

        w.sweep().await;

        assert_eq!(w.holds("refs/heads/new").await, Some(new));
        assert_eq!(ref_of(&second, LOST).await, Some(pulled.clone()), "{direction:?}");
        assert_eq!(w.holds(LOST).await, Some(pulled.clone()), "{direction:?}");
        let (second, _) = domain::get(&w.ctx, &w.repo.uid, &second_id).await.unwrap().unwrap();
        assert_eq!(second.last_synced.get(LOST), Some(&pulled), "{direction:?}");
        // Pushing what the bucket doesn't have would leave the first forge
        // with a ref that reads as deleted here once it is dropped.
        assert_eq!(w.forge_holds(LOST).await, None, "{direction:?}");
        assert_eq!(w.stored().await.last_synced.get(LOST), None, "{direction:?}");
        w.assert_bucket_is_whole().await;
    }
}

#[tokio::test]
async fn a_push_only_mirror_never_records_an_unsaved_ref() {
    let w = World::new().await;
    let pulled = w.forge_gets(&[LOST], "pulled\n").await;
    w.pulled_but_never_stored(LOST, &pulled).await;
    w.configure(|m| m.direction = access::SyncDirection::PushOnly).await;

    w.sync().await;

    assert_eq!(w.stored().await.last_synced.get(LOST), None);
}

#[tokio::test]
async fn an_unsaved_ref_last_synced_at_an_older_sha_is_stored_too() {
    let w = World::new().await;
    let pulled = w.forge_gets(&[LOST], "pulled\n").await;
    w.pulled_but_never_stored(LOST, &pulled).await;
    w.configure(|m| {
        m.last_synced.insert(LOST.to_string(), w.base.clone());
    })
    .await;

    let report = w.sync().await;

    assert!(report.deleted.is_empty(), "{report:?}");
    assert_eq!(w.holds(LOST).await, Some(pulled));
    w.assert_bucket_is_whole().await;
}

#[tokio::test]
async fn unsaved_commits_the_forge_force_pushed_away_are_reported_not_discarded() {
    let w = World::new().await;
    let unsaved = w.forge_gets(&[LOST], "pulled\n").await;
    w.pulled_but_never_stored(LOST, &unsaved).await;
    let rewritten = w.commit("rewritten\n").await;
    git(
        w.work.path(),
        &[
            "push",
            "-qf",
            &w.target.to_string_lossy(),
            &format!("{rewritten}:{LOST}"),
        ],
    )
    .await;

    let report = w.sync().await;

    assert_eq!(report.diverged, [LOST]);
    assert_eq!(w.holds(LOST).await, None);
    let stored = w.stored().await;
    assert_eq!(stored.ref_status.get(LOST), Some(&access::RefSyncStatus::Diverged));
    assert_eq!(stored.last_synced.get(LOST), None);
    assert_eq!(kept(&w, LOST).await, std::slice::from_ref(&unsaved));
    let served = w.ctx.open_mirror(&w.repo).await.unwrap();
    assert_eq!(ref_of(&served.path, LOST).await, Some(unsaved));
}

/// The forge may have rewritten them to take a secret out, so no setting of the
/// mirror may push them back.
#[tokio::test]
async fn unsaved_commits_the_forge_rewrote_can_be_restored_and_are_never_pushed() {
    // One the bucket doesn't have, one it has at an older commit, and a tag.
    for name in [LOST, "refs/heads/main", "refs/tags/lost"] {
        let w = World::new().await;
        let held = w.holds(name).await;
        let unsaved = w.forge_gets(&[name], "pulled\n").await;
        w.pulled_but_never_stored(name, &unsaved).await;
        let rewritten = w.commit("rewritten\n").await;
        let target = w.target.to_string_lossy();
        git(w.work.path(), &["push", "-qf", &target, &format!("{rewritten}:{name}")]).await;
        w.configure(|m| {
            m.direction = access::SyncDirection::Bidirectional;
            m.deletions = access::RefDeletionMode::Auto;
            m.move_tags = true;
            m.on_diverge.branches = access::OnDiverge::LocalWins;
            m.on_diverge.tags = access::OnDiverge::LocalWins;
        })
        .await;

        w.sync().await;
        w.sync().await;

        assert_eq!(kept(&w, name).await, std::slice::from_ref(&unsaved), "{name}: once");
        assert_eq!(w.holds(name).await, held, "{name}");
        assert_eq!(w.forge_holds(name).await, Some(rewritten.clone()), "{name}");

        another_ref_is_written(&w).await;
        w.sync().await;
        w.sync().await;

        assert_eq!(w.forge_holds(name).await, Some(rewritten.clone()), "{name}");
        assert_eq!(w.holds(name).await, Some(rewritten), "{name}: the forge's");
        w.edit_manifest(|m| {
            m.refs.remove(name);
        })
        .await;
        restore(&w, &w.other_host, name).await;
        assert_eq!(w.holds(name).await, Some(unsaved), "{name}");
        w.assert_bucket_is_whole().await;
    }
}

/// `w`'s server right after a push of `main`: the hook stored it from a
/// process of its own, so for a while this one's cache still answers with the
/// manifest from before. Returns the pushed commit last.
async fn pushed_behind_the_cache(w: &World) -> (AppContext, ResolvedRepo, PathBuf, String) {
    let cached = AppContext {
        backend: Arc::new(s3db::CachedBackend::new(
            Arc::clone(&w.watched) as Arc<dyn Backend>,
            s3db::CacheConfig::default(),
        )),
        mirrors_root: w.ctx.mirrors_root.clone(),
        ..ctx_over(&w.other_host, w.root.path())
    };
    let repo = cached.resolve_repo("alice/source").await.unwrap().unwrap();
    let served = cached.open_mirror(&repo).await.unwrap().path.clone();
    let pushed = w.commit("pushed\n").await;
    git(w.work.path(), &["branch", "-f", "main"]).await;
    w.work.push(&w.repo, "refs/heads/main").await;
    git(
        &served,
        &["fetch", "-q", &w.work.path().to_string_lossy(), "+HEAD:refs/heads/main"],
    )
    .await;
    assert_eq!(
        repo.remote.get_manifest().await.unwrap().0.refs["refs/heads/main"],
        w.base
    );
    (cached, repo, served, pushed)
}

#[tokio::test]
async fn a_branch_just_pushed_here_is_pulled_when_the_forge_is_ahead_of_it() {
    let w = World::new().await;
    let (cached, repo, _, pushed) = pushed_behind_the_cache(&w).await;
    let ahead = w.work.commit(&[("f.txt", "ahead\n")], "ahead\n").await;
    assert_eq!(git(w.work.path(), &["rev-parse", "HEAD^"]).await, pushed);
    git(
        w.work.path(),
        &[
            "push",
            "-q",
            &w.target.to_string_lossy(),
            &format!("{ahead}:refs/heads/main"),
        ],
    )
    .await;
    let mut mirror = w.stored().await;
    mirror.remote_url = w.target.to_string_lossy().to_string();
    w.take_writes();

    let report = sync_mirror_once(&cached, &repo, &mirror, SyncTrigger::Sweep)
        .await
        .unwrap();

    assert_eq!(report.failure_summary(), None);
    assert_eq!(w.holds("refs/heads/main").await, Some(ahead));
    assert_eq!(w.take_writes().iter().filter(|kind| **kind == "pack").count(), 1);
    w.assert_bucket_is_whole().await;
}

#[tokio::test]
async fn a_push_the_cache_does_not_know_of_yet_is_not_rolled_back() {
    let w = World::new().await;
    w.configure(|m| m.direction = access::SyncDirection::Bidirectional)
        .await;
    let (cached, repo, served, pushed) = pushed_behind_the_cache(&w).await;
    let mut mirror = w.stored().await;
    mirror.remote_url = w.target.to_string_lossy().to_string();

    let report = sync_mirror_once(&cached, &repo, &mirror, SyncTrigger::Sweep)
        .await
        .unwrap();

    assert_eq!(report.failure_summary(), None);
    assert_eq!(ref_of(&served, "refs/heads/main").await, Some(pushed.clone()));
    assert_eq!(w.forge_holds("refs/heads/main").await, Some(pushed));
}

/// A mirror's record as a version before `deletions_ready` wrote it.
fn as_older_version_wrote(mirror: &access::ExternalMirror) -> serde_json::Value {
    let mut record = serde_json::to_value(mirror).unwrap();
    record.as_object_mut().unwrap().remove("deletions_ready");
    record
}

#[tokio::test]
async fn the_preview_after_upgrading_leaves_out_what_the_first_sweep_will_not_delete() {
    let w = World::new().await;
    git(&w.target, &["update-ref", LOST, &w.base]).await;
    w.store_local(|m| {
        m.direction = access::SyncDirection::PushOnly;
        m.deletions = access::RefDeletionMode::Auto;
        m.last_synced.insert(LOST.to_string(), w.base.clone());
    })
    .await;
    let current = w.stored().await;

    for (record, planned) in [
        (as_older_version_wrote(&current), 0),
        (serde_json::to_value(&current).unwrap(), 1),
    ] {
        w.store(&w.mirror_id, &record).await;
        let preview = deletion::preview_deletions(&w.ctx, &w.repo.uid, &w.mirror_id)
            .await
            .unwrap();
        assert_eq!(preview.plan.candidates.len(), planned, "{preview:?}");
    }
}

/// Pulled by an older version, never stored, and already dropped from the
/// served mirror: only `last_synced` remembers it, as it would of a branch
/// deleted here.
#[tokio::test]
async fn the_first_sweep_after_upgrading_deletes_nothing() {
    for direction in [access::SyncDirection::PushOnly, access::SyncDirection::Bidirectional] {
        for deletions in [access::RefDeletionMode::Auto, access::RefDeletionMode::Confirm] {
            let case = format!("{direction:?} {deletions:?}");
            let w = World::new().await;
            let gone = "refs/heads/gone";
            let lost = w.forge_gets(&[LOST], "pulled\n").await;
            w.edit_manifest(|m| {
                m.refs.insert(gone.to_string(), w.base.clone());
            })
            .await;
            w.store_local(|m| {
                m.direction = direction;
                m.deletions = deletions;
                m.last_synced.insert(LOST.to_string(), lost.clone());
                m.last_synced.insert(gone.to_string(), w.base.clone());
            })
            .await;
            let older = as_older_version_wrote(&w.stored().await);
            w.store(&w.mirror_id, &older).await;

            // Before serving a request nothing is deleted anyway, so it is no
            // first sweep.
            sync_repo_mirrors(&w.ctx, &w.repo, SyncTrigger::PreServe).await.unwrap();
            w.sweep().await;

            assert_eq!(w.forge_holds(LOST).await, Some(lost.clone()), "{case}");
            assert_eq!(w.holds(gone).await, Some(w.base.clone()), "{case}");

            w.sweep().await;

            assert_eq!(w.forge_holds(LOST).await, Some(lost.clone()), "{case}");
            let queue = deletion::list_pending(&w.ctx, &w.repo.uid, &w.mirror_id).await.unwrap();
            assert!(queue.iter().all(|e| e.ref_name != LOST), "{case}: {queue:?}");
            if direction == access::SyncDirection::Bidirectional {
                assert_eq!(w.holds(LOST).await, Some(lost.clone()), "{case}");
                let kept = (deletions == access::RefDeletionMode::Confirm).then(|| w.base.clone());
                assert_eq!(
                    w.holds(gone).await,
                    kept,
                    "{case}: deletions work from the second sweep on"
                );
            }
        }
    }
}

/// Writes a manifest that says nothing about `LOST`, as any push would: the
/// served mirror then drops every ref the bucket doesn't have.
async fn another_ref_is_written(w: &World) {
    let base = w.base.clone();
    w.edit_manifest(|m| {
        m.refs.insert("refs/heads/other".to_string(), base);
    })
    .await;
}

/// The shas of `name` that a user can still get back, as records of
/// deletions here.
async fn kept(w: &World, name: &str) -> Vec<String> {
    deletion::list_pending(&w.ctx, &w.repo.uid, &w.mirror_id)
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.ref_name == name && r.status == deletion::PendingStatus::Applied)
        .map(|r| r.expected_sha)
        .collect()
}

/// Restores `name` from its record as `host` sees the repo.
async fn restore(w: &World, host: &AppContext, name: &str) {
    restore_as(w, host, name, None).await;
}

async fn restore_as(w: &World, host: &AppContext, name: &str, new_name: Option<&str>) {
    let new_name = new_name.map(|name| name.parse().unwrap());
    let repo = host.resolve_repo("alice/source").await.unwrap().unwrap();
    let request = deletion::RestoreRequest {
        side: deletion::DeletionSide::Local,
        ref_name: name,
        expected_sha: None,
        new_name: new_name.as_ref(),
    };
    deletion::restore_deleted_ref(host, &repo, &w.stored().await, request, "alice")
        .await
        .unwrap();
}

#[tokio::test]
async fn unsaved_commits_of_a_branch_the_forge_deleted_can_be_restored() {
    for direction in [access::SyncDirection::PullOnly, access::SyncDirection::Bidirectional] {
        let w = World::new().await;
        let unsaved = w.forge_gets(&[LOST], "pulled\n").await;
        w.pulled_but_never_stored(LOST, &unsaved).await;
        git(&w.target, &["update-ref", "-d", LOST]).await;
        w.configure(|m| m.direction = direction).await;
        // In line with the manifest before the commits get to the bucket.
        drop(w.other_host.open_mirror(&w.repo).await.unwrap());

        w.sync().await;
        w.sync().await;

        assert_eq!(
            kept(&w, LOST).await,
            std::slice::from_ref(&unsaved),
            "{direction:?}: once"
        );
        restore(&w, &w.other_host, LOST).await;
        assert_eq!(w.holds(LOST).await, Some(unsaved), "{direction:?}");
        w.assert_bucket_is_whole().await;
    }
}

/// A ref restored from such a record would name objects only the served mirror
/// has.
#[tokio::test]
async fn unsaved_commits_whose_upload_failed_are_not_restorable_until_the_next_run() {
    let w = World::new().await;
    let unsaved = w.forge_gets(&[LOST], "pulled\n").await;
    w.pulled_but_never_stored(LOST, &unsaved).await;
    git(&w.target, &["update-ref", "-d", LOST]).await;
    let restorable = async || {
        let mirror = w.stored().await;
        let records = deletion::list_pending(&w.ctx, &w.repo.uid, &w.mirror_id).await.unwrap();
        records
            .iter()
            .map(|r| deletion::restorable(&mirror, r))
            .collect::<Vec<_>>()
    };

    w.watched.refuses_packs.store(true, Ordering::Relaxed);
    w.sync().await;
    assert_eq!(restorable().await, [false]);

    w.watched.refuses_packs.store(false, Ordering::Relaxed);
    w.sync().await;
    assert_eq!(restorable().await, [true]);
    restore(&w, &w.ctx, LOST).await;
    assert_eq!(w.holds(LOST).await, Some(unsaved));
    w.assert_bucket_is_whole().await;
}

#[tokio::test]
async fn keeping_unsaved_commits_across_a_purge_leaves_nothing_of_the_repo() {
    let w = World::new().await;
    let unsaved = w.forge_gets(&[LOST], "pulled\n").await;
    w.pulled_but_never_stored(LOST, &unsaved).await;
    git(&w.target, &["update-ref", "-d", LOST]).await;
    let mut mirror = w.stored().await;
    mirror.remote_url = w.target.to_string_lossy().to_string();
    let repo = w.other_host.resolve_repo("alice/source").await.unwrap().unwrap();
    *w.watched.purged_before_a_pack.lock().unwrap() = Some(repo);

    let synced = sync_mirror_once(&w.ctx, &w.repo, &mirror, SyncTrigger::Sweep).await;

    assert!(
        w.watched.purged_before_a_pack.lock().unwrap().is_none(),
        "nothing was uploaded"
    );
    let prefix = format!("repos/{}/", w.repo.uid);
    let left = w.other_host.backend.list_prefix(&prefix).await.unwrap();
    assert_eq!(left, [], "{synced:?}");
}

#[tokio::test]
async fn kept_commits_are_never_pushed_to_the_forge() {
    let w = World::new().await;
    let unsaved = w.forge_gets(&[LOST], "pulled\n").await;
    w.pulled_but_never_stored(LOST, &unsaved).await;
    git(&w.target, &["update-ref", "-d", LOST]).await;
    w.configure(|m| {
        m.direction = access::SyncDirection::Bidirectional;
        m.deletions = access::RefDeletionMode::Auto;
        m.on_diverge.branches = access::OnDiverge::LocalWins;
    })
    .await;

    w.sync().await;
    another_ref_is_written(&w).await;
    w.sync().await;
    w.sync().await;

    assert_eq!(kept(&w, LOST).await, [unsaved]);
    assert_eq!(w.holds(LOST).await, None);
    assert_eq!(w.forge_holds(LOST).await, None);
    assert_eq!(w.forge_holds("refs/heads/other").await, Some(w.base.clone()));
}

#[tokio::test]
async fn an_unsaved_tag_the_bucket_has_elsewhere_can_be_restored() {
    let w = World::new().await;
    let tag = "refs/tags/v1";
    git(&w.target, &["update-ref", tag, &w.base]).await;
    w.sync().await;
    let unsaved = w.commit("moved\n").await;
    let again = w.commit("moved again\n").await;
    let target = w.target.to_string_lossy().to_string();
    git(w.work.path(), &["push", "-qf", &target, &format!("{unsaved}:{tag}")]).await;
    w.pulled_but_never_stored(tag, &unsaved).await;
    git(w.work.path(), &["push", "-qf", &target, &format!("{again}:{tag}")]).await;

    w.sync().await;

    assert_eq!(w.holds(tag).await, Some(w.base.clone()), "the bucket's tag stays");
    assert_eq!(kept(&w, tag).await, std::slice::from_ref(&unsaved));
    w.edit_manifest(|m| {
        m.refs.remove(tag);
    })
    .await;
    restore(&w, &w.ctx, tag).await;
    assert_eq!(w.holds(tag).await, Some(unsaved));
    w.assert_bucket_is_whole().await;
}

#[tokio::test]
async fn unsaved_commits_only_a_later_mirror_tracks_outlive_an_earlier_mirrors_write() {
    let w = World::new().await;
    let unsaved = w.forge_gets(&[LOST], "pulled\n").await;
    w.pulled_but_never_stored(LOST, &unsaved).await;
    let (_, second) = w.second_mirror(&[("refs/heads/main", &w.base), (LOST, &unsaved)]).await;
    // Nobody but the served mirror has them any more.
    let rewritten = w.commit("rewritten\n").await;
    let second_url = second.to_string_lossy().to_string();
    git(
        w.work.path(),
        &["push", "-qf", &second_url, &format!("{rewritten}:{LOST}")],
    )
    .await;
    w.store_local(|m| {
        m.branch_patterns = ["main".to_string(), "new".to_string()].into();
    })
    .await;
    let new = w.forge_gets(&["refs/heads/new"], "new\n").await;

    w.sweep().await;

    assert_eq!(w.holds("refs/heads/new").await, Some(new));
    assert_eq!(kept(&w, LOST).await, [unsaved]);
    assert_eq!(ref_of(&second, LOST).await, Some(rewritten));
}

/// What the server wires in, without the sync.
struct KeepsUnsaved;

#[async_trait::async_trait]
impl MirrorSyncHook for KeepsUnsaved {
    async fn sync_before_serving(&self, _: &AppContext, _: &ResolvedRepo) {}
    async fn keep_unsaved_refs(&self, ctx: &AppContext, repo: &ResolvedRepo, bare_repo: &Path, synced_to: &Manifest) {
        gitquarry_mirror_external::keep_unsaved_refs(ctx, repo, bare_repo, synced_to)
            .await
            .unwrap();
    }
}

/// A push, as the server takes one: the mirror opened to be written, and the
/// manifest written by the hook.
async fn a_push_lands(w: &mut World) {
    w.ctx.mirror_sync = Some(Arc::new(KeepsUnsaved));
    let _written = w.ctx.open_mirror(&w.repo).await.unwrap();
    another_ref_is_written(w).await;
}

#[tokio::test]
async fn an_unsaved_ref_outlives_a_push_that_lands_before_the_first_sync() {
    for deletions in [access::RefDeletionMode::Off, access::RefDeletionMode::Auto] {
        let mut w = World::new().await;
        w.configure(|m| {
            m.direction = access::SyncDirection::Bidirectional;
            m.deletions = deletions;
        })
        .await;
        let pulled = w.forge_gets(&[LOST], "pulled\n").await;
        w.pulled_but_never_stored(LOST, &pulled).await;
        let (second_id, _) = w.second_mirror(&[(LOST, &pulled)]).await;

        a_push_lands(&mut w).await;
        let report = w.sync().await;

        assert_eq!(report.failure_summary(), None, "{deletions:?}");
        assert!(report.deletions_applied.is_empty(), "{deletions:?}: {report:?}");
        assert_eq!(w.forge_holds(LOST).await, Some(pulled.clone()), "{deletions:?}");
        assert_eq!(w.holds(LOST).await, Some(pulled), "{deletions:?}");
        assert_eq!(w.holds("refs/heads/other").await, Some(w.base.clone()));
        // It would delete on its own forge what it takes for deleted here.
        let (second, _) = domain::get(&w.ctx, &w.repo.uid, &second_id).await.unwrap().unwrap();
        assert_eq!(second.last_synced.get(LOST), None, "{deletions:?}");
        w.assert_bucket_is_whole().await;
    }
}

#[tokio::test]
async fn unsaved_commits_the_forge_lost_can_be_restored_after_a_push_before_the_first_sync() {
    let mut w = World::new().await;
    // One the bucket doesn't have, and one it has at an older commit.
    let main = "refs/heads/main";
    let unsaved = w.forge_gets(&[LOST, main], "pulled\n").await;
    for name in [LOST, main] {
        w.pulled_but_never_stored(name, &unsaved).await;
    }
    git(&w.target, &["update-ref", "-d", LOST]).await;
    git(&w.target, &["update-ref", main, &w.base]).await;

    a_push_lands(&mut w).await;
    a_push_lands(&mut w).await;
    w.sync().await;

    for name in [LOST, main] {
        assert_eq!(kept(&w, name).await, std::slice::from_ref(&unsaved), "{name}: once");
    }
    restore(&w, &w.other_host, LOST).await;
    assert_eq!(w.holds(LOST).await.as_ref(), Some(&unsaved));
    let rescued = "refs/heads/rescued";
    restore_as(&w, &w.other_host, main, Some(rescued)).await;
    assert_eq!(w.holds(rescued).await, Some(unsaved));
    assert_eq!(w.holds(main).await, Some(w.base.clone()), "main stays as it was");
    w.assert_bucket_is_whole().await;
}

/// The cache of the process that serves it still answers with the manifest from
/// before the push.
#[tokio::test]
async fn a_push_the_cache_has_not_seen_is_not_kept_as_an_unsaved_ref() {
    let w = World::new().await;
    let (mut host, repo, _, _) = pushed_behind_the_cache(&w).await;
    host.mirror_sync = Some(Arc::new(KeepsUnsaved));

    drop(host.open_mirror(&repo).await.unwrap());

    assert!(kept(&w, "refs/heads/main").await.is_empty());
    assert_eq!(w.stored().await.last_synced.get("refs/heads/main"), Some(&w.base));
}

/// The sync before serving a clone is dropped after a few seconds, here while
/// the forge is still taking the second push.
#[tokio::test]
async fn a_sync_cut_short_remembers_the_push_it_had_made() {
    use std::os::unix::fs::PermissionsExt;
    const FIRST: &str = "refs/heads/a";
    const SECOND: &str = "refs/heads/b";
    let w = World::new().await;
    w.configure(|m| m.direction = access::SyncDirection::Bidirectional)
        .await;
    w.edit_manifest(|m| {
        for name in [FIRST, SECOND] {
            m.refs.insert(name.to_string(), w.base.clone());
        }
    })
    .await;
    let reached = w.root.path().join("second-push");
    let hook = w.target.join("hooks/update");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\n[ \"$1\" = {SECOND} ] || exit 0\n: > '{}'\nexec sleep 60\n",
            reached.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut mirror = w.stored().await;
    mirror.remote_url = w.target.to_string_lossy().to_string();

    tokio::select! {
        report = sync_mirror_once(&w.ctx, &w.repo, &mirror, SyncTrigger::PreServe) => panic!("not cut: {report:?}"),
        () = async {
            while !reached.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        } => {}
    }

    assert_eq!(w.forge_holds(FIRST).await, Some(w.base.clone()));
    for _ in 0..200 {
        let stored = w.stored().await;
        if stored.last_synced.get(FIRST) == Some(&w.base) {
            assert_eq!(stored.last_synced.get(SECOND), None);
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the push of {FIRST} was forgotten");
}

/// Drops a sync before serving a clone while a git writing the refs of the
/// served mirror is in `state` of its transaction, then lets that git go on.
async fn cut_while_writing_refs(w: &World, state: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let served = w.ctx.open_mirror(&w.repo).await.unwrap().path.clone();
    let (reached, go) = (w.root.path().join("reached"), w.root.path().join("go"));
    let hook = served.join("hooks/reference-transaction");
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\n[ \"$1\" = {state} ] || exit 0\n: > '{}'\nwhile [ ! -e '{}' ]; do sleep 0.05; done\n",
            reached.display(),
            go.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut mirror = w.stored().await;
    mirror.remote_url = w.target.to_string_lossy().to_string();

    tokio::select! {
        report = sync_mirror_once(&w.ctx, &w.repo, &mirror, SyncTrigger::PreServe) => panic!("not cut: {report:?}"),
        () = async {
            while !reached.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        } => {}
    }
    std::fs::write(go, "").unwrap();
    served
}

/// A git killed there leaves the ref locked, and nothing removes the lock while
/// the manifest stays as it is.
#[tokio::test]
async fn a_sync_cut_while_it_asks_git_about_a_pull_leaves_no_lock() {
    let w = World::new().await;
    w.forge_gets(&["refs/heads/new"], "new\n").await;

    let served = cut_while_writing_refs(&w, "prepared").await;

    let lock = served.join("refs/heads/new.lock");
    for _ in 0..100 {
        if !lock.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the ref stays locked");
}

/// Unrecorded, one deleted on either side before the next sync would come back
/// from the other.
#[tokio::test]
async fn a_sync_cut_after_the_manifest_remembers_what_it_pulled() {
    const PULLED: &str = "refs/heads/new";
    let w = World::new().await;
    let sha = w.forge_gets(&[PULLED], "new\n").await;

    cut_while_writing_refs(&w, "committed").await;

    assert_eq!(w.holds(PULLED).await.as_ref(), Some(&sha));
    for _ in 0..200 {
        if w.stored().await.last_synced.get(PULLED) == Some(&sha) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the pull was forgotten");
}

/// This test binary is run again as an account whose git config has git log
/// each of its runs: the sync's own must not read it, since it could as well
/// name hooks to run.
#[tokio::test]
async fn the_servers_git_config_does_not_reach_the_syncs_own_calls() {
    let home = tempfile::tempdir().unwrap();
    let log = home.path().join("runs");
    std::fs::write(
        home.path().join(".gitconfig"),
        format!("[trace2]\n\teventTarget = {}\n", log.display()),
    )
    .unwrap();

    let out = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "--ignored",
            "--nocapture",
            "engine_pull_batch::a_pull_with_a_config_that_logs",
        ])
        .env("HOME", home.path())
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .await
        .unwrap();

    let report = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && report.contains("1 passed"), "{report}");
    let runs = std::fs::read_to_string(log).unwrap();
    // `git push` of the test's own, so the log does work.
    assert!(runs.contains(r#""push""#), "{runs}");
    for own in [
        // Whether git would take a pulled ref.
        r#""update-ref","-z","--stdin""#,
        // The refs of the served mirror.
        r#""--format=%(refname)%09%(objectname)""#,
    ] {
        assert!(!runs.contains(own), "{own} read the account's config");
    }
}

#[tokio::test]
#[ignore = "run by the_servers_git_config_does_not_reach_the_syncs_own_calls, in the environment it sets"]
async fn a_pull_with_a_config_that_logs() {
    let w = World::new().await;
    let sha = w.forge_gets(&["refs/heads/new"], "new\n").await;
    assert_eq!(w.sync().await.pulled, 1);
    assert_eq!(w.holds("refs/heads/new").await, Some(sha));
}

/// A ref the full record has no room for comes back when it is deleted on one
/// side, so the mirror says which ones those are for as long as it lasts.
#[tokio::test]
async fn refs_missing_from_a_full_record_are_named_on_the_mirror() {
    let w = World::new().await;
    create_refs(&w.target, (0..800).map(|i| long_name("tags", i)), &w.base).await;
    w.store_local(|_| {}).await;

    w.sweep().await;
    w.sweep().await;

    let stored = w.stored().await;
    let Some(SyncNotice::RefsUnrecorded { refs }) = &stored.last_notice else {
        panic!("{:?} {:?}", stored.last_notice, stored.last_error);
    };
    assert!(!refs.items.is_empty());
    assert!(refs.items.iter().all(|name| !stored.last_synced.contains_key(name)));
    let left_out = w.manifest().await.refs.len() - stored.last_synced.len();
    assert_eq!(refs.items.len() + refs.more, left_out);

    let tags: Vec<String> = (0..800)
        .map(|i| long_name("tags", i).replace("refs/tags/", ""))
        .collect();
    for chunk in tags.chunks(100) {
        let mut args = vec!["tag", "-d"];
        args.extend(chunk.iter().map(String::as_str));
        git(&w.target, &args).await;
    }
    w.edit_manifest(|m| m.refs.retain(|name, _| !name.starts_with("refs/tags/")))
        .await;
    w.sweep().await;
    let stored = w.stored().await;
    assert_eq!((stored.last_error, stored.last_notice), (None, None));
}

/// A forge whose first branch by name isn't its default one.
async fn forge_with_default(w: &World, head: &str, branches: &[&str]) {
    w.edit_manifest(|m| *m = Manifest::default()).await;
    w.configure(|m| m.last_synced.clear()).await;
    git(&w.target, &["symbolic-ref", "HEAD", head]).await;
    git(&w.target, &["update-ref", "-d", "refs/heads/main"]).await;
    w.forge_gets(branches, "new\n").await;
}

#[tokio::test]
async fn the_first_pull_takes_the_forges_default_branch_as_head() {
    let w = World::new().await;
    forge_with_default(
        &w,
        "refs/heads/trunk",
        &["refs/heads/aaa", "refs/heads/trunk", "refs/heads/zzz"],
    )
    .await;

    assert_eq!(w.sync().await.pulled, 3);

    assert_eq!(w.manifest().await.head.as_deref(), Some("refs/heads/trunk"));
}

/// One run fetches the objects of 256 refs, by name. The others share one
/// commit, so only the default branch could be left waiting.
#[tokio::test]
async fn the_forges_default_branch_is_fetched_first_when_not_every_ref_fits_a_run() {
    let w = World::new().await;
    forge_with_default(&w, "refs/heads/trunk", &["refs/heads/trunk"]).await;
    let many = w.commit("many\n").await;
    let names = (0..260).map(|i| format!("refs/heads/a{i:03}"));
    git(
        w.work.path(),
        &[
            "push",
            "-q",
            &w.target.to_string_lossy(),
            &format!("{many}:refs/heads/a"),
        ],
    )
    .await;
    git(&w.target, &["update-ref", "-d", "refs/heads/a"]).await;
    create_refs(&w.target, names, &many).await;

    assert_eq!(w.sync().await.pulled, 261);

    assert_eq!(w.manifest().await.head.as_deref(), Some("refs/heads/trunk"));
}

/// The forge's default branch is one the mirror doesn't take, or the forge
/// names none.
#[tokio::test]
async fn without_the_forges_default_branch_head_is_the_first_one_pulled() {
    let w = World::new().await;
    forge_with_default(&w, "refs/heads/gone", &["refs/heads/bbb", "refs/heads/ccc"]).await;

    assert_eq!(w.sync().await.pulled, 2);

    assert_eq!(w.manifest().await.head.as_deref(), Some("refs/heads/bbb"));
}

#[tokio::test]
async fn a_head_already_chosen_here_is_not_the_forges_to_change() {
    let w = World::new().await;
    git(&w.target, &["symbolic-ref", "HEAD", "refs/heads/trunk"]).await;
    w.forge_gets(&["refs/heads/trunk"], "new\n").await;

    assert_eq!(w.sync().await.pulled, 1);

    assert_eq!(w.manifest().await.head.as_deref(), Some("refs/heads/main"));
}

/// What each sync raised, in order.
fn recorded_events(ctx: &AppContext) -> Arc<Mutex<Vec<RepoEvent>>> {
    let events = Arc::new(Mutex::new(Vec::new()));
    let recorder = Arc::clone(&events);
    ctx.events
        .register(Arc::new(move |event| recorder.lock().unwrap().push(event)));
    events
}

/// `Push` would put an entry in the audit log and call the webhooks.
#[tokio::test]
async fn a_pull_with_a_pack_says_so_and_is_not_announced_as_a_push() {
    let w = World::new().await;
    let events = recorded_events(&w.ctx);

    let new = w.forge_gets(&["refs/heads/new"], "new\n").await;
    w.sync().await;

    let raised = std::mem::take(&mut *events.lock().unwrap());
    assert!(
        matches!(raised.as_slice(), [RepoEvent::PacksPulled { repo_uid }] if *repo_uid == w.repo.uid),
        "{raised:?}"
    );

    // Its objects are here already, so no pack comes with it.
    git(&w.target, &["update-ref", "refs/heads/again", &new]).await;
    w.sync().await;
    assert_eq!(w.holds("refs/heads/again").await, Some(new));
    assert!(events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_repo_that_only_gets_pulls_is_repacked() {
    const AT_PACKS: usize = 3;
    let mut w = World::new().await;
    let ctx = Arc::new(ctx_over(&w.other_host, w.root.path()));
    ctx.events.register(gitquarry_core::maintenance::auto::consumer(
        Arc::clone(&ctx),
        AT_PACKS,
        gitquarry_mirror_external::kept_objects,
    ));
    w.ctx.events = ctx.events.clone();

    let mut pulled = Vec::new();
    for (name, packs) in [("refs/heads/a", 2), ("refs/heads/b", 1)] {
        pulled.push((name, w.forge_gets(&[name], name).await));
        w.sync().await;
        let settled = tokio::time::timeout(Duration::from_secs(60), async {
            while ctx.shutdown.in_flight().tasks > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        settled.await.expect("the automatic repack never ended");
        assert_eq!(w.repo.remote.list_pack_names().await.unwrap().len(), packs);
    }

    for (name, sha) in pulled {
        assert_eq!(w.holds(name).await, Some(sha));
    }
    w.assert_bucket_is_whole().await;
}

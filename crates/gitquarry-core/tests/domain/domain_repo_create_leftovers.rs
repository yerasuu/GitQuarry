//! A repo creation that fails, or that another one overtakes, leaves nothing
//! of its repo behind and never answers with one its name doesn't lead to.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::copy_slots::{CopySlot, TooManyCopies};
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas, settings};
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Work, ctx};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

/// What happens to the writes of a [`Faulty`] backend whose key and expected
/// etag its rule picks.
#[derive(Debug, Clone)]
enum Fault {
    Refuse,
    /// The first one waits: `reached` is notified, then `resume` lets it go on.
    Pause {
        reached: Arc<Notify>,
        resume: Arc<Notify>,
        done: Arc<std::sync::atomic::AtomicBool>,
    },
}

/// The real backend with a fault on some of its writes.
#[derive(Debug)]
struct Faulty {
    inner: Arc<dyn Backend>,
    rule: fn(&str, Option<&str>) -> bool,
    fault: Fault,
}

impl Faulty {
    async fn before_write(&self, key: &str, etag: Option<&str>) -> anyhow::Result<()> {
        if !(self.rule)(key, etag) {
            return Ok(());
        }
        match &self.fault {
            Fault::Refuse => anyhow::bail!("write of {key} refused"),
            Fault::Pause { reached, resume, done } => {
                if !done.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    reached.notify_one();
                    resume.notified().await;
                }
                Ok(())
            }
        }
    }
}

#[async_trait::async_trait]
impl Backend for Faulty {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.inner.get(key).await
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        self.before_write(key, expected_etag).await?;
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

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }

    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.before_write(key, None).await?;
        self.inner.put_stream(key, source).await
    }

    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

const NAME: &str = "alice/new";

fn alice() -> OwnerRef {
    OwnerRef::User("alice-uid".to_string().into())
}

#[derive(Debug, Clone, Copy)]
enum How {
    Create,
    Fork,
    Template,
}

const EVERY_WAY: [How; 3] = [How::Create, How::Fork, How::Template];

struct Lab {
    dir: tempfile::TempDir,
    healthy: AppContext,
    source: ResolvedRepo,
}

impl Lab {
    /// A bucket with one repo, `team/proj`: a template with a commit.
    async fn new() -> Lab {
        let dir = tempfile::tempdir().unwrap();
        let healthy = ctx(&dir.path().join("healthy"));
        let source = repo::create(&healthy, "team/proj", None, None, None, Visibility::Private)
            .await
            .unwrap()
            .unwrap();
        let work = Work::new().await;
        work.commit(&[("README.md", "hello\n")], "c").await;
        work.push(&source, "refs/heads/main").await;
        let (mut config, etag) = source.remote.get_repo_config().await.unwrap();
        config.is_template = true;
        let backend = healthy.backend();
        let _ = settings::put_repo_config(
            backend.as_ref(),
            source.uid.as_str(),
            &config,
            etag.as_deref(),
            &healthy.cipher,
        )
        .await
        .unwrap();
        Lab { dir, healthy, source }
    }

    /// Another instance over the same bucket, with `fault` on its writes.
    fn faulty(&self, name: &str, rule: fn(&str, Option<&str>) -> bool, fault: Fault) -> AppContext {
        AppContext {
            backend: Arc::new(Faulty {
                inner: Arc::clone(&self.healthy.backend),
                rule,
                fault,
            }),
            ..ctx(&self.dir.path().join(name))
        }
    }

    /// Another instance over the same bucket, reading through a cache.
    fn cached(&self) -> AppContext {
        AppContext {
            backend: Arc::new(s3db::CachedBackend::new(
                Arc::clone(&self.healthy.backend),
                s3db::CacheConfig::default(),
            )),
            ..ctx(&self.dir.path().join("cached"))
        }
    }

    async fn make(&self, ctx: &AppContext, how: How) -> anyhow::Result<Option<ResolvedRepo>> {
        let source = ResolvedRepo {
            uid: self.source.uid.clone(),
            remote: ctx.remote_for_uid(&self.source.uid),
        };
        match how {
            How::Create => repo::create(ctx, NAME, None, Some(alice()), None, Visibility::Private).await,
            How::Fork => repo::fork(ctx, &source, NAME, None, alice(), "alice", Locale::En).await,
            How::Template => repo::create_from_template(ctx, &source, NAME, None, alice(), "alice", Locale::En).await,
        }
    }

    /// The keys of every repo but the source.
    async fn others(&self) -> Vec<String> {
        let source = format!("repos/{}/", self.source.uid);
        let keys = self.healthy.backend.list_prefix("repos/").await.unwrap();
        keys.into_iter()
            .map(|(key, _)| key)
            .filter(|key| !key.starts_with(&source))
            .collect()
    }

    /// [`NAME`] leads to `winner`, stored whole and as the only new repo.
    async fn assert_only(&self, winner: &ResolvedRepo) {
        let named = self.healthy.resolve_repo(NAME).await.unwrap().unwrap();
        assert_eq!(named.uid, winner.uid);
        let (config, etag) = named.remote.get_repo_config().await.unwrap();
        assert!(etag.is_some() && named.remote.exists().await.unwrap());
        assert_eq!(config.full_name, NAME);
        assert_eq!(config.owner, Some(alice()));
        let prefix = format!("repos/{}/", winner.uid);
        assert!(self.others().await.iter().all(|key| key.starts_with(&prefix)));
        let owned = settings::list_owned_repo_uids(self.healthy.backend.as_ref(), &alice())
            .await
            .unwrap();
        assert_eq!(owned, std::slice::from_ref(&winner.uid));
    }
}

fn pause() -> (Fault, Arc<Notify>, Arc<Notify>) {
    let (reached, resume) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let fault = Fault::Pause {
        reached: Arc::clone(&reached),
        resume: Arc::clone(&resume),
        done: Arc::default(),
    };
    (fault, reached, resume)
}

async fn within<T>(what: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), what).await.unwrap()
}

/// Without its config a repo reads as a public one with no owner, and a copy
/// used to keep the source's name, owner and visibility.
#[tokio::test]
async fn a_creation_whose_config_cannot_be_written_leaves_nothing_behind() {
    let lab = Lab::new().await;
    let broken = lab.faulty("broken", |key, _| key.ends_with("/config.json"), Fault::Refuse);
    for how in EVERY_WAY {
        assert!(lab.make(&broken, how).await.is_err(), "{how:?}");
        assert_eq!(lab.others().await, Vec::<String>::new(), "{how:?}");
        assert!(lab.healthy.resolve_repo(NAME).await.unwrap().is_none(), "{how:?}");
    }
    let made = lab.make(&lab.healthy, How::Fork).await.unwrap().unwrap();
    lab.assert_only(&made).await;
}

#[tokio::test]
async fn a_copy_that_stops_half_way_leaves_nothing_behind() {
    let lab = Lab::new().await;
    let broken = lab.faulty("broken", |key, _| key.ends_with(".idx"), Fault::Refuse);
    for how in [How::Fork, How::Template] {
        assert!(lab.make(&broken, how).await.is_err(), "{how:?}");
        assert_eq!(lab.others().await, Vec::<String>::new(), "{how:?}");
        assert!(lab.healthy.resolve_repo(NAME).await.unwrap().is_none(), "{how:?}");
    }
}

/// The second create finds a claim with no repo behind it and takes it over,
/// so the first must not go on to answer with a repo the name doesn't reach.
#[tokio::test]
async fn a_creation_overtaken_before_its_manifest_answers_that_the_name_is_taken() {
    for how in EVERY_WAY {
        let lab = Lab::new().await;
        let (fault, reached, resume) = pause();
        let slow = lab.faulty("slow", |key, _| key.ends_with("/refs.json"), fault);
        let (first, second) = within(async {
            tokio::join!(lab.make(&slow, how), async {
                reached.notified().await;
                let second = lab.make(&lab.healthy, How::Create).await;
                resume.notify_one();
                second
            })
        })
        .await;
        assert!(first.unwrap().is_none(), "{how:?}");
        lab.assert_only(&second.unwrap().unwrap()).await;
    }
}

/// Someone who gives up on a slow copy and asks for it again gets told the name
/// is taken, and the copy under way is the one that ends up there.
#[tokio::test]
async fn a_retry_on_the_same_instance_leaves_the_creation_under_way_alone() {
    for how in EVERY_WAY {
        let lab = Lab::new().await;
        let (fault, reached, resume) = pause();
        let slow = lab.faulty("slow", |key, _| key.ends_with("/refs.json"), fault);
        let (first, retry) = within(async {
            tokio::join!(lab.make(&slow, how), async {
                reached.notified().await;
                let retry = lab.make(&slow, how).await;
                resume.notify_one();
                retry
            })
        })
        .await;
        assert!(retry.unwrap().is_none(), "{how:?}");
        lab.assert_only(&first.unwrap().unwrap()).await;
    }
}

#[tokio::test]
async fn a_move_does_not_take_the_name_of_a_creation_under_way() {
    let lab = Lab::new().await;
    let (fault, reached, resume) = pause();
    let slow = lab.faulty("slow", |key, _| key.ends_with("/refs.json"), fault);
    let source = ResolvedRepo {
        uid: lab.source.uid.clone(),
        remote: slow.remote_for_uid(&lab.source.uid),
    };
    let (first, moved) = within(async {
        tokio::join!(lab.make(&slow, How::Fork), async {
            reached.notified().await;
            let moved = repo::rename(&slow, &source, "team/proj", NAME, alice(), None, Locale::En).await;
            resume.notify_one();
            moved
        })
    })
    .await;
    assert!(moved.unwrap().is_none());
    lab.assert_only(&first.unwrap().unwrap()).await;
    let unmoved = lab.healthy.resolve_repo("team/proj").await.unwrap().unwrap();
    assert_eq!(unmoved.uid, lab.source.uid);
}

/// The other order: the second create saw no repo, but the first one's landed
/// before the second wrote over its claim.
#[tokio::test]
async fn a_takeover_decided_before_the_repo_existed_does_not_land_after_it() {
    for how in EVERY_WAY {
        let lab = Lab::new().await;
        let (fault, first_reached, first_resume) = pause();
        let slow = lab.faulty("slow", |key, _| key.ends_with("/refs.json"), fault);
        let (fault, second_reached, second_resume) = pause();
        let thief = lab.faulty(
            "thief",
            |key, etag| key.contains("/repo-name/") && etag.is_some(),
            fault,
        );
        let (first, second) = within(async {
            tokio::join!(
                async {
                    let first = lab.make(&slow, how).await;
                    second_resume.notify_one();
                    first
                },
                async {
                    first_reached.notified().await;
                    tokio::join!(lab.make(&thief, How::Create), async {
                        second_reached.notified().await;
                        first_resume.notify_one();
                    })
                    .0
                }
            )
        })
        .await;
        assert!(second.unwrap().is_none(), "{how:?}");
        lab.assert_only(&first.unwrap().unwrap()).await;
    }
}

/// By then the repo exists, and whoever found it may have pushed to it.
#[tokio::test]
async fn a_creation_that_cannot_confirm_its_name_keeps_the_repo() {
    for how in EVERY_WAY {
        let lab = Lab::new().await;
        let broken = lab.faulty(
            "broken",
            |key, etag| key.contains("/repo-name/") && etag.is_some(),
            Fault::Refuse,
        );
        assert!(lab.make(&broken, how).await.is_err(), "{how:?}");
        let kept = lab.healthy.resolve_repo(NAME).await.unwrap().unwrap();
        lab.assert_only(&kept).await;
    }
}

/// A read cache also remembers that a repo wasn't there, for longer than a
/// creation takes.
#[tokio::test]
async fn a_repo_another_process_just_finished_keeps_its_name_from_a_cached_absence() {
    let lab = Lab::new().await;
    let cached = lab.cached();
    let (fault, reached, resume) = pause();
    let slow = lab.faulty("slow", |key, _| key.ends_with("/refs.json"), fault);
    let (first, ()) = within(async {
        tokio::join!(lab.make(&slow, How::Fork), async {
            reached.notified().await;
            let key = lab.others().await.swap_remove(0);
            let uid = Uid::from(key.split('/').nth(1).unwrap().to_string());
            let (manifest, _) = cached.remote_for_uid(&uid).get_manifest().await.unwrap();
            assert!(manifest.refs.is_empty());
            resume.notify_one();
        })
    })
    .await;
    let first = first.unwrap().unwrap();

    assert!(lab.make(&cached, How::Create).await.unwrap().is_none());

    lab.assert_only(&first).await;
}

/// The slots `alice` has, taken at once or the test fails.
async fn both_slots(ctx: &AppContext) -> [CopySlot<'_>; 2] {
    let short = Duration::from_secs(5);
    let one = tokio::time::timeout(short, ctx.copy_slots.take("alice")).await;
    let two = tokio::time::timeout(short, ctx.copy_slots.take("alice")).await;
    [one, two].map(|slot| slot.expect("a copy that ended kept its slot").unwrap())
}

#[tokio::test]
async fn a_copy_without_a_slot_is_refused_and_leaves_nothing_behind() {
    let lab = Lab::new().await;
    let ctx = &lab.healthy;
    let slots = both_slots(ctx).await;
    for how in [How::Fork, How::Template] {
        tokio::time::pause();
        let refused = lab.make(ctx, how).await;
        tokio::time::resume();
        let Err(err) = refused else {
            panic!("{how:?} ran beyond the limit");
        };
        assert!(err.is::<TooManyCopies>(), "{how:?}: {err:#}");
        assert_eq!(lab.others().await, Vec::<String>::new(), "{how:?}");
        assert!(ctx.resolve_repo(NAME).await.unwrap().is_none(), "{how:?}");
    }
    drop(slots);
    let made = lab.make(ctx, How::Fork).await.unwrap().unwrap();
    lab.assert_only(&made).await;
}

#[tokio::test]
async fn an_empty_repo_is_created_whatever_copies_are_running() {
    let lab = Lab::new().await;
    let _slots = both_slots(&lab.healthy).await;
    let made = lab.make(&lab.healthy, How::Create).await.unwrap().unwrap();
    lab.assert_only(&made).await;
}

#[tokio::test]
async fn a_copy_gives_its_slot_back_however_it_ends() {
    for how in [How::Fork, How::Template] {
        let lab = Lab::new().await;
        let broken = lab.faulty("broken", |key, _| key.ends_with(".idx"), Fault::Refuse);
        assert!(lab.make(&broken, how).await.is_err(), "{how:?}");
        drop(both_slots(&broken).await);

        assert!(lab.make(&lab.healthy, how).await.unwrap().is_some(), "{how:?}");
        drop(both_slots(&lab.healthy).await);
        assert!(lab.make(&lab.healthy, how).await.unwrap().is_none(), "{how:?}");
        drop(both_slots(&lab.healthy).await);
    }
}

/// A push is written by its hook, another process, behind this one's cache.
#[tokio::test]
async fn a_fork_right_after_a_push_has_what_was_pushed() {
    let lab = Lab::new().await;
    let cached = lab.cached();
    cached.remote_for_uid(&lab.source.uid).get_manifest().await.unwrap();
    let work = Work::new().await;
    let sha = work.commit(&[("README.md", "pushed\n")], "c").await;
    work.push(&lab.source, "refs/heads/main").await;

    let fork = lab.make(&cached, How::Fork).await.unwrap().unwrap();

    let (manifest, _) = fork.remote.get_manifest().await.unwrap();
    assert_eq!(manifest.refs.get("refs/heads/main"), Some(&sha));
}

/// Whoever hides a repo must not see it published by a fork that another
/// instance makes a moment later.
#[tokio::test]
async fn a_copy_is_no_more_visible_than_its_source_is_now() {
    for how in [How::Fork, How::Template] {
        let lab = Lab::new().await;
        let show = |visibility| {
            let lab = &lab;
            async move {
                let (mut config, etag) = lab.source.remote.get_repo_config().await.unwrap();
                config.visibility = visibility;
                let backend = lab.healthy.backend();
                let uid = lab.source.uid.as_str();
                settings::put_repo_config(backend.as_ref(), uid, &config, etag.as_deref(), &lab.healthy.cipher)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(show(Visibility::Public).await, Cas::Ok);
        let cached = lab.cached();
        cached.remote_for_uid(&lab.source.uid).get_repo_config().await.unwrap();
        assert_eq!(show(Visibility::Private).await, Cas::Ok);

        let copy = lab.make(&cached, how).await.unwrap().unwrap();

        let (config, _) = copy.remote.get_repo_config().await.unwrap();
        assert_eq!(config.visibility, Visibility::Private, "{how:?}");
    }
}

#[tokio::test]
async fn a_repo_another_process_has_just_deleted_is_not_copied() {
    for how in [How::Fork, How::Template] {
        let lab = Lab::new().await;
        let cached = lab.cached();
        cached.remote_for_uid(&lab.source.uid).get_repo_config().await.unwrap();
        repo::delete(&lab.healthy, &lab.source, "team/proj").await.unwrap();

        assert!(lab.make(&cached, how).await.is_err(), "{how:?}");
        assert!(lab.healthy.resolve_repo(NAME).await.unwrap().is_none(), "{how:?}");
    }
}

//! Moves of one repo that overlap, fail halfway or arrive twice: some name
//! must always lead to the repo, and never at another repo's expense.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::repo::{self, MoveUnsettled, NameTrouble};
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig, Visibility};
use gitquarry_core::storage::{Backend, Cas, settings};
use gitquarry_i18n::Locale;
use gitquarry_test_support::ctx;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::{Barrier, Notify};

const OLD: &str = "alice/old";
const NEW: &str = "alice/new";

const OLD_CLAIM: &str = ".conf/index/repo-name/YWxpY2Uvb2xk.json";

/// What happens around the repo config's reads and writes.
#[derive(Debug)]
enum Twist {
    /// The first two reads only return once both have happened.
    ReadTogether { reads: AtomicUsize, both: Barrier },
    /// Writes fail without landing.
    Refuse,
    /// Writes land, and then report a failure.
    LandThenFail,
    /// The first write lands, and every later one fails.
    RefuseSecond { stored: AtomicBool },
    /// Once one has landed, no claim on a name can be written.
    RefuseConfirm { stored: AtomicBool },
    /// The first write waits: `reached` is notified, then `resume` lets it go on.
    PauseWrite {
        reached: Arc<Notify>,
        resume: Arc<Notify>,
        done: AtomicBool,
    },
}

#[derive(Debug)]
struct Twisted {
    inner: Arc<dyn Backend>,
    twist: Twist,
}

fn is_repo_config(key: &str) -> bool {
    key.starts_with("repos/") && key.ends_with("/.conf/config.json")
}

#[async_trait::async_trait]
impl Backend for Twisted {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        let read = self.inner.get(key).await;
        if let Twist::ReadTogether { reads, both } = &self.twist
            && is_repo_config(key)
            && reads.fetch_add(1, Ordering::SeqCst) < 2
        {
            both.wait().await;
        }
        read
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        if is_repo_config(key) {
            match &self.twist {
                Twist::ReadTogether { .. } => {}
                Twist::Refuse => anyhow::bail!("write of {key} refused"),
                Twist::LandThenFail => {
                    let _ = self.inner.put_cas(key, body, expected_etag).await?;
                    anyhow::bail!("no answer to the write of {key}");
                }
                Twist::RefuseSecond { stored } => {
                    if stored.swap(true, Ordering::SeqCst) {
                        anyhow::bail!("write of {key} refused");
                    }
                }
                Twist::RefuseConfirm { stored } => stored.store(true, Ordering::SeqCst),
                Twist::PauseWrite { reached, resume, done } => {
                    if !done.swap(true, Ordering::SeqCst) {
                        reached.notify_one();
                        resume.notified().await;
                    }
                }
            }
        }
        if let Twist::RefuseConfirm { stored } = &self.twist
            && key.starts_with(".conf/index/repo-name/")
            && stored.load(Ordering::SeqCst)
        {
            anyhow::bail!("write of {key} refused");
        }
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
        self.inner.put_stream(key, source).await
    }

    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn alice() -> OwnerRef {
    OwnerRef::User("alice-uid".to_string().into())
}

struct Lab {
    dir: tempfile::TempDir,
    healthy: AppContext,
    repo: ResolvedRepo,
}

/// A move held right before its config write, its new name already claimed.
struct Held {
    ctx: AppContext,
    reached: Arc<Notify>,
    resume: Arc<Notify>,
}

impl Lab {
    /// A bucket with one repo, called `name`.
    async fn new(name: &str) -> Lab {
        let dir = tempfile::tempdir().unwrap();
        let healthy = ctx(&dir.path().join("healthy"));
        let repo = create(&healthy, name).await;
        Lab { dir, healthy, repo }
    }

    /// Another instance over the same bucket, with `twist` on it.
    fn twisted(&self, twist: Twist) -> AppContext {
        self.twisted_over(Arc::clone(&self.healthy.backend), twist)
    }

    fn twisted_over(&self, inner: Arc<dyn Backend>, twist: Twist) -> AppContext {
        AppContext {
            backend: Arc::new(Twisted { inner, twist }),
            ..ctx(&self.dir.path().join("other"))
        }
    }

    fn held(&self) -> Held {
        self.held_over(Arc::clone(&self.healthy.backend))
    }

    fn held_over(&self, inner: Arc<dyn Backend>) -> Held {
        let (reached, resume) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let twist = Twist::PauseWrite {
            reached: Arc::clone(&reached),
            resume: Arc::clone(&resume),
            done: AtomicBool::new(false),
        };
        let ctx = self.twisted_over(inner, twist);
        Held { ctx, reached, resume }
    }

    /// Submits "rename [`OLD`] to [`NEW`]" through `held`, and has another repo
    /// take [`NEW`] between the claim and the config write.
    async fn rename_losing_the_name(&self, held: &Held) -> (anyhow::Result<Option<String>>, ResolvedRepo) {
        tokio::join!(self.rename(&held.ctx), async {
            held.reached.notified().await;
            let healthy = &self.healthy;
            settings::release_repo_name(healthy.backend.as_ref(), &healthy.cipher, NEW, &self.repo.uid)
                .await
                .unwrap();
            let other = create(healthy, NEW).await;
            held.resume.notify_one();
            other
        })
    }

    /// Submits "rename [`OLD`] to [`NEW`]" through `ctx`.
    async fn rename(&self, ctx: &AppContext) -> anyhow::Result<Option<String>> {
        self.rename_to(ctx, NEW).await
    }

    /// Submits "rename [`OLD`] to `new`" through `ctx`.
    async fn rename_to(&self, ctx: &AppContext, new: &str) -> anyhow::Result<Option<String>> {
        let resolved = ResolvedRepo {
            uid: self.repo.uid.clone(),
            remote: ctx.remote_for_uid(&self.repo.uid),
        };
        repo::rename(ctx, &resolved, OLD, new, alice(), None, Locale::En).await
    }

    async fn backfill(&self, ctx: &AppContext, config: RepoConfig, etag: Option<String>) -> RepoConfig {
        repo::backfill_slug(
            Arc::clone(&ctx.backend),
            Arc::clone(&ctx.cipher),
            &self.repo.uid,
            config,
            etag,
        )
        .await
    }

    /// A write to the config that has nothing to do with its name.
    async fn edit_description(&self) {
        let (mut config, etag) = self.repo.remote.get_repo_config().await.unwrap();
        config.description = Some("edited".to_string());
        let edited = settings::put_repo_config(
            self.healthy.backend.as_ref(),
            self.repo.uid.as_str(),
            &config,
            etag.as_deref(),
            &self.healthy.cipher,
        )
        .await
        .unwrap();
        assert_eq!(edited, Cas::Ok);
    }

    /// The uid that claims `name`.
    async fn named(&self, name: &str) -> Option<String> {
        settings::repo_name_claim(self.healthy.backend.as_ref(), &self.healthy.cipher, name)
            .await
            .unwrap()
            .map(|uid| uid.to_string())
    }

    /// The repo calls itself `name`, which leads to it.
    async fn assert_called(&self, name: &str) {
        let (config, _) = self.repo.remote.get_repo_config().await.unwrap();
        assert_eq!(config.full_name, name);
        assert_eq!(self.named(name).await, Some(self.repo.uid.to_string()), "{name}");
    }
}

async fn create(ctx: &AppContext, name: &str) -> ResolvedRepo {
    repo::create(ctx, name, None, Some(alice()), None, Visibility::Public)
        .await
        .unwrap()
        .expect("the name is free")
}

#[tokio::test]
async fn a_rename_submitted_twice_at_once_keeps_the_new_name() {
    let lab = Lab::new(OLD).await;
    let ctx = lab.twisted(Twist::ReadTogether {
        reads: AtomicUsize::new(0),
        both: Barrier::new(2),
    });
    // Within one process the second submit is turned away before the claim.
    let another = AppContext {
        backend: Arc::clone(&ctx.backend),
        ..gitquarry_test_support::ctx(&lab.dir.path().join("another"))
    };

    let (first, second) = tokio::join!(lab.rename(&ctx), lab.rename(&another));

    assert_eq!(
        [&first, &second].iter().filter(|r| r.is_ok()).count(),
        1,
        "{first:?} {second:?}"
    );
    lab.assert_called(NEW).await;
    assert_eq!(lab.named(OLD).await, None);
}

/// The first submit loses to an unrelated edit and gives the name up while the
/// second one, decided after that edit, is about to store it.
#[tokio::test]
async fn a_rename_survives_the_release_of_one_that_lost_before_it() {
    let lab = Lab::new(OLD).await;
    let (loser, winner) = (lab.held(), lab.held());

    let (lost, won, ()) = tokio::join!(
        lab.rename(&loser.ctx),
        async {
            loser.reached.notified().await;
            lab.edit_description().await;
            lab.rename(&winner.ctx).await
        },
        async {
            winner.reached.notified().await;
            loser.resume.notify_one();
            while lab.named(NEW).await.is_some() {
                tokio::task::yield_now().await;
            }
            winner.resume.notify_one();
        }
    );

    assert!(lost.is_err(), "{lost:?}");
    assert_eq!(won.unwrap().as_deref(), Some(NEW));
    lab.assert_called(NEW).await;
    assert_eq!(lab.named(OLD).await, None);
}

/// The name went to another repo between the claim and the config write: the
/// move is refused, and each repo stays under a name of its own.
#[tokio::test]
async fn a_rename_whose_name_is_taken_meanwhile_is_undone() {
    let lab = Lab::new(OLD).await;

    let (renamed, other) = lab.rename_losing_the_name(&lab.held()).await;

    assert_eq!(renamed.unwrap(), None);
    lab.assert_called(OLD).await;
    assert_eq!(lab.named(NEW).await, Some(other.uid.to_string()));
}

/// The repo is left calling itself by another one's name, and its owner is the
/// new one: whoever asked for it still has a move to audit.
#[tokio::test]
async fn a_rename_that_cannot_be_undone_says_that_it_moved() {
    let lab = Lab::new(OLD).await;
    let stored = AtomicBool::new(false);
    let refusing = lab.twisted(Twist::RefuseSecond { stored });

    let (renamed, other) = lab.rename_losing_the_name(&lab.held_over(refusing.backend)).await;

    let error = renamed.unwrap_err();
    let moved = MoveUnsettled::of(&error).expect("the repo moved");
    assert_eq!(moved.trouble, NameTrouble::NewTaken);
    let audited = format!("{}{}", moved.new_full_name, moved.audit_note());
    assert_eq!(audited, "alice/new; new name taken by another repo");
    assert_eq!(repo::audited_new_name(&audited), None);
    let (config, _) = lab.repo.remote.get_repo_config().await.unwrap();
    assert_eq!(config.full_name, NEW);
    assert_eq!(lab.named(OLD).await, Some(lab.repo.uid.to_string()));
    assert_eq!(lab.named(NEW).await, Some(other.uid.to_string()));
}

#[tokio::test]
async fn a_rename_that_fails_to_write_frees_the_new_name() {
    let lab = Lab::new(OLD).await;

    lab.rename(&lab.twisted(Twist::Refuse)).await.unwrap_err();

    lab.assert_called(OLD).await;
    assert_eq!(lab.named(NEW).await, None);
}

/// Reported as the move it was, so it is audited as one.
#[tokio::test]
async fn a_rename_that_lands_without_an_answer_is_finished() {
    let lab = Lab::new(OLD).await;

    let renamed = lab.rename(&lab.twisted(Twist::LandThenFail)).await;

    assert_eq!(renamed.unwrap().as_deref(), Some(NEW));
    lab.assert_called(NEW).await;
    assert_eq!(lab.named(OLD).await, None);
}

/// The repo did move, so whoever asked for it still has something to audit.
#[tokio::test]
async fn a_rename_that_cannot_confirm_its_new_name_says_that_it_moved() {
    let lab = Lab::new(OLD).await;
    let stored = AtomicBool::new(false);

    let error = lab
        .rename(&lab.twisted(Twist::RefuseConfirm { stored }))
        .await
        .unwrap_err();

    let moved = MoveUnsettled::of(&error).expect("the repo moved");
    assert_eq!(moved.trouble, NameTrouble::NewNotConfirmed);
    let audited = format!("{}{}", moved.new_full_name, moved.audit_note());
    assert_eq!(audited, "alice/new; new name not confirmed");
    assert_eq!(repo::audited_new_name(&audited), Some(NEW));
    lab.assert_called(NEW).await;
    assert_eq!(lab.named(OLD).await, Some(lab.repo.uid.to_string()));

    let refused = lab.rename_to(&lab.twisted(Twist::Refuse), "alice/newer").await;
    assert!(MoveUnsettled::of(&refused.unwrap_err()).is_none());
}

#[tokio::test]
async fn a_late_second_submit_leaves_the_old_names_new_repo_alone() {
    let lab = Lab::new(OLD).await;
    lab.rename(&lab.healthy).await.unwrap().unwrap();
    let successor = create(&lab.healthy, OLD).await;

    lab.rename(&lab.healthy).await.unwrap().unwrap();

    lab.assert_called(NEW).await;
    assert_eq!(lab.named(OLD).await, Some(successor.uid.to_string()));
}

/// Both submits come from a page loaded before either landed, so the second
/// one names a repo that isn't called that any more.
#[tokio::test]
async fn a_second_rename_from_a_stale_page_frees_the_firsts_name() {
    const NEWER: &str = "alice/newer";
    let lab = Lab::new(OLD).await;
    lab.rename(&lab.healthy).await.unwrap().unwrap();

    lab.rename_to(&lab.healthy, NEWER).await.unwrap().unwrap();

    lab.assert_called(NEWER).await;
    assert_eq!(lab.named(NEW).await, None);
    assert_eq!(lab.named(OLD).await, None);
}

/// Two listings that read the config before either backfilled it.
#[tokio::test]
async fn a_slug_backfilled_twice_from_one_read_keeps_its_name() {
    let lab = Lab::new("alice/legacy name").await;
    let (config, etag) = lab.repo.remote.get_repo_config().await.unwrap();

    let first = lab.backfill(&lab.healthy, config.clone(), etag.clone()).await;
    let second = lab.backfill(&lab.healthy, config, etag).await;

    // What a listing links to: the name both were read under opens nothing now.
    assert_eq!(first.full_name, "alice/legacy-name");
    assert_eq!(second, first);
    lab.assert_called("alice/legacy-name").await;
    assert_eq!(lab.named("alice/legacy name").await, None);
}

#[tokio::test]
async fn a_backfill_that_lands_without_an_answer_keeps_the_slug() {
    let lab = Lab::new("alice/legacy name").await;
    let (config, etag) = lab.repo.remote.get_repo_config().await.unwrap();

    lab.backfill(&lab.twisted(Twist::LandThenFail), config, etag).await;

    lab.assert_called("alice/legacy-name").await;
}

#[tokio::test]
async fn a_backfill_that_fails_to_write_frees_the_slug() {
    let lab = Lab::new("alice/legacy name").await;
    let (config, etag) = lab.repo.remote.get_repo_config().await.unwrap();

    lab.backfill(&lab.twisted(Twist::Refuse), config, etag).await;

    lab.assert_called("alice/legacy name").await;
    assert_eq!(lab.named("alice/legacy-name").await, None);
}

/// The repo goes back to its old name while the move that left it is releasing
/// that name, by a process whose cached config still says it is unused.
#[tokio::test]
async fn a_name_the_repo_took_back_from_another_process_is_not_released() {
    let lab = Lab::new(OLD).await;
    let elsewhere = AppContext {
        backend: lab.healthy.backend(),
        ..ctx(&lab.dir.path().join("elsewhere"))
    };
    let repo = ResolvedRepo {
        uid: lab.repo.uid.clone(),
        remote: elsewhere.remote_for_uid(&lab.repo.uid),
    };
    let racing = Arc::new(Interrupted::new(
        lab.healthy.backend(),
        Before::Get,
        OLD_CLAIM,
        async move {
            repo::rename(&elsewhere, &repo, NEW, OLD, alice(), None, Locale::En)
                .await
                .unwrap()
                .unwrap();
        },
    ));
    let server = AppContext {
        backend: Arc::new(s3db::CachedBackend::new(racing.clone(), s3db::CacheConfig::default())),
        ..ctx(&lab.dir.path().join("server"))
    };

    let _ = lab.rename(&server).await;

    assert!(racing.happened().await);
    let (config, _) = lab.repo.remote.get_repo_config().await.unwrap();
    assert_eq!(config.full_name, OLD);
    let found = lab.healthy.resolve_repo(OLD).await.unwrap();
    assert_eq!(found.map(|found| found.uid), Some(lab.repo.uid.clone()));
}

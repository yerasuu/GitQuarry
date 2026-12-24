//! A group and a repo taking one path at once, and a subgroup created while
//! its parent is deleted: neither may leave the two of them standing (#853),
//! nor lose both.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::group;
use gitquarry_core::auth::entities::Group;
use gitquarry_core::domain::{repo, repo_config_repair};
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas, settings};
use gitquarry_i18n::Locale;
use gitquarry_test_support::ctx;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::{Barrier, Notify};

const PATH: &str = "acme/team";
/// The claim on [`PATH`] as a repo's name: URL-safe base64 of it.
const REPO_CLAIM: &str = ".conf/index/repo-name/YWNtZS90ZWFt.json";
const ACME: &str = ".conf/groups/acme.json";

/// A bucket with the group `acme` in it.
struct Lab {
    dir: tempfile::TempDir,
    calm: Arc<AppContext>,
    acme: Group,
}

impl Lab {
    async fn new() -> Lab {
        let dir = tempfile::tempdir().unwrap();
        let calm = Arc::new(ctx(dir.path()));
        assert!(create_group(&calm, "acme", None).await);
        let acme = group_called(&calm, "acme").await.unwrap();
        Lab { dir, calm, acme }
    }

    /// The same bucket, where `action` happens right before the first `call`
    /// on `key`. Read through a request's cache, as the web does, so a check
    /// made twice only counts if the second one reaches the bucket.
    fn interrupted(
        &self,
        call: Before,
        key: impl Into<String>,
        action: impl Future<Output = ()> + Send + 'static,
    ) -> (AppContext, Arc<Interrupted>) {
        let bucket = Arc::new(Interrupted::new(Arc::clone(&self.calm.backend), call, key, action));
        let ctx = AppContext {
            backend: Arc::new(s3db::RequestCache::new(Arc::clone(&bucket) as _)),
            ..ctx(&self.dir.path().join("other"))
        };
        (ctx, bucket)
    }

    /// Exactly one of the two holds [`PATH`], and nothing of the other stays.
    async fn assert_path_is(&self, holder: &str) {
        let backend = self.calm.backend.as_ref();
        let claimed = settings::repo_name_claim(backend, &self.calm.cipher, PATH).await;
        let reserved = access::namespace_reserved(backend, &self.calm.cipher, PATH).await;
        let is_group = group_called(&self.calm, PATH).await.is_some();
        assert_eq!(claimed.unwrap().is_some(), holder == "repo", "the repo's claim");
        assert_eq!(reserved.unwrap(), holder == "group", "the group's reservation");
        assert_eq!(is_group, holder == "group", "the group");
        let children = access::list_child_groups(backend, &self.calm.cipher, &self.acme.uid).await;
        assert_eq!(children.unwrap().len(), usize::from(holder == "group"), "subgroups");
    }
}

/// Whether it was created.
async fn create_group(ctx: &AppContext, segment: &str, parent: Option<&Group>) -> bool {
    group::create(ctx, segment, None, Uid::new(), parent, Locale::En)
        .await
        .unwrap()
        .is_some()
}

async fn group_called(ctx: &AppContext, name: &str) -> Option<Group> {
    access::get_group(ctx.backend.as_ref(), &ctx.cipher, name)
        .await
        .unwrap()
        .0
}

async fn create_repo(ctx: &AppContext, full_name: &str) -> Option<gitquarry_core::app::ResolvedRepo> {
    let owner = Some(OwnerRef::Group(Uid::new()));
    repo::create(ctx, full_name, None, owner, None, Visibility::Private)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_repo_created_while_a_group_takes_its_path_is_refused() {
    let lab = Lab::new().await;
    let (other, acme) = (Arc::clone(&lab.calm), lab.acme.clone());
    let (busy, bucket) = lab.interrupted(Before::Put, REPO_CLAIM, async move {
        assert!(create_group(&other, "team", Some(&acme)).await);
    });

    let created = create_repo(&busy, PATH).await;

    assert!(bucket.happened().await);
    assert!(created.is_none());
    lab.assert_path_is("group").await;
}

#[tokio::test]
async fn a_repo_moved_while_a_group_takes_its_path_stays_where_it_was() {
    let lab = Lab::new().await;
    let moving = create_repo(&lab.calm, "acme/web").await.unwrap();
    let (other, acme) = (Arc::clone(&lab.calm), lab.acme.clone());
    let (busy, bucket) = lab.interrupted(Before::Put, REPO_CLAIM, async move {
        assert!(create_group(&other, "team", Some(&acme)).await);
    });

    let resolved = busy.resolve_repo("acme/web").await.unwrap().unwrap();
    let owner = OwnerRef::Group(lab.acme.uid.clone());
    let moved = repo::rename(&busy, &resolved, "acme/web", PATH, owner, None, Locale::En)
        .await
        .unwrap();

    assert!(bucket.happened().await);
    assert_eq!(moved, None);
    lab.assert_path_is("group").await;
    let found = lab.calm.resolve_repo("acme/web").await.unwrap();
    assert_eq!(found.map(|repo| repo.uid), Some(moving.uid));
}

#[tokio::test]
async fn a_group_created_while_a_repo_takes_its_path_is_refused() {
    let lab = Lab::new().await;
    let reservation = access::namespace_reservation_key(PATH).unwrap();
    let other = Arc::clone(&lab.calm);
    let (busy, bucket) = lab.interrupted(Before::Put, reservation, async move {
        assert!(create_repo(&other, PATH).await.is_some());
    });

    let created = create_group(&busy, "team", Some(&lab.acme)).await;

    assert!(bucket.happened().await);
    assert!(!created);
    lab.assert_path_is("repo").await;
}

/// A bucket where the first write of a repo's claim on [`PATH`] and the first of
/// a group's reservation of it both land before either is answered, and the claim
/// isn't released until the group has looked for it: each side finds the other
/// one when it checks again.
#[derive(Debug)]
struct Crossed {
    inner: Arc<dyn Backend>,
    both: Barrier,
    crossed: AtomicUsize,
    looked: Notify,
}

#[async_trait::async_trait]
impl Backend for Crossed {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.inner.get(key).await
    }
    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        let written = self.inner.put_cas(key, body, expected_etag).await;
        let reservation = access::namespace_reservation_key(PATH)?;
        if (key == REPO_CLAIM || key == reservation) && self.crossed.fetch_add(1, Ordering::SeqCst) < 2 {
            self.both.wait().await;
        }
        written
    }
    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }
    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        if key == REPO_CLAIM {
            self.looked.notified().await;
        }
        self.inner.delete_cas(key, expected_etag).await
    }
    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete_many(keys).await
    }
    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        let listed = self.inner.list_prefix(prefix).await;
        if prefix == REPO_CLAIM {
            self.looked.notify_one();
        }
        listed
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
async fn a_group_and_a_repo_that_take_one_path_at_once_are_not_both_refused() {
    let lab = Lab::new().await;
    let crossed = Arc::new(Crossed {
        inner: Arc::clone(&lab.calm.backend),
        both: Barrier::new(2),
        crossed: AtomicUsize::new(0),
        looked: Notify::new(),
    });
    let host = |name: &str| AppContext {
        backend: Arc::clone(&crossed) as Arc<dyn Backend>,
        ..ctx(&lab.dir.path().join(name))
    };
    let (one, another) = (host("one"), host("another"));

    let (group, repo) = tokio::join!(create_group(&one, "team", Some(&lab.acme)), create_repo(&another, PATH));

    assert!(crossed.crossed.load(Ordering::SeqCst) >= 2);
    assert_eq!((group, repo.is_some()), (true, false));
    lab.assert_path_is("group").await;
}

/// The subgroup's name would be free for whoever takes `acme` next to inherit.
#[tokio::test]
async fn a_subgroup_whose_parent_is_deleted_meanwhile_is_not_created() {
    let lab = Lab::new().await;
    let other = Arc::clone(&lab.calm);
    let child = format!(".conf/groups/{PATH}.json");
    let (busy, bucket) = lab.interrupted(Before::Put, child, async move {
        group::delete(&other, "acme", Locale::En).await.unwrap();
    });
    // What a web request has already read when it gets to creating it.
    access::get_group(busy.backend.as_ref(), &busy.cipher, "acme")
        .await
        .unwrap();

    let created = create_group(&busy, "team", Some(&lab.acme)).await;

    assert!(bucket.happened().await);
    assert!(!created);
    assert!(group_called(&lab.calm, "acme").await.is_none());
    lab.assert_path_is("nobody").await;
}

/// The other order: the delete found no subgroups, and one is complete before
/// the group goes.
#[tokio::test]
async fn a_group_that_gets_a_subgroup_while_it_is_deleted_stays() {
    let lab = Lab::new().await;
    let (other, acme) = (Arc::clone(&lab.calm), lab.acme.clone());
    let (busy, bucket) = lab.interrupted(Before::Delete, ACME, async move {
        assert!(create_group(&other, "team", Some(&acme)).await);
    });

    let err = group::delete(&busy, "acme", Locale::En).await.unwrap_err();

    assert!(bucket.happened().await);
    assert!(err.to_string().contains("subgroup"), "{err:#}");
    assert_eq!(group_called(&lab.calm, "acme").await, Some(lab.acme.clone()));
    lab.assert_path_is("group").await;
    let reserved = access::namespace_reserved(lab.calm.backend.as_ref(), &lab.calm.cipher, "acme").await;
    assert!(reserved.unwrap());
}

/// Like the one above, on a bucket that fails any write of the group: once gone,
/// nothing could put it back.
#[tokio::test]
async fn a_group_that_gets_a_subgroup_while_it_is_deleted_is_never_gone() {
    let lab = Lab::new().await;
    let (other, acme) = (Arc::clone(&lab.calm), lab.acme.clone());
    let failing = Interrupted::new(Arc::clone(&lab.calm.backend), Before::Put, ACME, async {
        panic!("the group is written again")
    });
    let bucket = Arc::new(Interrupted::new(Arc::new(failing), Before::Delete, ACME, async move {
        assert!(create_group(&other, "team", Some(&acme)).await);
    }));
    let busy = AppContext {
        backend: Arc::clone(&bucket) as Arc<dyn Backend>,
        ..ctx(&lab.dir.path().join("other"))
    };

    let deleted = tokio::spawn(async move { group::delete(&busy, "acme", Locale::En).await }).await;

    assert!(bucket.happened().await);
    assert_eq!(
        group_called(&lab.calm, "acme").await,
        Some(lab.acme.clone()),
        "{deleted:?}"
    );
    let refusal = deleted.unwrap().unwrap_err();
    assert!(refusal.to_string().contains("subgroup"), "{refusal:#}");
    lab.assert_path_is("group").await;
}

/// The operator is shown the plan before anything is written.
#[tokio::test]
async fn a_recreated_config_leaves_its_new_name_to_a_group_that_took_it_since() {
    let lab = Lab::new().await;
    let (backend, cipher) = (&lab.calm.backend, &lab.calm.cipher);
    let uid = create_repo(&lab.calm, "acme/web").await.unwrap().uid;
    backend.delete(&format!("repos/{uid}/.conf/config.json")).await.unwrap();
    settings::release_repo_name(backend.as_ref(), cipher, "acme/web", &uid)
        .await
        .unwrap();
    let plan = repo_config_repair::plan(backend, cipher, &uid, Some(PATH))
        .await
        .unwrap();
    assert!(create_group(&lab.calm, "team", Some(&lab.acme)).await);

    let recreated = repo_config_repair::recreate(backend.as_ref(), cipher, &plan).await;

    assert!(recreated.is_err());
    lab.assert_path_is("group").await;
    let config = settings::find_repo_config(backend.as_ref(), uid.as_str(), cipher).await;
    assert!(config.unwrap().is_none());
}

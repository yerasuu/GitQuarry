//! A snapshot that holds git data takes every repo's refs back with it:
//! `snapshot::restore` must not do that to a live repo unless told to.

use gitquarry_core::backup::inventory::Class;
use gitquarry_core::backup::report::{BackupRun, Trigger};
use gitquarry_core::backup::restore_refs::ReposDiffer;
use gitquarry_core::backup::restore_repo::Mode;
use gitquarry_core::backup::snapshot::{self, RestoreReport};
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_core::storage::remote::{Manifest, PACK_CATALOG_FORMAT, PackCatalog};
use gitquarry_core::storage::{Backend, Cas, get_json, list_all_keys, put_json, settings};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{backend, cipher};
use std::collections::BTreeMap;
use std::sync::Arc;

const OLD: &str = "0000000000000000000000000000000000000001";
const NEW: &str = "0000000000000000000000000000000000000002";
const MAIN: &str = "refs/heads/main";
const CATALOG: &str = "repos/r1/packs.json";
/// One pack of `r1`, by its two keys.
const PACK: [&str; 2] = ["repos/r1/objects/pack/pack-1.idx", "repos/r1/objects/pack/pack-1.pack"];

fn catalog(generation: u64) -> PackCatalog {
    PackCatalog {
        format: PACK_CATALOG_FORMAT,
        generation,
        packs: Vec::new(),
        retired: Vec::new(),
    }
}

fn refs_key(uid: &str) -> String {
    format!("repos/{uid}/refs.json")
}

fn main_at(sha: &str) -> Manifest {
    Manifest {
        refs: [(MAIN.to_string(), sha.to_string())].into(),
        head: Some(MAIN.to_string()),
    }
}

async fn put<T: serde::Serialize>(b: &dyn Backend, key: &str, value: &T) {
    let (_, etag) = b.get(key).await.unwrap();
    let written = put_json(b, key, value, etag.as_deref(), &cipher()).await.unwrap();
    assert_eq!(written, Cas::Ok);
}

async fn live_refs(b: &dyn Backend, uid: &str) -> Manifest {
    get_json(b, &refs_key(uid), &cipher()).await.unwrap().0
}

async fn contents(b: &dyn Backend) -> BTreeMap<String, Vec<u8>> {
    let mut contents = BTreeMap::new();
    for key in list_all_keys(b, "").await.unwrap() {
        let (bytes, _etag) = b.get(&key).await.unwrap();
        contents.insert(key, bytes);
    }
    contents
}

/// Repos `r1` to `r3` with `main` at [`OLD`], in the live bucket and in the
/// snapshot `snap1` of `backup`.
struct Instance {
    _dirs: [tempfile::TempDir; 2],
    live: Arc<dyn Backend>,
    backup: Arc<dyn Backend>,
}

impl Instance {
    async fn backed_up() -> Self {
        let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
        let live = backend(dirs[0].path());
        let backup = backend(dirs[1].path());
        for uid in ["r1", "r2", "r3"] {
            let config = RepoConfig {
                full_name: format!("alice/{uid}"),
                ..Default::default()
            };
            let written = settings::put_repo_config(live.as_ref(), uid, &config, None, &cipher()).await;
            assert_eq!(written.unwrap(), Cas::Ok);
            put(live.as_ref(), &refs_key(uid), &main_at(OLD)).await;
        }
        for key in PACK {
            put(live.as_ref(), key, &"the snapshot's").await;
        }
        put(live.as_ref(), CATALOG, &catalog(1)).await;
        let mut run = BackupRun::starting("test", Trigger::Cli);
        let classes = [Class::Entities, Class::Git];
        let manifest = snapshot::capture(&live, &cipher(), &backup, &cipher(), "snap1", &classes, 2, &mut run)
            .await
            .unwrap();
        assert!(manifest.complete, "{:?}", run.failures);
        Self {
            _dirs: dirs,
            live,
            backup,
        }
    }

    async fn restore(&self, mode: Mode) -> anyhow::Result<RestoreReport> {
        self.restore_to(self.live.as_ref(), mode).await
    }

    async fn restore_to(&self, live: &dyn Backend, mode: Mode) -> anyhow::Result<RestoreReport> {
        snapshot::restore(&self.backup, &cipher(), live, &cipher(), "snap1", mode).await
    }
}

#[tokio::test]
async fn repos_whose_refs_differ_stop_the_whole_restore_unless_told_to_go_over_them() {
    let instance = Instance::backed_up().await;
    let live = instance.live.as_ref();
    let mut pushed = main_at(NEW);
    pushed.refs.insert("refs/heads/new".to_string(), NEW.to_string());
    put(live, &refs_key("r2"), &pushed).await;
    // Deleted on purpose, maybe for what it held.
    put(live, &refs_key("r3"), &Manifest::default()).await;
    let before = contents(live).await;
    let expected = [
        format!("alice/r2 (r2): {MAIN}, refs/heads/new"),
        format!("alice/r3 (r3): HEAD, {MAIN}"),
    ];

    let dry = instance.restore(Mode::DryRun).await.unwrap();
    assert_eq!(
        dry.refs_changed.iter().map(ToString::to_string).collect::<Vec<_>>(),
        expected
    );

    let refused = instance.restore(Mode::Apply).await.unwrap_err();
    let ReposDiffer(repos) = refused.downcast_ref().unwrap();
    assert_eq!(repos.iter().map(ToString::to_string).collect::<Vec<_>>(), expected);
    assert!(contents(live).await == before, "a refused restore wrote something");

    let forced = instance.restore(Mode::ApplyOverRefs).await.unwrap();
    assert!(forced.failures.is_empty(), "{:?}", forced.failures);
    assert_eq!(forced.refs_changed.len(), 2);
    for uid in ["r1", "r2", "r3"] {
        assert_eq!(live_refs(live, uid).await, main_at(OLD), "{uid}");
    }
}

#[tokio::test]
async fn keeping_refs_leaves_the_git_data_of_the_repos_that_differ_and_restores_the_rest() {
    let instance = Instance::backed_up().await;
    let live = instance.live.as_ref();
    // Pushed to, and repacked since: its only pack is another one.
    put(live, &refs_key("r1"), &main_at(NEW)).await;
    put(live, CATALOG, &"the live one").await;
    for key in PACK {
        let _ = live.delete(key).await.unwrap();
    }
    put(live, "repos/r1/objects/pack/pack-2.pack", &"the live one").await;
    // Lost, so there is nothing to keep.
    let _ = live.delete(&refs_key("r2")).await.unwrap();
    for uid in ["r1", "r2", "r3"] {
        let (mut config, etag) = settings::find_repo_config(live, uid, &cipher()).await.unwrap().unwrap();
        config.description = Some("changed since".to_string());
        let _ = settings::put_repo_config(live, uid, &config, Some(&etag), &cipher())
            .await
            .unwrap();
    }
    let git_of_r1 = async || {
        let mut held = contents(live).await;
        held.retain(|key, _| key.starts_with("repos/r1/") && !key.contains(".conf/"));
        held
    };
    let before = git_of_r1().await;

    let report = instance.restore(Mode::ApplyKeepRefs).await.unwrap();

    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert!(report.manifest.complete);
    let kept: Vec<_> = report.refs_changed.iter().map(ToString::to_string).collect();
    assert_eq!(kept, [format!("alice/r1 (r1): {MAIN}")]);
    assert!(git_of_r1().await == before, "the git data of r1 changed");
    for uid in ["r2", "r3"] {
        assert_eq!(live_refs(live, uid).await, main_at(OLD), "{uid}");
    }
    for uid in ["r1", "r2", "r3"] {
        let (config, _etag) = settings::find_repo_config(live, uid, &cipher()).await.unwrap().unwrap();
        assert_eq!(config.description, None, "{uid}");
    }
}

#[tokio::test]
async fn refs_that_are_gone_damaged_or_the_same_do_not_stop_the_restore() {
    let instance = Instance::backed_up().await;
    let live = instance.live.as_ref();
    let _ = live.delete(&refs_key("r2")).await.unwrap();
    let (_, etag) = live.get(&refs_key("r3")).await.unwrap();
    let _ = live
        .put_cas(&refs_key("r3"), b"damaged".to_vec(), etag.as_deref())
        .await
        .unwrap();
    // Created after the snapshot, which has nothing to take it back to.
    put(live, &refs_key("r4"), &main_at(NEW)).await;

    let report = instance.restore(Mode::Apply).await.unwrap();

    assert!(report.failures.is_empty(), "{:?}", report.failures);
    for uid in ["r1", "r2", "r3"] {
        assert_eq!(live_refs(live, uid).await, main_at(OLD), "{uid}");
    }
    assert_eq!(live_refs(live, "r4").await, main_at(NEW));
}

#[tokio::test]
async fn an_empty_bucket_takes_the_whole_snapshot() {
    let instance = Instance::backed_up().await;
    let dir = tempfile::tempdir().unwrap();
    let rebuilt = backend(dir.path());

    let report = instance.restore_to(rebuilt.as_ref(), Mode::Apply).await.unwrap();

    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_eq!(live_refs(rebuilt.as_ref(), "r3").await, main_at(OLD));
}

#[tokio::test]
async fn a_push_during_the_restore_is_not_overwritten() {
    // As the repo's config is written, and between that check and the refs.
    for (at, failing) in [
        ("repos/r1/.conf/config.json", vec![CATALOG.to_string(), refs_key("r1")]),
        (refs_key("r1").as_str(), vec![refs_key("r1")]),
    ] {
        let instance = Instance::backed_up().await;
        put(instance.live.as_ref(), CATALOG, &catalog(7)).await;
        let pushing = Arc::clone(&instance.live);
        let push = async move { put(pushing.as_ref(), &refs_key("r1"), &main_at(NEW)).await };
        let busy = Interrupted::new(Arc::clone(&instance.live), Before::Put, at, push);

        let report = instance.restore_to(&busy, Mode::Apply).await.unwrap();

        assert!(busy.happened().await);
        assert_eq!(live_refs(instance.live.as_ref(), "r1").await, main_at(NEW), "{at}");
        assert_eq!(report.failures.len(), failing.len(), "{:?}", report.failures);
        for (line, key) in report.failures.iter().zip(&failing) {
            assert!(line.starts_with(key) && line.contains("someone pushed"), "{line}");
        }
        let (stored, _etag) = get_json::<Option<PackCatalog>>(instance.live.as_ref(), CATALOG, &cipher())
            .await
            .unwrap();
        let live_one = Some(catalog(7));
        assert_eq!(stored == live_one, failing.len() == 2, "{at}: {stored:?}");
    }
}

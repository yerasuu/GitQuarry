//! The reader floor in `.conf/data-version.json`: what opens a bucket, what
//! refuses it, and who raises the floor.

use gitquarry_core::domain::repo::{self, ConfPatch};
use gitquarry_core::migrations::{
    self, CURRENT_DATA_VERSION, DataVersion, PREVIOUS_RELEASE_REVISION, READER_FLOOR, ReaderFloorError,
};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, list_all_keys};
use gitquarry_test_support::{backend, cipher, ctx};
use s3db::Singleton;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

const DATA_VERSION: Singleton = Singleton::new(".conf/data-version.json");

/// `.conf/data-version.json` as 0.5.0 to 0.6.1 define it: no `min_reader`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct PreFloorDataVersion {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    applied: Vec<serde_json::Value>,
}

async fn write_floor(backend: &Arc<dyn Backend>, min_reader: u32) {
    let (mut state, etag) = DATA_VERSION
        .get::<DataVersion>(backend.as_ref(), &cipher())
        .await
        .unwrap();
    state.min_reader = min_reader;
    let _ = DATA_VERSION
        .put(backend.as_ref(), &cipher(), &state, etag.as_deref())
        .await
        .unwrap();
}

async fn floor(backend: &Arc<dyn Backend>) -> u32 {
    migrations::stored_version(backend.as_ref(), &cipher())
        .await
        .unwrap()
        .min_reader
}

/// Every key with its sealed bytes, to prove a refusal wrote nothing.
async fn contents(backend: &Arc<dyn Backend>) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    for key in list_all_keys(backend.as_ref(), "").await.unwrap() {
        let bytes = backend.get(&key).await.unwrap().0;
        out.push((key, bytes));
    }
    out
}

#[tokio::test]
async fn a_bucket_without_the_field_reads_as_floor_zero_and_opens() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let old = PreFloorDataVersion {
        version: 2,
        applied: Vec::new(),
    };
    let _ = DATA_VERSION.put(backend.as_ref(), &cipher(), &old, None).await.unwrap();

    let stored = migrations::ensure_readable(backend.as_ref(), &cipher()).await.unwrap();
    assert_eq!((stored.version, stored.min_reader), (2, 0));
}

/// A binary from before the floor must still decode the object once this
/// one has added the field, and the field must survive this one's rewrite.
#[tokio::test]
async fn an_old_shape_data_version_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let old = PreFloorDataVersion {
        version: 2,
        applied: vec![serde_json::json!({"version": 2, "name": "repo-permission-index", "at": "x"})],
    };
    let _ = DATA_VERSION.put(backend.as_ref(), &cipher(), &old, None).await.unwrap();

    migrations::raise_reader_floor(backend.as_ref(), &cipher(), READER_FLOOR)
        .await
        .unwrap();

    let (as_old, _) = DATA_VERSION
        .get::<PreFloorDataVersion>(backend.as_ref(), &cipher())
        .await
        .unwrap();
    assert_eq!((as_old.version, as_old.applied.len()), (2, 1));
    let stored = migrations::stored_version(backend.as_ref(), &cipher()).await.unwrap();
    assert_eq!(
        (stored.version, stored.applied.len(), stored.min_reader),
        (2, 1, READER_FLOOR)
    );
}

#[tokio::test]
async fn a_floor_above_this_binary_is_refused_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let wanted = CURRENT_DATA_VERSION + 1;
    write_floor(&backend, wanted).await;
    let before = contents(&backend).await;

    let err = migrations::ensure_readable(backend.as_ref(), &cipher())
        .await
        .unwrap_err();
    let refusal = err.downcast_ref::<ReaderFloorError>().expect("a ReaderFloorError");
    assert_eq!((refusal.min_reader, refusal.supported), (wanted, CURRENT_DATA_VERSION));
    let message = err.to_string();
    assert!(
        message.contains(&format!("data revision {wanted} or later"))
            && message.contains(&format!("reads up to data revision {CURRENT_DATA_VERSION}")),
        "{message}"
    );

    let cipher = cipher();
    for err in [
        migrations::plan(&backend, &cipher, migrations::Step::Rolling)
            .await
            .unwrap_err(),
        migrations::run_pending(&backend, &cipher, migrations::Step::Rolling)
            .await
            .unwrap_err(),
        migrations::plan(&backend, &cipher, migrations::Step::Contract)
            .await
            .unwrap_err(),
        migrations::run_pending(&backend, &cipher, migrations::Step::Contract)
            .await
            .unwrap_err(),
        migrations::awaiting_contract(backend.as_ref(), &cipher)
            .await
            .unwrap_err(),
    ] {
        assert!(err.downcast_ref::<ReaderFloorError>().is_some(), "{err:#}");
    }
    assert_eq!(contents(&backend).await, before);
}

/// A rolling update: the new release applied an additive migration the
/// previous one doesn't know, without raising the floor. The previous one
/// must keep opening the bucket.
#[tokio::test]
async fn a_newer_version_under_an_admitting_floor_still_opens() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let newer = DataVersion {
        version: CURRENT_DATA_VERSION + 1,
        min_reader: CURRENT_DATA_VERSION,
        ..Default::default()
    };
    let _ = DATA_VERSION
        .put(backend.as_ref(), &cipher(), &newer, None)
        .await
        .unwrap();

    migrations::ensure_readable(backend.as_ref(), &cipher()).await.unwrap();
    assert!(
        migrations::run_pending(&backend, &cipher(), migrations::Step::Rolling)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn raising_the_floor_keeps_the_maximum_and_never_lowers_it() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();

    let (a, b, c) = tokio::join!(
        migrations::raise_reader_floor(backend.as_ref(), &cipher, 2),
        migrations::raise_reader_floor(backend.as_ref(), &cipher, 3),
        migrations::raise_reader_floor(backend.as_ref(), &cipher, 1),
    );
    a.unwrap();
    b.unwrap();
    c.unwrap();
    assert_eq!(floor(&backend).await, 3);

    migrations::raise_reader_floor(backend.as_ref(), &cipher, 1)
        .await
        .unwrap();
    migrations::raise_reader_floor(backend.as_ref(), &cipher, 3)
        .await
        .unwrap();
    assert_eq!(floor(&backend).await, 3);

    assert!(
        migrations::raise_reader_floor(backend.as_ref(), &cipher, CURRENT_DATA_VERSION + 1)
            .await
            .is_err()
    );
    assert_eq!(floor(&backend).await, 3);
}

#[tokio::test]
async fn storing_an_unlisted_repo_raises_the_floor() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let resolved = repo::create(&ctx, "acme/open", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(floor(&ctx.backend()).await, 0);

    let patch = ConfPatch {
        description: None,
        owner: None,
        visibility: Visibility::Unlisted,
        archived: false,
        is_template: false,
    };
    let _ = repo::set_conf(&ctx, &resolved, patch).await.unwrap();
    assert_eq!(floor(&ctx.backend()).await, READER_FLOOR);

    let other = tempfile::tempdir().unwrap();
    let other = gitquarry_test_support::ctx(other.path());
    repo::create(&other, "acme/hidden", None, None, None, Visibility::Unlisted)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(floor(&other.backend()).await, READER_FLOOR);
}

/// A bucket a pre-floor build of the 0.7.0 cycle left behind: an unlisted repo and no floor. The startup
/// migration records it; its dry run only reports it.
#[tokio::test]
async fn the_reader_floor_migration_covers_unlisted_repos_written_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    repo::create(&ctx, "acme/hidden", None, None, None, Visibility::Unlisted)
        .await
        .unwrap()
        .unwrap();
    let backend = &ctx.backend();
    write_floor(backend, 0).await;

    let planned = migrations::plan(backend, &cipher(), migrations::Step::Rolling)
        .await
        .unwrap();
    let pass = planned.iter().find(|(m, _)| m.name == "reader-floor").unwrap();
    assert_eq!(pass.1.changed, 1);
    assert_eq!(floor(backend).await, 0);

    migrations::run_pending(backend, &cipher(), migrations::Step::Rolling)
        .await
        .unwrap();
    let stored = migrations::stored_version(backend.as_ref(), &cipher()).await.unwrap();
    assert_eq!(
        (stored.version, stored.min_reader),
        (PREVIOUS_RELEASE_REVISION, READER_FLOOR)
    );
}

#[tokio::test]
async fn the_reader_floor_migration_leaves_a_bucket_without_unlisted_repos_alone() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    repo::create(&ctx, "acme/open", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    migrations::run_pending(&ctx.backend(), &cipher(), migrations::Step::Rolling)
        .await
        .unwrap();
    let stored = migrations::stored_version(ctx.backend().as_ref(), &cipher())
        .await
        .unwrap();
    assert_eq!((stored.version, stored.min_reader), (PREVIOUS_RELEASE_REVISION, 0));
}

/// Damages the config of `uid` and returns what it held.
async fn damage_config(backend: &Arc<dyn Backend>, uid: &Uid) -> Vec<u8> {
    replace_config(backend, uid, b"damaged".to_vec()).await
}

async fn replace_config(backend: &Arc<dyn Backend>, uid: &Uid, with: Vec<u8>) -> Vec<u8> {
    let key = format!("repos/{uid}/.conf/config.json");
    let (held, etag) = backend.get(&key).await.unwrap();
    assert!(etag.is_some(), "{key} is where the config is");
    let _ = backend.put_cas(&key, with, etag.as_deref()).await.unwrap();
    held
}

/// The damaged one may be unlisted, so the migration can't count as done, but
/// failing would keep the server from starting.
#[tokio::test]
async fn the_reader_floor_migration_waits_for_a_config_it_cannot_read() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let hidden = repo::create(&ctx, "acme/hidden", None, None, None, Visibility::Unlisted)
        .await
        .unwrap()
        .unwrap();
    repo::create(&ctx, "acme/open", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let backend = &ctx.backend();
    write_floor(backend, 0).await;
    let good = damage_config(backend, &hidden.uid).await;

    let planned = migrations::plan(backend, &cipher(), migrations::Step::Rolling)
        .await
        .unwrap();
    assert_eq!(planned.last().unwrap().1.incomplete, 1, "{planned:?}");
    let applied = migrations::run_pending(backend, &cipher(), migrations::Step::Rolling)
        .await
        .unwrap();
    let (last, outcome) = applied.last().unwrap();
    assert_eq!((last.name, outcome.incomplete), ("reader-floor", 1), "{outcome:?}");
    let stored = migrations::stored_version(backend.as_ref(), &cipher()).await.unwrap();
    assert_eq!((stored.version, stored.min_reader), (2, 0));

    replace_config(backend, &hidden.uid, good).await;
    migrations::run_pending(backend, &cipher(), migrations::Step::Rolling)
        .await
        .unwrap();
    let stored = migrations::stored_version(backend.as_ref(), &cipher()).await.unwrap();
    assert_eq!(
        (stored.version, stored.min_reader),
        (PREVIOUS_RELEASE_REVISION, READER_FLOOR)
    );
}

/// The floor is all this migration sets, so once another repo has called for it
/// the damaged one changes nothing.
#[tokio::test]
async fn an_unlisted_repo_settles_the_reader_floor_whatever_else_is_damaged() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let mut uids = Vec::new();
    for name in ["acme/hidden", "acme/damaged"] {
        let made = repo::create(&ctx, name, None, None, None, Visibility::Unlisted).await;
        uids.push(made.unwrap().unwrap().uid);
    }
    let backend = &ctx.backend();
    write_floor(backend, 0).await;
    damage_config(backend, &uids[1]).await;

    let applied = migrations::run_pending(backend, &cipher(), migrations::Step::Rolling)
        .await
        .unwrap();

    assert!(
        applied.iter().all(|(_, outcome)| outcome.incomplete == 0),
        "{applied:?}"
    );
    let stored = migrations::stored_version(backend.as_ref(), &cipher()).await.unwrap();
    assert_eq!(
        (stored.version, stored.min_reader),
        (PREVIOUS_RELEASE_REVISION, READER_FLOOR)
    );
}

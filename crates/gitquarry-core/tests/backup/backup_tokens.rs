//! Access tokens in both of the forms they are stored in, through a backup and
//! back: a token is worth the same, and one 0.8.0 would spoil never lands in a
//! bucket that release can still open.

use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, PersonalAccessToken};
use gitquarry_core::backup::inventory::{Class, Selection};
use gitquarry_core::backup::replica;
use gitquarry_core::backup::replica_floor::ReplicaFloor;
use gitquarry_core::backup::report::{BackupRun, Trigger};
use gitquarry_core::backup::restore_repo::Mode;
use gitquarry_core::backup::snapshot;
use gitquarry_core::migrations::{self, DataVersion, STREAM_READER_FLOOR, Step, TOKEN_READER_FLOOR};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{backend, cipher};
use s3db::{Entity, Singleton};
use std::collections::BTreeMap;
use std::sync::Arc;

const ENCRYPTION: &str = ".conf/encryption.json";
/// Copied before the tokens, which sort after it.
const DATA_VERSION: &str = ".conf/data-version.json";
/// The data revision of 0.8.0.
const REVISION: u32 = 4;
const TOKENS: usize = 9;

/// The bucket 0.8.0 has run on.
async fn previous(root: &std::path::Path) -> Arc<dyn Backend> {
    let bucket = backend(root);
    let _ = bucket
        .put_cas(ENCRYPTION, b"{\"salt\":\"test\"}".to_vec(), None)
        .await
        .unwrap();
    record_previous(bucket.as_ref()).await;
    bucket
}

async fn record_previous(bucket: &dyn Backend) {
    let state = DataVersion {
        version: REVISION,
        min_reader: STREAM_READER_FLOOR,
        ..Default::default()
    };
    let _ = Singleton::new(DATA_VERSION)
        .put(bucket, &cipher(), &state, None)
        .await
        .unwrap();
}

fn by_names(scopes: &[ApiScope]) -> ApiGrant {
    ApiGrant {
        scopes: scopes.iter().copied().collect(),
        ..ApiGrant::default()
    }
}

async fn store(bucket: &dyn Backend, api: ApiGrant) -> Uid {
    let uid = Uid::new();
    let token = PersonalAccessToken {
        uid: uid.clone(),
        token_hash: access::hash_token(uid.as_str()),
        scopes: BTreeMap::from([(Uid::new(), Permission::Developer)]),
        api: Some(api),
        ..Default::default()
    };
    assert_eq!(token.put(bucket, &cipher(), None).await.unwrap(), Cas::Ok);
    uid
}

async fn token(bucket: &dyn Backend, uid: &Uid) -> PersonalAccessToken {
    access::get_pat(bucket, &cipher(), uid.as_str()).await.unwrap().unwrap()
}

async fn tokens(bucket: &dyn Backend) -> usize {
    bucket.list_prefix(".conf/pat/").await.unwrap().len()
}

async fn data_version(bucket: &dyn Backend) -> (u32, u32) {
    let stored = migrations::stored_version(bucket, &cipher()).await.unwrap();
    (stored.version, stored.min_reader)
}

async fn capture(live: &Arc<dyn Backend>, dest: &Arc<dyn Backend>) {
    let mut run = BackupRun::starting("test", Trigger::Cli);
    snapshot::capture(live, &cipher(), dest, &cipher(), "s1", &[Class::Entities], 2, &mut run)
        .await
        .unwrap();
    assert_eq!(run.failures_total, 0, "{run:?}");
}

async fn restore(backup: &Arc<dyn Backend>, live: &dyn Backend) {
    let report = snapshot::restore(backup, &cipher(), live, &cipher(), "s1", Mode::Apply)
        .await
        .unwrap();
    assert!(report.failures.is_empty(), "{report:?}");
}

async fn replicate(live: &Arc<dyn Backend>, dest: &Arc<dyn Backend>) -> BackupRun {
    let mut run = BackupRun::starting("test", Trigger::Cli);
    let everything = Selection::default();
    replica::sync(live, &cipher(), dest, everything, 1, ReplicaFloor::Keep, &mut run)
        .await
        .unwrap();
    run
}

/// `live` with [`TOKENS`] older tokens, where the last one is edited right
/// before a copy that already took the floor reads it with `call`. The others
/// keep the two in different batches.
async fn edited_meanwhile(live: &Arc<dyn Backend>, call: Before) -> Arc<Interrupted> {
    let mut last = store(live.as_ref(), by_names(&[ApiScope::RepoWrite])).await;
    for _ in 1..TOKENS {
        last = last.max(store(live.as_ref(), by_names(&[ApiScope::RepoWrite])).await);
    }
    let key = format!(".conf/pat/{last}.json");
    let (bucket, edited) = (Arc::clone(live), key.clone());
    let edit = async move {
        migrations::raise_reader_floor(bucket.as_ref(), &cipher(), TOKEN_READER_FLOOR)
            .await
            .unwrap();
        let mut token = token(bucket.as_ref(), &last).await;
        token.api = Some(token.api.unwrap().translated().into_owned());
        let (_, etag) = bucket.get(&edited).await.unwrap();
        let stored = token.put(bucket.as_ref(), &cipher(), etag.as_deref()).await;
        assert_eq!(stored.unwrap(), Cas::Ok);
    };
    Arc::new(Interrupted::new(Arc::clone(live), call, key, edit))
}

#[tokio::test]
async fn a_backup_of_the_previous_release_brings_back_tokens_worth_the_same() {
    let dirs = [(); 3].map(|()| tempfile::tempdir().unwrap());
    let old = previous(dirs[0].path()).await;
    let mut before = Vec::new();
    for scope in ApiScope::ALL {
        let uid = store(old.as_ref(), by_names(&[scope])).await;
        before.push(token(old.as_ref(), &uid).await);
    }
    let backup = backend(dirs[1].path());
    capture(&old, &backup).await;
    // A bucket this release has already migrated, with a token of its own.
    let live = previous(dirs[2].path()).await;
    store(live.as_ref(), by_names(&[ApiScope::RepoRead])).await;
    migrations::run_pending(&live, &cipher(), Step::Contract).await.unwrap();
    assert_eq!(data_version(live.as_ref()).await, (5, TOKEN_READER_FLOOR));

    restore(&backup, live.as_ref()).await;

    for was in &before {
        let now = token(live.as_ref(), &was.uid).await;
        assert_eq!(now.api, was.api, "it comes back as it was");
        assert!(gitquarry_core::auth::domain::pat::covers(&now, was));
    }
    // Pending again, for what came back.
    assert_eq!(data_version(live.as_ref()).await, (REVISION, TOKEN_READER_FLOOR));
    migrations::run_pending(&live, &cipher(), Step::Contract).await.unwrap();
    for was in &before {
        let now = token(live.as_ref(), &was.uid).await.api.unwrap();
        assert_eq!(now, *was.api.as_ref().unwrap().translated());
        assert!(!now.is_older_form());
    }
}

#[tokio::test]
async fn a_restored_token_raises_the_floor_the_snapshot_took_too_early() {
    let dirs = [(); 3].map(|()| tempfile::tempdir().unwrap());
    let live = previous(dirs[0].path()).await;
    let raced = edited_meanwhile(&live, Before::Get).await;
    let backup = backend(dirs[1].path());
    capture(&(raced.clone() as Arc<dyn Backend>), &backup).await;
    assert!(raced.happened().await);
    let fresh = backend(dirs[2].path());

    restore(&backup, fresh.as_ref()).await;

    assert_eq!(tokens(fresh.as_ref()).await, TOKENS);
    let (_, floor) = data_version(fresh.as_ref()).await;
    assert_eq!(floor, TOKEN_READER_FLOOR);
}

#[tokio::test]
async fn a_token_edited_during_a_backup_stays_out_of_a_replica_that_keeps_its_floor() {
    let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
    let live = previous(dirs[0].path()).await;
    // The way back to 0.8.0, which that release wrote.
    let kept = previous(dirs[1].path()).await;
    let raced = edited_meanwhile(&live, Before::Get).await;

    let run = replicate(&(raced.clone() as Arc<dyn Backend>), &kept).await;

    assert!(raced.happened().await);
    assert_eq!(run.failures_total, 1, "{run:?}");
    assert!(run.failures[0].contains(".conf/pat/"), "{run:?}");
    assert_eq!(tokens(kept.as_ref()).await, TOKENS - 1);
    assert_eq!(data_version(kept.as_ref()).await, (REVISION, STREAM_READER_FLOOR));
}

#[tokio::test]
async fn a_token_edited_during_a_backup_raises_the_floor_of_a_replica_of_this_release() {
    let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
    let live = previous(dirs[0].path()).await;
    let replica = backend(dirs[1].path());
    let raced = edited_meanwhile(&live, Before::Get).await;

    let run = replicate(&(raced.clone() as Arc<dyn Backend>), &replica).await;

    assert!(raced.happened().await);
    assert_eq!(run.failures_total, 0, "{run:?}");
    assert_eq!(tokens(replica.as_ref()).await, TOKENS);
    assert_eq!(data_version(replica.as_ref()).await, (REVISION, TOKEN_READER_FLOOR));
}

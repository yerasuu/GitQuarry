//! Access tokens through a backup and back: a restore brings none back, and one that
//! 0.8.0 would spoil never lands in a bucket that release can still open.

use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, PersonalAccessToken};
use gitquarry_core::backup::inventory::{Class, Selection};
use gitquarry_core::backup::replica;
use gitquarry_core::backup::replica_floor::ReplicaFloor;
use gitquarry_core::backup::report::{BackupRun, Trigger};
use gitquarry_core::backup::restore_credentials::{CredentialKind, RevokedCredentials};
use gitquarry_core::backup::restore_repo::Mode;
use gitquarry_core::backup::snapshot;
use gitquarry_core::migrations::{self, DataVersion, STREAM_READER_FLOOR, TOKEN_READER_FLOOR};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas, list_all_keys};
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

/// Nobody tells a token that was revoked from one lost, and neither what it was
/// narrowed to.
#[tokio::test]
async fn a_restore_brings_back_no_token_nor_what_one_could_do() {
    let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
    let live = previous(dirs[0].path()).await;
    let narrowed = store(live.as_ref(), by_names(&[ApiScope::RepoAdmin])).await;
    let revoked = store(live.as_ref(), by_names(&[ApiScope::RepoWrite])).await;
    let backup = backend(dirs[1].path());
    capture(&live, &backup).await;
    let (_, etag) = live.get(&format!(".conf/pat/{narrowed}.json")).await.unwrap();
    let less = PersonalAccessToken {
        scopes: BTreeMap::new(),
        api: Some(by_names(&[ApiScope::RepoRead])),
        ..token(live.as_ref(), &narrowed).await
    };
    assert_eq!(
        less.put(live.as_ref(), &cipher(), etag.as_deref()).await.unwrap(),
        Cas::Ok
    );
    PersonalAccessToken::delete(live.as_ref(), &cipher(), revoked.as_str())
        .await
        .unwrap();
    let made_since = store(live.as_ref(), by_names(&[ApiScope::RepoRead])).await;
    let stored = tokens(live.as_ref()).await;
    let indexes = list_all_keys(live.as_ref(), ".conf/pat.index/").await.unwrap();

    for mode in [Mode::DryRun, Mode::Apply] {
        let report = snapshot::restore(&backup, &cipher(), live.as_ref(), &cipher(), "s1", mode).await;
        let report = report.unwrap();
        assert!(report.failures.is_empty(), "{report:?}");
        let expected = RevokedCredentials {
            kind: CredentialKind::AccessToken,
            count: 1,
        };
        assert_eq!(report.revoked, [expected], "{mode:?}");

        assert_eq!(tokens(live.as_ref()).await, stored, "{mode:?}");
        let back = access::get_pat(live.as_ref(), &cipher(), revoked.as_str()).await;
        assert!(back.unwrap().is_none(), "{mode:?}");
        let now = token(live.as_ref(), &narrowed).await;
        assert_eq!(
            (now.scopes, now.api),
            (less.scopes.clone(), less.api.clone()),
            "{mode:?}"
        );
        token(live.as_ref(), &made_since).await;
        assert_eq!(
            list_all_keys(live.as_ref(), ".conf/pat.index/").await.unwrap(),
            indexes,
            "{mode:?}"
        );
    }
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

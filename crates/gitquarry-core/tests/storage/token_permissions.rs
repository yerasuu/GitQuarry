//! Data migration 5: API tokens stored by scope names, as releases up to 0.8.0
//! did, are stored by permissions, and none does more or less for it.

use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, PersonalAccessToken};
use gitquarry_core::migrations::token_permissions;
use gitquarry_core::migrations::{self, DataVersion, Mode, Outcome, STREAM_READER_FLOOR, Step, TOKEN_READER_FLOOR};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas, list_all_keys};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{backend, cipher};
use s3db::{Entity, Singleton};
use std::collections::BTreeMap;
use std::sync::Arc;

/// The data revision of 0.8.0.
const REVISION: u32 = 4;

struct Bucket {
    backend: Arc<dyn Backend>,
    _dir: tempfile::TempDir,
}

impl Bucket {
    /// As 0.8.0 leaves one after its own contract step.
    async fn new() -> Bucket {
        let dir = tempfile::tempdir().unwrap();
        let bucket = Bucket {
            backend: backend(dir.path()),
            _dir: dir,
        };
        let state = DataVersion {
            version: REVISION,
            min_reader: STREAM_READER_FLOOR,
            ..Default::default()
        };
        let _ = Singleton::new(".conf/data-version.json")
            .put(bucket.backend.as_ref(), &cipher(), &state, None)
            .await
            .unwrap();
        bucket
    }

    async fn token(&self, scopes: &[ApiScope]) -> Uid {
        let api = ApiGrant {
            scopes: scopes.iter().copied().collect(),
            ..ApiGrant::default()
        };
        self.store(Some(api)).await
    }

    async fn store(&self, api: Option<ApiGrant>) -> Uid {
        let uid = Uid::new();
        let token = PersonalAccessToken {
            token_hash: access::hash_token(uid.as_str()),
            uid: uid.clone(),
            scopes: BTreeMap::from([(Uid::new(), Permission::Developer)]),
            expires_at: Some("2999-01-01T00:00:00Z".to_string()),
            api,
            ..Default::default()
        };
        assert_eq!(
            token.put(self.backend.as_ref(), &cipher(), None).await.unwrap(),
            Cas::Ok
        );
        uid
    }

    async fn find(&self, uid: &Uid) -> Option<PersonalAccessToken> {
        access::get_pat(self.backend.as_ref(), &cipher(), uid.as_str())
            .await
            .unwrap()
    }

    async fn grant(&self, uid: &Uid) -> ApiGrant {
        self.find(uid).await.unwrap().api.unwrap()
    }

    async fn revision(&self) -> (u32, u32) {
        let stored = migrations::stored_version(self.backend.as_ref(), &cipher())
            .await
            .unwrap();
        (stored.version, stored.min_reader)
    }

    async fn tokens(&self) -> Vec<(String, Vec<u8>)> {
        let mut tokens = Vec::new();
        for key in list_all_keys(self.backend.as_ref(), ".conf/pat/").await.unwrap() {
            let sealed = self.backend.get(&key).await.unwrap().0;
            tokens.push((key, sealed));
        }
        tokens
    }

    async fn run(&self, mode: Mode) -> Outcome {
        token_permissions::run(&self.backend, &cipher(), mode).await.unwrap()
    }

    /// The pass with `write` landing right before it writes the token `uid`.
    async fn run_beside(&self, uid: &Uid, write: impl Future<Output = ()> + Send + 'static) -> Outcome {
        let key = format!(".conf/pat/{uid}.json");
        let live = Arc::new(Interrupted::new(Arc::clone(&self.backend), Before::Put, key, write));
        let raced: Arc<dyn Backend> = live.clone();
        let outcome = token_permissions::run(&raced, &cipher(), Mode::Apply).await.unwrap();
        assert!(live.happened().await, "the pass never wrote the token");
        outcome
    }
}

#[tokio::test]
async fn it_waits_for_the_contract_step_on_a_bucket_of_the_previous_release() {
    let bucket = Bucket::new().await;
    let uid = bucket.token(&[ApiScope::RepoWrite]).await;
    let before = bucket.tokens().await;

    let applied = migrations::run_pending(&bucket.backend, &cipher(), Step::Rolling)
        .await
        .unwrap();

    assert!(applied.is_empty(), "{applied:?}");
    let waiting = migrations::awaiting_contract(bucket.backend.as_ref(), &cipher())
        .await
        .unwrap();
    assert_eq!(
        waiting.iter().map(|m| m.name).collect::<Vec<_>>(),
        ["token-permissions"]
    );
    assert_eq!(bucket.tokens().await, before);
    assert_eq!(bucket.revision().await, (REVISION, STREAM_READER_FLOOR));
    assert!(bucket.grant(&uid).await.is_older_form());
}

#[tokio::test]
async fn each_token_is_stored_by_what_its_names_mean() {
    let bucket = Bucket::new().await;
    let mut older = Vec::new();
    for scope in ApiScope::ALL {
        older.push(bucket.token(&[scope]).await);
    }
    older.push(bucket.token(&ApiScope::ALL).await);
    let git = bucket.store(None).await;
    let mut before = Vec::new();
    for uid in &older {
        before.push(bucket.find(uid).await.unwrap());
    }
    let sealed = bucket.tokens().await;

    let planned = bucket.run(Mode::Report).await;
    assert_eq!((planned.changed, planned.incomplete), (older.len(), 0));
    assert_eq!(bucket.tokens().await, sealed, "a dry run writes nothing");
    assert_eq!(bucket.revision().await, (REVISION, STREAM_READER_FLOOR));

    let applied = migrations::run_pending(&bucket.backend, &cipher(), Step::Contract)
        .await
        .unwrap();
    assert_eq!(applied[0].0.name, "token-permissions");
    assert_eq!(applied[0].1, planned);
    assert_eq!(bucket.revision().await, (5, TOKEN_READER_FLOOR));

    for was in before {
        let now = bucket.find(&was.uid).await.unwrap();
        let expected = was.api.as_ref().unwrap().translated().into_owned();
        assert_eq!(now.api, Some(expected));
        assert_eq!(now.scopes, was.scopes);
        assert_eq!(now.token_hash, was.token_hash);
        assert_eq!(now.expires_at, was.expires_at);
        assert_eq!(now.updated_at, was.updated_at);
    }
    assert!(bucket.find(&git).await.unwrap().api.is_none());

    let migrated = bucket.tokens().await;
    assert_eq!(bucket.run(Mode::Apply).await, Outcome::clean());
    assert_eq!(bucket.tokens().await, migrated, "a second pass writes nothing");
}

#[tokio::test]
async fn a_bucket_with_nothing_to_translate_keeps_its_floor() {
    let bucket = Bucket::new().await;
    bucket.store(None).await;

    migrations::run_pending(&bucket.backend, &cipher(), Step::Contract)
        .await
        .unwrap();

    assert_eq!(bucket.revision().await, (5, STREAM_READER_FLOOR));
}

/// One it can't read stops the stamp, not the others, and the next run ends it.
#[tokio::test]
async fn a_pass_that_stops_half_way_is_finished_by_the_next() {
    let bucket = Bucket::new().await;
    let one = bucket.token(&[ApiScope::RepoRead]).await;
    let two = bucket.token(&[ApiScope::TrackerWrite]).await;
    let key = format!(".conf/pat/{two}.json");
    let (sealed, etag) = bucket.backend.get(&key).await.unwrap();
    let damaged = bucket.backend.put_cas(&key, b"damaged".to_vec(), etag.as_deref()).await;
    assert_eq!(damaged.unwrap(), Cas::Ok);

    let applied = migrations::run_pending(&bucket.backend, &cipher(), Step::Contract)
        .await
        .unwrap();

    assert_eq!(applied[0].1.incomplete, 1);
    assert_eq!(bucket.revision().await, (REVISION, TOKEN_READER_FLOOR));
    let translated = bucket.grant(&one).await;
    assert!(!translated.is_older_form());

    let (_, etag) = bucket.backend.get(&key).await.unwrap();
    let mended = bucket.backend.put_cas(&key, sealed, etag.as_deref()).await;
    assert_eq!(mended.unwrap(), Cas::Ok);
    migrations::run_pending(&bucket.backend, &cipher(), Step::Contract)
        .await
        .unwrap();

    assert_eq!(bucket.revision().await, (5, TOKEN_READER_FLOOR));
    assert!(!bucket.grant(&two).await.is_older_form());
    assert_eq!(bucket.grant(&one).await, translated);
}

#[tokio::test]
async fn a_token_revoked_meanwhile_does_not_come_back() {
    let bucket = Bucket::new().await;
    let uid = bucket.token(&[ApiScope::RepoWrite]).await;
    let (live, key) = (Arc::clone(&bucket.backend), format!(".conf/pat/{uid}.json"));

    let outcome = bucket
        .run_beside(&uid, async move {
            live.delete(&key).await.unwrap().ensure_complete().unwrap();
        })
        .await;

    assert_eq!(outcome.incomplete, 0);
    assert!(bucket.find(&uid).await.is_none());
}

#[tokio::test]
async fn a_token_narrowed_meanwhile_stays_narrow() {
    let bucket = Bucket::new().await;
    let uid = bucket.token(&[ApiScope::RepoAdmin]).await;
    let (live, narrowed) = (Arc::clone(&bucket.backend), uid.clone());

    let outcome = bucket
        .run_beside(&uid, async move {
            gitquarry_test_support::stored_by_names(live.as_ref(), &cipher(), &narrowed, &[ApiScope::RepoRead]).await;
        })
        .await;

    assert_eq!(outcome.incomplete, 0);
    let grant = bucket.grant(&uid).await;
    assert!(!grant.is_older_form());
    assert_eq!(grant.names(), [ApiScope::RepoRead].into());
    assert!(!grant.adds_created);
}

/// The floor comes first: 0.8.0 must never open a bucket with one it would spoil.
#[tokio::test]
async fn the_floor_is_raised_before_the_first_token_is_rewritten() {
    let bucket = Bucket::new().await;
    let uid = bucket.token(&[ApiScope::RepoWrite]).await;
    let live = Arc::clone(&bucket.backend);

    bucket
        .run_beside(&uid, async move {
            let stored = migrations::stored_version(live.as_ref(), &cipher()).await.unwrap();
            assert_eq!(stored.min_reader, TOKEN_READER_FLOOR);
        })
        .await;
}

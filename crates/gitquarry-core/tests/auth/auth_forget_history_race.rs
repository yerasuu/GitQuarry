//! What a revocation leaves behind when another one of the same credential, or
//! a failed request, gets in its way: never something that breaks the next.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{Permission, PersonalAccessToken};
use gitquarry_core::auth::federation_token::{forget_revoked_tokens, revoke_stored_tokens_of};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas, list_all_keys, put_json};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::undeletable::Undeletable;
use gitquarry_test_support::{account, backend, cipher, ctx};
use s3db::{Collection, Entity};
use std::collections::BTreeMap;
use std::sync::Arc;

async fn mint(ctx: &AppContext, owner: &Uid) -> String {
    let scopes = BTreeMap::from([(Uid::new(), Permission::Developer)]);
    let (token, _) = pat::create(ctx, owner, "t", scopes, Lifetime::Default)
        .await
        .unwrap()
        .unwrap();
    token.uid.to_string()
}

async fn history(ctx: &AppContext) -> Vec<String> {
    list_all_keys(ctx.backend().as_ref(), ".conf/pat/.history/")
        .await
        .unwrap()
}

/// Where s3db records when the live version of `uid` is archived.
async fn time_key(ctx: &AppContext, uid: &str) -> String {
    let (_, etag) = PersonalAccessToken::get(ctx.backend().as_ref(), &ctx.cipher, uid)
        .await
        .unwrap();
    format!(".conf/pat/.history/{uid}/{}.meta.json", etag.unwrap())
}

/// The first revocation goes through while the second is between archiving the
/// token and dating the copy, so the time is written for a copy already gone.
#[tokio::test]
async fn revoking_a_token_twice_at_once_does_not_break_later_revocations() {
    let dir = tempfile::tempdir().unwrap();
    let calm = Arc::new(ctx(dir.path()));
    let owner = account(&calm, "alice", None).await.uid;
    let (twice, later) = (mint(&calm, &owner).await, mint(&calm, &owner).await);
    let first = {
        let (calm, owner, twice) = (Arc::clone(&calm), owner.clone(), twice.clone());
        async move { pat::revoke(&calm, &owner, &twice, false).await.unwrap() }
    };
    let time = time_key(&calm, &twice).await;
    let raced = Arc::new(Interrupted::new(Arc::clone(&calm.backend), Before::Put, time, first));
    let second = AppContext {
        backend: Arc::clone(&raced) as Arc<dyn Backend>,
        ..ctx(&dir.path().join("second"))
    };

    pat::revoke(&second, &owner, &twice, false).await.unwrap();

    assert!(raced.happened().await);
    pat::revoke(&calm, &owner, &later, false).await.unwrap();
    assert_eq!(history(&calm).await, Vec::<String>::new());
}

/// The time holds nothing of the token, so the revocation it stays behind is
/// complete, and the next one clears it.
#[tokio::test]
async fn a_time_the_bucket_keeps_does_not_break_later_revocations() {
    let dir = tempfile::tempdir().unwrap();
    let calm = ctx(dir.path());
    let owner = account(&calm, "alice", None).await.uid;
    let (first, later) = (mint(&calm, &owner).await, mint(&calm, &owner).await);
    let time = time_key(&calm, &first).await;
    let refusing = AppContext {
        backend: Undeletable::over(Arc::clone(&calm.backend), &time),
        ..ctx(&dir.path().join("refusing"))
    };

    pat::revoke(&refusing, &owner, &first, false).await.unwrap();
    assert_eq!(history(&calm).await, [time]);

    pat::revoke(&calm, &owner, &later, false).await.unwrap();
    assert_eq!(history(&calm).await, Vec::<String>::new());
}

/// Only the archived copy names the entry, so it stays until a later purge has
/// deleted both (#1237).
#[tokio::test]
async fn an_index_entry_the_bucket_keeps_goes_with_the_next_revocation() {
    let dir = tempfile::tempdir().unwrap();
    let calm = ctx(dir.path());
    let owner = account(&calm, "alice", None).await.uid;
    let (first, later) = (mint(&calm, &owner).await, mint(&calm, &owner).await);
    let refusing = AppContext {
        backend: Undeletable::over(Arc::clone(&calm.backend), ".conf/pat.index/"),
        ..ctx(&dir.path().join("refusing"))
    };

    let error = pat::revoke(&refusing, &owner, &first, false).await.unwrap_err();

    assert!(error.is::<pat::ArchivedTokenKept>(), "{error:#}");
    let (gone, _) = PersonalAccessToken::get(calm.backend().as_ref(), &calm.cipher, &first)
        .await
        .unwrap();
    assert!(gone.is_none());
    let entries = async || {
        list_all_keys(calm.backend().as_ref(), ".conf/pat.index/")
            .await
            .unwrap()
            .len()
    };
    assert_eq!(entries().await, 2);

    pat::revoke(&calm, &owner, &later, false).await.unwrap();

    assert_eq!(entries().await, 0);
    assert_eq!(history(&calm).await, Vec::<String>::new());
}

/// A federation token with its index entry, as federation stores them. Returns
/// the key of the entry.
async fn store_token(bucket: &Arc<dyn Backend>, uid: &str, owner: &str) -> String {
    let hash = format!("{uid:0>64}");
    let token = serde_json::json!({"uid": uid, "owner": owner, "token_hash": hash});
    let index_key = format!(".conf/tokens.index/token_hash/{hash}.json");
    let entry = serde_json::json!({"key": uid});
    for (key, value) in [(&format!(".conf/tokens/{uid}.json"), token), (&index_key, entry)] {
        let stored = put_json(bucket.as_ref(), key, &value, None, &cipher()).await.unwrap();
        assert_eq!(stored, Cas::Ok);
    }
    index_key
}

/// Deletes the tokens of `owner` in a bucket that keeps the index entry at
/// `index_key`: only the archived copy names it from then on.
async fn revoke_keeping(bucket: &Arc<dyn Backend>, owner: &str, index_key: &str) {
    let refusing = Undeletable::over(Arc::clone(bucket), index_key);
    revoke_stored_tokens_of(refusing.as_ref(), &cipher(), owner, &mut Vec::new())
        .await
        .unwrap();
}

/// The purge has already listed the copies when the other token is deleted.
#[tokio::test]
async fn a_purge_keeps_the_copy_of_a_federation_token_deleted_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = backend(dir.path());
    let early = store_token(&bucket, "early", "alice").await;
    let late = store_token(&bucket, "late", "bob").await;
    revoke_keeping(&bucket, "alice", &early).await;
    let tokens = Collection::new(".conf/tokens");
    let versions = tokens.list_versions(bucket.as_ref(), "early").await.unwrap();
    let other = {
        let (bucket, late) = (Arc::clone(&bucket), late.clone());
        async move { revoke_keeping(&bucket, "bob", &late).await }
    };
    let copy = format!(".conf/tokens/.history/early/{}.json", versions[0]);
    let raced = Interrupted::new(Arc::clone(&bucket), Before::Get, copy, other);

    // An error or not: there is a copy left, but not one this purge answers for.
    let _ = forget_revoked_tokens(&raced, &cipher()).await;

    assert!(raced.happened().await);
    let entries = list_all_keys(bucket.as_ref(), ".conf/tokens.index/").await.unwrap();
    assert_eq!(entries, [late]);
    assert_eq!(tokens.list_deleted_names(bucket.as_ref()).await.unwrap(), ["late"]);

    forget_revoked_tokens(bucket.as_ref(), &cipher()).await.unwrap();

    for prefix in [".conf/tokens.index/", ".conf/tokens/.history/"] {
        let left = list_all_keys(bucket.as_ref(), prefix).await.unwrap();
        assert_eq!(left, Vec::<String>::new());
    }
}

/// As a revocation of an earlier version left it (#1274).
#[tokio::test]
async fn a_federation_token_s_time_without_its_copy_is_purged() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = backend(dir.path());
    let index_key = store_token(&bucket, "early", "alice").await;
    revoke_keeping(&bucket, "alice", &index_key).await;
    let keys = list_all_keys(bucket.as_ref(), ".conf/tokens/.history/").await.unwrap();
    let time = keys.iter().find(|key| key.ends_with(".meta.json")).unwrap();
    let refusing = Undeletable::over(Arc::clone(&bucket), time);

    forget_revoked_tokens(refusing.as_ref(), &cipher()).await.unwrap();
    let left = list_all_keys(bucket.as_ref(), ".conf/tokens/.history/").await.unwrap();
    assert_eq!(left, std::slice::from_ref(time));

    forget_revoked_tokens(bucket.as_ref(), &cipher()).await.unwrap();
    let left = list_all_keys(bucket.as_ref(), ".conf/tokens/.history/").await.unwrap();
    assert_eq!(left, Vec::<String>::new());
}

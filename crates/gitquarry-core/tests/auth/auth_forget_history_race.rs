//! What a revocation leaves behind when another one of the same credential, or
//! a failed request, gets in its way: never something that breaks the next.

use gitquarry_core::auth::federation_token::{forget_revoked_tokens, revoke_stored_tokens_of};
use gitquarry_core::storage::{Backend, Cas, list_all_keys, put_json};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::undeletable::Undeletable;
use gitquarry_test_support::{backend, cipher};
use s3db::Collection;
use std::sync::Arc;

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

//! What revoking a token or unlinking a credential leaves behind when another
//! request, or a failed one, gets in its way: never something that breaks the
//! next.

use gitquarry_federation::domain::token::{create, forget_revoked, revoke};
use gitquarry_federation::entities::AccessToken;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::undeletable::Undeletable;
use gitquarry_test_support::{backend, cipher};
use gitquarry_wire::Uid;
use s3db::{Backend, Entity, list_all_keys};
use std::collections::BTreeSet;
use std::sync::Arc;

async fn mint(bucket: &Arc<dyn Backend>, owner: &str) -> Arc<AccessToken> {
    let repos = BTreeSet::from([Uid::new()]);
    let created = create(bucket.as_ref(), &cipher(), owner, "t", repos, false, None).await;
    Arc::new(created.unwrap().unwrap().0)
}

async fn revoked(bucket: &dyn Backend, token: &AccessToken) -> anyhow::Result<bool> {
    revoke(bucket, &cipher(), &token.owner, token.uid.as_str()).await
}

async fn keys(bucket: &Arc<dyn Backend>, prefix: &str) -> Vec<String> {
    list_all_keys(bucket.as_ref(), prefix).await.unwrap()
}

const HISTORY: &str = ".conf/tokens/.history/";
const INDEX: &str = ".conf/tokens.index/token_hash/";

/// Where s3db archives the live version of `token`, without the suffix.
async fn archive_of(bucket: &Arc<dyn Backend>, token: &AccessToken) -> String {
    let uid = token.uid.as_str();
    let (_, etag) = AccessToken::get(bucket.as_ref(), &cipher(), uid).await.unwrap();
    format!("{HISTORY}{uid}/{}", etag.unwrap())
}

/// The purge has already listed the copies when the other token is deleted, and
/// that revocation can't release its index entry: only the copy names it.
#[tokio::test]
async fn a_purge_keeps_the_copy_of_a_token_revoked_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = backend(dir.path());
    let (early, late) = (mint(&bucket, "alice").await, mint(&bucket, "bob").await);
    let copy = format!("{}.json", archive_of(&bucket, &early).await);
    let entry = format!("{INDEX}{}.json", late.token_hash);
    let other = {
        let refusing = Undeletable::over(Arc::clone(&bucket), &entry);
        let late = Arc::clone(&late);
        async move { drop(revoked(refusing.as_ref(), &late).await.unwrap_err()) }
    };
    let raced = Interrupted::new(Arc::clone(&bucket), Before::Get, copy, other);

    // An error or not: there is a copy left, but not one this purge answers for.
    let _ = revoked(&raced, &early).await;

    assert!(raced.happened().await);
    assert_eq!(keys(&bucket, INDEX).await, [entry]);
    let deleted = AccessToken::COLLECTION.list_deleted_names(bucket.as_ref()).await;
    assert_eq!(deleted.unwrap(), [late.uid.as_str()]);

    forget_revoked(bucket.as_ref(), &cipher()).await.unwrap();

    assert_eq!(keys(&bucket, INDEX).await, Vec::<String>::new());
    assert_eq!(keys(&bucket, HISTORY).await, Vec::<String>::new());
}

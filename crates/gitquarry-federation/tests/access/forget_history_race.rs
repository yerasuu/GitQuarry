//! What revoking a token or unlinking a credential leaves behind when another
//! request, or a failed one, gets in its way: never something that breaks the
//! next.

use gitquarry_federation::access;
use gitquarry_federation::domain::token::{create, forget_revoked, revoke};
use gitquarry_federation::entities::{AccessToken, Peer};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::undeletable::Undeletable;
use gitquarry_test_support::{backend, cipher};
use gitquarry_wire::Uid;
use s3db::{Backend, Entity, list_all_keys};
use std::collections::BTreeSet;
use std::sync::Arc;

async fn mint(bucket: &Arc<dyn Backend>, owner: &str) -> Arc<AccessToken> {
    let repos = BTreeSet::from([Uid::new()]);
    let created = create(
        bucket.as_ref(),
        &cipher(),
        &gitquarry_test_support::token_owner(owner),
        "t",
        repos,
        false,
        None,
    )
    .await;
    Arc::new(created.unwrap().unwrap().0)
}

async fn revoked(bucket: &dyn Backend, token: &AccessToken) -> anyhow::Result<bool> {
    let owner = gitquarry_test_support::token_owner(&token.owner);
    revoke(bucket, &cipher(), &owner, token.uid.as_str()).await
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

/// The first revocation goes through while the second is between archiving the
/// token and dating the copy, so the time is written for a copy already gone.
#[tokio::test]
async fn revoking_a_token_twice_at_once_does_not_break_later_revocations() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = backend(dir.path());
    let (twice, later) = (mint(&bucket, "alice").await, mint(&bucket, "alice").await);
    let first = {
        let (bucket, twice) = (Arc::clone(&bucket), Arc::clone(&twice));
        async move { assert!(revoked(bucket.as_ref(), &twice).await.unwrap()) }
    };
    let time = format!("{}.meta.json", archive_of(&bucket, &twice).await);
    let raced = Interrupted::new(Arc::clone(&bucket), Before::Put, time, first);

    revoked(&raced, &twice).await.unwrap();

    assert!(raced.happened().await);
    assert!(revoked(bucket.as_ref(), &later).await.unwrap());
    assert_eq!(keys(&bucket, HISTORY).await, Vec::<String>::new());
}

/// The time holds nothing of the token, so the revocation it stays behind is
/// complete, and the next one clears it.
#[tokio::test]
async fn a_time_the_bucket_keeps_does_not_break_later_revocations() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = backend(dir.path());
    let (first, later) = (mint(&bucket, "alice").await, mint(&bucket, "alice").await);
    let time = format!("{}.meta.json", archive_of(&bucket, &first).await);
    let refusing = Undeletable::over(Arc::clone(&bucket), &time);

    assert!(revoked(refusing.as_ref(), &first).await.unwrap());
    assert_eq!(keys(&bucket, HISTORY).await, [time]);

    assert!(revoked(bucket.as_ref(), &later).await.unwrap());
    assert_eq!(keys(&bucket, HISTORY).await, Vec::<String>::new());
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

#[tokio::test]
async fn a_time_the_bucket_keeps_does_not_break_later_unlinks() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = backend(dir.path());
    let user = Uid::new();
    let root = format!(".conf/peer-tokens/{user}");
    for peer in ["acme", "other"] {
        let peer = Peer {
            name: peer.to_string(),
            ..Default::default()
        };
        access::set_peer_credential(bucket.as_ref(), &cipher(), &user, &peer, "token_a", "")
            .await
            .unwrap();
    }
    let (_, etag) = bucket.get(&format!("{root}/acme.json")).await.unwrap();
    let time = format!("{root}/.history/acme/{}.meta.json", etag.unwrap());
    let refusing = Undeletable::over(Arc::clone(&bucket), &time);

    access::delete_peer_credential(refusing.as_ref(), &cipher(), &user, "acme")
        .await
        .unwrap();
    assert_eq!(keys(&bucket, &format!("{root}/.history/")).await, [time]);

    access::delete_peer_credential(bucket.as_ref(), &cipher(), &user, "other")
        .await
        .unwrap();
    assert_eq!(keys(&bucket, &format!("{root}/.history/")).await, Vec::<String>::new());
}

/// Every credential of `user`, archived or not, that holds `secret`.
async fn keys_holding(bucket: &Arc<dyn Backend>, user: &Uid, secret: &str) -> Vec<String> {
    let mut found = Vec::new();
    for key in keys(bucket, &format!(".conf/peer-tokens/{user}/")).await {
        let (sealed, _) = bucket.get(&key).await.unwrap();
        let plain = cipher().open(&key, &sealed).unwrap();
        if plain.windows(secret.len()).any(|window| window == secret.as_bytes()) {
            found.push(key);
        }
    }
    found
}

fn acme() -> Peer {
    Peer {
        name: "acme".to_string(),
        ..Default::default()
    }
}

/// The purge of unlinked credentials leaves out the peers linked now (#1280).
#[tokio::test]
async fn linking_a_peer_again_does_not_keep_the_copy_of_the_credential_before() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = backend(dir.path());
    let user = Uid::new();
    let link = async |secret| {
        access::set_peer_credential(bucket.as_ref(), &cipher(), &user, &acme(), secret, "")
            .await
            .unwrap();
    };
    link("token_old").await;
    let refusing = Undeletable::over(Arc::clone(&bucket), &format!(".conf/peer-tokens/{user}/.history/"));
    access::delete_peer_credential(refusing.as_ref(), &cipher(), &user, "acme")
        .await
        .unwrap_err();
    assert_eq!(keys_holding(&bucket, &user, "token_old").await.len(), 1);

    link("token_new").await;

    assert_eq!(keys_holding(&bucket, &user, "token_old").await, Vec::<String>::new());
    assert_eq!(keys_holding(&bucket, &user, "token_new").await.len(), 1);
}

/// The peer is linked again between the unlink and its purge, by a request that
/// couldn't delete the copy itself (#1280).
#[tokio::test]
async fn unlinking_a_credential_purges_its_copy_also_when_the_peer_is_linked_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = backend(dir.path());
    let user = Uid::new();
    let root = format!(".conf/peer-tokens/{user}");
    access::set_peer_credential(bucket.as_ref(), &cipher(), &user, &acme(), "token_old", "")
        .await
        .unwrap();
    let relink = {
        let refusing = Undeletable::over(Arc::clone(&bucket), &format!("{root}/.history/"));
        let user = user.clone();
        async move {
            access::set_peer_credential(refusing.as_ref(), &cipher(), &user, &acme(), "token_new", "")
                .await
                .unwrap();
        }
    };
    // The record of the deletion is written before it and settled after it.
    let settled = format!("{root}/.deleted/");
    let raced = Interrupted::new(Arc::clone(&bucket), Before::PutUnder, settled, relink).skipping(1);

    access::delete_peer_credential(&raced, &cipher(), &user, "acme")
        .await
        .unwrap();

    assert!(raced.happened().await);
    assert_eq!(keys_holding(&bucket, &user, "token_old").await, Vec::<String>::new());
    assert_eq!(keys_holding(&bucket, &user, "token_new").await.len(), 1);
}

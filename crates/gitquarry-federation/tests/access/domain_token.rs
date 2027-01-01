use gitquarry_federation::domain::token::*;
use gitquarry_test_support::{backend, cipher};
use std::collections::BTreeSet;

use gitquarry_federation::access;
use gitquarry_federation::entities::{AccessToken, AccessTokenIndexes};
use gitquarry_wire::Uid;
use s3db::{Backend, Cipher, Entity, list_all_keys};

#[tokio::test]
async fn create_rejects_an_empty_repo_set() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    let err = create(
        backend,
        &cipher,
        &gitquarry_test_support::token_owner("alice"),
        "my token",
        BTreeSet::new(),
        false,
        None,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("at least one repo"));
}

#[tokio::test]
async fn create_then_revoke_roundtrips_and_revoke_is_owner_scoped() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    let repos = BTreeSet::from([Uid::from("team/proj".to_string())]);
    let (token, secret) = create(
        backend,
        &cipher,
        &gitquarry_test_support::token_owner("alice"),
        "my token",
        repos,
        false,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(secret.starts_with("token_"));

    let resolved = access::resolve_by_token(backend, &cipher, &secret).await.unwrap();
    assert!(resolved.is_some());

    // A different owner can't revoke it.
    assert!(
        !revoke(
            backend,
            &cipher,
            &gitquarry_test_support::token_owner("bob"),
            token.uid.as_str()
        )
        .await
        .unwrap()
    );
    assert!(
        access::resolve_by_token(backend, &cipher, &secret)
            .await
            .unwrap()
            .is_some()
    );

    assert!(
        revoke(
            backend,
            &cipher,
            &gitquarry_test_support::token_owner("alice"),
            token.uid.as_str()
        )
        .await
        .unwrap()
    );
    assert!(
        access::resolve_by_token(backend, &cipher, &secret)
            .await
            .unwrap()
            .is_none()
    );
}

/// Every key under `.conf/tokens` whose name or opened object contains `hash`.
async fn keys_holding(backend: &dyn Backend, cipher: &Cipher, hash: &str) -> Vec<String> {
    let mut found = Vec::new();
    for key in list_all_keys(backend, ".conf/tokens").await.unwrap() {
        let (sealed, _etag) = backend.get(&key).await.unwrap();
        let plain = cipher.open(&key, &sealed).unwrap();
        if key.contains(hash) || plain.windows(hash.len()).any(|window| window == hash.as_bytes()) {
            found.push(key);
        }
    }
    found
}

#[tokio::test]
async fn revoking_a_token_leaves_no_copy_of_its_hash() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    let repos = BTreeSet::from([Uid::from("team/proj".to_string())]);
    let (token, _secret) = create(
        backend,
        &cipher,
        &gitquarry_test_support::token_owner("alice"),
        "my token",
        repos,
        false,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!keys_holding(backend, &cipher, &token.token_hash).await.is_empty());

    assert!(
        revoke(
            backend,
            &cipher,
            &gitquarry_test_support::token_owner("alice"),
            token.uid.as_str()
        )
        .await
        .unwrap()
    );

    assert_eq!(
        keys_holding(backend, &cipher, &token.token_hash).await,
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn revoking_a_token_archives_nothing_of_its_owner_index() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    let repos = BTreeSet::from([Uid::from("team/proj".to_string())]);
    let (token, _secret) = create(
        backend,
        &cipher,
        &gitquarry_test_support::token_owner("alice"),
        "my token",
        repos,
        false,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    let index = ".conf/index/token-owner/alice/";
    let entry = format!("{index}{}.json", token.uid);
    assert!(list_all_keys(backend, index).await.unwrap().contains(&entry));

    assert!(
        revoke(
            backend,
            &cipher,
            &gitquarry_test_support::token_owner("alice"),
            token.uid.as_str()
        )
        .await
        .unwrap()
    );

    let mut left = list_all_keys(backend, index).await.unwrap();
    // The record that something was deleted, and when.
    left.retain(|key| !key.contains("/.deleted/"));
    assert_eq!(left, Vec::<String>::new());
}

#[tokio::test]
async fn revoking_a_token_purges_the_copy_an_earlier_revocation_left() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    let repos = BTreeSet::from([Uid::from("team/proj".to_string())]);
    let owner = gitquarry_test_support::token_owner("alice");
    let mint = |label: &'static str| create(backend, &cipher, &owner, label, repos.clone(), false, None);
    let (old, _) = mint("old").await.unwrap().unwrap();
    // Revoked the way a server without the purge did, keeping the archive.
    AccessToken::delete(backend, &cipher, old.uid.as_str()).await.unwrap();
    old.release_token_hash(backend, &cipher).await.unwrap();
    assert!(!keys_holding(backend, &cipher, &old.token_hash).await.is_empty());
    let (kept, _) = mint("kept").await.unwrap().unwrap();
    let (other, _) = mint("other").await.unwrap().unwrap();

    assert!(
        revoke(
            backend,
            &cipher,
            &gitquarry_test_support::token_owner("alice"),
            other.uid.as_str()
        )
        .await
        .unwrap()
    );

    assert_eq!(
        keys_holding(backend, &cipher, &old.token_hash).await,
        Vec::<String>::new()
    );
    assert!(
        access::get_token(backend, &cipher, kept.uid.as_str())
            .await
            .unwrap()
            .is_some(),
        "a live token is left alone"
    );
}

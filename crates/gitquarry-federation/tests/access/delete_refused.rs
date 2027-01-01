//! What the bucket refuses to delete is reported as still there (#849).

use gitquarry_federation::access;
use gitquarry_federation::domain::{peer, peer_credential, token};
use gitquarry_federation::entities::Peer;
use gitquarry_test_support::undeletable::Undeletable;
use gitquarry_test_support::{backend, cipher};
use gitquarry_wire::Uid;
use s3db::{Backend, Cipher};
use std::collections::BTreeSet;

async fn link(bucket: &dyn Backend, cipher: &Cipher, peer: Peer) -> Peer {
    let peer = Peer {
        name: "acme".to_string(),
        ..peer
    };
    let _ = access::put_peer(bucket, cipher, &peer, None).await.unwrap();
    peer
}

#[tokio::test]
async fn a_token_the_bucket_keeps_is_not_reported_revoked() {
    let dir = tempfile::tempdir().unwrap();
    let (bucket, cipher) = (Undeletable::over(backend(dir.path()), ".conf/tokens/"), cipher());
    let bucket = bucket.as_ref();
    let repos = BTreeSet::from([Uid::new()]);
    let (token, secret) = token::create(
        bucket,
        &cipher,
        &gitquarry_test_support::token_owner("alice"),
        "ci",
        repos,
        false,
        None,
    )
    .await
    .unwrap()
    .unwrap();

    let err = token::revoke(
        bucket,
        &cipher,
        &gitquarry_test_support::token_owner("alice"),
        token.uid.as_str(),
    )
    .await
    .unwrap_err();

    assert!(err.to_string().contains("still active"), "{err:#}");
    let resolved = access::resolve_by_token(bucket, &cipher, &secret).await.unwrap();
    assert!(resolved.is_some());
    assert_eq!(
        token::list_for_owner(bucket, &cipher, &gitquarry_test_support::token_owner("alice"))
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn a_peer_credential_the_bucket_keeps_is_not_reported_unlinked() {
    let dir = tempfile::tempdir().unwrap();
    let (bucket, cipher) = (Undeletable::over(backend(dir.path()), ".conf/peer-tokens/"), cipher());
    let bucket = bucket.as_ref();
    let acme = Peer {
        web_base_url: "https://acme.example".to_string(),
        git_base_url: "https://acme.example".to_string(),
        ..Default::default()
    };
    let acme = link(bucket, &cipher, acme).await;
    let alice = Uid::new();
    peer_credential::set(bucket, &cipher, &alice, "acme", "token_abc", "")
        .await
        .unwrap();

    let err = peer_credential::delete(bucket, &cipher, &alice, "acme")
        .await
        .unwrap_err();

    assert!(err.to_string().contains("still linked"), "{err:#}");
    let held = peer_credential::get(bucket, &cipher, &alice, &acme).await.unwrap();
    assert!(held.is_some());
}

/// The record of a ban on a name nobody linked is all there is to it, so
/// lifting the ban deletes it.
#[tokio::test]
async fn a_ban_the_bucket_keeps_is_not_reported_lifted() {
    let dir = tempfile::tempdir().unwrap();
    let (bucket, cipher) = (Undeletable::over(backend(dir.path()), ".conf/peers/"), cipher());
    let bucket = bucket.as_ref();
    let banned = Peer {
        banned: true,
        ban_reason: Some("spam".to_string()),
        ..Default::default()
    };
    assert!(link(bucket, &cipher, banned).await.is_stub());
    let transport = gitquarry_federation::validate::PeerTransport::SecureOnly;

    peer::unban(bucket, &cipher, "acme", transport).await.unwrap_err();

    let kept = access::get_peer(bucket, &cipher, "acme").await.unwrap();
    assert!(kept.is_some_and(|p| p.banned));
}

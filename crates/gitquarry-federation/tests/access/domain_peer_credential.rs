use gitquarry_federation::access;
use gitquarry_federation::domain::peer_credential::*;
use gitquarry_federation::entities::Peer;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{backend, cipher};
use gitquarry_wire::Uid;
use s3db::{Backend, Cipher, Collection, list_all_keys};
use std::sync::Arc;

async fn seed_peer(backend: &dyn Backend, cipher: &Cipher, name: &str) {
    let peer = Peer {
        name: name.to_string(),
        web_base_url: format!("https://{name}.example"),
        git_base_url: format!("https://{name}.example"),
        linked_at: "2026-08-05T00:00:00Z".to_string(),
        access_level: Default::default(),
        banned: false,
        ban_reason: None,
        banned_at: None,
        banned_by: String::new(),
        ..Default::default()
    };
    let _ = access::put_peer(backend, cipher, &peer, None).await.unwrap();
}

/// The credential `user_uid` holds for the peer currently linked as `name`.
async fn held(
    backend: &dyn Backend,
    cipher: &Cipher,
    user_uid: &Uid,
    name: &str,
) -> Option<gitquarry_federation::access::PeerCredential> {
    let peer = access::get_peer(backend, cipher, name).await.unwrap().unwrap();
    get(backend, cipher, user_uid, &peer).await.unwrap()
}

#[tokio::test]
async fn set_rejects_a_peer_name_that_isnt_actually_linked() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    let err = set(
        backend,
        &cipher,
        &Uid::new(),
        "not-a-real-peer",
        "token_abc",
        "my label",
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("no such linked peer"));
}

#[tokio::test]
async fn set_then_get_roundtrips_and_a_second_set_overwrites() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    seed_peer(backend, &cipher, "acme").await;
    let user_uid = Uid::new();

    set(backend, &cipher, &user_uid, "acme", "token_first", "first label")
        .await
        .unwrap();
    let credential = held(backend, &cipher, &user_uid, "acme").await.unwrap();
    assert_eq!(credential.secret, "token_first");

    set(backend, &cipher, &user_uid, "acme", "token_second", "second label")
        .await
        .unwrap();
    let credential = held(backend, &cipher, &user_uid, "acme").await.unwrap();
    assert_eq!(credential.secret, "token_second");
    assert_eq!(credential.label, "second label");
}

/// It used to answer that the secret was linked, with the other one stored
/// (#854).
#[tokio::test]
async fn a_secret_set_while_another_is_being_stored_is_the_one_kept() {
    let dir = tempfile::tempdir().unwrap();
    let calm = backend(dir.path());
    let cipher = cipher();
    seed_peer(calm.as_ref(), &cipher, "acme").await;
    let user_uid = Uid::new();
    let (other, other_cipher, uid) = (Arc::clone(&calm), Arc::clone(&cipher), user_uid.clone());
    let raced = Interrupted::new(
        Arc::clone(&calm),
        Before::Put,
        format!(".conf/peer-tokens/{user_uid}/acme.json"),
        async move {
            set(other.as_ref(), &other_cipher, &uid, "acme", "token_other", "")
                .await
                .unwrap();
        },
    );

    set(&raced, &cipher, &user_uid, "acme", "token_mine", "").await.unwrap();

    assert!(raced.happened().await);
    let credential = held(calm.as_ref(), &cipher, &user_uid, "acme").await.unwrap();
    assert_eq!(credential.secret, "token_mine");
}

#[tokio::test]
async fn list_and_delete_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    seed_peer(backend, &cipher, "acme").await;
    seed_peer(backend, &cipher, "other").await;
    let user_uid = Uid::new();

    set(backend, &cipher, &user_uid, "acme", "token_a", "a").await.unwrap();
    set(backend, &cipher, &user_uid, "other", "token_b", "b").await.unwrap();
    let listed = list(backend, &cipher, &user_uid).await.unwrap();
    assert_eq!(
        listed.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(),
        vec!["acme", "other"]
    );

    delete(backend, &cipher, &user_uid, "acme").await.unwrap();
    assert!(held(backend, &cipher, &user_uid, "acme").await.is_none());
    assert!(held(backend, &cipher, &user_uid, "other").await.is_some());
}

/// Every key under `.conf/` whose name or opened object contains `secret`.
async fn keys_holding(backend: &dyn Backend, cipher: &Cipher, secret: &str) -> Vec<String> {
    let mut found = Vec::new();
    for key in list_all_keys(backend, ".conf/").await.unwrap() {
        let (sealed, _etag) = backend.get(&key).await.unwrap();
        let plain = cipher.open(&key, &sealed).unwrap();
        if key.contains(secret) || plain.windows(secret.len()).any(|window| window == secret.as_bytes()) {
            found.push(key);
        }
    }
    found
}

#[tokio::test]
async fn deleting_a_credential_leaves_no_copy_of_its_secret() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    seed_peer(backend, &cipher, "acme").await;
    let user_uid = Uid::new();
    set(backend, &cipher, &user_uid, "acme", "token_337_must_vanish", "a")
        .await
        .unwrap();
    assert_eq!(keys_holding(backend, &cipher, "token_337_must_vanish").await.len(), 1);

    delete(backend, &cipher, &user_uid, "acme").await.unwrap();

    assert_eq!(
        keys_holding(backend, &cipher, "token_337_must_vanish").await,
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn deleting_a_credential_purges_the_copy_an_earlier_deletion_left() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let cipher = cipher();
    seed_peer(backend, &cipher, "acme").await;
    seed_peer(backend, &cipher, "old").await;
    seed_peer(backend, &cipher, "kept").await;
    let user_uid = Uid::new();
    set(backend, &cipher, &user_uid, "old", "token_337_old", "old")
        .await
        .unwrap();
    // Deleted the way a server without the purge did, keeping the archive.
    Collection::new_owned(format!(".conf/peer-tokens/{user_uid}"))
        .delete(backend, &cipher, "old")
        .await
        .unwrap();
    assert!(!keys_holding(backend, &cipher, "token_337_old").await.is_empty());
    set(backend, &cipher, &user_uid, "kept", "token_337_kept", "kept")
        .await
        .unwrap();
    set(backend, &cipher, &user_uid, "acme", "token_337_acme", "acme")
        .await
        .unwrap();

    delete(backend, &cipher, &user_uid, "acme").await.unwrap();

    assert_eq!(
        keys_holding(backend, &cipher, "token_337_old").await,
        Vec::<String>::new()
    );
    let kept = held(backend, &cipher, &user_uid, "kept").await.unwrap();
    assert_eq!(kept.secret, "token_337_kept", "a live credential is left alone");
}

/// A `{:?}` in a log line or an error must not carry what the peer honours.
#[test]
fn debug_output_leaves_the_secret_out() {
    let credential = access::PeerCredential {
        secret: "token_opensesame".to_string(),
        label: "laptop".to_string(),
        ..Default::default()
    };
    let shown = format!("{credential:?}");
    assert!(!shown.contains("opensesame"), "{shown}");
    assert!(shown.contains("laptop"), "{shown}");
}

/// A link from before such URLs were refused keeps them as they were typed.
#[test]
fn debug_output_leaves_the_credentials_in_a_url_out() {
    let url = "https://bob:opensesame@acme.example";
    let peer = Peer {
        name: "acme".to_string(),
        web_base_url: url.to_string(),
        git_base_url: url.to_string(),
        banned_web_url: url.to_string(),
        ..Default::default()
    };
    let credential = access::PeerCredential {
        peer_web_base_url: url.to_string(),
        ..Default::default()
    };
    for shown in [format!("{peer:?}"), format!("{credential:?}")] {
        assert!(!shown.contains("opensesame"), "{shown}");
        assert!(shown.contains("acme.example"), "{shown}");
    }
}

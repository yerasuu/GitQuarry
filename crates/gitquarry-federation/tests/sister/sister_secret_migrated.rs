//! A bucket moved off the `files` engine with `s3db-local-migrate` has each
//! sister's secret under the key that engine lists,
//! `.conf/peer-tokens/<peer>.json`, and nothing under the one it was sealed for.

use gitquarry_federation::entities::Peer;
use gitquarry_federation::state::FederationState;
use gitquarry_federation::{access, sister};
use gitquarry_test_support::federation_state;

const SEALED_FOR: &str = ".conf/peer-tokens//sis.json";
const LISTED: &str = ".conf/peer-tokens/sis.json";

async fn make_sister(state: &FederationState) {
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    let peer = Peer {
        name: "sis".to_string(),
        web_base_url: "https://sis.example".to_string(),
        git_base_url: "https://sis.example".to_string(),
        link_id: "link-sis".to_string(),
        ..Default::default()
    };
    let _ = access::put_peer(backend, cipher, &peer, None).await.unwrap();
    sister::request(backend, cipher, "sis").await.unwrap();
    sister::confirm_after_handshake(backend, cipher, "sis", "shared")
        .await
        .unwrap();
}

async fn holds(state: &FederationState, key: &str) -> bool {
    state.backend.get(key).await.unwrap().1.is_some()
}

async fn put(state: &FederationState, key: &str, body: Vec<u8>) {
    let _ = state.backend.put_cas(key, body, None).await.unwrap();
}

#[tokio::test]
async fn a_sister_goes_on_after_the_bucket_left_the_files_engine() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    make_sister(&state).await;
    let (sealed, _) = state.backend.get(SEALED_FOR).await.unwrap();
    put(&state, LISTED, sealed).await;
    let _ = state.backend.delete(SEALED_FOR).await.unwrap();

    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    let ours = sister::credential_for(backend, cipher, "sis").await.unwrap();
    assert_eq!(ours.as_deref(), Some("shared"));
    let theirs = sister::sister_by_secret(backend, cipher, "shared").await.unwrap();
    assert!(theirs.is_some());

    // Where a backup, which opens it under its own key, finds it from now on.
    assert!(holds(&state, SEALED_FOR).await);
    assert!(!holds(&state, LISTED).await);
}

#[tokio::test]
async fn a_newer_secret_is_never_replaced_by_the_one_that_was_moved() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    make_sister(&state).await;
    put(&state, LISTED, b"an older one".to_vec()).await;

    let ours = sister::credential_for(state.backend.as_ref(), &state.cipher, "sis").await;

    assert_eq!(ours.unwrap().as_deref(), Some("shared"));
}

#[tokio::test]
async fn one_that_does_not_open_is_an_error_and_stays() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    make_sister(&state).await;
    let _ = state.backend.delete(SEALED_FOR).await.unwrap();
    // Sealed for the key it is under, not for the one a secret is stored at.
    let sealed = state
        .cipher
        .seal(LISTED, b"{\"secret\":\"planted\"}", s3db::CompressionStrategy::None)
        .unwrap();
    put(&state, LISTED, sealed).await;

    let ours = sister::credential_for(state.backend.as_ref(), &state.cipher, "sis").await;

    assert!(ours.is_err(), "{ours:?}");
    assert!(holds(&state, LISTED).await);
    assert!(!holds(&state, SEALED_FOR).await);
}

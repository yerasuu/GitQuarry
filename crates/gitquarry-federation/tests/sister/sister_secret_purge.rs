//! The sister secret is filed under the instance itself, whose uid is empty:
//! `.conf/peer-tokens//<peer>.json`. The `files` engine, the default, lists
//! that with a single slash, and what ends a link must find it there.

use gitquarry_federation::entities::Peer;
use gitquarry_federation::state::FederationState;
use gitquarry_federation::{access, domain, sister};
use gitquarry_test_support::{federation_state, files_backend};
use gitquarry_wire::Uid;
use s3db::list_all_keys;
use std::path::Path;
use std::sync::Arc;

fn on_files(root: &Path) -> FederationState {
    FederationState {
        backend: files_backend(&root.join("files")),
        ..Arc::unwrap_or_clone(federation_state(root, "http://127.0.0.1:1"))
    }
}

async fn link(state: &FederationState, name: &str) {
    let peer = Peer {
        name: name.to_string(),
        web_base_url: format!("https://{name}.example"),
        git_base_url: format!("https://{name}.example"),
        link_id: format!("link-{name}"),
        ..Default::default()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
}

async fn request(state: &FederationState, name: &str) -> String {
    sister::request(state.backend.as_ref(), &state.cipher, name)
        .await
        .unwrap()
}

/// Every credential key whose object holds `needle`, opened under the key it
/// is listed as or the one it was sealed for. One that opens as neither counts.
async fn keys_holding(state: &FederationState, needle: &str) -> Vec<String> {
    let mut found = Vec::new();
    for key in list_all_keys(state.backend.as_ref(), ".conf/peer-tokens/")
        .await
        .unwrap()
    {
        let (sealed, _) = state.backend.get(&key).await.unwrap();
        let doubled = key.replacen("peer-tokens/", "peer-tokens//", 1);
        let plain = state
            .cipher
            .open(&key, &sealed)
            .or_else(|_| state.cipher.open(&doubled, &sealed));
        if plain.map_or(true, |p| p.windows(needle.len()).any(|w| w == needle.as_bytes())) {
            found.push(key);
        }
    }
    found
}

#[tokio::test]
async fn unlinking_a_peer_leaves_no_sister_secret_on_the_files_engine() {
    let dir = tempfile::tempdir().unwrap();
    let state = on_files(dir.path());
    link(&state, "acme").await;
    link(&state, "other").await;
    let (staged, kept) = (request(&state, "acme").await, request(&state, "other").await);
    let alice = Uid::new();
    domain::peer_credential::set(state.backend.as_ref(), &state.cipher, &alice, "acme", "of-alice", "a")
        .await
        .unwrap();
    assert_eq!(keys_holding(&state, &staged).await.len(), 1);

    // Twice: the retry of an unlink must not trip over what the first one left.
    for _ in 0..2 {
        domain::peer::delete(state.backend.as_ref(), &state.cipher, "acme")
            .await
            .unwrap();
    }

    assert_eq!(keys_holding(&state, &staged).await, Vec::<String>::new());
    assert_eq!(keys_holding(&state, "of-alice").await, Vec::<String>::new());
    let other = sister::credential_for(state.backend.as_ref(), &state.cipher, "other").await;
    assert_eq!(other.unwrap(), Some(kept));
}

/// Deleting an entry archives a sealed copy of it, which goes too.
#[tokio::test]
async fn ending_a_sister_leaves_no_copy_of_its_secret_on_the_files_engine() {
    let dir = tempfile::tempdir().unwrap();
    let state = on_files(dir.path());
    link(&state, "acme").await;
    let staged = request(&state, "acme").await;

    sister::end(state.backend.as_ref(), &state.cipher, "acme")
        .await
        .unwrap();

    assert_eq!(keys_holding(&state, &staged).await, Vec::<String>::new());
}

/// A bucket copied from the `files` engine to one that tells `//` from `/`
/// has the old secret under the listed key, next to any stored since.
#[tokio::test]
async fn unlinking_a_peer_purges_the_secret_under_both_keys() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    link(&state, "acme").await;
    let staged = request(&state, "acme").await;
    let (sealed, _) = state.backend.get(".conf/peer-tokens//acme.json").await.unwrap();
    let _ = state
        .backend
        .put_cas(".conf/peer-tokens/acme.json", sealed, None)
        .await
        .unwrap();
    assert_eq!(keys_holding(&state, &staged).await.len(), 2);

    domain::peer::delete(state.backend.as_ref(), &state.cipher, "acme")
        .await
        .unwrap();

    assert_eq!(keys_holding(&state, &staged).await, Vec::<String>::new());
}

//! A user's credential toward a peer, and a sister's shared secret, belong
//! to the peer link they were given for, not to whatever is linked under
//! the same name later (FED-D-007, FED-D-008, FED-K-005, FED-H-022).
//! Every fake peer records the bearer secrets it receives, so "never sent"
//! is checked on the wire.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::routing::{get, post};
use gitquarry_federation::entities::{Peer, PeerAccessLevel};
use gitquarry_federation::state::FederationState;
use gitquarry_federation::validate::PeerTransport::AllowInsecure;
use gitquarry_federation::web::router;
use gitquarry_federation::{access, domain, sister};
use gitquarry_test_support::{federation_state, send};
use gitquarry_wire::Uid;
use s3db::{Backend, Cas, Cipher, Collection, Entity, list_all_keys};
use std::sync::{Arc, Mutex};

const SECRET: &str = "token_issued_by_the_first_acme";

struct FakePeer {
    url: String,
    bearers: Arc<Mutex<Vec<String>>>,
}

impl FakePeer {
    fn bearers(&self) -> Vec<String> {
        self.bearers.lock().unwrap().clone()
    }
}

/// Passes `verify_instance` and accepts any PR comment, remembering the
/// `Authorization` it came with.
async fn spawn_fake_peer() -> FakePeer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let bearers = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&bearers);
    let app = axum::Router::new()
        .route(
            "/_api/instance",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    r#"{"name":"acme","version":"1"}"#,
                )
            }),
        )
        .route(
            "/_api/pulls/comment",
            post(move |headers: HeaderMap| {
                let seen = Arc::clone(&seen);
                async move {
                    if let Some(auth) = headers.get(header::AUTHORIZATION) {
                        seen.lock().unwrap().push(auth.to_str().unwrap().to_string());
                    }
                    StatusCode::OK
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    FakePeer { url, bearers }
}

async fn link(state: &FederationState, url: &str) {
    let _ = domain::peer::add(
        state.backend.as_ref(),
        &state.cipher,
        "acme",
        url,
        url,
        PeerAccessLevel::Full,
        false,
        AllowInsecure,
    )
    .await
    .unwrap()
    .expect("acme wasn't linked yet");
}

async fn comment_as(state: &Arc<FederationState>, uid: &Uid) -> StatusCode {
    let body = serde_json::json!({"peer": "acme", "repo": "acme/demo", "number": 1, "body": "hi"});
    let req = Request::post("/_remote_pulls/comment")
        .header("content-type", "application/json")
        .header("x-gitquarry-user-uid", uid.to_string())
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    send(&router(Arc::clone(state)), req).await.status
}

async fn credential_lookup(state: &Arc<FederationState>, uid: &Uid) -> StatusCode {
    let req = Request::get("/_internal-out/credential/acme")
        .header("x-gitquarry-user-uid", uid.to_string())
        .body(Body::empty())
        .unwrap();
    send(&router(Arc::clone(state)), req).await.status
}

/// Every key under `.conf/` whose name or opened object contains `needle`.
async fn keys_holding(backend: &dyn Backend, cipher: &Cipher, needle: &str) -> Vec<String> {
    let mut found = Vec::new();
    for key in list_all_keys(backend, ".conf/").await.unwrap() {
        let (sealed, _etag) = backend.get(&key).await.unwrap();
        let plain = cipher.open(&key, &sealed).unwrap();
        if key.contains(needle) || plain.windows(needle.len()).any(|window| window == needle.as_bytes()) {
            found.push(key);
        }
    }
    found
}

async fn delete_record(state: &FederationState, name: &str) {
    let (_, etag) = Peer::get(state.backend.as_ref(), &state.cipher, name).await.unwrap();
    let deleted = access::delete_peer_object(state.backend.as_ref(), name, &etag.unwrap()).await;
    assert_eq!(deleted.unwrap(), Cas::Ok);
}

#[tokio::test]
async fn deleting_a_peer_purges_every_users_credential_and_its_sister_secret() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let first = spawn_fake_peer().await;
    link(&state, &first.url).await;
    let (alice, bob) = (Uid::new(), Uid::new());
    for uid in [&alice, &bob] {
        domain::peer_credential::set(state.backend.as_ref(), &state.cipher, uid, "acme", SECRET, "a")
            .await
            .unwrap();
    }
    let staged = sister::request(state.backend.as_ref(), &state.cipher, "acme")
        .await
        .unwrap();

    domain::peer::delete(state.backend.as_ref(), &state.cipher, "acme")
        .await
        .unwrap();

    assert_eq!(
        keys_holding(state.backend.as_ref(), &state.cipher, SECRET).await,
        Vec::<String>::new()
    );
    assert_eq!(
        keys_holding(state.backend.as_ref(), &state.cipher, &staged).await,
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn a_peer_linked_again_under_the_same_name_never_receives_the_old_credential() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let first = spawn_fake_peer().await;
    link(&state, &first.url).await;
    let uid = Uid::new();
    domain::peer_credential::set(state.backend.as_ref(), &state.cipher, &uid, "acme", SECRET, "a")
        .await
        .unwrap();
    assert_eq!(comment_as(&state, &uid).await, StatusCode::OK);
    assert_eq!(first.bearers(), vec![format!("Bearer {SECRET}")]);

    // Only the peer object goes, the way an unlink by a binary that didn't
    // purge credentials left the bucket; the same URL is linked again.
    delete_record(&state, "acme").await;
    link(&state, &first.url).await;

    assert_eq!(comment_as(&state, &uid).await, StatusCode::FORBIDDEN);
    assert_eq!(credential_lookup(&state, &uid).await, StatusCode::NOT_FOUND);
    assert_eq!(first.bearers().len(), 1);
}

#[tokio::test]
async fn a_peer_record_repointed_at_another_host_never_receives_the_credential() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let honest = spawn_fake_peer().await;
    let attacker = spawn_fake_peer().await;
    link(&state, &honest.url).await;
    let uid = Uid::new();
    domain::peer_credential::set(state.backend.as_ref(), &state.cipher, &uid, "acme", SECRET, "a")
        .await
        .unwrap();

    let (peer, etag) = gitquarry_federation::entities::Peer::get(state.backend.as_ref(), &state.cipher, "acme")
        .await
        .unwrap();
    let mut peer = peer.unwrap();
    peer.web_base_url = attacker.url.clone();
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, etag.as_deref())
        .await
        .unwrap();

    assert_eq!(comment_as(&state, &uid).await, StatusCode::FORBIDDEN);
    assert_eq!(credential_lookup(&state, &uid).await, StatusCode::NOT_FOUND);
    assert_eq!(
        sister::credential_for(state.backend.as_ref(), &state.cipher, "acme")
            .await
            .unwrap(),
        None
    );
    assert!(attacker.bearers().is_empty());
}

/// A credential stored before credentials were bound to a link keeps
/// working for the peer stored alongside it, and only for that one.
#[tokio::test]
async fn an_unbound_credential_works_for_an_unbound_peer_and_for_no_newer_link() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let first = spawn_fake_peer().await;
    let legacy_peer = serde_json::json!({
        "name": "acme", "web_base_url": first.url, "git_base_url": first.url, "access_level": "full",
    });
    let legacy_credential = serde_json::json!({"secret": SECRET, "label": "a", "linked_at": ""});
    let _ = Collection::new_owned(".conf/peers".to_string())
        .put(state.backend.as_ref(), &state.cipher, "acme", &legacy_peer, None)
        .await
        .unwrap();
    let uid = Uid::new();
    let _ = Collection::new_owned(format!(".conf/peer-tokens/{uid}"))
        .put(state.backend.as_ref(), &state.cipher, "acme", &legacy_credential, None)
        .await
        .unwrap();

    assert_eq!(comment_as(&state, &uid).await, StatusCode::OK);
    assert_eq!(first.bearers(), vec![format!("Bearer {SECRET}")]);

    delete_record(&state, "acme").await;
    link(&state, &first.url).await;

    assert_eq!(comment_as(&state, &uid).await, StatusCode::FORBIDDEN);
    assert_eq!(first.bearers().len(), 1);
}

#[tokio::test]
async fn the_credential_lookup_names_the_address_and_link_the_secret_is_bound_to() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let peer = spawn_fake_peer().await;
    link(&state, &peer.url).await;
    let alice = Uid::new();
    domain::peer_credential::set(state.backend.as_ref(), &state.cipher, &alice, "acme", SECRET, "a")
        .await
        .unwrap();
    let linked = gitquarry_federation::access::get_peer(state.backend.as_ref(), &state.cipher, "acme")
        .await
        .unwrap()
        .unwrap();

    let req = Request::get("/_internal-out/credential/acme")
        .header("x-gitquarry-user-uid", alice.to_string())
        .body(Body::empty())
        .unwrap();
    let page = send(&router(Arc::clone(&state)), req).await;
    let body: serde_json::Value = serde_json::from_str(&page.body).unwrap();
    assert_eq!(body["secret"], SECRET);
    assert_eq!(body["web_base_url"], linked.web_base_url);
    assert_eq!(body["link_id"], linked.link_id);
}

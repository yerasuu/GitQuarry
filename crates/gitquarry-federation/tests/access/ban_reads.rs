//! What asking whether a peer is banned costs, and that the entry which makes
//! it cheap never hides a ban of another link to the same instance.

use crate::common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::CountingBackend;
use gitquarry_federation::entities::{Peer, PeerAccessLevel};
use gitquarry_federation::sister;
use gitquarry_federation::state::FederationState;
use gitquarry_federation::validate::PeerTransport::AllowInsecure;
use gitquarry_federation::web::router;
use gitquarry_federation::{access, domain};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{Page, federation_state, send};
use s3db::{Backend, Collection, Entity};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

const URL: &str = "http://127.0.0.7:1";
const ENTRIES: Collection = Collection::new(".conf/index/instance-bans");

fn entry_of_url() -> String {
    access::hash_token("127.0.0.7:1")
}

fn peer(name: &str, url: &str) -> Peer {
    Peer {
        name: name.to_string(),
        web_base_url: url.to_string(),
        git_base_url: url.to_string(),
        access_level: PeerAccessLevel::Full,
        link_id: name.to_string(),
        ..Default::default()
    }
}

/// `peer`, banned on the word of the sister `sis`.
fn banned_by_sis(peer: Peer) -> Peer {
    Peer {
        banned: true,
        ban_reason: Some("abuse".to_string()),
        synced_from_sister: Some("sis".to_string()),
        ..peer
    }
}

/// Straight to its record, as a version without the entries stores it.
async fn store(state: &FederationState, peer: &Peer) {
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    let (_, etag) = Peer::get(backend, cipher, &peer.name).await.unwrap();
    let stored = peer.put(backend, cipher, etag.as_deref()).await.unwrap();
    assert_eq!(stored, s3db::Cas::Ok);
}

/// `old` and `new`, two links to the instance at [`URL`].
async fn linked_twice(root: &Path) -> Arc<FederationState> {
    let state = federation_state(root, "http://127.0.0.1:1");
    store(&state, &peer("old", URL)).await;
    store(&state, &peer("new", URL)).await;
    state
}

fn over(state: &FederationState, backend: Arc<dyn Backend>) -> Arc<FederationState> {
    Arc::new(FederationState {
        backend,
        ..state.clone()
    })
}

async fn look_up(state: &Arc<FederationState>, name: &str) -> Page {
    let req = Request::get(format!("/_internal-out/peer/{name}"))
        .body(Body::empty())
        .unwrap();
    send(&router(Arc::clone(state)), req).await
}

async fn is_cut_off(state: &Arc<FederationState>, name: &str) -> bool {
    let answer: Value = serde_json::from_str(&look_up(state, name).await.body).unwrap();
    answer["banned"].as_bool().unwrap()
}

async fn ban(state: &FederationState, name: &str) -> anyhow::Result<bool> {
    domain::peer::ban(
        state.backend.as_ref(),
        &state.cipher,
        name,
        "spam",
        "alice",
        AllowInsecure,
    )
    .await
}

async fn unban(state: &FederationState, name: &str) {
    let lifted = domain::peer::unban(state.backend.as_ref(), &state.cipher, name, AllowInsecure).await;
    assert!(lifted.unwrap());
}

async fn put_entry(state: &FederationState, name: &str, entry: &Value) {
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    let (_, etag) = ENTRIES.get::<Value>(backend, cipher, name).await.unwrap();
    let stored = ENTRIES.put(backend, cipher, name, entry, etag.as_deref()).await;
    assert_eq!(stored.unwrap(), s3db::Cas::Ok);
}

async fn align(state: &FederationState) {
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    let peers = access::list_all_peers(backend, cipher).await.unwrap();
    access::align_instance_bans(backend, cipher, &peers).await;
}

#[tokio::test]
async fn a_link_is_checked_in_a_few_reads_however_many_peers_there_are() {
    let dir = tempfile::tempdir().unwrap();
    let state = linked_twice(dir.path()).await;
    for i in 0..30 {
        store(
            &state,
            &peer(&format!("peer{i}"), &format!("http://127.0.0.8:{}", i + 1)),
        )
        .await;
    }
    let counting = CountingBackend::new(Arc::clone(&state.backend));
    let state = over(&state, Arc::clone(&counting) as Arc<dyn Backend>);
    let reads = async |banned: bool| {
        let before = counting.reads();
        assert_eq!(is_cut_off(&state, "new").await, banned);
        counting.reads() - before
    };

    reads(false).await;
    let open = reads(false).await;
    assert!(open <= 2, "{open} reads for a peer that isn't banned");

    ban(&state, "old").await.unwrap();
    let covered = reads(true).await;
    assert!(covered <= 3, "{covered} reads for a peer another link's ban covers");

    unban(&state, "old").await;
    reads(false).await;
    // As it is once the time a ban may take to land is over.
    put_entry(&state, &entry_of_url(), &json!({"verdict": "unsettled", "at": 1})).await;
    reads(false).await;
    let lifted = reads(false).await;
    assert!(lifted <= 2, "{lifted} reads once the ban is lifted");
}

#[tokio::test]
async fn a_ban_that_lands_while_another_check_finds_none_is_not_missed_later() {
    // With and without an entry there when the check starts.
    for checked_before in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let state = linked_twice(dir.path()).await;
        if checked_before {
            put_entry(&state, &entry_of_url(), &json!({"verdict": "unsettled", "at": 1})).await;
        }
        let admin = Arc::clone(&state);
        let busy = Arc::new(Interrupted::new(
            Arc::clone(&state.backend),
            Before::Put,
            ENTRIES.key(&entry_of_url()).unwrap(),
            async move { assert!(ban(&admin, "old").await.unwrap()) },
        ));

        is_cut_off(&over(&state, Arc::clone(&busy) as Arc<dyn Backend>), "new").await;

        assert!(busy.happened().await);
        assert!(is_cut_off(&state, "new").await, "checked before: {checked_before}");
    }
}

/// A check between the two writes of a ban must not note the instance as open.
#[tokio::test]
async fn a_check_made_right_before_the_ban_is_stored_does_not_hide_it() {
    let dir = tempfile::tempdir().unwrap();
    let state = linked_twice(dir.path()).await;
    let visitor = Arc::clone(&state);
    let busy = Arc::new(Interrupted::new(
        Arc::clone(&state.backend),
        Before::Put,
        ".conf/peers/old.json".to_string(),
        async move { assert!(!is_cut_off(&visitor, "new").await) },
    ));

    ban(&over(&state, Arc::clone(&busy) as Arc<dyn Backend>), "old")
        .await
        .unwrap();

    assert!(busy.happened().await);
    assert!(is_cut_off(&state, "new").await);
}

#[tokio::test]
async fn an_entry_that_cannot_be_read_opens_nothing_and_no_ban_is_stored_past_it() {
    let dir = tempfile::tempdir().unwrap();
    let state = linked_twice(dir.path()).await;
    let key = ENTRIES.key(&entry_of_url()).unwrap();
    let _ = state.backend.put_cas(&key, b"garbage".to_vec(), None).await.unwrap();

    assert_eq!(look_up(&state, "new").await.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(ban(&state, "old").await.is_err());
    let (old, _) = Peer::get(state.backend.as_ref(), &state.cipher, "old").await.unwrap();
    assert!(!old.unwrap().banned);
}

/// Only the sister relationship, or the ban lifted here, kept a sister's ban of
/// one link from the others.
#[tokio::test]
async fn a_sisters_ban_reaches_the_other_links_once_what_kept_it_off_is_gone() {
    for by in ["ending the relationship", "unlinking"] {
        let dir = tempfile::tempdir().unwrap();
        let state = linked_twice(dir.path()).await;
        let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
        store(&state, &banned_by_sis(peer("old", URL))).await;
        let relationship = by == "ending the relationship";
        store(
            &state,
            &Peer {
                sister_confirmed: relationship,
                sister_ban_overridden: !relationship,
                ..peer("new", URL)
            },
        )
        .await;
        store(&state, &peer("third", URL)).await;
        for _ in 0..2 {
            assert!(!is_cut_off(&state, "third").await, "{by}");
        }

        if relationship {
            sister::end(backend, cipher, "new").await.unwrap();
        } else {
            assert!(domain::peer::delete(backend, cipher, "new").await.unwrap());
        }

        assert!(is_cut_off(&state, "third").await, "{by}");
    }
}

/// A downgrade, or a restore over a bucket in use.
#[tokio::test]
async fn a_ban_stored_without_touching_the_entry_counts_once_they_are_aligned() {
    let dir = tempfile::tempdir().unwrap();
    let state = linked_twice(dir.path()).await;
    assert!(!is_cut_off(&state, "new").await);
    let old = Peer {
        banned: true,
        ..peer("old", URL)
    };
    store(&state, &old).await;

    align(&state).await;

    assert!(is_cut_off(&state, "new").await);
}

#[tokio::test]
async fn an_instance_no_peer_is_about_any_more_leaves_no_entry() {
    let dir = tempfile::tempdir().unwrap();
    let state = linked_twice(dir.path()).await;
    let gone = access::hash_token("gone.example:443");
    let recent = access::hash_token("recent.example:443");
    put_entry(&state, &gone, &json!({"verdict": "open", "at": 1})).await;
    let now = gitquarry_wire::time::unix_secs();
    put_entry(&state, &recent, &json!({"verdict": "unsettled", "at": now})).await;
    put_entry(&state, &entry_of_url(), &json!({"verdict": "open", "at": 1})).await;

    align(&state).await;

    let mut left = ENTRIES.list_names(state.backend.as_ref()).await.unwrap();
    left.sort();
    let mut expected = [entry_of_url(), recent];
    expected.sort();
    assert_eq!(left, expected);
}

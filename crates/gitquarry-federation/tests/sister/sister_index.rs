//! What a sister's call costs the bucket: a few reads however many peers are
//! linked, even for a secret nobody holds, and sisters confirmed and bans
//! stored before the lookups existed count all the same.

use crate::common;

use common::CountingBackend;
use gitquarry_federation::entities::Peer;
use gitquarry_federation::sister::{self, BanAction, BanEventWire};
use gitquarry_federation::state::FederationState;
use gitquarry_federation::validate::PeerTransport::AllowInsecure;
use gitquarry_federation::{access, domain};
use gitquarry_test_support::{backend, cipher, federation_state};
use gitquarry_wire::Uid;
use gitquarry_wire::shutdown::ModuleShutdown;
use s3db::{Backend, Cipher, Entity, list_all_keys};
use std::sync::Arc;
use std::time::Duration;

async fn link(bucket: &dyn Backend, cipher: &Cipher, peer: Peer) {
    let peer = Peer {
        web_base_url: "http://127.0.0.1:1".to_string(),
        git_base_url: "http://127.0.0.1:1".to_string(),
        ..peer
    };
    let _ = access::put_peer(bucket, cipher, &peer, None).await.unwrap();
}

fn named(name: &str) -> Peer {
    Peer {
        name: name.to_string(),
        ..Default::default()
    }
}

async fn make_sister(bucket: &dyn Backend, cipher: &Cipher, name: &str) {
    link(bucket, cipher, named(name)).await;
    sister::request(bucket, cipher, name).await.unwrap();
    sister::confirm_after_handshake(bucket, cipher, name, &format!("secret-{name}"))
        .await
        .unwrap();
}

fn event(peer_name: &str, action: BanAction) -> BanEventWire {
    BanEventWire {
        peer_name: peer_name.to_string(),
        git_base_url: format!("https://{peer_name}.example"),
        web_base_url: None,
        action,
        reason: Some("abuse".to_string()),
        banned_by: "bob".to_string(),
        banned_at: None,
    }
}

async fn found(bucket: &dyn Backend, cipher: &Cipher, secret: &str) -> Option<String> {
    sister::sister_by_secret(bucket, cipher, secret)
        .await
        .unwrap()
        .map(|p| p.name)
}

/// Forgets every lookup, as in a bucket no version with them has written to.
async fn drop_lookups(bucket: &dyn Backend) {
    for key in list_all_keys(bucket, ".conf/index/sister-").await.unwrap() {
        let _ = bucket.delete(&key).await.unwrap();
    }
}

async fn one_reconcile_tick(bucket: &Arc<dyn Backend>, cipher: &Arc<Cipher>) {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FederationState {
        backend: Arc::clone(bucket),
        cipher: Arc::clone(cipher),
        ..Arc::unwrap_or_clone(federation_state(dir.path(), "http://127.0.0.1:1"))
    });
    let shutdown = ModuleShutdown::default();
    let tick = tokio::spawn(sister::run_periodic_reconcile_tick(shutdown.clone(), state, 3600));
    // The first one comes at once, and a drain lets it finish.
    tokio::time::sleep(Duration::from_millis(300)).await;
    shutdown.begin_drain();
    tick.await.unwrap();
}

#[tokio::test]
async fn a_sisters_secret_is_checked_without_reading_every_peer() {
    let dir = tempfile::tempdir().unwrap();
    let (bucket, cipher) = (CountingBackend::new(backend(dir.path())), cipher());
    for i in 0..30 {
        link(bucket.as_ref(), &cipher, named(&format!("peer{i}"))).await;
    }
    make_sister(bucket.as_ref(), &cipher, "sis").await;

    let before = bucket.reads();
    assert_eq!(found(bucket.as_ref(), &cipher, "nobody's").await, None);
    let unknown = bucket.reads() - before;
    assert!(unknown <= 1, "{unknown} reads for an unknown secret");

    let before = bucket.reads();
    assert_eq!(
        found(bucket.as_ref(), &cipher, "secret-sis").await.as_deref(),
        Some("sis")
    );
    let known = bucket.reads() - before;
    assert!(known <= 3, "{known} reads for a sister's secret");
}

#[tokio::test]
async fn a_secret_opens_nothing_once_its_sister_is_banned_unlinked_or_linked_anew() {
    let dir = tempfile::tempdir().unwrap();
    let (bucket, cipher) = (backend(dir.path()), cipher());
    let bucket = bucket.as_ref();
    make_sister(bucket, &cipher, "sis").await;

    domain::peer::ban(bucket, &cipher, "sis", "abuse", "admin", AllowInsecure)
        .await
        .unwrap();
    assert_eq!(found(bucket, &cipher, "secret-sis").await, None);
    domain::peer::unban(bucket, &cipher, "sis", AllowInsecure)
        .await
        .unwrap();
    assert!(found(bucket, &cipher, "secret-sis").await.is_some());

    domain::peer::delete(bucket, &cipher, "sis").await.unwrap();
    assert_eq!(found(bucket, &cipher, "secret-sis").await, None);
    let left = list_all_keys(bucket, ".conf/index/sister-").await.unwrap();
    assert!(left.is_empty(), "{left:?}");

    // Another secret this time: the old one stays dead.
    link(bucket, &cipher, named("sis")).await;
    sister::request(bucket, &cipher, "sis").await.unwrap();
    sister::confirm_after_handshake(bucket, &cipher, "sis", "second")
        .await
        .unwrap();
    assert_eq!(found(bucket, &cipher, "secret-sis").await, None);
    assert!(found(bucket, &cipher, "second").await.is_some());
}

#[tokio::test]
async fn a_sister_confirmed_before_the_lookup_existed_is_found_after_the_first_tick() {
    let dir = tempfile::tempdir().unwrap();
    let (bucket, cipher) = (backend(dir.path()), cipher());
    make_sister(bucket.as_ref(), &cipher, "sis").await;
    drop_lookups(bucket.as_ref()).await;

    one_reconcile_tick(&bucket, &cipher).await;

    assert!(found(bucket.as_ref(), &cipher, "secret-sis").await.is_some());
}

/// Its record has no hash of the secret, only the stored credential does.
#[tokio::test]
async fn a_sister_confirmed_before_its_record_had_the_secrets_hash_is_still_found() {
    let dir = tempfile::tempdir().unwrap();
    let (bucket, cipher) = (backend(dir.path()), cipher());
    make_sister(bucket.as_ref(), &cipher, "sis").await;
    let (peer, etag) = Peer::get(bucket.as_ref(), &cipher, "sis").await.unwrap();
    let older = Peer {
        sister_secret_hash: String::new(),
        ..peer.unwrap()
    };
    let _ = older.put(bucket.as_ref(), &cipher, etag.as_deref()).await.unwrap();

    assert!(found(bucket.as_ref(), &cipher, "secret-sis").await.is_some());

    access::delete_peer_credential(bucket.as_ref(), &cipher, &Uid::default(), "sis")
        .await
        .unwrap();
    assert!(found(bucket.as_ref(), &cipher, "secret-sis").await.is_none());
}

/// A linked peer banned on `sis`'s word.
fn banned_by_sis(name: &str) -> Peer {
    Peer {
        banned: true,
        ban_reason: Some("abuse".to_string()),
        synced_from_sister: Some("sis".to_string()),
        ..named(name)
    }
}

#[tokio::test]
async fn a_new_ban_is_counted_without_reading_every_peer() {
    let dir = tempfile::tempdir().unwrap();
    let (bucket, cipher) = (CountingBackend::new(backend(dir.path())), cipher());
    for i in 0..30 {
        link(bucket.as_ref(), &cipher, named(&format!("peer{i}"))).await;
    }

    let before = bucket.reads();
    sister::apply_ban_event(bucket.as_ref(), &cipher, "sis", &event("stranger", BanAction::Ban))
        .await
        .unwrap();
    let reads = bucket.reads() - before;
    assert!(reads <= 5, "{reads} reads for a new ban");
}

/// 498 bans from before the count existed and two that came and went since:
/// room for exactly two more.
#[tokio::test]
async fn the_cap_counts_bans_stored_before_the_count_existed_and_no_lifted_ones() {
    let dir = tempfile::tempdir().unwrap();
    let (bucket, cipher) = (backend(dir.path()), cipher());
    make_sister(bucket.as_ref(), &cipher, "sis").await;
    for i in 0..498 {
        link(bucket.as_ref(), &cipher, banned_by_sis(&format!("old{i}"))).await;
    }
    one_reconcile_tick(&bucket, &cipher).await;
    let bucket = bucket.as_ref();
    let apply = async |name: &str, action| sister::apply_ban_event(bucket, &cipher, "sis", &event(name, action)).await;

    apply("lifted-by-it", BanAction::Ban).await.unwrap();
    apply("lifted-by-it", BanAction::Unban).await.unwrap();
    apply("lifted-here", BanAction::Ban).await.unwrap();
    domain::peer::unban(bucket, &cipher, "lifted-here", AllowInsecure)
        .await
        .unwrap();
    apply("taken-over", BanAction::Ban).await.unwrap();
    domain::peer::ban(bucket, &cipher, "taken-over", "ours", "admin", AllowInsecure)
        .await
        .unwrap();

    apply("new1", BanAction::Ban).await.unwrap();
    apply("new2", BanAction::Ban).await.unwrap();
    assert!(apply("new3", BanAction::Ban).await.is_err());
}

#[tokio::test]
async fn a_count_left_over_from_a_ban_that_is_gone_is_corrected_at_the_tick() {
    let dir = tempfile::tempdir().unwrap();
    let (bucket, cipher) = (backend(dir.path()), cipher());
    make_sister(bucket.as_ref(), &cipher, "sis").await;
    sister::apply_ban_event(bucket.as_ref(), &cipher, "sis", &event("gone", BanAction::Ban))
        .await
        .unwrap();
    // As a crash between the two writes would leave it.
    Peer::delete(bucket.as_ref(), &cipher, "gone").await.unwrap();
    let counted = async || {
        list_all_keys(bucket.as_ref(), ".conf/index/sister-bans/")
            .await
            .unwrap()
            .len()
    };
    assert_eq!(counted().await, 1);

    one_reconcile_tick(&bucket, &cipher).await;

    assert_eq!(counted().await, 0);
}

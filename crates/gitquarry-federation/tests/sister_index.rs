//! What a sister's call costs the bucket: a few reads however many peers are
//! linked, even for a secret nobody holds, and a sister
//! confirmed before the lookup existed counts all the same.

mod common;

use common::CountingBackend;
use gitquarry_federation::entities::Peer;
use gitquarry_federation::sister;
use gitquarry_federation::validate::PeerTransport::AllowInsecure;
use gitquarry_federation::{access, domain};
use gitquarry_test_support::{backend, cipher};
use gitquarry_wire::shutdown::ModuleShutdown;
use s3db::{Backend, Cipher, list_all_keys};
use std::sync::Arc;
use std::time::Duration;

async fn link(bucket: &dyn Backend, cipher: &Cipher, peer: Peer) {
    let peer = Peer {
        web_base_url: "http://127.0.0.1:1".to_string(),
        git_base_url: "http://127.0.0.1:1".to_string(),
        ..peer
    };
    access::put_peer(bucket, cipher, &peer, None).await.unwrap();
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

async fn found(bucket: &dyn Backend, cipher: &Cipher, secret: &str) -> Option<String> {
    sister::sister_by_secret(bucket, cipher, secret)
        .await
        .unwrap()
        .map(|p| p.name)
}

/// Forgets every lookup, as in a bucket no version with them has written to.
async fn drop_lookups(bucket: &dyn Backend) {
    for key in list_all_keys(bucket, ".conf/index/sister-").await.unwrap() {
        bucket.delete(&key).await.unwrap();
    }
}

async fn one_reconcile_tick(bucket: &Arc<dyn Backend>, cipher: &Arc<Cipher>) {
    let shutdown = ModuleShutdown::default();
    let tick = tokio::spawn(sister::run_periodic_reconcile_tick(
        shutdown.clone(),
        Arc::clone(bucket),
        Arc::clone(cipher),
        3600,
        AllowInsecure,
    ));
    // The first one comes at once.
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

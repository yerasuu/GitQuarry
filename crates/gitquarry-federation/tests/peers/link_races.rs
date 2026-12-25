//! Two links of one instance under two names, made at the same time: the
//! check before each write sees neither, and two would have two access levels
//! and two bans to keep.

use gitquarry_federation::access;
use gitquarry_federation::domain::peer;
use gitquarry_federation::entities::{Peer, PeerAccessLevel};
use gitquarry_federation::user_error::UserError;
use gitquarry_federation::validate::PeerTransport::AllowInsecure;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{backend, cipher};
use s3db::{Backend, Cas, Cipher, Entity};
use std::sync::Arc;

async fn spawn_instance() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().fallback(|| async {
        (
            [("content-type", "application/json")],
            r#"{"name":"x","version":"0.7.0","total_bans_issued":0}"#,
        )
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

async fn add(bucket: &dyn Backend, cipher: &Cipher, name: &str, url: &str) -> anyhow::Result<Option<Cas>> {
    peer::add(
        bucket,
        cipher,
        name,
        url,
        url,
        PeerAccessLevel::Full,
        false,
        AllowInsecure,
    )
    .await
}

async fn store(bucket: &dyn Backend, cipher: &Cipher, peer: Peer) {
    assert_eq!(access::put_peer(bucket, cipher, &peer, None).await.unwrap(), Cas::Ok);
}

async fn names(bucket: &dyn Backend, cipher: &Cipher) -> Vec<String> {
    let peers = access::list_peer_records(bucket, cipher).await.unwrap();
    peers.into_iter().map(|p| p.name).collect()
}

/// `bucket`, where `other` is stored right before the first write of `name`.
fn overtaken(bucket: &Arc<dyn Backend>, cipher: &Arc<Cipher>, name: &str, other: Peer) -> Interrupted {
    let (admins, cipher) = (Arc::clone(bucket), Arc::clone(cipher));
    let key = format!(".conf/peers/{name}.json");
    Interrupted::new(Arc::clone(bucket), Before::Put, key, async move {
        store(admins.as_ref(), &cipher, other).await;
    })
}

fn at(name: &str, url: &str) -> Peer {
    Peer {
        name: name.to_string(),
        web_base_url: url.to_string(),
        git_base_url: url.to_string(),
        ..Default::default()
    }
}

#[tokio::test]
async fn an_instance_linked_or_banned_under_another_name_meanwhile_is_not_linked_twice() {
    let url = spawn_instance().await;
    for (banned, why) in [(false, "already linked as 'first'"), (true, "banned as 'first'")] {
        let dir = tempfile::tempdir().unwrap();
        let (bucket, cipher) = (backend(dir.path()), cipher());
        let first = Peer {
            banned,
            ..at("first", &url)
        };
        let busy = overtaken(&bucket, &cipher, "second", first);

        let refused = add(&busy, &cipher, "second", &url).await.unwrap_err();

        assert!(busy.happened().await);
        let shown = refused.downcast::<UserError>().unwrap().to_string();
        assert!(shown.contains(why), "{shown}");
        assert_eq!(names(bucket.as_ref(), &cipher).await, ["first"]);
    }
}

#[tokio::test]
async fn a_link_taken_back_leaves_the_lifted_ban_it_replaced() {
    let url = spawn_instance().await;
    let dir = tempfile::tempdir().unwrap();
    let (bucket, cipher) = (backend(dir.path()), cipher());
    let lifted = Peer {
        name: "second".to_string(),
        sister_ban_overridden: true,
        ..Default::default()
    };
    store(bucket.as_ref(), &cipher, lifted).await;
    let busy = overtaken(&bucket, &cipher, "second", at("first", &url));

    assert!(add(&busy, &cipher, "second", &url).await.is_err());

    let (left, _) = Peer::get(bucket.as_ref(), &cipher, "second").await.unwrap();
    let left = left.unwrap();
    assert!(left.is_stub() && left.sister_ban_overridden, "{left:?}");
}

#[tokio::test]
async fn a_ban_landing_on_a_link_about_to_be_taken_back_stays() {
    let url = spawn_instance().await;
    let dir = tempfile::tempdir().unwrap();
    let (bucket, cipher) = (backend(dir.path()), cipher());
    let (admins, admins_cipher) = (Arc::clone(&bucket), Arc::clone(&cipher));
    let banning: Arc<dyn Backend> = Arc::new(Interrupted::new(
        Arc::clone(&bucket),
        Before::Delete,
        ".conf/peers/second.json",
        async move {
            peer::ban(
                admins.as_ref(),
                &admins_cipher,
                "second",
                "spam",
                "admin",
                AllowInsecure,
            )
            .await
            .unwrap();
        },
    ));
    let busy = overtaken(&banning, &cipher, "second", at("first", &url));

    assert!(add(&busy, &cipher, "second", &url).await.is_err());

    let second = access::get_peer(bucket.as_ref(), &cipher, "second").await.unwrap();
    assert!(second.is_some_and(|p| p.banned && p.banned_by == "admin"));
}

/// Both may be refused, and then a retry links one; both are never kept.
#[tokio::test]
async fn links_made_at_once_never_leave_two() {
    let url = spawn_instance().await;
    let dir = tempfile::tempdir().unwrap();
    let (bucket, cipher) = (backend(dir.path()), cipher());
    let bucket = bucket.as_ref();

    let (a, b, c) = tokio::join!(
        add(bucket, &cipher, "a", &url),
        add(bucket, &cipher, "b", &url),
        add(bucket, &cipher, "c", &url),
    );

    let linked = [a, b, c].into_iter().filter(|added| added.is_ok()).count();
    let left = names(bucket, &cipher).await;
    assert_eq!(left.len(), linked, "{left:?}");
    assert!(linked <= 1, "{left:?}");
    if left.is_empty() {
        assert!(add(bucket, &cipher, "a", &url).await.unwrap().is_some());
    }
}

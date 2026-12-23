//! What every anonymous announce together can make this instance dial at
//! once, whatever addresses they come from.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gitquarry_federation::gossip::GossipCandidateWire;
use gitquarry_federation::web::router;
use gitquarry_test_support::{federation_state, send};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Accepts connections on every loopback address and never answers: its port,
/// and the most it had open at once.
async fn spawn_tarpit() -> (u16, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (open, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let most = Arc::clone(&peak);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            most.fetch_max(open.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            let open = Arc::clone(&open);
            tokio::spawn(async move {
                // Ends when the caller hangs up.
                let _ = tokio::io::copy(&mut stream, &mut tokio::io::sink()).await;
                open.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    (port, peak)
}

/// Goes by whatever name it is asked about.
async fn spawn_instance() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().route(
        "/_federation/gossip/peers",
        axum::routing::get(|| async { axum::Json(serde_json::json!({ "known_peers": [], "confirmed": true })) }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

fn candidate(name: &str, url: &str) -> GossipCandidateWire {
    GossipCandidateWire {
        name: name.to_string(),
        web_base_url: url.to_string(),
        git_base_url: url.to_string(),
    }
}

fn announce(from: &str, instance: &GossipCandidateWire, known_peers: &[GossipCandidateWire]) -> Request<Body> {
    let body = serde_json::json!({ "instance": instance, "known_peers": known_peers });
    Request::post("/_federation/gossip/announce")
        .header("x-forwarded-for", from)
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap()
}

// On several threads because building each dial's client takes longer than
// the first dials wait, one after another.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn announces_from_many_addresses_share_one_cap_on_dials() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let instance = spawn_instance().await;
    let (hangs, peak) = spawn_tarpit().await;
    // An address each, since one instance is dialed once per announce.
    let listed: Vec<_> = (1..64)
        .map(|i| candidate(&format!("c{i}"), &format!("http://127.0.1.{i}:{hangs}")))
        .collect();

    let mut flood = tokio::task::JoinSet::new();
    for n in 0..8 {
        let app = router(Arc::clone(&state));
        let req = announce(
            &format!("203.0.113.{n}"),
            &candidate(&format!("a{n}"), &instance),
            &listed,
        );
        flood.spawn(async move { send(&app, req).await.status });
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    // A caller stops short of the last free slot, so together they stay below
    // the cap.
    while peak.load(Ordering::SeqCst) < 64 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    let at_once = peak.load(Ordering::SeqCst);
    assert!((1..=128).contains(&at_once), "{at_once} dials at once");

    // Its slots come back when an announce is dropped, not only when it ends.
    flood.shutdown().await;
    let late = candidate("late", &instance);
    let page = send(&router(Arc::clone(&state)), announce("198.51.100.1", &late, &[])).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(state.gossip.snapshot().iter().any(|c| c.name == "late"));
}

/// One address announcing instances that hang, in more lists than fill the
/// cap, used to keep everybody else's announces from ever being checked.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn one_caller_s_hanging_announces_leave_room_for_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let instance = spawn_instance().await;
    let (hangs, peak) = spawn_tarpit().await;

    let mut flood = tokio::task::JoinSet::new();
    for n in 0..4 {
        let listed: Vec<_> = (1..64)
            .map(|i| candidate(&format!("c{n}-{i}"), &format!("http://127.0.{n}.{i}:{hangs}")))
            .collect();
        let app = router(Arc::clone(&state));
        let own = candidate(&format!("a{n}"), &format!("http://127.0.{n}.64:{hangs}"));
        let req = announce("203.0.113.1", &own, &listed);
        flood.spawn(async move { send(&app, req).await.status });
    }
    // Until no new dial comes for a while: each is held for 10 s.
    let mut dials = 0;
    loop {
        tokio::time::sleep(Duration::from_millis(1000)).await;
        let now = peak.load(Ordering::SeqCst);
        if now > 0 && now == dials {
            break;
        }
        dials = now;
    }
    let names = |state: &gitquarry_federation::state::FederationState| -> Vec<String> {
        state.gossip.snapshot().into_iter().map(|c| c.name).collect()
    };

    let honest = candidate("honest", &instance);
    let page = send(&router(Arc::clone(&state)), announce("198.51.100.1", &honest, &[])).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(names(&state), ["honest"], "{dials} dials were held");
    assert!(dials <= 64, "one caller held {dials} dials");
    flood.shutdown().await;
}

/// Nobody else announcing, the whole of a list is checked, its last entry too.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_caller_that_is_alone_has_all_of_a_full_list_checked() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new().route(
        "/_federation/gossip/peers",
        axum::routing::get(|| async {
            // Long enough for every dial of the list to be under way at once.
            tokio::time::sleep(Duration::from_secs(2)).await;
            axum::Json(serde_json::json!({ "known_peers": [], "confirmed": true }))
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut listed: Vec<_> = (1..=64)
        .map(|i| candidate(&format!("c{i}"), &format!("http://127.0.1.{i}:{port}")))
        .collect();
    let own = listed.remove(0);

    let page = send(&router(Arc::clone(&state)), announce("203.0.113.1", &own, &listed)).await;

    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(state.gossip.snapshot().len(), 64);
}

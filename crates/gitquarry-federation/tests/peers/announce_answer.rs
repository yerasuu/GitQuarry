//! What is read of the candidates a peer answers with.

use gitquarry_federation::gossip::AnnounceRequest;
use gitquarry_federation::instance_client::fetch_gossip_peers;
use gitquarry_federation::validate::PeerTransport;

#[tokio::test]
async fn only_the_first_candidates_of_an_answer_are_read() {
    let known: Vec<_> = (0..1000)
        .map(|i| serde_json::json!({ "name": format!("c{i}"), "web_base_url": "", "git_base_url": "" }))
        .collect();
    let answer = serde_json::json!({ "known_peers": known, "vouched": true });
    let app = axum::Router::new().route(
        "/_federation/gossip/peers",
        axum::routing::get(move || std::future::ready(axum::Json(answer.clone()))),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });

    let read = fetch_gossip_peers(&url, PeerTransport::AllowInsecure).await.unwrap();

    let names: Vec<&str> = read.known_peers.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, (0..64).map(|i| format!("c{i}")).collect::<Vec<_>>());
    assert!(read.vouched);
}

/// An announcement comes from anyone, so its list is cut as it is read too.
#[test]
fn only_the_first_candidates_of_an_announcement_are_read() {
    let candidate = serde_json::json!({ "name": "c", "web_base_url": "", "git_base_url": "" });
    let request = serde_json::json!({ "instance": candidate, "known_peers": vec![candidate.clone(); 1000] });

    let read: AnnounceRequest = serde_json::from_value(request).unwrap();

    assert_eq!(read.known_peers.len(), 64);
}

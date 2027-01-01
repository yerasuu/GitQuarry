use gitquarry_test_support::serve_fake_peer;

#[test]
fn a_fake_peer_s_port_stays_taken_after_its_test_ends() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let url = runtime.block_on(serve_fake_peer(axum::Router::new()));
    drop(runtime);

    let addr = url.strip_prefix("http://").unwrap();
    assert!(std::net::TcpListener::bind(addr).is_err(), "{addr} is free again");
}

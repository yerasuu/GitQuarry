//! What the real `gitquarry-federation` binary calls itself to another instance.

use gitquarry_test_support::module_process::ModuleProcess;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

/// The first request a seed receives, up to `until`.
fn first_request(seed: &TcpListener, until: &str) -> String {
    let (mut socket, _) = seed.accept().unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut request = String::new();
    let mut chunk = [0u8; 4096];
    while !request.contains(until) {
        let read = socket.read(&mut chunk).unwrap();
        assert!(read > 0, "the request ended early: {request}");
        request.push_str(&String::from_utf8_lossy(&chunk[..read]));
    }
    let _ = socket.write_all(b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
    request
}

#[test]
fn gossip_announces_the_configured_name_and_never_the_bucket() {
    let seed = TcpListener::bind("127.0.0.1:0").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let _module = ModuleProcess::start(
        env!("CARGO_BIN_EXE_gitquarry-federation"),
        "GITQUARRY_FEDERATION_CONFIG",
        dir.path(),
        "http://127.0.0.1:1/_internal",
        &format!(
            "instance_name = \"acme\"\nallow_insecure_peers = true\nseed_peers = [\"http://{}\"]\n\
             own_web_base_url = \"http://127.0.0.1:8080\"\nown_git_base_url = \"http://127.0.0.1:8080\"",
            seed.local_addr().unwrap()
        ),
    );

    let request = first_request(&seed, "git_base_url");

    assert!(request.starts_with("POST /_federation/gossip/announce"), "{request}");
    assert!(request.contains("\"name\":\"acme\""), "{request}");
    assert!(!request.contains(&*dir.path().to_string_lossy()), "{request}");
}

use crate::{command, http};
use std::sync::mpsc;

#[test]
fn a_server_that_is_not_loopback_is_reached_through_the_proxy_of_the_environment() {
    let home = tempfile::tempdir().unwrap();
    let (seen, heads) = mpsc::channel();
    let proxy = http::serve(move |head| {
        let _ = seen.send(head.to_string());
        ("502 Bad Gateway", String::new())
    });

    let out = command(&[("HOME", home.path())], &["auth", "status", "--json"])
        .env("HTTPS_PROXY", &proxy)
        .env("GQ_HOST", "https://gitquarry-proxy-test.invalid")
        .env("GQ_TOKEN", "gqp_not-a-real-token")
        .output()
        .unwrap();

    let requests: Vec<String> = heads.try_iter().collect();
    assert!(
        requests
            .first()
            .is_some_and(|r| r.starts_with("CONNECT gitquarry-proxy-test.invalid:443 ")),
        "{requests:?}, {out:?}"
    );
    assert!(!requests.concat().contains("gqp_"), "{requests:?}");
}

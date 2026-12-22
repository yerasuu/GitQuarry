use crate::server::{Server, run_gq};
use gitquarry_test_support::FakeProxy;

#[tokio::test(flavor = "multi_thread")]
async fn a_loopback_server_is_reached_without_the_proxy_of_the_environment() {
    let server = Server::start().await;
    let proxy = FakeProxy::start();
    let proxy_env = proxy.env();
    let mut env = vec![("GQ_HOST", server.url.as_str()), ("GQ_TOKEN", server.token.as_str())];
    env.extend(proxy_env.iter().map(|(name, value)| (*name, value.as_str())));

    let run = server.gq_with(&["auth", "status", "--json"], &env, None).await;

    assert!(
        proxy.requests().is_empty(),
        "the proxy saw the token: {:?}",
        proxy.requests()
    );
    run.ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn any_other_server_is_still_reached_through_the_proxy() {
    let home = tempfile::tempdir().unwrap();
    let proxy = FakeProxy::start();
    let proxy_env = proxy.env();
    let mut env = vec![
        ("GQ_HOST", "https://gitquarry-proxy-test.invalid"),
        ("GQ_TOKEN", "gqp_not-a-real-token"),
    ];
    env.extend(proxy_env.iter().map(|(name, value)| (*name, value.as_str())));

    run_gq(home.path(), &["auth", "status", "--json"], &env, None).await;

    let requests = proxy.requests();
    assert!(
        requests
            .first()
            .is_some_and(|r| r.starts_with("CONNECT gitquarry-proxy-test.invalid:443 ")),
        "{requests:?}"
    );
    assert!(!requests.concat().contains("gqp_"), "{requests:?}");
}

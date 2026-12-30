use crate::server::Server;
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

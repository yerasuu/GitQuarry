use gitquarry_test_support::in_process;
use gitquarry_test_support::module_process::free_port;
use std::os::fd::OwnedFd;
use std::process::Command;

#[tokio::test]
async fn a_port_taken_between_the_pick_and_the_bind_is_given_up() {
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let taken = held.local_addr().unwrap().port();
    // Only another process may hold it: the helper takes a port this one
    // listens on for its own server.
    let mut holder = Command::new("sleep")
        .arg("60")
        .stdin(OwnedFd::from(held))
        .spawn()
        .unwrap();
    let mut picks = [taken, free_port()].into_iter();

    let address = in_process::serve_from(
        || picks.next().unwrap(),
        |address| async move {
            let _listener = tokio::net::TcpListener::bind(address).await?;
            std::future::pending::<std::io::Result<()>>().await
        },
    )
    .await;

    holder.kill().unwrap();
    holder.wait().unwrap();
    assert_ne!(address, format!("127.0.0.1:{taken}"));
}

//! Servers run inside the test process, for `run_server` functions that only
//! take an address.

use crate::module_process::{free_port, listens};
use std::fmt::Debug;
use std::future::Future;
use std::time::{Duration, Instant};

/// Runs `serve` on a free loopback port and returns its `127.0.0.1:port` once
/// this process listens there.
///
/// # Panics
/// If no port could be served within a minute.
pub async fn serve<F, Fut, T, E>(serve: F) -> String
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<T, E>> + Send + 'static,
    T: Send + 'static,
    E: Debug + Send + 'static,
{
    serve_from(free_port, serve).await
}

/// [`serve`] on the ports `pick` hands out. A port is only free when picked:
/// if another process takes it before the bind, the next one is tried, and
/// its answer isn't taken for this server's.
///
/// # Panics
/// As [`serve`].
pub async fn serve_from<P, F, Fut, T, E>(mut pick: P, serve: F) -> String
where
    P: FnMut() -> u16,
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<T, E>> + Send + 'static,
    T: Send + 'static,
    E: Debug + Send + 'static,
{
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let port = pick();
        let address = format!("127.0.0.1:{port}");
        let server = tokio::spawn(serve(address.clone()));
        while !server.is_finished() {
            if listens(std::process::id(), port) {
                return address;
            }
            assert!(Instant::now() < deadline, "the server never listened on {address}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let ended = server.await.map(|served| served.map(drop));
        assert!(Instant::now() < deadline, "no port could be served: {ended:?}");
    }
}

use crate::module_process::free_port;
use gitquarry_core::app::AppContext;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

/// Serves ssh for `ctx` on a loopback port of this test process and returns the
/// port once the server answers there. A port something else takes between its
/// pick and the server's bind is given up for another.
///
/// # Panics
///
/// No server answered on any of the ports tried.
pub async fn ssh_server(ctx: Arc<AppContext>) -> u16 {
    for _ in 0..5 {
        // `run_server` only takes an address, so the port is picked first.
        let port = free_port();
        let server_ctx = Arc::clone(&ctx);
        let server = tokio::spawn(async move {
            gitquarry_core::git::ssh::run_server(&format!("127.0.0.1:{port}"), server_ctx).await
        });
        // The listener only binds after the host key is loaded or created in
        // the bucket, so it takes a moment.
        for _ in 0..200 {
            if server.is_finished() {
                break;
            }
            if greets(port).await {
                return port;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        server.abort();
    }
    panic!("no ssh server came up");
}

/// Whether an ssh server, not just any listener, answers on `port`.
async fn greets(port: u16) -> bool {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)).await else {
        return false;
    };
    let mut banner = [0; 4];
    stream.read_exact(&mut banner).await.is_ok() && &banner == b"SSH-"
}

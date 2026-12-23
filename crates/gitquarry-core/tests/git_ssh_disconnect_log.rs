//! What `git::ssh::run_server` logs for a connection that ends badly. Alone in
//! its binary because it installs the process-wide tracing subscriber.

use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Capture {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }

    async fn wait_for(&self, needle: &str) -> String {
        for _ in 0..200 {
            let text = self.text();
            if text.contains(needle) {
                return text;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("{needle:?} never logged: {}", self.text());
    }
}

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Connects and reads the server's identification line: closing with it unread
/// would send a reset instead of a plain end of stream.
async fn greeted(port: u16) -> BufReader<TcpStream> {
    for _ in 0..100 {
        if let Ok(stream) = TcpStream::connect(("127.0.0.1", port)).await {
            let mut stream = BufReader::new(stream);
            let mut banner = String::new();
            stream.read_line(&mut banner).await.unwrap();
            return stream;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the ssh server never listened");
}

#[tokio::test]
async fn a_hang_up_is_logged_at_debug_and_a_protocol_failure_as_an_error() {
    let logs = Capture::default();
    let writer = logs.clone();
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish(),
    )
    .unwrap();
    let bucket = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(bucket.path()));
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    tokio::spawn(async move {
        gitquarry_core::git::ssh::run_server(&format!("127.0.0.1:{port}"), ctx)
            .await
            .unwrap();
    });

    let mut probe = greeted(port).await;
    probe.shutdown().await.unwrap();
    probe.read_to_end(&mut Vec::new()).await.unwrap();
    let text = logs
        .wait_for("SSH client disconnected before finishing error=Disconnected")
        .await;
    assert!(!text.contains("ERROR"), "{text}");

    let mut stranger = greeted(port).await;
    stranger.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
    let text = logs.wait_for("SSH session failed").await;
    assert!(text.contains("ERROR"), "{text}");
}

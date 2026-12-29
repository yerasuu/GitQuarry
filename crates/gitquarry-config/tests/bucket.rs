//! The bound on every call to a remote bucket, against an endpoint that takes
//! the request and never answers, or answers slowly.

use gitquarry_config::open_bucket;
use s3db::{Backend, BackendConfig, S3Params};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

/// A bucket whose endpoint gives each connection to `answer`, and a message for
/// each request it gets.
async fn bucket<F>(answer: fn(TcpStream) -> F) -> (Arc<dyn Backend>, mpsc::UnboundedReceiver<()>)
where
    F: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (asked, asks) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let asked = asked.clone();
            tokio::spawn(async move {
                let mut buf = [0; 16 * 1024];
                assert!(stream.read(&mut buf).await.unwrap() > 0);
                let _ = asked.send(());
                answer(stream).await;
            });
        }
    });
    let mut params = S3Params::new("b", "id", "secret".to_string().into());
    params.endpoint_url = Some(format!("http://127.0.0.1:{port}"));
    params.path_style = true;
    params.allow_insecure_http = true;
    let backend = open_bucket(&BackendConfig::S3(params)).unwrap();
    (backend, asks)
}

async fn silence(mut stream: TcpStream) {
    let mut rest = Vec::new();
    let _ = stream.read_to_end(&mut rest).await;
}

const CHUNK: usize = 1024;
const CHUNKS: usize = 60;

/// An object that takes ten minutes to arrive, without ever stopping for long.
async fn trickle(mut stream: TcpStream) {
    let head = format!(
        "HTTP/1.1 200 OK\r\nETag: \"e\"\r\nContent-Length: {}\r\n\r\n",
        CHUNK * CHUNKS
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    for _ in 0..CHUNKS {
        stream.write_all(&[b'x'; CHUNK]).await.unwrap();
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

/// Runs `call` until the endpoint has its request, then lets only timers move
/// it on, for up to six hours of them.
async fn outlast<T>(asks: &mut mpsc::UnboundedReceiver<()>, call: impl Future<Output = T>) -> T {
    tokio::pin!(call);
    tokio::select! {
        _ = &mut call => panic!("the call ended before the endpoint got its request"),
        asked = asks.recv() => asked.unwrap(),
    }
    tokio::time::pause();
    let ended = tokio::time::timeout(Duration::from_secs(6 * 60 * 60), call).await;
    tokio::time::resume();
    ended.expect("the call waits for the endpoint without a limit")
}

#[tokio::test]
async fn a_call_the_bucket_never_answers_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, mut asks) = bucket(silence).await;
    assert!(outlast(&mut asks, backend.get("k")).await.is_err());
    assert!(outlast(&mut asks, backend.put_cas("k", vec![1], None)).await.is_err());
    assert!(outlast(&mut asks, backend.list_prefix("k")).await.is_err());
    let file = dir.path().join("file");
    assert!(outlast(&mut asks, backend.get_stream("k", &file)).await.is_err());
    std::fs::write(&file, "content").unwrap();
    assert!(outlast(&mut asks, backend.put_stream("k", &file)).await.is_err());
}

#[tokio::test]
async fn a_long_download_that_keeps_moving_is_not_cut() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, mut asks) = bucket(trickle).await;
    let file = dir.path().join("file");
    outlast(&mut asks, backend.get_stream("k", &file)).await.unwrap();
    assert_eq!(std::fs::metadata(&file).unwrap().len(), (CHUNK * CHUNKS) as u64);
}

/// Half an object, and then the connection is gone.
async fn cut(mut stream: TcpStream) {
    let head = format!("HTTP/1.1 200 OK\r\nETag: \"e\"\r\nContent-Length: {CHUNK}\r\n\r\n");
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(&[b'x'; CHUNK / 2]).await.unwrap();
}

#[tokio::test]
async fn a_download_that_fails_leaves_the_file_as_it_was_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, _asks) = bucket(cut).await;
    let file = dir.path().join("file");
    std::fs::write(&file, "what a retry got").unwrap();

    assert!(backend.get_stream("k", &file).await.is_err());

    assert_eq!(std::fs::read_to_string(&file).unwrap(), "what a retry got");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

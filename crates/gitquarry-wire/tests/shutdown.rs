use axum::Router;
use axum::routing::get;
use gitquarry_wire::shutdown::{Grace, ModuleShutdown};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Serves a `/slow` route that answers after `delay`, returns its address
/// and the task running [`ModuleShutdown::serve`].
async fn start(
    shutdown: &ModuleShutdown,
    grace: Grace,
    delay: Duration,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<anyhow::Result<()>>) {
    let app = Router::new().route(
        "/slow",
        get(move || async move {
            tokio::time::sleep(delay).await;
            "done"
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = shutdown.clone();
    let task = tokio::spawn(async move { shutdown.serve(listener, app, grace, "test").await });
    (addr, task)
}

async fn get_slow(addr: std::net::SocketAddr) -> String {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(b"GET /slow HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut out = String::new();
    stream.read_to_string(&mut out).await.unwrap();
    out
}

#[test]
fn grace_accepts_only_its_range() {
    assert!(Grace::try_from(0).is_err());
    assert!(Grace::try_from(Grace::MAX_SECS + 1).is_err());
    assert_eq!(Grace::try_from(1).unwrap().duration(), Duration::from_secs(1));
    assert_eq!(Grace::try_from(3600).unwrap().duration(), Duration::from_secs(3600));
    assert_eq!(Grace::default().duration(), Duration::from_secs(120));
}

#[tokio::test]
async fn an_in_flight_request_finishes_and_new_connections_are_refused() {
    let shutdown = ModuleShutdown::default();
    let (addr, task) = start(&shutdown, Grace::try_from(10).unwrap(), Duration::from_millis(600)).await;
    let request = tokio::spawn(get_slow(addr));
    tokio::time::sleep(Duration::from_millis(200)).await;

    shutdown.begin_drain();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        TcpStream::connect(addr).await.is_err(),
        "accepted after the drain began"
    );

    assert!(request.await.unwrap().contains("done"));
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_request_past_the_grace_is_left_behind() {
    let shutdown = ModuleShutdown::default();
    let (addr, task) = start(&shutdown, Grace::try_from(1).unwrap(), Duration::from_secs(30)).await;
    let _request = tokio::spawn(get_slow(addr));
    tokio::time::sleep(Duration::from_millis(200)).await;

    let began = Instant::now();
    shutdown.begin_drain();
    task.await.unwrap().unwrap();
    assert!(began.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn tracked_tasks_hold_the_drain_and_ticks_stop() {
    let shutdown = ModuleShutdown::default();
    let (_addr, task) = start(&shutdown, Grace::try_from(10).unwrap(), Duration::ZERO).await;
    let worker = shutdown.clone();
    let (passes_tx, passes_rx) = tokio::sync::oneshot::channel();
    shutdown.spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_millis(20));
        let mut passes = 0u32;
        while worker.next_tick(&mut ticker).await {
            passes += 1;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let _ = passes_tx.send(passes);
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    let began = Instant::now();
    shutdown.begin_drain();
    task.await.unwrap().unwrap();
    assert!(
        began.elapsed() >= Duration::from_millis(250),
        "didn't wait for the task"
    );
    assert!(passes_rx.await.unwrap() >= 1);
}

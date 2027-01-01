use std::net::SocketAddr;

/// `app` served on a loopback port of its own, as a base URL.
///
/// The server stops with the caller's runtime, but no later [`serve_fake_peer`]
/// of the process gets its port: what the code under test remembers of a peer
/// by URL, for longer than one test, would otherwise answer for another test's.
pub async fn serve_fake_peer(app: axum::Router) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("binding a loopback port");
    // Never closed: a second handle on the socket is what holds the port.
    std::mem::forget(listener.try_clone().expect("duplicating the listener"));
    listener
        .set_nonblocking(true)
        .expect("making the listener non-blocking");
    let listener = tokio::net::TcpListener::from_std(listener).expect("handing the listener to tokio");
    let addr = listener.local_addr().expect("reading the listener's address");
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .expect("serving a fake peer")
    });
    format!("http://{addr}")
}

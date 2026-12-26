//! A client that disconnects while the server is in the middle of its
//! request, over a real socket: hyper then drops the handler, which a
//! request sent straight to the router never shows.

use axum::serve::ListenerExt;
use gitquarry_core::app::AppContext;
use gitquarry_core::storage::{Backend, Cas};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

/// The real backend, except that the next write whose key ends in the armed
/// suffix waits until it is let go.
#[derive(Debug)]
pub struct HeldWrite {
    inner: Arc<dyn Backend>,
    suffix: Mutex<Option<&'static str>>,
    reached: Notify,
    resume: Notify,
}

/// A form or JSON POST for [`HeldWrite::leave_during`].
pub struct Post<'a> {
    pub path: &'a str,
    pub headers: &'a [(&'a str, &'a str)],
    pub body: String,
}

impl HeldWrite {
    pub fn over(inner: Arc<dyn Backend>) -> Arc<HeldWrite> {
        Arc::new(HeldWrite {
            inner,
            suffix: Mutex::default(),
            reached: Notify::new(),
            resume: Notify::new(),
        })
    }

    /// Makes the next write of a key ending in `suffix` wait for
    /// [`Self::let_go`], for a test that drives the writes itself.
    pub fn arm(&self, suffix: &'static str) {
        *self.suffix.lock().expect("suffix mutex poisoned") = Some(suffix);
    }

    /// Resolves once the armed write is waiting.
    pub async fn reached(&self) {
        self.reached.notified().await;
    }

    pub fn let_go(&self) {
        self.resume.notify_one();
    }

    /// Sends `post` to `app`, disconnects once it writes a key ending in
    /// `suffix`, starts a drain of `ctx`, and only then lets the write go on.
    /// Returns when the drain has nothing left to wait for, so what the
    /// bucket holds then is final. `ctx` must use this backend; its drain
    /// can't be undone, so this works once per context.
    pub async fn leave_during(&self, ctx: &AppContext, app: axum::Router, suffix: &'static str, post: Post<'_>) {
        let send = |client: &reqwest::Client, base: &str| {
            let request = client.post(format!("{base}{}", post.path)).body(post.body);
            post.headers
                .iter()
                .fold(request, |request, (name, value)| request.header(*name, *value))
        };
        self.leave_request(ctx, app, suffix, send).await;
    }

    /// [`Self::leave_during`] for any request, which `request` makes out of a
    /// client and the server's base URL.
    pub async fn leave_request(
        &self,
        ctx: &AppContext,
        app: axum::Router,
        suffix: &'static str,
        request: impl FnOnce(&reqwest::Client, &str) -> reqwest::RequestBuilder,
    ) {
        self.arm(suffix);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("binding");
        let base = format!("http://{}", listener.local_addr().expect("the bound address"));
        // `tap_io` as in `webui::run_server`: only axum's own listener types
        // can hand out the peer's address.
        let listener = ctx.shutdown.http_listener(listener).tap_io(|_| {});
        let server = tokio::spawn(async move {
            axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await
        });
        let request = request(&reqwest::Client::new(), &base);
        let mut client = tokio::spawn(request.send());
        tokio::select! {
            () = within(self.reached.notified(), "the request never got to the write") => {}
            answer = &mut client => panic!("answered before the write: {answer:?}"),
        }
        client.abort();
        within(
            async {
                while ctx.shutdown.in_flight().http_connections > 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            },
            "the server never noticed that the client left",
        )
        .await;
        ctx.shutdown.begin_drain();
        self.let_go();
        within(ctx.shutdown.wait_idle(), "the drain never finished").await;
        server.abort();
    }

    async fn before_write(&self, key: &str) {
        let held = self
            .suffix
            .lock()
            .expect("suffix mutex poisoned")
            .take_if(|suffix| key.ends_with(*suffix))
            .is_some();
        if held {
            self.reached.notify_one();
            self.resume.notified().await;
        }
    }
}

async fn within<T>(what: impl Future<Output = T>, otherwise: &str) -> T {
    tokio::time::timeout(Duration::from_secs(60), what)
        .await
        .unwrap_or_else(|_| panic!("{otherwise}"))
}

#[async_trait::async_trait]
impl Backend for HeldWrite {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.inner.get(key).await
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        self.before_write(key).await;
        self.inner.put_cas(key, body, expected_etag).await
    }

    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }

    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        self.inner.delete_cas(key, expected_etag).await
    }

    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete_many(keys).await
    }

    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }

    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.before_write(key).await;
        self.inner.put_stream(key, source).await
    }

    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

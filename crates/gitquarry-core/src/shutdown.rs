//! Graceful shutdown for one server process: on SIGTERM both listeners stop
//! accepting, what is already running gets a bounded grace to finish, and
//! only then is the rest cut (see #299).
//!
//! One [`Shutdown`] lives in [`crate::app::AppContext`], so the ssh:// accept
//! loop, the web listener, the post-push bookkeeping and the periodic sweeps
//! all observe the same two moments: *drain* (stop starting new work) and
//! *force* (the grace is over). Before the drain, a *withdrawn* flag makes
//! readiness probes fail while everything keeps serving (see #303). Which signal starts the drain and how long
//! the grace is are the binary's business; this module only keeps the state
//! and the counts. Built on tokio-util's
//! [`CancellationToken`](https://docs.rs/tokio-util/0.7.20/tokio_util/sync/struct.CancellationToken.html)
//! and [`TaskTracker`](https://docs.rs/tokio-util/0.7.20/tokio_util/task/task_tracker/struct.TaskTracker.html).

use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{self, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;

/// How long a periodic task's pass may go on once a drain starts. Short of
/// [`Grace::DEFAULT`], so a pass stuck on a peer that never answers doesn't
/// use up a grace meant for the clients still connected.
const PASS_WRAP_UP: Duration = Duration::from_secs(30);

#[derive(Debug, Default, Clone)]
pub struct Shutdown {
    withdrawn: Arc<AtomicBool>,
    drain: CancellationToken,
    force: CancellationToken,
    ssh_sessions: TaskTracker,
    http_connections: TaskTracker,
    tasks: TaskTracker,
    running: Arc<Mutex<BTreeMap<&'static str, usize>>>,
}

/// One task's entry in [`Shutdown::running_tasks`], removed on drop so a task
/// that panics leaves the list too.
struct Running {
    name: &'static str,
    all: Arc<Mutex<BTreeMap<&'static str, usize>>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut all = self.all.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = all.get_mut(self.name) {
            *count -= 1;
            if *count == 0 {
                all.remove(self.name);
            }
        }
    }
}

/// The path of the function `F` was written in. Diagnostic only: the compiler
/// doesn't promise what a type name looks like.
fn task_name<F>() -> &'static str {
    std::any::type_name::<F>().trim_end_matches("::{{closure}}")
}

/// What a drain is still waiting for.
///
/// `http_connections` counts open connections, not requests: once the drain
/// starts, hyper closes every idle keep-alive connection right away, so
/// from then on each one left is a request still being served, a pack
/// stream included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InFlight {
    pub ssh_sessions: usize,
    pub http_connections: usize,
    pub tasks: usize,
}

impl Shutdown {
    /// Whether a drain has started. It never goes back to `false`: a
    /// draining process only exits. A readiness probe answers 503 from this
    /// moment so the proxy in front stops routing here.
    pub fn is_draining(&self) -> bool {
        self.drain.is_cancelled()
    }

    /// Starts the unready phase that precedes a drain: readiness probes
    /// fail from now on while both listeners keep accepting and serving, so
    /// a proxy that probes on a new connection sees a 503 and takes this
    /// instance out of rotation before the drain closes the ports. A probe
    /// that arrived after the listeners closed would get a refused
    /// connection instead, which a proxy can't tell from a crash.
    /// Idempotent.
    pub fn withdraw(&self) {
        self.withdrawn.store(true, Ordering::Release);
    }

    /// Whether readiness probes must fail: from [`Self::withdraw`] or
    /// [`Self::begin_drain`] on. Never goes back to `false`.
    pub fn is_withdrawn(&self) -> bool {
        self.withdrawn.load(Ordering::Acquire) || self.is_draining()
    }

    /// Stops new work: both listeners stop accepting, the periodic sweeps
    /// stop at their next tick, and [`Self::wait_idle`] can resolve.
    /// Idempotent.
    pub fn begin_drain(&self) {
        self.withdraw();
        self.ssh_sessions.close();
        self.http_connections.close();
        self.tasks.close();
        self.drain.cancel();
    }

    /// Resolves once [`Self::begin_drain`] has been called.
    pub async fn drain_started(&self) {
        self.drain.cancelled().await;
    }

    /// [`Self::drain_started`] without the borrow, for an API that needs a
    /// `'static` future such as axum's `with_graceful_shutdown`.
    pub fn drain_started_owned(&self) -> WaitForCancellationFutureOwned {
        self.drain.clone().cancelled_owned()
    }

    /// Ends the grace: every ssh session still open is disconnected with a
    /// "server restarting" message. HTTP connections are not touched here;
    /// they end with the process.
    pub fn force(&self) {
        self.force.cancel();
    }

    /// Resolves once [`Self::force`] has been called.
    pub async fn forced(&self) {
        self.force.cancelled().await;
    }

    /// Runs `task` detached but counted, so a drain waits for it within the
    /// grace. For work a client already got its answer for and that must
    /// still happen (a push's audit entry, its search index update); a
    /// periodic sweep goes through [`Self::spawn_periodic`]. Spawning keeps
    /// working after the drain has started: a push that finishes during the
    /// drain still records itself.
    pub fn spawn<F>(&self, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.spawn_named(task_name::<F>(), task);
    }

    fn spawn_named<F>(&self, name: &'static str, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        *self
            .running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(name)
            .or_default() += 1;
        let running = Running {
            name,
            all: Arc::clone(&self.running),
        };
        self.tasks.spawn(async move {
            let _running = running;
            task.await;
        });
    }

    /// [`Self::spawn`] for a periodic sweep, or anything else the next start
    /// does again: once a drain starts, `task` has [`PASS_WRAP_UP`] to return
    /// and is then dropped wherever it is. `task` must therefore survive being
    /// cut at any await, as it must survive the process being killed.
    pub fn spawn_periodic<F>(&self, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let name = task_name::<F>();
        let drain = self.drain.clone();
        self.spawn_named(name, async move {
            let overdue = async {
                drain.cancelled().await;
                tokio::time::sleep(PASS_WRAP_UP).await;
            };
            tokio::select! {
                () = task => {}
                () = overdue => tracing::warn!(
                    task = name,
                    wrap_up_secs = PASS_WRAP_UP.as_secs(),
                    "periodic task still busy after the drain started, cut"
                ),
            }
        });
    }

    /// [`Self::spawn`] and wait for what `task` returns. If the caller is
    /// dropped meanwhile, as a request's handler is when its client leaves,
    /// `task` still runs to its end.
    ///
    /// # Errors
    ///
    /// `task` panicked.
    pub async fn run_to_end<F, T>(&self, task: F) -> Result<T>
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let (done, outcome) = tokio::sync::oneshot::channel();
        self.spawn_named(task_name::<F>(), async move {
            // Fails only when the caller is gone, which is the case this exists for.
            let _ = done.send(task.await);
        });
        outcome.await.context("the task stopped before it finished")
    }

    pub(crate) fn spawn_ssh_session<F>(&self, session: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.ssh_sessions.spawn(session);
    }

    /// Wraps the web listener so each accepted connection counts as in
    /// flight until it closes.
    pub fn http_listener(&self, listener: TcpListener) -> HttpListener {
        HttpListener {
            listener,
            connections: self.http_connections.clone(),
        }
    }

    pub fn in_flight(&self) -> InFlight {
        InFlight {
            ssh_sessions: self.ssh_sessions.len(),
            http_connections: self.http_connections.len(),
            tasks: self.tasks.len(),
        }
    }

    /// The tasks [`InFlight::tasks`] counts, as `path::of::function` or
    /// `path::of::function x3`, comma-separated: what a drain that doesn't
    /// end is waiting for.
    pub fn running_tasks(&self) -> String {
        self.running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(name, count)| match count {
                1 => (*name).to_string(),
                _ => format!("{name} x{count}"),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Resolves once nothing is in flight. Only resolves after
    /// [`Self::begin_drain`]: until then more work can always arrive.
    pub async fn wait_idle(&self) {
        // Connections first: a push still running spawns its bookkeeping
        // when it ends, so the task count can drop to zero and rise again
        // until the last connection is gone.
        tokio::join!(self.ssh_sessions.wait(), self.http_connections.wait());
        self.tasks.wait().await;
    }

    /// Resolves once every ssh session has ended. After [`Self::force`] that
    /// is how long the "server restarting" disconnects take to go out.
    pub async fn wait_ssh_sessions(&self) {
        self.ssh_sessions.wait().await;
    }

    /// The next tick of a periodic sweep, or `false` once draining, so a
    /// sweep never starts a new pass during a drain. A pass already running
    /// is [`Self::spawn_periodic`]'s to bound.
    pub async fn next_tick(&self, ticker: &mut tokio::time::Interval) -> bool {
        tokio::select! {
            biased;
            () = self.drain.cancelled() => false,
            _ = ticker.tick() => true,
        }
    }
}

/// How long a drain waits for in-flight work before cutting it:
/// `--shutdown-grace` or `shutdown_grace_secs`, in seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grace(Duration);

impl Grace {
    /// Long enough for an ordinary clone or push behind a blue/green switch
    /// to finish (decision #327, D5); a container runtime's stop timeout must
    /// sit above whatever is configured.
    pub const DEFAULT: Grace = Grace(Duration::from_secs(120));
    pub const MIN_SECS: u64 = 1;
    /// The cap for long clones: past an hour a restart waiting on one
    /// transfer is a stuck deploy, not a drain.
    pub const MAX_SECS: u64 = 3600;

    pub fn duration(self) -> Duration {
        self.0
    }
}

impl TryFrom<u64> for Grace {
    type Error = anyhow::Error;

    fn try_from(secs: u64) -> Result<Self> {
        if !(Self::MIN_SECS..=Self::MAX_SECS).contains(&secs) {
            bail!(
                "shutdown grace of {secs} s is out of range (use {} to {})",
                Self::MIN_SECS,
                Self::MAX_SECS
            );
        }
        Ok(Grace(Duration::from_secs(secs)))
    }
}

impl FromStr for Grace {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let secs = s
            .trim()
            .parse::<u64>()
            .with_context(|| format!("shutdown grace '{s}' is not a whole number of seconds"))?;
        Grace::try_from(secs)
    }
}

/// How long a stopping server stays up but unready before its drain starts:
/// `--shutdown-unready` or `shutdown_unready_secs`, in seconds. Zero skips
/// the phase, closing both listeners at the first signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unready(Duration);

impl Unready {
    /// Covers a load balancer probing every second or two, with a failed
    /// probe or two to spare, before the ports close.
    pub const DEFAULT: Unready = Unready(Duration::from_secs(5));
    /// Past five minutes a proxy that hasn't noticed is misconfigured, and
    /// the wait only delays the deploy.
    pub const MAX_SECS: u64 = 300;

    pub fn duration(self) -> Duration {
        self.0
    }
}

impl TryFrom<u64> for Unready {
    type Error = anyhow::Error;

    fn try_from(secs: u64) -> Result<Self> {
        if secs > Self::MAX_SECS {
            bail!(
                "shutdown unready phase of {secs} s is out of range (use 0 to {})",
                Self::MAX_SECS
            );
        }
        Ok(Unready(Duration::from_secs(secs)))
    }
}

impl FromStr for Unready {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let secs = s
            .trim()
            .parse::<u64>()
            .with_context(|| format!("shutdown unready phase '{s}' is not a whole number of seconds"))?;
        Unready::try_from(secs)
    }
}

/// The web listener as [`Shutdown::http_listener`] returns it.
#[derive(Debug)]
pub struct HttpListener {
    listener: TcpListener,
    connections: TaskTracker,
}

impl axum::serve::Listener for HttpListener {
    type Io = HttpConnection;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (HttpConnection, SocketAddr) {
        // axum's own impl retries and backs off on accept errors.
        let (stream, addr) = axum::serve::Listener::accept(&mut self.listener).await;
        let connection = HttpConnection {
            stream,
            _in_flight: self.connections.token(),
        };
        (connection, addr)
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }
}

/// One accepted web connection; counts as in flight until dropped, which
/// hyper does when the connection closes.
#[derive(Debug)]
pub struct HttpConnection {
    stream: TcpStream,
    _in_flight: TaskTrackerToken,
}

impl AsyncRead for HttpConnection {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for HttpConnection {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut task::Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }
}

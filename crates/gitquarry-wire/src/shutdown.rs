//! Graceful shutdown for the optional module binaries (tracker, artifacts,
//! federation), which serve a loopback API with `axum::serve` and own no
//! other listener (see #300).
//!
//! The first SIGTERM or SIGINT stops the listener, so no new connection is
//! accepted, and gives the connections already open and the tracked
//! background work ([`ModuleShutdown::spawn`]) a [`Grace`] to finish; what
//! outlives it is cut when the process exits. A second signal exits at once
//! with status 1.
//!
//! `gitquarry-core` has its own, richer coordinator
//! (`gitquarry_core::shutdown`: an unready phase, ssh sessions, forced
//! disconnects), and the server its own drain. They can't be reused here
//! because the modules don't depend on core; what the two share is
//! [`Signals`] and [`CountedListener`], which live here, over tokio-util's
//! [`CancellationToken`](https://docs.rs/tokio-util/0.7.20/tokio_util/sync/struct.CancellationToken.html)
//! and [`TaskTracker`](https://docs.rs/tokio-util/0.7.20/tokio_util/task/task_tracker/struct.TaskTracker.html).

use anyhow::{Context, Result, bail};
use axum::Router;
use std::future::{Future, IntoFuture};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{self, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;
use tracing::{info, warn};

/// How long a drain waits for in-flight work before the process exits and
/// cuts it: the `shutdown_grace_secs` key of each module's config, in
/// seconds. Deserializes from that integer and refuses a value out of range.
#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(try_from = "u64")]
pub struct Grace(Duration);

impl Grace {
    /// The same 120 s as core's `--shutdown-grace`, so a module and the core
    /// it serves give a long transfer the same time.
    pub const DEFAULT: Grace = Grace(Duration::from_secs(120));
    pub const MIN_SECS: u64 = 1;
    /// Past an hour a restart waiting on one transfer is a stuck deploy.
    pub const MAX_SECS: u64 = 3600;

    pub fn duration(self) -> Duration {
        self.0
    }
}

impl Default for Grace {
    fn default() -> Self {
        Grace::DEFAULT
    }
}

impl TryFrom<u64> for Grace {
    type Error = anyhow::Error;

    fn try_from(secs: u64) -> Result<Self> {
        if !(Self::MIN_SECS..=Self::MAX_SECS).contains(&secs) {
            bail!(
                "shutdown_grace_secs of {secs} is out of range (use {} to {})",
                Self::MIN_SECS,
                Self::MAX_SECS
            );
        }
        Ok(Grace(Duration::from_secs(secs)))
    }
}

/// The shared state of one module's shutdown: whether a drain has started,
/// the open connections and the tracked background tasks. Cloning shares
/// all three, so a clone goes to every task that must stop with the drain.
#[derive(Debug, Clone, Default)]
pub struct ModuleShutdown {
    drain: CancellationToken,
    connections: TaskTracker,
    tasks: TaskTracker,
}

impl ModuleShutdown {
    /// Registers the SIGTERM and SIGINT handlers and returns the state they
    /// drive: the first signal calls [`Self::begin_drain`], the second ends
    /// the process with status 1.
    ///
    /// Registering replaces the default action (exit), so call this before
    /// anything that ought to be drained starts. Must run inside a tokio
    /// runtime.
    ///
    /// # Errors
    ///
    /// When a signal handler can't be registered.
    pub fn install() -> Result<Self> {
        let mut signals = Signals::register()?;
        let shutdown = Self::default();
        let handle = shutdown.clone();
        tokio::spawn(async move {
            signals.recv().await;
            info!("shutdown signal received: draining");
            handle.begin_drain();
            signals.recv().await;
            warn!(
                connections_cut = handle.connections.len(),
                tasks_cut = handle.tasks.len(),
                "second shutdown signal: exiting without waiting"
            );
            // Not a return value: the signal arrives while `serve` is
            // waiting, and the point of the second signal is not to wait.
            std::process::exit(1);
        });
        Ok(shutdown)
    }

    /// Starts the drain, as the first signal does. Idempotent.
    pub fn begin_drain(&self) {
        self.connections.close();
        self.tasks.close();
        self.drain.cancel();
    }

    pub fn is_draining(&self) -> bool {
        self.drain.is_cancelled()
    }

    /// Resolves once a drain starts: for tracked work that is dropped rather
    /// than finished when the module stops, raced against it, so the drain
    /// doesn't wait on it.
    pub async fn draining(&self) {
        self.drain.cancelled().await;
    }

    /// Waits for `step`, a part of the startup that holds nothing to finish,
    /// or until a drain starts: `None` then, with `step` dropped wherever it
    /// was. For whatever comes before [`Self::serve`] and asks the bucket, which
    /// may take minutes to answer or never do.
    ///
    /// # Errors
    ///
    /// Those of `step`.
    pub async fn unless_draining<T>(&self, step: impl Future<Output = Result<T>>) -> Result<Option<T>> {
        tokio::select! {
            biased;
            () = self.draining() => {
                info!("stopped before serving");
                Ok(None)
            }
            done = step => done.map(Some),
        }
    }

    /// Runs `task` detached but counted, so a drain waits for it within the
    /// grace. For periodic work: pair it with [`Self::next_tick`] so it
    /// starts no new pass once draining.
    pub fn spawn<F>(&self, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.tasks.spawn(task);
    }

    /// The next tick of a periodic task, or `false` once draining, so it
    /// never begins a pass during a drain. A pass already running finishes,
    /// or is cut when the grace ends.
    pub async fn next_tick(&self, ticker: &mut tokio::time::Interval) -> bool {
        tokio::select! {
            biased;
            () = self.drain.cancelled() => false,
            _ = ticker.tick() => true,
        }
    }

    /// Serves `app` on `listener` until a drain starts, then waits up to
    /// `grace` for the open connections and tracked tasks and returns `Ok`,
    /// whether they finished or the grace ran out; the caller then exits the
    /// process, which cuts what is left. A connection counts until it
    /// closes, so a download body still streaming holds the drain. `module`
    /// only names the process in the logs.
    ///
    /// Once draining no new connection is accepted, so even a health probe
    /// is refused; only connections already open are answered.
    ///
    /// # Errors
    ///
    /// When the server stops with an I/O error before any drain.
    pub async fn serve(&self, listener: TcpListener, app: Router, grace: Grace, module: &'static str) -> Result<()> {
        let listener = CountedListener::new(listener, self.connections.clone());
        let server = axum::serve(listener, app)
            .with_graceful_shutdown(self.drain.clone().cancelled_owned())
            .into_future();
        tokio::pin!(server);
        let ended = tokio::select! {
            served = &mut server => Some(served),
            () = self.drain.cancelled() => None,
        };
        // A server with no open connection ends the moment the drain starts, so it may well
        // be seen first; the tracked tasks still have to be waited for then.
        let ended = match ended {
            Some(served) if !self.is_draining() => {
                return served.with_context(|| format!("{module}'s web server failed"));
            }
            ended => ended,
        };

        let started = Instant::now();
        info!(
            module,
            grace_secs = grace.duration().as_secs(),
            connections = self.connections.len(),
            tasks = self.tasks.len(),
            "draining: new connections are refused"
        );
        let idle = async {
            let served = match ended {
                Some(served) => served,
                None => (&mut server).await,
            };
            self.tasks.wait().await;
            served
        };
        match tokio::time::timeout(grace.duration(), idle).await {
            Ok(served) => {
                served.with_context(|| format!("{module}'s web server failed while draining"))?;
                info!(
                    module,
                    elapsed_ms = started.elapsed().as_millis(),
                    "drain finished, nothing was cut"
                );
            }
            Err(tokio::time::error::Elapsed { .. }) => warn!(
                module,
                connections_cut = self.connections.len(),
                tasks_cut = self.tasks.len(),
                "drain grace expired: cutting what is still running"
            ),
        }
        Ok(())
    }
}

/// SIGTERM (what `docker stop` and the container runtimes send) and SIGINT
/// (Ctrl-C), registered once at startup so a second one is still seen while
/// the first is being handled.
pub struct Signals {
    #[cfg(unix)]
    term: tokio::signal::unix::Signal,
    #[cfg(unix)]
    int: tokio::signal::unix::Signal,
}

impl Signals {
    /// Registering replaces the default action (exit), so this must happen
    /// before anything that ought to be drained starts. Must run inside a
    /// tokio runtime.
    ///
    /// # Errors
    ///
    /// When a signal handler can't be registered.
    pub fn register() -> Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Ok(Signals {
                term: signal(SignalKind::terminate()).context("couldn't register the SIGTERM handler")?,
                int: signal(SignalKind::interrupt()).context("couldn't register the SIGINT handler")?,
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Signals {})
        }
    }

    /// Resolves at the next SIGTERM or SIGINT.
    pub async fn recv(&mut self) {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.term.recv() => {}
                _ = self.int.recv() => {}
            }
        }
        #[cfg(not(unix))]
        {
            // Without a handler to register, an error here means Ctrl-C
            // can't be observed at all: waiting forever is all that's left.
            if tokio::signal::ctrl_c().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }
}

/// The listener with each accepted connection counted as in flight until it
/// closes, which is what lets a drain tell a finished server from one with
/// a request or a body stream still open.
#[derive(Debug)]
pub struct CountedListener {
    listener: TcpListener,
    connections: TaskTracker,
}

impl CountedListener {
    /// Counts in `connections`, whose owner closes it when the drain starts.
    pub fn new(listener: TcpListener, connections: TaskTracker) -> Self {
        CountedListener { listener, connections }
    }
}

impl axum::serve::Listener for CountedListener {
    type Io = CountedConnection;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (CountedConnection, SocketAddr) {
        // axum's own impl retries and backs off on accept errors.
        let (stream, addr) = axum::serve::Listener::accept(&mut self.listener).await;
        let connection = CountedConnection {
            stream,
            _in_flight: self.connections.token(),
        };
        (connection, addr)
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }
}

/// One accepted connection; counts as in flight until hyper drops it when
/// the connection closes.
#[derive(Debug)]
pub struct CountedConnection {
    stream: TcpStream,
    _in_flight: TaskTrackerToken,
}

impl AsyncRead for CountedConnection {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for CountedConnection {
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

//! The SIGTERM/SIGINT half of the graceful shutdown: which signals start a
//! drain, how long it waits, and what it logs. The state it drives lives in
//! [`gitquarry_core::shutdown`].
//!
//! The sequence after the first signal:
//! 1. [`withdraw`]: `/_readyz` answers 503 `draining` at once, both ports
//!    keep accepting and serving for the unready phase, so a proxy probing
//!    on new connections sees the 503 and stops routing here instead of
//!    meeting a refused connection.
//! 2. [`drain`]: both listeners close, in-flight work gets the grace.
//! 3. Past the grace, what is left is cut.
//!
//! A second signal at any step exits at once with status 1.

use anyhow::{Result, bail};
use gitquarry_core::shutdown::{Grace, Shutdown, Unready};
use std::time::Duration;
use tokio::time::Instant;
use tracing::{info, warn};

/// How often a drain logs what it is still waiting for.
const PROGRESS_EVERY: Duration = Duration::from_secs(10);
/// How long the forced ssh disconnects get to reach their clients once the
/// grace is over.
const DISCONNECT_FLUSH: Duration = Duration::from_secs(5);

/// SIGTERM (what `docker stop` and the container runtimes send) and SIGINT
/// (Ctrl-C), registered once at startup so a second one is still seen while
/// the first is being handled.
pub(crate) struct Signals {
    #[cfg(unix)]
    term: tokio::signal::unix::Signal,
    #[cfg(unix)]
    int: tokio::signal::unix::Signal,
}

impl Signals {
    /// Registering replaces the default action (exit), so this must happen
    /// before anything that ought to be drained starts.
    pub(crate) fn register() -> Result<Self> {
        #[cfg(unix)]
        {
            use anyhow::Context;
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

    pub(crate) async fn recv(&mut self) {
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

/// Runs after the first signal, before [`drain`]: marks the process
/// unready and keeps serving for `unready`. `Err` when a second signal
/// asked to exit without waiting.
pub(crate) async fn withdraw(shutdown: &Shutdown, unready: Unready, signals: &mut Signals) -> Result<()> {
    shutdown.withdraw();
    if unready.duration().is_zero() {
        return Ok(());
    }
    info!(
        unready_secs = unready.duration().as_secs(),
        "shutdown signal received: readiness withdrawn, still serving until the drain starts"
    );
    tokio::select! {
        () = tokio::time::sleep(unready.duration()) => Ok(()),
        () = signals.recv() => {
            log_cut(shutdown, "second shutdown signal: exiting without waiting");
            bail!("second shutdown signal received before the drain, exited without waiting");
        }
    }
}

/// Runs after [`withdraw`]: stops both listeners, waits for in-flight
/// work up to `grace`, then forces out what remains. `Ok` when the process
/// may exit normally, drained or cut at the grace; `Err` when a second
/// signal asked to exit without waiting.
pub(crate) async fn drain(shutdown: &Shutdown, grace: Grace, signals: &mut Signals) -> Result<()> {
    let started = Instant::now();
    shutdown.begin_drain();
    let at_start = shutdown.in_flight();
    info!(
        grace_secs = grace.duration().as_secs(),
        ssh_sessions = at_start.ssh_sessions,
        http_connections = at_start.http_connections,
        tasks = at_start.tasks,
        "draining: new connections are refused"
    );

    let idle = shutdown.wait_idle();
    tokio::pin!(idle);
    let deadline = tokio::time::sleep(grace.duration());
    tokio::pin!(deadline);
    let mut progress = tokio::time::interval_at(started + PROGRESS_EVERY, PROGRESS_EVERY);
    loop {
        tokio::select! {
            () = &mut idle => {
                info!(elapsed_ms = elapsed_ms(started), "drain finished, nothing was cut");
                return Ok(());
            }
            () = &mut deadline => break,
            _ = progress.tick() => {
                let now = shutdown.in_flight();
                info!(
                    elapsed_secs = started.elapsed().as_secs(),
                    ssh_sessions = now.ssh_sessions,
                    http_connections = now.http_connections,
                    tasks = now.tasks,
                    running = %shutdown.running_tasks(),
                    "draining"
                );
            }
            () = signals.recv() => {
                log_cut(shutdown, "second shutdown signal: exiting without waiting");
                bail!("second shutdown signal received during the drain, exited without waiting");
            }
        }
    }

    log_cut(shutdown, "drain grace expired: cutting what is still running");
    shutdown.force();
    tokio::select! {
        flushed = tokio::time::timeout(DISCONNECT_FLUSH, shutdown.wait_ssh_sessions()) => {
            if flushed.is_err() {
                warn!("some ssh sessions didn't close after the forced disconnect");
            }
        }
        () = signals.recv() => {}
    }
    info!(elapsed_ms = elapsed_ms(started), "drain finished");
    Ok(())
}

fn log_cut(shutdown: &Shutdown, message: &str) {
    let left = shutdown.in_flight();
    warn!(
        ssh_sessions_cut = left.ssh_sessions,
        http_connections_cut = left.http_connections,
        tasks_cut = left.tasks,
        running = %shutdown.running_tasks(),
        "{message}"
    );
}

fn elapsed_ms(started: Instant) -> u128 {
    started.elapsed().as_millis()
}

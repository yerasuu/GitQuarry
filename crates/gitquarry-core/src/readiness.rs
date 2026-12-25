//! Whether this instance can serve right now, as `/_readyz` reports it to a
//! load balancer or a deploy script (see #303). `/_healthz` only says the
//! process answers HTTP; this says the bucket opens with this process's key,
//! the data is one this binary may read, ssh:// is accepting, and every
//! configured module answers its signed health route at this wire version.
//!
//! A verdict is cached for [`CACHE_FOR`] so a probe flood costs the bucket
//! at most one read a second, and each check is bounded by
//! [`CHECK_TIMEOUT`] so the probe never hangs on a dead bucket or module.
//! The withdrawn flag of [`crate::shutdown::Shutdown`] bypasses the cache.

use crate::app::AppContext;
use crate::migrations::{self, ReaderFloorError};
use gitquarry_wire::ipc::SignedRequestBuilderExt;
use gitquarry_wire::without_contents;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::time::Instant;
use tracing::{debug, info, warn};

/// How long a verdict is reused. A dead bucket shows within this plus
/// [`CHECK_TIMEOUT`].
pub const CACHE_FOR: Duration = Duration::from_secs(1);

/// Bounds the storage checks together, and each module's request. The
/// storage checks and the modules run concurrently, so a probe answers
/// within about this long.
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(2);

/// The object read to prove the bucket answers and the cipher opens it: it
/// is read by every startup, so a bucket that can't serve it can't serve
/// anything.
const SEALED_PROBE_KEY: &str = ".conf/global.json";

/// Readiness state that lives in [`AppContext::readiness`].
#[derive(Debug, Default)]
pub struct Readiness {
    ssh_listening: AtomicBool,
    /// Async so concurrent probes wait for the one check in progress
    /// instead of each reading the bucket: that single flight is the point,
    /// and an atomic can't hold a verdict with its timestamp.
    last: tokio::sync::Mutex<Option<Cached>>,
}

#[derive(Debug)]
struct Cached {
    at: Instant,
    verdict: Verdict,
}

impl Readiness {
    pub(crate) fn set_ssh_listening(&self, listening: bool) {
        self.ssh_listening.store(listening, Ordering::Release);
    }
}

/// The answer `/_readyz` gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Ready,
    NotReady(Reason),
}

/// Why an instance is not ready. Its [`fmt::Display`] is the reason code
/// `/_readyz` sends anonymous callers: stable, short, and never carrying a
/// path, version, token or error text (those go to the server log).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Reason {
    /// A shutdown signal arrived: `draining`.
    Draining,
    /// The ssh:// listener isn't accepting: `ssh`.
    Ssh,
    /// The bucket didn't answer, or not in time: `bucket`.
    Bucket,
    /// The bucket answered but this process's key doesn't open the object:
    /// `cipher`.
    Cipher,
    /// The bucket's reader floor is above this binary: `data_version`.
    DataVersion,
    /// A configured module is down, rejects core's token, or runs another
    /// wire version: `module:<name>`.
    Module(Module),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Module {
    Tracker,
    Artifacts,
    Federation,
}

impl Module {
    fn name(self) -> &'static str {
        match self {
            Module::Tracker => "tracker",
            Module::Artifacts => "artifacts",
            Module::Federation => "federation",
        }
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Reason::Draining => f.write_str("draining"),
            Reason::Ssh => f.write_str("ssh"),
            Reason::Bucket => f.write_str("bucket"),
            Reason::Cipher => f.write_str("cipher"),
            Reason::DataVersion => f.write_str("data_version"),
            Reason::Module(module) => write!(f, "module:{}", module.name()),
        }
    }
}

/// A failed check with what the operator needs to fix it, which stays in
/// the log.
struct Failure {
    reason: Reason,
    detail: String,
}

impl Failure {
    fn new(reason: Reason, detail: impl Into<String>) -> Self {
        Failure {
            reason,
            detail: detail.into(),
        }
    }
}

/// Checks `ctx`, or reuses a verdict younger than [`CACHE_FOR`]. Answers
/// [`Reason::Draining`] from the moment the shutdown is withdrawn, without
/// touching the bucket. Logs a failure's detail when the verdict changes.
pub async fn check(ctx: &AppContext) -> Verdict {
    if ctx.shutdown.is_withdrawn() {
        return Verdict::NotReady(Reason::Draining);
    }
    let mut last = ctx.readiness.last.lock().await;
    if let Some(cached) = last.as_ref()
        && cached.at.elapsed() < CACHE_FOR
    {
        return cached.verdict;
    }
    let verdict = match run_checks(ctx).await {
        Ok(()) => Verdict::Ready,
        Err(failure) => {
            let previous = last.as_ref().map(|c| c.verdict);
            if previous == Some(Verdict::NotReady(failure.reason)) {
                debug!(reason = %failure.reason, detail = %failure.detail, "still not ready");
            } else {
                warn!(reason = %failure.reason, detail = %failure.detail, "not ready");
            }
            Verdict::NotReady(failure.reason)
        }
    };
    if verdict == Verdict::Ready && matches!(last.as_ref(), Some(c) if c.verdict != Verdict::Ready) {
        info!("ready again");
    }
    *last = Some(Cached {
        at: Instant::now(),
        verdict,
    });
    verdict
}

/// Every check, the first failure in a fixed order (ssh, storage, modules)
/// winning, so the same fault always reports the same reason.
async fn run_checks(ctx: &AppContext) -> Result<(), Failure> {
    if !ctx.readiness.ssh_listening.load(Ordering::Acquire) {
        return Err(Failure::new(Reason::Ssh, "the ssh:// listener is not accepting"));
    }
    let (storage, tracker, artifacts, federation) = tokio::join!(
        check_storage(ctx),
        check_module(
            Module::Tracker,
            ctx.tracker
                .as_ref()
                .map(|l| (&l.http, l.base_url.as_str(), l.internal_token.as_str()))
        ),
        check_module(
            Module::Artifacts,
            ctx.artifacts
                .as_ref()
                .map(|l| (&l.http, l.base_url.as_str(), l.internal_token.as_str()))
        ),
        check_module(
            Module::Federation,
            ctx.federation
                .as_ref()
                .map(|l| (&l.http, l.base_url.as_str(), l.internal_token.as_str()))
        ),
    );
    storage?;
    tracker?;
    artifacts?;
    federation
}

/// A sealed read straight from the backend (never a request cache, which
/// would hide a bucket that died after it was filled), opened with the
/// in-memory cipher, then the reader floor.
async fn check_storage(ctx: &AppContext) -> Result<(), Failure> {
    let checks = async {
        let (sealed, _etag) = ctx
            .backend
            .get(SEALED_PROBE_KEY)
            .await
            .map_err(|e| Failure::new(Reason::Bucket, format!("reading {SEALED_PROBE_KEY}: {e:#}")))?;
        // Empty is an absent object, which is the defaults: the bucket
        // answered, and there's nothing sealed to prove the key on.
        if !sealed.is_empty() {
            ctx.cipher
                .open(SEALED_PROBE_KEY, &sealed)
                .map_err(|e| Failure::new(Reason::Cipher, format!("opening {SEALED_PROBE_KEY}: {e:#}")))?;
        }
        migrations::ensure_readable(ctx.backend.as_ref(), &ctx.cipher)
            .await
            .map_err(|e| {
                let reason = match e.downcast_ref::<ReaderFloorError>() {
                    Some(_) => Reason::DataVersion,
                    None => Reason::Bucket,
                };
                Failure::new(reason, without_contents(&e))
            })?;
        Ok(())
    };
    tokio::time::timeout(CHECK_TIMEOUT, checks).await.unwrap_or_else(|_| {
        Err(Failure::new(
            Reason::Bucket,
            format!("no answer from the bucket within {CHECK_TIMEOUT:?}"),
        ))
    })
}

/// `GET /_internal/health` with core's token and wire header. Anything but
/// a 200 is not ready; a 409 is the module's token layer saying it was
/// built at another wire version.
async fn check_module(module: Module, link: Option<(&reqwest::Client, &str, &str)>) -> Result<(), Failure> {
    let Some((http, base_url, token)) = link else {
        return Ok(());
    };
    let not_ready = |detail: String| Failure::new(Reason::Module(module), detail);
    let response = http
        .get(format!("{}/_internal/health", base_url.trim_end_matches('/')))
        .signed(token)
        .timeout(CHECK_TIMEOUT)
        .send()
        .await
        .map_err(|e| {
            not_ready(format!(
                "{} at {base_url} unreachable: {}",
                module.name(),
                e.without_url()
            ))
        })?;
    match response.status() {
        reqwest::StatusCode::OK => Ok(()),
        reqwest::StatusCode::CONFLICT => Err(not_ready(format!(
            "{} at {base_url} runs another wire protocol version (409): deploy core and modules from one release",
            module.name()
        ))),
        reqwest::StatusCode::UNAUTHORIZED => Err(not_ready(format!(
            "{} at {base_url} rejected core's internal_token (401)",
            module.name()
        ))),
        status => Err(not_ready(format!(
            "{} at {base_url} answered {status} on /_internal/health",
            module.name()
        ))),
    }
}

//! Signed webhook delivery (#367): an [`Engine`] turns [`RepoEvent`]s into
//! queued deliveries and a worker sends them.
//!
//! Layout, all sealed and written with plain `put`:
//! - `repos/<uid>/webhook-deliveries/<webhook>/<delivery>`: every delivery,
//!   the newest [`KEEP_DELIVERIES`] per webhook kept.
//! - `repos/<uid>/webhook-queue/<webhook>/<delivery>`: an empty pointer per
//!   delivery still pending, so a pass reads what is owed and not history.
//! - `.conf/index/webhook-queues/<uid>`: the repos whose queue may hold
//!   something, which the recovery sweep lists after a restart.
//!
//! Every state change of a delivery is a compare-and-swap on its record.
//! Sending an attempt first claims it (CAS setting `claimed_until` to
//! [`CLAIM_LEASE`] ahead and a random claim token), so two processes over
//! one bucket (a blue/green overlap) never send the same attempt; a claim
//! abandoned by a crash or a shutdown simply expires and the attempt is due
//! again. The outcome is written only if the record still carries the
//! worker's token.
//!
//! Each process keeps, in memory, the repos it knows to have pending
//! deliveries and when they are next due: fed by its own enqueues, and by a
//! sweep of `.conf/index/webhook-queues/` every [`RECOVERY_INTERVAL`] and at
//! startup, which is how deliveries survive a restart and how one process
//! picks up what another one queued and then lost.
//!
//! Nothing is sent for a deleted repo: what it had pending stays queued,
//! with the attempts it had left, until the repo is restored or purged.
//!
//! The limits below are v1 fixed values, not configuration.

mod list;
mod payload;
mod queue;
mod record;
mod redeliver;
mod send;
mod sign;
mod worker;

pub use list::list_deliveries;
pub use payload::{MAX_PAYLOAD_BYTES, PAYLOAD_SCHEMA};
pub use record::{DeliveryFailure, DeliveryId, DeliveryStatus, DeliverySummary, InvalidDeliveryId};
pub use redeliver::{RedeliverError, redeliver};
pub use send::{CONNECT_TIMEOUT, MAX_RESPONSE_READ, REQUEST_TIMEOUT, RESOLVE_TIMEOUT};

pub(crate) use queue::{hooks_changed, purge_webhook, queues_released, unmark_repo};

use crate::app::AppContext;
use crate::events::{Consumer, RepoEvent};
use crate::storage::uid::Uid;
use crate::webhooks::Resolver;
use gitquarry_wire::time::unix_millis;
use gitquarry_wire::without_contents;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::Semaphore;

/// Attempts per delivery: the first, sent at once, and one retry after each
/// step of the backoff (10 s, 1 min, 10 min, 1 h, 6 h).
pub const MAX_ATTEMPTS: u32 = 6;
/// Deliveries being sent at once by one process.
pub const MAX_IN_FLIGHT: usize = 8;
/// Deliveries being sent at once to one destination host by one process.
pub const MAX_IN_FLIGHT_PER_HOST: usize = 2;
/// How long a claimed attempt belongs to its worker. Above the longest an
/// attempt can take ([`RESOLVE_TIMEOUT`] plus [`REQUEST_TIMEOUT`]), so a live
/// worker never loses its claim mid-send.
pub const CLAIM_LEASE: Duration = Duration::from_secs(30);
/// Failed deliveries in a row after which delivery disables the webhook.
pub const DISABLE_AFTER_FAILED_DELIVERIES: u32 = 20;
/// The `disabled_reason` delivery sets.
pub const DISABLED_REASON: &str = "too many failed deliveries";
/// Deliveries kept per webhook; older finished ones are deleted.
pub const KEEP_DELIVERIES: usize = 50;
/// How often the worker looks for due deliveries.
pub const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// How often the worker re-reads which repos have queued deliveries.
pub const RECOVERY_INTERVAL: Duration = Duration::from_secs(60);
/// How long a repo's webhook list is trusted by the event consumer; a
/// change made in this process is seen at once.
pub const HOOKS_CACHE_TTL: Duration = Duration::from_secs(30);
/// Bus events waiting to be queued; past this, events are dropped (and
/// logged) rather than ever slowing the emitter.
pub const MAX_PENDING_ENQUEUES: usize = 256;
/// Shortest time between two manual redeliveries of one webhook.
pub const REDELIVERY_INTERVAL: Duration = Duration::from_secs(10);

/// Waits before attempts 2 to [`MAX_ATTEMPTS`].
const BACKOFF: [Duration; MAX_ATTEMPTS as usize - 1] = [
    Duration::from_secs(10),
    Duration::from_secs(60),
    Duration::from_secs(600),
    Duration::from_secs(3600),
    Duration::from_secs(6 * 3600),
];

/// How long to wait after the `attempts_made`-th failed attempt before the
/// next one, before jitter (up to 10% more is added); `None` once
/// [`MAX_ATTEMPTS`] are spent.
pub fn retry_delay(attempts_made: u32) -> Option<Duration> {
    if attempts_made == 0 || attempts_made >= MAX_ATTEMPTS {
        return None;
    }
    BACKOFF.get(attempts_made as usize - 1).copied()
}

/// The engine's sense of time, for scheduling attempts; injectable so a
/// test can make a retry due without waiting for it.
pub trait Clock: Send + Sync {
    /// Milliseconds since the Unix epoch.
    fn now_ms(&self) -> u64;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        unix_millis()
    }
}

/// The delivery engine of one process: the bus consumer and the worker.
/// Cheap to clone; clones share state.
#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

struct Inner {
    ctx: Arc<AppContext>,
    resolver: Arc<dyn Resolver>,
    clock: Arc<dyn Clock>,
    /// Per repo, its active webhooks and what they subscribe to.
    hooks: RwLock<HashMap<Uid, queue::Subscriptions>>,
    /// Repos with pending deliveries, and the earliest time (ms) a pass over
    /// one can find something due. Read and written about equally, by the
    /// consumer and the worker, and never held across an await.
    due: Mutex<HashMap<Uid, u64>>,
    enqueue_slots: Arc<Semaphore>,
    in_flight: Arc<Semaphore>,
    /// One semaphore per destination host; entries nobody holds are pruned
    /// every pass.
    hosts: Mutex<HashMap<String, Arc<Semaphore>>>,
    requeues_seen: AtomicU64,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("in_flight", &(MAX_IN_FLIGHT - self.inner.in_flight.available_permits()))
            .finish_non_exhaustive()
    }
}

impl Engine {
    /// Destinations are checked against `ctx.webhooks` and resolved through
    /// `resolver` before every attempt.
    pub fn new(ctx: Arc<AppContext>, resolver: Arc<dyn Resolver>, clock: Arc<dyn Clock>) -> Self {
        Engine {
            inner: Arc::new(Inner {
                ctx,
                resolver,
                clock,
                hooks: RwLock::default(),
                due: Mutex::default(),
                enqueue_slots: Arc::new(Semaphore::new(MAX_PENDING_ENQUEUES)),
                in_flight: Arc::new(Semaphore::new(MAX_IN_FLIGHT)),
                hosts: Mutex::default(),
                requeues_seen: AtomicU64::new(queue::REQUEUES.load(Ordering::Acquire)),
            }),
        }
    }

    /// The [`crate::events::EventBus`] consumer. It never waits: each event
    /// is queued by a tracked task, at most [`MAX_PENDING_ENQUEUES`] at
    /// once, and an event past that is dropped with a warning.
    pub fn consumer(&self) -> Consumer {
        let engine = self.clone();
        Arc::new(move |event: RepoEvent| {
            if payload::kind(&event).is_none() {
                return;
            }
            let Ok(slot) = Arc::clone(&engine.inner.enqueue_slots).try_acquire_owned() else {
                tracing::warn!(target: "gitquarry::webhooks", "webhook queue backlog full, event dropped");
                return;
            };
            let task = engine.clone();
            engine.inner.ctx.shutdown.spawn(async move {
                if let Err(e) = task.enqueue(&event).await {
                    tracing::warn!(target: "gitquarry::webhooks", error = %without_contents(&e),
                        "couldn't queue webhook deliveries");
                }
                drop(slot);
            });
        })
    }

    /// Queues one delivery of `event` per active webhook of its repo that
    /// subscribes to its kind, and returns how many.
    ///
    /// # Errors
    ///
    /// A bucket error; deliveries queued before it stay queued.
    pub async fn enqueue(&self, event: &RepoEvent) -> anyhow::Result<usize> {
        queue::enqueue(&self.inner, event).await
    }

    /// Re-reads which repos have queued deliveries, so the next
    /// [`Self::poll`] looks at each of them. Returns how many repos are
    /// listed.
    ///
    /// # Errors
    ///
    /// A bucket error while listing.
    pub async fn recover(&self) -> anyhow::Result<usize> {
        queue::recover(&self.inner).await
    }

    /// One worker pass: claims and sends what is due, as far as
    /// [`MAX_IN_FLIGHT`] and [`MAX_IN_FLIGHT_PER_HOST`] allow, waits for
    /// those sends, records their outcome, and tidies the queues it found
    /// empty. Returns how many attempts it made. Claims nothing once the
    /// process is draining.
    ///
    /// # Errors
    ///
    /// Only the recovery listing's; a repo whose pass fails is logged and
    /// retried on a later pass.
    pub async fn poll(&self) -> anyhow::Result<usize> {
        worker::poll(&self.inner).await
    }

    /// The worker loop: [`Self::recover`] now and every
    /// [`RECOVERY_INTERVAL`], [`Self::poll`] every [`POLL_INTERVAL`], until
    /// the process drains. Meant for `ctx.shutdown.spawn_periodic`.
    pub async fn run(self) {
        let ctx = Arc::clone(&self.inner.ctx);
        let mut ticker = tokio::time::interval(POLL_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_recovery: Option<tokio::time::Instant> = None;
        while ctx.shutdown.next_tick(&mut ticker).await {
            if last_recovery.is_none_or(|at| at.elapsed() >= RECOVERY_INTERVAL) {
                match self.recover().await {
                    Ok(_) => last_recovery = Some(tokio::time::Instant::now()),
                    Err(e) => tracing::warn!(target: "gitquarry::webhooks", error = %without_contents(&e),
                        "webhook queue recovery sweep failed, retrying next tick"),
                }
            }
            if let Err(e) = self.poll().await {
                tracing::warn!(target: "gitquarry::webhooks", error = %without_contents(&e), "webhook delivery pass failed");
            }
        }
    }
}

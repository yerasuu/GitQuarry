use super::REDELIVERY_INTERVAL;
use super::queue::{self, REQUEUES};
use super::record::{self, Delivery, DeliveryId, DeliveryStatus, DeliverySummary};
use crate::app::AppContext;
use crate::domain::webhook::{self, WebhookError};
use crate::storage::uid::Uid;
use crate::storage::{Cas, cas_retry_backoff};
use crate::webhooks::{StoredWebhook, WebhookId};
use gitquarry_wire::time::unix_millis;
use gitquarry_wire::without_contents;
use std::fmt;
use std::sync::atomic::Ordering;
use std::time::Duration;

const CAS_ATTEMPTS: u32 = 5;

/// Why a redelivery was refused.
#[derive(Debug)]
#[non_exhaustive]
pub enum RedeliverError {
    WebhookNotFound,
    DeliveryNotFound,
    /// The delivery still has attempts coming: there is nothing to
    /// redeliver yet.
    Pending,
    /// The webhook was redelivered less than [`REDELIVERY_INTERVAL`] ago.
    RateLimited {
        retry_after: Duration,
    },
    /// Every attempt lost its compare-and-swap; nothing was queued.
    Conflict,
    Storage(anyhow::Error),
}

impl fmt::Display for RedeliverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RedeliverError::WebhookNotFound => f.write_str("no such webhook"),
            RedeliverError::DeliveryNotFound => f.write_str("no such delivery"),
            RedeliverError::Pending => f.write_str("the delivery is still pending"),
            RedeliverError::RateLimited { retry_after } => write!(
                f,
                "this webhook was redelivered moments ago; try again in {} s",
                retry_after.as_secs().max(1)
            ),
            RedeliverError::Conflict => f.write_str("the delivery kept changing concurrently; nothing was queued"),
            RedeliverError::Storage(e) => f.write_str(&without_contents(e)),
        }
    }
}

impl std::error::Error for RedeliverError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            RedeliverError::Storage(e) => Some(e.as_ref()),
            _ => None,
        }
    }
}

impl From<anyhow::Error> for RedeliverError {
    fn from(e: anyhow::Error) -> Self {
        RedeliverError::Storage(e)
    }
}

/// Queues a finished delivery again: same id, same body, a fresh budget of
/// attempts starting now, sent with `X-GitQuarry-Redelivery: true` and
/// signed at send time with the webhook's current secret. At most one per
/// webhook every [`REDELIVERY_INTERVAL`]. The caller checks that the actor
/// may manage the repo's settings, and writes the audit entry.
///
/// # Errors
///
/// [`RedeliverError::WebhookNotFound`], [`RedeliverError::DeliveryNotFound`],
/// [`RedeliverError::Pending`], [`RedeliverError::RateLimited`],
/// [`RedeliverError::Conflict`], [`RedeliverError::Storage`].
pub async fn redeliver(
    ctx: &AppContext,
    repo_uid: &Uid,
    webhook_id: &WebhookId,
    delivery_id: &DeliveryId,
) -> Result<DeliverySummary, RedeliverError> {
    let backend = ctx.backend();
    let deliveries = record::deliveries(repo_uid, webhook_id);
    // Past the read cache, which may hold it pending after another process
    // finished it: that would refuse a redelivery there is nothing against.
    let (Some(delivery), _) = deliveries
        .get::<Delivery>(ctx.latest_backend().as_ref(), &ctx.cipher, delivery_id.as_str())
        .await?
    else {
        return Err(match webhook::get(ctx, repo_uid, webhook_id).await {
            Ok(_) => RedeliverError::DeliveryNotFound,
            Err(WebhookError::NotFound) => RedeliverError::WebhookNotFound,
            Err(e) => RedeliverError::Storage(anyhow::Error::new(e)),
        });
    };
    if delivery.status == DeliveryStatus::Pending {
        return Err(RedeliverError::Pending);
    }
    let now = unix_millis();
    take_redelivery_slot(ctx, repo_uid, webhook_id, now).await?;
    for cas_attempt in 1..=CAS_ATTEMPTS {
        let (Some(mut delivery), Some(etag)) = deliveries
            .get::<Delivery>(ctx.latest_backend().as_ref(), &ctx.cipher, delivery_id.as_str())
            .await?
        else {
            return Err(RedeliverError::DeliveryNotFound);
        };
        if delivery.status == DeliveryStatus::Pending {
            return Err(RedeliverError::Pending);
        }
        delivery.status = DeliveryStatus::Pending;
        delivery.attempts = 0;
        delivery.next_attempt_at_ms = now;
        delivery.claimed_until_ms = 0;
        delivery.claim = 0;
        delivery.last_status_code = None;
        delivery.last_error = None;
        delivery.last_duration_ms = None;
        delivery.redelivery = true;
        match deliveries
            .put(
                backend.as_ref(),
                &ctx.cipher,
                delivery_id.as_str(),
                &delivery,
                Some(&etag),
            )
            .await?
        {
            Cas::Ok => {
                queue::enqueue_pointer(ctx, repo_uid, webhook_id, delivery_id).await?;
                queue::mark_repo(ctx, repo_uid).await?;
                REQUEUES.fetch_add(1, Ordering::AcqRel);
                return Ok(delivery.into());
            }
            Cas::Conflict => cas_retry_backoff(cas_attempt).await,
        }
    }
    Err(RedeliverError::Conflict)
}

/// Stamps the webhook's last redelivery, refusing one within
/// [`REDELIVERY_INTERVAL`] of the previous. Kept on the webhook record
/// rather than in memory so the limit holds across processes.
async fn take_redelivery_slot(
    ctx: &AppContext,
    repo_uid: &Uid,
    webhook_id: &WebhookId,
    now: u64,
) -> Result<(), RedeliverError> {
    let backend = ctx.backend();
    let collection = webhook::collection(repo_uid);
    let interval = REDELIVERY_INTERVAL.as_millis() as u64;
    for cas_attempt in 1..=CAS_ATTEMPTS {
        let (Some(mut stored), Some(etag)) = collection
            .get::<StoredWebhook>(backend.as_ref(), &ctx.cipher, webhook_id.as_str())
            .await?
        else {
            return Err(RedeliverError::WebhookNotFound);
        };
        let next_allowed = stored.redelivered_at_ms.saturating_add(interval);
        if now < next_allowed {
            return Err(RedeliverError::RateLimited {
                retry_after: Duration::from_millis(next_allowed - now),
            });
        }
        stored.redelivered_at_ms = now;
        match collection
            .put(backend.as_ref(), &ctx.cipher, webhook_id.as_str(), &stored, Some(&etag))
            .await?
        {
            Cas::Ok => return Ok(()),
            Cas::Conflict => cas_retry_backoff(cas_attempt).await,
        }
    }
    Err(RedeliverError::Conflict)
}

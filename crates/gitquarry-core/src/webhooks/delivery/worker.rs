use super::queue::{self, REQUEUES};
use super::record::{self, Delivery, DeliveryFailure, DeliveryId, DeliveryStatus};
use super::send::{self, Attempt, Outcome};
use super::{
    CLAIM_LEASE, DISABLE_AFTER_FAILED_DELIVERIES, DISABLED_REASON, Inner, MAX_IN_FLIGHT_PER_HOST, RECOVERY_INTERVAL,
    retry_delay,
};
use crate::app::AppContext;
use crate::domain::webhook;
use crate::storage::uid::Uid;
use crate::storage::{Cas, audit, cas_retry_backoff, settings};
use crate::webhooks::{StoredWebhook, WebhookId};
use anyhow::Context;
use gitquarry_wire::without_contents;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;

/// Compare-and-swap attempts on one record before giving up for this pass.
const CAS_ATTEMPTS: u32 = 5;

/// Who the audit log names for what delivery does on its own.
const SYSTEM_ACTOR: &str = "system";

/// How soon a repo is looked at again after a pass that couldn't finish
/// with it (a bucket error).
const RETRY_PASS_AFTER: Duration = Duration::from_secs(5);

pub(super) async fn poll(inner: &Arc<Inner>) -> anyhow::Result<usize> {
    let requeues = REQUEUES.load(Ordering::Acquire);
    if inner.requeues_seen.swap(requeues, Ordering::AcqRel) != requeues {
        queue::recover(inner).await?;
    }
    prune_hosts(inner);
    let now = inner.clock.now_ms();
    let repos: Vec<Uid> = inner
        .due
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|(_, at)| **at <= now)
        .map(|(uid, _)| uid.clone())
        .collect();
    let mut sends = JoinSet::new();
    for uid in repos {
        let next = match pass_repo(inner, &uid, now, &mut sends).await {
            Ok(Some(next)) => next,
            Ok(None) => continue,
            Err(e) => {
                tracing::warn!(target: "gitquarry::webhooks", repo = %uid, error = %without_contents(&e),
                    "webhook delivery pass over a repo failed");
                now + RETRY_PASS_AFTER.as_millis() as u64
            }
        };
        set_due(inner, &uid, next);
    }
    let mut attempted = 0;
    while let Some(joined) = sends.join_next().await {
        attempted += 1;
        if let Err(e) = joined {
            tracing::warn!(target: "gitquarry::webhooks", error = %e, "a webhook delivery task failed");
        }
    }
    Ok(attempted)
}

fn set_due(inner: &Inner, uid: &Uid, at: u64) {
    inner
        .due
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(uid.clone(), at);
}

fn prune_hosts(inner: &Inner) {
    inner
        .hosts
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|_, slots| Arc::strong_count(slots) > 1);
}

fn host_slot(inner: &Inner, host: &str) -> Option<OwnedSemaphorePermit> {
    let slots = Arc::clone(
        inner
            .hosts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(host.to_owned())
            .or_insert_with(|| Arc::new(Semaphore::new(MAX_IN_FLIGHT_PER_HOST))),
    );
    slots.try_acquire_owned().ok()
}

/// Claims and spawns what is due in one repo's queue. Returns when the repo
/// should next be looked at, or `None` once its queue was found empty and
/// tidied.
async fn pass_repo(inner: &Arc<Inner>, uid: &Uid, now: u64, sends: &mut JoinSet<()>) -> anyhow::Result<Option<u64>> {
    let ctx = &inner.ctx;
    let backend = ctx.backend();
    let names = record::queue(uid).list_names(backend.as_ref()).await?;
    if names.is_empty() {
        queue::housekeep(inner, uid).await?;
        return Ok(None);
    }
    let mut next = u64::MAX;
    let mut hooks: HashMap<String, Option<StoredWebhook>> = HashMap::new();
    for name in names {
        let Some((hook_id, id)) = record::parse_queue_name(&name) else {
            continue;
        };
        let collection = record::deliveries(uid, &hook_id);
        let mut found = collection
            .get::<Delivery>(backend.as_ref(), &ctx.cipher, id.as_str())
            .await?;
        if !matches!(&found, (Some(delivery), _) if delivery.status == DeliveryStatus::Pending) {
            // Past the read cache, which may hold it as it was before another
            // process redelivered it. One read as pending needs no such care: the
            // claim below is conditional.
            found = collection
                .get::<Delivery>(ctx.latest_backend().as_ref(), &ctx.cipher, id.as_str())
                .await?;
        }
        let (Some(mut delivery), Some(etag)) = found else {
            queue::retire_pointer(ctx, uid, &hook_id, &id).await;
            continue;
        };
        if delivery.status != DeliveryStatus::Pending {
            queue::retire_pointer(ctx, uid, &hook_id, &id).await;
            continue;
        }
        let due_at = delivery.next_attempt_at_ms.max(delivery.claimed_until_ms);
        if due_at > now {
            next = next.min(due_at);
            continue;
        }
        if ctx.shutdown.is_draining() {
            break;
        }
        let stored = match hooks.entry(hook_id.to_string()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                // Past the read cache: a webhook that another process has just
                // deleted, disabled, repointed or taken an event from must not be
                // sent to as it was.
                let (stored, _) = webhook::collection(uid)
                    .get::<StoredWebhook>(ctx.latest_backend().as_ref(), &ctx.cipher, hook_id.as_str())
                    .await?;
                entry.insert(stored)
            }
        };
        let Some(stored) = stored else {
            let key = collection.key(id.as_str())?;
            crate::storage::all_deleted(backend.delete(&key).await?)?;
            queue::retire_pointer(ctx, uid, &hook_id, &id).await;
            continue;
        };
        // A redelivery was asked for by hand, whatever the webhook subscribes to.
        let unwanted = if !stored.hook.active {
            Some(DeliveryFailure::WebhookInactive)
        } else if !delivery.redelivery && !stored.hook.events.contains(&delivery.event) {
            Some(DeliveryFailure::EventUnsubscribed)
        } else {
            None
        };
        if unwanted.is_some() {
            delivery.status = DeliveryStatus::Failed;
            delivery.last_error = unwanted;
            delivery.last_status_code = None;
            delivery.last_duration_ms = None;
            if collection
                .put(backend.as_ref(), &ctx.cipher, id.as_str(), &delivery, Some(&etag))
                .await?
                == Cas::Ok
            {
                queue::retire_pointer(ctx, uid, &hook_id, &id).await;
            } else {
                next = now;
            }
            continue;
        }
        // An URL the policy refuses still goes through `send`, which
        // refuses it without connecting; it only needs a slot key here.
        let host = ctx
            .webhooks
            .validate_url(&stored.hook.url)
            .map(|destination| destination.host().to_owned())
            .unwrap_or_default();
        let Some(host_permit) = host_slot(inner, &host) else {
            next = now;
            continue;
        };
        let Ok(permit) = Arc::clone(&inner.in_flight).try_acquire_owned() else {
            next = now;
            break;
        };
        // Last, so that as little as possible fits between the answer and the
        // send, and only for what is about to go out.
        if !is_live(ctx, uid).await? {
            tracing::debug!(target: "gitquarry::webhooks", repo = %uid,
                "webhook deliveries held: their repo is deleted");
            next = now + RECOVERY_INTERVAL.as_millis() as u64;
            break;
        }
        let token = rand::random::<u64>().max(1);
        delivery.claim = token;
        delivery.claimed_until_ms = now + CLAIM_LEASE.as_millis() as u64;
        let cas = collection
            .put(backend.as_ref(), &ctx.cipher, id.as_str(), &delivery, Some(&etag))
            .await?;
        if cas == Cas::Conflict {
            next = next.min(now + CLAIM_LEASE.as_millis() as u64);
            continue;
        }
        let task_inner = Arc::clone(inner);
        let task_uid = uid.clone();
        let stored = stored.clone();
        sends.spawn(async move {
            let _slots = (permit, host_permit);
            attempt(&task_inner, &task_uid, &stored, delivery, token).await;
        });
        next = now;
    }
    // Every pointer dropped: the next pass finds the queue empty and tidies.
    Ok(Some(if next == u64::MAX { now } else { next }))
}

/// Whether the repo's deliveries may go out. Those of a deleted one stay as
/// they are, for a restore to let through or a purge to delete. Asked by uid,
/// which no other repo ever has, and past the read cache, since another process
/// may have just deleted it.
async fn is_live(ctx: &AppContext, uid: &Uid) -> anyhow::Result<bool> {
    let found = settings::find_repo_config(ctx.latest_backend().as_ref(), uid.as_str(), &ctx.cipher)
        .await
        .context("reading whether the repo is deleted")?;
    Ok(found.is_some_and(|(config, _etag)| config.deleted_at.is_none()))
}

async fn attempt(inner: &Inner, uid: &Uid, stored: &StoredWebhook, delivery: Delivery, token: u64) {
    let (outcome, elapsed) = send::send(
        &inner.ctx.webhooks,
        inner.resolver.as_ref(),
        Attempt {
            url: &stored.hook.url,
            secret: &stored.secret,
            event: delivery.event,
            delivery_id: delivery.id.as_str(),
            body: &delivery.payload,
            redelivery: delivery.redelivery,
            timestamp: inner.clock.now_ms() / 1000,
        },
    )
    .await;
    if let Err(e) = settle(inner, uid, &delivery.webhook_id, &delivery.id, token, outcome, elapsed).await {
        tracing::warn!(target: "gitquarry::webhooks", repo = %uid, delivery = %delivery.id,
            error = %without_contents(&e), "couldn't record a webhook delivery attempt; its claim will expire");
    }
}

/// Records one attempt's outcome on the delivery it claimed, then on the
/// webhook's failure count once the delivery is over.
async fn settle(
    inner: &Inner,
    uid: &Uid,
    hook_id: &WebhookId,
    id: &DeliveryId,
    token: u64,
    outcome: Outcome,
    elapsed: Duration,
) -> anyhow::Result<()> {
    let ctx = &inner.ctx;
    let backend = ctx.backend();
    let collection = record::deliveries(uid, hook_id);
    for cas_attempt in 1..=CAS_ATTEMPTS {
        let (Some(mut delivery), Some(etag)) = collection
            .get::<Delivery>(backend.as_ref(), &ctx.cipher, id.as_str())
            .await?
        else {
            return Ok(());
        };
        if delivery.claim != token {
            tracing::warn!(target: "gitquarry::webhooks", repo = %uid, delivery = %id,
                "webhook delivery claim lost before its outcome was recorded");
            return Ok(());
        }
        let now = inner.clock.now_ms();
        delivery.attempts += 1;
        delivery.claim = 0;
        delivery.claimed_until_ms = 0;
        delivery.last_duration_ms = Some(elapsed.as_millis().try_into().unwrap_or(u64::MAX));
        match outcome {
            Outcome::Delivered { status } => {
                delivery.status = DeliveryStatus::Succeeded;
                delivery.last_status_code = Some(status);
                delivery.last_error = None;
            }
            Outcome::Retry { failure, status } => {
                delivery.last_status_code = status;
                delivery.last_error = Some(failure);
                match retry_delay(delivery.attempts) {
                    Some(delay) => delivery.next_attempt_at_ms = now + jittered(delay),
                    None => delivery.status = DeliveryStatus::Failed,
                }
            }
            Outcome::Refused(failure) => {
                delivery.status = DeliveryStatus::Failed;
                delivery.last_status_code = None;
                delivery.last_error = Some(failure);
            }
        }
        match collection
            .put(backend.as_ref(), &ctx.cipher, id.as_str(), &delivery, Some(&etag))
            .await?
        {
            Cas::Ok => {}
            Cas::Conflict => {
                cas_retry_backoff(cas_attempt).await;
                continue;
            }
        }
        tracing::debug!(target: "gitquarry::webhooks", repo = %uid, delivery = %id, attempt = delivery.attempts,
            status = ?delivery.status, http_status = delivery.last_status_code,
            failure = delivery.last_error.map(DeliveryFailure::as_str), "webhook delivery attempt recorded");
        match delivery.status {
            DeliveryStatus::Pending => {
                let mut due = inner.due.lock().unwrap_or_else(PoisonError::into_inner);
                let at = due.entry(uid.clone()).or_insert(delivery.next_attempt_at_ms);
                *at = (*at).min(delivery.next_attempt_at_ms);
            }
            DeliveryStatus::Succeeded => {
                queue::retire_pointer(ctx, uid, hook_id, id).await;
                account(inner, uid, hook_id, Verdict::Succeeded).await?;
            }
            DeliveryStatus::Failed => {
                queue::retire_pointer(ctx, uid, hook_id, id).await;
                account(inner, uid, hook_id, Verdict::Failed).await?;
            }
        }
        return Ok(());
    }
    anyhow::bail!("the delivery kept changing concurrently")
}

/// `delay` plus up to 10% more, so deliveries that failed together don't
/// all retry in the same instant.
fn jittered(delay: Duration) -> u64 {
    let ms = delay.as_millis() as u64;
    ms + rand::random::<u64>() % (ms / 10 + 1)
}

#[derive(Clone, Copy)]
enum Verdict {
    Succeeded,
    Failed,
}

/// A finished delivery's effect on its webhook: success clears the failure
/// count, failure adds one and disables the webhook at
/// [`DISABLE_AFTER_FAILED_DELIVERIES`]. A compare-and-swap that leaves
/// `updated_at` alone, so a concurrent edit is never overwritten and the
/// webhook doesn't look edited by its own deliveries.
async fn account(inner: &Inner, uid: &Uid, hook_id: &WebhookId, verdict: Verdict) -> anyhow::Result<()> {
    let ctx = &inner.ctx;
    let backend = ctx.backend();
    let collection = webhook::collection(uid);
    for cas_attempt in 1..=CAS_ATTEMPTS {
        let (Some(mut stored), Some(etag)) = collection
            .get::<StoredWebhook>(backend.as_ref(), &ctx.cipher, hook_id.as_str())
            .await?
        else {
            return Ok(());
        };
        let hook = &mut stored.hook;
        let mut disabled = false;
        match verdict {
            Verdict::Succeeded if hook.consecutive_failures == 0 => return Ok(()),
            Verdict::Succeeded => hook.consecutive_failures = 0,
            Verdict::Failed => {
                hook.consecutive_failures = hook.consecutive_failures.saturating_add(1);
                if hook.active && hook.consecutive_failures >= DISABLE_AFTER_FAILED_DELIVERIES {
                    hook.active = false;
                    hook.disabled_reason = Some(DISABLED_REASON.to_owned());
                    disabled = true;
                }
            }
        }
        match collection
            .put(backend.as_ref(), &ctx.cipher, hook_id.as_str(), &stored, Some(&etag))
            .await?
        {
            Cas::Ok => {
                if disabled {
                    queue::hooks_changed();
                    record_disabled(inner, uid, hook_id).await;
                }
                return Ok(());
            }
            Cas::Conflict => cas_retry_backoff(cas_attempt).await,
        }
    }
    anyhow::bail!("the webhook kept changing concurrently")
}

async fn record_disabled(inner: &Inner, uid: &Uid, hook_id: &WebhookId) {
    let ctx = &inner.ctx;
    let backend = ctx.backend();
    let target = match settings::get_repo_config(backend.as_ref(), uid.as_str(), &ctx.cipher).await {
        Ok((config, _)) if !config.full_name.is_empty() => config.full_name,
        _ => uid.to_string(),
    };
    tracing::warn!(target: "gitquarry::webhooks", repo = %target, webhook = %hook_id,
        "webhook disabled after too many failed deliveries");
    audit::record(
        backend.as_ref(),
        &ctx.cipher,
        SYSTEM_ACTOR,
        "webhook.disabled",
        &target,
        Some(format!("webhook {hook_id}: {DISABLED_REASON}")),
    )
    .await;
}

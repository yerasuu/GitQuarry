use super::record::{self, Delivery, DeliveryId, DeliveryStatus};
use super::{HOOKS_CACHE_TTL, Inner, KEEP_DELIVERIES, payload};
use crate::app::AppContext;
use crate::domain::webhook;
use crate::events::RepoEvent;
use crate::storage::history::forget_deleted_history;
use crate::storage::uid::Uid;
use crate::storage::{Cas, list_all_keys, settings};
use crate::webhooks::{WebhookEvent, WebhookId};
use anyhow::Context;
use gitquarry_wire::without_contents;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::PoisonError;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// Bumped by every webhook create, edit or delete in this process, so the
/// consumer's cached subscriptions are dropped at once instead of after
/// [`HOOKS_CACHE_TTL`]. Process-wide rather than per engine because the
/// domain functions that change webhooks only see an [`AppContext`]; a
/// bump from another context only costs a re-read.
static HOOKS_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Bumped by every redelivery and repo restore in this process, which tells the worker to
/// re-read the queued repos on its next pass instead of at the next
/// recovery sweep; same reason for being process-wide.
pub(super) static REQUEUES: AtomicU64 = AtomicU64::new(0);

/// Repos whose subscriptions are cached; past this the oldest goes.
const MAX_CACHED_REPOS: usize = 4096;

pub(crate) fn hooks_changed() {
    HOOKS_GENERATION.fetch_add(1, Ordering::AcqRel);
}

/// Has the worker of this process look at every queue on its next pass, for a
/// repo whose held deliveries may go out again.
pub(crate) fn queues_released() {
    REQUEUES.fetch_add(1, Ordering::AcqRel);
}

pub(super) struct Subscriptions {
    fetched: Instant,
    generation: u64,
    hooks: Vec<(WebhookId, BTreeSet<WebhookEvent>)>,
}

impl Subscriptions {
    fn is_current(&self, generation: u64) -> bool {
        self.generation == generation && self.fetched.elapsed() < HOOKS_CACHE_TTL
    }

    fn subscribed(&self, kind: WebhookEvent) -> Vec<WebhookId> {
        self.hooks
            .iter()
            .filter(|(_, events)| events.contains(&kind))
            .map(|(id, _)| id.clone())
            .collect()
    }
}

/// The active webhooks of `repo_uid` subscribed to `kind`: one listing of
/// the repo's webhooks per [`HOOKS_CACHE_TTL`], so a repo with none costs a
/// cache hit per event.
async fn subscribed(inner: &Inner, repo_uid: &Uid, kind: WebhookEvent) -> anyhow::Result<Vec<WebhookId>> {
    let generation = HOOKS_GENERATION.load(Ordering::Acquire);
    {
        let cache = inner.hooks.read().unwrap_or_else(PoisonError::into_inner);
        if let Some(cached) = cache.get(repo_uid)
            && cached.is_current(generation)
        {
            return Ok(cached.subscribed(kind));
        }
    }
    let hooks = webhook::list(&inner.ctx, repo_uid)
        .await
        .map_err(anyhow::Error::new)
        .context("listing the repo's webhooks")?;
    let entry = Subscriptions {
        fetched: Instant::now(),
        generation,
        hooks: hooks
            .into_iter()
            .filter(|hook| hook.active)
            .map(|hook| (hook.id, hook.events))
            .collect(),
    };
    let ids = entry.subscribed(kind);
    let mut cache = inner.hooks.write().unwrap_or_else(PoisonError::into_inner);
    if cache.len() >= MAX_CACHED_REPOS && !cache.contains_key(repo_uid) {
        // Not `generation`: a webhook may have changed during the listing, and
        // what others cached since is the newest there is.
        let latest = HOOKS_GENERATION.load(Ordering::Acquire);
        cache.retain(|_, cached| cached.is_current(latest));
        if cache.len() >= MAX_CACHED_REPOS {
            let oldest = cache.iter().min_by_key(|(_, cached)| cached.fetched);
            if let Some(oldest) = oldest.map(|(uid, _)| uid.clone()) {
                cache.remove(&oldest);
            }
        }
    }
    cache.insert(repo_uid.clone(), entry);
    Ok(ids)
}

pub(super) async fn enqueue(inner: &Inner, event: &RepoEvent) -> anyhow::Result<usize> {
    let Some((kind, repo_uid)) = payload::kind(event) else {
        return Ok(0);
    };
    let hooks = subscribed(inner, repo_uid, kind).await?;
    if hooks.is_empty() {
        return Ok(0);
    }
    let ctx = &inner.ctx;
    let (config, _) = settings::get_repo_config(ctx.backend().as_ref(), repo_uid.as_str(), &ctx.cipher)
        .await
        .context("reading the repo's config")?;
    let Some(body) = payload::render(event, &config.full_name) else {
        tracing::warn!(target: "gitquarry::webhooks", repo = %repo_uid, event = %kind,
            "webhook payload over its size cap, event not delivered");
        return Ok(0);
    };
    let now = inner.clock.now_ms();
    for hook in &hooks {
        create(ctx, repo_uid, hook, kind, &body, now).await?;
    }
    mark_repo(ctx, repo_uid).await?;
    inner
        .due
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(repo_uid.clone(), now);
    Ok(hooks.len())
}

async fn create(
    ctx: &AppContext,
    repo_uid: &Uid,
    webhook_id: &WebhookId,
    event: WebhookEvent,
    body: &str,
    now: u64,
) -> anyhow::Result<()> {
    let collection = record::deliveries(repo_uid, webhook_id);
    let mut delivery = Delivery {
        id: DeliveryId::generate(now),
        webhook_id: webhook_id.clone(),
        event,
        payload: body.to_owned(),
        created_at_ms: now,
        next_attempt_at_ms: now,
        ..Delivery::default()
    };
    // An id collision needs two random 74-bit tails to match within one
    // millisecond; regenerating covers it without trusting that.
    for _ in 0..3 {
        let cas = collection
            .put(
                ctx.backend().as_ref(),
                &ctx.cipher,
                delivery.id.as_str(),
                &delivery,
                None,
            )
            .await
            .context("writing a webhook delivery")?;
        match cas {
            Cas::Ok => return enqueue_pointer(ctx, repo_uid, webhook_id, &delivery.id).await,
            Cas::Conflict => delivery.id = DeliveryId::generate(now),
        }
    }
    anyhow::bail!("couldn't pick a free delivery id")
}

/// Puts the queue pointer of a pending delivery. Already there is fine.
pub(super) async fn enqueue_pointer(
    ctx: &AppContext,
    repo_uid: &Uid,
    webhook_id: &WebhookId,
    id: &DeliveryId,
) -> anyhow::Result<()> {
    let _ = record::queue(repo_uid)
        .put(
            ctx.backend().as_ref(),
            &ctx.cipher,
            &record::queue_name(webhook_id, id),
            &(),
            None,
        )
        .await
        .context("queueing a webhook delivery")?;
    Ok(())
}

/// Takes a delivery with no attempts left off the queue, unless it is
/// redelivered meanwhile: a redelivery that finds the pointer still there adds
/// none, so the record is read again, past the read cache, once the pointer is
/// gone.
pub(super) async fn retire_pointer(ctx: &AppContext, repo_uid: &Uid, webhook_id: &WebhookId, id: &DeliveryId) {
    drop_pointer(ctx, repo_uid, webhook_id, id).await;
    let latest = record::deliveries(repo_uid, webhook_id)
        .get::<Delivery>(ctx.latest_backend().as_ref(), &ctx.cipher, id.as_str())
        .await;
    match latest {
        Ok((Some(delivery), _)) if delivery.status == DeliveryStatus::Pending => {}
        Ok(_) => return,
        // Queued again just in case: a later pass drops it if it is over.
        Err(e) => {
            tracing::warn!(target: "gitquarry::webhooks", repo = %repo_uid, delivery = %id,
                error = %without_contents(&e), "couldn't tell whether a webhook delivery was asked for again");
        }
    }
    let requeued = async {
        enqueue_pointer(ctx, repo_uid, webhook_id, id).await?;
        mark_repo(ctx, repo_uid).await
    };
    if let Err(e) = requeued.await {
        tracing::error!(target: "gitquarry::webhooks", repo = %repo_uid, delivery = %id,
            error = %without_contents(&e), "a webhook delivery may be pending and couldn't be queued again");
    }
}

/// Raw deletes, never `Collection::delete`: a pointer holds nothing worth
/// archiving, and a tombstone per finished delivery would grow forever.
async fn drop_pointer(ctx: &AppContext, repo_uid: &Uid, webhook_id: &WebhookId, id: &DeliveryId) {
    let key = record::queue(repo_uid).key(&record::queue_name(webhook_id, id));
    let deleted = match key {
        Ok(key) => ctx.backend().delete(&key).await.map(|_| ()),
        Err(e) => Err(e),
    };
    if let Err(e) = deleted {
        tracing::warn!(target: "gitquarry::webhooks", repo = %repo_uid, delivery = %id, error = %without_contents(&e),
            "couldn't drop a webhook queue pointer; the next pass retries");
    }
}

/// Lists `repo_uid` for the recovery sweep. Written after the pointers it
/// covers, and [`housekeep`] re-lists the queue after removing it, so a
/// pointer written concurrently is never left without its entry.
pub(super) async fn mark_repo(ctx: &AppContext, repo_uid: &Uid) -> anyhow::Result<()> {
    let _ = record::queued_repos()
        .put(ctx.backend().as_ref(), &ctx.cipher, repo_uid.as_str(), &(), None)
        .await
        .context("listing the repo as having queued webhook deliveries")?;
    Ok(())
}

/// Removes a repo's recovery entry; what a purge calls, since the entry
/// lives outside the repo's prefix.
pub(crate) async fn unmark_repo(ctx: &AppContext, repo_uid: &Uid) -> anyhow::Result<()> {
    let key = record::queued_repos().key(repo_uid.as_str())?;
    crate::storage::all_deleted(ctx.backend().delete(&key).await?)
}

/// Deletes every delivery and queue pointer of a webhook being deleted.
pub(crate) async fn purge_webhook(ctx: &AppContext, repo_uid: &Uid, webhook_id: &WebhookId) -> anyhow::Result<()> {
    let backend = ctx.backend();
    let deliveries = record::deliveries(repo_uid, webhook_id);
    purge_prefix(backend.as_ref(), &format!("{}/", deliveries.prefix)).await?;
    let pointers = format!("{}/{webhook_id}/", record::queue(repo_uid).prefix);
    purge_prefix(backend.as_ref(), &pointers).await
}

async fn purge_prefix(backend: &dyn s3db::Backend, prefix: &str) -> anyhow::Result<()> {
    let swept = s3db::payload::delete_prefix(backend, prefix).await?;
    anyhow::ensure!(
        swept.is_complete(),
        "{} objects are still under {prefix}",
        swept.remaining
    );
    Ok(())
}

pub(super) async fn recover(inner: &Inner) -> anyhow::Result<usize> {
    let names = record::queued_repos()
        .list_names(inner.ctx.backend().as_ref())
        .await
        .context("listing repos with queued webhook deliveries")?;
    let now = inner.clock.now_ms();
    let mut due = inner.due.lock().unwrap_or_else(PoisonError::into_inner);
    let mut listed = 0;
    for name in names {
        if name.len() != 32 || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        listed += 1;
        due.entry(Uid::from(name))
            .and_modify(|at| *at = (*at).min(now))
            .or_insert(now);
    }
    Ok(listed)
}

/// What a pass does for a repo whose queue it found empty: trims the
/// deliveries, then removes the repo's recovery entry and forgets it,
/// unless a pointer showed up meanwhile.
pub(super) async fn housekeep(inner: &Inner, repo_uid: &Uid) -> anyhow::Result<()> {
    let ctx = &inner.ctx;
    trim(ctx, repo_uid).await?;
    unmark_repo(ctx, repo_uid).await?;
    let queue = record::queue(repo_uid);
    if !queue.list_names(ctx.backend().as_ref()).await?.is_empty() {
        mark_repo(ctx, repo_uid).await?;
        return Ok(());
    }
    inner
        .due
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(repo_uid);
    Ok(())
}

/// Keeps the newest [`KEEP_DELIVERIES`] finished deliveries of each
/// webhook, and none of a webhook that no longer exists. A delivery still
/// pending is never deleted here.
async fn trim(ctx: &AppContext, repo_uid: &Uid) -> anyhow::Result<()> {
    let backend = ctx.backend();
    let root = format!("{}/", record::deliveries_root(repo_uid));
    let mut by_hook: BTreeMap<String, (WebhookId, Vec<DeliveryId>)> = BTreeMap::new();
    for key in list_all_keys(backend.as_ref(), &root).await? {
        let Some((hook, file)) = key.strip_prefix(&root).and_then(|rest| rest.split_once('/')) else {
            continue;
        };
        let (Ok(hook_id), Some(Ok(id))) = (hook.parse::<WebhookId>(), file.strip_suffix(".json").map(str::parse))
        else {
            continue;
        };
        by_hook
            .entry(hook.to_owned())
            .or_insert_with(|| (hook_id, Vec::new()))
            .1
            .push(id);
    }
    if by_hook.is_empty() {
        return Ok(());
    }
    let live: HashSet<String> = webhook::list(ctx, repo_uid)
        .await
        .map_err(anyhow::Error::new)?
        .into_iter()
        .map(|hook| hook.id.to_string())
        .collect();
    let pending: HashSet<String> = record::queue(repo_uid)
        .list_names(backend.as_ref())
        .await?
        .into_iter()
        .collect();
    for (name, (hook, mut ids)) in by_hook {
        let collection = record::deliveries(repo_uid, &hook);
        let doomed = if live.contains(&name) {
            ids.sort_unstable();
            let excess = ids.len().saturating_sub(KEEP_DELIVERIES);
            ids.truncate(excess);
            ids
        } else {
            ids
        };
        let keys: Vec<String> = doomed
            .iter()
            .filter(|id| !pending.contains(&record::queue_name(&hook, id)))
            .filter_map(|id| collection.key(id.as_str()).ok())
            .collect();
        if keys.is_empty() {
            continue;
        }
        backend
            .delete_many(&keys)
            .await
            .and_then(crate::storage::all_deleted)
            .context("deleting old webhook deliveries")?;
        forget_deleted_history(backend.as_ref(), &collection).await?;
    }
    Ok(())
}

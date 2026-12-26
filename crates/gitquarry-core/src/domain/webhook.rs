//! Repo webhooks (#366): create, list, get, update, rotate the secret,
//! delete. Transport-agnostic like [`super::repo`]: the caller checks that
//! the actor may manage the repo's settings, checks CSRF and writes the
//! audit entry. One collection per repo, `repos/<uid>/webhooks`, keyed by
//! [`WebhookId`]; it travels with the repo's uid, so a rename or a move
//! needs nothing, a purge's `delete_all` takes it, and a fork never
//! gets it (`repo::INHERITED_BY_A_COPY`).
//!
//! Each record holds its secret, so it is written with plain `put` and every
//! delete and rotation ends by forgetting what s3db archived (see
//! [`crate::storage::history`]); `fsck --archived-credentials` sweeps this
//! collection too.

use crate::app::AppContext;
use crate::storage::audit::format_unix_secs;
use crate::storage::history::forget_deleted_history;
use crate::storage::uid::Uid;
use crate::storage::{Cas, REPOS_PREFIX, cas_retry_backoff};
use crate::webhooks::delivery;
use crate::webhooks::{
    DestinationError, MAX_SECRET_LEN, MAX_WEBHOOKS_PER_REPO, MIN_SECRET_LEN, Resolver, SecretError, StoredWebhook,
    Webhook, WebhookEvent, WebhookId, WebhookSecret,
};
use anyhow::Context;
use gitquarry_wire::time::unix_secs;
use gitquarry_wire::without_contents;
use s3db::Collection;
use std::collections::BTreeSet;
use std::fmt;

const MAX_ATTEMPTS: u32 = 5;

pub(crate) fn collection(repo_uid: &Uid) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{repo_uid}/webhooks")).without_history()
}

/// Where a webhook's secret comes from.
pub enum SecretChoice<'a> {
    /// Generated here and handed back once.
    Generate,
    /// Chosen by the user, who already holds it: never handed back.
    Own(&'a str),
}

impl SecretChoice<'_> {
    fn resolve(&self) -> Result<WebhookSecret, WebhookError> {
        match self {
            SecretChoice::Generate => Ok(WebhookSecret::generate()),
            SecretChoice::Own(text) => WebhookSecret::own(text).map_err(WebhookError::Secret),
        }
    }
}

pub struct NewWebhook<'a> {
    pub url: &'a str,
    pub events: BTreeSet<WebhookEvent>,
    pub secret: SecretChoice<'a>,
    pub created_by: &'a str,
}

/// What an edit may change. The secret isn't here: it only changes through
/// [`rotate_secret`], which is what keeps it out of every edit form.
pub struct WebhookChanges<'a> {
    pub url: &'a str,
    pub events: BTreeSet<WebhookEvent>,
    pub active: bool,
}

/// A webhook whose secret was just set, and that secret when it was
/// generated: the only moment it is ever available outside the stored
/// record.
#[derive(Debug)]
pub struct Issued {
    pub webhook: Webhook,
    pub generated_secret: Option<WebhookSecret>,
}

/// Why a webhook operation was refused. No variant carries the secret or
/// the URL.
#[derive(Debug)]
#[non_exhaustive]
pub enum WebhookError {
    Destination(DestinationError),
    NoEvents,
    Secret(SecretError),
    TooMany,
    NotFound,
    /// Every attempt lost its compare-and-swap; nothing was written.
    Conflict,
    /// The webhook was deleted, or its secret replaced, but the bucket kept a
    /// sealed copy s3db had archived of a deleted webhook, secret included.
    /// Whoever asked has to audit the change all the same.
    ArchivedCopyKept {
        /// As deleted, or with its new secret.
        webhook: Box<Webhook>,
        error: anyhow::Error,
    },
    Storage(anyhow::Error),
}

impl fmt::Display for WebhookError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WebhookError::Destination(e) => write!(f, "{e}"),
            WebhookError::NoEvents => f.write_str("a webhook needs at least one event"),
            WebhookError::Secret(SecretError::Length) => {
                write!(f, "a secret must be {MIN_SECRET_LEN} to {MAX_SECRET_LEN} bytes long")
            }
            WebhookError::Secret(SecretError::Characters) => {
                f.write_str("a secret may only hold printable ASCII characters, without spaces")
            }
            WebhookError::TooMany => write!(f, "a repo can have at most {MAX_WEBHOOKS_PER_REPO} webhooks"),
            WebhookError::NotFound => f.write_str("no such webhook"),
            WebhookError::Conflict => f.write_str("the webhook kept changing concurrently; nothing was saved"),
            WebhookError::ArchivedCopyKept { error, .. } => write!(
                f,
                "done, but a sealed copy of a deleted webhook's secret is still in the bucket: {}",
                without_contents(error)
            ),
            WebhookError::Storage(e) => f.write_str(&without_contents(e)),
        }
    }
}

impl std::error::Error for WebhookError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            WebhookError::Destination(e) => Some(e),
            WebhookError::ArchivedCopyKept { error: e, .. } | WebhookError::Storage(e) => Some(e.as_ref()),
            _ => None,
        }
    }
}

impl From<anyhow::Error> for WebhookError {
    fn from(e: anyhow::Error) -> Self {
        WebhookError::Storage(e)
    }
}

/// The ids of the live webhooks. Parsing filters out anything else a
/// listing of the prefix could name.
async fn live_ids(ctx: &AppContext, collection: &Collection) -> anyhow::Result<Vec<WebhookId>> {
    Ok(collection
        .list_names(ctx.backend().as_ref())
        .await?
        .iter()
        .filter_map(|name| name.parse().ok())
        .collect())
}

/// Every webhook of the repo, oldest first, without their secrets.
///
/// # Errors
///
/// [`WebhookError::Storage`].
pub async fn list(ctx: &AppContext, repo_uid: &Uid) -> Result<Vec<Webhook>, WebhookError> {
    let collection = collection(repo_uid);
    let ids = live_ids(ctx, &collection).await?;
    let mut hooks = Vec::with_capacity(ids.len());
    for id in &ids {
        if let (Some(stored), _) = collection
            .get::<StoredWebhook>(ctx.backend().as_ref(), &ctx.cipher, id.as_str())
            .await?
        {
            hooks.push(stored.hook);
        }
    }
    hooks.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.as_str().cmp(b.id.as_str()))
    });
    Ok(hooks)
}

/// One webhook, without its secret.
///
/// # Errors
///
/// [`WebhookError::NotFound`], [`WebhookError::Storage`].
pub async fn get(ctx: &AppContext, repo_uid: &Uid, id: &WebhookId) -> Result<Webhook, WebhookError> {
    match collection(repo_uid)
        .get::<StoredWebhook>(ctx.backend().as_ref(), &ctx.cipher, id.as_str())
        .await?
    {
        (Some(stored), _) => Ok(stored.hook),
        (None, _) => Err(WebhookError::NotFound),
    }
}

/// Creates an active webhook. The URL is checked against `ctx.webhooks`,
/// resolving its host through `resolver`.
///
/// # Errors
///
/// [`WebhookError::NoEvents`], [`WebhookError::Secret`],
/// [`WebhookError::Destination`], [`WebhookError::TooMany`] once the repo
/// holds [`MAX_WEBHOOKS_PER_REPO`] (two creates racing for the last slot can
/// both pass), [`WebhookError::Storage`].
pub async fn create(
    ctx: &AppContext,
    repo_uid: &Uid,
    new: NewWebhook<'_>,
    resolver: &dyn Resolver,
) -> Result<Issued, WebhookError> {
    if new.events.is_empty() {
        return Err(WebhookError::NoEvents);
    }
    let secret = new.secret.resolve()?;
    ctx.webhooks
        .check(new.url, resolver)
        .await
        .map_err(WebhookError::Destination)?;
    let collection = collection(repo_uid);
    if live_ids(ctx, &collection).await?.len() >= MAX_WEBHOOKS_PER_REPO {
        return Err(WebhookError::TooMany);
    }
    let now = format_unix_secs(unix_secs());
    let mut stored = StoredWebhook {
        hook: Webhook {
            id: WebhookId::generate(),
            url: new.url.to_string(),
            events: new.events,
            active: true,
            created_by: new.created_by.to_string(),
            created_at: now.clone(),
            updated_at: now,
            consecutive_failures: 0,
            disabled_reason: None,
        },
        secret,
        redelivered_at_ms: 0,
    };
    for _ in 0..MAX_ATTEMPTS {
        let cas = collection
            .put(
                ctx.backend().as_ref(),
                &ctx.cipher,
                stored.hook.id.as_str(),
                &stored,
                None,
            )
            .await?;
        match cas {
            Cas::Ok => {
                delivery::hooks_changed();
                let generated = matches!(new.secret, SecretChoice::Generate);
                return Ok(Issued {
                    webhook: stored.hook,
                    generated_secret: generated.then_some(stored.secret),
                });
            }
            Cas::Conflict => stored.hook.id = WebhookId::generate(),
        }
    }
    Err(WebhookError::Conflict)
}

/// Changes the URL, events and active flag. Reactivating clears the failure
/// count and the reason delivery disabled it, so it isn't disabled again by
/// the next failure.
///
/// # Errors
///
/// As [`create`], plus [`WebhookError::NotFound`] and
/// [`WebhookError::Conflict`].
pub async fn update(
    ctx: &AppContext,
    repo_uid: &Uid,
    id: &WebhookId,
    changes: WebhookChanges<'_>,
    resolver: &dyn Resolver,
) -> Result<Webhook, WebhookError> {
    if changes.events.is_empty() {
        return Err(WebhookError::NoEvents);
    }
    ctx.webhooks
        .check(changes.url, resolver)
        .await
        .map_err(WebhookError::Destination)?;
    let stored = modify(ctx, repo_uid, id, |stored| {
        let hook = &mut stored.hook;
        if changes.active && !hook.active {
            hook.consecutive_failures = 0;
            hook.disabled_reason = None;
        }
        hook.url = changes.url.to_string();
        hook.events.clone_from(&changes.events);
        hook.active = changes.active;
    })
    .await?;
    delivery::hooks_changed();
    Ok(stored.hook)
}

/// Replaces the secret, then forgets every archived copy in the collection,
/// so no older secret is left in the bucket.
///
/// # Errors
///
/// [`WebhookError::Secret`], [`WebhookError::NotFound`],
/// [`WebhookError::Conflict`] and [`WebhookError::Storage`], with the secret
/// unchanged; [`WebhookError::ArchivedCopyKept`], with it replaced. A generated
/// one is lost then, so it has to be rotated again.
pub async fn rotate_secret(
    ctx: &AppContext,
    repo_uid: &Uid,
    id: &WebhookId,
    secret: SecretChoice<'_>,
) -> Result<Issued, WebhookError> {
    let new_secret = secret.resolve()?;
    let stored = modify(ctx, repo_uid, id, |stored| stored.secret.clone_from(&new_secret)).await?;
    if let Err(error) = forget_history(ctx, &collection(repo_uid), id).await {
        return Err(WebhookError::ArchivedCopyKept {
            webhook: Box::new(stored.hook),
            error,
        });
    }
    Ok(Issued {
        webhook: stored.hook,
        generated_secret: matches!(secret, SecretChoice::Generate).then_some(stored.secret),
    })
}

/// Deletes the webhook and forgets the copy s3db archived of it, returning
/// what was deleted. Its deliveries go too, best-effort: what is left is
/// removed by the delivery worker the next time the repo's queue empties.
///
/// # Errors
///
/// [`WebhookError::NotFound`]; [`WebhookError::Storage`] when the delete
/// failed (the webhook is still there); [`WebhookError::ArchivedCopyKept`] when
/// the purge did (it is gone, its archived copy isn't yet: the next delete in
/// the repo retries it).
pub async fn delete(ctx: &AppContext, repo_uid: &Uid, id: &WebhookId) -> Result<Webhook, WebhookError> {
    let hook = get(ctx, repo_uid, id).await?;
    let collection = collection(repo_uid);
    collection
        .delete(ctx.backend().as_ref(), &ctx.cipher, id.as_str())
        .await
        .context("couldn't delete the webhook, it is still configured")?;
    delivery::hooks_changed();
    if let Err(e) = delivery::purge_webhook(ctx, repo_uid, id).await {
        tracing::warn!(target: "gitquarry::webhooks", webhook = %id, error = %without_contents(&e),
            "couldn't delete a deleted webhook's deliveries; the delivery worker will");
    }
    match forget_history(ctx, &collection, id).await {
        Ok(()) => Ok(hook),
        Err(error) => Err(WebhookError::ArchivedCopyKept {
            webhook: Box::new(hook),
            error,
        }),
    }
}

/// Plain `put` archives nothing, so a rotation leaves no older secret by
/// itself. What this forgets is what a `delete` archived: the copies of
/// every deleted webhook, and any under `id` itself, which a webhook
/// recreated under a deleted id would otherwise keep while live.
async fn forget_history(ctx: &AppContext, collection: &Collection, id: &WebhookId) -> anyhow::Result<()> {
    let backend = ctx.backend();
    for version in collection.list_versions(backend.as_ref(), id.as_str()).await? {
        collection
            .forget_history_version(backend.as_ref(), id.as_str(), &version)
            .await?;
    }
    forget_deleted_history(backend.as_ref(), collection).await
}

/// One read-modify-write of a webhook, retried on a lost compare-and-swap.
async fn modify(
    ctx: &AppContext,
    repo_uid: &Uid,
    id: &WebhookId,
    mut change: impl FnMut(&mut StoredWebhook),
) -> Result<StoredWebhook, WebhookError> {
    let collection = collection(repo_uid);
    for attempt in 1..=MAX_ATTEMPTS {
        let (Some(mut stored), Some(etag)) = collection
            .get::<StoredWebhook>(ctx.backend().as_ref(), &ctx.cipher, id.as_str())
            .await?
        else {
            return Err(WebhookError::NotFound);
        };
        change(&mut stored);
        stored.hook.updated_at = format_unix_secs(unix_secs());
        let cas = collection
            .put(ctx.backend().as_ref(), &ctx.cipher, id.as_str(), &stored, Some(&etag))
            .await?;
        match cas {
            Cas::Ok => return Ok(stored),
            Cas::Conflict => cas_retry_backoff(attempt).await,
        }
    }
    Err(WebhookError::Conflict)
}

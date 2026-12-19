use super::KEEP_DELIVERIES;
use super::record::{self, Delivery, DeliveryId, DeliverySummary};
use crate::app::AppContext;
use crate::domain::webhook::{self, WebhookError};
use crate::storage::uid::Uid;
use crate::webhooks::WebhookId;

/// The webhook's newest deliveries, newest first, at most `limit` and never
/// more than [`KEEP_DELIVERIES`], without their bodies.
///
/// # Errors
///
/// [`WebhookError::NotFound`], [`WebhookError::Storage`].
pub async fn list_deliveries(
    ctx: &AppContext,
    repo_uid: &Uid,
    webhook_id: &WebhookId,
    limit: usize,
) -> Result<Vec<DeliverySummary>, WebhookError> {
    webhook::get(ctx, repo_uid, webhook_id).await?;
    let backend = ctx.backend();
    let collection = record::deliveries(repo_uid, webhook_id);
    let names = collection.list_names(backend.as_ref()).await?;
    let limit = limit.min(KEEP_DELIVERIES);
    let mut summaries = Vec::with_capacity(limit.min(names.len()));
    for name in names.iter().rev().filter(|name| name.parse::<DeliveryId>().is_ok()) {
        if summaries.len() == limit {
            break;
        }
        if let (Some(delivery), _) = collection.get::<Delivery>(backend.as_ref(), &ctx.cipher, name).await? {
            summaries.push(delivery.into());
        }
    }
    Ok(summaries)
}

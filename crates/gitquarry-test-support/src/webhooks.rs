//! A repo's webhooks without DNS or anything to deliver to.

use gitquarry_core::app::AppContext;
use gitquarry_core::domain::webhook::{self, NewWebhook, SecretChoice};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::webhooks::{Resolver, Webhook, WebhookEvent};
use std::net::IpAddr;

/// The secret of every webhook [`webhook_to`] makes.
pub const WEBHOOK_SECRET: &str = "a-secret-no-answer-has-0123456789";

/// Answers every name with one public address.
struct Public;

#[async_trait::async_trait]
impl Resolver for Public {
    async fn lookup(&self, _host: &str) -> std::io::Result<Vec<IpAddr>> {
        Ok(vec![IpAddr::from([93, 184, 216, 34])])
    }
}

/// A new webhook of `repo`'s, made by `alice`, that tells `url` of `events`.
pub async fn webhook_to(ctx: &AppContext, repo: &Uid, url: &str, events: &[WebhookEvent]) -> Webhook {
    let new = NewWebhook {
        url,
        events: events.iter().copied().collect(),
        secret: SecretChoice::Own(WEBHOOK_SECRET),
        created_by: "alice",
    };
    webhook::create(ctx, repo, new, &Public).await.unwrap().webhook
}

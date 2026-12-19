//! Repo webhooks, delivered from core (decision #361). Destinations are
//! `https://` only, never carry credentials, and never reach loopback,
//! private, link-local or cloud-metadata addresses unless the operator's
//! `[webhooks]` allow lists say so; see [`DestinationPolicy`]. The stored
//! webhooks and their operations are [`crate::domain::webhook`].

pub mod delivery;
mod entity;
mod guard;

pub(crate) use entity::StoredWebhook;
pub use entity::{
    InvalidWebhookId, MAX_SECRET_LEN, MAX_WEBHOOKS_PER_REPO, MIN_SECRET_LEN, SecretError, Webhook, WebhookEvent,
    WebhookId, WebhookSecret,
};
pub use gitquarry_wire::address::AddressClass;
pub use guard::{
    CheckedDestination, DestinationError, DestinationPolicy, MAX_URL_LEN, ParsedDestination, Resolver, SystemResolver,
};

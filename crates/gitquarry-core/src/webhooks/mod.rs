//! Repo webhooks, delivered from core (decision #361). Destinations are
//! `https://` only, never carry credentials, and never reach loopback,
//! private, link-local or cloud-metadata addresses unless the operator's
//! `[webhooks]` allow lists say so; see [`DestinationPolicy`].

mod address;
mod guard;

pub use address::AddressClass;
pub use guard::{DestinationError, DestinationPolicy, MAX_URL_LEN, ParsedDestination, Resolver, SystemResolver};

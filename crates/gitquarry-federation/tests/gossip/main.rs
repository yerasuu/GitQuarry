//! Peer discovery by gossip.

#[path = "../common/frozen_clock.rs"]
mod frozen_clock;
mod gossip;
mod gossip_bounds;
mod gossip_corroboration_bounds;
mod gossip_drain;
mod gossip_expiry;
mod gossip_ingest;
mod gossip_integration;
mod gossip_names;
mod gossip_sybil;

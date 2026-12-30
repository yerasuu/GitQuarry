//! Library root for the `gitquarry` binary. Every module lives here, `pub`,
//! so a separate presentation-layer crate (`gitquarry-webui`, wired back in
//! from `main.rs`) can depend on this crate instead of reaching into private
//! internals — a real compile-time boundary, not a cosmetic file move.
//!
//! `main.rs` is just the CLI dispatch shim; see its own doc comment for the
//! full command list.

pub mod api;
pub mod app;
pub mod artifacts_api;
pub mod auth;
pub mod backup;
pub mod client_url;
pub mod config;
pub mod copy_slots;
pub mod crypto;
pub mod domain;
pub mod events;
pub mod finish_writes;
pub mod git;
pub mod home_page;
pub mod internal_api;
pub mod lease;
pub mod maintenance;
pub mod migrations;
pub mod mirror;
pub mod names_in_creation;
pub mod owner_quota;
pub mod peer_guard;
pub mod readiness;
pub mod repo_quota;
pub mod shutdown;
pub mod storage;
pub mod tracker_api;
pub mod tracker_client;
pub mod unwritten;
pub mod validate;
pub mod webhooks;

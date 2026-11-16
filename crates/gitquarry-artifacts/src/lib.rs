//! Package registry (npm/raw) + CI build-artifact storage, one
//! content-addressed blob service, split into its own process — see
//! `docs/artifacts-concept.md`. Talks to `gitquarry-core` only over
//! loopback HTTP ([`core_client`]), same posture `gitquarry-federation`/
//! `gitquarry-ci` already establish. Serves raw and npm packages
//! ([`web`]) over the storage/domain foundation; no ci↔artifacts handoff
//! leg yet (needs `gitquarry-ci`'s own later phase first).
//!
//! Both a lib and a bin target (this file plus `main.rs`), same reasoning
//! `gitquarry-federation`'s own split gives.

pub mod config;
pub mod core_client;
pub mod domain;
pub mod error;
pub mod state;
pub mod storage;
mod validate;
pub mod web;

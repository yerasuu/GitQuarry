//! Thin lib target over the same modules `main.rs` runs, so `tests/*.rs`
//! integration tests can link against this crate — a plain binary target
//! has no rlib to link against.

pub mod config_check;
pub mod federation_command;
pub mod healthcheck;
mod instance_lock;
mod local_dirs;
pub mod mirror_command;
pub mod mirror_sync;
pub mod publish_mirror_command;
pub mod release_compat;
pub mod rotate;
pub mod serve;
pub mod setup;
mod shutdown;
pub mod unsaved_refs;
mod write_check;

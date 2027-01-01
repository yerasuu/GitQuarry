//! Human-run operator maintenance commands (`gitquarry <command> ...`),
//! as opposed to the unified server (`gitquarry_server::serve`) or the
//! internal `pre-receive-hook` entry point git itself invokes.

pub mod admin;
pub mod args;
pub mod backfill_repo_index;
pub mod backup;
pub mod fsck;
pub mod init;
pub mod migrate;
pub mod operator;
mod public_key;
pub mod record_deploy;
pub mod recreate_repo_config;
pub mod repack;
pub mod repo;
pub mod repos;
pub mod restore;
pub mod secret_input;
pub mod secret_output;
pub mod settings;
pub mod token;
pub mod user;
mod vouch;
pub mod webhook;

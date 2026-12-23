//! Human-run operator maintenance commands (`gitquarry <command> ...`),
//! as opposed to the unified server (`gitquarry_server::serve`) or the
//! internal `pre-receive-hook` entry point git itself invokes.

pub mod backfill_repo_index;
pub mod backup;
pub mod fsck;
pub mod migrate;
pub mod operator;
pub mod record_deploy;
pub mod recreate_repo_config;
pub mod repack;
pub mod repos;
pub mod restore;

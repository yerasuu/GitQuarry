//! Product-facing functionality that needs `gitquarry-core`'s kernel
//! (`AppContext`/storage/git) but that the kernel itself never needs back —
//! the layer between `gitquarry-core` and its consumers (`gitquarry-webui`,
//! `gitquarry-server`), same position `gitquarry-webui` itself occupies
//! relative to `gitquarry-server`.
//!
//! [`commands`]: human-run operator maintenance (`gitquarry <command> ...`)
//! — `fsck`/`repack`/`backfill-repo-index`/`recreate-repo-config`. Only `gitquarry-server`'s CLI
//! dispatcher calls these.

pub mod commands;

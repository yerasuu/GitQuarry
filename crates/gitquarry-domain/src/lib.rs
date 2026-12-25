//! Product-facing functionality that needs `gitquarry-core`'s kernel
//! (`AppContext`/storage/git) but that the kernel itself never needs back —
//! the layer between `gitquarry-core` and its consumers (`gitquarry-webui`,
//! `gitquarry-server`), same position `gitquarry-webui` itself occupies
//! relative to `gitquarry-server`.
//!
//! [`commands`]: human-run operator commands (`gitquarry <command> ...`), from
//! maintenance such as `fsck` and `repack` to administration of repos, users,
//! settings and tokens. `gitquarry-server`'s CLI dispatcher runs them.

pub mod commands;

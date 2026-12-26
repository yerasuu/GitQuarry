//! `gitquarry-tracker.toml`, a separate file from core's `gitquarry.toml`. Its
//! schema and rules are in `gitquarry-config`, which `gitquarry config check`
//! reads too.

pub use gitquarry_config::tracker::Config;

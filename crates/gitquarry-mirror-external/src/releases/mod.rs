//! The release phase (`docs/external-mirror-concept.md` §9, plan M6 of
//! #510): release metadata (title, notes, draft, prerelease) synced both
//! ways between a repo and a mirror with `sync_releases` on, three-way
//! against the mirror's [`crate::release_link`] records. Assets are not
//! synced here, and a release deleted on one side is reported, never
//! deleted on the other.
//!
//! Runs after the ref phase so a release is only ever created for a tag
//! already in sync on both sides, and only under a trigger that
//! [`crate::engine::SyncTrigger::may_change_history_or_delete`]: the release
//! API is far too slow for the pre-serve bound.

mod plan;

pub use plan::{ReleasePlan, ReleaseSide, ReleaseSkip, plan_release};

//! Deletion safety for external mirrors (#259, `docs/external-mirror-concept.md`
//! §7): the planner with its circuit breakers, the `Confirm` queue, a
//! read-only preview of both, and the sync's phase that applies them (#258).
//!
//! The sync plans with [`plan_deletions`], queues a `Confirm` plan with
//! [`record_pending`], and applies only what the plan's decision or an
//! approved entry at the same sha allows, recording each applied deletion
//! first ([`PendingStatus::Applied`]). [`restore_deleted_ref`] recreates a
//! ref from that record (#286).

mod apply;
pub mod command;
mod pending;
mod plan;
mod preview;
mod release_trash_command;
mod restore;

pub(crate) use apply::run_deletions;
pub(crate) use pending::purge_expired_applied;
pub use pending::{
    AUDIT_DELETION_APPLIED, AUDIT_DELETION_APPROVED, AUDIT_DELETION_BLOCKED, AUDIT_DELETION_CANCELLED,
    AUDIT_DELETION_PENDING, DecisionRefused, PendingDeletion, PendingRef, PendingStatus, QueueUpdate, RestorePoint,
    approve, cancel, list_pending, record_pending, restore_points,
};
pub(crate) use plan::in_scope;
pub use plan::{
    DeletionBlock, DeletionCandidate, DeletionClass, DeletionDecision, DeletionPlan, DeletionSide, ProtectedRefs,
    plan_deletions,
};
pub use preview::{DeletionPreview, preview_deletions};
pub use restore::{
    AUDIT_DELETION_RESTORED, RestorePlan, RestoreRefused, RestoreRequest, preview_restore, restorable,
    restore_deleted_ref,
};

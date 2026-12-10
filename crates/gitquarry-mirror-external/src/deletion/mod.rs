//! Deletion safety for external mirrors (#259, `docs/external-mirror-concept.md`
//! §7): the planner with its circuit breakers, and the `Confirm` queue.
//!
//! Inert on its own: the sync doesn't call into this module yet. Propagating
//! a deletion (#258) plans with [`plan_deletions`], queues a `Confirm` plan
//! with [`record_pending`], and applies only what the plan's decision or an
//! approved entry at the same sha allows.

mod pending;
mod plan;

pub use pending::{
    AUDIT_DELETION_APPROVED, AUDIT_DELETION_CANCELLED, AUDIT_DELETION_PENDING, DecisionRefused, PendingDeletion,
    PendingRef, PendingStatus, QueueUpdate, approve, cancel, list_pending, record_pending,
};
pub use plan::{
    DeletionBlock, DeletionCandidate, DeletionClass, DeletionDecision, DeletionPlan, DeletionSide, ProtectedRefs,
    plan_deletions,
};

//! Deletion safety for external mirrors (#259, `docs/external-mirror-concept.md`
//! §7): the planner with its circuit breakers.
//!
//! Inert on its own: the sync doesn't call into this module yet. Propagating
//! a deletion (#258) plans with [`plan_deletions`] and applies only what its
//! decision allows.

mod plan;

pub use plan::{
    DeletionBlock, DeletionCandidate, DeletionClass, DeletionDecision, DeletionPlan, DeletionSide, ProtectedRefs,
    plan_deletions,
};

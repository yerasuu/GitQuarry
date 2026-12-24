//! How a pass words what it left undone: skips, conflicts, failures.

use super::super::delete;
use super::super::{ReleaseSide, ReleaseSkip};
use crate::access::{self, ExternalMirror};
use gitquarry_forge_clients::ForgeError;

/// the chain.
pub(in crate::releases) fn rate_limited(e: &anyhow::Error) -> Option<String> {
    e.chain()
        .filter_map(|cause| cause.downcast_ref::<ForgeError>())
        .find(|fe| matches!(fe, ForgeError::RateLimited { .. }))
        .map(|fe| format!("release sync postponed: {fe}"))
}

/// `e`'s chain without the mirror's token, capped for a stored status.
pub(in crate::releases) fn redact(mirror: &ExternalMirror, e: &anyhow::Error) -> String {
    access::cap_error(&crate::git_remote::redact_secrets(
        &format!("{e:#}"),
        &[mirror.token.expose()],
    ))
}

pub(in crate::releases) fn skip_text(skip: ReleaseSkip) -> &'static str {
    match skip {
        ReleaseSkip::TagNotSynced => "tag not synced on both sides",
        ReleaseSkip::Direction(ReleaseSide::Remote) => "the mirror's direction does not push",
        ReleaseSkip::Direction(ReleaseSide::Local) => "the mirror's direction does not pull",
        ReleaseSkip::DeletedOn(ReleaseSide::Remote) => "deleted on the forge; this mirror does not delete it here",
        ReleaseSkip::DeletedOn(ReleaseSide::Local) => "deleted here; this mirror does not delete it on the forge",
        ReleaseSkip::DeletionNeedsConfirm => {
            "deleted on one side; the deletion waits for approval in the mirror's queue"
        }
        ReleaseSkip::DeletionCancelled => "deleted on one side; a user discarded the deletion in the mirror's queue",
        ReleaseSkip::DeletionBlocked => delete::BLOCKED_TEXT,
        ReleaseSkip::HiddenDraft => {
            "missing from the forge's listing but last seen there as a draft (or not known not to be one); \
             a token without push access does not see drafts, so it is not deleted here"
        }
        ReleaseSkip::Immutable => delete::IMMUTABLE_TEXT,
        ReleaseSkip::TooLarge => "the forge's title or notes are over the size limit; not imported",
        ReleaseSkip::Unrepresentable => "the release is a draft or prerelease, which this forge's releases cannot hold",
    }
}

pub(in crate::releases) const CONFLICT_TEXT: &str = "changed on both sides since the last sync";

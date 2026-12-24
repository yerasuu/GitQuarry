//! The reason behind a stored `ReleaseSyncState::Skipped`. The mirror record
//! keeps it as English text, which a page can't translate; these read it back.

use super::{AssetSkip, ReleaseSide, ReleaseSkip, assets, delete, pass};

/// Why a pass left a release as it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseReason {
    Skip(ReleaseSkip),
    /// Changed on both sides.
    Conflict,
    /// Deleted on one side and changed on the other.
    DeleteConflict,
}

/// [`ReleaseReason`] for one asset of a release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssetReason {
    Skip(AssetSkip),
    Conflict,
    DeleteConflict,
}

const RELEASE_SKIPS: [ReleaseSkip; 12] = [
    ReleaseSkip::TagNotSynced,
    ReleaseSkip::Direction(ReleaseSide::Local),
    ReleaseSkip::Direction(ReleaseSide::Remote),
    ReleaseSkip::DeletedOn(ReleaseSide::Local),
    ReleaseSkip::DeletedOn(ReleaseSide::Remote),
    ReleaseSkip::DeletionNeedsConfirm,
    ReleaseSkip::DeletionCancelled,
    ReleaseSkip::DeletionBlocked,
    ReleaseSkip::HiddenDraft,
    ReleaseSkip::Immutable,
    ReleaseSkip::TooLarge,
    ReleaseSkip::Unrepresentable,
];

const ASSET_SKIPS: [AssetSkip; 16] = [
    AssetSkip::TooLarge,
    AssetSkip::TooMany,
    AssetSkip::InvalidName,
    AssetSkip::OverQuota,
    AssetSkip::Deferred,
    AssetSkip::Direction(ReleaseSide::Local),
    AssetSkip::Direction(ReleaseSide::Remote),
    AssetSkip::DeletedOn(ReleaseSide::Local),
    AssetSkip::DeletedOn(ReleaseSide::Remote),
    AssetSkip::DeletionNeedsConfirm,
    AssetSkip::DeletionCancelled,
    AssetSkip::DeletionBlocked,
    AssetSkip::Immutable,
    AssetSkip::Signature,
    AssetSkip::NameTaken,
    AssetSkip::NoBinaryAssets,
];

impl ReleaseReason {
    /// `None` for a text no pass of this version writes, such as one an
    /// earlier version stored: show that one as it is.
    pub fn of(text: &str) -> Option<Self> {
        match text {
            pass::CONFLICT_TEXT => Some(Self::Conflict),
            delete::DELETE_CONFLICT_TEXT => Some(Self::DeleteConflict),
            _ => RELEASE_SKIPS
                .into_iter()
                .find(|skip| pass::skip_text(*skip) == text)
                .map(Self::Skip),
        }
    }
}

impl AssetReason {
    /// As [`ReleaseReason::of`], for `ExternalMirror::release_asset_status`.
    pub fn of(text: &str) -> Option<Self> {
        match text {
            assets::CONFLICT_TEXT => Some(Self::Conflict),
            assets::DELETE_CONFLICT_TEXT => Some(Self::DeleteConflict),
            _ => ASSET_SKIPS
                .into_iter()
                .find(|skip| assets::skip_text(*skip) == text)
                .map(Self::Skip),
        }
    }
}

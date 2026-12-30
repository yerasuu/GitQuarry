//! What a sync left undone on purpose, stored beside
//! [`crate::access::ExternalMirror::last_error`] so a reader can tell it from
//! a failure and word it in their language.

use crate::deletion::DeletionSide;
use serde::{Deserialize, Serialize};

/// Most names one notice stores: the mirror's record is rewritten on every
/// sweep, and a forge can make a list thousands of refs long.
const MAX_LISTED: usize = 20;

/// Most bytes of names in a [`SyncNotice::RefsUnrecorded`]: it is stored in a
/// record with no more than `ref_state`'s reserve left, and a forge can make a
/// single ref name thousands of bytes long.
const MAX_UNRECORDED_BYTES: usize = 5 * 1024;

/// The first names of a list and how many more there were.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listed<T> {
    pub items: Vec<T>,
    pub more: usize,
}

impl<T> FromIterator<T> for Listed<T> {
    fn from_iter<I: IntoIterator<Item = T>>(all: I) -> Self {
        let mut all = all.into_iter();
        let items = all.by_ref().take(MAX_LISTED).collect();
        Listed {
            items,
            more: all.count(),
        }
    }
}

/// A ref whose deletion a circuit breaker held back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldRef {
    pub side: DeletionSide,
    pub ref_name: String,
}

/// A kind a later binary adds reads as [`Self::Unknown`], never as a failure
/// to read the mirror.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SyncNotice {
    Diverged {
        refs: Listed<String>,
    },
    ResolutionsCapped {
        refs: Listed<String>,
    },
    DeletionsCapped {
        cap: u32,
        refs: Listed<HeldRef>,
    },
    DeletionsRemoteEmpty {
        refs: Listed<HeldRef>,
    },
    /// The mirror's record is full, so what was last synced of these refs
    /// isn't in it.
    RefsUnrecorded {
        refs: Listed<String>,
    },
    ReleaseDeletionsFirstRun {
        releases: Listed<String>,
    },
    ReleaseDeletionsVanished {
        vanished: usize,
        linked: usize,
        releases: Listed<String>,
    },
    ReleaseDeletionsCapped {
        left: u32,
        releases: Listed<String>,
    },
    ReleaseQueueFull {
        not_queued: usize,
    },
    ReleaseConflicts {
        releases: Listed<String>,
    },
    AssetConflicts {
        assets: Listed<String>,
    },
    /// The forge's rate limit ends at this unix time.
    RateLimited {
        until: u64,
    },
    /// The repo is archived: the mirror waits, refs, releases and merge requests.
    Archived,
    /// The repo is deleted: the mirror waits for its restore.
    Deleted,
    /// Somebody changed or disabled the mirror while it was syncing.
    MirrorChanged,
    #[serde(other)]
    Unknown,
}

impl SyncNotice {
    /// The code the CLI prints.
    pub fn kind(&self) -> &'static str {
        match self {
            SyncNotice::Diverged { .. } => "diverged",
            SyncNotice::ResolutionsCapped { .. } => "resolutions_capped",
            SyncNotice::DeletionsCapped { .. } => "deletions_capped",
            SyncNotice::DeletionsRemoteEmpty { .. } => "deletions_remote_empty",
            SyncNotice::RefsUnrecorded { .. } => "refs_unrecorded",
            SyncNotice::ReleaseDeletionsFirstRun { .. } => "release_deletions_first_run",
            SyncNotice::ReleaseDeletionsVanished { .. } => "release_deletions_vanished",
            SyncNotice::ReleaseDeletionsCapped { .. } => "release_deletions_capped",
            SyncNotice::ReleaseQueueFull { .. } => "release_queue_full",
            SyncNotice::ReleaseConflicts { .. } => "release_conflicts",
            SyncNotice::AssetConflicts { .. } => "asset_conflicts",
            SyncNotice::RateLimited { .. } => "rate_limited",
            SyncNotice::Archived => "archived",
            SyncNotice::Deleted => "deleted",
            SyncNotice::MirrorChanged => "mirror_changed",
            SyncNotice::Unknown => "unknown",
        }
    }

    pub(crate) fn refs_unrecorded(refs: &[String]) -> Self {
        let mut room = MAX_UNRECORDED_BYTES;
        let items: Vec<String> = refs
            .iter()
            .take(MAX_LISTED)
            .take_while(|name| {
                let fits = name.len() <= room;
                room = room.saturating_sub(name.len());
                fits
            })
            .cloned()
            .collect();
        let more = refs.len() - items.len();
        SyncNotice::RefsUnrecorded {
            refs: Listed { items, more },
        }
    }

    pub(crate) fn rate_limited(until: std::time::SystemTime) -> Self {
        let until = until.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        SyncNotice::RateLimited { until }
    }
}

//! What a pass reads before it plans: both sides of a tag and the checks
//! on them that hold back deletions.

use super::super::assets;
use crate::access::{ExternalMirror, RefSyncStatus};
use crate::release_link::ExternalReleaseLink;
use anyhow::Result;
use gitquarry_core::storage::remote::ReleaseMeta;
use gitquarry_forge_clients::{RemoteAsset, RemoteRelease};
use std::collections::BTreeMap;

pub(super) struct Local {
    pub(super) meta: ReleaseMeta,
    pub(super) etag: String,
}

/// The forge's side of one tag. After a 304 the list is the one the links
/// were written from, so a linked release is what its link remembers.
pub(super) enum Remote<'a> {
    Listed(&'a RemoteRelease),
    Unchanged(&'a ExternalReleaseLink),
}

impl Remote<'_> {
    pub(super) fn digest(&self) -> String {
        match self {
            Remote::Listed(r) => r.fields.digest(),
            Remote::Unchanged(link) => link.remote_digest.clone(),
        }
    }

    pub(super) fn draft(&self) -> Option<bool> {
        match self {
            Remote::Listed(r) => Some(r.fields.draft),
            Remote::Unchanged(link) => link.remote_draft,
        }
    }

    /// The forge's assets of this release: listed, or after a 304 what the
    /// link's entries recorded.
    pub(super) fn assets(&self) -> Vec<RemoteAsset> {
        match self {
            Remote::Listed(r) => r.assets.clone(),
            Remote::Unchanged(link) => assets::remembered_assets(&link.assets),
        }
    }

    pub(super) fn id(&self) -> Result<u64> {
        match self {
            Remote::Listed(r) => Ok(r.id),
            Remote::Unchanged(link) => link
                .remote_id
                .parse()
                .map_err(|_| anyhow::anyhow!("release link holds no forge id ({:?})", link.remote_id)),
        }
    }
}

pub(super) fn synced(link: &ExternalReleaseLink) -> bool {
    !link.local_digest.is_empty() && !link.remote_digest.is_empty()
}

/// The fewest linked releases whose vanishing from one listing, when it is
/// also more than half of them, holds back every release deletion.
const MASS_VANISH_MIN: usize = 3;

/// Why a fresh listing can't be trusted to delete from: most of the
/// releases the mirror linked, and still held here, are missing from it at
/// once. A token that lost push access (GitHub then hides drafts) or a
/// forge answering an empty list looks like this, and every sweep would
/// otherwise trash up to the cap here until nothing linked is left.
pub(super) fn mass_vanish(
    links: &BTreeMap<String, ExternalReleaseLink>,
    locals: &BTreeMap<String, Local>,
    remotes: &BTreeMap<&str, Remote<'_>>,
) -> Option<String> {
    let linked = links.values().filter(|l| synced(l)).count();
    let vanished = links
        .values()
        .filter(|l| synced(l) && locals.contains_key(&l.tag) && !remotes.contains_key(l.tag.as_str()))
        .count();
    (vanished >= MASS_VANISH_MIN && vanished * 2 > linked).then(|| {
        format!(
            "release deletions blocked: {vanished} of the {linked} releases this mirror linked are missing from \
             the forge's listing at once, which a token that lost access or a forge answering an empty list \
             also looks like; nothing was deleted. Check the mirror's token, or delete them by hand if they are \
             really gone."
        )
    })
}

/// Whether the forge's copy of a linked release may be a draft, for a tag
/// whose local release still digests as the link recorded (otherwise the
/// deletion is a conflict and this goes unread). A link from before
/// `remote_draft` was recorded knows it only when both sides digested the
/// same, draft flag included. Unknown counts as a draft: taking a hidden
/// draft for a deleted release would trash the local one, while the other
/// mistake only leaves a release to delete by hand.
pub(super) fn remote_maybe_draft(link: &ExternalReleaseLink, local: Option<&Local>) -> bool {
    match (link.remote_draft, local) {
        (Some(draft), _) => draft,
        (None, Some(local)) if link.local_digest == link.remote_digest => local.meta.is_draft,
        (None, _) => true,
    }
}

/// The tag itself has to be in sync on both sides: the ref phase recorded
/// it in `last_synced` and nothing has made it diverge or fail since.
pub(super) fn tag_synced(mirror: &ExternalMirror, tag: &str) -> bool {
    let name = format!("refs/tags/{tag}");
    mirror.last_synced.contains_key(&name) && mirror.ref_status.get(&name) == Some(&RefSyncStatus::InSync)
}

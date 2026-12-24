//! The three-way decision for one asset name of a release present on both
//! sides, with no I/O: the local asset, the forge's, and the link's entry.

use super::super::ReleaseSide;
use crate::access::SyncDirection;
use crate::release_link::ExternalReleaseAsset;

/// Why an asset is left as it is without being a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssetSkip {
    /// Over the 2 GiB a forge or this server takes per asset; never retried.
    TooLarge,
    /// The forge's release already holds the most assets GitHub allows.
    TooMany,
    /// The name would not survive as a file name on one side.
    InvalidName,
    /// Importing it would take the repo's owner over their storage quota.
    OverQuota,
    /// This pass's transfer budget ran out; the next pass takes it up.
    Deferred,
    /// The mirror's direction may not write the side that would change.
    Direction(ReleaseSide),
    /// Linked and now missing on this side, and the mirror's deletions are
    /// off or the tag is outside its patterns.
    DeletedOn(ReleaseSide),
    /// Queued under `Confirm`, waiting for a user to approve it.
    DeletionNeedsConfirm,
    /// Discarded from the queue by a user.
    DeletionCancelled,
    DeletionBlocked,
    /// The forge refuses to add, replace or delete it (an immutable release).
    /// A sweep doesn't ask again; a manual sync does.
    Immutable,
    /// The forge's copy of a local asset's signature (`<file>.asc`) changed
    /// or vanished. A signature is pushed only: importing it back would
    /// turn it into an ordinary asset and upload it again, a loop.
    Signature,
    /// The forge's asset has the name of a source archive this server
    /// generated for the release, which is never synced.
    NameTaken,
    /// The forge's releases hold links, not files (GitLab), so nothing is
    /// uploaded or downloaded for this mirror.
    NoBinaryAssets,
}

/// One side's content of an asset, as the plan compares it.
#[derive(Debug, Clone, Copy)]
pub(super) struct LocalView<'a> {
    pub(super) sha256: &'a str,
    /// A local asset's signature, pushed as `<file>.asc`.
    pub(super) signature: bool,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct RemoteView<'a> {
    pub(super) id: u64,
    pub(super) size: u64,
    /// The forge's own digest, when it reports one.
    pub(super) sha256: Option<&'a str>,
}

/// What one asset needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AssetPlan {
    InSync,
    /// Both sides hold the same content but the link does not say so (no
    /// entry, or the forge's id changed with the content unchanged).
    Link,
    /// Push the local asset; `replace` is the forge asset it supersedes.
    Upload {
        replace: Option<u64>,
    },
    /// Pull the forge's asset; `replace` when a local one is superseded.
    Download {
        replace: bool,
    },
    /// Present on both sides with no entry and no forge digest: only the
    /// bytes can tell whether they are the same.
    Compare,
    Conflict,
    /// Linked and gone from this side: a deletion the mirror's rules judge.
    Deleted(ReleaseSide),
    Skip(AssetSkip),
    /// Gone from both sides: the entry describes nothing any more.
    Forget,
}

/// The forge's content as a sha256, when it is known without a download:
/// its digest, or the entry's when the forge still holds the very asset
/// (same id and size) the entry was written for. An asset's bytes never
/// change under one id on GitHub; replacing them makes a new asset.
fn remote_sha<'a>(remote: &RemoteView<'a>, entry: Option<&'a ExternalReleaseAsset>) -> Option<&'a str> {
    remote.sha256.or_else(|| {
        entry
            .filter(|e| e.remote_id == remote.id.to_string() && e.size == remote.size)
            .map(|e| e.sha256.as_str())
    })
}

/// Whether the forge still holds exactly the asset `entry` recorded.
pub(super) fn remote_unchanged(remote: &RemoteView<'_>, entry: &ExternalReleaseAsset) -> bool {
    entry.synced() && remote_sha(remote, Some(entry)) == Some(entry.sha256.as_str())
}

pub(super) fn plan_asset(
    local: Option<LocalView<'_>>,
    remote: Option<RemoteView<'_>>,
    entry: Option<&ExternalReleaseAsset>,
    direction: SyncDirection,
) -> AssetPlan {
    let entry = entry.filter(|e| e.synced());
    let push = |plan: AssetPlan| match direction.allows_push() {
        true => plan,
        false => AssetPlan::Skip(AssetSkip::Direction(ReleaseSide::Remote)),
    };
    let pull = |plan: AssetPlan, local: Option<LocalView<'_>>| match (direction.allows_pull(), local) {
        (_, Some(l)) if l.signature => AssetPlan::Skip(AssetSkip::Signature),
        (true, _) => plan,
        (false, _) => AssetPlan::Skip(AssetSkip::Direction(ReleaseSide::Local)),
    };
    match (local, remote, entry) {
        (Some(l), Some(r), Some(e)) => {
            let remote_sha = remote_sha(&r, Some(e));
            let local_changed = l.sha256 != e.sha256;
            let remote_changed = remote_sha != Some(e.sha256.as_str());
            match (local_changed, remote_changed) {
                (false, false) if e.remote_id == r.id.to_string() => AssetPlan::InSync,
                _ if remote_sha == Some(l.sha256) => AssetPlan::Link,
                (true, false) => push(AssetPlan::Upload { replace: Some(r.id) }),
                (false, true) => pull(AssetPlan::Download { replace: true }, Some(l)),
                _ => AssetPlan::Conflict,
            }
        }
        (Some(l), Some(r), None) => match remote_sha(&r, None) {
            Some(sha) if sha == l.sha256 => AssetPlan::Link,
            Some(_) => AssetPlan::Conflict,
            None => AssetPlan::Compare,
        },
        (Some(_), None, Some(_)) => AssetPlan::Deleted(ReleaseSide::Remote),
        (None, Some(_), Some(_)) => AssetPlan::Deleted(ReleaseSide::Local),
        (Some(_), None, None) => push(AssetPlan::Upload { replace: None }),
        (None, Some(_), None) => pull(AssetPlan::Download { replace: false }, None),
        (None, None, _) => AssetPlan::Forget,
    }
}

//! The three-way decision for one tag (§9.2), with no I/O: what the two
//! sides hold, what the link remembers, and nothing else.

use crate::access::SyncDirection;
use crate::release_link::ExternalReleaseLink;

/// The side of a mirror a release write lands on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseSide {
    Local,
    Remote,
}

/// Why a release is left as it is without being a conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseSkip {
    /// The tag is not in sync on both sides after the ref phase, so a
    /// release copied over would wrap a different commit, or no tag. A
    /// deletion doesn't wait for it: the tag often goes with its release.
    TagNotSynced,
    /// The mirror's direction may not write the side that would change.
    Direction(ReleaseSide),
    /// Linked and now missing on this side: deleted there. [`plan_release`]
    /// returns it for every such release; the pass then decides whether the
    /// deletion travels (§9.5), and keeps it when the mirror's deletions are
    /// off or the tag is outside its patterns.
    DeletedOn(ReleaseSide),
    /// A deletion the mirror's `Confirm` mode queued, waiting for a user to
    /// approve it (`deletion::approve_release`).
    DeletionNeedsConfirm,
    /// A deletion a user discarded from the queue (`deletion::cancel_release`);
    /// it stays undone until the release changes, under `Auto` too.
    DeletionCancelled,
    /// A deletion held back with every other one of the pass: over the
    /// mirror's cap, or most linked releases vanished from one listing.
    DeletionBlocked,
    /// Linked, missing from the forge's listing, and last seen there as a
    /// draft or not known not to be one. GitHub leaves drafts out of the
    /// listing for a token without push access, so the absence proves no
    /// deletion and nothing is deleted here.
    HiddenDraft,
    /// The forge refuses to delete it (an immutable release on GitHub). A
    /// sweep doesn't ask again; a manual sync does.
    Immutable,
    /// The forge's release has a title or notes over the size the mirror
    /// imports; the local side is left as it is.
    TooLarge,
    /// The local release is a draft or a prerelease and the forge's releases
    /// have no such state (GitLab). Mirroring it would drop the flag on one
    /// side and then read the difference as a change, so the tag is left
    /// alone on both sides.
    Unrepresentable,
}

/// What one tag's release needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleasePlan {
    /// Both sides as the link remembers them.
    InSync,
    /// Both sides hold the same release but the link does not say so (no
    /// link yet, or both sides converged on their own): only the link is
    /// written.
    Link,
    /// The release exists on the other side only and has no link: create it
    /// on this one.
    Create(ReleaseSide),
    /// Only the other side changed since the link: copy it over to this one.
    Update(ReleaseSide),
    /// Both sides differ and nothing says which one to keep: changed on both
    /// since the link, or present on both with no link to compare against.
    /// Nothing is written unless the mirror's `on_diverge.releases` level
    /// picks a side (`resolve`).
    Conflict,
    Skip(ReleaseSkip),
    /// Gone from both sides: the link describes nothing any more.
    Forget,
}

/// Decides one tag. `local` and `remote` are each side's
/// [`gitquarry_forge_clients::ReleaseFields::digest`], `None` when that side
/// has no release for the tag. `tag_synced` is whether the tag itself is in
/// sync on both sides after the ref phase.
///
/// A link counts only once it has both digests: one written by a failed
/// first attempt holds retry bookkeeping, not a tombstone, and reading it as
/// one would take a release that was never synced for a deletion.
pub fn plan_release(
    local: Option<&str>,
    remote: Option<&str>,
    link: Option<&ExternalReleaseLink>,
    tag_synced: bool,
    direction: SyncDirection,
) -> ReleasePlan {
    let link = link.filter(|l| !l.local_digest.is_empty() && !l.remote_digest.is_empty());
    let write = |side: ReleaseSide, plan: ReleasePlan| {
        let allowed = match side {
            ReleaseSide::Local => direction.allows_pull(),
            ReleaseSide::Remote => direction.allows_push(),
        };
        if allowed {
            plan
        } else {
            ReleasePlan::Skip(ReleaseSkip::Direction(side))
        }
    };
    match (local, remote, link) {
        // Before anything else a release on both sides could get: until the
        // tags agree the two wrap different commits, and even a pair whose
        // text matches would go on to exchange assets.
        (Some(_), Some(_), _) if !tag_synced => ReleasePlan::Skip(ReleaseSkip::TagNotSynced),
        (Some(l), Some(r), Some(link)) if l == link.local_digest && r == link.remote_digest => ReleasePlan::InSync,
        (Some(l), Some(r), _) if l == r => ReleasePlan::Link,
        (Some(_), Some(_), None) => ReleasePlan::Conflict,
        (Some(l), Some(r), Some(link)) => match (l != link.local_digest, r != link.remote_digest) {
            (true, false) => write(ReleaseSide::Remote, ReleasePlan::Update(ReleaseSide::Remote)),
            (false, true) => write(ReleaseSide::Local, ReleasePlan::Update(ReleaseSide::Local)),
            _ => ReleasePlan::Conflict,
        },
        (Some(_), None, Some(_)) => ReleasePlan::Skip(ReleaseSkip::DeletedOn(ReleaseSide::Remote)),
        (None, Some(_), Some(_)) => ReleasePlan::Skip(ReleaseSkip::DeletedOn(ReleaseSide::Local)),
        (Some(_), None, None) | (None, Some(_), None) if !tag_synced => ReleasePlan::Skip(ReleaseSkip::TagNotSynced),
        (Some(_), None, None) => write(ReleaseSide::Remote, ReleasePlan::Create(ReleaseSide::Remote)),
        (None, Some(_), None) => write(ReleaseSide::Local, ReleasePlan::Create(ReleaseSide::Local)),
        (None, None, _) => ReleasePlan::Forget,
    }
}

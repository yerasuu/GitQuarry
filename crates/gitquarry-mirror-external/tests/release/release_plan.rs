//! `releases::plan_release`, the three-way decision of §9.2, on every
//! combination a pass meets: both sides, one side, neither, with and
//! without a link.

use gitquarry_mirror_external::access::SyncDirection;
use gitquarry_mirror_external::release_link::ExternalReleaseLink;
use gitquarry_mirror_external::releases::{ReleasePlan, ReleaseSide, ReleaseSkip, plan_release};

const BOTH: SyncDirection = SyncDirection::Bidirectional;

fn link(local: &str, remote: &str) -> ExternalReleaseLink {
    ExternalReleaseLink {
        tag: "v1".to_string(),
        remote_id: "7".to_string(),
        local_digest: local.to_string(),
        remote_digest: remote.to_string(),
        ..Default::default()
    }
}

#[test]
fn unchanged_sides_are_in_sync_even_when_the_forge_rewrote_the_release() {
    let link = link("l", "r");
    assert_eq!(
        plan_release(Some("l"), Some("r"), Some(&link), true, BOTH),
        ReleasePlan::InSync
    );
}

#[test]
fn only_the_changed_side_is_copied_over() {
    let link = link("l", "r");
    assert_eq!(
        plan_release(Some("l2"), Some("r"), Some(&link), true, BOTH),
        ReleasePlan::Update(ReleaseSide::Remote)
    );
    assert_eq!(
        plan_release(Some("l"), Some("r2"), Some(&link), true, BOTH),
        ReleasePlan::Update(ReleaseSide::Local)
    );
}

#[test]
fn both_changed_is_a_conflict_unless_they_converged() {
    let link = link("l", "r");
    assert_eq!(
        plan_release(Some("l2"), Some("r2"), Some(&link), true, BOTH),
        ReleasePlan::Conflict
    );
    assert_eq!(
        plan_release(Some("same"), Some("same"), Some(&link), true, BOTH),
        ReleasePlan::Link
    );
}

#[test]
fn both_present_without_a_link_links_equal_releases_and_never_picks_a_side() {
    assert_eq!(plan_release(Some("d"), Some("d"), None, true, BOTH), ReleasePlan::Link);
    assert_eq!(
        plan_release(Some("a"), Some("b"), None, true, BOTH),
        ReleasePlan::Conflict
    );
}

#[test]
fn a_new_release_is_created_on_the_other_side_only_for_a_synced_tag() {
    assert_eq!(
        plan_release(Some("d"), None, None, true, BOTH),
        ReleasePlan::Create(ReleaseSide::Remote)
    );
    assert_eq!(
        plan_release(None, Some("d"), None, true, BOTH),
        ReleasePlan::Create(ReleaseSide::Local)
    );
    assert_eq!(
        plan_release(Some("d"), None, None, false, BOTH),
        ReleasePlan::Skip(ReleaseSkip::TagNotSynced)
    );
    assert_eq!(
        plan_release(None, Some("d"), None, false, BOTH),
        ReleasePlan::Skip(ReleaseSkip::TagNotSynced)
    );
}

#[test]
fn the_direction_decides_which_side_may_be_written() {
    assert_eq!(
        plan_release(Some("d"), None, None, true, SyncDirection::PullOnly),
        ReleasePlan::Skip(ReleaseSkip::Direction(ReleaseSide::Remote))
    );
    assert_eq!(
        plan_release(None, Some("d"), None, true, SyncDirection::PushOnly),
        ReleasePlan::Skip(ReleaseSkip::Direction(ReleaseSide::Local))
    );
    let link = link("l", "r");
    assert_eq!(
        plan_release(Some("l"), Some("r2"), Some(&link), true, SyncDirection::PushOnly),
        ReleasePlan::Skip(ReleaseSkip::Direction(ReleaseSide::Local))
    );
}

#[test]
fn a_linked_release_missing_on_one_side_is_a_deletion_left_alone() {
    let link = link("l", "r");
    assert_eq!(
        plan_release(Some("l"), None, Some(&link), true, BOTH),
        ReleasePlan::Skip(ReleaseSkip::DeletedOn(ReleaseSide::Remote))
    );
    assert_eq!(
        plan_release(None, Some("r"), Some(&link), true, BOTH),
        ReleasePlan::Skip(ReleaseSkip::DeletedOn(ReleaseSide::Local))
    );
    assert_eq!(plan_release(None, None, Some(&link), true, BOTH), ReleasePlan::Forget);
}

/// A link written only to count a failed first attempt has no digests: it
/// must not turn the release it failed to create into a "deletion".
#[test]
fn a_link_without_digests_is_no_tombstone() {
    let failed = ExternalReleaseLink {
        tag: "v1".to_string(),
        attempts: 2,
        last_error: Some("boom".to_string()),
        ..Default::default()
    };
    assert_eq!(
        plan_release(Some("d"), None, Some(&failed), true, BOTH),
        ReleasePlan::Create(ReleaseSide::Remote)
    );
}

#[test]
fn a_release_on_both_sides_is_left_alone_while_its_tag_is_not_synced() {
    let link = link("l", "r");
    for (local, remote) in [("l", "r"), ("l2", "r"), ("l", "r2"), ("l2", "r2"), ("same", "same")] {
        for link in [Some(&link), None] {
            assert_eq!(
                plan_release(Some(local), Some(remote), link, false, BOTH),
                ReleasePlan::Skip(ReleaseSkip::TagNotSynced),
                "{local} {remote}"
            );
        }
    }
    // The tag usually goes with its release: its absence holds no deletion back.
    assert_eq!(
        plan_release(Some("l"), None, Some(&link), false, BOTH),
        ReleasePlan::Skip(ReleaseSkip::DeletedOn(ReleaseSide::Remote))
    );
}

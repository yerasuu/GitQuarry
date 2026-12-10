//! `deletion::plan_deletions` (#259): who is a candidate, who is excluded
//! and why, and the circuit breakers.

use gitquarry_mirror_external::access::{ExternalMirror, RefDeletionMode, RefStatusReason, SyncDirection};
use gitquarry_mirror_external::deletion::*;
use std::collections::{BTreeMap, BTreeSet, HashMap};

const S: &str = "1111111111111111111111111111111111111111";
const MOVED: &str = "2222222222222222222222222222222222222222";

fn mirror(mode: RefDeletionMode, direction: SyncDirection, synced: &[&str]) -> ExternalMirror {
    ExternalMirror {
        deletions: mode,
        direction,
        last_synced: synced.iter().map(|r| (r.to_string(), S.to_string())).collect(),
        ..Default::default()
    }
}

fn refs(entries: &[(&str, &str)]) -> HashMap<String, String> {
    entries.iter().map(|(r, s)| (r.to_string(), s.to_string())).collect()
}

fn plan(mirror: &ExternalMirror, local: &[(&str, &str)], remote: &[(&str, &str)]) -> DeletionPlan {
    let none = BTreeSet::new();
    plan_deletions(
        mirror,
        &refs(local),
        &refs(remote),
        &ProtectedRefs {
            branches: &none,
            tags: &none,
            head: None,
            released_tags: &none,
        },
    )
}

fn candidate(ref_name: &str, side: DeletionSide, class: DeletionClass) -> DeletionCandidate {
    DeletionCandidate {
        ref_name: ref_name.to_string(),
        side,
        expected_sha: S.to_string(),
        class,
    }
}

/// `main` survives on both sides so the remote is never "empty"; `gone`
/// was deleted on the remote and is still at its synced sha here.
#[test]
fn a_remote_deletion_follows_the_mode() {
    let synced = ["refs/heads/main", "refs/heads/gone"];
    let local = [("refs/heads/main", S), ("refs/heads/gone", S)];
    let remote = [("refs/heads/main", S)];
    for (mode, decision) in [
        (RefDeletionMode::Confirm, DeletionDecision::Queue),
        (RefDeletionMode::Auto, DeletionDecision::Apply),
    ] {
        let mut m = mirror(mode, SyncDirection::Bidirectional, &synced);
        m.max_deletions_per_run = Some(5);
        let p = plan(&m, &local, &remote);
        assert_eq!(
            p.candidates,
            [candidate("refs/heads/gone", DeletionSide::Local, DeletionClass::Branch)],
            "{mode:?}"
        );
        assert_eq!(p.decision, decision, "{mode:?}");
        assert!(p.excluded.is_empty(), "{mode:?}");
    }
}

#[test]
fn off_yields_no_candidates_and_reports_the_deletion() {
    let m = mirror(
        RefDeletionMode::Off,
        SyncDirection::Bidirectional,
        &["refs/heads/main", "refs/heads/gone"],
    );
    let p = plan(
        &m,
        &[("refs/heads/main", S), ("refs/heads/gone", S)],
        &[("refs/heads/main", S)],
    );
    assert!(p.candidates.is_empty());
    assert_eq!(p.decision, DeletionDecision::Nothing);
    assert_eq!(
        p.excluded,
        BTreeMap::from([("refs/heads/gone".to_string(), RefStatusReason::DeletedOneSide)])
    );
}

#[test]
fn a_local_deletion_is_a_remote_candidate_for_tags_and_branches() {
    let m = ExternalMirror {
        max_deletions_per_run: Some(5),
        ..mirror(
            RefDeletionMode::Auto,
            SyncDirection::Bidirectional,
            &["refs/heads/main", "refs/heads/old", "refs/tags/v1"],
        )
    };
    let remote = [("refs/heads/main", S), ("refs/heads/old", S), ("refs/tags/v1", S)];
    let p = plan(&m, &[("refs/heads/main", S)], &remote);
    assert_eq!(
        p.candidates,
        [
            candidate("refs/heads/old", DeletionSide::Remote, DeletionClass::Branch),
            candidate("refs/tags/v1", DeletionSide::Remote, DeletionClass::Tag),
        ]
    );
    assert_eq!(p.decision, DeletionDecision::Apply);
}

#[test]
fn the_direction_decides_which_side_may_lose_a_ref() {
    let synced = ["refs/heads/main", "refs/heads/here", "refs/heads/there"];
    let local = [("refs/heads/main", S), ("refs/heads/here", S)];
    let remote = [("refs/heads/main", S), ("refs/heads/there", S)];
    for (direction, kept, blocked) in [
        (SyncDirection::PushOnly, "refs/heads/there", "refs/heads/here"),
        (SyncDirection::PullOnly, "refs/heads/here", "refs/heads/there"),
    ] {
        let mut m = mirror(RefDeletionMode::Auto, direction, &synced);
        m.max_deletions_per_run = Some(5);
        let p = plan(&m, &local, &remote);
        let names: Vec<_> = p.candidates.iter().map(|c| c.ref_name.as_str()).collect();
        assert_eq!(names, [kept], "{direction:?}");
        assert_eq!(
            p.excluded,
            BTreeMap::from([(blocked.to_string(), RefStatusReason::DeletedOneSide)]),
            "{direction:?}"
        );
    }
}

#[test]
fn a_surviving_side_that_moved_is_a_conflict_not_a_deletion() {
    let m = mirror(
        RefDeletionMode::Auto,
        SyncDirection::Bidirectional,
        &["refs/heads/main", "refs/heads/gone"],
    );
    let p = plan(
        &m,
        &[("refs/heads/main", S), ("refs/heads/gone", MOVED)],
        &[("refs/heads/main", S)],
    );
    assert!(p.candidates.is_empty());
    assert_eq!(
        p.excluded,
        BTreeMap::from([("refs/heads/gone".to_string(), RefStatusReason::DeleteConflict)])
    );
}

#[test]
fn protected_refs_and_head_are_never_candidates() {
    let mut m = mirror(
        RefDeletionMode::Auto,
        SyncDirection::Bidirectional,
        &[
            "refs/heads/main",
            "refs/heads/release",
            "refs/tags/v1",
            "refs/heads/dev",
        ],
    );
    m.max_deletions_per_run = Some(10);
    let branches = BTreeSet::from(["release".to_string()]);
    let tags = BTreeSet::from(["v1".to_string()]);
    // Everything but `dev` is gone from the remote; `dev` keeps it non-empty.
    let local = refs(&[
        ("refs/heads/main", S),
        ("refs/heads/release", S),
        ("refs/tags/v1", S),
        ("refs/heads/dev", S),
    ]);
    let p = plan_deletions(
        &m,
        &local,
        &refs(&[("refs/heads/dev", S)]),
        &ProtectedRefs {
            branches: &branches,
            tags: &tags,
            head: Some("refs/heads/main"),
            released_tags: &BTreeSet::new(),
        },
    );
    assert!(p.candidates.is_empty());
    assert_eq!(p.decision, DeletionDecision::Nothing);
    assert_eq!(
        p.excluded,
        BTreeMap::from([
            ("refs/heads/main".to_string(), RefStatusReason::Protected),
            ("refs/heads/release".to_string(), RefStatusReason::Protected),
            ("refs/tags/v1".to_string(), RefStatusReason::Protected),
        ])
    );
}

/// Decision #278: a tag the forge deleted stays here while it has a release
/// here, and isn't counted against the cap or queued. A tag deleted here is
/// still deleted on the forge.
#[test]
fn a_tag_with_a_release_here_is_kept_here_only() {
    let mut m = mirror(
        RefDeletionMode::Confirm,
        SyncDirection::Bidirectional,
        &["refs/heads/main", "refs/tags/v1", "refs/tags/v2"],
    );
    m.max_deletions_per_run = Some(1);
    let released = BTreeSet::from(["v1".to_string(), "v2".to_string()]);
    let none = BTreeSet::new();
    let p = plan_deletions(
        &m,
        &refs(&[("refs/heads/main", S), ("refs/tags/v1", S)]),
        &refs(&[("refs/heads/main", S), ("refs/tags/v2", S)]),
        &ProtectedRefs {
            branches: &none,
            tags: &none,
            head: None,
            released_tags: &released,
        },
    );
    assert_eq!(
        p.candidates,
        [candidate("refs/tags/v2", DeletionSide::Remote, DeletionClass::Tag)]
    );
    assert_eq!(p.decision, DeletionDecision::Queue);
    assert_eq!(
        p.excluded,
        BTreeMap::from([("refs/tags/v1".to_string(), RefStatusReason::Protected)])
    );
}

#[test]
fn refs_outside_the_patterns_are_ignored() {
    let mut m = mirror(
        RefDeletionMode::Auto,
        SyncDirection::Bidirectional,
        &["refs/heads/main", "refs/heads/wip", "refs/tags/v1", "refs/tags/nightly"],
    );
    m.max_deletions_per_run = Some(10);
    m.branch_patterns = BTreeSet::from(["main".to_string()]);
    m.tag_patterns = BTreeSet::from(["v*".to_string()]);
    let p = plan(
        &m,
        &[
            ("refs/heads/main", S),
            ("refs/heads/wip", S),
            ("refs/tags/v1", S),
            ("refs/tags/nightly", S),
        ],
        &[("refs/heads/main", S)],
    );
    assert_eq!(
        p.candidates,
        [candidate("refs/tags/v1", DeletionSide::Local, DeletionClass::Tag)]
    );
    assert!(p.excluded.is_empty());
}

#[test]
fn an_empty_remote_blocks_every_deletion() {
    let mut m = mirror(
        RefDeletionMode::Auto,
        SyncDirection::Bidirectional,
        &["refs/heads/main", "refs/tags/v1"],
    );
    m.max_deletions_per_run = Some(10);
    // A non-branch, non-tag ref doesn't make a remote non-empty.
    let p = plan(
        &m,
        &[("refs/heads/main", S), ("refs/tags/v1", S)],
        &[("refs/pull/1/head", S)],
    );
    assert_eq!(p.candidates.len(), 2);
    assert_eq!(p.decision, DeletionDecision::Blocked(DeletionBlock::RemoteEmpty));
    assert_eq!(
        p.reasons(),
        BTreeMap::from([
            ("refs/heads/main".to_string(), RefStatusReason::RemoteEmpty),
            ("refs/tags/v1".to_string(), RefStatusReason::RemoteEmpty),
        ])
    );
}

#[test]
fn more_candidates_than_the_explicit_cap_apply_none() {
    let synced = ["refs/heads/main", "refs/heads/a", "refs/heads/b", "refs/heads/c"];
    let mut m = mirror(RefDeletionMode::Confirm, SyncDirection::Bidirectional, &synced);
    m.max_deletions_per_run = Some(2);
    let local: Vec<_> = synced.iter().map(|r| (*r, S)).collect();
    let p = plan(&m, &local, &[("refs/heads/main", S)]);
    assert_eq!(p.candidates.len(), 3);
    assert_eq!(p.decision, DeletionDecision::Blocked(DeletionBlock::Capped { cap: 2 }));
    assert!(
        p.reasons()
            .values()
            .all(|reason| *reason == RefStatusReason::DeletionCapped)
    );

    m.max_deletions_per_run = Some(3);
    assert_eq!(
        plan(&m, &local, &[("refs/heads/main", S)]).decision,
        DeletionDecision::Queue
    );
}

/// With no explicit cap, 20 synced refs allow two deletions a run (a tenth,
/// below the default 5), so three are over it.
#[test]
fn more_candidates_than_a_tenth_of_last_synced_apply_none() {
    let synced: Vec<String> = (0..20).map(|i| format!("refs/heads/b{i:02}")).collect();
    let synced_refs: Vec<&str> = synced.iter().map(String::as_str).collect();
    let m = mirror(RefDeletionMode::Auto, SyncDirection::Bidirectional, &synced_refs);
    assert_eq!(m.deletion_cap(), 2);
    let local: Vec<_> = synced_refs.iter().map(|r| (*r, S)).collect();
    let remote_of = |gone: usize| -> Vec<(&str, &str)> { synced_refs[gone..].iter().map(|r| (*r, S)).collect() };

    assert_eq!(
        plan(&m, &local, &remote_of(3)).decision,
        DeletionDecision::Blocked(DeletionBlock::Capped { cap: 2 })
    );
    assert_eq!(plan(&m, &local, &remote_of(2)).decision, DeletionDecision::Apply);
}

#[test]
fn queued_candidates_carry_the_pending_reason() {
    let mut m = mirror(
        RefDeletionMode::Confirm,
        SyncDirection::Bidirectional,
        &["refs/heads/main", "refs/heads/gone", "refs/heads/moved"],
    );
    m.max_deletions_per_run = Some(5);
    let p = plan(
        &m,
        &[
            ("refs/heads/main", S),
            ("refs/heads/gone", S),
            ("refs/heads/moved", MOVED),
        ],
        &[("refs/heads/main", S)],
    );
    assert_eq!(
        p.reasons(),
        BTreeMap::from([
            ("refs/heads/gone".to_string(), RefStatusReason::DeletionPending),
            ("refs/heads/moved".to_string(), RefStatusReason::DeleteConflict),
        ])
    );
}

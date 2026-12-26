//! The deletion planner: which refs a mirror run would delete, and whether
//! it may (`docs/external-mirror-concept.md` §5 and §7).

use crate::access::{ExternalMirror, RefDeletionMode, RefStatusReason};
use gitquarry_core::storage::entities::RepoConfig;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// The side a deletion is applied to: the one where the ref still exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeletionSide {
    /// This repo. Needs a direction that pulls.
    Local,
    /// The external forge. Needs a direction that pushes. The default only
    /// because a stored record needs one to be read at all; every record
    /// written carries its side.
    #[default]
    Remote,
}

impl DeletionSide {
    pub fn as_str(self) -> &'static str {
        match self {
            DeletionSide::Local => "local",
            DeletionSide::Remote => "remote",
        }
    }
}

/// What kind of object a deletion removes. `Release` and `Asset` are
/// reserved for the release phase (#268); the ref planner only produces
/// `Branch` and `Tag`.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeletionClass {
    #[default]
    Branch,
    Tag,
    Release,
    Asset,
}

impl DeletionClass {
    /// `None` for a ref that is neither a branch nor a tag, which a mirror
    /// never syncs and so never deletes.
    pub fn of_ref(ref_name: &str) -> Option<Self> {
        if ref_name.starts_with("refs/heads/") {
            Some(DeletionClass::Branch)
        } else if ref_name.starts_with("refs/tags/") {
            Some(DeletionClass::Tag)
        } else {
            None
        }
    }
}

/// One ref that was deleted on one side and is still at its `last_synced`
/// sha on the other.
#[derive(Debug, Clone, PartialEq)]
pub struct DeletionCandidate {
    pub ref_name: String,
    pub side: DeletionSide,
    /// The `last_synced` sha, which the surviving side still points at. The
    /// deletion is only ever applied with a lease against it.
    pub expected_sha: String,
    pub class: DeletionClass,
}

/// Why a plan with candidates applies none of them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DeletionBlock {
    /// The remote advertised no branch or tag while `last_synced` had some:
    /// a wrong URL, a freshly created empty repository or a token that sees
    /// nothing look exactly like "everything was deleted".
    RemoteEmpty,
    /// More candidates than [`ExternalMirror::deletion_cap`] allows in one
    /// run.
    Capped { cap: u32 },
}

/// What a run does with [`DeletionPlan::candidates`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DeletionDecision {
    /// No candidates.
    Nothing,
    /// `Confirm`: the candidates go to the pending queue for a user to
    /// approve (`record_pending`).
    Queue,
    /// `Auto`: the candidates may be applied this run, each with a lease on
    /// its expected sha.
    Apply,
    /// None is applied or queued; every candidate is reported instead.
    Blocked(DeletionBlock),
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeletionPlan {
    /// In ref-name order.
    pub candidates: Vec<DeletionCandidate>,
    pub decision: DeletionDecision,
    /// Refs deleted on one side that are not candidates, with the reason:
    /// `Protected`, `DeleteConflict` (the surviving side moved since
    /// `last_synced`), or `DeletedOneSide` (deletions are off, or the
    /// direction can't write the surviving side).
    pub excluded: BTreeMap<String, RefStatusReason>,
}

impl DeletionPlan {
    /// The reason each ref this plan touches should carry in
    /// [`ExternalMirror::ref_status_reasons`]. Candidates about to be applied
    /// get none: once applied they leave `ref_status` altogether.
    pub fn reasons(&self) -> BTreeMap<String, RefStatusReason> {
        let candidate_reason = match self.decision {
            DeletionDecision::Queue => Some(RefStatusReason::DeletionPending),
            DeletionDecision::Blocked(DeletionBlock::RemoteEmpty) => Some(RefStatusReason::RemoteEmpty),
            DeletionDecision::Blocked(DeletionBlock::Capped { .. }) => Some(RefStatusReason::DeletionCapped),
            DeletionDecision::Nothing | DeletionDecision::Apply => None,
        };
        let mut reasons = self.excluded.clone();
        if let Some(reason) = candidate_reason {
            reasons.extend(self.candidates.iter().map(|c| (c.ref_name.clone(), reason)));
        }
        reasons
    }
}

/// Refs a mirror never deletes, whatever its mode: the repo's protected
/// branches and tags (exact short names, as `RepoConfig` stores them) and
/// the branch `HEAD` points at; and, on this side only, the tags that have a
/// release here.
#[derive(Debug, Clone, Copy)]
pub struct ProtectedRefs<'a> {
    pub branches: &'a BTreeSet<String>,
    pub tags: &'a BTreeSet<String>,
    /// Full ref name, as `Manifest::head` stores it.
    pub head: Option<&'a str>,
    /// Short names of the tags with a release here (`Remote::list_release_tags`).
    /// Decision #278: a tag isn't deleted while its release exists, so a tag
    /// deleted on the forge stays here until a user deletes the release. A
    /// deletion on the forge isn't held back: the release stays here either way.
    pub released_tags: &'a BTreeSet<String>,
}

impl<'a> ProtectedRefs<'a> {
    pub fn new(config: &'a RepoConfig, head: Option<&'a str>, released_tags: &'a BTreeSet<String>) -> Self {
        ProtectedRefs {
            branches: &config.protected_branches,
            tags: &config.protected_tags,
            head,
            released_tags,
        }
    }

    fn has_release_here(&self, ref_name: &str) -> bool {
        ref_name
            .strip_prefix("refs/tags/")
            .is_some_and(|tag| self.released_tags.contains(tag))
    }

    pub(super) fn covers(&self, ref_name: &str) -> bool {
        if self.head == Some(ref_name) {
            return true;
        }
        match (
            ref_name.strip_prefix("refs/heads/"),
            ref_name.strip_prefix("refs/tags/"),
        ) {
            (Some(branch), _) => self.branches.contains(branch),
            (_, Some(tag)) => self.tags.contains(tag),
            (None, None) => false,
        }
    }
}

fn is_branch_or_tag(ref_name: &str) -> bool {
    DeletionClass::of_ref(ref_name).is_some()
}

/// A ref outside `branch_patterns`/`tag_patterns` is never touched by the
/// mirror, deletions included (§6.1). Empty patterns mean every ref. The ref
/// sync builds its set of refs with this too, so a ref the planner ignores is
/// one the sync never sees.
pub(crate) fn in_scope(mirror: &ExternalMirror, ref_name: &str) -> bool {
    let (patterns, short) = match (
        ref_name.strip_prefix("refs/heads/"),
        ref_name.strip_prefix("refs/tags/"),
    ) {
        (Some(branch), _) => (&mirror.branch_patterns, branch),
        (_, Some(tag)) => (&mirror.tag_patterns, tag),
        (None, None) => return false,
    };
    patterns.is_empty()
        || patterns
            .iter()
            .any(|p| gitquarry_core::git::codeowners::segments_match(p, short))
}

/// Decides which deletions one run of `mirror` would make, from each side's
/// current refs. Pure: reads nothing and writes nothing, so the sync, the
/// preview and the tests all get the same answer from the same inputs.
///
/// A ref is a candidate when it has a `last_synced` sha (so it once existed
/// on both sides), is gone from one side, and the other side still points at
/// exactly that sha. It is excluded, with a reason in
/// [`DeletionPlan::excluded`], when it is protected or `HEAD` or a tag with a
/// release here that the forge deleted (all [`RefStatusReason::Protected`]),
/// when the surviving side moved since (a delete/modify conflict), when
/// deletions are [`RefDeletionMode::Off`], or when the mirror's direction
/// can't write the surviving side. Refs outside the mirror's patterns are ignored.
///
/// With candidates, the two circuit breakers come before the mode: a remote
/// with no branch or tag at all blocks every deletion, and so do more
/// candidates than [`ExternalMirror::deletion_cap`]. Both report the whole
/// list rather than applying a part of it. The cap holds in `Confirm` too, so
/// a misconfigured remote can't flood the queue either.
pub fn plan_deletions(
    mirror: &ExternalMirror,
    local: &HashMap<String, String>,
    remote: &HashMap<String, String>,
    protected: &ProtectedRefs<'_>,
) -> DeletionPlan {
    let mut candidates = Vec::new();
    let mut excluded = BTreeMap::new();
    for (ref_name, synced) in &mirror.last_synced {
        let Some(class) = DeletionClass::of_ref(ref_name) else {
            continue;
        };
        if !in_scope(mirror, ref_name) {
            continue;
        }
        let (side, surviving) = match (local.get(ref_name), remote.get(ref_name)) {
            (Some(sha), None) => (DeletionSide::Local, sha),
            (None, Some(sha)) => (DeletionSide::Remote, sha),
            (Some(_), Some(_)) | (None, None) => continue,
        };
        let side_writable = match side {
            DeletionSide::Local => mirror.direction.allows_pull(),
            DeletionSide::Remote => mirror.direction.allows_push(),
        };
        let reason =
            if protected.covers(ref_name) || (side == DeletionSide::Local && protected.has_release_here(ref_name)) {
                Some(RefStatusReason::Protected)
            } else if surviving != synced {
                Some(RefStatusReason::DeleteConflict)
            } else if mirror.deletions == RefDeletionMode::Off || !side_writable {
                Some(RefStatusReason::DeletedOneSide)
            } else {
                None
            };
        match reason {
            Some(reason) => {
                excluded.insert(ref_name.clone(), reason);
            }
            None => candidates.push(DeletionCandidate {
                ref_name: ref_name.clone(),
                side,
                expected_sha: synced.clone(),
                class,
            }),
        }
    }

    let cap = mirror.deletion_cap();
    let decision = if candidates.is_empty() {
        DeletionDecision::Nothing
    } else if !remote.keys().any(|name| is_branch_or_tag(name)) {
        DeletionDecision::Blocked(DeletionBlock::RemoteEmpty)
    } else if u32::try_from(candidates.len()).unwrap_or(u32::MAX) > cap {
        DeletionDecision::Blocked(DeletionBlock::Capped { cap })
    } else {
        match mirror.deletions {
            RefDeletionMode::Confirm => DeletionDecision::Queue,
            RefDeletionMode::Auto => DeletionDecision::Apply,
            // Unreachable with candidates: `Off` excluded every ref above.
            RefDeletionMode::Off => DeletionDecision::Nothing,
        }
    };
    DeletionPlan {
        candidates,
        decision,
        excluded,
    }
}

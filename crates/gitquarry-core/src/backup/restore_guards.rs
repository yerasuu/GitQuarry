//! Restores a repo's config without undoing who it was taken from, nor what has been
//! protected in it since the backup (see #1601). Its visibility and its deletion are
//! settled apart, by [`super::restore_config`].

use crate::mirror::gc::parse_size;
use crate::storage::entities::RepoConfig;
use crate::storage::uid::Uid;
use std::collections::BTreeSet;
use std::fmt;

/// A repo that doesn't get back the backup's owner or rules as they were.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoredGuards {
    pub repo: Uid,
    /// Its full name in the backup.
    pub name: String,
    pub kept: Vec<Guard>,
}

/// What of a repo stays as it is now, or with the rules of both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Guard {
    /// With the name that goes with it.
    Owner,
    /// Its current config can't be read, so it comes back without an owner.
    NoOwner,
    Archived,
    RequiredReviewers,
    ProtectedBranches,
    ProtectedTags,
    SignedCommits,
    BlobLimit,
}

impl fmt::Display for Guard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Guard::Owner => "its current owner and name",
            Guard::NoOwner => "no owner, as its current config can't be read",
            Guard::Archived => "archived",
            Guard::RequiredReviewers => "required reviewers",
            Guard::ProtectedBranches => "protected branches",
            Guard::ProtectedTags => "protected tags",
            Guard::SignedCommits => "branches that require signed commits",
            Guard::BlobLimit => "file size limit",
        })
    }
}

/// What is known of the repo now.
pub(super) enum Latest<'a> {
    /// Nothing, so the backup's word is the only one.
    Missing,
    Unreadable,
    Config(&'a RepoConfig),
}

fn union<T: Ord + Clone>(one: &BTreeSet<T>, other: &BTreeSet<T>) -> BTreeSet<T> {
    one.union(other).cloned().collect()
}

/// The stricter of two limits. One that can't be read refuses every push.
fn smallest(one: Option<&String>, other: Option<&String>) -> Option<String> {
    let bytes = |limit: &&String| parse_size(limit).unwrap_or(0);
    one.into_iter().chain(other).min_by_key(bytes).cloned()
}

fn namespace(config: &RepoConfig) -> Option<&str> {
    config.full_name.rsplit_once('/').map(|(namespace, _slug)| namespace)
}

/// `held`, of the backup, with the owner it has now and the rules of both.
pub(super) fn settle(held: &RepoConfig, latest: &Latest<'_>) -> (RepoConfig, Vec<Guard>) {
    let latest = match latest {
        Latest::Missing => return (held.clone(), Vec::new()),
        Latest::Unreadable => {
            let restored = RepoConfig {
                owner: None,
                // With no owner, it tells whose namespace the repo was made in, who
                // would own it.
                created_at: None,
                ..held.clone()
            };
            let told = held.owner.is_some().then_some(Guard::NoOwner);
            return (restored, told.into_iter().collect());
        }
        Latest::Config(latest) => latest,
    };
    let mut restored = RepoConfig {
        archived: held.archived || latest.archived,
        required_reviewers: union(&held.required_reviewers, &latest.required_reviewers),
        protected_branches: union(&held.protected_branches, &latest.protected_branches),
        protected_tags: union(&held.protected_tags, &latest.protected_tags),
        require_signed_commits: union(&held.require_signed_commits, &latest.require_signed_commits),
        lfs_max_blob_size: smallest(held.lfs_max_blob_size.as_ref(), latest.lfs_max_blob_size.as_ref()),
        ..held.clone()
    };
    for (name, uid) in &latest.required_reviewer_uids {
        restored.required_reviewer_uids.insert(name.clone(), uid.clone());
    }
    let moved = held.owner != latest.owner || namespace(held) != namespace(latest);
    if moved {
        restored.owner.clone_from(&latest.owner);
        restored.full_name.clone_from(&latest.full_name);
    }
    let kept = [
        (Guard::Owner, moved),
        (Guard::Archived, restored.archived != held.archived),
        (
            Guard::RequiredReviewers,
            restored.required_reviewers != held.required_reviewers
                || restored.required_reviewer_uids != held.required_reviewer_uids,
        ),
        (
            Guard::ProtectedBranches,
            restored.protected_branches != held.protected_branches,
        ),
        (Guard::ProtectedTags, restored.protected_tags != held.protected_tags),
        (
            Guard::SignedCommits,
            restored.require_signed_commits != held.require_signed_commits,
        ),
        (Guard::BlobLimit, restored.lfs_max_blob_size != held.lfs_max_blob_size),
    ];
    let kept = kept.into_iter().filter_map(|(guard, is)| is.then_some(guard));
    (restored, kept.collect())
}

//! The rules of a repo changed several at once, in one write: for a client that
//! sends lists, where the settings forms save one comma-separated field each.

use super::conf::normalize_topic;
use super::protection::{can_approve, first_missing, reviewer_uids};
use crate::app::{AppContext, ResolvedRepo};
use crate::auth::access;
use crate::storage::entities::RepoConfig;
use anyhow::Result;
use gitquarry_i18n::Locale;
use gitquarry_i18n::shared::repo::{invalid_assignee, not_a_branch, not_a_tag};
use std::collections::BTreeSet;

/// Bounds what one request makes the server look up and the config hold.
const MAX_NAMES: usize = 1000;

/// As long as `validate` lets the name of a branch or a tag be.
const MAX_NAME_LEN: usize = 255;

const MAX_SIZE_LEN: usize = 32;

/// The rules to change; `None` leaves one as it is, and a list takes the place of
/// the whole one stored.
pub(crate) struct RulesPatch {
    pub topics: Option<BTreeSet<String>>,
    pub is_template: Option<bool>,
    /// In `mirror::gc::parse_size` syntax; `""` takes the limit off.
    pub lfs_max_blob_size: Option<String>,
    pub protected_branches: Option<BTreeSet<String>>,
    pub protected_tags: Option<BTreeSet<String>>,
    pub require_signed_commits: Option<BTreeSet<String>>,
    pub required_reviewers: Option<BTreeSet<String>>,
}

/// Why one rule can't be what was asked, for whoever asked.
pub(crate) struct RuleRefused {
    pub field: &'static str,
    pub message: String,
}

fn refused(field: &'static str, message: impl Into<String>) -> RuleRefused {
    RuleRefused {
        field,
        message: message.into(),
    }
}

/// `current` with `patch` over it, for the caller to store at the etag it read
/// `current` with. Writes nothing.
///
/// A branch, a tag or a reviewer that `patch` adds has to qualify as in the
/// settings forms. One already in the list may stay whatever has become of it, or
/// no other could be added without giving up its protection.
///
/// # Errors
///
/// A storage failure; the inner one is what `patch` got wrong.
pub(crate) async fn checked_rules(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    current: &RepoConfig,
    patch: RulesPatch,
) -> Result<Result<RepoConfig, RuleRefused>> {
    let mut config = current.clone();
    if let Some(is_template) = patch.is_template {
        config.is_template = is_template;
    }
    if let Some(topics) = patch.topics {
        if let Err(refused) = check_topics(&topics) {
            return Ok(Err(refused));
        }
        config.topics = topics;
    }
    if let Some(size) = patch.lfs_max_blob_size {
        config.lfs_max_blob_size = match checked_size(&size) {
            Ok(size) => size,
            Err(refused) => return Ok(Err(refused)),
        };
    }
    for (field, asked, stored, prefix, missing) in [
        (
            "protected_branches",
            patch.protected_branches,
            &mut config.protected_branches,
            "refs/heads/",
            not_a_branch as fn(Locale, &str) -> String,
        ),
        (
            "protected_tags",
            patch.protected_tags,
            &mut config.protected_tags,
            "refs/tags/",
            not_a_tag,
        ),
        (
            "require_signed_commits",
            patch.require_signed_commits,
            &mut config.require_signed_commits,
            "refs/heads/",
            not_a_branch,
        ),
    ] {
        let Some(asked) = asked else { continue };
        let added = match added(field, &asked, stored) {
            Ok(added) => added,
            Err(refused) => return Ok(Err(refused)),
        };
        if !added.is_empty()
            && let Some(name) = first_missing(resolved, prefix, &added).await?
        {
            return Ok(Err(refused(field, missing(Locale::DEFAULT, name))));
        }
        *stored = asked;
    }
    if let Some(asked) = patch.required_reviewers {
        let field = "required_reviewers";
        let added = match added(field, &asked, &config.required_reviewers) {
            Ok(added) => added,
            Err(refused) => return Ok(Err(refused)),
        };
        for username in &added {
            if access::validate_username(username).is_err()
                || !can_approve(ctx, &config.full_name, &resolved.uid, username).await?
            {
                return Ok(Err(refused(field, invalid_assignee(Locale::DEFAULT, username))));
            }
        }
        config.required_reviewer_uids = reviewer_uids(ctx, &config, &asked).await?;
        config.required_reviewers = asked;
    }
    Ok(Ok(config))
}

/// Stricter than the form, which drops what it can't keep: a program that sent
/// it would take it for saved.
fn check_topics(topics: &BTreeSet<String>) -> Result<(), RuleRefused> {
    let field = "topics";
    check_count(field, topics)?;
    if topics
        .iter()
        .any(|topic| normalize_topic(topic).as_ref() != Some(topic))
    {
        return Err(refused(field, "a topic is 1 to 32 lowercase letters, digits and `-`"));
    }
    Ok(())
}

fn checked_size(size: &str) -> Result<Option<String>, RuleRefused> {
    if size.is_empty() {
        return Ok(None);
    }
    if size.len() > MAX_SIZE_LEN || crate::mirror::gc::parse_size(size).is_err() {
        return Err(refused(
            "lfs_max_blob_size",
            "a size is a whole number and `B`, `K`, `M` or `G`, such as `50M`",
        ));
    }
    Ok(Some(size.trim().to_string()))
}

fn check_count(field: &'static str, names: &BTreeSet<String>) -> Result<(), RuleRefused> {
    if names.len() > MAX_NAMES {
        return Err(refused(field, format!("at most {MAX_NAMES}")));
    }
    Ok(())
}

/// The names of `asked` that `stored` doesn't have, none of them one that the
/// settings forms would read as several.
fn added(
    field: &'static str,
    asked: &BTreeSet<String>,
    stored: &BTreeSet<String>,
) -> Result<BTreeSet<String>, RuleRefused> {
    check_count(field, asked)?;
    let added: BTreeSet<String> = asked.difference(stored).cloned().collect();
    let is_name = |name: &String| {
        !name.is_empty() && name.len() <= MAX_NAME_LEN && !name.contains(|c: char| c == ',' || c.is_control())
    };
    if !added.iter().all(is_name) {
        return Err(refused(
            field,
            format!("a name is 1 to {MAX_NAME_LEN} bytes, with no comma or control character"),
        ));
    }
    Ok(added)
}

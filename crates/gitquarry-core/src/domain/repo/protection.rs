//! Protected refs, required signatures and required reviewers.

use crate::app::{AppContext, ResolvedRepo};
use crate::auth::access;
use crate::storage::entities::RepoConfig;
use crate::storage::uid::Uid;
use crate::storage::{self, Cas};
use anyhow::{Result, bail};
use std::collections::BTreeSet;

pub fn parse_csv_field(s: &str) -> BTreeSet<String> {
    s.split(',')
        .map(|b| b.trim().to_string())
        .filter(|b| !b.is_empty())
        .collect()
}

/// Protected branches reject force-push/delete and gate direct pushes to
/// owners-only — see `mirror::hook::can_push_protected` for the actual
/// enforcement, this only edits which branches count. `raw_csv` is
/// comma-separated; each name is checked against the repo's actual
/// branches so a typo can't silently "protect" one that doesn't exist.
/// Returns the parsed set alongside the CAS result so the caller can build
/// an audit-log detail string without a second fetch.
pub async fn set_protected_branches(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    raw_csv: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<(Cas, BTreeSet<String>)> {
    let (mut config, etag) = resolved.remote.get_repo_config().await?;
    let (manifest, _etag) = resolved.remote.store().get_manifest().await?;
    let valid: BTreeSet<&str> = manifest
        .refs
        .keys()
        .filter_map(|r| r.strip_prefix("refs/heads/"))
        .collect();
    let requested = parse_csv_field(raw_csv);
    for branch in &requested {
        if !valid.contains(branch.as_str()) {
            bail!("{}", gitquarry_i18n::shared::repo::not_a_branch(locale, branch));
        }
    }
    config.protected_branches = requested.clone();
    let cas = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await?;
    Ok((cas, requested))
}

/// Same shape as [`set_protected_branches`] — a branch requiring GPG-signed
/// commits (enforced at `mirror::hook`, see `RepoConfig::require_signed_commits`'s
/// own doc comment) is an independent set from `protected_branches`, not a
/// modifier on it: a branch can be one, both, or neither.
pub async fn set_require_signed_commits(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    raw_csv: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<(Cas, BTreeSet<String>)> {
    let (mut config, etag) = resolved.remote.get_repo_config().await?;
    let (manifest, _etag) = resolved.remote.store().get_manifest().await?;
    let valid: BTreeSet<&str> = manifest
        .refs
        .keys()
        .filter_map(|r| r.strip_prefix("refs/heads/"))
        .collect();
    let requested = parse_csv_field(raw_csv);
    for branch in &requested {
        if !valid.contains(branch.as_str()) {
            bail!("{}", gitquarry_i18n::shared::repo::not_a_branch(locale, branch));
        }
    }
    config.require_signed_commits = requested.clone();
    let cas = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await?;
    Ok((cas, requested))
}

/// Same idea as [`set_protected_branches`] but for tags — a tag is never
/// fast-forwarded, so once protected any move at all is rejected, not just
/// a non-ancestor one (see `mirror::hook::check_protected`'s
/// `allow_fast_forward`).
pub async fn set_protected_tags(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    raw_csv: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<(Cas, BTreeSet<String>)> {
    let (mut config, etag) = resolved.remote.get_repo_config().await?;
    let (manifest, _etag) = resolved.remote.store().get_manifest().await?;
    let valid: BTreeSet<&str> = manifest
        .refs
        .keys()
        .filter_map(|r| r.strip_prefix("refs/tags/"))
        .collect();
    let requested = parse_csv_field(raw_csv);
    for tag in &requested {
        if !valid.contains(tag.as_str()) {
            bail!("{}", gitquarry_i18n::shared::repo::not_a_tag(locale, tag));
        }
    }
    config.protected_tags = requested.clone();
    let cas = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await?;
    Ok((cas, requested))
}

/// Whether `username` names an account holding a grant on the repo
/// (`full_name`, `uid`). Callers that take a typed name (assignee, reviewer)
/// reject on `false` with one message, so a nonexistent account and an
/// existing one with no stake in the repo are indistinguishable and the
/// field can't be used to enumerate accounts.
pub(crate) async fn holds_grant(ctx: &AppContext, full_name: &str, uid: &Uid, username: &str) -> Result<bool> {
    let (user, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username).await?;
    match user {
        Some(user) => access::holds_repo_grant(ctx.backend().as_ref(), &ctx.cipher, &user, full_name, uid).await,
        None => Ok(false),
    }
}

/// [`holds_grant`] for someone asked to approve merges: whether their approval
/// would count ([`access::approval_counts`]).
pub(crate) async fn can_approve(ctx: &AppContext, full_name: &str, uid: &Uid, username: &str) -> Result<bool> {
    let (user, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username).await?;
    match user {
        Some(user) => access::approval_counts(ctx.backend().as_ref(), &ctx.cipher, &user, full_name, uid).await,
        None => Ok(false),
    }
}

/// The `required_reviewers` of `config` who hold no grant on the repo `uid`
/// any more, or only as guests, sorted. They still have to approve before a merge: dropping the
/// requirement here would let through what the repo's owner asked to have
/// reviewed. This is for telling whoever can edit the list that an approval by
/// a name on it doesn't count (on a private repo it can't even be given).
///
/// # Errors
///
/// When an account or the repo's group chain can't be read.
pub async fn required_reviewers_without_grant(
    ctx: &AppContext,
    uid: &Uid,
    config: &RepoConfig,
) -> Result<BTreeSet<String>> {
    let mut without = BTreeSet::new();
    for username in &config.required_reviewers {
        if !can_approve(ctx, &config.full_name, uid, username).await? {
            without.insert(username.clone());
        }
    }
    Ok(without)
}

/// Parses `"alice, bob, ..."`, hard-validating each name not already stored
/// is an account whose approval counts on the repo — unlike [`set_topics`](super::set_topics)'s
/// silently-drop-the-bad-token tolerance, a typo'd required reviewer would
/// make every future MR on this repo permanently unmergeable
/// (`domain::merge_request::missing_required_reviewers` has no way to know
/// "nobody by that name can ever satisfy this"), so this bails on the first
/// name that doesn't qualify and names it, same as `domain::issue::edit`'s
/// assignee validation. A stored name is kept even after losing its grant,
/// so that it can't block saving the rest of the list; it keeps blocking
/// merges until it is taken off (see [`required_reviewers_without_grant`]).
pub async fn set_required_reviewers(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    raw_csv: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<(Cas, BTreeSet<String>)> {
    let (mut config, etag) = resolved.remote.get_repo_config().await?;
    let mut required_reviewers = BTreeSet::new();
    for username in raw_csv.split(',').map(str::trim).filter(|n| !n.is_empty()) {
        if !config.required_reviewers.contains(username)
            && !can_approve(ctx, &config.full_name, &resolved.uid, username).await?
        {
            bail!("{}", gitquarry_i18n::shared::repo::invalid_assignee(locale, username));
        }
        required_reviewers.insert(username.to_string());
    }
    config.required_reviewers = required_reviewers.clone();
    let cas = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await?;
    Ok((cas, required_reviewers))
}

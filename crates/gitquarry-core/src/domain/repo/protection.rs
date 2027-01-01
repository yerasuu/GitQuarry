//! Protected refs, required signatures and required reviewers.

use crate::app::{AppContext, ResolvedRepo};
use crate::auth::access;
use crate::storage::entities::RepoConfig;
use crate::storage::uid::Uid;
use crate::storage::{self, Cas};
use anyhow::{Result, bail};
use std::collections::{BTreeMap, BTreeSet};

pub fn parse_csv_field(s: &str) -> BTreeSet<String> {
    s.split(',')
        .map(|b| b.trim().to_string())
        .filter(|b| !b.is_empty())
        .collect()
}

/// The first of `names` that isn't a ref of the repo under `prefix`.
pub(super) async fn first_missing<'a>(
    resolved: &ResolvedRepo,
    prefix: &str,
    names: &'a BTreeSet<String>,
) -> Result<Option<&'a String>> {
    let refs: Vec<String> = names.iter().map(|name| format!("{prefix}{name}")).collect();
    let (manifest, _etag) = resolved.remote.get_manifest_with(&refs).await?;
    let missing = names
        .iter()
        .zip(&refs)
        .find(|(_name, full)| !manifest.refs.contains_key(*full));
    Ok(missing.map(|(name, _full)| name))
}

/// Protected branches reject force-push/delete and gate direct pushes to
/// owners-only — see `mirror::RefActor` for the actual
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
    let requested = parse_csv_field(raw_csv);
    if let Some(branch) = first_missing(resolved, "refs/heads/", &requested).await? {
        bail!("{}", gitquarry_i18n::shared::repo::not_a_branch(locale, branch));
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
    let requested = parse_csv_field(raw_csv);
    if let Some(branch) = first_missing(resolved, "refs/heads/", &requested).await? {
        bail!("{}", gitquarry_i18n::shared::repo::not_a_branch(locale, branch));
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
    let requested = parse_csv_field(raw_csv);
    if let Some(tag) = first_missing(resolved, "refs/tags/", &requested).await? {
        bail!("{}", gitquarry_i18n::shared::repo::not_a_tag(locale, tag));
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

/// The account of each of `names`, for [`RepoConfig::required_reviewer_uids`]
/// of a `config` about to ask for them. One that `config` already has stays the
/// account it was: saving the list to change another name doesn't accept whoever
/// has taken this one.
///
/// # Errors
///
/// When an account can't be read.
pub(super) async fn reviewer_uids(
    ctx: &AppContext,
    config: &RepoConfig,
    names: &BTreeSet<String>,
) -> Result<BTreeMap<String, Uid>> {
    let mut uids = BTreeMap::new();
    for name in names {
        let uid = match config.required_reviewer_uids.get(name) {
            Some(uid) => Some(uid.clone()),
            None => access::get_user(ctx.latest_backend().as_ref(), &ctx.cipher, name)
                .await?
                .0
                .map(|user| user.uid),
        };
        uids.extend(uid.map(|uid| (name.clone(), uid)));
    }
    Ok(uids)
}

/// The `required_reviewers` of `config` whose name is now another account's
/// than the one asked for, so that its approval isn't the one required.
///
/// # Errors
///
/// When an account can't be read.
pub(crate) async fn replaced_reviewers(ctx: &AppContext, config: &RepoConfig) -> Result<BTreeSet<String>> {
    let backend = ctx.latest_backend();
    let mut replaced = BTreeSet::new();
    for (name, uid) in &config.required_reviewer_uids {
        if !config.required_reviewers.contains(name) {
            continue;
        }
        let (user, _etag) = access::get_user(backend.as_ref(), &ctx.cipher, name).await?;
        if user.is_some_and(|user| user.uid != *uid) {
            replaced.insert(name.clone());
        }
    }
    Ok(replaced)
}

/// The `required_reviewers` of `config` who hold no grant on the repo `uid`
/// any more, or only as guests, or whose name is now another account's, sorted. They still have to approve before a merge: dropping the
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
    let mut without = replaced_reviewers(ctx, config).await?;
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
    config.required_reviewer_uids = reviewer_uids(ctx, &config, &required_reviewers).await?;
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

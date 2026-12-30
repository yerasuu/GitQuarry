//! Forks and copies from a template.

use super::super::new_repo;
use crate::app::{AppContext, ResolvedRepo};
use crate::owner_quota::{self, HeldRoom};
use crate::repo_quota;
use crate::storage::entities::{OwnerRef, RepoConfig};
use crate::storage::remote::{Manifest, PACK_CATALOG_SUFFIX, PublishedReleases};
use crate::storage::uid::Uid;
use crate::storage::{self};
use anyhow::{Result, bail};
use gitquarry_wire::time::unix_secs;

/// Holds room in `owner`'s quota for a copy of the repo whose config is
/// `config`, to keep until the copy is stored. Only what the copy gets is
/// weighed: git, LFS and the assets of `releases`, not the source's drafts and
/// trash, which count for the source's owner alone.
///
/// # Errors
///
/// [`OverQuota`](crate::owner_quota::OverQuota), or a read failed.
pub(crate) async fn hold_copy_room<'a>(
    ctx: &'a AppContext,
    config: &RepoConfig,
    releases: &PublishedReleases,
    owner: &OwnerRef,
) -> Result<Option<HeldRoom<'a>>> {
    let incoming = config
        .pack_bytes
        .saturating_add(config.lfs_bytes)
        .saturating_add(releases.bytes);
    owner_quota::hold_room(ctx, owner, std::future::ready(Ok(incoming))).await
}

/// What a repo duplication ([`fork`]/[`create_from_template`], both built on
/// `Remote::copy_contents_to`) takes from its source: the git data, the LFS
/// objects its pointers name and the search index derived from it. Releases go
/// one by one ([`Remote::published_releases`](crate::storage::remote::Remote::published_releases)), because `releases/` also holds
/// what only the source's developers and managers may see.
///
/// A list of what is taken, not of what is left out, because what is left out
/// belongs to the source and its people, and a store added later must not
/// reach whoever may fork until someone decides that it should:
///
/// - `mirrors/`, `publish-mirrors/` and `webhooks/` hold *usable* secrets (a
///   forge credential, a signing key). A copy would let its owner push to the
///   source owner's forge, or repoint `remote_url` at a host of their own and
///   be sent the credential, since a blank token field keeps the stored one.
/// - `issues/`, `issue-index/`, `issue-links/`, `board/`, `milestones/` (the tracker's) and
///   `merges/` are the source's conversations. s3db also keeps an archived
///   copy of every deleted comment under them, which the source's own pages no
///   longer show.
/// - `release-trash/` lists the releases its people took down.
/// - `lfs-locks/`, `lfs-lock-paths/`, `publish/`, `publish-log/`,
///   `webhook-deliveries/` and `webhook-queue/` are state of something the copy
///   doesn't have.
pub(in crate::domain) const INHERITED_BY_A_COPY: [&str; 4] =
    ["objects/pack/", PACK_CATALOG_SUFFIX, "lfs/", "search-index/"];

/// The rest of [`fork`]/[`create_from_template`] once `new_config` is decided:
/// `false` if another create took the destination's name over meanwhile.
async fn store_copy(
    ctx: &AppContext,
    source: &ResolvedRepo,
    source_manifest: &Manifest,
    releases: PublishedReleases,
    dest: &ResolvedRepo,
    new_config: &RepoConfig,
    locale: gitquarry_i18n::Locale,
) -> Result<bool> {
    let copy = async {
        source
            .remote
            .copy_contents_to(&dest.remote, |suffix| {
                INHERITED_BY_A_COPY.iter().any(|prefix| suffix.starts_with(prefix)) || releases.lists_asset(suffix)
            })
            .await?;
        dest.remote.put_copied_releases(releases).await?;
        // The copy may have taken hours, and it is the manifest that shows it.
        source.remote.check_guard().await
    };
    new_repo::store(ctx, dest, new_config, source_manifest, locale, copy).await
}

/// The config of `source` that a copy starts from, past every cache: the copy
/// takes its visibility, which another process may have just closed.
///
/// # Errors
///
/// The repo is deleted, or its config can't be read.
async fn config_to_copy(source: &ResolvedRepo, locale: gitquarry_i18n::Locale) -> Result<RepoConfig> {
    let config = source.remote.get_repo_config_uncached().await?;
    if config.deleted_at.is_some() {
        bail!(
            "{}",
            gitquarry_i18n::shared::repo::repo_is_deleted(locale, &config.full_name)
        );
    }
    Ok(config)
}

/// The manifest a copy of `source` gets, read before its objects are listed
/// (see `Remote::copy_contents_to`).
async fn manifest_to_copy(source: &ResolvedRepo, locale: gitquarry_i18n::Locale) -> Result<Manifest> {
    if !source.remote.exists().await? {
        bail!("{}", gitquarry_i18n::shared::repo::copy_seems_to_have_failed(locale));
    }
    source.remote.store().get_manifest_uncached().await
}

/// Duplicates `source` into a brand-new repo under `dest_owner`, uid and
/// all — `copy_contents_to` (a genuine duplication, unlike [`rename`](super::rename())'s
/// metadata-only move) plus a fresh `RepoConfig` (`forked_from` set to the
/// source's uid, counters reset, `archived`/protections *not* inherited —
/// a fork of an archived repo isn't itself read-only, and branch/tag
/// protection is the new owner's own call to make). Bumps the source's own
/// `fork_count`. `None` if `dest_full_name` is already claimed by a live
/// repo or one being created, or another create took it over during the copy. Same-bucket only —
/// federation layer 2's cross-instance equivalent is
/// [`crate::domain::remote_fork::seed_from_remote`], kept in its own
/// module rather than here since it seeds from a peer-synced mirror instead
/// of this bucket's own `Remote::copy_contents_to`. The copy takes one of
/// `acting_username`'s [`crate::copy_slots`], waiting for it if it must. The
/// guard of `source`'s remote is asked once more when all of it is copied.
///
/// # Errors
///
/// [`TooManyRepos`](crate::repo_quota::TooManyRepos), [`crate::copy_slots::TooManyCopies`],
/// [`OverQuota`](crate::owner_quota::OverQuota), or the source can't be read or a write failed; nothing of the fork is left then, and its name is
/// free.
pub async fn fork(
    ctx: &AppContext,
    source: &ResolvedRepo,
    dest_full_name: &str,
    dest_display_name: Option<String>,
    dest_owner: OwnerRef,
    acting_username: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Option<ResolvedRepo>> {
    let copied = fork_counted(
        ctx,
        source,
        dest_full_name,
        dest_display_name,
        dest_owner,
        acting_username,
        locale,
    );
    repo_quota::within(ctx, dest_full_name, Box::pin(copied)).await
}

/// [`fork`], once the repo counts for its account.
async fn fork_counted(
    ctx: &AppContext,
    source: &ResolvedRepo,
    dest_full_name: &str,
    dest_display_name: Option<String>,
    dest_owner: OwnerRef,
    acting_username: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Option<ResolvedRepo>> {
    let Some(_held) = ctx.names_in_creation.hold(dest_full_name) else {
        return Ok(None);
    };
    // Before the source is read: what a wait for the slot leaves stale could be
    // its visibility.
    let _slot = ctx.copy_slots.take(acting_username).await?;
    let source_config = config_to_copy(source, locale).await?;
    let releases = source.remote.published_releases().await?;
    let _room = hold_copy_room(ctx, &source_config, &releases, &dest_owner).await?;
    let manifest = manifest_to_copy(source, locale).await?;
    let Some(dest) = ctx.create_repo(dest_full_name).await? else {
        return Ok(None);
    };

    let new_config = RepoConfig {
        uid: dest.uid.clone(),
        full_name: dest_full_name.to_string(),
        display_name: dest_display_name,
        description: source_config.description.clone(),
        owner: Some(dest_owner),
        visibility: source_config.visibility,
        archived: false,
        deleted_at: None,
        purge_started_at: None,
        created_at: Some(unix_secs()),
        updated_at: None,
        // A byte-for-byte copy landing right now is itself a content change
        // for the new repo, same as a push or a mirror sync would be.
        last_push: Some(unix_secs()),
        last_push_commits: None,
        last_push_branch: None,
        // A real byte-for-byte copy (`copy_contents_to`), unlike
        // `domain::remote_fork`'s peer-sync case — the new owner's quota
        // accounting should reflect what they actually just received, not
        // start at zero and undercount until the next push.
        pack_bytes: source_config.pack_bytes,
        lfs_bytes: source_config.lfs_bytes,
        required_reviewers: Default::default(),
        close_issues_on: Default::default(),
        is_template: false,
        protected_branches: Default::default(),
        protected_tags: Default::default(),
        require_signed_commits: Default::default(),
        lfs_max_blob_size: Default::default(),
        topics: source_config.topics.clone(),
        forked_from: Some(source.uid.clone()),
        forked_from_peer: None,
        fork_count: 0,
        star_count: 0,
        watcher_count: 0,
        // A local fork copies the source's git data directly (just above),
        // so its language mix is identical at fork time -- no need to wait
        // for this fork's own first push to know it, unlike
        // `domain::remote_fork` (copying from a peer, no local guarantee
        // the source's own cached value is even trustworthy).
        primary_language: source_config.primary_language.clone(),
        // Same reasoning as `topics`/`primary_language` just above: a local
        // fork copies the source's git data directly, so inheriting its
        // label vocabulary is safe (unlike `domain::remote_fork`, where the
        // peer's label names have no guaranteed local meaning).
        labels: source_config.labels.clone(),
        workflow_states: source_config.workflow_states.clone(),
        issue_priorities: source_config.issue_priorities.clone(),
        issue_kinds: source_config.issue_kinds.clone(),
    };
    if !store_copy(ctx, source, &manifest, releases, &dest, &new_config, locale).await? {
        return Ok(None);
    }
    bump_fork_count(ctx, &source.uid).await;
    Ok(Some(dest))
}

/// Best-effort +1 on the source repo's own `fork_count` — read/modify/CAS-
/// write. A lost race under a concurrent fork just undercounts by one (see
/// the field's own doc comment); not worth a retry loop for a display
/// counter.
async fn bump_fork_count(ctx: &AppContext, source_uid: &Uid) {
    let Ok((mut config, etag)) =
        storage::settings::get_repo_config(ctx.backend().as_ref(), source_uid.as_str(), &ctx.cipher).await
    else {
        return;
    };
    config.fork_count += 1;
    let _ = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        source_uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await;
}

/// Duplicates `source` into a brand-new, fully independent repo — same
/// `Remote::copy_contents_to` mechanism [`fork`] uses, but with no `forked_from`
/// link and no `fork_count` bump: this repo's history starts here, it was
/// never "forked from" `source` in any sense a reader would expect that
/// label to mean. `Err` if `source` isn't marked [`RepoConfig::is_template`]
/// — creating from an arbitrary repo nobody opted into offering as a
/// starting point isn't what this is for (use [`fork`] instead). `None` if
/// `dest_full_name` is already claimed by a live repo, or another create took
/// it over during the copy. Takes a copy slot, asks the guard of `source`, is weighed against `dest_owner`'s
/// quotas, and leaves nothing behind when it fails, as [`fork`] does.
pub async fn create_from_template(
    ctx: &AppContext,
    source: &ResolvedRepo,
    dest_full_name: &str,
    dest_display_name: Option<String>,
    dest_owner: OwnerRef,
    acting_username: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Option<ResolvedRepo>> {
    let copied = from_template_counted(
        ctx,
        source,
        dest_full_name,
        dest_display_name,
        dest_owner,
        acting_username,
        locale,
    );
    repo_quota::within(ctx, dest_full_name, Box::pin(copied)).await
}

/// [`create_from_template`], once the repo counts for its account.
async fn from_template_counted(
    ctx: &AppContext,
    source: &ResolvedRepo,
    dest_full_name: &str,
    dest_display_name: Option<String>,
    dest_owner: OwnerRef,
    acting_username: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Option<ResolvedRepo>> {
    let Some(_held) = ctx.names_in_creation.hold(dest_full_name) else {
        return Ok(None);
    };
    let _slot = ctx.copy_slots.take(acting_username).await?;
    let source_config = config_to_copy(source, locale).await?;
    if !source_config.is_template {
        bail!("{}", gitquarry_i18n::shared::repo::repo_not_a_template(locale));
    }
    let releases = source.remote.published_releases().await?;
    let _room = hold_copy_room(ctx, &source_config, &releases, &dest_owner).await?;
    let manifest = manifest_to_copy(source, locale).await?;
    let Some(dest) = ctx.create_repo(dest_full_name).await? else {
        return Ok(None);
    };

    let new_config = RepoConfig {
        uid: dest.uid.clone(),
        full_name: dest_full_name.to_string(),
        display_name: dest_display_name,
        description: source_config.description.clone(),
        owner: Some(dest_owner),
        visibility: source_config.visibility,
        archived: false,
        deleted_at: None,
        purge_started_at: None,
        created_at: Some(unix_secs()),
        updated_at: None,
        // Same reasoning as `fork`'s own doc comment on this field: a
        // byte-for-byte copy landing right now is itself a content change.
        last_push: Some(unix_secs()),
        last_push_commits: None,
        last_push_branch: None,
        // Same reasoning as `fork`'s own doc comment on this field: a real
        // byte-for-byte copy, so the new owner's quota should reflect it
        // from the start.
        pack_bytes: source_config.pack_bytes,
        lfs_bytes: source_config.lfs_bytes,
        required_reviewers: Default::default(),
        close_issues_on: Default::default(),
        is_template: false,
        protected_branches: Default::default(),
        protected_tags: Default::default(),
        require_signed_commits: Default::default(),
        lfs_max_blob_size: Default::default(),
        topics: source_config.topics.clone(),
        forked_from: None,
        forked_from_peer: None,
        fork_count: 0,
        star_count: 0,
        watcher_count: 0,
        primary_language: source_config.primary_language.clone(),
        labels: source_config.labels.clone(),
        workflow_states: source_config.workflow_states.clone(),
        issue_priorities: source_config.issue_priorities.clone(),
        issue_kinds: source_config.issue_kinds.clone(),
    };
    if !store_copy(ctx, source, &manifest, releases, &dest, &new_config, locale).await? {
        return Ok(None);
    }
    Ok(Some(dest))
}

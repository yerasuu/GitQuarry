//! Seeds a brand-new repo in this bucket from a *remote* gitquarry
//! instance's repo — the git/storage mechanic half of federation layer 2's
//! fork (`docs/federation-binary-split-concept.md` section 2), split out of
//! the old `federation::domain::fork::fork_from_peer` so it no longer needs
//! a `federation::entities::Peer` in scope: after the core/federation
//! binary split, `gitquarry-federation` is the one that knows about
//! `Peer`/link state, and it calls `POST /_internal/repos/fork-from-remote`
//! with just the two strings this needs to actually do the work
//! (`source_git_base_url`, `source_repo_name`) plus `peer_label` for
//! provenance. Same `domain`/`web` boundary [`crate::domain::repo`]'s doc
//! comment describes: transport-agnostic, `anyhow::Result`, no CSRF/
//! session/audit concerns.

use crate::app::{AppContext, ResolvedRepo};
use crate::git::PackFiles;
use crate::storage;
use crate::storage::Cas;
use crate::storage::entities::{OwnerRef, PeerOrigin, RepoConfig, Visibility};
use crate::storage::remote::Manifest;
use anyhow::{Context, Result, bail};
use tracing::warn;

pub struct SeedFromRemote<'a> {
    pub source_git_base_url: &'a str,
    pub source_repo_name: &'a str,
    pub dest_full_name: &'a str,
    pub dest_owner: OwnerRef,
    pub description: Option<String>,
    pub peer_label: &'a str,
}

/// The source has no refs, so there is nothing to copy: a fork of it would be
/// an empty public repo that never fills, since a fork isn't kept in sync.
#[derive(Debug)]
pub struct EmptySource;

impl std::fmt::Display for EmptySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the peer's repo is empty, there is nothing to fork yet")
    }
}

impl std::error::Error for EmptySource {}

/// `None` if `dest_full_name` is already claimed by a live repo.
/// `description` is whatever the caller already had cached — best-effort,
/// never re-fetched here; this function only touches git content plus this
/// bucket's own storage, never the peer's HTTP API again. Always
/// `Visibility::Public`: nothing federation layers 1-2 expose is ever
/// anything else, so there's no other source visibility to inherit the way
/// `domain::repo::fork` inherits one.
///
/// # Errors
///
/// [`EmptySource`], a failed fetch
/// ([`AppContext::open_remote_mirror_at`]), or a failed write; what was
/// written of the new repo is removed then, and its name is free again.
pub async fn seed_from_remote(
    ctx: &AppContext,
    seed: SeedFromRemote<'_>,
    locale: gitquarry_i18n::Locale,
) -> Result<Option<ResolvedRepo>> {
    let SeedFromRemote {
        source_git_base_url,
        source_repo_name,
        dest_full_name,
        dest_owner,
        description,
        peer_label,
    } = seed;
    let mirror = ctx
        .open_remote_mirror_at(peer_label, source_git_base_url, source_repo_name)
        .await?;
    let refs = crate::git::browse::list_refs_detailed(&mirror.path, "refs/").await?;
    if refs.is_empty() {
        return Err(EmptySource.into());
    }
    let head = crate::git::browse::resolve_head(&mirror.path)
        .await?
        .filter(|h| refs.iter().any(|r| &r.name == h));
    let manifest = Manifest {
        refs: refs.into_iter().map(|r| (r.name, r.sha)).collect(),
        head,
    };
    let pack_dir = crate::git::scratch_dir(&mirror.path)?;
    let pack = crate::git::pack_all_objects(&mirror.path, pack_dir.path())
        .await?
        .with_context(|| format!("{source_repo_name} of {peer_label} has refs but no objects"))?;

    // Claimed only now because another create of the same name may take it
    // over until the manifest is written (`AppContext::create_repo`), and
    // packing a large repo takes minutes.
    let Some(dest) = ctx.create_repo(dest_full_name).await? else {
        return Ok(None);
    };
    let new_config = RepoConfig {
        uid: dest.uid.clone(),
        full_name: dest_full_name.to_string(),
        display_name: None,
        description,
        owner: Some(dest_owner),
        visibility: Visibility::Public,
        archived: false,
        deleted_at: None,
        purge_started_at: None,
        created_at: Some(super::repo::now_secs()),
        updated_at: None,
        last_push: None,
        last_push_commits: None,
        last_push_branch: None,
        pack_bytes: 0,
        lfs_bytes: 0,
        required_reviewers: Default::default(),
        close_issues_on: Default::default(),
        is_template: false,
        protected_branches: Default::default(),
        protected_tags: Default::default(),
        require_signed_commits: Default::default(),
        lfs_max_blob_size: Default::default(),
        topics: Default::default(),
        forked_from: None,
        forked_from_peer: Some(PeerOrigin {
            peer: peer_label.to_string(),
            repo: source_repo_name.to_string(),
        }),
        fork_count: 0,
        star_count: 0,
        watcher_count: 0,
        primary_language: None,
        labels: Vec::new(),
        workflow_states: Vec::new(),
        issue_priorities: Vec::new(),
        issue_kinds: Vec::new(),
    };
    if let Err(e) = store_seed(ctx, &dest, &pack, &new_config, &manifest, locale).await {
        discard_failed_seed(ctx, &dest, dest_full_name).await;
        return Err(e);
    }
    if let Some(owner) = &new_config.owner {
        storage::settings::add_owner_index(ctx.backend().as_ref(), &ctx.cipher, owner, &dest.uid).await;
    }
    storage::settings::set_visible_index(ctx.backend().as_ref(), &ctx.cipher, &dest.uid, true).await;

    Ok(Some(dest))
}

/// The manifest goes last: it is what makes a repo exist, and one without its
/// config reads as a live repo with default settings and no owner.
async fn store_seed(
    ctx: &AppContext,
    dest: &ResolvedRepo,
    pack: &PackFiles,
    config: &RepoConfig,
    manifest: &Manifest,
    locale: gitquarry_i18n::Locale,
) -> Result<()> {
    dest.remote
        .upload_pack(&pack.base_name, &pack.pack_path, &pack.idx_path)
        .await?;
    // Both create-only: `dest` was minted by this call, so anything already
    // there isn't this fork's.
    let backend = ctx.backend();
    if storage::settings::put_repo_config(backend.as_ref(), dest.uid.as_str(), config, None, &ctx.cipher).await?
        == Cas::Conflict
        || dest.remote.put_manifest(manifest, None).await? == Cas::Conflict
    {
        bail!("{}", gitquarry_i18n::shared::repo::copy_seems_to_have_failed(locale));
    }
    Ok(())
}

/// Best-effort: the caller reports what made the seed fail, not this.
async fn discard_failed_seed(ctx: &AppContext, dest: &ResolvedRepo, dest_full_name: &str) {
    if let Err(e) = dest.remote.delete_all().await {
        warn!(repo = %dest.uid, error = %format!("{e:#}"), "couldn't remove what a failed fork uploaded");
        return;
    }
    // Without a manifest the name was free for another create to take over.
    if let Ok(Some(claimed)) = ctx.resolve_repo(dest_full_name).await
        && claimed.uid == dest.uid
    {
        storage::settings::release_repo_name(ctx.backend().as_ref(), dest_full_name).await;
    }
}

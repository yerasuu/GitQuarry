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
use crate::auth::access;
use crate::storage::entities::{OwnerRef, PeerOrigin, RepoConfig, Visibility};
use crate::storage::remote::Manifest;
use anyhow::{Context, Result};

pub struct SeedFromRemote<'a> {
    pub source_git_base_url: &'a str,
    pub source_repo_name: &'a str,
    pub dest_full_name: &'a str,
    pub dest_owner: OwnerRef,
    pub description: Option<String>,
    pub peer_label: &'a str,
    /// Whose [`crate::copy_slots`] the fork counts against.
    pub acting_username: &'a str,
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

/// The copy doesn't fit in what is left of its owner's storage quota.
#[derive(Debug)]
pub struct ForkOverQuota {
    pub used: u64,
    pub limit: u64,
}

impl std::fmt::Display for ForkOverQuota {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the fork doesn't fit in its owner's storage quota ({} of {} bytes used)",
            self.used, self.limit
        )
    }
}

impl std::error::Error for ForkOverQuota {}

/// The pack is weighed against the room left, not only the push gate's
/// "already over", as its size is known before anything is stored.
async fn check_fits(ctx: &AppContext, owner: &OwnerRef, pack_bytes: u64) -> Result<()> {
    let backend = ctx.backend();
    let Some(limit) = access::quota_limit(backend.as_ref(), &ctx.cipher, owner).await? else {
        return Ok(());
    };
    let used = crate::storage::settings::sum_owner_repo_bytes(backend.as_ref(), &ctx.cipher, owner).await?;
    if used.saturating_add(pack_bytes) > limit {
        return Err(ForkOverQuota { used, limit }.into());
    }
    Ok(())
}

/// `None` if `dest_full_name` is already claimed by a live repo or one being
/// created, or another create took it over before this one finished.
/// `description` is whatever the caller already had cached — best-effort,
/// never re-fetched here; this function only touches git content plus this
/// bucket's own storage, never the peer's HTTP API again. Always
/// `Visibility::Public`: nothing federation layers 1-2 expose is ever
/// anything else, so there's no other source visibility to inherit the way
/// `domain::repo::fork` inherits one.
///
/// # Errors
///
/// [`EmptySource`], [`ForkOverQuota`],
/// [`crate::copy_slots::TooManyCopies`], a failed fetch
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
        acting_username,
    } = seed;
    // From before the fetch: a second try would otherwise fetch and pack the
    // same repo again beside the first.
    let Some(_held) = ctx.names_in_creation.hold(dest_full_name) else {
        return Ok(None);
    };
    // An owner with no room at all is refused before the peer is asked for
    // anything: the fetch alone may cost a gigabyte here.
    if let Some((used, limit)) = access::check_quota(ctx.backend().as_ref(), &ctx.cipher, Some(&dest_owner)).await? {
        return Err(ForkOverQuota { used, limit }.into());
    }
    let _slot = ctx.copy_slots.take(acting_username).await?;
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
    let pack_bytes = tokio::fs::metadata(&pack.pack_path).await?.len();
    check_fits(ctx, &dest_owner, pack_bytes).await?;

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
        pack_bytes,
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
    let upload = dest
        .remote
        .upload_pack(&pack.base_name, &pack.pack_path, &pack.idx_path);
    let stored = super::new_repo::store(ctx, &dest, &new_config, &manifest, locale, upload).await?;
    Ok(stored.then_some(dest))
}

//! Manifest writes made from the web UI and the API: default branch, tags and branches.

use crate::app::ResolvedRepo;
use crate::domain::release::{check_protection, refuse_archived, require_unarchived};
use crate::mirror::RefActor;
use crate::storage::remote::Remote;
use crate::storage::uid::Uid;
use crate::storage::uncached::latest;
use crate::storage::{self, Cas};
use anyhow::{Context, Result, bail};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

/// How many times a web-UI manifest write (default branch, tags, branch
/// deletion, MR merge) re-reads and re-puts after a CAS conflict before
/// giving the race up to the other writer — one retry usually clears the
/// 30 s settings cache staleness (kb #213).
const MANIFEST_MAX_ATTEMPTS: u32 = 4;

/// [`set_default_branch`] refused because the repo has no such branch. Displays
/// in the locale of the request it refused.
#[derive(Debug)]
pub struct NotABranch {
    branch: String,
    locale: gitquarry_i18n::Locale,
}

impl std::fmt::Display for NotABranch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&gitquarry_i18n::shared::repo::not_a_branch(self.locale, &self.branch))
    }
}

impl std::error::Error for NotABranch {}

/// The default branch isn't cosmetic metadata: it's `Manifest::head` (not
/// `RepoConfig` at all), the same field `mirror::sync_bare_repo_from_s3`
/// sets a mirror's actual `HEAD` symref from — `git clone`/`ls-remote` over
/// any transport see the new default too, not just the web UI.
///
/// # Errors
///
/// [`NotABranch`], or [`crate::domain::release::RejectionKind::Archived`] if the
/// repo is archived.
pub async fn set_default_branch(resolved: &ResolvedRepo, branch: &str, locale: gitquarry_i18n::Locale) -> Result<Cas> {
    require_unarchived(resolved, locale).await?;
    let target = format!("refs/heads/{branch}");
    for attempt in 1..=MANIFEST_MAX_ATTEMPTS {
        let (mut manifest, etag) = resolved.remote.get_manifest_with([&target]).await?;
        if !manifest.refs.contains_key(&target) {
            return Err(NotABranch {
                branch: branch.to_string(),
                locale,
            }
            .into());
        }
        manifest.head = Some(target.clone());
        match resolved.remote.store().put_manifest(&manifest, etag.as_deref()).await? {
            Cas::Ok => return Ok(Cas::Ok),
            // A push since the read (often just the 30 s settings cache,
            // kb #213) evicts the key, so one fresh read suffices.
            Cas::Conflict if attempt < MANIFEST_MAX_ATTEMPTS => storage::cas_retry_backoff(attempt).await,
            Cas::Conflict => return Ok(Cas::Conflict),
        }
    }
    unreachable!("attempt loop always returns")
}

/// Whether `actor` may create `tag`, as [`create_tag`] asks, writing nothing.
///
/// # Errors
///
/// A [`crate::domain::release::Rejection`] when the repo is archived or `tag`
/// is protected and `actor` isn't let push it.
pub(crate) async fn check_new_tag(
    remote: &Remote,
    tag: &str,
    actor: &RefActor,
    locale: gitquarry_i18n::Locale,
) -> Result<()> {
    let (backend, cipher) = remote.bucket();
    // One view for the config and the records it is judged by, past the caches:
    // another process may have protected the tag or lowered the token.
    let backend = latest(Arc::clone(backend));
    let (config, _etag) = storage::settings::get_repo_config(backend.as_ref(), remote.repo_uid(), cipher).await?;
    refuse_archived(&config, locale)?;
    if !config.protected_tags.contains(tag) {
        return Ok(());
    }
    let repo_uid = Uid::from(remote.repo_uid().to_string());
    let protection = actor
        .on_protected(backend.as_ref(), cipher, &repo_uid, config.owner.as_ref())
        .await?;
    check_protection(protection, tag, locale)
}

/// `Err` if `tag` already names a ref (branch or tag) in this repo — no
/// silent overwrite of someone else's ref from the web UI.
///
/// `git_dir` is the repo's mirror, which the caller keeps open until this
/// returns. What `sha` adds to the refs of the manifest is uploaded from it
/// before each attempt: with the branch that reached `sha` gone, a repack may
/// have dropped its objects from the bucket since the caller resolved it.
///
/// # Errors
///
/// A [`crate::domain::release::Rejection`] when the repo is archived, when
/// `tag` is protected and `actor` isn't let push it, when another tag's name
/// leaves no room for `tag` (no mirror could hold both, so none would sync
/// again), or when `git_dir` lacks `sha` or part of its
/// history. Or the repo was purged meanwhile, and nothing of the tag stays in
/// the bucket.
pub async fn create_tag(
    resolved: &ResolvedRepo,
    git_dir: &Path,
    tag: &str,
    sha: &str,
    actor: &RefActor,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    check_new_tag(&resolved.remote, tag, actor, locale).await?;
    let store = resolved.remote.store();
    let mut uploaded = BTreeSet::new();
    let created = write_tag(&resolved.remote, git_dir, tag, sha, actor, locale, &mut uploaded).await;
    if store.purged_meanwhile(&uploaded).await {
        bail!("{}", gitquarry_i18n::shared::repo::repo_purged_meanwhile(locale));
    }
    created
}

/// [`create_tag`] without its last look for a purge. Every pack that may have
/// reached the bucket is in `uploaded`, also on an error.
async fn write_tag(
    remote: &Remote,
    git_dir: &Path,
    tag: &str,
    sha: &str,
    actor: &RefActor,
    locale: gitquarry_i18n::Locale,
    uploaded: &mut BTreeSet<String>,
) -> Result<Cas> {
    let store = remote.store();
    let target = format!("refs/tags/{tag}");
    for attempt in 1..=MANIFEST_MAX_ATTEMPTS {
        let (mut manifest, etag) = remote.get_latest_manifest().await?;
        // A manifest written now would bring a purged repo back without a config.
        if etag.is_none() && (store.discard_if_purged(uploaded).await? || attempt > 1) {
            bail!("{}", gitquarry_i18n::shared::repo::repo_purged_meanwhile(locale));
        }
        if let Some(current) = manifest.refs.get(&target) {
            // The S3 client resends a request whose response was lost, so a
            // write that landed can still answer `Conflict`.
            if attempt > 1 && current == sha {
                return Ok(Cas::Ok);
            }
            bail!("{}", gitquarry_i18n::shared::repo::tag_already_exists(locale, tag));
        }
        crate::domain::release::check_tag_fits(&manifest, tag, locale)?;
        if !crate::git::objects_complete(git_dir, sha).await? {
            return Err(crate::domain::release::not_a_commit(sha, locale));
        }
        crate::mirror::upload_new_objects(&store, git_dir, &manifest, [sha], uploaded).await?;
        // Again after the upload, as `mirror::receive` does: it can take hours.
        check_new_tag(remote, tag, actor, locale).await?;
        manifest.refs.insert(target.clone(), sha.to_string());
        match store.put_manifest(&manifest, etag.as_deref()).await? {
            Cas::Ok => return Ok(Cas::Ok),
            Cas::Conflict if attempt < MANIFEST_MAX_ATTEMPTS => storage::cas_retry_backoff(attempt).await,
            Cas::Conflict => return Ok(Cas::Conflict),
        }
    }
    unreachable!("attempt loop always returns")
}

/// [`delete_tag`] refused because `releases/<tag>/` exists (decision #278):
/// deleting the tag would leave the release listed without one, and a later
/// tag of the same name would inherit it. The release has to be deleted
/// first. Displays in the locale of the request it refused.
#[derive(Debug)]
pub struct TagHasRelease {
    pub tag: String,
    locale: gitquarry_i18n::Locale,
}

impl std::fmt::Display for TagHasRelease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&gitquarry_i18n::shared::repo::tag_has_release(self.locale, &self.tag))
    }
}

impl std::error::Error for TagHasRelease {}

/// `Err` if `tag` is protected — same "never moved, never deleted" invariant
/// `mirror::hook::check_protected` enforces on `git push tag :vX.Y` (a
/// protected tag can't be deleted there even by the owner, see that
/// function's doc comment), applied here too so the web UI can't do through
/// this what a direct push already can't — or if `tag` doesn't currently
/// exist.
///
/// # Errors
///
/// [`crate::domain::release::RejectionKind::Archived`] if the repo is archived.
/// [`TagHasRelease`] while the tag has a release; the pre-receive hook
/// refuses `git push :refs/tags/<tag>` for the same reason. A release
/// created between that check and the manifest write makes the write
/// conflict, and the next round sees it.
pub async fn delete_tag(resolved: &ResolvedRepo, tag: &str, locale: gitquarry_i18n::Locale) -> Result<Cas> {
    let config = resolved.remote.get_repo_config_uncached().await?;
    refuse_archived(&config, locale)?;
    if config.protected_tags.contains(tag) {
        bail!(
            "{}",
            gitquarry_i18n::shared::repo::protected_tag_cannot_be_deleted(locale, tag)
        );
    }
    let target = format!("refs/tags/{tag}");
    for attempt in 1..=MANIFEST_MAX_ATTEMPTS {
        let (mut manifest, etag) = resolved.remote.get_latest_manifest().await?;
        if manifest.refs.remove(&target).is_none() {
            bail!("{}", gitquarry_i18n::shared::repo::not_a_tag(locale, tag));
        }
        // After the manifest read, never before: see `RepoStore::fence_tag`.
        let released = resolved
            .remote
            .release_is_stored(tag)
            .await
            .with_context(|| format!("looking for a release of tag {tag} before deleting the tag"))?;
        if released {
            return Err(TagHasRelease {
                tag: tag.to_string(),
                locale,
            }
            .into());
        }
        match resolved.remote.store().put_manifest(&manifest, etag.as_deref()).await? {
            Cas::Ok => return Ok(Cas::Ok),
            Cas::Conflict if attempt < MANIFEST_MAX_ATTEMPTS => storage::cas_retry_backoff(attempt).await,
            Cas::Conflict => return Ok(Cas::Conflict),
        }
    }
    unreachable!("attempt loop always returns")
}

/// `Err` if `branch` is protected (same unconditional bar [`delete_tag`]
/// applies, see [`gitquarry_i18n::shared::repo::protected_branch_cannot_be_deleted`]'s
/// own doc comment on why no owner bypass), is the repo's current default
/// branch, or doesn't currently exist, or if the repo is archived
/// ([`crate::domain::release::RejectionKind::Archived`]).
pub async fn delete_branch(resolved: &ResolvedRepo, branch: &str, locale: gitquarry_i18n::Locale) -> Result<Cas> {
    remove_branch(resolved, branch, None, locale).await
}

/// [`delete_branch`], only while `branch` is still at `sha`; `Conflict` if
/// anyone moved it, up to the very write that deletes it.
///
/// # Errors
///
/// As [`delete_branch`].
pub(crate) async fn delete_branch_at(
    resolved: &ResolvedRepo,
    branch: &str,
    sha: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    remove_branch(resolved, branch, Some(sha), locale).await
}

async fn remove_branch(
    resolved: &ResolvedRepo,
    branch: &str,
    only_at: Option<&str>,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let config = resolved.remote.get_repo_config_uncached().await?;
    refuse_archived(&config, locale)?;
    if config.protected_branches.contains(branch) {
        bail!(
            "{}",
            gitquarry_i18n::shared::repo::protected_branch_cannot_be_deleted(locale, branch)
        );
    }
    let target = format!("refs/heads/{branch}");
    for attempt in 1..=MANIFEST_MAX_ATTEMPTS {
        let (mut manifest, etag) = resolved.remote.get_latest_manifest().await?;
        if manifest.head.as_deref() == Some(target.as_str()) {
            bail!(
                "{}",
                gitquarry_i18n::shared::repo::default_branch_cannot_be_deleted(locale, branch)
            );
        }
        let Some(tip) = manifest.refs.remove(&target) else {
            // The S3 client resends a request whose response was lost, so the
            // write that deleted it can still have answered `Conflict`.
            if attempt > 1 {
                return Ok(Cas::Ok);
            }
            bail!("{}", gitquarry_i18n::shared::repo::not_a_branch(locale, branch));
        };
        if only_at.is_some_and(|sha| sha != tip) {
            return Ok(Cas::Conflict);
        }
        match resolved.remote.store().put_manifest(&manifest, etag.as_deref()).await? {
            Cas::Ok => return Ok(Cas::Ok),
            Cas::Conflict if attempt < MANIFEST_MAX_ATTEMPTS => storage::cas_retry_backoff(attempt).await,
            Cas::Conflict => return Ok(Cas::Conflict),
        }
    }
    unreachable!("attempt loop always returns")
}

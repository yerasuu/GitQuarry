//! Every read and mutation of a [`ReleaseMeta`] the web UI's `/_releases/*`
//! forms and the `/_api/v1/repos/{uid}/releases` endpoints make, so both
//! apply one set of rules: transport-agnostic, `anyhow::Result`, no
//! CSRF/session/audit concerns, those stay in the caller. Every refusal
//! made on purpose is a [`Rejection`], so a caller can tell one from a
//! storage failure.
//!
//! A release always wraps an *existing* tag (never an arbitrary rev) and
//! there's at most one release per tag — enforced by
//! [`crate::storage::remote::Remote::put_release`]'s CAS (`expected_etag =
//! None` means "must not exist yet"), not a separate check here.

mod asset;
mod rejection;

pub use asset::{
    AssetBytesKept, AssetDownload, MAX_ASSET_BYTES, NewAsset, Spool, SpooledAsset, add_asset, check_asset_quota,
    check_new_asset, download_asset, find_asset, generate_source_archives, hold_asset_room, remove_asset,
    spawn_source_archives,
};
pub use rejection::{Rejection, RejectionKind};

use crate::app::{AppContext, ResolvedRepo};
use crate::auth::entities::Permission;
use crate::git;
use crate::mirror::Protection;
use crate::storage::entities::RepoConfig;
use crate::storage::remote::{Manifest, ReleaseMeta};
use crate::storage::{Cas, cas_retry_backoff};
use crate::validate;
use anyhow::{Context, Result};
use gitquarry_i18n::shared::release as msg;
use gitquarry_wire::time::now_stamp;
use rejection::reject;

/// Caps on a release's text. A forge's own limits sit well below these (GitHub
/// notes stop near 125 KB), so they only bite on input no forge would send.
pub const MAX_TITLE_BYTES: usize = 1024;
pub const MAX_NOTES_BYTES: usize = 1024 * 1024;

/// Refuses a title or notes over [`MAX_TITLE_BYTES`] / [`MAX_NOTES_BYTES`].
/// Every write path of the module runs it, and a caller that writes a
/// release some other way (the mirror's pull) must too.
///
/// # Errors
///
/// [`RejectionKind::TooLarge`] naming the field that is over.
pub fn check_text(title: &str, notes: &str, locale: gitquarry_i18n::Locale) -> Result<()> {
    for (field, text, limit) in [("title", title, MAX_TITLE_BYTES), ("notes", notes, MAX_NOTES_BYTES)] {
        if text.len() > limit {
            return Err(reject(
                RejectionKind::TooLarge,
                msg::release_text_too_large(locale, field, limit),
            ));
        }
    }
    Ok(())
}

/// Lowercase hex — same tiny local helper `git::lfs` has, not worth a shared
/// utility module for four lines.
/// How many read-modify-CAS rounds a release write that changes only its
/// own fields makes before answering `Cas::Conflict`. The record is shared
/// with the source-archive task every create spawns, which writes it twice
/// right after the create, so a client that edits or uploads at once would
/// otherwise lose to the server's own work.
pub const WRITE_ATTEMPTS: u32 = 5;

/// Whether someone with `permission` on the repo may create, edit and
/// delete its releases and assets, and see its drafts: `Developer`.
pub fn may_write(permission: Option<Permission>) -> bool {
    permission >= Some(Permission::Developer)
}

/// [`RejectionKind::Invalid`] if `tag` can't be created next to the tags
/// `manifest` has: `v1/rc1` where there is a `v1`, or the other way round.
pub(crate) fn check_tag_fits(manifest: &Manifest, tag: &str, locale: gitquarry_i18n::Locale) -> Result<()> {
    let Some(other) = crate::mirror::nested_ref(&manifest.refs, &format!("refs/tags/{tag}")) else {
        return Ok(());
    };
    let other = other.strip_prefix("refs/tags/").unwrap_or(other);
    Err(reject(
        RejectionKind::Invalid,
        gitquarry_i18n::shared::repo::tag_nested_in_another(locale, tag, other),
    ))
}

/// [`RejectionKind::Invalid`] for a `target` a tag can't be created at.
pub(crate) fn not_a_commit(target: &str, locale: gitquarry_i18n::Locale) -> anyhow::Error {
    reject(RejectionKind::Invalid, msg::release_target_not_a_commit(locale, target))
}

/// Whether the repo has `tag` now, one just pushed included.
///
/// # Errors
///
/// The refs can't be read.
pub async fn tag_exists(resolved: &ResolvedRepo, tag: &str) -> Result<bool> {
    let name = format!("refs/tags/{tag}");
    let (manifest, _etag) = resolved.remote.get_manifest_with([&name]).await?;
    Ok(manifest.refs.contains_key(&name))
}

/// [`RejectionKind::Protected`] unless `protection` lets `tag`, a protected one,
/// be created.
pub(crate) fn check_protection(protection: Protection, tag: &str, locale: gitquarry_i18n::Locale) -> Result<()> {
    let message = match protection {
        Protection::Lets => return Ok(()),
        Protection::OwnersOnly => gitquarry_i18n::shared::repo::protected_tag_is_for_owners(locale, tag),
        Protection::TokenBelowOwner => gitquarry_i18n::shared::repo::protected_tag_needs_owner_token(locale, tag),
    };
    Err(reject(RejectionKind::Protected, message))
}

fn not_a_tag(tag: &str, locale: gitquarry_i18n::Locale) -> anyhow::Error {
    reject(
        RejectionKind::Invalid,
        gitquarry_i18n::shared::repo::not_a_tag(locale, tag),
    )
}

fn release_not_found(tag: &str, locale: gitquarry_i18n::Locale) -> anyhow::Error {
    reject(RejectionKind::NotFound, msg::release_not_found(locale, tag))
}

/// [`RejectionKind::Invalid`] for a tag that
/// [`validate::validate_release_tag`] refuses.
fn check_release_tag(tag: &str, locale: gitquarry_i18n::Locale) -> Result<()> {
    validate::validate_release_tag(tag)
        .map_err(|_| reject(RejectionKind::Invalid, msg::release_tag_unstorable(locale, tag)))
}

/// Refuses a change to the releases or the refs of an archived repo. Every
/// write of the module asks it, except the source archives that a release
/// published before is still owed; a caller that writes a release some other
/// way (a restore from the trash) must too.
///
/// # Errors
///
/// [`RejectionKind::Archived`], or the repo's config can't be read.
pub async fn require_unarchived(resolved: &ResolvedRepo, locale: gitquarry_i18n::Locale) -> Result<()> {
    refuse_archived(&resolved.remote.get_repo_config_uncached().await?, locale)
}

/// [`require_unarchived`] for a caller that has just read the repo's `config`
/// past the cache.
pub(crate) fn refuse_archived(config: &RepoConfig, locale: gitquarry_i18n::Locale) -> Result<()> {
    if config.archived {
        return Err(reject(
            RejectionKind::Archived,
            gitquarry_i18n::shared::repo::repo_is_archived(locale),
        ));
    }
    Ok(())
}

/// Every release of the repo, newest first (`created_at`, then tag, so the
/// order is total and a listing can resume after any one of them). A draft
/// is left out unless `with_drafts`: it exists only for whoever could
/// publish it, see [`may_write`].
pub async fn list(resolved: &ResolvedRepo, with_drafts: bool) -> Result<Vec<ReleaseMeta>> {
    let tags = resolved.remote.list_release_tags().await?;
    let mut releases = Vec::with_capacity(tags.len());
    for tag in &tags {
        let (release, etag) = resolved.remote.get_release(tag).await?;
        if etag.is_some() && (with_drafts || !release.is_draft) {
            releases.push(release);
        }
    }
    releases.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| a.tag.cmp(&b.tag)));
    Ok(releases)
}

/// The release of `tag`. A draft is [`RejectionKind::NotFound`] unless
/// `with_drafts`, the same answer as a tag with no release at all, so it
/// doesn't even leak that a release is pending.
pub async fn get(
    resolved: &ResolvedRepo,
    tag: &str,
    with_drafts: bool,
    locale: gitquarry_i18n::Locale,
) -> Result<ReleaseMeta> {
    let (release, etag) = resolved.remote.get_release(tag).await?;
    if etag.is_none() || (release.is_draft && !with_drafts) {
        return Err(release_not_found(tag, locale));
    }
    Ok(release)
}

/// Caps how many commits a from-scratch generation (no previous tag to
/// diff against — the repo's very first release) walks: unlike a normal
/// `prev..tag` range, "every commit ever, no bound" could be the entire
/// history of a long-lived repo, and this is meant as a rough draft the
/// author edits before publishing, not an exhaustive changelog.
const FIRST_RELEASE_COMMIT_CAP: usize = 200;

/// A markdown bullet list of commit subjects since whichever tag was
/// created right before `tag` (by [`git::browse::list_refs_detailed`]'s own
/// `--sort=-creatordate`, same ordering the releases list already sorts
/// by) — a rough draft meant to be edited before publishing, not a
/// curated changelog. [`RejectionKind::Invalid`] if `tag` isn't an actual
/// tag on this repo.
///
/// This walks raw commits rather than merged MRs: a `Merge`/`Squash`
/// [`crate::domain::merge_request::merge()`] leaves the MR number right in the
/// merge commit's own subject line (`"Merge merge request !{number} from
/// ..."` / `"{title} (!{number})"`), so it shows up here for free without
/// this needing to cross-reference MR metadata at all — a `Rebase` merge
/// doesn't leave that marker, same asymmetry the git history itself has.
pub async fn generate_notes(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    tag: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<String> {
    if !tag_exists(resolved, tag).await? {
        return Err(not_a_tag(tag, locale));
    }
    let mirror = ctx.open_mirror_read(resolved).await?;
    let tags = git::browse::list_refs_detailed(&mirror.path, "refs/tags/").await?;
    let this_index = tags.iter().position(|r| r.name == format!("refs/tags/{tag}"));
    let previous_tag = this_index
        .and_then(|i| tags.get(i + 1))
        .map(|r| r.name.strip_prefix("refs/tags/").unwrap_or(r.name.as_str()).to_string());
    notes_since(&mirror.path, previous_tag.as_deref(), tag, locale).await
}

/// [`generate_notes`] for a tag not created yet, which will point at the
/// commit `sha`: the commits since the newest tag the repo has, the one a
/// tag made now sorts right after.
pub async fn generate_notes_at(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    sha: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<String> {
    let mirror = ctx.open_mirror_read(resolved).await?;
    let tags = git::browse::list_refs_detailed(&mirror.path, "refs/tags/").await?;
    let previous_tag = tags
        .first()
        .map(|r| r.name.strip_prefix("refs/tags/").unwrap_or(r.name.as_str()).to_string());
    notes_since(&mirror.path, previous_tag.as_deref(), sha, locale).await
}

async fn notes_since(
    mirror_path: &std::path::Path,
    previous_tag: Option<&str>,
    rev: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<String> {
    let commits = match previous_tag {
        Some(prev) => git::browse::log(mirror_path, &format!("{prev}..{rev}"), usize::MAX, None).await?,
        None => git::browse::log(mirror_path, rev, FIRST_RELEASE_COMMIT_CAP, None).await?,
    };

    if commits.is_empty() {
        return Ok(msg::no_commits_since_previous_tag(locale));
    }
    let mut notes = String::new();
    for commit in &commits {
        notes.push_str(&format!(
            "- {} ({})\n",
            commit.subject,
            &commit.sha[..7.min(commit.sha.len())]
        ));
    }
    Ok(notes)
}

/// What creating a release of a tag takes, as [`plan_tag`] found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagPlan {
    /// The tag exists; the release wraps it as it is.
    Existing,
    /// The tag doesn't exist yet and has to be created at this commit
    /// first, with [`crate::domain::repo::create_tag`].
    Create(String),
}

/// Checks, writing nothing, that `tag` can get a release: it has none yet,
/// and either it exists (pointing at the commit `target` names, when one is
/// given) or `target` names the commit to create it at. Both names must
/// have passed `validate`; `target` is resolved in the repo's mirror.
///
/// # Errors
///
/// [`RejectionKind::Archived`] for an archived repo,
/// [`RejectionKind::AlreadyExists`] for a tag that has a release,
/// [`RejectionKind::Invalid`] for a tag [`validate::validate_release_tag`]
/// refuses, a missing tag without a `target`, a
/// `target` that names no commit, a tag at another commit than it, or a new
/// tag that doesn't fit next to another ([`check_tag_fits`]).
pub async fn plan_tag(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    tag: &str,
    target: Option<&str>,
    locale: gitquarry_i18n::Locale,
) -> Result<TagPlan> {
    require_unarchived(resolved, locale).await?;
    check_release_tag(tag, locale)?;
    if resolved.remote.release_is_stored(tag).await? {
        return Err(reject(
            RejectionKind::AlreadyExists,
            msg::release_already_exists_for_tag(locale, tag),
        ));
    }
    // Before the mirror is opened, which then has these refs too.
    let (manifest, _etag) = resolved.remote.get_latest_manifest().await?;
    let exists = manifest.refs.contains_key(&format!("refs/tags/{tag}"));
    let Some(target) = target else {
        return if exists {
            Ok(TagPlan::Existing)
        } else {
            Err(not_a_tag(tag, locale))
        };
    };
    let mirror = ctx.open_mirror_read(resolved).await?;
    let wanted = git::browse::resolve_commit(&mirror.path, target)
        .await?
        .ok_or_else(|| not_a_commit(target, locale))?;
    if !exists {
        check_tag_fits(&manifest, tag, locale)?;
        return Ok(TagPlan::Create(wanted));
    }
    let tagged = git::browse::resolve_commit(&mirror.path, &format!("refs/tags/{tag}")).await?;
    if tagged.as_deref() == Some(wanted.as_str()) {
        Ok(TagPlan::Existing)
    } else {
        Err(reject(
            RejectionKind::Invalid,
            msg::release_tag_points_elsewhere(locale, tag, target),
        ))
    }
}

/// [`RejectionKind::Invalid`] if `tag` isn't an actual tag on this repo,
/// stops being one meanwhile, or is one [`validate::validate_release_tag`]
/// refuses; `Cas::Conflict` if a release already exists for
/// it. The caller must hold no [`crate::app::Mirror`] of the repo.
#[allow(clippy::too_many_arguments)]
pub async fn create(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    tag: &str,
    title: &str,
    notes: &str,
    is_prerelease: bool,
    is_draft: bool,
    created_by: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    require_unarchived(resolved, locale).await?;
    check_text(title, notes, locale)?;
    check_release_tag(tag, locale)?;
    if !tag_exists(resolved, tag).await? {
        return Err(not_a_tag(tag, locale));
    }
    let mut release = ReleaseMeta {
        tag: tag.to_string(),
        title: title.to_string(),
        notes: notes.to_string(),
        assets: Vec::new(),
        created_at: now_stamp(),
        created_by: created_by.to_string(),
        is_prerelease,
        is_draft,
        updated_at: None,
    };
    release.mark_edited();
    // The fence below writes the manifest.
    ctx.keep_unsaved_refs(resolved).await;
    let cas = resolved.remote.put_release(&release, None).await?;
    if cas == Cas::Ok {
        // A delete of the tag checks for a release before it writes the
        // manifest, so one that checked before the write above has to lose.
        let fenced = resolved.remote.store().fence_tag(tag).await;
        if !matches!(fenced, Ok(true)) {
            resolved
                .remote
                .delete_release(tag)
                .await
                .with_context(|| format!("removing the release of {tag}, whose tag couldn't be confirmed"))?;
            fenced?;
            return Err(not_a_tag(tag, locale));
        }
    }
    if cas == Cas::Ok && !is_draft {
        crate::events::emit(
            ctx,
            crate::events::RepoEvent::Release {
                repo_uid: resolved.uid.clone(),
                tag: tag.to_string(),
            },
        );
    }
    Ok(cas)
}

/// The fields an edit sets; `None` leaves that one as it is.
#[derive(Debug, Default)]
pub struct ReleaseEdit<'a> {
    pub title: Option<&'a str>,
    pub notes: Option<&'a str>,
    pub is_prerelease: Option<bool>,
    pub is_draft: Option<bool>,
}

/// The release as `edit` leaves it, and the etag it was read at.
async fn edited(
    resolved: &ResolvedRepo,
    tag: &str,
    edit: &ReleaseEdit<'_>,
    locale: gitquarry_i18n::Locale,
) -> Result<(ReleaseMeta, String)> {
    require_unarchived(resolved, locale).await?;
    let (mut release, etag) = resolved.remote.get_release(tag).await?;
    let Some(etag) = etag else {
        return Err(release_not_found(tag, locale));
    };
    // A save that changes nothing is not an edit: bumping the time would let
    // it win a mirror's `newest_wins` over a real edit on the forge.
    let changed = edit.title.is_some_and(|t| t != release.title)
        || edit.notes.is_some_and(|n| n != release.notes)
        || edit.is_prerelease.is_some_and(|p| p != release.is_prerelease)
        || edit.is_draft.is_some_and(|d| d != release.is_draft);
    if let Some(title) = edit.title {
        release.title = title.to_string();
    }
    if let Some(notes) = edit.notes {
        release.notes = notes.to_string();
    }
    if let Some(is_prerelease) = edit.is_prerelease {
        release.is_prerelease = is_prerelease;
    }
    if let Some(is_draft) = edit.is_draft {
        release.is_draft = is_draft;
    }
    check_text(&release.title, &release.notes, locale)?;
    if changed {
        release.mark_edited();
    }
    Ok((release, etag))
}

/// The release of `tag` as [`update`] would leave it, writing nothing.
/// [`RejectionKind::NotFound`] if it has none.
pub async fn preview_update(
    resolved: &ResolvedRepo,
    tag: &str,
    edit: &ReleaseEdit<'_>,
    locale: gitquarry_i18n::Locale,
) -> Result<ReleaseMeta> {
    Ok(edited(resolved, tag, edit, locale).await?.0)
}

/// Applies `edit` in one get/CAS-put and returns the release as written.
/// [`RejectionKind::NotFound`] if `tag` has no release; `Cas::Conflict`
/// if it changed between the read and the write, with nothing written.
/// Never retries, so a caller holding a precondition (an `If-Match`) can
/// check it again before it does; [`edit`] retries without one.
pub async fn update(
    resolved: &ResolvedRepo,
    tag: &str,
    edit: &ReleaseEdit<'_>,
    locale: gitquarry_i18n::Locale,
) -> Result<(Cas, ReleaseMeta)> {
    let (release, etag) = edited(resolved, tag, edit, locale).await?;
    let cas = resolved.remote.put_release(&release, Some(&etag)).await?;
    Ok((cas, release))
}

/// [`update`] of every field, retried over a fresh read up to
/// [`WRITE_ATTEMPTS`] times. [`RejectionKind::NotFound`] if no release
/// exists for `tag` yet.
#[allow(clippy::too_many_arguments)]
pub async fn edit(
    resolved: &ResolvedRepo,
    tag: &str,
    title: &str,
    notes: &str,
    is_prerelease: bool,
    is_draft: bool,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let edit = ReleaseEdit {
        title: Some(title),
        notes: Some(notes),
        is_prerelease: Some(is_prerelease),
        is_draft: Some(is_draft),
    };
    for attempt in 1..=WRITE_ATTEMPTS {
        if update(resolved, tag, &edit, locale).await?.0 == Cas::Ok {
            return Ok(Cas::Ok);
        }
        if attempt < WRITE_ATTEMPTS {
            cas_retry_backoff(attempt).await;
        }
    }
    Ok(Cas::Conflict)
}

/// Best-effort, irreversible — same convention as [`crate::domain::repo::delete`].
/// Takes the release's assets with it; the tag stays.
///
/// # Errors
///
/// [`RejectionKind::Archived`], or the bucket failed.
pub async fn delete(resolved: &ResolvedRepo, tag: &str) -> Result<()> {
    require_unarchived(resolved, gitquarry_i18n::Locale::DEFAULT).await?;
    resolved.remote.delete_release(tag).await
}

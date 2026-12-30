//! Thin `AppContext`-level wrapper over [`crate::access`] — same `domain`/
//! `web` boundary as `gitquarry_core::domain::merge_request`: transport-agnostic,
//! `anyhow::Result`, no CSRF/session/audit concerns (those stay in
//! `webui::repo_settings::mirrors`).

use crate::access::{self, ExternalMirror};
use anyhow::{Context, Result, bail};
use gitquarry_core::app::AppContext;
use gitquarry_core::crypto::Cipher;
use gitquarry_core::storage::uncached::Uncached;
use gitquarry_core::storage::{Backend, Cas, REPOS_PREFIX, list_all_keys, uid::Uid};
use gitquarry_core::unwritten::Unwritten;
use std::collections::BTreeSet;

/// Creates a brand-new mirror, minting its id — whatever `mirror.id`
/// carried is overwritten, so this can never be talked into overwriting an
/// existing one. Editing is [`update`]'s job, with an etag.
pub async fn create(ctx: &AppContext, uid: &Uid, mut mirror: ExternalMirror) -> Result<ExternalMirror> {
    check_host_allowed(ctx, &mirror.remote_url).await?;
    mirror.id = access::generate_mirror_id();
    mirror.deletions_ready = true;
    match access::set_external_mirror(ctx.backend().as_ref(), &ctx.cipher, uid, &mirror, None).await? {
        Cas::Ok => {
            refresh_mirrors_enabled_index(ctx, uid).await?;
            Ok(mirror)
        }
        Cas::Conflict => bail!("mirror id collision, try again"),
    }
}

/// `Ok(Cas::Conflict)`, not an `Err`, on a lost CAS race — same contract as
/// `domain::repo::set_topics`/`set_perm` and every other settings-tab save,
/// so the web layer can render the shared "edited concurrently, reload and
/// retry" flash instead of a generic error page.
///
/// # Errors
///
/// [`HostChangedTokenRequired`] when `mirror` moves the stored record's URL to
/// another scheme, host or port (`refuse_stored_token_on_new_host`) without a new
/// token; nothing is written then. Any host-gate refusal; a bucket error.
///
/// A new URL, one it had before included, starts the mirror over
/// ([`ExternalMirror::remote_generation`]): nothing remembered of the old remote
/// is used with the new one.
pub async fn update(ctx: &AppContext, uid: &Uid, mirror: &ExternalMirror, expected_etag: &str) -> Result<Cas> {
    check_host_allowed(ctx, &mirror.remote_url).await?;
    // Read here rather than trusted from the caller, so no caller can skip
    // the check. A record that changed since this read fails the CAS below,
    // so the one compared is the one being replaced.
    let (stored, _etag) = access::get_external_mirror(ctx.backend().as_ref(), &ctx.cipher, uid, &mirror.id).await?;
    let mut mirror = mirror.clone();
    if let Some(stored) = stored {
        refuse_stored_token_on_new_host(
            &stored.remote_url,
            stored.token.expose(),
            &mirror.remote_url,
            mirror.token.expose(),
        )?;
        // The limit was on the old token at the old address.
        if stored.token.expose() != mirror.token.expose() || stored.remote_url != mirror.remote_url {
            mirror.rate_limited_until = None;
        }
        mirror.remote_generation = stored.remote_generation;
        if stored.remote_url != mirror.remote_url {
            forget_remote(&mut mirror);
        }
    }
    match access::set_external_mirror(ctx.backend().as_ref(), &ctx.cipher, uid, &mirror, Some(expected_etag)).await? {
        Cas::Ok => {
            refresh_mirrors_enabled_index(ctx, uid).await?;
            Ok(Cas::Ok)
        }
        Cas::Conflict => Ok(Cas::Conflict),
    }
}

/// Drops what `mirror` remembers of the remote it stood for, and leaves the
/// links to that one's merge requests and releases behind. Its refs, numbers and
/// cursors say nothing about another remote: a ref missing there would read as
/// deleted and be deleted here, and a merge request number would name somebody
/// else's.
fn forget_remote(mirror: &mut ExternalMirror) {
    mirror.remote_generation = access::generate_mirror_id();
    mirror.last_synced.clear();
    mirror.ref_status.clear();
    mirror.ref_status_reasons.clear();
    mirror.last_error = None;
    mirror.last_notice = None;
    mirror.release_status.clear();
    mirror.release_asset_status.clear();
    mirror.release_list_etag = None;
    mirror.mr_export_failures.clear();
    mirror.mr_discovery_cursor.clear();
}

pub async fn get(ctx: &AppContext, uid: &Uid, mirror_id: &str) -> Result<Option<(ExternalMirror, String)>> {
    let (mirror, etag) = access::get_external_mirror(ctx.backend().as_ref(), &ctx.cipher, uid, mirror_id).await?;
    Ok(mirror.zip(etag))
}

pub async fn list(ctx: &AppContext, uid: &Uid) -> Result<Vec<ExternalMirror>> {
    access::list_external_mirrors(ctx.backend().as_ref(), &ctx.cipher, uid).await
}

/// Same listing, with each mirror's etag — see
/// `access::list_external_mirrors_with_etags`'s own doc comment for why
/// this is a separate function rather than [`list`] itself changing shape.
pub async fn list_with_etags(ctx: &AppContext, uid: &Uid) -> Result<Vec<(ExternalMirror, String)>> {
    access::list_external_mirrors_with_etags(ctx.backend().as_ref(), &ctx.cipher, uid).await
}

/// What a mirror keeps under `repos/<uid>/mirrors/<id>/` beside the mirror
/// itself, as [`delete`] counts it.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MirrorRecords {
    /// Deletions in the queue: pending, approved or cancelled.
    pub pending: usize,
    /// Applied deletions still within the mirror's retention, whose refs can
    /// be restored (`deletion::restorable`).
    pub restorable_deletions: usize,
    /// Forced overwrites still within the retention, whose shas can be put
    /// back (`force::restorable`).
    pub restorable_forces: usize,
    /// Every entry under the mirror's prefix, in any collection: the ones
    /// above plus restored and expired records, MR links and whatever else a
    /// mirror stores there.
    pub total: usize,
}

impl MirrorRecords {
    /// The records a restore could still use, lost with the mirror.
    pub fn restorable(&self) -> usize {
        self.restorable_deletions + self.restorable_forces
    }

    /// What the audit entry of deleting the mirror called `name` says.
    pub fn audit_detail(&self, name: &str, mirror_id: &str) -> String {
        let MirrorRecords {
            pending,
            restorable_deletions,
            restorable_forces,
            total,
        } = self;
        format!(
            "{name} ({mirror_id}): purged {total} record(s) ({restorable_deletions} restorable deletion(s), \
             {restorable_forces} restorable forced overwrite(s), {pending} pending deletion(s))"
        )
    }
}

/// Whether [`delete`] may purge records that can still restore something.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DeleteConfirmation {
    /// Deletes only a mirror none of whose records can restore anything.
    Unconfirmed,
    /// The user was shown the [`RestorableRecords`] refusal and accepted
    /// losing the ability to restore.
    PurgeRestorable,
}

/// [`delete`] refused because the mirror still has records that can restore
/// a ref, and the request wasn't [`DeleteConfirmation::PurgeRestorable`].
/// Nothing was deleted.
#[derive(Debug)]
pub struct RestorableRecords(pub MirrorRecords);

impl std::fmt::Display for RestorableRecords {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let MirrorRecords {
            pending,
            restorable_deletions,
            restorable_forces,
            ..
        } = self.0;
        write!(
            f,
            "the mirror still has {restorable_deletions} restorable deletion(s) and {restorable_forces} restorable \
             forced overwrite(s) ({pending} pending deletion(s)); deleting it purges them and needs confirmation"
        )
    }
}

impl std::error::Error for RestorableRecords {}

/// In the chain of an error of [`delete`] that did delete the mirror, with the
/// records purged so far: whoever asked has to audit the deletion all the
/// same. Not on a later [`delete`] of what this one left.
#[derive(Debug)]
pub struct DeletedIncompletely(pub MirrorRecords);

impl std::fmt::Display for DeletedIncompletely {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the mirror is deleted, but something of it, or of one deleted before, is still in the bucket")
    }
}

/// Deletes a mirror together with everything stored under its prefix: the
/// deletion queue and the records of applied deletions, the forced
/// overwrites, the MR links, and any collection added there later. With the
/// records gone `gitquarry repack` no longer keeps their objects, since it
/// keeps only what the records of existing mirrors name.
///
/// While a record can still restore something the deletion needs
/// [`DeleteConfirmation::PurgeRestorable`]; records that restore nothing
/// (queue entries, restored or expired records, MR links) are purged
/// without it. `Ok(None)` when there is no such mirror nor anything left of
/// it, and nothing is touched then. Returns the counts as found before the purge, with `total`
/// the entries actually purged. Audit is the caller's.
///
/// The records go first: if the purge fails the mirror is still listed and
/// the deletion can be retried, rather than leaving records nobody lists.
/// Last, the copies s3db archives of a deleted mirror record, token
/// included, are forgotten: this mirror's and those any earlier deletion in
/// the repo left behind.
///
/// For one of [`unfinished_deletions`] this does what the earlier deletion
/// didn't get to. No confirmation is asked then: its records can't restore
/// anything without the mirror.
///
/// # Errors
///
/// An invalid `mirror_id`; [`RestorableRecords`] without the confirmation,
/// with nothing deleted; a bucket error, or a purge the bucket didn't
/// finish. What fails after the mirror is gone, the purge of the archived
/// copies included, is a [`DeletedIncompletely`]; deleting it again retries it.
pub async fn delete(
    ctx: &AppContext,
    uid: &Uid,
    mirror_id: &str,
    confirmation: DeleteConfirmation,
) -> Result<Option<MirrorRecords>> {
    // The id becomes a prefix every object under which is deleted.
    crate::validate::validate_mirror_id(mirror_id)?;
    let Some((mirror, _etag)) = get(ctx, uid, mirror_id).await? else {
        if !unfinished_deletions(ctx, uid).await?.contains(mirror_id) {
            return Ok(None);
        }
        let total = finish_deletion(ctx, uid, mirror_id).await?;
        return Ok(Some(MirrorRecords {
            total,
            ..Default::default()
        }));
    };
    // Past the cache: another process may have raised the retention, or completed a
    // record, and none of this can be undone.
    let bucket = Uncached(ctx.backend());
    let (current, _etag) = access::get_external_mirror(&bucket, &ctx.cipher, uid, mirror_id).await?;
    let records = count_records(&bucket, &ctx.cipher, uid, &current.unwrap_or(mirror)).await?;
    if records.restorable() > 0 && confirmation == DeleteConfirmation::Unconfirmed {
        return Err(RestorableRecords(records).into());
    }
    let backend = ctx.backend();
    let prefix = records_prefix(uid, mirror_id);
    let mut purged = purge(backend.as_ref(), &prefix).await?;
    access::delete_external_mirror(backend.as_ref(), &ctx.cipher, uid, mirror_id).await?;
    match finish_deletion(ctx, uid, mirror_id).await {
        Ok(more) => purged += more,
        Err(e) => {
            return Err(e.context(DeletedIncompletely(MirrorRecords {
                total: purged,
                ..records
            })));
        }
    }
    Ok(Some(MirrorRecords {
        total: purged,
        ..records
    }))
}

/// Ids of the deleted mirrors with archived copies still in the bucket, token
/// included: what [`delete`] on one of them purges. Their last step is that
/// purge, so a deletion that failed at any step after the mirror was gone is
/// in here.
///
/// # Errors
///
/// A bucket error.
pub async fn unfinished_deletions(ctx: &AppContext, uid: &Uid) -> Result<BTreeSet<String>> {
    access::mirrors_with_deleted_history(ctx.backend().as_ref(), uid).await
}

/// What is left to do once the mirror's own record is deleted. Returns how
/// many records it purged.
async fn finish_deletion(ctx: &AppContext, uid: &Uid, mirror_id: &str) -> Result<usize> {
    let backend = ctx.backend();
    // Although `delete` purged them before: a sync that read the mirror until
    // then may have written a record since, and no later run would remove it.
    let purged = purge(backend.as_ref(), &records_prefix(uid, mirror_id)).await?;
    refresh_mirrors_enabled_index(ctx, uid).await?;
    // An error rather than a warning although the mirror is already gone:
    // what is left is a live forge credential, so the user has to learn the
    // deletion didn't finish (and may want to revoke the token) instead of
    // reading "mirror removed".
    access::forget_deleted_mirror_history(backend.as_ref(), uid)
        .await
        .context("a sealed copy of the token of this mirror, or of one deleted before, couldn't be purged")?;
    Ok(purged)
}

fn records_prefix(uid: &Uid, mirror_id: &str) -> String {
    format!("{REPOS_PREFIX}/{uid}/mirrors/{mirror_id}/")
}

/// Whether `key` under `prefix` is a collection's entry rather than s3db's
/// bookkeeping for one (`.history/`, `.deleted/`, `.created/`,
/// `.schema.json`), which always sits in a segment starting with a dot.
fn is_entry(key: &str, prefix: &str) -> bool {
    key.strip_prefix(prefix)
        .is_some_and(|rest| !rest.split('/').any(|segment| segment.starts_with('.')))
}

async fn count_records(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    mirror: &ExternalMirror,
) -> Result<MirrorRecords> {
    let mut records = MirrorRecords::default();
    for (_name, record) in crate::deletion::list_named(backend, cipher, uid, &mirror.id).await? {
        if crate::deletion::restorable(mirror, &record) {
            records.restorable_deletions += 1;
        } else if !record.status.is_record() {
            records.pending += 1;
        }
    }
    records.restorable_forces = crate::force::list_named(backend, cipher, uid, &mirror.id)
        .await?
        .iter()
        .filter(|(_name, record)| crate::force::restorable(mirror, record))
        .count();
    let prefix = records_prefix(uid, &mirror.id);
    records.total = list_all_keys(backend, &prefix)
        .await?
        .iter()
        .filter(|key| is_entry(key, &prefix))
        .count();
    Ok(records)
}

/// Deletes every object under `prefix`, s3db's archived copies and
/// tombstones included, so no sealed copy of a purged record is left
/// either. Returns how many entries were there.
async fn purge(backend: &dyn Backend, prefix: &str) -> Result<usize> {
    let entries = list_all_keys(backend, prefix)
        .await?
        .iter()
        .filter(|key| is_entry(key, prefix))
        .count();
    let report = s3db::payload::delete_prefix(backend, prefix)
        .await
        .context("purging the mirror's records")?;
    if !report.is_complete() {
        bail!(
            "{} object(s) under the mirror's records are still in the bucket; delete the mirror again",
            report.remaining
        );
    }
    Ok(entries)
}

/// An edit that points a mirror at another endpoint while carrying its stored
/// token, refused so that a credential given for one forge never reaches
/// another (see #289). Typed so the web layer can show it in the user's
/// locale.
#[derive(Debug)]
pub struct HostChangedTokenRequired;

impl std::fmt::Display for HostChangedTokenRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&gitquarry_i18n::shared::settings::mirror_host_changed_token_required(
            gitquarry_i18n::Locale::DEFAULT,
        ))
    }
}

impl std::error::Error for HostChangedTokenRequired {}

/// [`HostChangedTokenRequired`] when `new_url` reaches another scheme, host or
/// port than `old_url` (`validate::credential_target_changed`) and
/// `new_token` is still the non-empty `old_token`.
///
/// Compares values, not intent: retyping the very same token is refused too,
/// since nothing here can tell it from one carried over from storage.
pub(crate) fn refuse_stored_token_on_new_host(
    old_url: &str,
    old_token: &str,
    new_url: &str,
    new_token: &str,
) -> Result<()> {
    if !old_token.is_empty() && new_token == old_token && crate::validate::credential_target_changed(old_url, new_url) {
        return Err(HostChangedTokenRequired.into());
    }
    Ok(())
}

/// Refuses a `remote_url` whose host the instance doesn't allow
/// (`ServerSettings::mirror_allowed_hosts` — see its doc comment for why
/// this is an instance-level policy and not a repo one).
///
/// The save edge. `crate::engine::sync_mirror_once` checks the same thing
/// again before it syncs, so an admin narrowing the list afterwards takes
/// effect on already-stored mirrors too, instead of only on the next one
/// somebody creates.
async fn check_host_allowed(ctx: &AppContext, remote_url: &str) -> Result<()> {
    let (settings, _etag) =
        gitquarry_core::storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher).await?;
    crate::validate::check_host_allowed(remote_url, &crate::validate::effective_allowed_hosts(&settings))
        .map_err(Unwritten::from_check)
}

/// Re-derives `.conf/index/mirrors-enabled/<uid>` from this repo's *actual*
/// current mirrors, external and publish alike (the periodic sweep finds
/// both through this one index), rather than tracking "did this specific write turn a
/// mirror on or off" at each call site — simpler, and correct regardless of
/// which field changed or how many mirrors this repo has. The index itself
/// lives in `gitquarry_core::storage::settings` now, not here — see
/// `docs/external-mirror-concept.md` Phase 1: `mirror::hook`'s
/// pre-receive path reads the same index directly, and it can't depend on
/// this crate without a cycle.
pub(crate) async fn refresh_mirrors_enabled_index(ctx: &AppContext, uid: &Uid) -> Result<()> {
    let any_enabled = list(ctx, uid).await?.iter().any(|m| m.enabled)
        || crate::publish::list_with_etags(ctx, uid)
            .await?
            .iter()
            .any(|(m, _)| m.enabled);
    gitquarry_core::storage::settings::set_mirrors_enabled_index(ctx.backend().as_ref(), &ctx.cipher, uid, any_enabled)
        .await
        .context("recording this repo in the enabled-mirrors index (nothing would sync without it)")
}

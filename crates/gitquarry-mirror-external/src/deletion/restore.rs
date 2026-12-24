//! Restoring a ref a mirror run deleted (#286, `docs/external-mirror-concept.md`
//! §8.1): the ref is recreated, on the side it was deleted from, at the sha
//! its [`PendingStatus::Applied`] record names, and only where nothing holds
//! that name now. Nothing is ever overwritten.
//!
//! What the next sync makes of a restored ref is decided by the mirror's
//! `last_synced` memory, which the deletion already dropped. The restore
//! records the ref there only when both sides then agree; otherwise it leaves
//! the ref out of it, so the next run sees a ref on one side with no
//! `last_synced` sha: not a deletion, but a ref new to the other side, which
//! the direction pushes or pulls like any other (or leaves alone, when it
//! can't write that side). Recording the restored sha with the other side
//! still missing would make the next run plan the very deletion again.

use super::pending::{self, PendingDeletion, PendingKind, PendingStatus};
use super::plan::DeletionSide;
use crate::access::{self, ExternalMirror};
use anyhow::{Result, bail};
use gitquarry_core::app::{AppContext, Mirror, ResolvedRepo};
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::remote::Manifest;
use tracing::warn;

/// Audit action for a user restoring a ref a mirror deleted.
pub const AUDIT_DELETION_RESTORED: &str = "mirror.deletion.restored";

/// Same bound as the other CAS loops of this crate.
const RESTORE_MAX_RETRIES: u32 = 8;

/// Which deleted ref to restore, the way a user names it.
#[derive(Debug, Clone, Copy)]
pub struct RestoreRequest<'a> {
    pub side: DeletionSide,
    /// The exact full ref name the record carries.
    pub ref_name: &'a str,
    /// The record's sha, as the user saw it; `None` takes the newest record
    /// of that side and ref.
    pub expected_sha: Option<&'a str>,
}

/// Why a restore changed nothing.
#[derive(Debug, PartialEq)]
pub enum RestoreRefused {
    /// No applied deletion of that side, ref (and sha) within the mirror's
    /// retention: never deleted by this mirror, restored already, or its
    /// record expired.
    NoRecord,
    /// Something holds the name again, at another sha. A restore never
    /// overwrites it.
    RefExists { sha: String },
    /// Another ref of this repo leaves no room for the name: git can't hold
    /// `release` and `release/1` at once.
    Nested { other: String },
    /// The sha, or history it reaches, is no longer in the repo's packs.
    ObjectsMissing,
    /// This repo's own push policy refuses the ref (see
    /// `gitquarry_core::mirror::policy::InboundGate::check`).
    Policy(String),
}

impl std::fmt::Display for RestoreRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RestoreRefused::NoRecord => {
                f.write_str("no deletion of that ref by this mirror can be restored (none, restored or expired)")
            }
            RestoreRefused::RefExists { sha } => {
                write!(f, "the ref exists again at {sha}; a restore never overwrites it")
            }
            RestoreRefused::Nested { other } => write!(f, "the ref can't exist next to '{other}' in this repo"),
            RestoreRefused::ObjectsMissing => f.write_str("the deleted ref's objects are no longer in this repo"),
            RestoreRefused::Policy(reason) => write!(f, "refused by this repo's own policy: {reason}"),
        }
    }
}

impl std::error::Error for RestoreRefused {}

/// What a restore does, or did.
#[derive(Debug, Clone, PartialEq)]
pub struct RestorePlan {
    /// The record restored from.
    pub record: PendingDeletion,
    /// The side already holds the ref at the record's sha (pushed or
    /// pulled again since): restoring only marks the record.
    pub already_there: bool,
}

/// Whether `record` can be restored now: applied, not restored, with its
/// objects in the bucket, and within `mirror`'s retention.
pub fn restorable(mirror: &ExternalMirror, record: &PendingDeletion) -> bool {
    record.kind == PendingKind::Ref
        && record.status == PendingStatus::Applied
        && record.is_kept()
        && !pending::expired(record, &pending::retention_cutoff(mirror))
}

/// What [`restore_deleted_ref`] would do, with every check it makes but
/// without writing anything. A remote-side request asks the forge for its
/// refs.
///
/// # Errors
///
/// [`RestoreRefused`]; an unreachable forge (redacted); a bucket error.
pub async fn preview_restore(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    request: RestoreRequest<'_>,
) -> Result<RestorePlan> {
    Ok(prepare(ctx, resolved, mirror, request).await?.plan)
}

/// Recreates the deleted ref on the side it was deleted from, as `actor`,
/// marks its record [`PendingStatus::Restored`] and audits it as
/// [`AUDIT_DELETION_RESTORED`] against the repo.
///
/// - Here: through this repo's push policy (as a creation: a protected
///   branch or tag may be recreated), by compare-and-swap on the manifest
///   only while the name is still free, then in the bare repo.
/// - On the forge: `git push --force-with-lease=<ref>: <sha>:<ref>`, whose
///   empty lease lets the forge take it only while it has no such ref, with
///   the mirror's token kept out of argv and of every error.
///
/// Either way the objects must still be in this repo's packs, which
/// `gitquarry repack` keeps while the record is restorable.
///
/// # Errors
///
/// [`RestoreRefused`] when nothing was written; an unreachable forge or a
/// refusal by it (redacted); a bucket error.
pub async fn restore_deleted_ref(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    request: RestoreRequest<'_>,
    actor: &str,
) -> Result<RestorePlan> {
    let prepared = prepare(ctx, resolved, mirror, request).await?;
    let record = &prepared.plan.record;
    let bare_repo = &prepared.local_mirror.path;
    if !prepared.plan.already_there {
        match record.side {
            DeletionSide::Local => recreate_local(resolved, bare_repo, record).await?,
            DeletionSide::Remote => recreate_remote(mirror, bare_repo, record).await?,
        }
    }
    mark_restored(ctx, resolved, &mirror.id, &prepared.name, actor).await?;
    settle_last_synced(ctx, resolved, mirror, record).await;
    let (config, _etag) = resolved.remote.get_repo_config().await?;
    let target = match config.full_name.as_str() {
        "" => resolved.uid.as_str(),
        name => name,
    };
    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        actor,
        AUDIT_DELETION_RESTORED,
        target,
        Some(format!(
            "{}: {} {} at {}",
            mirror.id,
            record.side.as_str(),
            record.ref_name,
            record.expected_sha
        )),
    )
    .await;
    Ok(prepared.plan)
}

struct Prepared {
    plan: RestorePlan,
    /// The record's object name.
    name: String,
    /// Holds the repo's lock until the restore is written, so this
    /// process's syncs of the repo wait for it.
    local_mirror: Mirror,
}

async fn prepare(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    request: RestoreRequest<'_>,
) -> Result<Prepared> {
    let (name, record) = find_record(ctx, resolved, mirror, request).await?;
    let local_mirror = ctx.open_mirror(resolved).await?;
    let sha = &record.expected_sha;
    let current = match record.side {
        DeletionSide::Local => {
            let (mut manifest, _etag) = resolved.remote.get_manifest().await?;
            let current = manifest.refs.remove(&record.ref_name);
            if current.is_none() {
                refuse_nested(&manifest, &record.ref_name)?;
            }
            current
        }
        DeletionSide::Remote => remote_sha(ctx, mirror, &record.ref_name).await?,
    };
    let already_there = match current {
        Some(current) if current == *sha => true,
        Some(current) => return Err(RestoreRefused::RefExists { sha: current }.into()),
        None => false,
    };
    if !already_there {
        if !crate::force::objects_present(resolved, &local_mirror.path, sha).await? {
            return Err(RestoreRefused::ObjectsMissing.into());
        }
        if record.side == DeletionSide::Local {
            let gate = gitquarry_core::mirror::policy::InboundGate::load(ctx, resolved).await?;
            if let Some(reason) = gate.check(ctx, &local_mirror.path, &record.ref_name, None, sha).await? {
                return Err(RestoreRefused::Policy(reason).into());
            }
        }
    }
    Ok(Prepared {
        plan: RestorePlan { record, already_there },
        name,
        local_mirror,
    })
}

/// The newest restorable record matching `request`, with its name.
async fn find_record(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    request: RestoreRequest<'_>,
) -> Result<(String, PendingDeletion)> {
    pending::list_named(ctx.backend().as_ref(), &ctx.cipher, &resolved.uid, &mirror.id)
        .await?
        .into_iter()
        .rev()
        .find(|(_, r)| {
            r.side == request.side
                && r.ref_name == request.ref_name
                && request.expected_sha.is_none_or(|sha| r.expected_sha == sha)
                && restorable(mirror, r)
        })
        .ok_or_else(|| RestoreRefused::NoRecord.into())
}

/// The forge's sha for `ref_name`, under the same host gate a sync applies.
async fn remote_sha(ctx: &AppContext, mirror: &ExternalMirror, ref_name: &str) -> Result<Option<String>> {
    let (settings, _etag) =
        gitquarry_core::storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher).await?;
    crate::validate::check_host_allowed(&mirror.remote_url, &crate::validate::effective_allowed_hosts(&settings))?;
    let mut refs = crate::git_remote::ls_remote_refs(&mirror.remote_url, mirror.token.expose())
        .await
        .map_err(|e| {
            anyhow::anyhow!(crate::git_remote::redact_secrets(
                &format!("{e:#}"),
                &[mirror.token.expose()]
            ))
        })?;
    Ok(refs.remove(ref_name))
}

fn refuse_nested(manifest: &Manifest, ref_name: &str) -> Result<(), RestoreRefused> {
    match crate::pulled_refs::nested_ref(&manifest.refs, ref_name) {
        Some(other) => Err(RestoreRefused::Nested {
            other: other.to_string(),
        }),
        None => Ok(()),
    }
}

/// Adds the ref to the manifest by compare-and-swap while no ref of that
/// name, or nested with it, is there, then to the bare repo. The objects are already in the
/// bucket's packs, so no pack is written.
///
/// Never creates the manifest: the ref was deleted from one, so a repo without
/// it was purged meanwhile, or is damaged and needs all its refs back.
async fn recreate_local(resolved: &ResolvedRepo, bare_repo: &std::path::Path, record: &PendingDeletion) -> Result<()> {
    let (ref_name, sha) = (&record.ref_name, &record.expected_sha);
    for attempt in 1..=RESTORE_MAX_RETRIES {
        let (mut manifest, etag) = resolved.remote.get_manifest().await?;
        if etag.is_none() {
            bail!("the repo was purged or lost its list of refs, '{ref_name}' was not restored");
        }
        match manifest.refs.get(ref_name) {
            Some(current) if current == sha => return Ok(()),
            Some(current) => return Err(RestoreRefused::RefExists { sha: current.clone() }.into()),
            None => {}
        }
        refuse_nested(&manifest, ref_name)?;
        manifest.refs.insert(ref_name.clone(), sha.clone());
        crate::pulled_refs::give_head(&mut manifest, ref_name);
        match resolved.remote.put_manifest(&manifest, etag.as_deref()).await? {
            Cas::Ok => {
                // Best-effort: the manifest is what every reader goes by,
                // and the next `open_mirror` brings the bare repo in line.
                if let Err(e) = gitquarry_core::git::update_ref(bare_repo, ref_name, sha).await {
                    warn!(repo = %resolved.uid, ref_name, error = %format!("{e:#}"), "restored in the manifest, not yet in the bare repo");
                }
                return Ok(());
            }
            Cas::Conflict if attempt < RESTORE_MAX_RETRIES => gitquarry_core::storage::cas_retry_backoff(attempt).await,
            Cas::Conflict => break,
        }
    }
    bail!(
        "too many CAS conflicts restoring '{ref_name}' in the manifest (giving up after {RESTORE_MAX_RETRIES} attempts)"
    )
}

/// Pushes the record's sha to the forge under a lease that the ref must not
/// exist ([git-push: --force-with-lease](https://git-scm.com/docs/git-push#Documentation/git-push.txt---force-with-leaseltrefnamegt),
/// an empty `<expect>`).
async fn recreate_remote(mirror: &ExternalMirror, bare_repo: &std::path::Path, record: &PendingDeletion) -> Result<()> {
    let (ref_name, sha) = (&record.ref_name, &record.expected_sha);
    let pushed = crate::git_remote::push_atomic_with_leases(
        bare_repo,
        &mirror.remote_url,
        mirror.token.expose(),
        &[(ref_name.clone(), String::new())],
        &[format!("{sha}:{ref_name}")],
    )
    .await;
    let Err(e) = pushed else {
        return Ok(());
    };
    let error = format!("{e:#}");
    // Read off the raw text, as `apply::classify_push_error` does: redacting
    // the token can cut through these words.
    if error.contains("stale info") {
        let now = crate::git_remote::ls_remote_refs(&mirror.remote_url, mirror.token.expose())
            .await
            .ok()
            .and_then(|mut refs| refs.remove(ref_name));
        if let Some(now) = now {
            return Err(RestoreRefused::RefExists { sha: now }.into());
        }
    }
    bail!(
        "the forge refused the restore: {}",
        crate::git_remote::redact_secrets(&error, &[mirror.token.expose()])
    )
}

/// Marks the record restored by compare-and-swap, so two restores of one
/// record can't both count.
async fn mark_restored(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror_id: &str,
    name: &str,
    actor: &str,
) -> Result<()> {
    let backend = ctx.backend();
    let collection = pending::pending_collection(&resolved.uid, mirror_id);
    for attempt in 1..=RESTORE_MAX_RETRIES {
        let (record, etag) = collection
            .get::<PendingDeletion>(backend.as_ref(), &ctx.cipher, name)
            .await?;
        let Some(mut record) = record.filter(|r| r.status == PendingStatus::Applied) else {
            return Err(RestoreRefused::NoRecord.into());
        };
        record.status = PendingStatus::Restored;
        record.restored_by = Some(actor.to_string());
        record.restored_at = Some(pending::now());
        match collection
            .put(backend.as_ref(), &ctx.cipher, name, &record, etag.as_deref())
            .await?
        {
            Cas::Ok => return Ok(()),
            Cas::Conflict if attempt < RESTORE_MAX_RETRIES => gitquarry_core::storage::cas_retry_backoff(attempt).await,
            Cas::Conflict => break,
        }
    }
    bail!("too many CAS conflicts marking the deletion record '{name}' restored")
}

/// Records the restored sha as synced only when the other side holds it
/// too; otherwise drops whatever the mirror remembers of the ref, so the
/// next run takes it for a ref new to the other side rather than for a
/// deletion to make again (see the module's doc).
///
/// Only the local side is read for a remote-side restore; a local-side
/// restore doesn't ask the forge and leaves recording to the next run,
/// which records a ref both sides agree on by itself.
///
/// Logged, not returned: the ref is restored either way.
async fn settle_last_synced(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    record: &PendingDeletion,
) {
    let (backend, uid, ref_name) = (ctx.backend(), &resolved.uid, &record.ref_name);
    let both_sides = match record.side {
        DeletionSide::Remote => match resolved.remote.get_manifest().await {
            Ok((manifest, _etag)) => manifest.refs.get(ref_name) == Some(&record.expected_sha),
            Err(e) => {
                warn!(repo = %uid, mirror = %mirror.id, ref_name, error = %format!("{e:#}"), "restored, couldn't read the manifest");
                false
            }
        },
        DeletionSide::Local => false,
    };
    let settled = match both_sides {
        true => {
            access::update_last_synced(
                backend.as_ref(),
                &ctx.cipher,
                uid,
                &mirror.id,
                ref_name,
                &record.expected_sha,
            )
            .await
        }
        false => access::forget_ref(backend.as_ref(), &ctx.cipher, uid, &mirror.id, ref_name).await,
    };
    if let Err(e) = settled {
        warn!(repo = %uid, mirror = %mirror.id, ref_name, error = %format!("{e:#}"), "restored, couldn't update what the mirror remembers of it");
    }
}

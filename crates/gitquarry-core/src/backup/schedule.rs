//! Running a backup: once now, or forever on a schedule.
//!
//! The schedule keeps no state in memory. Every check re-reads
//! `.conf/global.json` and asks the stored run records when the last backup
//! finished, so enabling a backup (or changing its interval, or its
//! destination) takes effect on the next check without a restart, and a
//! process that dies mid-night doesn't lose track of whether the night's
//! backup already happened.

use crate::app::AppContext;
use crate::backup::dest::{self, Dest, Source};
use crate::backup::inventory::{Class, Selection};
use crate::backup::replica_floor::ReplicaFloor;
use crate::backup::report::{self, BackupRun, Outcome, Trigger};
use crate::backup::{prune, replica, replica_mark, snapshot, source_gaps};
use crate::crypto::Cipher;
use crate::lease::{self, Lease};
use crate::maintenance::repack::ReadKeptObjects;
use crate::storage::entities::ServerSettings;
use crate::storage::uncached::Uncached;
use crate::storage::{Backend, settings};
use anyhow::{Context, Result};
use gitquarry_wire::time::unix_secs;
use gitquarry_wire::without_contents;
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, info, warn};

/// How often a backup runs when nothing says otherwise.
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// Floor on the configured interval. A backup walks the whole bucket, so a
/// mistyped `"1s"` wouldn't be an aggressive schedule, it would be a
/// permanent listing loop against the storage provider — clamped up rather
/// than rejected, since the intent ("as often as possible") is still served.
pub const MIN_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// How often the loop wakes to *consider* running. Deliberately much shorter
/// than [`DEFAULT_INTERVAL`]: the decision is "has it been long enough",
/// re-derived from settings each time, so a shorter tick is what makes a
/// settings change take effect promptly. Each tick that decides not to run
/// costs one settings read and one small listing.
const CHECK_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Name of the lease ([`crate::lease`]) a scheduled run holds, so that two
/// servers on one bucket never start the same due backup.
pub const LEASE: &str = "backup";

/// The interval `settings` asks for, clamped to [`MIN_INTERVAL`]. An
/// unparseable value falls back to the default rather than disabling the
/// backup: a typo in a duration must not silently mean "no backups".
pub fn interval(settings: &ServerSettings) -> Duration {
    settings
        .backup_interval
        .as_deref()
        .and_then(|raw| match crate::mirror::gc::parse_age(raw) {
            Ok(d) => Some(d),
            Err(e) => {
                warn!(backup_interval = ?raw, error = %e, "invalid backup_interval, using the default");
                None
            }
        })
        .unwrap_or(DEFAULT_INTERVAL)
        .max(MIN_INTERVAL)
}

/// Runs one backup now and returns its record.
///
/// `Err` only when the run record itself can't be read or written — an
/// unresolvable destination, a passphrase mismatch, a listing that fails are
/// all recorded *in* the returned run (`Outcome::Failed`, with the reason),
/// because a failed backup is something an operator has to be able to see
/// afterwards, not just something that logged once.
///
/// `kept_objects` is for the retention, see [`prune::prune_replica`].
pub async fn run_once(ctx: &AppContext, trigger: Trigger, kept_objects: ReadKeptObjects) -> Result<BackupRun> {
    let backend = ctx.backend();
    let source = Source {
        bucket_name: &ctx.bucket,
        backend: &backend,
        cipher: &ctx.cipher,
        config_path: &ctx.config_path,
    };
    run_for(&source, trigger, Overrides::default(), kept_objects).await
}

/// What one run does other than the instance's settings say, without editing them:
/// the flags of `gitquarry backup`. `None` follows the settings.
#[derive(Debug, Default)]
pub struct Overrides<'a> {
    pub dest: Option<&'a str>,
    pub selection: Option<Selection>,
    pub blobs: Option<snapshot::Blobs>,
    /// No setting asks for [`ReplicaFloor::Raise`]: a schedule would then do it
    /// to a replica nobody meant to give up.
    pub replica_floor: ReplicaFloor,
}

/// [`run_once`] without an [`AppContext`] — what `gitquarry backup` uses,
/// since an operator command has a backend, a cipher and a config path but
/// none of the rest of a running server (mirrors dir, ssh bind, event bus).
pub async fn run_for(
    source: &Source<'_>,
    trigger: Trigger,
    overrides: Overrides<'_>,
    kept_objects: ReadKeptObjects,
) -> Result<BackupRun> {
    let backend = source.backend;
    let settings = settings_now(backend, source.cipher)
        .await
        .context("reading the instance settings")?;

    let configured = overrides
        .dest
        .unwrap_or(settings.backup_dest.as_deref().unwrap_or_default());
    let mut run = BackupRun::starting(configured, trigger);
    report::save(backend.as_ref(), source.cipher, &run).await?;

    if let Err(e) = execute(source, &settings, overrides, kept_objects, &mut run).await {
        run.fail(without_contents(&e));
    } else {
        run.finish();
    }
    report::save(backend.as_ref(), source.cipher, &run).await?;
    // Best-effort: a report collection that didn't get trimmed is untidy,
    // never wrong, and must not turn a successful backup into a failed one.
    if let Err(e) = report::prune_old_runs(backend.as_ref(), source.cipher).await {
        warn!(error = %e, "couldn't prune old backup run records");
    }
    Ok(run)
}

/// The settings as the bucket holds them, past the read cache: another process may have just
/// raised a retention, and what a run deletes by the old one is gone.
async fn settings_now(backend: &Arc<dyn Backend>, cipher: &Cipher) -> Result<ServerSettings> {
    let (settings, _etag) = settings::get_settings(&Uncached(Arc::clone(backend)), cipher).await?;
    Ok(settings)
}

/// The run itself. Split out so [`run_for`] has exactly one place to turn an
/// error into a recorded failure.
async fn execute(
    source: &Source<'_>,
    settings: &ServerSettings,
    overrides: Overrides<'_>,
    kept_objects: ReadKeptObjects,
    run: &mut BackupRun,
) -> Result<()> {
    let configured = overrides
        .dest
        .or(settings.backup_dest.as_deref())
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .context("no backup destination configured (set one at /_settings/backup)")?;
    let target = Dest::parse(configured)?;

    let backend = source.backend;
    let resolved = dest::resolve(&target, source).await?;
    let selection = overrides
        .selection
        .unwrap_or_else(|| Selection::from_settings(settings));
    let concurrency = settings
        .backup_concurrency
        .map(|n| n as usize)
        .unwrap_or(replica::DEFAULT_CONCURRENCY);

    if resolved.replica {
        // Installed (or checked) before anything else is written, and then
        // proven openable with the destination's *own* configured
        // passphrase. `replica::sync` re-checks the config itself, which
        // costs two small reads and keeps that function safe to call on its
        // own; the order here is what matters — a destination filled with
        // data before it has an encryption config can never be given one.
        replica::ensure_same_data_key(backend.as_ref(), resolved.backend.as_ref()).await?;
        resolved.verify_openable().await?;
        replica::sync(
            backend,
            source.cipher,
            &resolved.backend,
            selection,
            concurrency,
            overrides.replica_floor,
            run,
        )
        .await?;
    }

    // The snapshot half: only worth taking when one of the classes it
    // captures is in scope at all.
    let blobs = overrides
        .blobs
        .unwrap_or_else(|| snapshot::Blobs::from_settings(settings));
    let classes = snapshot::classes(&selection, blobs);
    if settings.backup_snapshot.unwrap_or(true) && !classes.is_empty() {
        // The snapshot id is the run's own id: one identifier for both
        // halves, and `report::BackupRun::id`'s shape already satisfies
        // `validate::validate_backup_id`.
        let snapshot_id = run.id.clone();
        let manifest = snapshot::capture(
            backend,
            source.cipher,
            &resolved.backend,
            &resolved.cipher,
            &snapshot_id,
            &classes,
            concurrency,
            run,
        )
        .await?;
        run.snapshot_id = Some(manifest.id);
    }

    if selection.includes(Class::Entities) {
        let replica = resolved.replica.then_some(&resolved.backend);
        source_gaps::note_versions_without_blobs(backend, replica, source.cipher, concurrency, run).await?;
    }

    // Retention last, and only what's explicitly configured. Every branch
    // here deletes real data at the destination, which is why none of them
    // has a default: an unset field means "keep it", not "keep some
    // reasonable amount".
    //
    // None of it after a failure: what the source no longer has may be what
    // the destination still needs in place of the object that didn't copy,
    // and the snapshots past `backup_keep` may be the last complete ones.
    //
    // Each is read again right before it applies: the copy above, or the pass
    // before it, can take hours, and a retention raised meanwhile is obeyed.
    if run.failures_total > 0 {
        warn!(
            failures = run.failures_total,
            "backup retention skipped: it only runs after a backup with no failures"
        );
        return Ok(());
    }
    if resolved.replica
        && let Some(days) = settings_now(backend, source.cipher).await?.backup_delete_grace_days
    {
        let now = unix_secs();
        let outcome = prune::prune_replica(
            backend,
            &resolved.backend,
            &resolved.cipher,
            selection,
            u64::from(days) * 86400,
            now,
            kept_objects,
        )
        .await?;
        if outcome.deleted > 0 || outcome.noted > 0 {
            info!(
                deleted = outcome.deleted,
                noted = outcome.noted,
                cleared = outcome.cleared,
                "backup retention applied"
            );
        }
        run.note_kept(outcome.kept, outcome.kept_total);
    }
    if let Some(keep) = settings_now(backend, source.cipher).await?.backup_keep {
        // After the replica's own retention: a copy it still holds spares a snapshot.
        let outcome = prune::prune_snapshots(
            backend,
            source.cipher,
            &resolved.backend,
            &resolved.cipher,
            keep,
            kept_objects,
        )
        .await?;
        run.note_kept(outcome.kept, outcome.kept_total);
    }
    if resolved.replica
        && let Some(months) = settings_now(backend, source.cipher).await?.backup_audit_keep_months
    {
        prune::prune_audit_months(&resolved.backend, months).await?;
    }
    Ok(())
}

/// Checks every [`CHECK_INTERVAL`] whether a backup is due, and runs one when
/// it is, until a drain starts. Meant to run detached
/// ([`crate::shutdown::Shutdown::spawn_periodic`]), same as
/// `mirror::gc::run_periodic_sweep` and `mirror::deleted_repo_sweep` — a
/// failed backup must never take down ssh://, git-smart-HTTP or the web UI.
pub async fn run_periodic(ctx: Arc<AppContext>, kept_objects: ReadKeptObjects) {
    let mut ticker = tokio::time::interval(CHECK_INTERVAL);
    while ctx.shutdown.next_tick(&mut ticker).await {
        match run_if_due(&ctx, kept_objects).await {
            Ok(Some(run)) if run.outcome == Outcome::Failed => {
                warn!(
                    reason = run.error.as_deref().unwrap_or("no reason recorded"),
                    "scheduled backup failed"
                );
            }
            Ok(_) => {}
            Err(e) => warn!(error = %without_contents(&e), "scheduled backup not checked or not recorded"),
        }
    }
}

/// One check of the schedule: runs the backup when one is due, and returns
/// its record. `None` when none is due, when another server on this bucket
/// holds the backup's lease ([`LEASE`]), when this one is on its way out
/// (from [`crate::shutdown::Shutdown::withdraw`] on): its successor runs it, or
/// when the bucket is a backup's replica ([`replica_mark`]): its settings are a
/// copy of the source's, so the run would write to the source's destination.
///
/// The lease is kept for the whole run, and a run goes on even if the lease
/// is lost on the way: whoever takes it next finds this run's `Running`
/// record and waits an interval ([`due`]), so cutting it here would only
/// leave the bucket with no backup at all.
///
/// # Errors
///
/// The settings, the run records, the replica mark or the lease couldn't be
/// read or written.
pub async fn run_if_due(ctx: &AppContext, kept_objects: ReadKeptObjects) -> Result<Option<BackupRun>> {
    // Before the lease, which costs writes: most checks end here.
    if ctx.shutdown.is_withdrawn() || !due(ctx).await? {
        return Ok(None);
    }
    if replica_mark::is_replica(ctx.backend().as_ref()).await? {
        debug!(
            mark = replica_mark::KEY,
            "scheduled backup skipped: this bucket is a backup's replica"
        );
        return Ok(None);
    }
    let Some(lease) = Lease::try_acquire(&ctx.backend, &ctx.cipher, LEASE, lease::TTL).await? else {
        debug!(
            lease = LEASE,
            "scheduled backup left to the instance that holds its lease"
        );
        return Ok(None);
    };
    // Asked again now that nobody else can start one: the holder before this
    // one may have run this very backup since the check above.
    let run = match due(ctx).await {
        Ok(true) => run_once(ctx, Trigger::Scheduled, kept_objects).await.map(Some),
        Ok(false) => Ok(None),
        Err(e) => Err(e),
    };
    lease.release().await;
    run
}

/// Whether enough time has passed since the last run for another one to be
/// due. Reads the answer out of the bucket rather than remembering it, so a
/// restart doesn't reset the clock. Two instances sharing the bucket can both
/// be answered `true` at once; [`run_if_due`] is what keeps them from both
/// running it.
async fn due(ctx: &AppContext) -> Result<bool> {
    let backend = ctx.backend();
    let settings = settings_now(&backend, &ctx.cipher).await?;
    if !settings.backup_enabled || settings.backup_dest.as_deref().unwrap_or_default().trim().is_empty() {
        return Ok(false);
    }
    let recent = report::list_recent(backend.as_ref(), &ctx.cipher, 1).await?;
    let Some(last) = recent.first() else {
        // Never backed up: due immediately, which is the useful behavior the
        // first time someone turns this on.
        return Ok(true);
    };
    // A run still marked `Running` is either genuinely in flight or was
    // killed mid-pass. Either way, starting a second one against the same
    // destination would just have the two fight over the same keys — wait
    // for the interval to pass from when it *started* before trying again.
    let since = last.finished_at.unwrap_or(last.started_at);
    let now = unix_secs();
    Ok(now.saturating_sub(since) >= interval(&settings).as_secs())
}

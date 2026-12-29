//! `gitquarry backup`: runs one backup now, by hand or from cron, and
//! prints what it copied.
//!
//! Same run, same recorded report, same destination rules as the scheduled
//! job (`gitquarry_core::backup::schedule`) — this is a second trigger for
//! it, not a second implementation. An instance that would rather drive
//! backups from the host's own cron than from the server's internal timer
//! just leaves `backup_enabled` off and calls this.

use anyhow::{Context, Result, bail};
use gitquarry_core::backup::dest::Source;
use gitquarry_core::backup::inventory::{Class, Selection};
use gitquarry_core::backup::replica_floor::{RAISE_FLAG, ReplicaFloor};
use gitquarry_core::backup::report::{BackupRun, Outcome, Trigger};
use gitquarry_core::backup::schedule::{self, Overrides};
use gitquarry_core::backup::snapshot::Blobs;
use gitquarry_core::maintenance::repack::ReadKeptObjects;
use gitquarry_core::{config, storage};
use tracing::{info, warn};

const USAGE: &str = "\
usage:
  gitquarry backup [--bucket NAME] [--dest DEST] [--minimal] [--with-derived]
                   [--snapshot-blobs] [--raise-replica-floor]

Copies the whole instance to its configured backup destination: a
byte-for-byte replica at the same keys, plus (unless turned off in
settings) a re-sealed snapshot of the mutable config set.

  --dest DEST      back up somewhere other than the configured destination,
                   without editing settings. One of:
                     bucket:<name>  a [buckets.<name>] section of gitquarry.toml
                     path:/abs/dir  a directory
                     self           this same bucket (snapshot only)
  --minimal        skip the audit trail and the rebuildable caches
  --with-derived   also copy the rebuildable caches (search index,
                   signature cache, backfillable indexes)
  --snapshot-blobs also put git data, LFS objects and release files in the
                   snapshot. Every snapshot then holds a full copy of them:
                   its size is the whole blob set, each run
  --raise-replica-floor
                   write to a replica that older releases can still open,
                   although after this run they can't. Without it such a
                   backup is refused with no object written there, because
                   the replica may be the only way back to the release before
                   this one (opening a path: replica changes the bytes of its
                   s3db.redb file, but not what it holds). Once is enough:
                   later backups don't need it

These flags override what settings say for this one run only. The run is
recorded in the bucket either way, and shows up at /_settings/backup.";

/// What the command line asked for. `None` from [`parse_args`] means `--help`
/// was asked for and already printed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Args {
    pub bucket: Option<String>,
    pub dest: Option<String>,
    /// The class selection to use for this run only, `None` to follow
    /// whatever the instance's settings say.
    pub selection: Option<Selection>,
    /// `Some` with `--snapshot-blobs`; `None` follows the instance's settings.
    pub snapshot_blobs: Option<Blobs>,
    pub replica_floor: ReplicaFloor,
}

pub fn parse_args(rest: &[String]) -> Result<Option<Args>> {
    let mut args = Args::default();
    let mut minimal = false;
    let mut with_derived = false;
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--bucket" => args.bucket = Some(it.next().cloned().context("--bucket needs a value")?),
            "--dest" => args.dest = Some(it.next().cloned().context("--dest needs a value")?),
            "--minimal" => minimal = true,
            "--with-derived" => with_derived = true,
            "--snapshot-blobs" => args.snapshot_blobs = Some(Blobs::Capture),
            RAISE_FLAG => args.replica_floor = ReplicaFloor::Raise,
            "--help" | "-h" => {
                println!("{USAGE}"); // stdout, not tracing, because --help output is the CLI's answer
                return Ok(None);
            }
            other => bail!("unexpected argument: {other}\n\n{USAGE}"),
        }
    }
    if minimal && with_derived {
        bail!("--minimal and --with-derived contradict each other\n\n{USAGE}");
    }
    args.selection = if minimal {
        Some(Selection::minimal())
    } else if with_derived {
        Some(Selection {
            derived: true,
            ..Selection::default()
        })
    } else {
        None
    };
    Ok(Some(args))
}

/// The command. `kept_objects` is handed to [`schedule::run_for`] unchanged.
pub async fn run(rest: &[String], kept_objects: ReadKeptObjects) -> Result<()> {
    let Some(args) = parse_args(rest)? else {
        return Ok(());
    };
    let Args {
        bucket: bucket_arg,
        dest: dest_override,
        selection,
        snapshot_blobs,
        replica_floor,
    } = args;

    let config_path = config::Config::resolve_path()?;
    let conf =
        config::Config::load_from(&config_path).with_context(|| format!("couldn't read {}", config_path.display()))?;
    let bucket = match bucket_arg {
        Some(b) => b,
        None => conf
            .default_bucket_name()
            .map(str::to_string)
            .context("--bucket NAME required (config has more than one bucket and no default_bucket)")?,
    };
    let bucket_cfg = conf.bucket(&bucket)?.clone();
    let backend = storage::build_backend(&bucket_cfg)?.backend;
    let cipher = std::sync::Arc::new(
        gitquarry_core::crypto::bootstrap::open_cipher(backend.as_ref(), bucket_cfg.passphrase.expose()).await?,
    );
    gitquarry_core::migrations::ensure_readable(backend.as_ref(), &cipher).await?;

    let source = Source {
        bucket_name: &bucket,
        backend: &backend,
        cipher: &cipher,
        config_path: &config_path,
    };
    let run = schedule::run_for(
        &source,
        Trigger::Cli,
        Overrides {
            dest: dest_override.as_deref(),
            selection,
            blobs: snapshot_blobs,
            replica_floor,
        },
        kept_objects,
    )
    .await?;
    print_report(&run);

    // A non-zero exit for anything but a clean run: this is meant to be
    // driven from cron, where the exit code is the only thing that gets
    // noticed.
    match run.outcome {
        Outcome::Ok => Ok(()),
        Outcome::Partial => bail!("{} object(s) failed to copy", run.failures_total),
        Outcome::Failed => bail!("{}", run.error.as_deref().unwrap_or("the backup didn't run")),
        // `run_for` always stamps a final outcome before returning, so this
        // is unreachable in practice — reported rather than assumed away.
        Outcome::Running => bail!("the run never finished recording its outcome"),
    }
}

fn print_report(run: &BackupRun) {
    let totals = run.totals();
    info!("gitquarry: backup {} -> {}", run.id, run.dest);
    if let Some(secs) = run.duration_secs() {
        info!("  took {secs}s");
    }
    for class in Class::REPORTABLE {
        let Some(stat) = run.classes.get(class.label()) else {
            continue;
        };
        info!(
            "  {:<10} copied {:>7}  skipped {:>7}  failed {:>5}  ({} bytes)",
            class.label(),
            stat.copied,
            stat.skipped,
            stat.failed,
            stat.bytes_copied
        );
    }
    info!(
        "  total      copied {:>7}  skipped {:>7}  failed {:>5}",
        totals.copied, totals.skipped, totals.failed
    );
    if let Some(id) = &run.snapshot_id {
        info!("  snapshot   {id}");
    }
    if !run.unknown_keys.is_empty() {
        // Copied regardless — this is the nudge to go classify them in
        // `backup::inventory`, not a warning that anything was lost.
        info!("  unclassified objects copied (worth classifying):");
        for key in &run.unknown_keys {
            info!("    - {key}");
        }
    }
    if !run.broken_versions.is_empty() {
        warn!(
            "  package versions published here that lack some of their files or can't be read ({} total, first {}); a \
             missing file can't be downloaded until it is copied back from the replica, if it is there, or the same \
             bytes are published again:",
            run.broken_versions_total,
            run.broken_versions.len()
        );
        for version in &run.broken_versions {
            warn!("    - {version}");
        }
    }
    if !run.kept.is_empty() {
        warn!(
            "  kept by retention, as the last copy of something this server lost and still needs, or that can't be told \
             ({} total, first {}); copy it back from the backup:",
            run.kept_total,
            run.kept.len()
        );
        for kept in &run.kept {
            warn!("    - {kept}");
        }
    }
    if !run.incomplete_versions.is_empty() {
        warn!(
            "  package versions deleted here that the replica keeps without some of their files ({} total, first {}); \
             no backup can copy those any more, so a restore from the replica can't bring these versions back whole:",
            run.incomplete_versions_total,
            run.incomplete_versions.len()
        );
        for version in &run.incomplete_versions {
            warn!("    - {version}");
        }
    }
    if !run.failures.is_empty() {
        warn!(
            "  failures ({} total, first {}):",
            run.failures_total,
            run.failures.len()
        );
        for failure in &run.failures {
            warn!("    - {failure}");
        }
    }
}

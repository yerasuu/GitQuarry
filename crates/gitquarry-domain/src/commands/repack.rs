//! `gitquarry repack <repo>`: the operator command over
//! [`gitquarry_core::maintenance::repack`], which does the work and documents
//! what is kept and why. This side parses the flags, opens the bucket and
//! reports.

use anyhow::{Context, Result, bail};
use gitquarry_core::app::Locks;
use gitquarry_core::crypto::Cipher;
use gitquarry_core::maintenance::repack::{self as core_repack, KeptObject, RepackOutcome};
use gitquarry_core::storage::Backend;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::{config, git, storage, validate};
use std::sync::Arc;
use tracing::info;

const USAGE: &str = "\
usage:
  gitquarry repack <repo> [--bucket NAME] [--max-pack-size BYTES] [--apply]

Consolidates a repo's accumulated packs (one per push) into as few new
ones as fit under the pack-size cap. Without --apply it only reports how
many packs there are and how much they weigh, without touching anything.

Downloads every pack to a temporary local mirror, runs 'git repack -a -d
--max-pack-size=<bytes>' there, uploads the new pack(s), confirms they
landed, and only then deletes the old ones. Rewrites refs.json with the
same refs, so that pushes in progress notice -- the served content doesn't
change, only how it's packed underneath.

Objects no ref reaches are dropped, except those of a branch or tag an
external mirror deleted, or a sha a forced mirror sync overwrote, whose
record is still within the mirror's applied_retention_days (30 by default):
those are kept so the ref can be restored ('gitquarry mirror restore', or
the mirrors tab). A record whose objects are already missing is reported and
skipped.

--max-pack-size BYTES defaults to 1 GiB: large enough that a typical repo
still repacks into one pack, small enough that a huge repo's history
never collapses into one unbounded file.

It can run beside a server: a push or merge in progress notices the repack
and uploads its objects again, or is told to retry. What lands during the
repack isn't in the consolidated pack; the next repack takes it in. The
server must run this same version or a later one -- up to 0.7.0 a push or
merge doesn't notice and can be lost, so stop such a server first.";

/// The command. `kept_objects` is handed to
/// [`core_repack::repack_repo`] unchanged; see there for when it is called.
///
/// # Errors
///
/// Any failure of `kept_objects` stops the command before anything is
/// deleted: what it couldn't read might need keeping.
pub async fn run(
    rest: &[String],
    kept_objects: impl AsyncFn(&dyn Backend, &Cipher, &Uid) -> Result<Vec<KeptObject>>,
) -> Result<()> {
    let mut bucket_arg: Option<String> = None;
    let mut apply = false;
    let mut repo_arg: Option<String> = None;
    let mut max_pack_size_bytes = git::DEFAULT_MAX_PACK_SIZE_BYTES;
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--bucket" => bucket_arg = Some(it.next().cloned().context("--bucket needs a value")?),
            "--max-pack-size" => {
                let raw = it.next().context("--max-pack-size needs a value, in bytes")?;
                max_pack_size_bytes = raw
                    .parse()
                    .with_context(|| format!("--max-pack-size: {raw:?} is not a byte count"))?;
                anyhow::ensure!(max_pack_size_bytes > 0, "--max-pack-size must be greater than 0");
            }
            "--apply" => apply = true,
            "--help" | "-h" => {
                println!("{USAGE}"); // stdout, not tracing, because --help output is the CLI's answer
                return Ok(());
            }
            other if !other.starts_with('-') && repo_arg.is_none() => repo_arg = Some(other.to_string()),
            other => bail!("unexpected argument: {other}\n\n{USAGE}"),
        }
    }
    let repo = repo_arg.context(format!("missing repo\n\n{USAGE}"))?;
    let repo = validate::sanitize_path(&repo)?;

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
    let cipher = Arc::new(
        gitquarry_core::crypto::bootstrap::get_or_create_cipher(backend.as_ref(), bucket_cfg.passphrase.expose())
            .await?,
    );
    gitquarry_core::migrations::ensure_readable(backend.as_ref(), &cipher).await?;
    let repo_uid = storage::settings::resolve_repo_name(backend.as_ref(), &cipher, &repo)
        .await?
        .with_context(|| format!("repo '{repo}' doesn't exist in bucket '{bucket}'"))?;
    let before = core_repack::pack_stats(backend.as_ref(), &repo_uid).await?;
    if before.count <= 1 {
        info!(
            "gitquarry: '{repo}' already has {} pack(s), nothing to consolidate.",
            before.count
        );
        return Ok(());
    }
    info!(
        "gitquarry: '{repo}' has {} packs ({} total).",
        before.count,
        human_bytes(before.bytes)
    );
    if !apply {
        info!("(dry-run -- run again with --apply to consolidate)");
        return Ok(());
    }

    // No server shares this process, so these locks guard nothing but this
    // run; `repack_repo` is safe beside a server without them.
    let locks = Locks::default();
    match core_repack::repack_repo(&backend, &cipher, &repo_uid, max_pack_size_bytes, &locks, kept_objects).await? {
        RepackOutcome::AlreadyPacked(stats) => {
            info!(
                "gitquarry: '{repo}' already has {} pack(s), nothing to consolidate.",
                stats.count
            );
        }
        RepackOutcome::Repacked {
            before,
            after,
            deleted,
            kept,
        } => {
            if kept > 0 {
                info!(
                    "gitquarry: keeping the objects of {kept} deleted or overwritten ref(s) that can still be restored."
                );
            }
            info!(
                "gitquarry: done -- {} packs ({}) -> {} packs ({}), {deleted} old one(s) deleted.",
                before.count,
                human_bytes(before.bytes),
                after.count,
                human_bytes(after.bytes),
            );
        }
    }
    Ok(())
}

pub fn human_bytes(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "K", "M", "G", "T"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes}B")
    } else {
        format!("{value:.1}{}", UNITS[unit])
    }
}

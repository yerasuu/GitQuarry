//! Local mirror cache eviction.
//!
//! A mirror under `mirrors_root` is disposable: it's always re-derivable
//! from S3 (see [`crate::app::AppContext::open_mirror`]), so it's trimmed
//! like a cache instead of left to grow forever. Two independent limits:
//! - age: a mirror nobody has queried in `mirror_max_age` gets removed.
//! - size: if the mirrors dir is still over `mirror_max_size_bytes` after
//!   age-based eviction, the least-recently-queried survivors get removed
//!   (oldest first) until it's back under the cap.

use crate::app::AppContext;
use crate::storage::uid::Uid;
use anyhow::{Context, Result, bail};
use futures::stream::{self, StreamExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tracing::{info, warn};

/// Touched every time a mirror is opened; its mtime is the "last queried"
/// signal the sweep uses. A dedicated file instead of one of git's own
/// (HEAD, refs, packs) because those only change when the mirror's
/// *content* changes, not on every read-only request that uses it.
const LAST_ACCESS_MARKER: &str = ".gitquarry-last-access";

/// How often the sweep runs. Coarser than `mirror_max_age`'s granularity
/// (days) on purpose: cheap to run, no reason to make this configurable too.
const SWEEP_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// How stale the marker has to be before a read-only open rewrites it. The
/// sweep's own threshold is `mirror_max_age`, days at the shortest, so
/// resolution finer than this buys nothing — while a mirror being browsed
/// hard would otherwise take one filesystem write per page view, on a path
/// (`app::AppContext::open_mirror_read`) whose whole point is not writing.
const TOUCH_DEBOUNCE: Duration = Duration::from_secs(15 * 60);

/// [`touch_last_access`], skipped when the marker is already recent enough
/// to say the same thing — see [`TOUCH_DEBOUNCE`].
pub async fn touch_last_access_if_stale(mirror_path: &Path) -> Result<()> {
    let marker = mirror_path.join(LAST_ACCESS_MARKER);
    if let Ok(meta) = tokio::fs::metadata(&marker).await
        && let Ok(modified) = meta.modified()
        && modified.elapsed().is_ok_and(|age| age < TOUCH_DEBOUNCE)
    {
        return Ok(());
    }
    touch_last_access(mirror_path).await
}

/// [`touch_last_access`], but only for a mirror that has no marker at all
/// — a mirror the startup prewarm just created. Without it `list_mirrors`
/// reads that mirror as `UNIX_EPOCH` old and the next sweep evicts exactly
/// what the prewarm just downloaded; with it, a mirror that *does* have a
/// marker keeps the mtime real traffic gave it, so restarting can't flatten
/// the sweep's least-recently-queried order.
pub async fn touch_last_access_if_missing(mirror_path: &Path) -> Result<()> {
    let marker = mirror_path.join(LAST_ACCESS_MARKER);
    if tokio::fs::try_exists(&marker).await.unwrap_or(false) {
        return Ok(());
    }
    touch_last_access(mirror_path).await
}

pub async fn touch_last_access(mirror_path: &Path) -> Result<()> {
    let marker = mirror_path.join(LAST_ACCESS_MARKER);
    tokio::fs::write(&marker, b"")
        .await
        .with_context(|| format!("updating {}", marker.display()))
}

/// Parses `"<number><unit>"` with `unit` in `s`/`m`/`h`/`d` (seconds,
/// minutes, hours, days) — e.g. `"3d"`, `"12h"`.
pub fn parse_age(s: &str) -> Result<Duration> {
    let (num, unit) = split_number_unit(s)?;
    let secs = match unit {
        "s" => num,
        "m" => num.saturating_mul(60),
        "h" => num.saturating_mul(3600),
        "d" => num.saturating_mul(86400),
        other => bail!("invalid time unit '{other}' in '{s}' (use s/m/h/d)"),
    };
    Ok(Duration::from_secs(secs))
}

/// Parses `"<number><unit>"` with `unit` in `B`/`K`/`M`/`G` (bytes, KiB,
/// MiB, GiB; case-insensitive, `B` optional) — e.g. `"5G"`, `"512M"`.
pub fn parse_size(s: &str) -> Result<u64> {
    let (num, unit) = split_number_unit(s)?;
    let bytes = match unit.to_ascii_uppercase().as_str() {
        "" | "B" => num,
        "K" => num.saturating_mul(1024),
        "M" => num.saturating_mul(1024 * 1024),
        "G" => num.saturating_mul(1024 * 1024 * 1024),
        other => bail!("invalid size unit '{other}' in '{s}' (use B/K/M/G)"),
    };
    Ok(bytes)
}

fn split_number_unit(s: &str) -> Result<(u64, &str)> {
    let s = s.trim();
    let split_at = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (num, unit) = s.split_at(split_at);
    let num: u64 = num
        .parse()
        .with_context(|| format!("invalid value: '{s}' (expected a number followed by a unit)"))?;
    Ok((num, unit))
}

struct MirrorInfo {
    repo_name: String,
    path: PathBuf,
    last_access: SystemTime,
    size_bytes: u64,
}

/// Runs [`sweep_once`] on [`SWEEP_INTERVAL`] until a drain starts. A sweep
/// failure (a transient I/O error walking `mirrors_root`, say) is logged and
/// retried next tick — it must never take down ssh:// or the web UI, so this
/// is meant to run detached ([`crate::shutdown::Shutdown::spawn_periodic`]), not
/// inside the same `tokio::select!` as the servers.
pub async fn run_periodic_sweep(ctx: Arc<AppContext>) {
    let mut ticker = tokio::time::interval(SWEEP_INTERVAL);
    while ctx.shutdown.next_tick(&mut ticker).await {
        if let Err(e) = sweep_once(&ctx).await {
            warn!(error = %e, "mirror sweep failed");
        }
    }
}

/// How many mirrors [`prewarm_recent_mirrors`] syncs concurrently. Each sync
/// can itself download several packs at once
/// ([`super::DOWNLOAD_CONCURRENCY`]), so this stays modest to keep the
/// total concurrent transfer count reasonable on a busy instance's first
/// boot.
const PREWARM_CONCURRENCY: usize = 4;

/// Syncs the repos that were in use before this process started, right
/// after startup, so the first request to one doesn't pay for a cold sync.
/// Meant to run detached (`Shutdown::spawn_periodic`, same as [`run_periodic_sweep`]):
/// with many mirrors this can mean real pack downloads, and startup
/// accepting connections should never wait on that.
///
/// The warm set comes from the bucket ([`super::recent::recent_uids`])
/// first and only then from what's on disk. `mirrors_root` is a local
/// cache: a deploy that doesn't persist it (a container without a volume,
/// a new host) starts with nothing there, which is precisely when a
/// prewarm is worth anything — reading the set from disk alone made this
/// a no-op in that case. The on-disk pass still runs because the two
/// disagree: the bucket index is capped at the last few dozen repos, disk
/// can hold every repo touched within `mirror_max_age`.
///
/// Best-effort per repo: one sync failing (a transient backend error, a
/// repo deleted since it was last used) is logged and skipped, never fatal
/// to the rest of the prewarm.
pub async fn prewarm_recent_mirrors(ctx: Arc<AppContext>) {
    let mut uids: Vec<Uid> = Vec::new();
    match super::recent::recent_uids(ctx.backend.as_ref(), &ctx.cipher, ctx.mirror_max_age).await {
        Ok(recent) => uids.extend(recent),
        Err(e) => warn!(error = %e, "couldn't read the recently-used repo index, continuing"),
    }
    match list_mirrors(&ctx.mirrors_root).await {
        Ok(mirrors) => {
            let now = SystemTime::now();
            for m in mirrors {
                if now.duration_since(m.last_access).unwrap_or_default() > ctx.mirror_max_age {
                    continue;
                }
                // A local mirror sits directly under its `/`-free uid; a
                // nested one is a peer mirror (`_remote/<peer>/<repo>`),
                // which has no manifest in this bucket, so syncing it
                // "from the bucket" would delete every ref it has.
                if m.repo_name.contains('/') {
                    continue;
                }
                let uid = Uid::from(m.repo_name);
                if !uids.contains(&uid) {
                    uids.push(uid);
                }
            }
        }
        Err(e) => warn!(error = %e, "couldn't list mirrors to prewarm, continuing"),
    }
    if uids.is_empty() {
        return;
    }
    info!(count = uids.len(), "prewarming recently-used mirrors");

    stream::iter(uids)
        .for_each_concurrent(Some(PREWARM_CONCURRENCY), |uid| {
            let ctx = Arc::clone(&ctx);
            async move {
                // A drain lets the syncs already running finish but starts
                // no more: warming a cache for a process about to exit only
                // delays the exit.
                if ctx.shutdown.is_draining() {
                    return;
                }
                // `warm_mirror` takes the same per-repo lock every other
                // open takes, so a real request for this repo arriving
                // mid-prewarm just waits its turn instead of racing this
                // sync.
                if let Err(e) = ctx.warm_mirror(&uid).await {
                    warn!(repo = %uid, error = %e, "prewarm sync failed for mirror");
                }
            }
        })
        .await;
}

/// How old a scratch directory in `mirrors_root` is before the sweep takes it
/// for one whose process was killed. Its age is that of the pack in it, which
/// may still be on its way to the bucket.
const SCRATCH_ABANDONED_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// Removes what a fork of a peer's repo left in `mirrors_root` when the server
/// was killed: up to a gigabyte each that no mirror's eviction reaches.
async fn remove_abandoned_scratch(mirrors_root: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(mirrors_root).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with(crate::git::SCRATCH_PREFIX)
        {
            continue;
        }
        let modified = entry.metadata().await.and_then(|m| m.modified()).ok();
        if modified
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age > SCRATCH_ABANDONED_AFTER)
            && let Err(e) = tokio::fs::remove_dir_all(entry.path()).await
        {
            warn!(path = %entry.path().display(), error = %e, "couldn't remove an abandoned scratch directory");
        }
    }
}

async fn sweep_once(ctx: &AppContext) -> Result<()> {
    remove_abandoned_scratch(&ctx.mirrors_root).await;
    let mirrors = list_mirrors(&ctx.mirrors_root).await?;
    let now = SystemTime::now();

    let mut kept = Vec::new();
    for m in mirrors {
        let age = now.duration_since(m.last_access).unwrap_or_default();
        // A large mirror going untouched for a while doesn't mean it's
        // free to throw away: re-deriving it from the bucket is real
        // decrypt-and-reconstruct work, unlike a small one. It still fully
        // participates in the size-based pass below, so disk pressure
        // still reclaims it once that's actually needed.
        let large = m.size_bytes >= ctx.mirror_large_repo_threshold_bytes;
        if age > ctx.mirror_max_age && !large {
            evict(ctx, &m).await;
        } else {
            kept.push(m);
        }
    }

    kept.sort_by_key(|m| m.last_access);
    let mut total = kept.iter().map(|m| m.size_bytes).sum::<u64>();
    for m in kept {
        if total <= ctx.mirror_max_size_bytes {
            break;
        }
        total = total.saturating_sub(m.size_bytes);
        evict(ctx, &m).await;
    }
    Ok(())
}

/// Removes a mirror, but only after taking its repo lock and re-checking
/// that it's still stale: a request that arrived while we waited for the
/// lock (held by that same request, doing a fetch/sync) already refreshed
/// the marker, so it isn't actually stale by the time we get in.
///
/// Kept as well while a git that outlived its request still writes in it: that
/// git would fail halfway, or put back part of the directory, which the next
/// open could take for the mirror. A later sweep removes it.
async fn evict(ctx: &AppContext, mirror: &MirrorInfo) {
    let _guard = ctx.locks.lock(&mirror.repo_name).await;
    let marker = mirror.path.join(LAST_ACCESS_MARKER);
    let refreshed = tokio::fs::metadata(&marker)
        .await
        .and_then(|m| m.modified())
        .map(|t| t > mirror.last_access)
        .unwrap_or(false);
    if refreshed || crate::git::stale_locks::is_being_written(&mirror.path) {
        return;
    }
    match tokio::fs::remove_dir_all(&mirror.path).await {
        Ok(()) => info!(repo = %mirror.repo_name, bytes_freed = mirror.size_bytes, "mirror cleaned from cache"),
        Err(e) => warn!(
            repo = %mirror.repo_name,
            path = %mirror.path.display(),
            error = %e,
            "couldn't clean up mirror"
        ),
    }
}

/// Finds every bare-repo mirror under `mirrors_root` (a directory containing
/// a `HEAD` file — the same check [`crate::mirror::ensure_bare_repo`]
/// uses to decide whether a mirror already exists). Repo names can nest
/// (`team/project`), so this walks the tree iteratively instead of
/// assuming a fixed depth, stopping at the first bare-repo dir found on each
/// branch — its own subdirectories (`objects/`, `refs/`, ...) aren't repos.
async fn list_mirrors(mirrors_root: &Path) -> Result<Vec<MirrorInfo>> {
    let mut out = Vec::new();
    let mut stack = vec![mirrors_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if tokio::fs::try_exists(dir.join("HEAD")).await.unwrap_or(false) {
            let size_bytes = dir_size(&dir).await?;
            let marker = dir.join(LAST_ACCESS_MARKER);
            let last_access = tokio::fs::metadata(&marker)
                .await
                .and_then(|m| m.modified())
                // Never touched (shouldn't happen for anything created via
                // `open_mirror`, but cheap to handle): treat as maximally
                // stale so it's a prime eviction candidate rather than
                // silently exempt from the age check.
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let repo_name = dir
                .strip_prefix(mirrors_root)
                .unwrap_or(&dir)
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/");
            out.push(MirrorInfo {
                repo_name,
                path: dir,
                last_access,
                size_bytes,
            });
            continue;
        }
        let mut entries = match tokio::fs::read_dir(&dir).await {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
        };
        while let Some(entry) = entries
            .next_entry()
            .await
            .with_context(|| format!("reading {}", dir.display()))?
        {
            if entry.file_type().await.is_ok_and(|ft| ft.is_dir()) {
                stack.push(entry.path());
            }
        }
    }
    Ok(out)
}

async fn dir_size(dir: &Path) -> Result<u64> {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let mut entries = tokio::fs::read_dir(&d)
            .await
            .with_context(|| format!("reading {}", d.display()))?;
        while let Some(entry) = entries
            .next_entry()
            .await
            .with_context(|| format!("reading {}", d.display()))?
        {
            let Ok(file_type) = entry.file_type().await else {
                continue;
            };
            if file_type.is_dir() {
                stack.push(entry.path());
            } else if let Ok(metadata) = entry.metadata().await {
                total += metadata.len();
            }
        }
    }
    Ok(total)
}

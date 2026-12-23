//! Tells a peer that holds a fetch without sending from one that is only
//! slow, for [`super::peer_fetch`]. git's own limits can't: over http it
//! accepts any rate above `http.lowSpeedLimit`, over ssh a peer that answers
//! keepalives is alive however little it sends.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::time::Instant;

/// How long a peer gets to list its refs and prepare its pack. Nothing of
/// either is visible from here, and the progress a peer reports meanwhile is
/// only its word, so this is a fixed allowance that no output extends.
const ANSWER_WAIT: Duration = Duration::from_secs(180);

/// A pack on its way has to grow by [`MIN_GROWTH`] in each of these. Together
/// they ask for 10 KiB/s, under which a pack that takes longer than this
/// would hardly fit in the fetch's whole timeout anyway.
const GROWTH_WINDOW: Duration = Duration::from_secs(60);
const MIN_GROWTH: u64 = 600 * 1024;

/// Short enough to see a pack that is written and indexed quickly, after
/// which the run is local work.
const CHECK_EVERY: Duration = Duration::from_secs(1);

/// What `index-pack` prints, under `LC_ALL=C` and `--progress`, once it has
/// the whole pack and works on it alone.
const RESOLVING: &[u8] = b"Resolving deltas";

/// Resolves, with the reason, once the peer behind a git run stalls: one that
/// fetches into `bare_repo`, or that only lists refs when there is none.
/// Never resolves once the pack is complete (`resolving`, or its temporary
/// file gone): indexing a large one and checking its history take this
/// server minutes in which nothing grows, and the run's timeout covers them.
pub(super) async fn stalled(bare_repo: Option<&Path>, resolving: &AtomicBool) -> String {
    let started = Instant::now();
    let mut growth: Option<(u64, Instant)> = None;
    loop {
        tokio::time::sleep(CHECK_EVERY).await;
        let pack = match bare_repo {
            Some(dir) => incoming_pack_size(dir).await,
            None => None,
        };
        if resolving.load(Ordering::Relaxed) {
            return std::future::pending().await;
        }
        match (pack, growth) {
            (None, Some(_)) => return std::future::pending().await,
            (None, None) if started.elapsed() >= ANSWER_WAIT => {
                return format!("the peer wasn't done answering after {}s", ANSWER_WAIT.as_secs());
            }
            (None, None) => {}
            (Some(size), Some((from, since))) if size < from + MIN_GROWTH => {
                if since.elapsed() >= GROWTH_WINDOW {
                    return format!(
                        "the peer sent less than {MIN_GROWTH} bytes in {}s",
                        GROWTH_WINDOW.as_secs()
                    );
                }
            }
            (Some(size), _) => growth = Some((size, Instant::now())),
        }
    }
}

/// `None` when no pack is being received.
async fn incoming_pack_size(bare_repo: &Path) -> Option<u64> {
    let mut entries = tokio::fs::read_dir(bare_repo.join("objects/pack")).await.ok()?;
    while let Ok(Some(entry)) = entries.next_entry().await {
        if entry.file_name().to_string_lossy().starts_with("tmp_pack_") {
            return entry.metadata().await.ok().map(|meta| meta.len());
        }
    }
    None
}

/// Sets `resolving` if `line`, of a git run's stderr, says that git starts to
/// resolve deltas. git prefixes a peer's own messages with `remote: `, but
/// an ssh peer can write a line of its choice: that only gets it the rest of
/// the run's timeout.
pub(super) fn note_progress(line: &[u8], resolving: &AtomicBool) {
    if line.starts_with(RESOLVING) {
        resolving.store(true, Ordering::Relaxed);
    }
}

/// `stderr` without the progress git and the peer reported, which would bury
/// the error in it.
pub(super) fn without_progress(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let mut kept = String::new();
    for line in text.lines() {
        let line = line.rsplit('\r').next().unwrap_or(line).trim_end();
        if line.is_empty() || line.ends_with(", done.") {
            continue;
        }
        if !kept.is_empty() {
            kept.push('\n');
        }
        kept.push_str(line);
    }
    kept
}

use gitquarry_core::app::AppContext;
use gitquarry_core::git::set_head;
use gitquarry_core::mirror::gc::*;
use gitquarry_test_support::git;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

#[test]
fn parses_age_units() {
    assert_eq!(parse_age("30s").unwrap(), Duration::from_secs(30));
    assert_eq!(parse_age("5m").unwrap(), Duration::from_secs(300));
    assert_eq!(parse_age("2h").unwrap(), Duration::from_secs(7200));
    assert_eq!(parse_age("3d").unwrap(), Duration::from_secs(3 * 86400));
}

#[test]
fn parses_size_units() {
    assert_eq!(parse_size("100").unwrap(), 100);
    assert_eq!(parse_size("100B").unwrap(), 100);
    assert_eq!(parse_size("5K").unwrap(), 5 * 1024);
    assert_eq!(parse_size("512M").unwrap(), 512 * 1024 * 1024);
    assert_eq!(parse_size("5G").unwrap(), 5 * 1024 * 1024 * 1024);
    assert_eq!(parse_size("5g").unwrap(), 5 * 1024 * 1024 * 1024);
}

#[test]
fn rejects_bad_units_and_numbers() {
    assert!(parse_age("3x").is_err());
    assert!(parse_age("abc").is_err());
    assert!(parse_size("5T").is_err());
    assert!(parse_size("").is_err());
}

/// `mirror::gc`'s marker file name; hardcoded because it's private, and a
/// wrong value here would fail every test below (an unmarked mirror reads as
/// maximally stale), so the tests pin it too.
const LAST_ACCESS_MARKER: &str = ".gitquarry-last-access";

/// The sweep only ever touches `mirrors_root`/`mirror_max_age`/
/// `mirror_max_size_bytes`/`locks`, never the bucket, so the one `ctx` opens
/// under `mirrors_root` holds no `HEAD` and is never mistaken for a mirror.
fn sweep_ctx(
    mirrors_root: &Path,
    mirror_max_age: Duration,
    mirror_max_size_bytes: u64,
    mirror_large_repo_threshold_bytes: u64,
) -> AppContext {
    AppContext {
        mirrors_root: mirrors_root.to_path_buf(),
        mirror_max_age,
        mirror_max_size_bytes,
        mirror_large_repo_threshold_bytes,
        ..gitquarry_test_support::ctx(mirrors_root)
    }
}

/// Runs the real periodic sweep, whose first tick fires immediately, until
/// every path in `evicted` is gone, then stops it before the next tick (15
/// minutes away), so once this returns exactly one sweep pass has run.
async fn sweep_until_evicted(ctx: AppContext, evicted: &[PathBuf]) {
    let sweep = tokio::spawn(run_periodic_sweep(Arc::new(ctx)));
    let waited = tokio::time::timeout(Duration::from_secs(10), async {
        while evicted.iter().any(|p| p.exists()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    sweep.abort();
    waited.expect("the sweep never evicted the expected mirrors");
}

/// A fake bare-repo mirror: just enough for `list_mirrors` to recognize
/// it (a `HEAD` file) and for the age/size logic to have something to
/// work with (a marker backdated by `age_ago`, an optional padding file
/// for `size_bytes`).
fn make_fake_mirror(root: &Path, repo_name: &str, age_ago: Duration, size_bytes: u64) {
    let dir = root.join(repo_name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("HEAD"), b"ref: refs/heads/main\n").unwrap();
    if size_bytes > 0 {
        std::fs::write(dir.join("pad.bin"), vec![0u8; size_bytes as usize]).unwrap();
    }
    let marker = dir.join(LAST_ACCESS_MARKER);
    std::fs::write(&marker, b"").unwrap();
    let f = std::fs::OpenOptions::new().write(true).open(&marker).unwrap();
    f.set_modified(SystemTime::now() - age_ago).unwrap();
}

#[tokio::test]
async fn sweep_evicts_stale_mirror_but_keeps_fresh_one() {
    let root = tempfile::tempdir().unwrap();
    make_fake_mirror(root.path(), "old-repo", Duration::from_secs(2 * 3600), 0);
    make_fake_mirror(root.path(), "team/fresh-repo", Duration::from_secs(1), 0);

    let ctx = sweep_ctx(root.path(), Duration::from_secs(3600), u64::MAX, u64::MAX);
    sweep_until_evicted(ctx, &[root.path().join("old-repo")]).await;

    assert!(
        root.path().join("team/fresh-repo").exists(),
        "recently-queried mirror should survive"
    );
}

#[tokio::test]
async fn sweep_evicts_lru_when_over_size_cap() {
    let root = tempfile::tempdir().unwrap();
    // All well within max_age, so only the size cap decides. Oldest
    // access first == evicted first.
    make_fake_mirror(root.path(), "oldest", Duration::from_secs(30), 100);
    make_fake_mirror(root.path(), "middle", Duration::from_secs(20), 100);
    make_fake_mirror(root.path(), "newest", Duration::from_secs(10), 100);

    // Cap fits only the newest one (~100 bytes + HEAD); the other two
    // must go.
    let ctx = sweep_ctx(root.path(), Duration::from_secs(3600), 150, u64::MAX);
    sweep_until_evicted(ctx, &[root.path().join("oldest"), root.path().join("middle")]).await;

    assert!(root.path().join("newest").exists());
}

#[tokio::test]
async fn a_large_mirror_survives_age_eviction_but_not_size_pressure() {
    let root = tempfile::tempdir().unwrap();
    // Well past max_age, and big enough to count as "large".
    make_fake_mirror(root.path(), "big-old-repo", Duration::from_secs(2 * 3600), 1000);
    make_fake_mirror(root.path(), "small-old-repo", Duration::from_secs(2 * 3600), 10);

    let ctx = sweep_ctx(root.path(), Duration::from_secs(3600), u64::MAX, 500);
    sweep_until_evicted(ctx, &[root.path().join("small-old-repo")]).await;

    assert!(
        root.path().join("big-old-repo").exists(),
        "a large mirror is exempt from age-based eviction"
    );
}

#[tokio::test]
async fn a_large_mirror_still_gets_evicted_under_size_pressure() {
    let root = tempfile::tempdir().unwrap();
    // Within max_age, so only the size cap can evict it -- but it's still
    // above the large-repo threshold, which must not exempt it here.
    make_fake_mirror(root.path(), "big-repo", Duration::from_secs(10), 1000);

    let ctx = sweep_ctx(root.path(), Duration::from_secs(3600), 100, 500);
    // The large-repo exemption only applies to age eviction, never to the
    // size cap, so the sweep must still remove it.
    sweep_until_evicted(ctx, &[root.path().join("big-repo")]).await;
}

/// A fork of a peer's repo packs it there, and a server that is killed leaves
/// the pack behind.
#[tokio::test]
async fn sweep_removes_only_the_scratch_directories_nobody_uses_any_more() {
    let root = tempfile::tempdir().unwrap();
    let scratch = |name: &str, hours: u64| {
        let dir = root.path().join(name);
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("pack-1.pack"), "PACK").unwrap();
        let modified = SystemTime::now() - Duration::from_secs(hours * 3600);
        std::fs::File::open(&dir).unwrap().set_modified(modified).unwrap();
        dir
    };
    let in_use = scratch(".gitquarry-tmp-inuse", 20);
    let abandoned = scratch(".gitquarry-tmp-abandoned", 25);
    // Goes after the scratch directories, so the whole pass has run by then.
    make_fake_mirror(root.path(), "old-repo", Duration::from_secs(2 * 3600), 0);

    let ctx = sweep_ctx(root.path(), Duration::from_secs(3600), u64::MAX, u64::MAX);
    sweep_until_evicted(ctx, &[abandoned, root.path().join("old-repo")]).await;

    assert!(in_use.join("pack-1.pack").exists());
}

/// The git a request started goes on when the request is dropped, here waiting
/// for a lock that another one holds.
#[tokio::test]
async fn sweep_keeps_a_mirror_a_git_is_still_writing() {
    let root = tempfile::tempdir().unwrap();
    let busy = root.path().join("busy");
    make_fake_mirror(root.path(), "busy", Duration::from_secs(20), 0);
    git(&busy, &["init", "-q", "--bare", "."]).await;
    git(&busy, &["config", "core.filesRefLockTimeout", "-1"]).await;
    let lock = busy.join("HEAD.lock");
    std::fs::write(&lock, "").unwrap();
    let request = set_head(&busy, "refs/heads/other");
    tokio::time::timeout(Duration::from_secs(1), request)
        .await
        .expect_err("git didn't wait for the lock");
    // The size limit evicts the oldest first, so once this one is gone the
    // sweep is past the other.
    make_fake_mirror(root.path(), "newer", Duration::from_secs(10), 0);
    let sweep = || sweep_ctx(root.path(), Duration::from_secs(3600), 0, u64::MAX);

    sweep_until_evicted(sweep(), &[root.path().join("newer")]).await;
    let kept = busy.join("config").exists();
    std::fs::remove_file(&lock).ok();
    assert!(kept, "the mirror was removed from under a git at work");

    let written = tokio::time::timeout(Duration::from_secs(10), async {
        while std::fs::read_to_string(busy.join("HEAD")).unwrap() != "ref: refs/heads/other\n" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    written.await.expect("git never finished");
    // The process may take a moment longer to go than its last write.
    tokio::time::sleep(Duration::from_millis(500)).await;
    sweep_until_evicted(sweep(), &[busy]).await;
}

#[tokio::test]
async fn touch_if_missing_creates_a_marker_but_keeps_an_existing_one() {
    let root = tempfile::tempdir().unwrap();
    make_fake_mirror(root.path(), "already-marked", Duration::from_secs(3600), 0);
    let marked = root.path().join("already-marked");
    let before = std::fs::metadata(marked.join(LAST_ACCESS_MARKER))
        .unwrap()
        .modified()
        .unwrap();

    let unmarked = root.path().join("no-marker");
    std::fs::create_dir_all(&unmarked).unwrap();

    touch_last_access_if_missing(&marked).await.unwrap();
    touch_last_access_if_missing(&unmarked).await.unwrap();

    assert_eq!(
        std::fs::metadata(marked.join(LAST_ACCESS_MARKER))
            .unwrap()
            .modified()
            .unwrap(),
        before,
        "an existing marker keeps the mtime real traffic gave it"
    );
    assert!(unmarked.join(LAST_ACCESS_MARKER).is_file());
}

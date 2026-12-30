use gitquarry_core::storage::Backend;
use gitquarry_core::storage::audit::*;
use gitquarry_test_support::{backend, cipher, files_backend};
use s3db::Collection;
use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn epoch_formats_as_1970() {
    assert_eq!(format_unix_secs(0), "1970-01-01T00:00:00Z");
}

#[test]
fn known_instant_formats_correctly() {
    assert_eq!(format_unix_secs(1_709_641_696), "2024-03-05T12:28:16Z");
}

// Bucket layout: `.conf/audit/<YYYY-MM>/<20-digit millis>-<8 hex>.json`, one
// month prefix per bucket. Hardcoded rather than imported because the layout
// itself is the contract: backup prune and the recent-list walk both read it.
const AUDIT_PREFIX: &str = ".conf/audit/";

fn now() -> std::time::Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap()
}

fn month_of(secs: u64) -> String {
    format_unix_secs(secs)[..7].to_string()
}

fn month_collection(month: &str) -> Collection {
    Collection::new_owned(format!(".conf/audit/{month}")).without_history()
}

fn entry(target: &str) -> AuditEntry {
    AuditEntry {
        at: format_unix_secs(now().as_secs()),
        actor: "alice".to_string(),
        action: "repo.create".to_string(),
        target: target.to_string(),
        detail: None,
    }
}

fn months_back((y, mo): (i64, u32), back: u32) -> String {
    let total = y * 12 + i64::from(mo) - 1 - i64::from(back);
    format!("{:04}-{:02}", total.div_euclid(12), total.rem_euclid(12) + 1)
}

#[tokio::test]
async fn record_writes_under_the_current_month_with_a_chronological_name() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let before = now();
    record(backend.as_ref(), &cipher, "alice", "repo.create", "alice/one", None).await;
    let after = now();

    let keys = backend.list_prefix(AUDIT_PREFIX).await.unwrap();
    assert_eq!(keys.len(), 1);
    let rest = keys[0].0.strip_prefix(AUDIT_PREFIX).unwrap();
    let (month, name) = rest.split_once('/').unwrap();
    assert!(
        month == month_of(before.as_secs()) || month == month_of(after.as_secs()),
        "{month}"
    );
    let (millis, suffix) = name.strip_suffix(".json").unwrap().split_once('-').unwrap();
    assert_eq!(millis.len(), 20);
    let millis: u128 = millis.parse().unwrap();
    assert!((before.as_millis()..=after.as_millis()).contains(&millis));
    assert!(suffix.len() == 8 && suffix.bytes().all(|b| b.is_ascii_hexdigit()));
}

#[tokio::test]
async fn records_show_up_in_list_recent_newest_first() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    // Writes two entries directly under explicit, deterministically distinct
    // millis instead of two real `record()` calls a sleep apart, since two
    // calls landing in the same wall-clock millisecond under parallel test
    // load would tie-break on the random suffix and make "newest first" flaky.
    let now = now();
    let coll = month_collection(&month_of(now.as_secs()));
    for (millis, target) in [(now.as_millis(), "alice/one"), (now.as_millis() + 1, "alice/two")] {
        let _ = coll
            .put(
                backend.as_ref(),
                &cipher,
                &format!("{millis:020}-00000000"),
                &entry(target),
                None,
            )
            .await
            .unwrap();
    }

    let entries = list_recent(&backend, &cipher).await.unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].target, "alice/two");
    assert_eq!(entries[1].target, "alice/one");
}

// A full month-walk (LIST_LIMIT = 200 entries found) must stop there and not
// fall through to the whole-prefix scan, which a legacy flat key sorting
// above every month would win. Eleven months back is the walk's last step
// and crosses a January -> December year boundary except when run in
// December.
#[tokio::test]
async fn list_recent_walks_back_month_by_month_across_the_year_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let current = month_of(now().as_secs());
    let (y, mo) = current.split_once('-').unwrap();
    let old_month = months_back((y.parse().unwrap(), mo.parse().unwrap()), 11);
    let coll = month_collection(&old_month);
    for i in 0..200u32 {
        let _ = coll
            .put(
                backend.as_ref(),
                &cipher,
                &format!("{i:020}-00000000"),
                &entry("walked"),
                None,
            )
            .await
            .unwrap();
    }
    let _ = Collection::new_owned(".conf/audit".to_string())
        .without_history()
        .put(
            backend.as_ref(),
            &cipher,
            "99999999999999999999-00000000",
            &entry("legacy"),
            None,
        )
        .await
        .unwrap();

    let entries = list_recent(&backend, &cipher).await.unwrap();
    assert_eq!(entries.len(), 200);
    assert!(entries.iter().all(|e| e.target == "walked"));
}

// Fewer than LIST_LIMIT entries in the walked window falls back to one
// whole-prefix LIST, which must still surface entries written before month
// buckets existed (flat `.conf/audit/<millis>-<rand>.json`).
#[tokio::test]
async fn list_recent_still_finds_legacy_flat_entries() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    let _ = Collection::new_owned(".conf/audit".to_string())
        .without_history()
        .put(
            backend.as_ref(),
            &cipher,
            "00000000000000001000-00000000",
            &entry("legacy"),
            None,
        )
        .await
        .unwrap();
    record(backend.as_ref(), &cipher, "alice", "repo.create", "alice/one", None).await;

    let targets: Vec<_> = list_recent(&backend, &cipher)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.target)
        .collect();
    assert_eq!(targets, ["alice/one", "legacy"]);
}

#[tokio::test]
async fn list_recent_for_filters_by_target() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();
    record(backend.as_ref(), &cipher, "alice", "repo.create", "alice/one", None).await;
    record(backend.as_ref(), &cipher, "bob", "repo.create", "bob/two", None).await;

    let entries = list_recent_for(&backend, &cipher, "alice/one").await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].actor, "alice");
}

/// An entry named after `millis` in `month`, or in none, which is how they were
/// stored before there were months. Its target is `millis`.
async fn stored_at(backend: &dyn Backend, month: Option<&str>, millis: u64) {
    let folder = month.map_or(".conf/audit".to_string(), |month| format!(".conf/audit/{month}"));
    let name = format!("{millis:020}-00000000");
    let _ = Collection::new_owned(folder)
        .without_history()
        .put(backend, &cipher(), &name, &entry(&millis.to_string()), None)
        .await
        .unwrap();
}

/// The targets of every page of `limit`, following `next` to the end.
async fn paged(backend: &dyn Backend, since: Option<u64>, limit: usize) -> Vec<String> {
    let mut targets = Vec::new();
    let mut after = None;
    loop {
        let read = page(backend, &cipher(), after.as_deref(), since, limit).await.unwrap();
        assert!(read.entries.len() <= limit);
        targets.extend(read.entries.into_iter().map(|e| e.target));
        after = read.next;
        if after.is_none() {
            return targets;
        }
    }
}

const JANUARY_2024: u64 = 1_704_067_200;
const DAY: u64 = 86_400;

#[tokio::test]
async fn a_page_goes_through_the_whole_trail_over_empty_months_and_years() {
    let dirs = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    for backend in [backend(dirs.0.path()), files_backend(dirs.1.path())] {
        let backend = backend.as_ref();
        let millis = |days_from_january: i64, nth: u64| {
            JANUARY_2024.checked_add_signed(days_from_january * 86_400).unwrap() * 1000 + nth
        };
        // Newest first: a clock once in the future, two months either side of a
        // new year, one after two years of nothing, and two from before months.
        let trail = [
            (Some("2999-05"), 32_482_944_000_000),
            (Some("2024-01"), millis(3, 2)),
            (Some("2024-01"), millis(3, 1)),
            (Some("2024-01"), millis(0, 0)),
            (Some("2023-12"), millis(-1, 5)),
            (Some("2021-11"), millis(-780, 0)),
            (None, 2000),
            (None, 1000),
        ];
        for (month, millis) in trail {
            stored_at(backend, month, millis).await;
        }
        let all: Vec<String> = trail.iter().map(|(_, millis)| millis.to_string()).collect();
        for limit in [1, 2, 3, 7, 8, 100] {
            assert_eq!(paged(backend, None, limit).await, all, "pages of {limit}");
        }
        for (since, kept) in [
            (JANUARY_2024 + 3 * DAY, 3),
            (JANUARY_2024, 4),
            (JANUARY_2024 - 1, 4),
            (JANUARY_2024 - DAY, 5),
            (2, 7),
            (0, 8),
        ] {
            for limit in [1, 3, 100] {
                assert_eq!(paged(backend, Some(since), limit).await, all[..kept], "since {since}");
            }
        }
    }
}

#[tokio::test]
async fn an_entry_recorded_between_two_pages_moves_none_of_the_second() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    for nth in 0..4 {
        stored_at(backend, Some("2024-01"), JANUARY_2024 * 1000 + nth).await;
    }
    let first = page(backend, &cipher(), None, None, 2).await.unwrap();
    record(backend, &cipher(), "alice", "repo.create", "alice/one", None).await;
    let second = page(backend, &cipher(), first.next.as_deref(), None, 2).await.unwrap();
    let targets = |page: &TrailPage| page.entries.iter().map(|e| e.target.clone()).collect::<Vec<_>>();
    let nth = |n: u64| (JANUARY_2024 * 1000 + n).to_string();
    assert_eq!(targets(&first), [nth(3), nth(2)]);
    assert_eq!(targets(&second), [nth(1), nth(0)]);
    assert_eq!(second.next, None);
}

#[tokio::test]
async fn a_page_counts_a_damaged_entry_and_fails_on_one_moved_from_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let at = JANUARY_2024 * 1000;
    stored_at(backend, Some("2024-01"), at).await;
    let damaged = format!(".conf/audit/2024-01/{:020}-00000000.json", at + 1);
    let sealed = cipher()
        .seal(&damaged, b"not an entry", s3db::CompressionStrategy::None)
        .unwrap();
    let _ = backend.put_cas(&damaged, sealed, None).await.unwrap();
    let read = page(backend, &cipher(), None, None, 10).await.unwrap();
    assert_eq!((read.entries.len(), read.unreadable), (1, 1));

    let (moved, _) = backend.get(&damaged).await.unwrap();
    let elsewhere = format!(".conf/audit/2024-01/{:020}-00000000.json", at + 2);
    let _ = backend.put_cas(&elsewhere, moved, None).await.unwrap();
    assert!(page(backend, &cipher(), None, None, 10).await.is_err());
}

#[tokio::test]
async fn a_page_of_an_empty_trail_is_empty_and_a_made_up_position_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let backend = backend.as_ref();
    let read = page(backend, &cipher(), None, None, 10).await.unwrap();
    assert!(read.entries.is_empty() && read.next.is_none());
    for after in ["../users/alice", "2024/x", "2024-1/x"] {
        assert!(
            page(backend, &cipher(), Some(after), None, 10).await.is_err(),
            "{after}"
        );
    }
    assert!(page(backend, &cipher(), None, None, 0).await.is_err());
}

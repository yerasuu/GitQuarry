//! The audit trail as the checks read it: which entries there are, their
//! contents, and what one says of a repo's name.

use anyhow::Result;
use futures::stream::{self, StreamExt};
use gitquarry_core::crypto::Cipher;
use gitquarry_core::domain::repo::audited_new_name;
use gitquarry_core::storage::audit::{AUDIT_ROOT_PUBLIC, AuditEntry, format_unix_secs};
use gitquarry_core::storage::{Backend, get_json, list_all_keys};
use gitquarry_wire::without_contents;

const READS_AT_ONCE: usize = 16;

/// The key of every entry, newest first.
pub(super) async fn keys(backend: &dyn Backend) -> Result<Vec<String>> {
    let mut keys = list_all_keys(backend, &format!("{AUDIT_ROOT_PUBLIC}/")).await?;
    // By the last segment, which starts with the time: entries from before
    // the trail had a folder per month lie beside those folders.
    keys.sort_unstable_by(|a, b| b.rsplit('/').next().cmp(&a.rsplit('/').next()));
    Ok(keys)
}

/// When the entry at `key` was recorded, in [`AuditEntry::at`]'s format, which
/// compares in chronological order. `None` for a key without a time.
pub(super) fn recorded_at(key: &str) -> Option<String> {
    let (millis, _random) = key.rsplit('/').next()?.split_once('-')?;
    let millis: u64 = millis.parse().ok()?;
    Some(format_unix_secs(millis / 1000))
}

/// The entries at `keys`, in their order. One that can't be read goes to
/// `unreadable`.
pub(super) async fn read(
    backend: &dyn Backend,
    cipher: &Cipher,
    keys: &[String],
    unreadable: &mut Vec<String>,
) -> Vec<AuditEntry> {
    let mut reads = stream::iter(keys)
        .map(|key| async move { (key, get_json::<AuditEntry>(backend, key, cipher).await) })
        .buffered(READS_AT_ONCE);
    let mut entries = Vec::with_capacity(keys.len());
    while let Some((key, read)) = reads.next().await {
        match read {
            Ok((entry, _etag)) => entries.push(entry),
            Err(e) => unreadable.push(format!("{key}: {}", without_contents(&e))),
        }
    }
    entries
}

/// The name that the repo called `entry.target` got, if `entry` is of a move and
/// that name didn't go to another repo.
pub(super) fn moved_to(entry: &AuditEntry) -> Option<&str> {
    let detail = entry.detail.as_deref()?;
    let moved_to = match entry.action.as_str() {
        "repo.move" => detail,
        // `plan=<digest> to=<name>`, see `domain::repo_batch`.
        "repo.batch.move" => detail.split_once(" to=")?.1,
        _ => return None,
    };
    audited_new_name(moved_to)
}

//! Append-only trail of admin/repo actions, bucket-side under `.conf/audit/`
//! — sibling of [`super::settings`]'s `.conf/global.json`, same reserved
//! folder. Unlike every other bucket-side config this is never
//! read-modify-written: each event gets its own key (timestamp + random
//! suffix) inside a per-month [`Collection`] (see [`audit_collection`]), so
//! concurrent writers never contend over one CAS'd file the way a
//! `User`/`Group`/`RepoConfig` writer does — `Collection::put`'s
//! create-only semantics (`expected_etag: None`) already assume exactly
//! that shape.

use super::uid::Uid;
use super::undecodable::is_undecodable;
use super::{Backend, Cas, get_json, list_all_keys};
use crate::crypto::Cipher;
use anyhow::{Context, Result, bail};
use futures::stream::{self, StreamExt};
use gitquarry_wire::time::{civil_from_days, unix_secs};
use gitquarry_wire::without_contents;
use s3db::Collection;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::warn;

/// Re-exported so the many bucket-side timestamp fields across the workspace keep
/// one import path; the formula itself lives in `gitquarry-wire`.
pub use gitquarry_wire::time::format_unix_secs;

/// Collection-prefix root (no trailing slash — [`Collection::new_owned`]
/// adds the `/` itself). One [`Collection`] per month bucket, built at
/// [`audit_collection`] — see [`month_bucket`] for why entries are split
/// this way instead of one flat collection.
const AUDIT_ROOT: &str = ".conf/audit";
/// Same value as [`AUDIT_ROOT`], public because the backup retention pass
/// (`crate::backup::prune`) deletes whole month prefixes under it at a
/// *destination* bucket, and hardcoding the string in a second place is how
/// the two would eventually disagree.
pub const AUDIT_ROOT_PUBLIC: &str = AUDIT_ROOT;
const AUDIT_PREFIX: &str = ".conf/audit/";

/// The [`Collection`] holding one month's worth of audit entries — built
/// per call rather than cached, same reasoning as any other
/// runtime-scoped [`Collection::new_owned`] (e.g. a repo's permission
/// collection): cheap (two small owned fields), and the month it should
/// point at is only known at the call site.
fn audit_collection(month: &str) -> Collection {
    Collection::new_owned(format!("{AUDIT_ROOT}/{month}")).without_history()
}

/// The `actor` of an entry for what the server did by itself.
pub(crate) const SYSTEM_ACTOR: &str = "system";

/// How many entries `/_audit` shows — a recent-activity feed, not a
/// paginated log viewer.
pub const LIST_LIMIT: usize = 200;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct AuditEntry {
    #[serde(default)]
    pub at: String,
    #[serde(default)]
    pub actor: String,
    /// Short dotted slug, e.g. `"repo.delete"`, `"group.add_owner"` — not
    /// free text, so `/_audit` can render it as-is without escaping worries
    /// beyond the usual HTML-escape.
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub detail: Option<String>,
}

/// The `detail` of an entry for what `token` did in its owner's name, which the
/// entry's `actor` alone would tell as the owner's own doing. The token goes
/// first, because `detail` may quote what a client wrote, a `by=` included.
pub(crate) fn by_token(token: &Uid, detail: Option<String>) -> String {
    match detail {
        Some(detail) => format!("by=token:{token} {detail}"),
        None => format!("by=token:{token}"),
    }
}

/// `"YYYY-MM"` for the month `secs` (Unix seconds) falls in — the first key
/// segment after [`AUDIT_PREFIX`], so a whole month's entries share one
/// prefix and [`recent_keys`] can LIST just the last handful of months
/// instead of the audit log's entire lifetime.
fn month_bucket(secs: u64) -> String {
    let (y, mo, _d) = civil_from_days((secs / 86400) as i64);
    format!("{y:04}-{mo:02}")
}

/// Name (not full key — [`audit_collection`] owns the `{AUDIT_ROOT}/{month}`
/// prefix and `.json` suffix) for one entry within its month bucket.
/// Zero-padded millis first: lexicographic order == chronological order,
/// which is what makes "list, sort names, take the tail" work without
/// reading every entry's body first.
fn entry_name(at_millis: u128) -> String {
    format!("{at_millis:020}-{:08x}", rand::random::<u32>())
}

/// One step back from `(year, month)` — `month` is 1-12, wraps `year` on a
/// January underflow. `day` rides along unused (civil_from_days always
/// returns one) so callers don't need to destructure/rebuild the tuple.
fn prev_month((y, mo, d): (i64, u32, u32)) -> (i64, u32, u32) {
    if mo <= 1 { (y - 1, 12, d) } else { (y, mo - 1, d) }
}

/// How many months [`recent_keys`] walks backward before giving up on
/// finding [`LIST_LIMIT`] entries via month buckets and falling back to a
/// full scan. High enough that any bucket with at least a little monthly
/// audit activity never hits the fallback; low enough to still bound the
/// worst case to a year of month-prefix LISTs, not the whole history.
const MAX_MONTHS_BACK: u32 = 12;

/// Up to [`LIST_LIMIT`] of the most recent audit keys, without listing the
/// whole `.conf/audit/` prefix on a bucket with deep history: walks
/// backward month by month (see [`month_bucket`]) accumulating keys until
/// there are enough, sorts, and truncates. A bucket whose last
/// [`MAX_MONTHS_BACK`] months don't add up to [`LIST_LIMIT`] entries falls
/// through to one full-prefix LIST — the audit log evidently doesn't have
/// much in it either way, so that's cheap exactly when it triggers. The
/// full-prefix fallback also matches legacy entries written before month
/// buckets existed (flat `.conf/audit/<millis>-<rand>.json`, no `/YYYY-MM/`
/// segment) still under the same `AUDIT_PREFIX`, so nothing written before
/// this change goes missing.
async fn recent_keys(backend: &dyn Backend) -> Result<Vec<String>> {
    let now = unix_secs();
    let mut cursor = civil_from_days((now / 86400) as i64);
    let mut collected = Vec::new();
    for _ in 0..MAX_MONTHS_BACK {
        let (y, mo, _d) = cursor;
        let coll = audit_collection(&format!("{y:04}-{mo:02}"));
        for name in coll.list_names(backend).await? {
            collected.push(coll.key(&name)?);
        }
        if collected.len() >= LIST_LIMIT {
            collected.sort_unstable_by(|a, b| b.cmp(a));
            collected.truncate(LIST_LIMIT);
            return Ok(collected);
        }
        cursor = prev_month(cursor);
    }
    let mut all = list_all_keys(backend, AUDIT_PREFIX).await?;
    all.sort_unstable_by(|a, b| b.cmp(a));
    all.truncate(LIST_LIMIT);
    Ok(all)
}

/// Records one event. Best-effort: a failure here (network blip, the
/// once-in-an-eon random-suffix collision) must never fail or roll back the
/// action it's describing — it just doesn't get logged and the caller
/// never finds out.
pub async fn record(
    backend: &dyn Backend,
    cipher: &Cipher,
    actor: &str,
    action: &str,
    target: &str,
    detail: Option<String>,
) {
    if let Err(e) = try_record(backend, cipher, actor, action, target, detail).await {
        warn!(error = %e, "couldn't write audit log");
    }
}

/// [`record`] for a caller whose whole job is the entry
/// (`gitquarry record-deploy`), so losing it has to be reported.
///
/// # Errors
///
/// The write failed, or its random key was already taken; either way there
/// is no entry.
pub async fn try_record(
    backend: &dyn Backend,
    cipher: &Cipher,
    actor: &str,
    action: &str,
    target: &str,
    detail: Option<String>,
) -> Result<()> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let entry = AuditEntry {
        at: format_unix_secs(now.as_secs()),
        actor: actor.to_string(),
        action: action.to_string(),
        target: target.to_string(),
        detail,
    };
    let name = entry_name(now.as_millis());
    let coll = audit_collection(&month_bucket(now.as_secs()));
    match coll.put(backend, cipher, &name, &entry, None).await? {
        Cas::Ok => Ok(()),
        Cas::Conflict => bail!("key collision on {}, entry lost", coll.key(&name).unwrap_or(name)),
    }
}

/// Most recent [`LIST_LIMIT`] entries, newest first. Candidate keys come
/// from [`recent_keys`] (a bounded, month-at-a-time LIST — see its own doc
/// comment), already in the right order (its own key format sorts
/// lexicographically by millisecond, then a random tie-breaker); only the
/// bodies of the ones actually shown get fetched, concurrently, then
/// reassembled back into that same order by index rather than re-sorted by
/// `AuditEntry::at` — `at` is only second-precision (see its own doc
/// comment), so two entries recorded within the same second (routine: any
/// two admin actions a moment apart) would otherwise tie and fall back to
/// whatever order the concurrent fetch happened to complete in. Takes an
/// owned `Arc<dyn Backend>` (not `&dyn Backend` like every other storage
/// function) because the per-key fetches below run concurrently in their
/// own spawned tasks, each needing its own `'static` clone.
pub async fn list_recent(backend: &Arc<dyn Backend>, cipher: &Cipher) -> Result<Vec<AuditEntry>> {
    let keys = recent_keys(backend.as_ref()).await?;

    let mut set = tokio::task::JoinSet::new();
    for (index, key) in keys.into_iter().enumerate() {
        let backend = Arc::clone(backend);
        let cipher = cipher.clone();
        set.spawn(async move { (index, get_json::<AuditEntry>(backend.as_ref(), &key, &cipher).await) });
    }
    let mut entries = Vec::new();
    while let Some(result) = set.join_next().await {
        if let Ok((index, Ok((entry, _etag)))) = result {
            entries.push((index, entry));
        }
    }
    entries.sort_unstable_by_key(|(index, _)| *index);
    Ok(entries.into_iter().map(|(_, entry)| entry).collect())
}

/// [`list_recent`]'s entries filtered down to one `target` repo — what a
/// repo's own "activity" view shows alongside its commits. Filters after
/// the fact rather than listing `.conf/audit/` a second time with a
/// different prefix: entries aren't keyed by target, only by timestamp, so
/// there's no cheaper way to scope the same recent window to one repo.
pub async fn list_recent_for(backend: &Arc<dyn Backend>, cipher: &Cipher, target: &str) -> Result<Vec<AuditEntry>> {
    let entries = list_recent(backend, cipher).await?;
    Ok(entries.into_iter().filter(|e| e.target == target).collect())
}

/// Gives `visit` every entry of the trail, newest first, with when it was
/// recorded; `None` for one that is damaged.
///
/// # Errors
///
/// A listing or a read that failed, an entry that can't be decrypted, or a
/// damaged one whose key doesn't tell when it is from.
pub(crate) async fn visit_all(
    backend: &dyn Backend,
    cipher: &Cipher,
    mut visit: impl FnMut(String, Option<AuditEntry>),
) -> Result<()> {
    let mut keys = list_all_keys(backend, AUDIT_PREFIX).await?;
    // By the name, which starts with the time, as the oldest are in no month.
    keys.sort_unstable_by(|a, b| b.rsplit('/').next().cmp(&a.rsplit('/').next()));
    let mut reads = stream::iter(keys)
        .map(|key| async move {
            let read = get_json::<AuditEntry>(backend, &key, cipher).await;
            (key, read)
        })
        .buffered(PAGE_READS_AT_ONCE);
    while let Some((key, read)) = reads.next().await {
        let recorded = key
            .rsplit('/')
            .next()
            .and_then(recorded_millis)
            .and_then(|millis| u64::try_from(millis / 1000).ok())
            .map(format_unix_secs);
        match read {
            Ok((_, None)) => {}
            Ok((entry, Some(_))) => visit(recorded.unwrap_or_else(|| entry.at.clone()), Some(entry)),
            Err(e) if is_undecodable(&e) => {
                let recorded = recorded.with_context(|| format!("the audit entry {key} is damaged and has no time"))?;
                visit(recorded, None);
            }
            Err(e) => return Err(e.context(format!("couldn't read the audit entry {key}"))),
        }
    }
    Ok(())
}

const PAGE_READS_AT_ONCE: usize = 16;

/// Some entries of the whole trail, newest first.
#[derive(Debug, Default)]
pub struct TrailPage {
    pub entries: Vec<AuditEntry>,
    /// How many of these entries were left out because they are damaged.
    pub unreadable: usize,
    /// What [`page`] resumes after, `None` once there is nothing older.
    pub next: Option<String>,
}

/// The up to `limit` entries that come after `after`, a [`TrailPage::next`],
/// newest first and none recorded before `since` (Unix seconds). An entry
/// recorded meanwhile never moves the ones of a later page.
///
/// It lists the months the page takes and not the whole trail, unlike
/// [`list_recent`], which stops at [`LIST_LIMIT`].
///
/// # Errors
///
/// A listing or a read that failed, or an entry that can't be decrypted;
/// `limit` of 0 and an `after` that is no position are errors too.
pub async fn page(
    backend: &dyn Backend,
    cipher: &Cipher,
    after: Option<&str>,
    since: Option<u64>,
    limit: usize,
) -> Result<TrailPage> {
    anyhow::ensure!(limit > 0, "a page holds at least one entry");
    let mut positions = page_positions(backend, after, since, limit).await?;
    let more = positions.len() > limit;
    positions.truncate(limit);
    let next = positions.last().filter(|_| more).cloned();

    let mut reads = stream::iter(positions)
        .map(|position| async move {
            let key = format!("{AUDIT_PREFIX}{position}.json");
            let read = get_json::<AuditEntry>(backend, &key, cipher).await;
            read.with_context(|| format!("couldn't read the audit entry {position}"))
        })
        .buffered(PAGE_READS_AT_ONCE);
    let mut page = TrailPage {
        next,
        ..TrailPage::default()
    };
    while let Some(read) = reads.next().await {
        match read {
            // Without an etag it is gone since it was listed.
            Ok((entry, etag)) => page.entries.extend(etag.map(|_| entry)),
            Err(e) if is_undecodable(&e) => {
                warn!(error = %without_contents(&e), "a damaged audit entry is left out of a listing");
                page.unreadable += 1;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(page)
}

/// What a folder of the trail holds: a month's entries, or, in the one named
/// `""`, those from before there were months, all of them older.
struct Folder {
    month: String,
    /// Newest first.
    names: Vec<String>,
}

impl Folder {
    async fn read(backend: &dyn Backend, month: String) -> Result<Folder> {
        let mut names = match month.as_str() {
            "" => flat_names(backend).await?,
            month => audit_collection(month).list_names(backend).await?,
        };
        names.sort_unstable_by(|a, b| b.cmp(a));
        Ok(Folder { month, names })
    }

    fn position(&self, name: &str) -> String {
        match self.month.as_str() {
            "" => name.to_string(),
            month => format!("{month}/{name}"),
        }
    }
}

/// The positions of up to one more entry than `limit`, as [`page`] orders them.
async fn page_positions(
    backend: &dyn Backend,
    after: Option<&str>,
    since: Option<u64>,
    limit: usize,
) -> Result<Vec<String>> {
    let (month, resume) = match after {
        Some(position) => {
            let (month, name) = position.split_once('/').unwrap_or(("", position));
            anyhow::ensure!(
                month.is_empty() || is_month(month),
                "that is no position in the audit trail"
            );
            (month.to_string(), Some(name))
        }
        None => {
            // A clock that was wrong for a while may have left later ones.
            let current = month_bucket(unix_secs());
            let later = last_month(backend, Some(&current), None).await?;
            (later.unwrap_or(current), None)
        }
    };
    let since_millis = since.map(|secs| u128::from(secs) * 1000);
    let since_month = since.map(month_bucket);
    let mut folder = Folder::read(backend, month).await?;
    if let Some(resume) = resume {
        folder.names.retain(|name| name.as_str() < resume);
    }
    let mut positions = Vec::with_capacity(limit + 1);
    loop {
        let recent = folder
            .names
            .iter()
            .filter(|name| since_millis.is_none_or(|since| recorded_millis(name) >= Some(since)));
        positions.extend(
            recent
                .take(limit + 1 - positions.len())
                .map(|name| folder.position(name)),
        );
        let reached_since = since_month.as_ref().is_some_and(|since| folder.month <= *since);
        if positions.len() > limit || reached_since || folder.month.is_empty() {
            return Ok(positions);
        }
        folder = older(backend, &folder.month).await?;
    }
}

/// The newest folder before that of `month` with anything in it, or the flat
/// one.
async fn older(backend: &dyn Backend, month: &str) -> Result<Folder> {
    // Nearly always the calendar's, so the months before it aren't looked for.
    if let Some(previous) = calendar_month_before(month) {
        let folder = Folder::read(backend, previous).await?;
        if !folder.names.is_empty() {
            return Ok(folder);
        }
    }
    let found = last_month(backend, None, Some(month)).await?;
    Folder::read(backend, found.unwrap_or_default()).await
}

fn calendar_month_before(month: &str) -> Option<String> {
    let (year, month) = month.split_once('-')?;
    let (year, month, _) = prev_month((year.parse().ok()?, month.parse().ok()?, 1));
    Some(format!("{year:04}-{month:02}"))
}

/// The last month with entries, of those not before `from` and before `until`.
/// Asks for one key a month, since a listing only goes forward.
async fn last_month(backend: &dyn Backend, from: Option<&str>, until: Option<&str>) -> Result<Option<String>> {
    // Past the flat entries, whose names start with a zero for a few millennia.
    let mut after = format!("{AUDIT_PREFIX}{}", from.unwrap_or("1"));
    let mut last = None;
    loop {
        let listed = backend.list_page(AUDIT_PREFIX, Some(&after), 1).await?;
        let Some((key, _size)) = listed.entries.into_iter().next() else {
            return Ok(last);
        };
        let folder = key
            .strip_prefix(AUDIT_PREFIX)
            .and_then(|rest| rest.split_once('/'))
            .map(|(folder, _)| folder.to_string());
        let Some(folder) = folder else {
            after = key;
            continue;
        };
        if until.is_some_and(|until| folder.as_str() >= until) {
            return Ok(last);
        }
        // `0` is what follows `/`, so this is past every key of the folder.
        after = format!("{AUDIT_PREFIX}{folder}0");
        if is_month(&folder) {
            last = Some(folder);
        }
    }
}

fn is_month(folder: &str) -> bool {
    let digits = |part: &str, len: usize| part.len() == len && part.bytes().all(|b| b.is_ascii_digit());
    folder
        .split_once('-')
        .is_some_and(|(year, month)| digits(year, 4) && digits(month, 2))
}

/// The names of the entries right under [`AUDIT_PREFIX`], which come before
/// every month in a listing.
async fn flat_names(backend: &dyn Backend) -> Result<Vec<String>> {
    const KEYS_AT_ONCE: usize = 1000;
    let mut names = Vec::new();
    let mut after = None;
    loop {
        let listed = backend.list_page(AUDIT_PREFIX, after.as_deref(), KEYS_AT_ONCE).await?;
        for (key, _size) in &listed.entries {
            let rest = key.strip_prefix(AUDIT_PREFIX).unwrap_or(key);
            if rest.contains('/') {
                return Ok(names);
            }
            names.extend(rest.strip_suffix(".json").map(str::to_string));
        }
        after = listed.next_after;
        if after.is_none() {
            return Ok(names);
        }
    }
}

/// When the entry `name` was recorded, in milliseconds since the Unix epoch;
/// `None` for a name [`entry_name`] did not make.
fn recorded_millis(name: &str) -> Option<u128> {
    name.split_once('-')?.0.parse().ok()
}

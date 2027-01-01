//! Restores a federation peer without giving it back what was taken from it since
//! the backup: a ban stays, and its access level never goes up.
//!
//! `Peer` is `gitquarry-federation`'s, which this crate can't depend on, so the
//! record is a map here and only the fields that decide are read.

use crate::backup::never_back;
use crate::backup::stricter::{Current, Found, Record, StricterRestore};
use anyhow::{Context, Result};
use gitquarry_wire::time::{format_unix_secs, unix_secs};
use s3db::Collection;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const PEERS: Collection = Collection::new(".conf/peers").without_history();

/// Anybody can read it, as the reason of every ban.
const MAYBE_BANNED_REASON: &str = "Restored from a backup while its record was damaged: it may have been banned";

/// A peer that the backup would have left more open than it is now, and what
/// becomes of it.
#[derive(Debug, Clone, PartialEq)]
pub struct RestoredPeer {
    pub name: String,
    pub outcome: PeerOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerOutcome {
    /// Banned now, or in the replica if the live bucket has no readable record: that
    /// record stays, whole, as the backup's may be of another instance that had the
    /// name.
    KeptBan,
    /// Restored with the access level it has now, lower than the backup's.
    KeptLevel,
    /// It isn't linked now, so it comes back with the lowest level.
    Gone,
    /// Nothing tells whether it was banned, so it comes back banned.
    MaybeBanned,
}

/// `PeerAccessLevel`, in its order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Level {
    BrowseOnly,
    BrowseAndFork,
    /// What a record says that doesn't say.
    #[default]
    Full,
}

#[derive(Deserialize)]
struct Standing {
    #[serde(default)]
    banned: bool,
    #[serde(default)]
    access_level: Level,
}

impl Standing {
    fn of(record: &Record) -> Option<Self> {
        Self::deserialize(record).ok()
    }
}

pub(super) fn is_peer(live_key: &str) -> bool {
    never_back::is_record_of(&PEERS, live_key)
}

fn with(held: &Record, fields: impl IntoIterator<Item = (&'static str, Value)>) -> Record {
    let mut record = held.clone();
    record.extend(fields.into_iter().map(|(name, value)| (name.to_string(), value)));
    record
}

fn at_level(held: &Record, level: Level) -> Result<Record> {
    Ok(with(held, [("access_level", serde_json::to_value(level)?)]))
}

fn settle(held: &Record, current: &Current) -> Result<(Record, Option<PeerOutcome>)> {
    let backup = Standing::of(held).context("the backup object isn't a valid peer")?;
    let read = |found: &Found| match found {
        Found::Record(record) => Standing::of(record).map_or(Found::Unreadable, Found::Record),
        Found::Missing => Found::Missing,
        Found::Unreadable => Found::Unreadable,
    };
    for found in [&current.live, &current.replica] {
        if let (Found::Record(record), Found::Record(now)) = (found, read(found))
            && now.banned
        {
            return Ok((record.clone(), (!backup.banned).then_some(PeerOutcome::KeptBan)));
        }
    }
    let lowered = |level: Level, outcome| {
        let told = (!backup.banned && level < backup.access_level).then_some(outcome);
        Ok((at_level(held, level.min(backup.access_level))?, told))
    };
    match (read(&current.live), read(&current.replica)) {
        (Found::Record(now), _) => lowered(now.access_level, PeerOutcome::KeptLevel),
        (Found::Missing, Found::Missing | Found::Record(_)) => lowered(Level::BrowseOnly, PeerOutcome::Gone),
        (Found::Unreadable, _) | (Found::Missing, Found::Unreadable) => {
            let record = at_level(held, Level::BrowseOnly)?;
            if backup.banned {
                return Ok((record, None));
            }
            let ban = [
                ("banned", Value::Bool(true)),
                ("ban_reason", MAYBE_BANNED_REASON.into()),
                ("banned_at", format_unix_secs(unix_secs()).into()),
                ("banned_by", "".into()),
                ("synced_from_sister", Value::Null),
            ];
            Ok((with(&record, ban), Some(PeerOutcome::MaybeBanned)))
        }
    }
}

/// Restores the peer at `live_key` ([`is_peer`]), and says so if it doesn't come
/// back as the backup has it.
///
/// # Errors
///
/// As [`StricterRestore::restore`].
pub(super) async fn restore(from: &StricterRestore<'_>, live_key: &str) -> Result<Option<RestoredPeer>> {
    let outcome = from.restore(live_key, settle).await?;
    let name = live_key.rsplit_once('/').map_or(live_key, |(_collection, name)| name);
    Ok(outcome.map(|outcome| RestoredPeer {
        name: name.strip_suffix(".json").unwrap_or(name).to_string(),
        outcome,
    }))
}

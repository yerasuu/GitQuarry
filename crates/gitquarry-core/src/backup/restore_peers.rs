//! Restores a federation peer without giving it back what was taken from it since
//! the backup: a ban stays, its access level never goes up, and it isn't a sister again
//! of its own accord (see #1615).
//!
//! `Peer` is `gitquarry-federation`'s, which this crate can't depend on, so the
//! record is a map here and only the fields that decide are read.

use crate::backup::never_back;
use crate::backup::stricter::{Current, Found, Record, StricterRestore};
use crate::storage::uid::Uid;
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
    /// Restored with the addresses, the credentials and the limit of requests of the
    /// link it has now, and as a sister only if it is one.
    KeptLink,
    /// It isn't linked now, so it comes back with the lowest level, as
    /// a new link that no former credential is of, and not as a sister.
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

/// The fields that go with the link, and with whoever is at the other end of it.
const OF_THE_LINK: [&str; 5] = [
    "link_id",
    "web_base_url",
    "git_base_url",
    "auto_linked",
    "sister_secret_hash",
];

/// Each gives a sister something, and takes both to be so.
const OF_A_SISTER: [&str; 3] = ["sister_requested", "sister_confirmed", "sister_ban_overridden"];

const RATE_LIMIT: &str = "rate_limit_override";

/// `held` with the link it has `now`, and the lower of both limits.
fn linked_as(held: &Record, now: &Record) -> Record {
    let mut record = held.clone();
    for name in OF_THE_LINK {
        match now.get(name) {
            Some(value) => record.insert(name.to_string(), value.clone()),
            None => record.remove(name),
        };
    }
    let is = |record: &Record, name: &str| record.get(name) == Some(&Value::Bool(true));
    let both = OF_A_SISTER.map(|name| (name, Value::Bool(is(held, name) && is(now, name))));
    let limit = |record: &Record| record.get(RATE_LIMIT).and_then(Value::as_u64);
    // Without one of its own it has the instance's, which isn't known here.
    let limit = match (limit(held), limit(now)) {
        (Some(held), Some(now)) => Some(held.min(now)),
        (_, now) => now,
    };
    with(&record, both.into_iter().chain([(RATE_LIMIT, limit.into())]))
}

/// `held` as a link just made, with nobody at the other end yet.
fn linked_anew(held: &Record) -> Record {
    let link = Value::String(Uid::new().to_string());
    let none = OF_A_SISTER.map(|name| (name, Value::Bool(false)));
    let rest = [
        ("link_id", link),
        ("sister_secret_hash", "".into()),
        (RATE_LIMIT, Value::Null),
    ];
    with(held, none.into_iter().chain(rest))
}

/// Whether `restored` is `held` in all that [`linked_as`] settles. A record that lacks
/// a field says by it what an empty one does.
fn same_link(restored: &Record, held: &Record) -> bool {
    let said = |record: &Record, name: &str| {
        let value = record.get(name).cloned().unwrap_or(Value::Null);
        let empty = value.is_null() || value == Value::Bool(false) || value == "";
        (!empty).then_some(value)
    };
    OF_THE_LINK
        .iter()
        .chain(&OF_A_SISTER)
        .chain([&RATE_LIMIT])
        .all(|name| said(restored, name) == said(held, name))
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
    let lowered = |record: &Record, level: Level, outcome| {
        let told = (!backup.banned && level < backup.access_level).then_some(outcome);
        Ok((at_level(record, level.min(backup.access_level))?, told))
    };
    match (read(&current.live), read(&current.replica)) {
        // A ban of the backup is of the instance that it has there.
        (Found::Record(now), _) if backup.banned => {
            lowered(&linked_anew(held), now.access_level, PeerOutcome::KeptLevel)
        }
        (Found::Record(now), _) => {
            let record = match &current.live {
                Found::Record(live) => linked_as(held, live),
                Found::Missing | Found::Unreadable => linked_anew(held),
            };
            let (restored, told) = lowered(&record, now.access_level, PeerOutcome::KeptLevel)?;
            let relinked = (!same_link(&record, held)).then_some(PeerOutcome::KeptLink);
            Ok((restored, told.or(relinked)))
        }
        (Found::Missing, Found::Missing | Found::Record(_)) => {
            let (record, _lowered) = lowered(&linked_anew(held), Level::BrowseOnly, PeerOutcome::Gone)?;
            Ok((record, (!backup.banned).then_some(PeerOutcome::Gone)))
        }
        (Found::Unreadable, _) | (Found::Missing, Found::Unreadable) => {
            let record = at_level(&linked_anew(held), Level::BrowseOnly)?;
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

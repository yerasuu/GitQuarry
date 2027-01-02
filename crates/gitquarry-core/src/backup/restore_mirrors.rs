//! Restores a publish mirror without having it publish more than it does now: what
//! went out to a public remote can't be taken back.
//!
//! Its settings go back as one, the backup's or the current ones, never a mix that
//! nobody wrote. `PublishMirror` is `gitquarry-mirror-external`'s, which this crate
//! can't depend on, so the record is a map here.

use crate::backup::never_back;
use crate::backup::stricter::{Current, Found, Record, StricterRestore};
use crate::storage::REPOS_PREFIX;
use crate::storage::uid::Uid;
use anyhow::{Context, Result};
use s3db::Collection;
use serde::Deserialize;
use serde_json::Value;

/// A publish mirror that doesn't come back as the backup has it.
#[derive(Debug, Clone, PartialEq)]
pub struct RestoredMirror {
    pub repo: Uid,
    pub id: String,
    /// What its owner called it, which may be nothing.
    pub label: String,
    pub outcome: MirrorOutcome,
    /// Whether the periodic publish takes it.
    pub enabled: bool,
}

/// "Now" is the live mirror or, if that one is gone or can't be read, the replica's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorOutcome {
    /// It publishes less now than in the backup: its current settings stay, with the
    /// tokens that go with them.
    KeptCurrent,
    /// The settings don't compare, as with another remote or other path patterns:
    /// the current ones stay, turned off.
    CantTell,
    /// The backup's settings, which publish less than the ones it has now. They would
    /// replace the public history, which only a person may decide: turned off.
    Rewrites,
    /// The settings are the same, but it is turned off now, and stays so.
    KeptOff,
    /// It is gone from the live bucket, or can't be read there, so it may have been
    /// deleted or changed: turned off.
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum PublishMode {
    #[default]
    Snapshot,
    History,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Unmapped {
    Passthrough,
    #[default]
    Block,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum FilterMode {
    #[default]
    Allowlist,
    Exclude,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
struct Filter {
    #[serde(default)]
    mode: FilterMode,
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default = "yes")]
    exclude_submodules: bool,
    #[serde(default = "yes")]
    strip_empty_dirs: bool,
}

impl Default for Filter {
    fn default() -> Self {
        Self {
            mode: FilterMode::default(),
            include: Vec::new(),
            exclude: Vec::new(),
            exclude_submodules: true,
            strip_empty_dirs: true,
        }
    }
}

/// What of the record decides what gets published, with the defaults that
/// `PublishMirror` gives what a record doesn't say.
#[derive(Deserialize)]
struct Settings {
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    label: String,
    #[serde(default)]
    filter_epoch: u32,
    #[serde(default)]
    mode: PublishMode,
    #[serde(default)]
    filter: Filter,
    #[serde(default)]
    publish_branches: Vec<String>,
    #[serde(default)]
    publish_tags: Vec<String>,
    #[serde(default)]
    unmapped: Unmapped,
    #[serde(default)]
    spdx: Option<String>,
    #[serde(default)]
    secret_allowlist: Vec<Value>,
    #[serde(default)]
    remote_url: String,
    #[serde(default)]
    publisher: Option<Value>,
    #[serde(default)]
    identities: Vec<Value>,
}

/// The fields of [`Settings`], and those that say nothing of what is published.
const KNOWN: [&str; 16] = [
    "enabled",
    "label",
    "filter_epoch",
    "mode",
    "filter",
    "publish_branches",
    "publish_tags",
    "unmapped",
    "spdx",
    "secret_allowlist",
    "remote_url",
    "publisher",
    "identities",
    "id",
    "token",
    "inbound_token",
];

fn within<T: PartialEq>(some: &[T], all: &[T]) -> bool {
    some.iter().all(|one| all.contains(one))
}

impl Filter {
    fn strips_empty_dirs(&self) -> bool {
        self.strip_empty_dirs || self.mode == FilterMode::Allowlist
    }

    /// Patterns are only told apart by their text, so `false` may also be that it
    /// can't be told.
    fn lets_no_more_out_than(&self, other: &Self) -> bool {
        let included = match (self.mode, other.mode) {
            (_, FilterMode::Exclude) => true,
            (FilterMode::Allowlist, FilterMode::Allowlist) => within(&self.include, &other.include),
            (FilterMode::Exclude, FilterMode::Allowlist) => false,
        };
        included
            && within(&other.exclude, &self.exclude)
            && self.exclude_submodules >= other.exclude_submodules
            && self.strips_empty_dirs() >= other.strips_empty_dirs()
    }
}

impl Settings {
    fn of(record: &Record) -> Option<Self> {
        Self::deserialize(record).ok()
    }

    fn publishes_no_more_than(&self, other: &Self) -> bool {
        self.remote_url == other.remote_url
            && self.publisher == other.publisher
            && self.identities == other.identities
            && match (self.mode, other.mode) {
                // A snapshot publishes no tags.
                (PublishMode::Snapshot, _) => true,
                (PublishMode::History, PublishMode::History) => within(&self.publish_tags, &other.publish_tags),
                (PublishMode::History, PublishMode::Snapshot) => false,
            }
            && within(&self.publish_branches, &other.publish_branches)
            && (self.unmapped == Unmapped::Block || other.unmapped == Unmapped::Passthrough)
            && (other.spdx.is_none() || self.spdx == other.spdx)
            && within(&self.secret_allowlist, &other.secret_allowlist)
            && self.filter.lets_no_more_out_than(&other.filter)
    }
}

/// Whether what a later release added to the record is the same in both: what it
/// does to a publish isn't known here.
fn agree_on_the_rest(one: &Record, other: &Record) -> bool {
    let rest = |record: &Record| {
        let mut rest = record.clone();
        rest.retain(|name, _value| !KNOWN.contains(&name.as_str()));
        rest
    };
    rest(one) == rest(other)
}

fn with(chosen: &Record, enabled: bool, epoch: u32) -> Record {
    let mut record = chosen.clone();
    record.insert("enabled".to_string(), enabled.into());
    record.insert("filter_epoch".to_string(), epoch.into());
    record
}

/// Which of the two to restore, whether turned on, and why if it isn't the backup's
/// as it stands.
///
/// An epoch is never left for what another filter published in it, nor taken back:
/// a history publish takes what its epoch already rewrote as it is.
fn choose(held: &Record, backup: &Settings, now: &Record, latest: &Settings) -> (Record, bool, Option<MirrorOutcome>) {
    let enabled = backup.enabled && latest.enabled;
    let comparable = agree_on_the_rest(held, now);
    let backup_within = comparable && backup.publishes_no_more_than(latest);
    let latest_within = comparable && latest.publishes_no_more_than(backup);
    let newest = backup.filter_epoch.max(latest.filter_epoch);
    if backup_within && latest_within {
        let told = (backup.enabled && !enabled).then_some(MirrorOutcome::KeptOff);
        return (with(held, enabled, newest), enabled, told);
    }
    let history = [backup.mode, latest.mode].contains(&PublishMode::History);
    if backup_within {
        let rewrites = history && latest.filter_epoch >= backup.filter_epoch;
        if rewrites {
            return (
                with(held, false, newest.saturating_add(1)),
                false,
                Some(MirrorOutcome::Rewrites),
            );
        }
        let told = (backup.enabled && !enabled).then_some(MirrorOutcome::KeptOff);
        return (with(held, enabled, newest), enabled, told);
    }
    // Only a live bucket older than the backup is behind it.
    let behind = history && backup.filter_epoch > latest.filter_epoch;
    let epoch = if behind { newest.saturating_add(1) } else { newest };
    if latest_within {
        let enabled = enabled && !behind;
        return (with(now, enabled, epoch), enabled, Some(MirrorOutcome::KeptCurrent));
    }
    (with(now, false, epoch), false, Some(MirrorOutcome::CantTell))
}

/// What is told of the mirror, its label aside.
struct Told {
    label: String,
    enabled: bool,
    outcome: MirrorOutcome,
}

fn settle(held: &Record, current: &Current) -> Result<(Record, Option<Told>)> {
    let backup = Settings::of(held).context("the backup object isn't a valid publish mirror")?;
    let read = |found: &'_ Found| match found {
        Found::Record(record) => Settings::of(record).map(|settings| (record.clone(), settings)),
        Found::Missing | Found::Unreadable => None,
    };
    let (record, enabled, outcome) = if let Some((now, latest)) = read(&current.live) {
        choose(held, &backup, &now, &latest)
    } else {
        let (mut record, _enabled, changed) = match read(&current.replica) {
            Some((now, latest)) => choose(held, &backup, &now, &latest),
            None => (held.clone(), false, None),
        };
        record.insert("enabled".to_string(), false.into());
        let differs = backup.enabled || changed.is_some();
        (record, false, differs.then_some(MirrorOutcome::Unknown))
    };
    let told = outcome.map(|outcome| Told {
        label: backup.label,
        enabled,
        outcome,
    });
    Ok((record, told))
}

fn split(live_key: &str) -> Option<(&str, &str)> {
    let (uid, file) = live_key
        .strip_prefix(REPOS_PREFIX)?
        .strip_prefix('/')?
        .split_once('/')?;
    let id = file.strip_prefix("publish-mirrors/")?.strip_suffix(".json")?;
    Some((uid, id))
}

/// The id of the publish mirror at `live_key`, if that is what it holds.
pub(super) fn id_of(live_key: &str) -> Option<&str> {
    let (uid, id) = split(live_key)?;
    let mirrors = Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/publish-mirrors")).without_history();
    never_back::is_record_of(&mirrors, live_key).then_some(id)
}

pub(super) fn is_mirror(live_key: &str) -> bool {
    id_of(live_key).is_some()
}

/// Restores the publish mirror at `live_key` ([`is_mirror`]), and says so if it
/// doesn't come back as the backup has it.
///
/// # Errors
///
/// As [`StricterRestore::restore`].
pub(super) async fn restore(from: &StricterRestore<'_>, live_key: &str) -> Result<Option<RestoredMirror>> {
    let (uid, id) = split(live_key).context("not the key of a publish mirror")?;
    let told = from.restore(live_key, settle).await?;
    Ok(told.map(|told| RestoredMirror {
        repo: Uid::from(uid.to_string()),
        id: id.to_string(),
        label: told.label,
        outcome: told.outcome,
        enabled: told.enabled,
    }))
}

//! Restores a repo's webhooks without sending its events where they no longer go: to
//! one that was deleted or turned off since the backup, or to a former address (see
//! #1613).
//!
//! The current settings stay as they are, all of them: a webhook's address, its secret
//! and its events only make sense together. One that is gone may have been deleted, so
//! it comes back turned off.

use crate::backup::never_back;
use crate::backup::stricter::{Current, Found, Record, StricterRestore};
use crate::storage::REPOS_PREFIX;
use crate::storage::uid::Uid;
use anyhow::{Context, Result, bail};
use s3db::Collection;
use serde_json::Value;

/// A webhook that doesn't come back as the backup has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoredOutbound {
    pub repo: Uid,
    pub id: String,
    pub outcome: OutboundOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboundOutcome {
    /// Its current settings stay, which aren't the backup's.
    KeptCurrent,
    /// It is gone from the live bucket, or can't be read there, so it may have been
    /// deleted or changed: restored, turned off.
    TurnedOff,
}

/// The id of the webhook at `live_key`, and the repo's.
fn split(live_key: &str) -> Option<(&str, &str)> {
    let (uid, tail) = live_key
        .strip_prefix(REPOS_PREFIX)?
        .strip_prefix('/')?
        .split_once('/')?;
    let id = tail.strip_prefix("webhooks/")?.strip_suffix(".json")?;
    let collection = Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/webhooks")).without_history();
    never_back::is_record_of(&collection, live_key).then_some((uid, id))
}

pub(super) fn is_outbound(live_key: &str) -> bool {
    split(live_key).is_some()
}

/// Whether `live_key` is a copy of a former webhook or mirror, with its secret, which
/// earlier releases kept: a restore leaves those alone.
pub(super) fn is_old_copy(live_key: &str) -> bool {
    live_key
        .strip_prefix(REPOS_PREFIX)
        .and_then(|rest| rest.strip_prefix('/')?.split_once('/')?.1.split_once('/'))
        .is_some_and(|(collection, rest)| {
            matches!(collection, "webhooks" | "mirrors" | "publish-mirrors") && rest.starts_with('.')
        })
}

fn is_on(record: &Record, switch: &str) -> bool {
    record.get(switch) == Some(&Value::Bool(true))
}

fn settle(held: &Record, current: &Current) -> Result<(Record, Option<OutboundOutcome>)> {
    const SWITCH: &str = "active";
    const SETTINGS: [&str; 4] = ["url", "events", "secret", SWITCH];
    let usable = |record: &Record| record.get("url").is_some_and(Value::is_string);
    if !usable(held) {
        bail!("the backup object isn't a valid webhook");
    }
    let read = |found: &Found| match found {
        Found::Record(record) if usable(record) => Some(record.clone()),
        Found::Record(_) | Found::Missing | Found::Unreadable => None,
    };
    let (mut record, is_live) = match read(&current.live) {
        Some(now) => (now, true),
        None => (read(&current.replica).unwrap_or_else(|| held.clone()), false),
    };
    let on = is_live && is_on(&record, SWITCH) && is_on(held, SWITCH);
    record.insert(SWITCH.to_string(), Value::Bool(on));
    let outcome = if !is_live {
        Some(OutboundOutcome::TurnedOff)
    } else {
        let same = SETTINGS.iter().all(|name| record.get(*name) == held.get(*name));
        (!same).then_some(OutboundOutcome::KeptCurrent)
    };
    Ok((record, outcome))
}

/// Restores the webhook at `live_key` ([`is_outbound`]), and says so if it doesn't
/// come back as the backup has it.
///
/// # Errors
///
/// As [`StricterRestore::restore`].
pub(super) async fn restore(from: &StricterRestore<'_>, live_key: &str) -> Result<Option<RestoredOutbound>> {
    let (uid, id) = split(live_key).context("not the key of a webhook")?;
    let outcome = from.restore(live_key, settle).await?;
    Ok(outcome.map(|outcome| RestoredOutbound {
        repo: Uid::from(uid.to_string()),
        id: id.to_string(),
        outcome,
    }))
}

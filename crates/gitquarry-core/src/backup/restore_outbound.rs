//! Restores a repo's webhooks and external mirrors without sending anything where it
//! no longer goes: to one that was deleted, turned off or narrowed since the backup, or
//! to a former address (see #1612 and #1613).
//!
//! The current settings stay as they are, all of them: an address, its secret and what
//! goes there only make sense together. One that is gone may have been deleted, so it
//! comes back turned off.
//!
//! `ExternalMirror` is `gitquarry-mirror-external`'s, which this crate can't depend on,
//! so the record is a map here. What it remembers of its last syncs does come from the
//! backup, as it goes with the refs there.

use crate::backup::never_back;
use crate::backup::stricter::{Current, Found, Record, StricterRestore};
use crate::storage::REPOS_PREFIX;
use crate::storage::uid::Uid;
use anyhow::{Context, Result, bail};
use s3db::Collection;
use serde_json::Value;

/// A webhook or external mirror that doesn't come back as the backup has it.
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OutboundKind {
    Webhook,
    Mirror,
}

impl OutboundKind {
    fn collection(self) -> &'static str {
        match self {
            OutboundKind::Webhook => "webhooks",
            OutboundKind::Mirror => "mirrors",
        }
    }

    fn address(self) -> &'static str {
        match self {
            OutboundKind::Webhook => "url",
            OutboundKind::Mirror => "remote_url",
        }
    }

    /// The field that turns it on.
    fn switch(self) -> &'static str {
        match self {
            OutboundKind::Webhook => "active",
            OutboundKind::Mirror => "enabled",
        }
    }

    /// The fields that aren't settings: what it did last, and when it was changed.
    fn state(self) -> &'static [&'static str] {
        match self {
            OutboundKind::Webhook => &[
                "consecutive_failures",
                "disabled_reason",
                "redelivered_at_ms",
                "updated_at",
            ],
            OutboundKind::Mirror => &MIRROR_STATE,
        }
    }
}

const MIRROR_STATE: [&str; 14] = [
    "last_synced",
    "ref_status",
    "ref_status_reasons",
    "last_error",
    "last_notice",
    "release_status",
    "release_asset_status",
    "release_list_etag",
    "mr_export_failures",
    "mr_discovery_cursor",
    "rate_limited_until",
    "deletions_ready",
    "created_at",
    "updated_at",
];

/// The kind of what is at `live_key`, its repo's uid and its own id.
fn split(live_key: &str) -> Option<(OutboundKind, &str, &str)> {
    let (uid, tail) = live_key
        .strip_prefix(REPOS_PREFIX)?
        .strip_prefix('/')?
        .split_once('/')?;
    let (collection, file) = tail.split_once('/')?;
    let kind = [OutboundKind::Webhook, OutboundKind::Mirror]
        .into_iter()
        .find(|kind| kind.collection() == collection)?;
    let id = file.strip_suffix(".json")?;
    let collection = Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/{collection}")).without_history();
    never_back::is_record_of(&collection, live_key).then_some((kind, uid, id))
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

/// `settings`, of the mirror as it is now, with what the backup's remembers of the same
/// remote, which goes with the refs that the backup has.
///
/// Of another remote it remembers nothing, or a ref taken back by the restore would
/// look moved here on purpose, and be pushed. Either way the first sync deletes nothing
/// there, as it can't tell a ref deleted here from one that the backup lacks.
fn with_memory_of(mut settings: Record, held: &Record) -> Record {
    let same_remote = ["remote_url", "remote_generation"]
        .iter()
        .all(|name| settings.get(*name) == held.get(*name));
    if same_remote {
        let waits = settings.remove("rate_limited_until");
        for name in MIRROR_STATE {
            match held.get(name) {
                Some(value) => settings.insert(name.to_string(), value.clone()),
                None => settings.remove(name),
            };
        }
        settings.extend(waits.map(|until| ("rate_limited_until".to_string(), until)));
    } else {
        settings.remove("last_synced");
    }
    settings.insert("deletions_ready".to_string(), Value::Bool(false));
    settings
}

fn settle(kind: OutboundKind, held: &Record, current: &Current) -> Result<(Record, Option<OutboundOutcome>)> {
    let usable = |record: &Record| record.get(kind.address()).is_some_and(Value::is_string);
    if !usable(held) {
        bail!("the backup object isn't a valid webhook or external mirror");
    }
    let read = |found: &Found| match found {
        Found::Record(record) if usable(record) => Some(record.clone()),
        Found::Record(_) | Found::Missing | Found::Unreadable => None,
    };
    let (mut record, is_live) = match read(&current.live) {
        Some(now) => (now, true),
        None => (read(&current.replica).unwrap_or_else(|| held.clone()), false),
    };
    if kind == OutboundKind::Mirror {
        record = with_memory_of(record, held);
    }
    let on = is_live && is_on(&record, kind.switch()) && is_on(held, kind.switch());
    record.insert(kind.switch().to_string(), Value::Bool(on));
    let settings = |record: &Record| {
        let mut settings = record.clone();
        settings.retain(|name, _value| !kind.state().contains(&name.as_str()));
        settings
    };
    let outcome = if !is_live {
        Some(OutboundOutcome::TurnedOff)
    } else {
        (settings(&record) != settings(held)).then_some(OutboundOutcome::KeptCurrent)
    };
    Ok((record, outcome))
}

/// Restores the webhook or external mirror at `live_key` ([`is_outbound`]), and says so
/// if it doesn't come back as the backup has it.
///
/// # Errors
///
/// As [`StricterRestore::restore`].
pub(super) async fn restore(
    from: &StricterRestore<'_>,
    live_key: &str,
) -> Result<(OutboundKind, Option<RestoredOutbound>)> {
    let (kind, uid, id) = split(live_key).context("not the key of a webhook or external mirror")?;
    let outcome = from
        .restore(live_key, |held, current| settle(kind, held, current))
        .await?;
    let told = outcome.map(|outcome| RestoredOutbound {
        repo: Uid::from(uid.to_string()),
        id: id.to_string(),
        outcome,
    });
    Ok((kind, told))
}

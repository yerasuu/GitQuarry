//! Restores the instance's settings without loosening those that say who gets in,
//! where the server listens and connects to, and what a backup keeps (see #1614).

use crate::backup::stricter::{Current, Found, Record, StricterRestore};
use crate::storage::entities::ServerSettings;
use crate::storage::settings::SETTINGS;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;

pub(super) fn is_settings(live_key: &str) -> bool {
    live_key == SETTINGS.key
}

/// Of two retentions, the one that deletes less. `None` deletes nothing.
fn longest(one: Option<u32>, other: Option<u32>) -> Option<u32> {
    one.zip(other).map(|(one, other)| one.max(other))
}

/// Whether the backup covers something, if either of the two says so. Every one of
/// these is on while it isn't set.
fn either(held: Option<bool>, now: Option<bool>) -> Option<bool> {
    if held == Some(false) { now } else { held }
}

fn settled(held: &ServerSettings, now: &ServerSettings) -> ServerSettings {
    let same_dest = held.backup_dest == now.backup_dest;
    ServerSettings {
        web_bind: now.web_bind.clone(),
        ssh_bind: now.ssh_bind.clone(),
        public_url: now.public_url.clone(),
        mirror_extra_hosts: held
            .mirror_extra_hosts
            .iter()
            .filter(|host| now.mirror_extra_hosts.contains(host))
            .cloned()
            .collect(),
        backup_dest: now.backup_dest.clone(),
        backup_enabled: now.backup_enabled || (same_dest && held.backup_enabled),
        backup_include_git: either(held.backup_include_git, now.backup_include_git),
        backup_include_lfs: either(held.backup_include_lfs, now.backup_include_lfs),
        backup_include_releases: either(held.backup_include_releases, now.backup_include_releases),
        backup_include_avatars: either(held.backup_include_avatars, now.backup_include_avatars),
        backup_include_entities: either(held.backup_include_entities, now.backup_include_entities),
        backup_include_audit: either(held.backup_include_audit, now.backup_include_audit),
        backup_snapshot: either(held.backup_snapshot, now.backup_snapshot),
        backup_keep: longest(held.backup_keep, now.backup_keep),
        backup_audit_keep_months: longest(held.backup_audit_keep_months, now.backup_audit_keep_months),
        backup_delete_grace_days: longest(held.backup_delete_grace_days, now.backup_delete_grace_days),
        ..with_sign_in_of(held, now)
    }
}

/// The four settings of OIDC only work together, so they never mix.
fn with_sign_in_of(held: &ServerSettings, now: &ServerSettings) -> ServerSettings {
    ServerSettings {
        oidc_issuer_url: now.oidc_issuer_url.clone(),
        oidc_client_id: now.oidc_client_id.clone(),
        oidc_client_secret: now.oidc_client_secret.clone(),
        oidc_redirect_base_url: now.oidc_redirect_base_url.clone(),
        ..held.clone()
    }
}

/// Nothing tells whether the backup's provider is still trusted, nor its hosts.
fn closed(held: &ServerSettings) -> ServerSettings {
    ServerSettings {
        mirror_extra_hosts: Vec::new(),
        ..with_sign_in_of(held, &ServerSettings::default())
    }
}

fn record_of(settings: &ServerSettings) -> Result<Record> {
    match serde_json::to_value(settings)? {
        Value::Object(record) => Ok(record),
        other => bail!("the settings aren't a record: {other}"),
    }
}

fn settle(held: &Record, current: &Current) -> Result<(Record, Vec<String>)> {
    let backup = ServerSettings::deserialize(held).context("the backup object isn't valid settings")?;
    let now = [&current.live, &current.replica]
        .into_iter()
        .find_map(|found| match found {
            Found::Record(record) => ServerSettings::deserialize(record).ok(),
            Found::Missing | Found::Unreadable => None,
        });
    let settled = record_of(&now.map_or_else(|| closed(&backup), |now| settled(&backup, &now)))?;
    let backup = record_of(&backup)?;
    let kept = settled
        .iter()
        .filter(|(name, value)| backup.get(*name) != Some(value))
        .map(|(name, _value)| name.clone())
        .collect();
    // What a later release added to the record goes back with it.
    let mut record = held.clone();
    // The former name of `mirror_extra_hosts`: with both, it can't be read.
    record.remove("mirror_allowed_hosts");
    record.extend(settled);
    Ok((record, kept))
}

/// Restores the settings at `live_key` ([`is_settings`]), and returns the names of
/// those that don't come back as the backup has them.
///
/// # Errors
///
/// As [`StricterRestore::restore`].
pub(super) async fn restore(from: &StricterRestore<'_>, live_key: &str) -> Result<Vec<String>> {
    from.restore(live_key, settle).await
}

//! Whether an instance is banned, one small object per instance under
//! `.conf/index/instance-bans/`, so that asking doesn't read every peer to find
//! the ban of another link.
//!
//! The peers' own records stay the truth. An entry only spares reading them,
//! and only [`Verdict::Open`] is taken on its word, so what must never happen
//! is an open entry over a standing ban. Hence:
//!
//! - whatever may make a ban cover an instance unsettles its entry first
//!   ([`before_ban`], [`before_losing_protection`]), and isn't done if it can't;
//! - an entry is settled from the records with a CAS on what was there before
//!   they were read, and not for [`SETTLING_SECS`] after it was unsettled, while
//!   that ban may still be on its way to its record.
//!
//! A missing entry, as in a bucket from before they existed or restored from a
//! backup, which doesn't carry them, means reading the records once.

use super::peers::{instance_bans, peers_at};
use super::tokens::hash_token;
use crate::entities::Peer;
use crate::validate::instance_key;
use anyhow::{Context, Result};
use gitquarry_wire::time::unix_secs;
use gitquarry_wire::without_contents;
use s3db::{Backend, Cas, Cipher, Collection, Entity};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// By the hash of the instance's [`instance_key`], which may be longer than a
/// file name on the `files` engine.
const INSTANCE_BANS: Collection = Collection::new(".conf/index/instance-bans").without_history();

/// Longer than any write takes to land and than a CLI command, whose reads are
/// cached, lives.
const SETTLING_SECS: u64 = 600;

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Verdict {
    #[default]
    Unsettled,
    /// No ban covers the instance.
    Open,
    /// The name of the peer that may hold the ban, to be read before believing it.
    BannedAs(String),
}

#[derive(Default, Serialize, Deserialize)]
struct Entry {
    verdict: Verdict,
    /// In Unix seconds, when `verdict` was written.
    at: u64,
}

impl Entry {
    fn now(verdict: Verdict) -> Self {
        Self {
            verdict,
            at: unix_secs(),
        }
    }

    fn may_be_replaced(&self) -> bool {
        unix_secs().saturating_sub(self.at) > SETTLING_SECS
    }
}

/// The ban that holds for the whole instance at `web_base_url`, as
/// [`instance_bans`] finds it: at most two reads once its entry is settled.
///
/// # Errors
///
/// An entry or a record that can't be read: the instance must not be taken for
/// one that isn't banned.
pub(crate) async fn ban_of_instance(
    backend: &dyn Backend,
    cipher: &Cipher,
    web_base_url: &str,
) -> Result<Option<Peer>> {
    let Some(instance) = instance_key(web_base_url) else {
        return Ok(None);
    };
    let name = hash_token(&instance);
    let (entry, etag) = read(backend, cipher, &name).await?;
    match entry.as_ref().map(|entry| &entry.verdict) {
        Some(Verdict::Open) => return Ok(None),
        Some(Verdict::BannedAs(peer_name)) => {
            let (peer, _) = Peer::get(backend, cipher, peer_name).await?;
            if let Some(ban) = peer.filter(|p| p.banned && p.instance().as_ref() == Some(&instance)) {
                return Ok(Some(ban));
            }
        }
        Some(Verdict::Unsettled) | None => {}
    }
    let mut known = peers_at(backend, cipher, web_base_url).await?;
    let ban = instance_bans(&known).next().map(|(_, ban)| ban.name.clone());
    if entry.as_ref().is_none_or(Entry::may_be_replaced) {
        let settled = Entry::now(ban.clone().map_or(Verdict::Open, Verdict::BannedAs));
        // A conflict is someone else having settled it, or a ban on its way.
        if let Err(e) = INSTANCE_BANS
            .put(backend, cipher, &name, &settled, etag.as_deref())
            .await
        {
            tracing::warn!(target: "gitquarry_federation::peers", %instance, error = %without_contents(&e), "couldn't note whether an instance is banned; the next check reads every peer again");
        }
    }
    Ok(ban.and_then(|name| {
        known
            .iter()
            .position(|p| p.name == name)
            .map(|at| known.swap_remove(at))
    }))
}

/// To be called before storing `peer`, banned: from here on nobody takes its
/// instance for open without having seen the ban.
///
/// # Errors
///
/// The entry couldn't be changed: the ban must not be stored, as it would leave
/// the instance's other links working.
pub(super) async fn before_ban(backend: &dyn Backend, cipher: &Cipher, peer: &Peer) -> Result<()> {
    // A sister's ban may not hold for the whole instance; only its records tell.
    let verdict = match peer.synced_from_sister {
        Some(_) => Verdict::Unsettled,
        None => Verdict::BannedAs(peer.name.clone()),
    };
    unsettle(backend, cipher, peer, verdict).await
}

/// To be called before `peer`, as it is stored now, is deleted or stops being a
/// sister: that may be all that kept a sister's ban of another name from
/// covering the instance ([`Peer::is_beyond_sisters`]).
///
/// # Errors
///
/// As [`before_ban`].
pub(crate) async fn before_losing_protection(backend: &dyn Backend, cipher: &Cipher, peer: &Peer) -> Result<()> {
    if !peer.is_beyond_sisters() {
        return Ok(());
    }
    unsettle(backend, cipher, peer, Verdict::Unsettled).await
}

/// Always writes, even over an entry that isn't open: whoever is settling it
/// read the records too early and has to lose the CAS.
async fn unsettle(backend: &dyn Backend, cipher: &Cipher, peer: &Peer, verdict: Verdict) -> Result<()> {
    const MAX_ATTEMPTS: usize = 5;
    let Some(instance) = peer.instance() else {
        return Ok(());
    };
    let name = hash_token(&instance);
    for _ in 0..MAX_ATTEMPTS {
        let (_, etag) = read(backend, cipher, &name).await?;
        let entry = Entry::now(verdict.clone());
        if INSTANCE_BANS
            .put(backend, cipher, &name, &entry, etag.as_deref())
            .await?
            == Cas::Ok
        {
            return Ok(());
        }
    }
    Err(super::changed_meanwhile(&peer.name).into())
}

async fn read(backend: &dyn Backend, cipher: &Cipher, name: &str) -> Result<(Option<Entry>, Option<String>)> {
    INSTANCE_BANS
        .get(backend, cipher, name)
        .await
        .context("reading whether an instance is banned")
}

/// Checks the entries against `peers`, all of them as just listed, for what the
/// rules above can't see: a ban by a version without them, or one a restore
/// brought back. Forgets the instances no peer is about any more. An entry that
/// fails is logged and left for the next call.
pub async fn align_instance_bans(backend: &dyn Backend, cipher: &Cipher, peers: &[Peer]) {
    let known: HashSet<String> = peers
        .iter()
        .filter_map(Peer::instance)
        .map(|i| hash_token(&i))
        .collect();
    let banned: HashSet<String> = instance_bans(peers).map(|(i, _)| hash_token(&i)).collect();
    let names = match INSTANCE_BANS.list_names(backend).await {
        Ok(names) => names,
        Err(e) => {
            tracing::warn!(target: "gitquarry_federation::peers", error = %without_contents(&e), "couldn't list which instances are noted as banned or not");
            return;
        }
    };
    for name in &names {
        if let Err(e) = align_entry(backend, cipher, name, known.contains(name), banned.contains(name)).await {
            tracing::warn!(target: "gitquarry_federation::peers", entry = %name, error = %without_contents(&e), "couldn't check whether an instance is noted as banned");
        }
    }
}

async fn align_entry(backend: &dyn Backend, cipher: &Cipher, name: &str, known: bool, banned: bool) -> Result<()> {
    let (Some(entry), Some(etag)) = read(backend, cipher, name).await? else {
        return Ok(());
    };
    let wrong = match entry.verdict {
        Verdict::Open => banned,
        Verdict::BannedAs(_) => !banned && entry.may_be_replaced(),
        Verdict::Unsettled => false,
    };
    // Either way a conflict is an entry newer than `peers`.
    if wrong {
        let _ = INSTANCE_BANS
            .put(backend, cipher, name, &Entry::now(Verdict::Unsettled), Some(&etag))
            .await?;
    } else if !known && entry.may_be_replaced() {
        // Only an old one: whoever read "no entry" before it was made and still
        // is at it would put it back from records that old.
        let _ = backend.delete_cas(&INSTANCE_BANS.key(name)?, &etag).await?;
    }
    Ok(())
}

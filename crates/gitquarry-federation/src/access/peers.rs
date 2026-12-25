//! [`Peer`] CRUD and listing — federation layer 1. A `Peer` is only ever
//! resolved by its own `name`; whether its instance is banned under any name is
//! what [`super::instance_bans`] keeps at hand.

use super::instance_bans::{ban_of_instance, before_ban};
use crate::entities::Peer;
use crate::user_error::UserError;
use crate::validate::instance_key;
use anyhow::{Result, bail};
use futures::stream::{StreamExt, TryStreamExt};
use gitquarry_i18n::web::federation_peers as t;
use s3db::{Backend, Cas, Cipher, Entity};
use std::collections::HashSet;

const MAX_PEER_NAME_LEN: usize = 128;

/// Records [`list_peer_records`] reads at once.
const CONCURRENT_READS: usize = 16;

/// What every stored peer name keeps to, whenever it was stored: it's a
/// literal S3 key segment (`.conf/peers/<name>.json`). A name about to be
/// taken for the first time goes through [`validate_new_peer_name`] instead;
/// this looser rule is what lets an older name still be unlinked or banned.
pub fn validate_peer_name(name: &str) -> Result<()> {
    if name.trim().is_empty() || name.len() > MAX_PEER_NAME_LEN {
        bail!(UserError::translated(|l| t::peer_name_length(l, MAX_PEER_NAME_LEN)));
    }
    if name.contains(|c: char| c.is_control()) {
        bail!(UserError::translated(t::peer_name_control));
    }
    if name.contains('/') || name.contains('\\') {
        bail!(UserError::translated(t::peer_name_slash));
    }
    // Core joins the name into `mirrors_root/_remote/<name>/<repo>`, where
    // `..` would climb out of `_remote` into the local uid-keyed mirrors.
    if name == "." || name == ".." {
        bail!(UserError::translated(t::peer_name_dots));
    }
    Ok(())
}

/// The names this instance accepts from now on, its own `instance_name`
/// included. ASCII only, so no name can pass for another one with a
/// look-alike letter or a direction override; no character that means
/// something in a URL (`?`, `#`, `%`) or in markup, since the name is a path
/// segment of `/_remote/<name>/<repo>`; and a first character that can't
/// start a hidden file, a dot segment or a command-line option.
///
/// # Errors
///
/// Whatever [`validate_peer_name`] refuses, and any name outside that set.
pub fn validate_new_peer_name(name: &str) -> Result<()> {
    validate_peer_name(name)?;
    if !name.starts_with(|c: char| c.is_ascii_alphanumeric()) || name.ends_with(' ') {
        bail!(UserError::translated(t::peer_name_edges));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-' | ':'))
    {
        bail!(UserError::translated(t::peer_name_charset));
    }
    Ok(())
}

/// A stub that isn't banned is no peer at all: nobody linked it and nothing
/// is cut off, it only remembers a lifted ban.
fn is_peer(record: &Peer) -> bool {
    record.banned || !record.is_stub()
}

/// Fetches one linked or banned peer by name — `None` means "no such peer".
pub async fn get_peer(backend: &dyn Backend, cipher: &Cipher, name: &str) -> Result<Option<Peer>> {
    Ok(Peer::get(backend, cipher, name).await?.0.filter(is_peer))
}

/// The bans among `peers` that hold for a whole instance, each with its
/// [`Peer::instance`]. `peers` has to have every record of the instances asked
/// about: a sister can't cut off a sister of this instance, nor a peer whose
/// sister ban was lifted here, and what it banned under another name must not do
/// so by address.
pub(crate) fn instance_bans(peers: &[Peer]) -> impl Iterator<Item = (String, &Peer)> {
    let beyond_sisters: HashSet<String> = peers
        .iter()
        .filter(|p| p.is_beyond_sisters())
        .filter_map(Peer::instance)
        .collect();
    peers
        .iter()
        .filter(|p| p.banned)
        .filter_map(|p| Some((p.instance()?, p)))
        .filter(move |(instance, p)| !(p.synced_from_sister.is_some() && beyond_sisters.contains(instance)))
}

/// The ban that cuts `peer` off, stored on its own record or on another one of
/// its instance ([`instance_bans`]). `peers` has to have every record of that
/// instance. [`Peer::banned`] alone misses the second kind, so it never decides
/// whether a peer may do something.
pub fn ban_covering<'a>(peers: &'a [Peer], peer: &'a Peer) -> Option<&'a Peer> {
    if peer.banned {
        return Some(peer);
    }
    let linked = peer.instance().filter(|_| !peer.is_stub())?;
    instance_bans(peers).find_map(|(instance, ban)| (instance == linked).then_some(ban))
}

/// Tells the peers no ban covers, as [`ban_covering`] does but for many of
/// them, going through `peers` once.
pub(crate) fn open_in(peers: &[Peer]) -> impl Fn(&Peer) -> bool + use<> {
    let banned: HashSet<String> = instance_bans(peers).map(|(instance, _)| instance).collect();
    move |peer| !peer.banned && peer.instance().is_none_or(|instance| !banned.contains(&instance))
}

/// A ban in force, for whoever has to say why a peer is refused.
pub(crate) struct StandingBan {
    pub(crate) reason: Option<String>,
}

/// [`ban_covering`] for a `peer` just read, with the other records as they are
/// now, through [`ban_of_instance`].
///
/// # Errors
///
/// As [`ban_of_instance`]: the peer must not be taken for one that isn't banned.
pub(crate) async fn ban_on(backend: &dyn Backend, cipher: &Cipher, peer: &Peer) -> Result<Option<StandingBan>> {
    if peer.banned {
        return Ok(Some(StandingBan {
            reason: peer.ban_reason.clone(),
        }));
    }
    let ban = ban_of_instance(backend, cipher, &peer.web_base_url).await?;
    Ok(ban.map(|ban| StandingBan { reason: ban.ban_reason }))
}

/// The links in `peers` to the instance `peer` links, under other names: made
/// before [`crate::domain::peer::add`] refused the second one. A ban covers them
/// all ([`ban_covering`]), but each keeps its own access level, so an admin has
/// to be told to delete one.
pub fn other_links<'a>(peers: &'a [Peer], peer: &'a Peer) -> impl Iterator<Item = &'a Peer> {
    let instance = peer.instance().filter(|_| !peer.is_stub());
    peers
        .iter()
        .filter(move |p| !p.is_stub() && p.name != peer.name && instance.is_some() && p.instance() == instance)
}

/// The linked or banned peers of the instance at `web_base_url`, told by
/// [`instance_key`]: a name is free to change, so what holds for an instance
/// has to be looked up by where it answers.
pub(crate) async fn peers_at(backend: &dyn Backend, cipher: &Cipher, web_base_url: &str) -> Result<Vec<Peer>> {
    let Some(instance) = instance_key(web_base_url) else {
        return Ok(Vec::new());
    };
    let mut peers = list_all_peers(backend, cipher).await?;
    peers.retain(|p| p.instance().as_ref() == Some(&instance));
    Ok(peers)
}

/// The name under which the instance at `web_base_url` is banned, if it is.
pub(crate) async fn ban_at(backend: &dyn Backend, cipher: &Cipher, web_base_url: &str) -> Result<Option<String>> {
    let ban = ban_of_instance(backend, cipher, web_base_url).await?;
    Ok(ban.map(|ban| ban.name))
}

/// CAS-writes one peer's full record to its own key. The way to store a ban,
/// never `Peer::put`: its instance is no longer noted as open by then
/// ([`before_ban`]).
pub async fn put_peer(backend: &dyn Backend, cipher: &Cipher, peer: &Peer, expected_etag: Option<&str>) -> Result<Cas> {
    if peer.banned {
        before_ban(backend, cipher, peer).await?;
    }
    peer.put(backend, cipher, expected_etag).await
}

/// Stores a change to `peer`, read earlier at `etag`.
///
/// # Errors
///
/// A bucket error, or the peer having changed since it was read: the change
/// isn't stored, and the caller must not act as if it were.
pub async fn update_peer(backend: &dyn Backend, cipher: &Cipher, peer: &Peer, etag: Option<&str>) -> Result<()> {
    if put_peer(backend, cipher, peer, etag).await? == Cas::Conflict {
        return Err(changed_meanwhile(&peer.name).into());
    }
    Ok(())
}

/// What whoever changes `name` is told when another change overtook theirs.
pub(crate) fn changed_meanwhile(name: &str) -> UserError {
    let name = name.to_string();
    UserError::translated(move |l| t::changed_meanwhile(l, &name))
}

/// Deletes a peer's own object if it is still at `etag`. `Conflict` means it
/// changed since, a ban put on it included, and nothing was deleted.
///
/// Leaves no archived copy, unlike `Peer::delete`.
///
/// # Errors
///
/// The bucket refused or failed: the peer may still be there.
pub async fn delete_peer_object(backend: &dyn Backend, name: &str, etag: &str) -> Result<Cas> {
    backend.delete_cas(&Peer::COLLECTION.key(name)?, etag).await
}

/// Every linked or banned peer: what all but the `/_peers` page work from, so
/// a leftover stub is neither called nor shown as linked.
pub async fn list_all_peers(backend: &dyn Backend, cipher: &Cipher) -> Result<Vec<Peer>> {
    let mut peers = list_peer_records(backend, cipher).await?;
    peers.retain(is_peer);
    Ok(peers)
}

/// The linked peers no ban covers ([`ban_covering`]).
pub(crate) async fn list_open_peers(backend: &dyn Backend, cipher: &Cipher) -> Result<Vec<Peer>> {
    let mut peers = list_all_peers(backend, cipher).await?;
    let open = open_in(&peers);
    peers.retain(open);
    Ok(peers)
}

/// Every stored `Peer`, stubs of lifted bans included ([`Peer::is_stub`]), so
/// an admin can see and delete them, via the collection's own key listing then a concurrent
/// fan-out of tiny per-peer GETs. The peer count is admin/moderator-curated
/// and expected to stay small, so this is fine to call on every `/_peers`
/// render without a cache of its own.
pub async fn list_peer_records(backend: &dyn Backend, cipher: &Cipher) -> Result<Vec<Peer>> {
    let names = Peer::list_keys(backend).await?;
    let mut peers: Vec<Peer> = futures::stream::iter(names)
        .map(|name| async move { anyhow::Ok(Peer::get(backend, cipher, &name).await?.0) })
        .buffer_unordered(CONCURRENT_READS)
        .try_filter_map(|peer| async move { Ok(peer) })
        .try_collect()
        .await?;
    peers.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(peers)
}

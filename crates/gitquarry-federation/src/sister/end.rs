//! The way out of a sister relationship, and of the bans it brought.

use super::instance_uid;
use crate::access::{self, sister_index};
use crate::entities::{Peer, PeerAccessLevel};
use crate::user_error::UserError;
use anyhow::Result;
use gitquarry_i18n::web::federation_peers as t;
use gitquarry_i18n::web::federation_tokens::no_such_peer;
use s3db::{Backend, Cas, Cipher};
use std::collections::HashSet;

/// Ends the relationship with `name`, or withdraws the request for it, and
/// keeps the peer linked, banned if it was: the one way out for a banned
/// sister, which can't be deleted while banned and whose sync an unban would
/// resume. Its secret is deleted and the bans it brought are lifted
/// ([`lift_bans_from`]). The other side isn't told; its calls are refused from
/// then on. A no-op for a peer that has nothing of this, so it can be retried.
///
/// # Errors
///
/// An unknown peer, a bucket error, or a peer changed at the same time.
pub async fn end(backend: &dyn Backend, cipher: &Cipher, name: &str) -> Result<()> {
    if access::get_peer(backend, cipher, name).await?.is_none() {
        return Err({
            let name = name.to_string();
            UserError::translated(move |l| no_such_peer(l, &name)).into()
        });
    }
    deactivate(backend, cipher, name).await?;
    access::delete_peer_credential(backend, cipher, &instance_uid(), name).await?;
    lift_bans_from(backend, cipher, name).await
}

/// Stores that `name` is no sister and isn't asked to be one, before anything
/// it left is cleaned up: from here on nothing it sends is applied.
///
/// # Errors
///
/// A bucket error, or a peer changed at the same time.
pub async fn deactivate(backend: &dyn Backend, cipher: &Cipher, name: &str) -> Result<()> {
    let (peer, etag) = Peer::get(backend, cipher, name).await?;
    let Some(mut peer) = peer.filter(|p| p.sister_confirmed || p.sister_requested) else {
        return Ok(());
    };
    peer.sister_confirmed = false;
    peer.sister_requested = false;
    access::update_peer(backend, cipher, &peer, etag.as_deref()).await?;
    // Only tidiness: the lookup grants nothing for a peer that is no sister.
    if let Ok(Some(stored)) = access::get_peer_credential(backend, cipher, &instance_uid(), &peer).await {
        sister_index::forget_sister_secret(backend, &stored.secret).await?;
    }
    Ok(())
}

/// Lifts every ban standing here on `sister_name`'s word, as if it had lifted
/// them itself: for a relationship that ends, after which nothing would ever
/// lift them. A ban another sister also holds comes back with that one's next
/// reconciliation.
///
/// # Errors
///
/// A bucket error, or a peer changed at the same time; the bans not reached
/// yet stay for a retry.
pub async fn lift_bans_from(backend: &dyn Backend, cipher: &Cipher, sister_name: &str) -> Result<()> {
    for listed in access::list_all_peers(backend, cipher).await? {
        if listed.is_banned_by_sister(sister_name) {
            lift_ban_of(backend, cipher, sister_name, &listed.name).await?;
        }
    }
    Ok(())
}

/// Lifts the bans in `peers` that stand on the word of an instance that is no
/// sister here: left by a version that didn't lift them with the sister, or by
/// an ending cut short. A banned sister still is one, so its bans stay.
///
/// # Errors
///
/// As [`lift_bans_from`]; what is left waits for the next call.
pub(super) async fn lift_orphaned_bans(backend: &dyn Backend, cipher: &Cipher, peers: &[Peer]) -> Result<()> {
    let sisters: HashSet<&str> = peers
        .iter()
        .filter(|p| p.sister_confirmed)
        .map(|p| p.name.as_str())
        .collect();
    let gone: HashSet<&str> = peers
        .iter()
        .filter(|p| p.banned)
        .filter_map(|p| p.synced_from_sister.as_deref())
        .filter(|name| !sisters.contains(name))
        .collect();
    for name in gone {
        // `peers` was read a while ago; the handshake may have ended since.
        let now = access::get_peer(backend, cipher, name).await?;
        if now.is_some_and(|p| p.sister_confirmed) {
            continue;
        }
        tracing::info!(target: "gitquarry_federation::sister", sister = %name, "lifting the bans of a sister that is gone");
        lift_bans_from(backend, cipher, name).await?;
    }
    Ok(())
}

/// Lifts the ban of `peer_name` if it still stands on `sister_name`'s word.
pub(super) async fn lift_ban_of(
    backend: &dyn Backend,
    cipher: &Cipher,
    sister_name: &str,
    peer_name: &str,
) -> Result<()> {
    let (peer, etag) = Peer::get(backend, cipher, peer_name).await?;
    let Some(peer) = peer.filter(|p| p.is_banned_by_sister(sister_name)) else {
        return Ok(());
    };
    if lift(backend, cipher, peer, etag.as_deref()).await? == Cas::Conflict {
        return Err({
            let name = peer_name.to_string();
            let sister = sister_name.to_string();
            UserError::translated(move |l| t::changed_while_lifting(l, &name, &sister)).into()
        });
    }
    Ok(())
}

/// Clears a sister's ban from `peer`, or removes the record if the ban was
/// all there was to it. `Conflict` if the peer is no longer at `etag`, with
/// nothing changed: the ban there now may be this instance's own.
pub(super) async fn lift(backend: &dyn Backend, cipher: &Cipher, mut peer: Peer, etag: Option<&str>) -> Result<Cas> {
    let sister_name = peer.synced_from_sister.take();
    let stored = if peer.is_stub() {
        match etag {
            Some(etag) => access::delete_peer_object(backend, &peer.name, etag).await?,
            None => Cas::Conflict,
        }
    } else {
        clear_ban(&mut peer);
        peer.put(backend, cipher, etag).await?
    };
    if let Some(sister_name) = sister_name.filter(|_| stored == Cas::Ok) {
        sister_index::remove_sister_ban(backend, &sister_name, &peer.name).await;
    }
    Ok(stored)
}

fn clear_ban(peer: &mut Peer) {
    peer.banned = false;
    peer.ban_reason = None;
    peer.banned_at = None;
    peer.banned_by = String::new();
    peer.access_level = PeerAccessLevel::BrowseOnly;
}

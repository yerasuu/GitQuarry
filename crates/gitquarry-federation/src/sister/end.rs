//! The way out of a sister relationship, and of the bans it brought.

use super::{credential_for, instance_uid, is_active_sister};
use crate::access::{self, sister_index};
use crate::domain::peer::{LinkReset, quoted, reset_covered_link};
use crate::entities::{Peer, PeerAccessLevel};
use crate::user_error::UserError;
use crate::validate::PeerTransport;
use anyhow::Result;
use gitquarry_i18n::web::federation_peers as t;
use gitquarry_i18n::web::federation_tokens::no_such_peer;
use gitquarry_wire::without_contents;
use s3db::{Backend, Cas, Cipher, Entity};
use std::collections::HashSet;

/// What the steps of an ending have changed so far, which stays changed if a
/// later one fails.
#[derive(Debug, Default)]
pub(crate) struct Ending {
    /// The relationship, or the request for it, is over.
    pub(crate) over: bool,
    /// The names whose ban is gone.
    pub(crate) lifted: Vec<String>,
    /// The links without a ban of their own that were taken down to
    /// `BrowseOnly`, which they stay at.
    pub(crate) reset: Vec<String>,
}

impl Ending {
    pub(crate) fn is_nothing(&self) -> bool {
        !self.over && self.lifted.is_empty() && self.reset.is_empty()
    }

    /// Adds the records it changed to an audit entry's detail. To be added
    /// last: the names come after their count because a sister may have
    /// brought more bans than an entry has room for.
    pub(crate) fn note_names(&self, note: &mut String) {
        for (what, names) in [
            ("links reset to browse_only", &self.reset),
            ("bans lifted", &self.lifted),
        ] {
            if !names.is_empty() {
                note.push_str(&format!("; {what}: {} ({})", names.len(), quoted(names)));
            }
        }
    }
}

/// An [`end`] that failed after changing something.
#[derive(Debug)]
pub struct PartlyEnded {
    ending: Ending,
    /// Why it failed, if that may be shown. The rest is in the log.
    reason: Option<String>,
}

impl PartlyEnded {
    /// The [`PartlyEnded`] `error` carries, if anything was changed.
    pub fn of(error: &anyhow::Error) -> Option<&Self> {
        error.downcast_ref()
    }

    /// The detail of the audit entry. Holds nothing the user who ended the
    /// relationship may not see.
    pub fn audit_note(&self) -> String {
        let mut note = format!(
            "incomplete: {}",
            self.reason.as_deref().unwrap_or("the bucket failed, see the log")
        );
        if self.ending.over {
            note.push_str("; sister relationship ended");
        }
        self.ending.note_names(&mut note);
        note
    }
}

impl std::fmt::Display for PartlyEnded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ending the sister relationship stopped partway")
    }
}

impl std::error::Error for PartlyEnded {}

/// Ends the relationship with `name`, or withdraws the request for it, and
/// keeps the peer linked, banned if it was: the one way out for a banned
/// sister, which can't be deleted while banned and whose sync an unban would
/// resume. Its secret is deleted and the bans it brought are lifted
/// ([`lift_bans_from`]). The other side's calls are refused from then on;
/// telling it is the caller's part ([`EndNotice`]). A no-op for a peer that has nothing of this, so it can be retried.
///
/// # Errors
///
/// An unknown peer, a bucket error, or a peer changed at the same time. What
/// was done before the failure stays done, and the error carries it as a
/// [`PartlyEnded`], for the audit trail.
pub async fn end(backend: &dyn Backend, cipher: &Cipher, name: &str) -> Result<()> {
    if access::get_peer(backend, cipher, name).await?.is_none() {
        return Err({
            let name = name.to_string();
            UserError::translated(move |l| no_such_peer(l, &name)).into()
        });
    }
    let mut ending = Ending::default();
    let Err(error) = end_steps(backend, cipher, name, &mut ending).await else {
        return Ok(());
    };
    if ending.is_nothing() {
        return Err(error);
    }
    let reason = error.downcast_ref::<UserError>().map(UserError::to_string);
    Err(error.context(PartlyEnded { ending, reason }))
}

/// The steps of [`end`], each noted in `ending` once it is.
async fn end_steps(backend: &dyn Backend, cipher: &Cipher, name: &str, ending: &mut Ending) -> Result<()> {
    deactivate(backend, cipher, name, ending).await?;
    access::delete_peer_credential(backend, cipher, &instance_uid(), name).await?;
    lift_bans_from(backend, cipher, name, ending).await
}

/// The other side of [`end`]: `sister`, as [`super::sister_by_secret`] found it,
/// ended the relationship. It gives that instance nothing it couldn't do
/// already, since it can lift every ban it brought here. A no-op, answered with
/// `false`, if the relationship is no longer the one it proved to be in.
///
/// # Errors
///
/// As [`end`].
pub async fn end_from_sister(backend: &dyn Backend, cipher: &Cipher, sister: &Peer) -> Result<bool> {
    let now = access::get_peer(backend, cipher, &sister.name).await?;
    let Some(now) = now.filter(|now| now.link_id == sister.link_id) else {
        return Ok(false);
    };
    if !is_active_sister(backend, cipher, &now).await? {
        return Ok(false);
    }
    end(backend, cipher, &sister.name).await?;
    Ok(true)
}

/// What tells a sister that the relationship is over. Taken before
/// [`end`] or [`crate::domain::peer::delete`], which remove what the call
/// needs, and sent after, so that a sister is never told of an ending that
/// didn't happen.
pub struct EndNotice {
    sister: Peer,
    secret: String,
}

impl EndNotice {
    /// `None` when there is nobody to tell: no peer called `name`, one that is
    /// no sister, or a banned one, which is never called. Neither does a
    /// bucket error stop the ending; it is logged.
    pub async fn prepare(backend: &dyn Backend, cipher: &Cipher, name: &str) -> Option<Self> {
        let read = async {
            // The ending itself says what is wrong with such a name.
            if access::validate_peer_name(name).is_err() {
                return Ok(None);
            }
            let sister = access::get_peer(backend, cipher, name).await?;
            let Some(sister) = sister.filter(|p| p.sister_confirmed) else {
                return Ok(None);
            };
            // `None` for a banned one.
            let secret = credential_for(backend, cipher, name).await?;
            Ok::<_, anyhow::Error>(secret.map(|secret| Self { sister, secret }))
        };
        read.await.unwrap_or_else(|e| {
            tracing::warn!(target: "gitquarry_federation::sister", sister = %super::loggable_name(name), error = %without_contents(&e), "couldn't prepare to tell a sister that the relationship ends");
            None
        })
    }

    /// Tells the sister, unless the relationship still stands here. To be
    /// called whether the ending succeeded or failed: one that failed half-way
    /// may be past the point where the relationship is over, and a retry finds
    /// no sister to tell. Best-effort, for at most one call's timeout: a
    /// sister that misses it, or runs a version without the route, keeps the
    /// relationship on its side until an admin there ends it.
    pub async fn send(self, backend: &dyn Backend, cipher: &Cipher, transport: PeerTransport) {
        let Self { sister, secret } = self;
        let told = async {
            let now = access::get_peer(backend, cipher, &sister.name).await?;
            if now.is_some_and(|now| now.sister_confirmed) {
                return Ok(false);
            }
            crate::instance_client::send_sister_end(&sister.web_base_url, &secret, transport).await?;
            Ok::<_, anyhow::Error>(true)
        };
        match told.await {
            Ok(true) => {
                tracing::info!(target: "gitquarry_federation::sister", sister = %sister.name, "sister told that the relationship ended");
            }
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(target: "gitquarry_federation::sister", sister = %sister.name, error = %without_contents(&e), "couldn't tell a sister that the relationship ended; it has to be ended there too");
            }
        }
    }
}

/// Stores that `name` is no sister and isn't asked to be one, before anything
/// it left is cleaned up: from here on nothing it sends is applied.
///
/// # Errors
///
/// A bucket error, or a peer changed at the same time.
pub(crate) async fn deactivate(backend: &dyn Backend, cipher: &Cipher, name: &str, ending: &mut Ending) -> Result<()> {
    let (peer, etag) = Peer::get(backend, cipher, name).await?;
    let Some(mut peer) = peer.filter(|p| p.sister_confirmed || p.sister_requested) else {
        return Ok(());
    };
    access::before_losing_protection(backend, cipher, &peer).await?;
    peer.sister_confirmed = false;
    peer.sister_requested = false;
    peer.sister_secret_hash = String::new();
    access::update_peer(backend, cipher, &peer, etag.as_deref()).await?;
    ending.over = true;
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
pub(crate) async fn lift_bans_from(
    backend: &dyn Backend,
    cipher: &Cipher,
    sister_name: &str,
    ending: &mut Ending,
) -> Result<()> {
    let peers = access::list_all_peers(backend, cipher).await?;
    for listed in peers.iter().filter(|p| p.is_banned_by_sister(sister_name)) {
        lift_ban_of(backend, cipher, sister_name, &listed.name, &peers, ending).await?;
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
        lift_bans_from(backend, cipher, name, &mut Ending::default()).await?;
    }
    Ok(())
}

/// Lifts the ban of `peer_name` if it still stands on `sister_name`'s word.
/// `peers` as for [`lift`].
pub(super) async fn lift_ban_of(
    backend: &dyn Backend,
    cipher: &Cipher,
    sister_name: &str,
    peer_name: &str,
    peers: &[Peer],
    ending: &mut Ending,
) -> Result<()> {
    let (peer, etag) = Peer::get(backend, cipher, peer_name).await?;
    let Some(peer) = peer.filter(|p| p.is_banned_by_sister(sister_name)) else {
        return Ok(());
    };
    if lift(backend, cipher, peer, etag.as_deref(), peers, ending).await? == Cas::Conflict {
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
/// nothing lifted: the ban there now may be this instance's own.
///
/// The other links the ban covered, looked for in `peers`, the full list, come
/// out of it at `BrowseOnly` like `peer` itself. They are taken down first, so
/// a failure or a `Conflict` on one leaves the ban standing.
pub(super) async fn lift(
    backend: &dyn Backend,
    cipher: &Cipher,
    mut peer: Peer,
    etag: Option<&str>,
    peers: &[Peer],
    ending: &mut Ending,
) -> Result<Cas> {
    let instance = peer.instance();
    let covered = peers.iter().filter(|p| {
        !p.banned && instance.is_some() && p.instance() == instance && access::ban_covering(peers, p).is_some()
    });
    for link in covered {
        match reset_covered_link(backend, cipher, &link.name, false).await? {
            LinkReset::Done => ending.reset.push(link.name.clone()),
            LinkReset::NotNeeded => {}
            LinkReset::Conflict => return Ok(Cas::Conflict),
        }
    }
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
    if stored == Cas::Ok {
        if let Some(sister_name) = sister_name {
            sister_index::remove_sister_ban(backend, &sister_name, &peer.name).await;
        }
        ending.lifted.push(peer.name);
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

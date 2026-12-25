//! Sister-instance mutual handshake and ban-list sync
//! (`docs/federation-binary-split-concept.md` section 7) — two instances
//! converge to an identical ban list, in both directions, including
//! future bans/unbans from either side.
//!
//! **Elevation, not a new link type**: only a peer this instance already
//! linked *manually* (`entities::Peer::auto_linked == false`) is eligible
//! — sister status implies enough trust to accept bans from the other
//! side, a materially higher bar than browse/fork access, so it inherits
//! `access_level`'s own "no unilateral trust" caution.
//!
//! **Mutual consent, never unilateral**: both sides must independently set
//! `sister_requested` before `sister_confirmed` ever becomes `true` on
//! either. The handshake secret reuses [`crate::access::PeerCredential`]'s
//! exact storage shape (`.conf/peer-tokens/<uid>/<peer_name>.json`) rather
//! than inventing a second secret-exchange mechanism — keyed under
//! [`gitquarry_wire::Uid::default`] (the "no claim"/system pseudo-user
//! sentinel that type's own doc comment describes) since this credential
//! belongs to the *instance*, not any one of its users.

mod end;

pub use end::{EndNotice, PartlyEnded, end, end_from_sister};
pub(crate) use end::{Ending, deactivate, lift_bans_from};

use crate::access::{self, sister_index};
use crate::entities::{Peer, PeerAccessLevel};
use crate::state::FederationState;
use crate::user_error::UserError;
use crate::validate::{
    MAX_BAN_REASON_CHARS, MAX_BANNED_BY_CHARS, PeerTransport, clamp_ban_text, validate_git_base_url,
    validate_web_base_url,
};
use anyhow::{Result, bail};
use futures::future::join_all;
use gitquarry_i18n::web::federation_peers as t;
use gitquarry_i18n::web::federation_tokens::no_such_peer;
use gitquarry_wire::Uid;
use gitquarry_wire::address::shown_url;
use gitquarry_wire::time::{format_unix_secs, unix_secs};
use gitquarry_wire::without_contents;
use s3db::{Backend, Cipher, Entity};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

/// The pseudo-user a sister handshake secret is filed under —
/// `PeerCredential` storage is per-user by design, but this credential
/// belongs to the instance as a whole.
fn instance_uid() -> Uid {
    Uid::default()
}

const MAX_LOGGED_NAME_CHARS: usize = 128;

/// Whether ban sync runs with `peer`, just read, in either direction. A ban
/// that covers it suspends that without ending the relationship: both sides
/// stay `sister_confirmed`, so an unban resumes the sync without another
/// handshake.
async fn is_active_sister(backend: &dyn Backend, cipher: &Cipher, peer: &Peer) -> Result<bool> {
    Ok(peer.sister_confirmed && access::ban_on(backend, cipher, peer).await?.is_none())
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BanAction {
    Ban,
    Unban,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BanEventWire {
    pub peer_name: String,
    pub git_base_url: String,
    /// What tells which instance is banned, whatever name it goes by where the
    /// event arrives. Optional both ways: a version without it neither sends
    /// it nor minds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_base_url: Option<String>,
    pub action: BanAction,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub banned_by: String,
    #[serde(default)]
    pub banned_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SisterBanEntry {
    pub peer_name: String,
    pub git_base_url: String,
    /// As [`BanEventWire::web_base_url`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_base_url: Option<String>,
    pub ban_reason: String,
    pub banned_by: String,
    pub banned_at: Option<String>,
}

/// Admin/moderator action: `Err` if `name` isn't linked at all, is banned
/// (its address under another name included), was auto-linked via gossip, or is already a sister. Raises the *local* flag
/// and stages a fresh handshake secret for `name`, returned for the
/// caller to offer in the handshake — the outbound HTTP call itself is the
/// caller's job (`web::peers`), same domain/web split every other action
/// here follows. Staged, the secret authenticates nothing yet
/// ([`sister_by_secret`] only considers confirmed sisters); it only lets
/// [`verify_staged_secret`] vouch for it when `name` dials back.
pub async fn request(backend: &dyn Backend, cipher: &Cipher, name: &str) -> Result<String> {
    let (peer, etag) = Peer::get(backend, cipher, name).await?;
    let Some(mut peer) = peer else {
        return Err({
            let name = name.to_string();
            UserError::translated(move |l| no_such_peer(l, &name)).into()
        });
    };
    if peer.banned {
        return Err({
            let name = name.to_string();
            UserError::translated(move |l| t::banned_unban_first(l, &name)).into()
        });
    }
    refuse_banned_address(backend, cipher, &peer).await?;
    if peer.auto_linked {
        return Err({
            let name = name.to_string();
            UserError::translated(move |l| t::auto_linked_no_sister(l, &name)).into()
        });
    }
    if peer.sister_confirmed {
        return Err({
            let name = name.to_string();
            UserError::translated(move |l| t::already_sister(l, &name)).into()
        });
    }
    peer.sister_requested = true;
    access::update_peer(backend, cipher, &peer, etag.as_deref()).await?;
    let secret = access::generate_secret();
    access::set_peer_credential(backend, cipher, &instance_uid(), &peer, &secret, "sister handshake").await?;
    Ok(secret)
}

/// An instance linked under two names, one of them banned, is banned: its
/// other name must not get it a handshake.
async fn refuse_banned_address(backend: &dyn Backend, cipher: &Cipher, peer: &Peer) -> Result<()> {
    if let Some(ban) = access::ban_at(backend, cipher, &peer.web_base_url).await? {
        return Err({
            let name = peer.name.to_string();
            let banned = ban.to_string();
            UserError::translated(move |l| t::address_banned_as(l, &name, &banned)).into()
        });
    }
    Ok(())
}

/// Inbound `POST /_federation/sister/verify`, the other half of
/// [`receive_handshake`]'s dial-back: `true` only if this instance itself
/// staged (or already confirmed) exactly `secret` for `peer_name`.
pub async fn verify_staged_secret(
    backend: &dyn Backend,
    cipher: &Cipher,
    peer_name: &str,
    secret: &str,
) -> Result<bool> {
    let Some(peer) = access::get_peer(backend, cipher, peer_name).await? else {
        return Ok(false);
    };
    if peer.banned || peer.auto_linked || !(peer.sister_requested || peer.sister_confirmed) {
        return Ok(false);
    }
    let stored = access::get_peer_credential(backend, cipher, &instance_uid(), &peer).await?;
    // The secret first: anyone can call this, and looking for a ban may read every peer.
    Ok(stored.is_some_and(|c| secrets_match(&c.secret, secret))
        && access::ban_at(backend, cipher, &peer.web_base_url).await?.is_none())
}

fn secrets_match(stored: &str, offered: &str) -> bool {
    bool::from(stored.as_bytes().ct_eq(offered.as_bytes()))
}

/// Inbound `POST /_federation/sister/handshake`: `true` only if this side
/// *also* already has `sister_requested` set for `announcer_name` — a
/// one-sided request is stored (via [`request`]) but never confirms
/// anything by itself.
///
/// `announcer_name` is a self-chosen claim in the request body, so before
/// confirming anything this dials back the URL *this* instance registered
/// for `announcer_name` and asks it to vouch for `secret` under `own_name`
/// (this instance's own name as the peer knows it). Only the instance
/// that really staged that secret can say yes, so a stranger can neither
/// confirm a pending request nor plant a secret of its choosing. Once
/// confirmed, a later handshake may only replay that exact secret (idempotent
/// retry of a lost response), never overwrite it.
///
/// # Errors
///
/// An invalid name or secret, a storage failure, or a dial-back that
/// couldn't reach the peer at all.
pub async fn receive_handshake(
    backend: &dyn Backend,
    cipher: &Cipher,
    own_name: &str,
    announcer_name: &str,
    secret: &str,
    transport: PeerTransport,
) -> Result<bool> {
    access::validate_peer_name(announcer_name).map_err(UserError::from_check)?;
    access::validate_peer_credential(secret, "").map_err(UserError::from_check)?;
    let Some(peer) = access::get_peer(backend, cipher, announcer_name).await? else {
        return Ok(false);
    };
    if peer.banned || peer.auto_linked {
        return Ok(false);
    }
    // Checked before the `sister_requested` gate below, deliberately:
    // confirming clears `sister_requested` (a few lines down), so once a
    // handshake is confirmed this is the *only* branch a later call can
    // ever reach — putting it after that gate would make the idempotent-
    // retry path this comment documents permanently unreachable.
    if peer.sister_confirmed {
        let current = access::get_peer_credential(backend, cipher, &instance_uid(), &peer).await?;
        return Ok(current.is_some_and(|c| secrets_match(&c.secret, secret))
            && access::ban_at(backend, cipher, &peer.web_base_url).await?.is_none());
    }
    if !peer.sister_requested || access::ban_at(backend, cipher, &peer.web_base_url).await?.is_some() {
        return Ok(false);
    }
    if !crate::instance_client::verify_sister_secret(&peer.web_base_url, own_name, secret, transport).await? {
        return Ok(false);
    }
    // Re-read after the round trip so the CAS below can't clobber an admin
    // action (unlink, ban, a fresh request) that landed in the meantime.
    let (peer, etag) = Peer::get(backend, cipher, announcer_name).await?;
    let Some(mut peer) = peer.filter(|p| p.sister_requested && !p.sister_confirmed && !p.auto_linked && !p.banned)
    else {
        return Ok(false);
    };
    if access::ban_at(backend, cipher, &peer.web_base_url).await?.is_some() {
        return Ok(false);
    }
    // Secret first: a peer marked confirmed while still holding this side's
    // own staged secret would fail every sister call until re-handshaken.
    store_shared_secret(backend, cipher, &peer, secret).await?;
    peer.sister_secret_hash = access::hash_token(secret);
    peer.sister_confirmed = true;
    peer.sister_requested = false;
    access::update_peer(backend, cipher, &peer, etag.as_deref()).await?;
    Ok(true)
}

/// Called by the initiator once the handshake round-trip comes back `ok`
/// — confirms locally and stores the same secret both sides now share.
pub async fn confirm_after_handshake(backend: &dyn Backend, cipher: &Cipher, name: &str, secret: &str) -> Result<()> {
    let (peer, etag) = Peer::get(backend, cipher, name).await?;
    let Some(mut peer) = peer else {
        return Err({
            let name = name.to_string();
            UserError::translated(move |l| no_such_peer(l, &name)).into()
        });
    };
    if peer.banned {
        return Err({
            let name = name.to_string();
            UserError::translated(move |l| t::banned_during_handshake(l, &name)).into()
        });
    }
    refuse_banned_address(backend, cipher, &peer).await?;
    peer.sister_secret_hash = access::hash_token(secret);
    peer.sister_confirmed = true;
    access::update_peer(backend, cipher, &peer, etag.as_deref()).await?;
    store_shared_secret(backend, cipher, &peer, secret).await
}

/// The secret this instance shares with `sister_name`, if any — what
/// authenticates every outbound sister call. `None` while `sister_name` is
/// banned, so a ban landing mid-round stops the calls that round had left.
pub async fn credential_for(backend: &dyn Backend, cipher: &Cipher, sister_name: &str) -> Result<Option<String>> {
    let Some(sister) = access::get_peer(backend, cipher, sister_name).await? else {
        return Ok(None);
    };
    if access::ban_on(backend, cipher, &sister).await?.is_some() {
        return Ok(None);
    }
    Ok(access::get_peer_credential(backend, cipher, &instance_uid(), &sister)
        .await?
        .map(|c| c.secret))
}

/// Finds which currently-`sister_confirmed`, not banned peer `secret` belongs
/// to. What authenticates an inbound `/_federation/sister/ban-event` or
/// `/_federation/sister/bans` call: the caller never states its own name, only
/// proves it holds the shared secret. Anyone can send one, so an unknown
/// secret costs a single read; for a known one the peer is read each time, and
/// whether its instance is banned, so a ban or an unlink counts from the next
/// call on.
pub async fn sister_by_secret(backend: &dyn Backend, cipher: &Cipher, secret: &str) -> Result<Option<Peer>> {
    let Some(name) = sister_index::sister_name_by_secret(backend, cipher, secret).await? else {
        return Ok(None);
    };
    let Some(peer) = access::get_peer(backend, cipher, &name).await? else {
        return Ok(None);
    };
    // The secret first, as in [`verify_staged_secret`].
    let proven = if peer.sister_secret_hash.is_empty() {
        let stored = access::get_peer_credential(backend, cipher, &instance_uid(), &peer).await?;
        stored.is_some_and(|c| secrets_match(&c.secret, secret))
    } else {
        secrets_match(&peer.sister_secret_hash, &access::hash_token(secret))
    };
    Ok((proven && is_active_sister(backend, cipher, &peer).await?).then_some(peer))
}

/// Stores the secret both sides now share for `peer`, findable by
/// [`sister_by_secret`].
async fn store_shared_secret(backend: &dyn Backend, cipher: &Cipher, peer: &Peer, secret: &str) -> Result<()> {
    access::set_peer_credential(backend, cipher, &instance_uid(), peer, secret, "sister handshake").await?;
    sister_index::index_sister_secret(backend, cipher, secret, &peer.name).await
}

/// New bans one sister may have standing here at once — stubs and linked
/// peers alike. Bounds what a compromised sister can store and cut off; past
/// it the sister's further bans are refused until some are lifted.
pub const MAX_BANS_PER_SISTER: usize = 500;

/// New bans one reconciliation round takes from a sister; the rest wait for
/// the next round, so a sudden mass ban arrives slowly enough to be noticed.
pub const MAX_NEW_BANS_PER_ROUND: usize = 50;

/// What became of an event: nothing left to do, a ban stored, a ban ignored
/// for a peer unbanned here, or a new ban past the sister's [`BanBudget`].
enum Applied {
    Done,
    BanStored,
    Overridden,
    OverBudget,
}

/// How many new bans the current call may still take from one sister, with
/// that sister's standing bans counted only once one is needed: most events
/// refresh a ban already here.
struct BanBudget {
    standing: Option<usize>,
    new_left: usize,
}

impl BanBudget {
    fn new(new_left: usize) -> Self {
        Self {
            standing: None,
            new_left,
        }
    }

    async fn take(&mut self, backend: &dyn Backend, sister_name: &str) -> Result<bool> {
        if self.new_left == 0 {
            return Ok(false);
        }
        let standing = match self.standing {
            Some(n) => n,
            None => sister_index::count_sister_bans(backend, sister_name).await?,
        };
        if standing >= MAX_BANS_PER_SISTER {
            self.standing = Some(standing);
            return Ok(false);
        }
        self.standing = Some(standing + 1);
        self.new_left -= 1;
        Ok(true)
    }
}

/// Applies one ban/unban event attributed to `sister_name` — a ban for a
/// name not known locally lands as a minimal, `BrowseOnly` stub `Peer`
/// (section 7: "estar baneado ya no implica haber sido linkeado antes").
/// Provenance (`banned_by`/`ban_reason`) always reflects the *original*
/// actor, never `sister_name` itself; [`entities::Peer::synced_from_sister`]
/// is the only field that records where this instance learned about it.
/// Both are another instance's text, shown publicly: control characters
/// become spaces and they are cut to [`MAX_BAN_REASON_CHARS`] and
/// [`MAX_BANNED_BY_CHARS`]; a `banned_at` that isn't a timestamp becomes now.
///
/// A ban never lands on a peer that is, or is being made, a sister here (that
/// relationship is both admins' decision), nor on one whose sister ban an
/// admin here lifted ([`Peer::sister_ban_overridden`]). One of a peer this
/// instance banned itself changes nothing but that mark, so that lifting the
/// ban here is enough. A new ban counts against [`MAX_BANS_PER_SISTER`].
///
/// An unban only lifts a ban that this same sister put here: a ban this
/// instance issued itself, or learned from another sister, is not
/// `sister_name`'s to clear. Like a local [`crate::domain::peer::unban`],
/// it drops `access_level` to `BrowseOnly` instead of restoring it, on every
/// link the ban covered. A stub goes with its ban.
///
/// The ban of a linked peer applies by name, whatever URLs the event has, and
/// from there to the other links of that instance. A stub keeps those that pass
/// today's rules, and through its web URL the ban also covers that instance
/// under any other name ([`access::instance_bans`]).
///
/// # Errors
///
/// `event.peer_name` comes from another instance and ends up as an S3 key
/// segment and a filesystem path (core's `_remote/<peer>`), so an invalid one
/// is refused before anything is stored; a name not known here, which would
/// become a stub, is held to [`access::validate_new_peer_name`]. A ban of a
/// sister, or one past [`MAX_BANS_PER_SISTER`], is refused too.
pub async fn apply_ban_event(
    backend: &dyn Backend,
    cipher: &Cipher,
    sister_name: &str,
    event: &BanEventWire,
) -> Result<()> {
    match apply_one(backend, cipher, sister_name, event, &mut BanBudget::new(1)).await? {
        Applied::Done | Applied::BanStored => Ok(()),
        Applied::Overridden => {
            tracing::info!(target: "gitquarry_federation::sister", sister = %sister_name, peer = %event.peer_name, "sister ban ignored: an admin here lifted it");
            Ok(())
        }
        Applied::OverBudget => Err(UserError::new(format!(
            "'{sister_name}' already has {MAX_BANS_PER_SISTER} bans standing here"
        ))
        .into()),
    }
}

async fn apply_one(
    backend: &dyn Backend,
    cipher: &Cipher,
    sister_name: &str,
    event: &BanEventWire,
    budget: &mut BanBudget,
) -> Result<Applied> {
    access::validate_peer_name(&event.peer_name).map_err(UserError::from_check)?;
    let (existing, etag) = Peer::get(backend, cipher, &event.peer_name).await?;
    let peer = match (event.action, existing) {
        // Already banned here on someone else's word: re-attributing it would
        // stop a later local unban from reaching the sisters
        // (`domain::peer::unban` propagates only this instance's own bans) and
        // drop it from `total_bans_issued`.
        (BanAction::Ban, Some(mut peer)) if peer.banned && peer.synced_from_sister.as_deref() != Some(sister_name) => {
            // The sister wants it banned as well. Left unrecorded, it would ban
            // the peer again as soon as the admin here lifts their own ban.
            if peer.synced_from_sister.is_none() && !peer.sister_ban_overridden && !echoes(event, &peer) {
                peer.sister_ban_overridden = true;
                // A lost race is caught by the next tick, as below.
                let _ = peer.put(backend, cipher, etag.as_deref()).await?;
            }
            return Ok(Applied::Done);
        }
        (BanAction::Ban, Some(peer)) if peer.sister_confirmed || peer.sister_requested => {
            return Err(UserError::new(format!(
                "'{}' is a sister here; a sister's ban can't cut it off",
                peer.name
            ))
            .into());
        }
        (BanAction::Ban, Some(peer)) if peer.sister_ban_overridden => return Ok(Applied::Overridden),
        (BanAction::Ban, existing) => {
            if existing.is_none() {
                access::validate_new_peer_name(&event.peer_name).map_err(UserError::from_check)?;
            }
            let refresh = existing.as_ref().is_some_and(|p| p.banned);
            let reason = event.reason.as_deref().map(|r| clamp_ban_text(r, MAX_BAN_REASON_CHARS));
            let banned_by = clamp_ban_text(&event.banned_by, MAX_BANNED_BY_CHARS);
            let banned_at = event
                .banned_at
                .as_deref()
                .filter(|at| is_stamp(at))
                .or_else(|| {
                    existing
                        .as_ref()
                        .filter(|_| refresh)
                        .and_then(|p| p.banned_at.as_deref())
                })
                .map_or_else(|| format_unix_secs(unix_secs()), str::to_string);
            // Without a usable one, what the sister said before still holds:
            // it may have gone back to a version that doesn't send it.
            let banned_web_url = event
                .web_base_url
                .as_deref()
                .filter(|_| existing.as_ref().is_none_or(Peer::is_stub))
                .filter(|url| validate_web_base_url(url, PeerTransport::AllowInsecure).is_ok())
                .or_else(|| existing.as_ref().map(|p| p.banned_web_url.as_str()))
                .unwrap_or_default()
                .to_string();
            if let Some(p) = existing.as_ref().filter(|_| refresh)
                && p.ban_reason == reason
                && p.banned_web_url == banned_web_url
                && p.banned_by == banned_by
                && p.banned_at.as_deref() == Some(banned_at.as_str())
            {
                return Ok(Applied::Done);
            }
            if !refresh {
                if !budget.take(backend, sister_name).await? {
                    return Ok(Applied::OverBudget);
                }
                sister_index::add_sister_ban(backend, cipher, sister_name, &event.peer_name).await?;
            }
            let mut peer = existing.unwrap_or_else(|| Peer {
                name: event.peer_name.clone(),
                git_base_url: stub_git_base_url(sister_name, event),
                access_level: PeerAccessLevel::BrowseOnly,
                link_id: Uid::new().to_string(),
                ..Default::default()
            });
            peer.banned = true;
            peer.ban_reason = reason;
            peer.banned_at = Some(banned_at);
            peer.banned_by = banned_by;
            peer.banned_web_url = banned_web_url;
            peer.synced_from_sister = Some(sister_name.to_string());
            peer
        }
        (BanAction::Unban, Some(peer)) => {
            if peer.is_banned_by_sister(sister_name) {
                // A lost race is caught by the next tick, as below.
                let peers = access::list_all_peers(backend, cipher).await?;
                let _ = end::lift(backend, cipher, peer, etag.as_deref(), &peers, &mut Ending::default()).await?;
            }
            return Ok(Applied::Done);
        }
        (BanAction::Unban, None) => return Ok(Applied::Done),
    };
    // Best-effort CAS: a lost race here just means the next reconciliation
    // tick catches it too, same tolerance every other periodic sync in
    // this codebase already has.
    let _ = access::put_peer(backend, cipher, &peer, etag.as_deref()).await?;
    Ok(Applied::BanStored)
}

/// Whether `event` is only this instance's own ban of `peer` coming back, with
/// the text as a sister stores it: versions that list every ban, not only the
/// ones they issued, do that.
fn echoes(event: &BanEventWire, peer: &Peer) -> bool {
    let reason = peer.ban_reason.as_deref().unwrap_or_default();
    event.banned_at == peer.banned_at
        && event.banned_by == clamp_ban_text(&peer.banned_by, MAX_BANNED_BY_CHARS)
        && event.reason.as_deref().unwrap_or_default() == clamp_ban_text(reason, MAX_BAN_REASON_CHARS)
}

/// Applies an event `sister` pushed, as [`apply_ban_event`] does, and takes a
/// ban back if the relationship ended while it was being stored.
///
/// # Errors
///
/// As [`apply_ban_event`], or a bucket error checking on `sister`.
pub async fn receive_ban_event(
    backend: &dyn Backend,
    cipher: &Cipher,
    sister: &Peer,
    event: &BanEventWire,
) -> Result<()> {
    apply_ban_event(backend, cipher, &sister.name, event).await?;
    still_applies(backend, cipher, sister, &event.peer_name).await?;
    Ok(())
}

/// Checked after storing a ban of `peer_name`, not before: whoever ends a
/// relationship marks it over ([`deactivate`]) and then lifts its bans, so a
/// ban stored too late to be lifted there finds the mark here, and goes. A
/// `sister` that is only banned keeps its bans, but nothing more of it is to
/// be applied: `false` in both cases. Runs once per ban stored, so it doesn't
/// read every peer for a ban on another link of `sister`: the next round, or
/// its next call, finds that one.
async fn still_applies(backend: &dyn Backend, cipher: &Cipher, sister: &Peer, peer_name: &str) -> Result<bool> {
    let now = access::get_peer(backend, cipher, &sister.name).await?;
    let Some(now) = now.filter(|now| now.sister_confirmed && now.link_id == sister.link_id) else {
        let peers = access::list_all_peers(backend, cipher).await?;
        end::lift_ban_of(backend, cipher, &sister.name, peer_name, &peers, &mut Ending::default()).await?;
        return Ok(false);
    };
    Ok(!now.banned)
}

/// `format_unix_secs`'s shape, `YYYY-MM-DDTHH:MM:SSZ`.
fn is_stamp(at: &str) -> bool {
    let bytes = at.as_bytes();
    bytes.len() == 20
        && bytes.iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b'-',
            10 => *c == b'T',
            13 | 16 => *c == b':',
            19 => *c == b'Z',
            _ => c.is_ascii_digit(),
        })
}

/// The git URL a ban stub keeps: shown, never dialed, so it only has to be one
/// this instance would show. One that fails today's rules (older, laxer ones
/// were in force where it was issued) is left out and the ban still lands.
fn stub_git_base_url(sister_name: &str, event: &BanEventWire) -> String {
    match validate_git_base_url(&event.git_base_url, PeerTransport::AllowInsecure) {
        Ok(()) => event.git_base_url.clone(),
        Err(e) => {
            tracing::warn!(
                target: "gitquarry_federation::sister",
                sister = %sister_name,
                peer = %event.peer_name,
                error = %without_contents(&e),
                "sister ban applied without its git URL"
            );
            String::new()
        }
    }
}

/// The [`BanEventWire::web_base_url`] of this instance's own ban of `peer`,
/// which may be a stub it took over from a sister.
pub(crate) fn sent_web_url(peer: &Peer) -> Option<String> {
    Some(shown_url(peer.known_web_url())).filter(|url| !url.is_empty())
}

/// Pushes one local ban/unban to every currently-confirmed, not banned sister —
/// called right after `domain::peer::ban`/`unban` succeeds. Best-effort
/// per sister: one unreachable sister must never block the others or the
/// action that triggered this. All at once, so that whoever banned the peer,
/// and a drain waiting for that request, wait one call's timeout at most
/// however many sisters don't answer.
pub async fn push_ban_event(backend: &dyn Backend, cipher: &Cipher, event: &BanEventWire, transport: PeerTransport) {
    let sisters = match access::list_open_peers(backend, cipher).await {
        Ok(peers) => peers.into_iter().filter(|p| p.sister_confirmed).collect::<Vec<_>>(),
        Err(e) => {
            tracing::warn!(
                target: "gitquarry_federation::sister",
                error = %without_contents(&e),
                "sister ban-event push skipped: couldn't list peers"
            );
            return;
        }
    };
    join_all(sisters.iter().map(|sister| async move {
        match push_to(backend, cipher, sister, event, transport).await {
            Ok(()) => tracing::info!(
                target: "gitquarry_federation::sister",
                sister = %sister.name,
                peer = %event.peer_name,
                action = ?event.action,
                "sister ban event sent"
            ),
            Err(e) => tracing::warn!(
                target: "gitquarry_federation::sister",
                sister = %sister.name,
                peer = %event.peer_name,
                action = ?event.action,
                error = %without_contents(&e),
                "sister ban event not delivered; the sister learns of it at its next reconciliation"
            ),
        }
    }))
    .await;
}

async fn push_to(
    backend: &dyn Backend,
    cipher: &Cipher,
    sister: &Peer,
    event: &BanEventWire,
    transport: PeerTransport,
) -> Result<()> {
    let Some(secret) = credential_for(backend, cipher, &sister.name).await? else {
        bail!("no secret stored for it, or it was banned a moment ago");
    };
    crate::instance_client::send_sister_ban_event(&sister.web_base_url, &secret, event, transport).await
}

/// A peer name another instance sent, fit for one log line whether or not it
/// is a valid one.
pub(crate) fn loggable_name(name: &str) -> String {
    clamp_ban_text(name, MAX_LOGGED_NAME_CHARS)
}

/// One full reconciliation round against `sister` (section 7 step 2):
/// pulls its complete current ban list and merges bans in, then mirrors
/// any local ban attributed to `sister` that it no longer lists (i.e. it
/// unbanned since the last sync) back to unbanned. Doesn't push local-
/// origin bans outward — [`push_ban_event`] already does that at the
/// moment of the action; this only needs to catch what a lost push missed
/// on the *pull* side, converging both directions over enough ticks.
///
/// The list is dropped if `sister` was banned, unlinked or linked anew while
/// it was on its way, and what is left of it if that happens later.
pub async fn reconcile_with_sister(
    backend: &dyn Backend,
    cipher: &Cipher,
    sister: &Peer,
    secret: &str,
    transport: PeerTransport,
) -> Result<()> {
    let remote_bans = crate::instance_client::fetch_sister_bans(&sister.web_base_url, secret, transport).await?;
    merge_sister_bans(backend, cipher, sister, &remote_bans).await
}

/// The half of [`reconcile_with_sister`] after the call to `sister`: only
/// storage work, in proportion to its list.
async fn merge_sister_bans(
    backend: &dyn Backend,
    cipher: &Cipher,
    sister: &Peer,
    remote_bans: &[SisterBanEntry],
) -> Result<()> {
    let now = access::get_peer(backend, cipher, &sister.name).await?;
    let Some(now) = now.filter(|now| now.link_id == sister.link_id) else {
        return Ok(());
    };
    if !is_active_sister(backend, cipher, &now).await? {
        return Ok(());
    }
    let remote_names: std::collections::HashSet<&str> = remote_bans.iter().map(|b| b.peer_name.as_str()).collect();

    let mut budget = BanBudget::new(MAX_NEW_BANS_PER_ROUND);
    let mut deferred = 0usize;
    for entry in remote_bans {
        let event = BanEventWire {
            peer_name: entry.peer_name.clone(),
            git_base_url: entry.git_base_url.clone(),
            web_base_url: entry.web_base_url.clone(),
            action: BanAction::Ban,
            reason: Some(entry.ban_reason.clone()),
            banned_by: entry.banned_by.clone(),
            banned_at: entry.banned_at.clone(),
        };
        // One entry the sister got wrong (an invalid name or URL) must not
        // hold back every other ban in the same list.
        match apply_one(backend, cipher, &sister.name, &event, &mut budget).await {
            // Not logged: the list repeats it every round.
            Ok(Applied::Done | Applied::Overridden) => {}
            Ok(Applied::BanStored) => {
                if !still_applies(backend, cipher, sister, &entry.peer_name).await? {
                    return Ok(());
                }
            }
            Ok(Applied::OverBudget) => deferred += 1,
            Err(e) => tracing::warn!(
                target: "gitquarry_federation::sister",
                sister = %sister.name,
                peer = %loggable_name(&entry.peer_name),
                error = %without_contents(&e),
                "skipped a sister ban entry"
            ),
        }
    }
    if deferred > 0 {
        tracing::warn!(
            target: "gitquarry_federation::sister",
            sister = %sister.name,
            deferred,
            per_round = MAX_NEW_BANS_PER_ROUND,
            standing_max = MAX_BANS_PER_SISTER,
            "sister ban list over the cap; the rest waits for a later round or for its bans to be lifted"
        );
    }

    let peers = access::list_all_peers(backend, cipher).await?;
    let no_longer_listed = peers
        .iter()
        .filter(|p| p.is_banned_by_sister(&sister.name) && !remote_names.contains(p.name.as_str()));
    for listed in no_longer_listed {
        let (now, etag) = Peer::get(backend, cipher, &listed.name).await?;
        if let Some(peer) = now.filter(|p| p.is_banned_by_sister(&sister.name)) {
            // A lost race is caught by the next tick.
            let _ = end::lift(backend, cipher, peer, etag.as_deref(), &peers, &mut Ending::default()).await?;
        }
    }
    Ok(())
}

/// Writes the lookups `sister`'s calls go through where they are missing, for
/// what a version without them stored: until this has run, a sister confirmed
/// by it is refused and its bans don't count against the cap.
async fn index_sister(backend: &dyn Backend, cipher: &Cipher, sister: &Peer, peers: &[Peer]) -> Result<()> {
    if let Some(secret) = credential_for(backend, cipher, &sister.name).await? {
        sister_index::index_sister_secret(backend, cipher, &secret, &sister.name).await?;
    }
    sister_index::align_sister_bans(backend, cipher, &sister.name, peers).await
}

/// Spawned once from `main.rs`, runs until the drain starts: every `interval_secs`,
/// lifts the bans of sisters that are gone, then reconciles against each currently `sister_confirmed`, not banned peer. One
/// unreachable/failed sister is logged and skipped, never aborts the tick
/// or blocks the others — same tolerance `gossip::run_periodic_tick`
/// already has for one dead seed peer.
///
/// The drain drops a call to a sister under way and calls no other: each may
/// take its whole timeout, and the next start reconciles again. A list
/// already received is still merged.
pub async fn run_periodic_reconcile_tick(
    shutdown: gitquarry_wire::shutdown::ModuleShutdown,
    state: std::sync::Arc<FederationState>,
    interval_secs: u64,
) {
    let (backend, cipher, transport) = (state.backend.as_ref(), state.cipher.as_ref(), state.peer_transport);
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(interval_secs.max(1)));
    while shutdown.next_tick(&mut interval).await {
        let peers = match access::list_all_peers(backend, cipher).await {
            Ok(peers) => peers,
            Err(e) => {
                tracing::warn!(target: "gitquarry_federation::sister", error = %without_contents(&e), "sister reconcile tick couldn't list peers");
                continue;
            }
        };
        access::align_instance_bans(backend, cipher, &peers).await;
        if let Err(e) = end::lift_orphaned_bans(backend, cipher, &peers).await {
            tracing::warn!(target: "gitquarry_federation::sister", error = %without_contents(&e), "couldn't lift the bans of sisters that are gone");
        }
        let open = access::open_in(&peers);
        // Before any of them is called, as a slow one would hold up the rest.
        for sister in peers.iter().filter(|p| p.sister_confirmed && open(p)) {
            if let Err(e) = index_sister(backend, cipher, sister, &peers).await {
                tracing::warn!(target: "gitquarry_federation::sister", sister = %sister.name, error = %without_contents(&e), "couldn't update a sister's lookups; its calls may be refused");
            }
        }
        for sister in peers.into_iter().filter(|p| p.sister_confirmed && open(p)) {
            let secret = match credential_for(backend, cipher, &sister.name).await {
                Ok(Some(secret)) => secret,
                _ => continue,
            };
            let fetched = tokio::select! {
                biased;
                () = shutdown.draining() => return,
                fetched = crate::instance_client::fetch_sister_bans(&sister.web_base_url, &secret, transport) => fetched,
            };
            let reconciled = match fetched {
                Ok(remote_bans) => merge_sister_bans(backend, cipher, &sister, &remote_bans).await,
                Err(e) => Err(e),
            };
            if let Err(e) = reconciled {
                tracing::warn!(
                    target: "gitquarry_federation::sister",
                    sister = %sister.name,
                    error = %without_contents(&e),
                    "sister reconciliation failed"
                );
            }
            // Also after a failure, which may have come with some bans stored.
            state.forget_peers().await;
        }
    }
}

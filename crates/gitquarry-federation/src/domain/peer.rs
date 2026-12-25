//! Every mutation of a [`crate::entities::Peer`] goes through here —
//! transport-agnostic, `anyhow::Result`, no CSRF/session/audit concerns
//! (those stay in whichever web handler calls this).

use crate::access::{self, sister_index};
use crate::entities::{Peer, PeerAccessLevel};
use crate::instance_client::{PeerCallError, check_git_base_url, verify_instance};
use crate::sister::{self, BanAction, BanEventWire, Ending};
use crate::user_error::UserError;
use crate::validate::{
    PeerTransport, require_same_host, validate_ban_reason, validate_git_base_url, validate_web_base_url,
};
use anyhow::{Context, Result};
use futures::future::join_all;
use gitquarry_i18n::web::federation_peers as t;
use gitquarry_i18n::web::federation_tokens::no_such_peer;
use gitquarry_wire::Uid;
use gitquarry_wire::address::shown_url;
use gitquarry_wire::time::{format_unix_secs, unix_secs};
use s3db::{Backend, Cas, Cipher};

/// Create-only: `Ok(None)` if a peer with this `name` already exists.
/// Validated before any write, including a live round-trip against
/// `<web_base_url>/_api/instance`, so a dead or non-gitquarry URL fails
/// here with a clear error instead of sitting silently in storage.
/// `access_level` is the caller's call: `web::peers`'s manual add passes
/// `Full`, `gossip::run_auto_link_tick` passes `BrowseOnly` — see
/// `entities::Peer::access_level`'s own doc comment on why they differ.
/// `auto_linked` records *how* this add happened, independent of
/// `access_level` (a moderator can raise/lower the latter afterward) —
/// `web::peers`'s manual add passes `false`, `gossip::run_auto_link_tick`
/// passes `true` (see `entities::Peer::auto_linked`'s own doc comment).
///
/// `Err` (not the ordinary `Ok(None)` "already exists" case) if `name`
/// belongs to a currently-*banned* peer — section 6: re-adding over a ban
/// needs an explicit [`unban`] first, never an instant silent re-add, so
/// the caller gets a specific, actionable message instead of a generic
/// conflict. A stub left by a lifted ban ([`Peer::is_stub`]) is no such peer
/// and is replaced; an admin's link follows the sisters again, while gossip's
/// keeps [`Peer::sister_ban_overridden`], which wasn't its decision to drop.
///
/// `Err` too if the instance at `web_base_url` is banned, or already linked,
/// under another name: a ban is of the instance, and one linked twice would
/// have two access levels and two bans to keep.
///
/// `transport` decides whether `http://` URLs, and internal addresses for
/// the git URL, are accepted; a gossip auto-link and a manual add are held
/// to the same rule. An auto-link's git URL must also be on its web URL's
/// host: an admin may link a peer whose git service lives elsewhere, gossip
/// can't vouch for that.
#[allow(clippy::too_many_arguments)]
pub async fn add(
    backend: &dyn Backend,
    cipher: &Cipher,
    name: &str,
    web_base_url: &str,
    git_base_url: &str,
    access_level: PeerAccessLevel,
    auto_linked: bool,
    transport: PeerTransport,
) -> Result<Option<Cas>> {
    let checked = check_new(
        backend,
        cipher,
        name,
        web_base_url,
        git_base_url,
        access_level,
        auto_linked,
        transport,
    )
    .await?;
    checked.store(backend, cipher).await
}

/// A peer [`check_new`] let through, ready to be written.
pub(crate) struct CheckedPeer {
    peer: Peer,
    /// The stub it takes the place of, and its etag.
    replaces: Option<(Peer, String)>,
}

impl CheckedPeer {
    /// The write of [`add`]. `Ok(None)` when the name was stored, or its stub
    /// changed, since the check.
    ///
    /// Nothing is held between the check and the write, so the instance may
    /// have been linked or banned under another name in between. Hence it is
    /// looked for again after the write, when whoever writes later has to see
    /// this one, and the link taken back if it is there. Of two links made at
    /// once both may go, but both never stay.
    ///
    /// # Errors
    ///
    /// A bucket error, or what [`add`] refuses, noticed only now.
    pub(crate) async fn store(self, backend: &dyn Backend, cipher: &Cipher) -> Result<Option<Cas>> {
        let expected = self.replaces.as_ref().map(|(_, etag)| etag.as_str());
        if access::put_peer(backend, cipher, &self.peer, expected).await? == Cas::Conflict {
            return Ok(None);
        }
        if let Err(refusal) = refuse_known_instance(backend, cipher, &self.peer.name, &self.peer.web_base_url).await {
            self.take_back(backend, cipher).await?;
            return Err(refusal);
        }
        Ok(Some(Cas::Ok))
    }

    /// Leaves the name as it was before [`Self::store`] wrote it, unless it was
    /// banned or linked anew since.
    async fn take_back(&self, backend: &dyn Backend, cipher: &Cipher) -> Result<()> {
        const MAX_ATTEMPTS: usize = 5;
        for _ in 0..MAX_ATTEMPTS {
            let (Some(now), Some(etag)) = Peer::get(backend, cipher, &self.peer.name).await? else {
                return Ok(());
            };
            if now.banned || now.link_id != self.peer.link_id {
                return Ok(());
            }
            access::before_losing_protection(backend, cipher, &now).await?;
            let undone = match &self.replaces {
                Some((stub, _)) => access::put_peer(backend, cipher, stub, Some(&etag)).await?,
                None => access::delete_peer_object(backend, &self.peer.name, &etag).await?,
            };
            if undone == Cas::Ok {
                return Ok(());
            }
        }
        Err(access::changed_meanwhile(&self.peer.name).into())
    }
}

/// Everything [`add`] refuses a peer for, the dials included. Writes nothing,
/// so unlike [`CheckedPeer::store`] it may be dropped at any point.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn check_new(
    backend: &dyn Backend,
    cipher: &Cipher,
    name: &str,
    web_base_url: &str,
    git_base_url: &str,
    access_level: PeerAccessLevel,
    auto_linked: bool,
    transport: PeerTransport,
) -> Result<CheckedPeer> {
    access::validate_new_peer_name(name).map_err(UserError::from_check)?;
    validate_web_base_url(web_base_url, transport).map_err(UserError::from_check)?;
    validate_git_base_url(git_base_url, transport).map_err(UserError::from_check)?;
    let (existing, etag) = Peer::get(backend, cipher, name).await?;
    if let Some(existing) = &existing
        && existing.banned
    {
        let (name, reason) = (name.to_string(), existing.ban_reason.clone());
        return Err(UserError::translated(move |l| {
            let reason = reason.clone().unwrap_or_else(|| t::no_reason_recorded(l));
            t::previously_banned(l, &name, &reason)
        })
        .into());
    }
    refuse_known_instance(backend, cipher, name, web_base_url).await?;
    if auto_linked {
        require_same_host(web_base_url, git_base_url).map_err(UserError::from_check)?;
    }
    check_git_base_url(git_base_url, transport).await.map_err(unverified)?;
    verify_instance(web_base_url, transport).await.map_err(unverified)?;
    // Again, since the dials take seconds in which it may have been banned or linked.
    refuse_known_instance(backend, cipher, name, web_base_url).await?;
    let replaces = existing.filter(Peer::is_stub).zip(etag);
    let peer = Peer {
        name: name.to_string(),
        web_base_url: web_base_url.to_string(),
        git_base_url: git_base_url.to_string(),
        linked_at: format_unix_secs(unix_secs()),
        access_level,
        auto_linked,
        link_id: Uid::new().to_string(),
        sister_ban_overridden: auto_linked && replaces.as_ref().is_some_and(|(stub, _)| stub.sister_ban_overridden),
        ..Default::default()
    };
    Ok(CheckedPeer { peer, replaces })
}

/// Marks why a dial failed as showable, in the viewer's language. Anything
/// but a [`PeerCallError`] is this server's own failure, left for the log.
fn unverified(error: anyhow::Error) -> anyhow::Error {
    if error.is::<UserError>() {
        return error;
    }
    let Some(why) = error.downcast_ref::<PeerCallError>().cloned() else {
        return error;
    };
    error.context(UserError::translated(move |l| {
        t::instance_check_failed(l, &why.in_locale(l))
    }))
}

/// Refuses the instance at `web_base_url` if it is stored under a name other
/// than `name`, saying what to do about that one first.
async fn refuse_known_instance(backend: &dyn Backend, cipher: &Cipher, name: &str, web_base_url: &str) -> Result<()> {
    let known = access::peers_at(backend, cipher, web_base_url).await?;
    let ban = access::instance_bans(&known)
        .map(|(_, ban)| ban)
        .find(|p| p.name != name);
    let url = web_base_url.to_string();
    let refusal = if let Some(banned) = ban {
        let (name, reason) = (banned.name.clone(), banned.ban_reason.clone());
        UserError::translated(move |l| {
            let reason = reason.clone().unwrap_or_else(|| t::no_reason_recorded(l));
            t::instance_banned_as(l, &url, &name, &reason)
        })
    } else if let Some(linked) = known.iter().find(|p| p.name != name && !p.is_stub()) {
        let name = linked.name.clone();
        UserError::translated(move |l| t::instance_linked_as(l, &url, &name))
    } else {
        return Ok(());
    };
    Err(refusal.into())
}

/// Moderator/admin action: raises or lowers an existing linked peer's
/// [`PeerAccessLevel`] — the manual override `entities::Peer::access_level`'s
/// own doc comment describes ("a moderator can raise it afterward").
/// `Ok(false)`, with nothing changed, if `name` isn't currently linked — same
/// tolerance [`delete`] already has for an unknown name.
pub async fn set_access_level(
    backend: &dyn Backend,
    cipher: &Cipher,
    name: &str,
    access_level: PeerAccessLevel,
) -> Result<bool> {
    let (peer, etag) = Peer::get(backend, cipher, name).await?;
    let Some(mut peer) = peer else {
        return Ok(false);
    };
    peer.access_level = access_level;
    access::update_peer(backend, cipher, &peer, etag.as_deref()).await?;
    Ok(true)
}

/// Moderator/admin action: `max` public requests per window for callers
/// attributed to `name` (`entities::Peer::rate_limit_override`), or the
/// instance's own ceiling again with `None`. `Ok(false)` if `name` isn't
/// linked, like [`set_access_level`].
pub async fn set_rate_limit_override(
    backend: &dyn Backend,
    cipher: &Cipher,
    name: &str,
    max: Option<u32>,
) -> Result<bool> {
    let (peer, etag) = Peer::get(backend, cipher, name).await?;
    let Some(mut peer) = peer else {
        return Ok(false);
    };
    peer.rate_limit_override = max;
    access::update_peer(backend, cipher, &peer, etag.as_deref()).await?;
    Ok(true)
}

/// Unlinks `name` after purging every credential held for it: each user's
/// and the sister handshake secret. The bans it brought as a sister are lifted
/// ([`sister::lift_bans_from`]): it could no longer lift them, and unlinking a
/// hostile sister is also how to be rid of what it banned. `Ok(false)` for a name that isn't linked,
/// a no-op apart from that purge. Never touches core's own `_remote/<peer>/*`
/// mirrors (federation layer 2); those stay on disk as a disposable cache
/// until core's own mirror GC reclaims them.
///
/// # Errors
///
/// A banned peer: deleting its record would erase the ban, and the peer
/// could be linked again as if never banned. Unban it first.
///
/// A peer that changed at the same time, with the purge above done and the
/// peer still linked.
///
/// A credential that couldn't be purged or a ban that couldn't be lifted, with the peer still linked so the
/// unlink can be retried. Even then a later link under the same name never
/// receives it: credentials are bound to [`Peer::link_id`].
///
/// Whatever was done before the failure stays done, and the error carries it as
/// a [`PartlyUnlinked`], for the audit trail. That is also the answer, instead
/// of `Ok(false)`, for a name that isn't linked but had something to clean up.
pub async fn delete(backend: &dyn Backend, cipher: &Cipher, name: &str) -> Result<bool> {
    access::validate_peer_name(name).map_err(UserError::from_check)?;
    if let Some(peer) = access::get_peer(backend, cipher, name).await? {
        refuse_banned(&peer)?;
    }
    let mut done = PartlyUnlinked::default();
    let error = match unlink(backend, cipher, name, &mut done).await {
        Ok(true) => return Ok(true),
        Ok(false) if done.is_nothing() => return Ok(false),
        Ok(false) => {
            let name = name.to_string();
            UserError::translated(move |l| no_such_peer(l, &name)).into()
        }
        Err(e) if done.is_nothing() => return Err(e),
        Err(e) => e,
    };
    done.reason = error.downcast_ref::<UserError>().map(UserError::to_string);
    Err(error.context(done))
}

/// The steps of [`delete`], each noted in `done` once it is.
async fn unlink(backend: &dyn Backend, cipher: &Cipher, name: &str, done: &mut PartlyUnlinked) -> Result<bool> {
    // First, so the sister can't bring back a ban lifted next.
    sister::deactivate(backend, cipher, name, &mut done.ending).await?;
    access::purge_peer_credentials(backend, cipher, name, &mut done.credentials).await?;
    sister::lift_bans_from(backend, cipher, name, &mut done.ending).await?;
    // Again, on the very record the delete below is conditional on: it may
    // have been banned since.
    let (Some(peer), Some(etag)) = Peer::get(backend, cipher, name).await? else {
        return Ok(false);
    };
    refuse_banned(&peer)?;
    access::before_losing_protection(backend, cipher, &peer).await?;
    let deleted = access::delete_peer_object(backend, name, &etag)
        .await
        .with_context(|| {
            let name = name.to_string();
            UserError::translated(move |l| t::still_linked(l, &name))
        })?;
    if deleted == Cas::Conflict {
        return Err(access::changed_meanwhile(name).into());
    }
    Ok(true)
}

/// A [`delete`] that failed after changing something.
#[derive(Debug, Default)]
pub struct PartlyUnlinked {
    ending: Ending,
    /// How many stored credentials were deleted.
    credentials: usize,
    /// Why it failed, if that may be shown. The rest is in the log.
    reason: Option<String>,
}

impl PartlyUnlinked {
    /// The [`PartlyUnlinked`] `error` carries, if anything was changed.
    pub fn of(error: &anyhow::Error) -> Option<&Self> {
        error.downcast_ref()
    }

    fn is_nothing(&self) -> bool {
        let Ending { over, lifted, reset } = &self.ending;
        !over && lifted.is_empty() && reset.is_empty() && self.credentials == 0
    }

    /// The detail of the unlink's audit entry. Holds nothing the user who
    /// unlinked may not see. The names come last and after their count, because
    /// a sister may have brought more bans than an entry has room for.
    pub fn audit_note(&self) -> String {
        let mut note = format!(
            "incomplete: not unlinked: {}",
            self.reason.as_deref().unwrap_or("the bucket failed, see the log")
        );
        if self.ending.over {
            note.push_str("; sister relationship ended");
        }
        if self.credentials > 0 {
            note.push_str(&format!("; credentials deleted: {}", self.credentials));
        }
        for (what, names) in [
            ("links reset to browse_only", &self.ending.reset),
            ("bans lifted", &self.ending.lifted),
        ] {
            if !names.is_empty() {
                note.push_str(&format!("; {what}: {} ({})", names.len(), quoted(names)));
            }
        }
        note
    }
}

impl std::fmt::Display for PartlyUnlinked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the unlink stopped partway")
    }
}

impl std::error::Error for PartlyUnlinked {}

/// Deleting the record of a banned peer would erase the ban.
fn refuse_banned(peer: &Peer) -> Result<()> {
    if peer.banned {
        let message = if peer.sister_confirmed {
            t::banned_sister_before_delete
        } else {
            t::banned_before_delete
        };
        let name = peer.name.clone();
        return Err(UserError::translated(move |l| message(l, &name)).into());
    }
    Ok(())
}

/// `Err` if `reason` fails [`validate_ban_reason`] — a ban's reason is always
/// public (`entities::Peer::ban_reason`'s own doc comment) and mandatory,
/// never an afterthought, and sisters keep only as much of it as that
/// allows. `Ok(false)` if `name` isn't currently linked at all — nothing to
/// ban. Revokes browse/fork/PR-proxy immediately, for every other link to the
/// same instance too: it is stored on this record alone, in one write that
/// can't be left half done, and every enforcement site asks
/// [`access::ban_covering`] before `access_level`.
///
/// A ban a sister had put here becomes this instance's own: that sister can
/// no longer lift it, the others are told of it, and once it is lifted here
/// the sister's own doesn't take its place ([`Peer::sister_ban_overridden`]).
pub async fn ban(
    backend: &dyn Backend,
    cipher: &Cipher,
    name: &str,
    reason: &str,
    banned_by: &str,
    transport: PeerTransport,
) -> Result<bool> {
    validate_ban_reason(reason).map_err(UserError::from_check)?;
    let reason = reason.trim();
    let (peer, etag) = Peer::get(backend, cipher, name).await?;
    let Some(mut peer) = peer else {
        return Ok(false);
    };
    peer.banned = true;
    peer.ban_reason = Some(reason.to_string());
    peer.banned_at = Some(format_unix_secs(unix_secs()));
    peer.banned_by = banned_by.to_string();
    let taken_from = peer.synced_from_sister.take();
    if taken_from.is_some() {
        peer.sister_ban_overridden = true;
    }
    access::update_peer(backend, cipher, &peer, etag.as_deref()).await?;
    if let Some(sister_name) = taken_from {
        sister_index::remove_sister_ban(backend, &sister_name, &peer.name).await;
    }
    sister::push_ban_event(
        backend,
        cipher,
        &BanEventWire {
            peer_name: peer.name.clone(),
            git_base_url: shown_url(&peer.git_base_url),
            web_base_url: sister::sent_web_url(&peer),
            action: BanAction::Ban,
            reason: peer.ban_reason.clone(),
            banned_by: peer.banned_by.clone(),
            banned_at: peer.banned_at.clone(),
        },
        transport,
    )
    .await;
    Ok(true)
}

/// Clears the ban but deliberately does **not** restore whatever
/// `access_level` the peer held before it — resets to `BrowseOnly`, the
/// same minimal grant an auto-link starts at, requiring a moderator to
/// consciously raise it again. Without this, unbanning would silently
/// hand back `Full`/`BrowseAndFork` with a single click, undermining the
/// ban. `Ok(false)` if `name` isn't linked or no ban covers it.
///
/// The instance is what gets unbanned: every ban of it goes, whichever of its
/// links or names each is stored on, and every link one covered is reset.
///
/// Lifting a ban that came from a sister is this admin's decision against
/// it: [`Peer::sister_ban_overridden`], set on all of them, keeps that sister's
/// list from banning the peer again until it is linked anew. For a name nobody
/// linked, only the record holding that decision is left ([`Peer::is_stub`]);
/// with no decision to hold, none is.
///
/// # Errors
///
/// A bucket error, or a record changed at the same time. The instance is still
/// banned then, by the bans not reached yet; if others were already lifted, or
/// links already reset, it carries a [`PartlyUnbanned`], for the audit trail, and
/// calling this again with any of its links does the rest.
pub async fn unban(backend: &dyn Backend, cipher: &Cipher, name: &str, transport: PeerTransport) -> Result<bool> {
    let records = access::list_peer_records(backend, cipher).await?;
    let Some(target) = records.iter().find(|p| p.name == name) else {
        return Ok(false);
    };
    if access::ban_covering(&records, target).is_none() {
        return Ok(false);
    }
    let instance = target.instance();
    let covered = records
        .iter()
        .filter(|p| p.name == name || (instance.is_some() && p.instance() == instance))
        .filter(|p| access::ban_covering(&records, p).is_some());
    let (mut bans, mut links) = (Vec::new(), Vec::new());
    for record in covered {
        if let (Some(peer), Some(etag)) = Peer::get(backend, cipher, &record.name).await? {
            if peer.banned {
                bans.push((peer, etag));
            } else {
                links.push(peer.name);
            }
        }
    }
    let overridden = bans
        .iter()
        .any(|(p, _)| p.synced_from_sister.is_some() || p.sister_ban_overridden);
    // Before any ban goes, so that no failure leaves a link open at its old level.
    let mut reset = Vec::new();
    for link in links {
        let failure = match reset_covered_link(backend, cipher, &link, overridden).await {
            Ok(LinkReset::Done) => {
                reset.push(link);
                continue;
            }
            Ok(LinkReset::NotNeeded) => continue,
            Ok(LinkReset::Conflict) => access::changed_meanwhile(&link).into(),
            Err(e) => e,
        };
        let still_banned = bans.into_iter().map(|(peer, _etag)| peer.name).collect();
        return Err(partly_unbanned(failure, Vec::new(), reset, still_banned));
    }

    let mut lifted = Vec::with_capacity(bans.len());
    let mut failure = None;
    let mut bans = bans.into_iter();
    for (peer, etag) in bans.by_ref() {
        let banned_as = peer.name.clone();
        match lift_ban(backend, cipher, peer, &etag, overridden).await {
            Ok(ban) => lifted.push(ban),
            Err(e) => {
                failure = Some((banned_as, e));
                break;
            }
        }
    }
    // Those lifted are, whatever became of the rest, so the sisters are told.
    join_all(
        lifted
            .iter()
            .filter(|ban| ban.own)
            .map(|ban| sister::push_ban_event(backend, cipher, &ban.event, transport)),
    )
    .await;
    let Some((left, e)) = failure else {
        return Ok(true);
    };
    let lifted: Vec<String> = lifted.into_iter().map(|ban| ban.event.peer_name).collect();
    let still_banned = std::iter::once(left.clone())
        .chain(bans.map(|(peer, _etag)| peer.name))
        .collect();
    let gone = (!lifted.is_empty()).then(|| quoted(&lifted));
    let e = partly_unbanned(e, lifted, reset, still_banned);
    Err(match gone {
        Some(gone) => e.context(UserError::translated(move |l| t::partly_unbanned(l, &gone, &left))),
        None => e,
    })
}

/// `error` with the [`PartlyUnbanned`] that says what was done before it, or as
/// it is if nothing was.
fn partly_unbanned(
    error: anyhow::Error,
    lifted: Vec<String>,
    reset: Vec<String>,
    still_banned: Vec<String>,
) -> anyhow::Error {
    if lifted.is_empty() && reset.is_empty() {
        return error;
    }
    let reason = error.downcast_ref::<UserError>().map(UserError::to_string);
    error.context(PartlyUnbanned {
        lifted,
        reset,
        still_banned,
        reason,
    })
}

fn quoted(names: &[String]) -> String {
    names
        .iter()
        .map(|name| format!("'{name}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// An [`unban`] that failed after changing some of the instance's records.
#[derive(Debug)]
pub struct PartlyUnbanned {
    /// The names whose ban is gone.
    pub lifted: Vec<String>,
    /// The links without a ban of their own that were taken down to
    /// `BrowseOnly`, which they stay at.
    pub reset: Vec<String>,
    /// The names that keep their ban. If one couldn't be lifted, it is the first.
    pub still_banned: Vec<String>,
    /// Why it failed, if that may be shown. The rest is in the log.
    reason: Option<String>,
}

impl PartlyUnbanned {
    /// The [`PartlyUnbanned`] `error` carries, if anything was changed.
    pub fn of(error: &anyhow::Error) -> Option<&Self> {
        error.downcast_ref()
    }

    /// The detail of the unban's audit entry. Holds nothing the user who
    /// unbanned may not see.
    pub fn audit_note(&self) -> String {
        let done = [("lifted from", &self.lifted), ("reset to browse_only", &self.reset)]
            .into_iter()
            .filter(|(_, names)| !names.is_empty())
            .map(|(what, names)| format!("{what} {}, ", quoted(names)))
            .collect::<String>();
        format!(
            "incomplete: {done}still banned as {}: {}",
            quoted(&self.still_banned),
            self.reason.as_deref().unwrap_or("the bucket failed, see the log")
        )
    }
}

impl std::fmt::Display for PartlyUnbanned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the unban stopped partway")
    }
}

impl std::error::Error for PartlyUnbanned {}

/// What [`reset_covered_link`] did.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum LinkReset {
    Done,
    /// The link is as it was: already reset, gone, or with a ban of its own.
    NotNeeded,
    /// It changed at the same time, with nothing stored.
    Conflict,
}

/// Takes a link that another record's ban covers down to `BrowseOnly`, for that
/// ban to be lifted next, and marks it [`Peer::sister_ban_overridden`] if
/// `overridden`.
pub(crate) async fn reset_covered_link(
    backend: &dyn Backend,
    cipher: &Cipher,
    name: &str,
    overridden: bool,
) -> Result<LinkReset> {
    let (Some(mut link), etag) = Peer::get(backend, cipher, name).await? else {
        return Ok(LinkReset::NotNeeded);
    };
    let settled = link.access_level == PeerAccessLevel::BrowseOnly && (link.sister_ban_overridden || !overridden);
    if link.banned || settled {
        return Ok(LinkReset::NotNeeded);
    }
    link.access_level = PeerAccessLevel::BrowseOnly;
    link.sister_ban_overridden |= overridden;
    Ok(match access::put_peer(backend, cipher, &link, etag.as_deref()).await? {
        Cas::Ok => LinkReset::Done,
        Cas::Conflict => LinkReset::Conflict,
    })
}

struct LiftedBan {
    /// This instance's own, and so the sisters' to be told of.
    own: bool,
    event: BanEventWire,
}

/// Lifts the one ban stored on `peer`, read at `etag`.
async fn lift_ban(
    backend: &dyn Backend,
    cipher: &Cipher,
    mut peer: Peer,
    etag: &str,
    overridden: bool,
) -> Result<LiftedBan> {
    let lifted_from = peer.synced_from_sister.take();
    peer.banned = false;
    peer.ban_reason = None;
    peer.banned_at = None;
    peer.banned_by = String::new();
    peer.access_level = PeerAccessLevel::BrowseOnly;
    peer.sister_ban_overridden |= overridden;
    if peer.is_stub() && !peer.sister_ban_overridden {
        if access::delete_peer_object(backend, &peer.name, etag).await? == Cas::Conflict {
            return Err(access::changed_meanwhile(&peer.name).into());
        }
    } else {
        access::update_peer(backend, cipher, &peer, Some(etag)).await?;
    }
    if let Some(sister_name) = &lifted_from {
        sister_index::remove_sister_ban(backend, sister_name, &peer.name).await;
    }
    Ok(LiftedBan {
        own: lifted_from.is_none(),
        event: BanEventWire {
            git_base_url: shown_url(&peer.git_base_url),
            peer_name: peer.name,
            web_base_url: None,
            action: BanAction::Unban,
            reason: None,
            banned_by: String::new(),
            banned_at: None,
        },
    })
}

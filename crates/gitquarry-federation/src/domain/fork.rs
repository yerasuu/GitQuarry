//! Federation layer 2's fork request — the thin half that stayed in
//! federation after the git/storage mechanic moved to
//! `gitquarry-core::domain::remote_fork::seed_from_remote`
//! (`docs/federation-binary-split-concept.md` section 2). All this does is
//! validate the link exists and forward to core's own
//! `POST /_internal/repos/fork-from-remote`, which re-verifies the
//! destination ownership itself server-side — this module trusts nothing
//! it forwards, but doesn't need to duplicate that check either.

use crate::access;
use crate::core_client::{CoreClient, ForkFromRemote, ForkOutcome};
use crate::entities::PeerAccessLevel;
use crate::instance_client::fetch_repos;
use crate::user_error::UserError;
use crate::validate::PeerTransport;
use anyhow::{Context, Result};
use gitquarry_wire::Uid;
use s3db::{Backend, Cipher};

pub enum DestOwnerKind {
    User,
    Group,
}

impl DestOwnerKind {
    fn as_str(&self) -> &'static str {
        match self {
            DestOwnerKind::User => "user",
            DestOwnerKind::Group => "group",
        }
    }
}

pub struct RequestFork<'a> {
    pub peer_name: &'a str,
    pub source_repo_name: &'a str,
    pub dest_full_name: &'a str,
    pub dest_owner_kind: DestOwnerKind,
    pub dest_owner_uid: &'a Uid,
    pub description: Option<String>,
    pub acting_username: &'a str,
    pub acting_uid: &'a Uid,
}

/// `Err` if `req.peer_name` isn't a peer this instance actually has
/// linked, is currently banned, or is linked at a `BrowseOnly`
/// [`PeerAccessLevel`] (section 6: forking needs at least
/// `BrowseAndFork`) — `banned` is checked *before* `access_level`, so a
/// banned peer is rejected no matter what tier it was linked at (same
/// "one code path, never a bypassable second one" discipline
/// `entities::Peer::banned`'s own doc comment describes).
///
/// `Err` as well for a repo the peer doesn't list as public right now, asked
/// of the peer itself rather than of a cached listing: its git service also
/// serves unlisted repos to whoever knows the name, and the fork made here
/// is public and listed, so forking one would publish it.
///
/// # Errors
///
/// Every refusal above is a [`UserError`]; a storage failure or an
/// unreachable core isn't.
pub async fn request_fork(
    backend: &dyn Backend,
    cipher: &Cipher,
    core: &CoreClient,
    transport: PeerTransport,
    req: RequestFork<'_>,
) -> Result<ForkOutcome> {
    let Some(peer) = access::get_peer(backend, cipher, req.peer_name).await? else {
        return Err(UserError::new(format!("no such linked peer: {}", req.peer_name)).into());
    };
    if let Some(ban) = access::ban_on(backend, cipher, &peer).await? {
        return Err(UserError::new(format!(
            "peer '{}' is banned: {}",
            req.peer_name,
            ban.reason.as_deref().unwrap_or("no reason recorded")
        ))
        .into());
    }
    if peer.access_level < PeerAccessLevel::BrowseAndFork {
        return Err(UserError::new(format!(
            "peer '{}' isn't allowed to be forked from (access level too low)",
            req.peer_name
        ))
        .into());
    }
    let listed = fetch_repos(&peer.web_base_url, transport)
        .await
        .with_context(|| UserError::new(format!("couldn't read the public repos of '{}'", req.peer_name)))?;
    if !listed.iter().any(|repo| repo.name == req.source_repo_name) {
        return Err(UserError::new(format!(
            "peer '{}' lists no public repo {}",
            req.peer_name, req.source_repo_name
        ))
        .into());
    }
    core.fork_from_remote(&ForkFromRemote {
        source_git_base_url: &peer.git_base_url,
        source_repo_name: req.source_repo_name,
        dest_full_name: req.dest_full_name,
        dest_owner_kind: req.dest_owner_kind.as_str(),
        dest_owner_uid: req.dest_owner_uid,
        description: req.description,
        peer_label: &peer.name,
        acting_username: req.acting_username,
        acting_uid: req.acting_uid,
    })
    .await
    .map_err(|e| {
        let timed_out = e
            .chain()
            .filter_map(|cause| cause.downcast_ref::<reqwest::Error>())
            .any(reqwest::Error::is_timeout);
        if timed_out {
            // Core doesn't stop a fork whose caller gave up on it.
            e.context(UserError::new(format!(
                "copying {} is taking long and goes on in the background, look for {} later",
                req.source_repo_name, req.dest_full_name
            )))
        } else {
            e
        }
    })
}

//! `/_internal-out/*` — the other direction of the IPC boundary: what
//! `gitquarry-core` calls *into* federation for (section 3A of
//! `docs/federation-binary-split-concept.md`). Same loopback +
//! `internal_token` protection as everything else on this router (see
//! `web::run_server`'s own doc comment) — core is the only caller these
//! were ever designed for.

use crate::access;
use crate::domain::fork::{self, DestOwnerKind, RequestFork};
use crate::domain::token;
use crate::entities::PeerAccessLevel;
use crate::peer_repos::ListedPeer;
use crate::state::{FederationState, State_};
use crate::user_error::explain;
use crate::validate::{require_no_credentials, require_secure_transport};
use crate::web::session::forwarded_user_uid;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use gitquarry_wire::Uid;
use gitquarry_wire::address::shown_url;
use gitquarry_wire::ipc::json_response;
use gitquarry_wire::without_contents;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// For peers that can't be read from the bucket: core treats any failure as
/// "nothing to show", but must not be told there are no peers.
fn peers_unavailable(error: &anyhow::Error) -> Response {
    tracing::error!(target: "gitquarry_federation::internal_out", error = %without_contents(error), "couldn't read the peers");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "the peers can't be read, try again later",
    )
        .into_response()
}

#[derive(Serialize)]
struct PeerLookup {
    web_base_url: String,
    git_base_url: String,
    access_level: PeerAccessLevel,
    /// By any ban that covers the peer, not only one on its own record.
    banned: bool,
}

/// Feeds `/_remote/{peer}/{*repo}` on core — replaces core reading
/// `.conf/peers` locally now that `Peer` is federation-owned storage. Also
/// what a fork/PR-proxy request site checks `access_level`/`banned`
/// against before proceeding (section 6) — core's own browse handler must
/// check `banned` here too, same as `domain::fork`/`web::remote_pulls` do,
/// so a banned peer is cut off from browsing as well, not just fork/PR-proxy.
pub(crate) async fn handler_peer_lookup(State(state): State_, Path(name): Path<String>) -> Response {
    match access::get_peer(state.backend.as_ref(), &state.cipher, &name).await {
        Ok(Some(peer)) => match access::ban_on(state.backend.as_ref(), &state.cipher, &peer).await {
            Ok(ban) => json_response(
                StatusCode::OK,
                &PeerLookup {
                    web_base_url: peer.web_base_url,
                    git_base_url: peer.git_base_url,
                    access_level: peer.access_level,
                    banned: ban.is_some(),
                },
            ),
            Err(e) => peers_unavailable(&e),
        },
        Ok(None) => (StatusCode::NOT_FOUND, "no such peer").into_response(),
        Err(e) => peers_unavailable(&e),
    }
}

#[derive(Serialize)]
struct PeerInfo {
    name: String,
    web_base_url: String,
    git_base_url: String,
    linked_at: String,
}

/// Feeds the `/` index's federated section on core — replaces
/// `AppContext::peer_cache`. Excludes banned peers: cut off means cut off
/// everywhere, not just fork/PR-proxy.
pub(crate) async fn handler_peers_list(State(state): State_) -> Response {
    let peers = match access::list_open_peers(state.backend.as_ref(), &state.cipher).await {
        Ok(peers) => peers,
        Err(e) => return peers_unavailable(&e),
    };
    let out: Vec<PeerInfo> = peers
        .into_iter()
        .map(|p| PeerInfo {
            name: p.name,
            web_base_url: shown_url(&p.web_base_url),
            git_base_url: shown_url(&p.git_base_url),
            linked_at: p.linked_at,
        })
        .collect();
    json_response(StatusCode::OK, &out)
}

/// Feeds the `/` index's/search's federated section on core, which asks on
/// every anonymous view: [`crate::peer_repos::PeerReposCache`] keeps that
/// from reading every peer and fetching its repos each time.
pub(crate) async fn handler_peer_repos(State(state): State_) -> Response {
    match state
        .peer_repos
        .view(state.peer_transport, || listed_peers(&state))
        .await
    {
        Ok(body) => (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], body).into_response(),
        Err(e) => peers_unavailable(&e),
    }
}

async fn listed_peers(state: &FederationState) -> anyhow::Result<Vec<ListedPeer>> {
    let peers = access::list_open_peers(state.backend.as_ref(), &state.cipher).await?;
    Ok(peers
        .into_iter()
        .map(|p| ListedPeer {
            name: p.name,
            web_base_url: p.web_base_url,
        })
        .collect())
}

#[derive(Serialize)]
struct CredentialLookup {
    secret: String,
    /// The address and link the secret is bound to, read in the same pass as
    /// the secret: core sends the secret there and nowhere else, so a peer
    /// re-linked between two calls can never end up with the old link's
    /// credential or the new link's address.
    web_base_url: String,
    link_id: String,
}

#[derive(Deserialize)]
struct ForkRequest {
    peer_name: String,
    source_repo_name: String,
    dest_full_name: String,
    /// `"user"` or `"group"` — matches `DestOwnerKind`'s own wire repr on
    /// the `core_client::ForkFromRemote` side of this same round trip.
    dest_owner_kind: String,
    dest_owner_uid: Uid,
    #[serde(default)]
    description: Option<String>,
    acting_username: String,
    acting_uid: Uid,
}

/// `POST /_internal-out/fork` — core's own trigger for federation layer
/// 2's fork-from-peer (`webui::fork::handler_fork_post`'s peer branch).
/// Core already authenticated the session and resolved the destination
/// owner itself (it owns `User`/`Group`, federation doesn't); this call
/// only needs [`fork::request_fork`] to re-validate the *source* peer link
/// (not banned, at least `BrowseAndFork`) before forwarding to core's own
/// `POST /_internal/repos/fork-from-remote`, which does the actual git
/// mechanic and re-verifies the destination itself server-side.
pub(crate) async fn handler_fork_post(State(state): State_, body: Bytes) -> Response {
    let Ok(req) = serde_json::from_slice::<ForkRequest>(&body) else {
        return (StatusCode::BAD_REQUEST, "invalid JSON body").into_response();
    };
    let dest_owner_kind = match req.dest_owner_kind.as_str() {
        "user" => DestOwnerKind::User,
        "group" => DestOwnerKind::Group,
        other => return (StatusCode::BAD_REQUEST, format!("unknown dest_owner_kind: {other}")).into_response(),
    };
    match fork::request_fork(
        state.backend.as_ref(),
        &state.cipher,
        &state.core,
        state.peer_transport,
        RequestFork {
            peer_name: &req.peer_name,
            source_repo_name: &req.source_repo_name,
            dest_full_name: &req.dest_full_name,
            dest_owner_kind,
            dest_owner_uid: &req.dest_owner_uid,
            description: req.description,
            acting_username: &req.acting_username,
            acting_uid: &req.acting_uid,
        },
    )
    .await
    {
        Ok(outcome) => json_response(StatusCode::OK, &outcome),
        Err(e) => json_response(
            StatusCode::OK,
            &serde_json::json!({ "ok": false, "reason": explain("the fork", &e) }),
        ),
    }
}

/// Feeds core's `/_remote/{peer}/{*repo}?view=pulls` tab: the viewer's own
/// linked [`crate::access::PeerCredential`] secret for `peer_name`, so core
/// can call that peer's public `/_api/pulls*` directly with it (the read
/// side of federation layer 4's PR-proxy stays entirely core-side — see
/// `web::remote_pulls`'s own doc comment on why only the *write* needs
/// federation). `X-Gitquarry-User-Uid` is core's own forwarded session
/// header, same trust boundary every other `/_internal-out/*` call and
/// every session-gated proxy route already relies on.
///
/// Core sends the secret to the peer's `web_base_url` itself and does not
/// check the link first, so this is the only gate: a banned peer, one below
/// `Full` (the PR proxy's tier, same rule as `web::remote_pulls`) or one
/// whose URL fails [`require_secure_transport`] or [`require_no_credentials`]
/// never gets it handed out, and core then reads the tab without a credential.
pub(crate) async fn handler_credential_lookup(
    State(state): State_,
    Path(peer_name): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(user_uid) = forwarded_user_uid(&headers) else {
        return (StatusCode::UNAUTHORIZED, "missing X-Gitquarry-User-Uid").into_response();
    };
    let peer = match access::get_peer(state.backend.as_ref(), &state.cipher, &peer_name).await {
        Ok(Some(peer)) => peer,
        Ok(None) => return (StatusCode::NOT_FOUND, "no such peer").into_response(),
        Err(e) => return peers_unavailable(&e),
    };
    match access::ban_on(state.backend.as_ref(), &state.cipher, &peer).await {
        Ok(None) => {}
        Ok(Some(_)) => return (StatusCode::FORBIDDEN, "peer is banned").into_response(),
        Err(e) => return peers_unavailable(&e),
    }
    if peer.access_level != PeerAccessLevel::Full {
        return (StatusCode::FORBIDDEN, "peer isn't linked at full access level").into_response();
    }
    if require_secure_transport(&peer.web_base_url, state.peer_transport).is_err() {
        return (
            StatusCode::FORBIDDEN,
            "the peer uses http:// and insecure peers are not allowed",
        )
            .into_response();
    }
    if require_no_credentials(&peer.web_base_url).is_err() {
        return (
            StatusCode::FORBIDDEN,
            "the peer's URL has credentials in it, which is not allowed",
        )
            .into_response();
    }
    match access::get_peer_credential(state.backend.as_ref(), &state.cipher, &user_uid, &peer).await {
        Ok(Some(credential)) => json_response(
            StatusCode::OK,
            &CredentialLookup {
                secret: credential.secret,
                web_base_url: peer.web_base_url,
                link_id: peer.link_id,
            },
        ),
        Ok(None) => (StatusCode::NOT_FOUND, "no linked credential for this peer").into_response(),
        Err(e) => peers_unavailable(&e),
    }
}

#[derive(Deserialize)]
struct TokenResolveRequest {
    secret: String,
    repo_uid: Uid,
}

#[derive(Serialize)]
struct TokenResolveResponse {
    ok: bool,
    username: Option<String>,
    /// The account that made the token: core serves it only if that is the one
    /// `username` names now.
    owner_uid: Option<Uid>,
    /// `false` = read-only, core caps at `Permission::Reporter` regardless
    /// of the owner's real tier. `true` = read+write, core caps only at the
    /// owner's own real permission — never higher. Mirrors
    /// `entities::AccessToken::write`'s own doc comment; federation never
    /// computes a `Permission` itself, core does that from `username` alone.
    write: Option<bool>,
}

const NOT_RESOLVED: TokenResolveResponse = TokenResolveResponse {
    ok: false,
    username: None,
    owner_uid: None,
    write: None,
};

/// `POST /_internal-out/tokens/resolve {secret, repo_uid}` — the fine-
/// grained-token-as-git-credential path `git::http` (core) needs
/// (`docs/federation-binary-split-concept.md` section 3B's "Nota de
/// compatibilidad futura", now built): resolves a bearer secret to its
/// owner, but only if `repo_uid` is one of the exact repos the
/// token lists — "fine-grained" means never "every repo" (see
/// `access::resolve_by_token`'s own doc comment on why this never returns a
/// full `User`/`Permission`, only a username and uid for core to re-derive both
/// from itself).
pub(crate) async fn handler_tokens_resolve_post(State(state): State_, body: Bytes) -> Response {
    let Ok(req) = serde_json::from_slice::<TokenResolveRequest>(&body) else {
        return (StatusCode::BAD_REQUEST, "invalid JSON body").into_response();
    };
    let (owner, token) = match access::resolve_by_token(state.backend.as_ref(), &state.cipher, &req.secret).await {
        Ok(Some(resolved)) => resolved,
        Ok(None) => return json_response(StatusCode::OK, &NOT_RESOLVED),
        Err(e) => {
            tracing::error!(target: "gitquarry_federation::internal_out", error = %without_contents(&e), "couldn't look a token up");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "the token can't be read, try again later",
            )
                .into_response();
        }
    };
    if !token.repos.contains(&req.repo_uid) {
        return json_response(StatusCode::OK, &NOT_RESOLVED);
    }
    access::touch_token_last_used(state.backend.as_ref(), &state.cipher, &token).await;
    json_response(
        StatusCode::OK,
        &TokenResolveResponse {
            ok: true,
            username: Some(owner.username),
            owner_uid: Some(owner.uid),
            write: Some(token.write),
        },
    )
}

#[derive(Deserialize)]
struct RevokeOwnerRequest {
    owner: String,
}

/// Core reads every field as optional and an older one ignores those it doesn't
/// know, so a new one needs no other wire version.
#[derive(Serialize)]
struct RevokeOwnerResponse {
    revoked: usize,
    /// The uids of the tokens revoked now, for core to audit.
    tokens: Vec<Uid>,
    /// The bucket keeps an archived copy of a revoked token, of this owner or
    /// of another, and maybe its index entry.
    copies_kept: bool,
    /// The token it stopped at, if that one may be revoked too. Sent as `null`
    /// otherwise: core takes a 500 without it for one of an older version, which
    /// never said.
    unconfirmed: Option<Uid>,
}

/// `POST /_internal-out/tokens/revoke-owner {owner}` — core's account
/// deletion or creation, which refuses to go ahead unless this answers 200: none of the
/// owner's tokens is left ([`token::revoke_all_for_owner`]). A
/// 500 has the same body, with the tokens it did revoke and the one it may have.
pub(crate) async fn handler_tokens_revoke_owner_post(State(state): State_, body: Bytes) -> Response {
    let Ok(req) = serde_json::from_slice::<RevokeOwnerRequest>(&body) else {
        return (StatusCode::BAD_REQUEST, "invalid JSON body").into_response();
    };
    // On a task of its own: this future is dropped when core stops waiting, maybe
    // between a token's deletion and the log line that says so.
    match tokio::spawn(revoke_owner(state, req)).await {
        Ok(response) => response,
        Err(e) => {
            tracing::error!(target: "gitquarry_federation::tokens", error = %e, "revoking an account's tokens was cut short");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn revoke_owner(state: Arc<FederationState>, req: RevokeOwnerRequest) -> Response {
    let backend = state.backend.as_ref();
    let mut tokens = Vec::new();
    let mut copies_kept = false;
    let mut unconfirmed = None;
    let status = match token::revoke_all_for_owner(backend, &state.cipher, &req.owner, &mut tokens).await {
        Ok(()) => {
            // Also with nothing revoked now, to retry a purge that failed before.
            if let Err(e) = token::forget_revoked(backend, &state.cipher).await {
                tracing::warn!(target: "gitquarry_federation::tokens", owner = %req.owner, error = %without_contents(&e), "archived copies of revoked tokens not purged");
                copies_kept = true;
            }
            StatusCode::OK
        }
        Err(e) => {
            tracing::warn!(target: "gitquarry_federation::tokens", owner = %req.owner, error = %without_contents(&e), "couldn't revoke an account's tokens");
            unconfirmed = e.downcast_ref().map(|token::RevocationUnconfirmed(uid)| uid.clone());
            StatusCode::INTERNAL_SERVER_ERROR
        }
    };
    let revoked = tokens.len();
    json_response(
        status,
        &RevokeOwnerResponse {
            revoked,
            tokens,
            copies_kept,
            unconfirmed,
        },
    )
}

//! `/_federation/sister/*` — section 7's mutual handshake and ban-list
//! sync endpoints. Genuinely peer-to-peer (reached through the receiving
//! instance's own core proxy, same as `/_api/*`/`/_federation/gossip/*`),
//! authenticated with the shared secret [`crate::sister`]'s handshake
//! established, never the loopback `X-Internal-Token` (that only proves
//! "core forwarded this", not "this specific sister sent it").

use crate::sister::{BanEventWire, PartlyEnded, SisterBanEntry};
use crate::state::State_;
use crate::user_error::{UserError, explain};
use crate::{access, sister};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use gitquarry_wire::address::shown_url;
use gitquarry_wire::ipc::{json_error, json_response};
use gitquarry_wire::{AuditNote, with_audit, without_contents};
use serde::Deserialize;

/// For a bucket that can't be read, where a 401 or an empty list would tell
/// the sister something else: it lifts every ban a list leaves out.
fn storage_unavailable(error: &anyhow::Error) -> Response {
    tracing::error!(target: "gitquarry_federation::web::sister", error = %without_contents(error), "couldn't read the peers for a sister");
    json_error(StatusCode::SERVICE_UNAVAILABLE, "storage unavailable, try again later")
}

/// A refusal the caller can act on is a 400 with its reason. Anything else
/// broke on this side or on the way back to the caller, and its text names
/// the bucket or a peer's address, so only the log gets it.
fn failure(error: &anyhow::Error, what: &str) -> Response {
    let status = if error.is::<UserError>() {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::BAD_GATEWAY
    };
    json_error(status, &explain(what, error))
}

/// Logged, as it is what a sister banned or unlinked here gets while its side
/// still syncs. At `info` only, since anyone can cause it.
fn unknown_sister() -> Response {
    tracing::info!(target: "gitquarry_federation::web::sister", "sister call refused: unknown sister credential");
    json_error(StatusCode::UNAUTHORIZED, "unknown sister credential")
}

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    Some(value.strip_prefix("Bearer ")?.trim().to_string())
}

#[derive(Deserialize)]
struct HandshakeRequest {
    instance_name: String,
    secret: String,
}

/// `POST /_federation/sister/handshake` — no bearer token yet, this call
/// is what *establishes* the shared secret in the first place. Anyone can
/// call it, but it only ever does anything if this side already has
/// `sister_requested` on for `instance_name` *and* the instance at that
/// peer's registered URL vouches for the secret (`sister::receive_handshake`'s
/// own doc comment). Needs `own_web_base_url`/`own_git_base_url` set, since
/// the dial-back has to tell the peer who is asking.
pub(crate) async fn handler_handshake_post(State(state): State_, body: Bytes) -> Response {
    let Ok(req) = serde_json::from_slice::<HandshakeRequest>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid JSON body");
    };
    let Some(own) = &state.self_announce else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "this instance has no own_web_base_url/own_git_base_url configured, so it can't verify a sister handshake",
        );
    };
    match sister::receive_handshake(
        state.backend.as_ref(),
        &state.cipher,
        &own.name,
        &req.instance_name,
        &req.secret,
        state.peer_transport,
    )
    .await
    {
        Ok(ok) => json_response(StatusCode::OK, &serde_json::json!({ "ok": ok })),
        Err(e) => failure(&e, "the handshake"),
    }
}

/// `POST /_federation/sister/verify` — the dial-back a peer makes while
/// handling *our* handshake: `instance_name` is that peer's name as this
/// instance knows it, `secret` the one it was offered. Answers only
/// yes/no, so it reveals nothing to a caller who doesn't already hold the
/// secret.
pub(crate) async fn handler_verify_post(State(state): State_, body: Bytes) -> Response {
    let Ok(req) = serde_json::from_slice::<HandshakeRequest>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid JSON body");
    };
    match sister::verify_staged_secret(state.backend.as_ref(), &state.cipher, &req.instance_name, &req.secret).await {
        Ok(ok) => json_response(StatusCode::OK, &serde_json::json!({ "ok": ok })),
        Err(e) => {
            tracing::error!(target: "gitquarry_federation::web::sister", error = %without_contents(&e), "sister verify failed");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "couldn't check the secret")
        }
    }
}

/// `POST /_federation/sister/ban-event` — bearer-authenticated with the
/// shared sister secret; the caller never states its own name, only
/// proves it holds the secret (`sister::sister_by_secret`).
pub(crate) async fn handler_ban_event_post(State(state): State_, headers: HeaderMap, body: Bytes) -> Response {
    let Some(secret) = bearer_token(&headers) else {
        return json_error(StatusCode::UNAUTHORIZED, "missing bearer token");
    };
    let sister_peer = match sister::sister_by_secret(state.backend.as_ref(), &state.cipher, &secret).await {
        Ok(Some(peer)) => peer,
        Ok(None) => return unknown_sister(),
        Err(e) => return storage_unavailable(&e),
    };
    let Ok(event) = serde_json::from_slice::<BanEventWire>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid JSON body");
    };
    match sister::receive_ban_event(state.backend.as_ref(), &state.cipher, &sister_peer, &event).await {
        Ok(()) => {
            state.forget_peers().await;
            json_response(StatusCode::OK, &serde_json::json!({ "ok": true }))
        }
        Err(e) => {
            tracing::warn!(
                target: "gitquarry_federation::web::sister",
                sister = %sister_peer.name,
                peer = %sister::loggable_name(&event.peer_name),
                action = ?event.action,
                error = %without_contents(&e),
                "sister ban event refused"
            );
            failure(&e, "applying the ban event")
        }
    }
}

/// `POST /_federation/sister/end`: the calling sister ended the relationship,
/// so it ends here as well, with the bans it brought. Bearer authentication as
/// for the ban-event push; no body. What it changed here is reported for
/// core's audit trail, which has no user of its own to name for this call.
pub(crate) async fn handler_end_post(State(state): State_, headers: HeaderMap) -> Response {
    let Some(secret) = bearer_token(&headers) else {
        return json_error(StatusCode::UNAUTHORIZED, "missing bearer token");
    };
    let sister_peer = match sister::sister_by_secret(state.backend.as_ref(), &state.cipher, &secret).await {
        Ok(Some(peer)) => peer,
        Ok(None) => return unknown_sister(),
        Err(e) => return storage_unavailable(&e),
    };
    let ended = sister::end_from_sister(state.backend.as_ref(), &state.cipher, &sister_peer).await;
    // Also after a failure, which may have come with some bans lifted.
    state.forget_peers().await;
    let audited = |response, detail| {
        let note = AuditNote {
            action: "peer.end_sister".to_string(),
            target: sister_peer.name.clone(),
            detail,
        };
        with_audit(response, &note)
    };
    match ended {
        Ok(ended) => {
            let response = json_response(StatusCode::OK, &serde_json::json!({ "ok": true }));
            if !ended {
                return response;
            }
            tracing::info!(target: "gitquarry_federation::web::sister", sister = %sister_peer.name, "a sister ended the relationship");
            audited(response, None)
        }
        Err(e) => {
            tracing::warn!(target: "gitquarry_federation::web::sister", sister = %sister_peer.name, error = %without_contents(&e), "couldn't end the relationship a sister ended");
            let response = failure(&e, "ending the relationship");
            match PartlyEnded::of(&e) {
                Some(partly) => audited(response, Some(partly.audit_note())),
                None => response,
            }
        }
    }
}

/// `GET /_federation/sister/bans` — every ban this instance issued itself
/// (the full list, not a delta), for the periodic reconciliation pull
/// (`sister::reconcile_with_sister`).
/// Same bearer authentication as the ban-event push.
pub(crate) async fn handler_bans_get(State(state): State_, headers: HeaderMap) -> Response {
    let Some(secret) = bearer_token(&headers) else {
        return json_error(StatusCode::UNAUTHORIZED, "missing bearer token");
    };
    match sister::sister_by_secret(state.backend.as_ref(), &state.cipher, &secret).await {
        Ok(Some(_)) => {}
        Ok(None) => return unknown_sister(),
        Err(e) => return storage_unavailable(&e),
    }
    let peers = match access::list_all_peers(state.backend.as_ref(), &state.cipher).await {
        Ok(peers) => peers,
        Err(e) => return storage_unavailable(&e),
    };
    // A ban learned from a sister is that sister's decision, shared with this
    // instance alone: passed on, it would reach instances that never agreed
    // to take bans from it, under this one's name. Handed back to the sister
    // itself, it would undo an unban whose push got lost.
    let out: Vec<SisterBanEntry> = peers
        .into_iter()
        .filter(|p| p.banned && p.synced_from_sister.is_none())
        .map(|p| SisterBanEntry {
            git_base_url: shown_url(&p.git_base_url),
            web_base_url: sister::sent_web_url(&p),
            peer_name: p.name,
            ban_reason: p.ban_reason.unwrap_or_default(),
            banned_by: p.banned_by,
            banned_at: p.banned_at,
        })
        .collect();
    json_response(StatusCode::OK, &out)
}

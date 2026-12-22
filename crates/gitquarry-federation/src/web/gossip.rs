//! `/_federation/gossip/announce` and `/_federation/gossip/peers` —
//! section 5's join/bootstrap endpoints. Reached through the receiving
//! instance's own core proxy, same as `/_api/*`; genuinely peer-to-peer,
//! never loopback-only despite the `/_federation/*` prefix looking
//! internal.
//!
//! Never trusts a gossiped entry without independently re-verifying it
//! first (`instance_client::verify_instance`) — both the announcer itself
//! and everything in its `known_peers` — so a malicious or buggy peer
//! feeding fabricated candidates can't poison this instance's
//! [`crate::gossip::GossipTable`] with entries that don't actually answer.

use crate::gossip::{AnnounceRequest, AnnounceResponse, verify_and_report};
use crate::state::State_;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;

/// Caps one announce's `known_peers` fan-out — an unauthenticated caller
/// controls this list's length, so without a bound it could make this
/// instance issue an unbounded number of concurrent outbound probes
/// (`verify_instance` calls) from a single request. Matches the outbound
/// `gossip.sample(32)` size elsewhere in this module, doubled for slack.
const MAX_ANNOUNCE_CANDIDATES: usize = 64;

fn json_response<T: Serialize>(status: StatusCode, body: &T) -> Response {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    (status, [(header::CONTENT_TYPE, "application/json")], bytes).into_response()
}

pub(crate) async fn handler_announce(State(state): State_, body: Bytes) -> Response {
    let Ok(mut req) = serde_json::from_slice::<AnnounceRequest>(&body) else {
        return (StatusCode::BAD_REQUEST, "invalid JSON body").into_response();
    };
    req.known_peers.truncate(MAX_ANNOUNCE_CANDIDATES);

    verify_and_report(&state.gossip, &req.instance, None, state.peer_transport).await;

    // `req.instance.name` is whatever the anonymous caller typed, so a relayed
    // entry carries no reporter: crediting it would let anyone speak as each
    // linked peer in turn and clear the auto-link bar alone. Corroboration
    // only comes from lists this instance fetches itself
    // (`gossip::run_auto_link_tick`).
    let mut set = tokio::task::JoinSet::new();
    let transport = state.peer_transport;
    for candidate in req.known_peers {
        let gossip = std::sync::Arc::clone(&state.gossip);
        set.spawn(async move {
            verify_and_report(&gossip, &candidate, None, transport).await;
        });
    }
    while set.join_next().await.is_some() {}

    json_response(
        StatusCode::OK,
        &AnnounceResponse {
            known_peers: state.gossip.relay(),
            vouched: false,
        },
    )
}

/// The peers this instance has linked: what other instances take as its word
/// when they corroborate a candidate, so nothing it only heard of is in it.
pub(crate) async fn handler_peers(State(state): State_) -> Response {
    match state
        .gossip
        .vouched_for(state.backend.as_ref(), &state.cipher, state.peer_transport)
        .await
    {
        Ok(known_peers) => json_response(
            StatusCode::OK,
            &AnnounceResponse {
                known_peers,
                vouched: true,
            },
        ),
        Err(e) => {
            tracing::warn!(target: "gitquarry_federation::gossip", error = %format!("{e:#}"), "couldn't list the linked peers");
            (StatusCode::SERVICE_UNAVAILABLE, "linked peers unavailable").into_response()
        }
    }
}

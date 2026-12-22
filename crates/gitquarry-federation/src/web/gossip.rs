//! `/_federation/gossip/announce` and `/_federation/gossip/peers` —
//! section 5's join/bootstrap endpoints. Reached through the receiving
//! instance's own core proxy, same as `/_api/*`; genuinely peer-to-peer,
//! never loopback-only despite the `/_federation/*` prefix looking
//! internal.
//!
//! Never trusts a gossiped entry without asking the instance at its URL
//! first (`instance_client::confirm_name`) — both the announcer itself
//! and everything in its `known_peers` — so a malicious or buggy peer
//! feeding fabricated candidates can't poison this instance's
//! [`crate::gossip::GossipTable`] with entries that don't actually answer.

use crate::gossip::{AnnounceRequest, AnnounceResponse, MAX_RELAYED_CANDIDATES, ingest};
use crate::state::{FederationState, State_};
use crate::validate::instance_key;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

fn json_response<T: Serialize>(status: StatusCode, body: &T) -> Response {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    (status, [(header::CONTENT_TYPE, "application/json")], bytes).into_response()
}

fn unavailable(error: &anyhow::Error) -> Response {
    tracing::warn!(target: "gitquarry_federation::gossip", error = %format!("{error:#}"), "couldn't list the linked peers");
    (StatusCode::SERVICE_UNAVAILABLE, "linked peers unavailable").into_response()
}

pub(crate) async fn handler_announce(State(state): State_, body: Bytes) -> Response {
    let Ok(mut req) = serde_json::from_slice::<AnnounceRequest>(&body) else {
        return (StatusCode::BAD_REQUEST, "invalid JSON body").into_response();
    };

    if let Err(e) = state
        .gossip
        .refresh_bans(state.backend.as_ref(), &state.cipher, state.peer_transport)
        .await
    {
        return unavailable(&e);
    }

    // `req.instance.name` is whatever the anonymous caller typed, so a relayed
    // entry carries no reporter: crediting it would let anyone speak as each
    // linked peer in turn and clear the auto-link bar alone. Corroboration
    // only comes from lists this instance fetches itself
    // (`gossip::run_auto_link_tick`).
    req.known_peers.insert(0, req.instance);
    // All at once: the caller gives up on the whole announce after 10 s, the
    // time one candidate that hangs takes.
    ingest(
        &state.gossip,
        req.known_peers,
        MAX_RELAYED_CANDIDATES,
        state.peer_transport,
    )
    .await;

    json_response(
        StatusCode::OK,
        &AnnounceResponse {
            known_peers: state.gossip.relay(),
            ..Default::default()
        },
    )
}

#[derive(Deserialize)]
pub(crate) struct PeersQuery {
    /// Asks whether this instance goes by this name at the URL `at`, instead of for the peers.
    confirm: Option<String>,
    #[serde(default)]
    at: String,
}

/// Whether `name` is this instance's own `instance_name` and `web_base_url` its
/// own URL: another host name that leads here is not a second instance.
fn goes_by(state: &FederationState, name: &str, web_base_url: &str) -> bool {
    state.self_announce.as_ref().is_some_and(|own| {
        own.name == name && instance_key(&own.web_base_url).is_some_and(|key| Some(key) == instance_key(web_base_url))
    })
}

/// The peers this instance has linked: what other instances take as its word
/// when they corroborate a candidate, so nothing it only heard of is in it.
/// With `?confirm=`, only whether it goes by that name, which other instances
/// ask before they accept an announce of it.
pub(crate) async fn handler_peers(State(state): State_, Query(query): Query<PeersQuery>) -> Response {
    if let Some(name) = &query.confirm {
        return json_response(
            StatusCode::OK,
            &AnnounceResponse {
                confirmed: goes_by(&state, name, &query.at),
                ..Default::default()
            },
        );
    }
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
                ..Default::default()
            },
        ),
        Err(e) => unavailable(&e),
    }
}

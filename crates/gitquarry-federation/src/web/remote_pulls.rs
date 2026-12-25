//! `POST /_remote_pulls/comment` and `/create` — federation layer 4's live
//! PR-proxy forms, proxied from core (which already validated
//! session+CSRF; see `web::session`'s own doc comment). The read side of
//! this tab (list/detail) stays entirely core-side, calling a peer
//! directly with no federation involvement — only the *write* needs
//! federation, since [`crate::access::PeerCredential`] storage lives here
//! now, not in core.
//!
//! JSON, not a form: core's own forms (the browser-facing
//! ones) have a `csrf` field these deliberately don't — core checks
//! that itself before ever proxying, and re-encodes as JSON rather than
//! forwarding the original `x-www-form-urlencoded` body verbatim (see
//! `webui::federation_proxy::proxy_remote_comment`'s own doc comment).

use crate::access::PeerCredential;
use crate::entities::{Peer, PeerAccessLevel};
use crate::instance_client::NewPeerMerge;
use crate::state::{FederationState, State_};
use crate::user_error::explain_in;
use crate::web::session::{forwarded_locale, forwarded_user_uid};
use crate::{access, domain, instance_client};
use axum::extract::{Json, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::remote_pulls as t;
use gitquarry_wire::ipc::{json_error, json_response};
use gitquarry_wire::without_contents;
use serde::{Deserialize, Serialize};

/// A bucket that can't be read must not pass for a peer or a credential that
/// isn't there: the user would link again what already is.
fn storage_unavailable(locale: Locale, error: &anyhow::Error) -> Response {
    tracing::error!(target: "gitquarry_federation::web::remote_pulls", error = %without_contents(error), "couldn't read a peer or its credential");
    json_error(StatusCode::SERVICE_UNAVAILABLE, &t::comment_peer_unreadable(locale))
}

#[derive(Deserialize)]
pub(crate) struct RemoteCommentForm {
    peer: String,
    repo: String,
    number: u64,
    #[serde(default)]
    body: String,
}

/// The peer called `peer_name` and the viewer's credential for it, for a write
/// there. `Full`-tier only (section 6: PR-proxy is the highest capability a
/// linked peer can grant) and requires the viewer to already have a
/// [`crate::access::PeerCredential`] linked for this peer — same "no
/// credential, no write" rule the single-binary predecessor enforced.
///
/// `Err` is the answer to give, with `not_allowed` for a peer below that tier.
async fn writable_peer(
    state: &FederationState,
    headers: &HeaderMap,
    peer_name: &str,
    not_allowed: fn(Locale) -> String,
) -> Result<(Peer, PeerCredential), Box<Response>> {
    let refused = |status, message: &str| Err(Box::new(json_error(status, message)));
    let Some(user_uid) = forwarded_user_uid(headers) else {
        return refused(StatusCode::UNAUTHORIZED, "missing X-Gitquarry-User-Uid");
    };
    let locale = forwarded_locale(headers);
    let peer = match access::get_peer(state.backend.as_ref(), &state.cipher, peer_name).await {
        Ok(Some(peer)) => peer,
        Ok(None) => return refused(StatusCode::NOT_FOUND, &t::comment_peer_not_linked(locale)),
        Err(e) => return Err(Box::new(storage_unavailable(locale, &e))),
    };
    match access::ban_on(state.backend.as_ref(), &state.cipher, &peer).await {
        Ok(None) => {}
        Ok(Some(_)) => return refused(StatusCode::FORBIDDEN, &t::comment_peer_banned(locale)),
        Err(e) => return Err(Box::new(storage_unavailable(locale, &e))),
    }
    if peer.access_level != PeerAccessLevel::Full {
        return refused(StatusCode::FORBIDDEN, &not_allowed(locale));
    }
    match domain::peer_credential::get(state.backend.as_ref(), &state.cipher, &user_uid, &peer).await {
        Ok(Some(credential)) => Ok((peer, credential)),
        Ok(None) => refused(StatusCode::FORBIDDEN, &t::comment_no_credential(locale)),
        Err(e) => Err(Box::new(storage_unavailable(locale, &e))),
    }
}

/// The answer to a write the peer didn't confirm: why, unless `error` has its
/// own words in those of `unconfirmed` if it may have been done all the same
/// and of `failed` if not. The answer's own `unconfirmed` says which, for
/// core's audit trail.
fn not_done(
    locale: Locale,
    failed: fn(Locale) -> String,
    unconfirmed: fn(Locale) -> String,
    error: &anyhow::Error,
) -> Response {
    #[derive(Serialize)]
    struct NotDone {
        error: String,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        unconfirmed: bool,
    }
    let may_be_done = instance_client::may_be_done(error);
    let answer = NotDone {
        error: explain_in(locale, if may_be_done { unconfirmed } else { failed }, error),
        unconfirmed: may_be_done,
    };
    json_response(StatusCode::BAD_GATEWAY, &answer)
}

pub(crate) async fn handler_comment_post(
    State(state): State_,
    headers: HeaderMap,
    Json(form): Json<RemoteCommentForm>,
) -> Response {
    let (peer, credential) = match writable_peer(&state, &headers, &form.peer, t::comment_peer_not_allowed).await {
        Ok(found) => found,
        Err(resp) => return *resp,
    };
    match instance_client::post_comment(
        &peer.web_base_url,
        &form.repo,
        form.number,
        &form.body,
        &credential.secret,
        state.peer_transport,
    )
    .await
    {
        Ok(()) => json_response(StatusCode::OK, &serde_json::json!({ "ok": true })),
        Err(e) => not_done(
            forwarded_locale(&headers),
            t::comment_failed,
            t::comment_unconfirmed,
            &e,
        ),
    }
}

#[derive(Deserialize)]
pub(crate) struct RemoteCreateForm {
    peer: String,
    repo: String,
    #[serde(default)]
    source_repo: String,
    source_branch: String,
    target_branch: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: String,
}

/// Opens a merge request on the peer with the viewer's credential, and answers
/// its number there as `{"number": N}`.
pub(crate) async fn handler_create_post(
    State(state): State_,
    headers: HeaderMap,
    Json(form): Json<RemoteCreateForm>,
) -> Response {
    let (peer, credential) = match writable_peer(&state, &headers, &form.peer, t::create_peer_not_allowed).await {
        Ok(found) => found,
        Err(resp) => return *resp,
    };
    let new = NewPeerMerge {
        repo: &form.repo,
        source_repo: &form.source_repo,
        source_branch: &form.source_branch,
        target_branch: &form.target_branch,
        title: &form.title,
        description: &form.description,
    };
    match instance_client::open_merge_request(&peer.web_base_url, &new, &credential.secret, state.peer_transport).await
    {
        Ok(number) => json_response(StatusCode::OK, &serde_json::json!({ "number": number })),
        Err(e) => not_done(forwarded_locale(&headers), t::create_failed, t::create_unconfirmed, &e),
    }
}

//! `/_peers`: admin/moderator management of linked instances (federation
//! layer 1) — proxied from core, which already validated
//! session+CSRF+the admin-or-moderator gate before ever reaching here (see
//! `web::session`'s own doc comment). Same add/delete-only shape as the
//! single-binary predecessor: no edit flow, re-pointing an existing peer at
//! a different URL isn't something this design calls for.

use crate::entities::{Peer, PeerAccessLevel};
use crate::state::{FederationState, State_};
use crate::user_error::explain;
use crate::validate::{PeerTransport, require_secure_transport};
use crate::web::session::{escape_html, forwarded_csrf, forwarded_user};
use crate::{access, domain};
use axum::extract::{Form, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use gitquarry_wire::address::shown_url;
use serde::Deserialize;

fn parse_access_level(s: &str) -> Option<PeerAccessLevel> {
    match s {
        "browse_only" => Some(PeerAccessLevel::BrowseOnly),
        "browse_and_fork" => Some(PeerAccessLevel::BrowseAndFork),
        "full" => Some(PeerAccessLevel::Full),
        _ => None,
    }
}

/// `Some(None)` for an empty field (back to the instance's ceiling),
/// `None` for anything that isn't a request count.
fn parse_rate_limit(value: &str) -> Option<Option<u32>> {
    let value = value.trim();
    if value.is_empty() {
        return Some(None);
    }
    value.parse().ok().map(Some)
}

fn access_level_value(level: PeerAccessLevel) -> &'static str {
    match level {
        PeerAccessLevel::BrowseOnly => "browse_only",
        PeerAccessLevel::BrowseAndFork => "browse_and_fork",
        PeerAccessLevel::Full => "full",
    }
}

fn access_level_label(level: PeerAccessLevel) -> &'static str {
    match level {
        PeerAccessLevel::BrowseOnly => "browse-only",
        PeerAccessLevel::BrowseAndFork => "browse + fork",
        PeerAccessLevel::Full => "full (browse + fork + PR-proxy)",
    }
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        "missing X-Gitquarry-User — this page must be reached through gitquarry-core's proxy",
    )
        .into_response()
}

/// The page over the peers as stored now, `message` on top. If they can't be
/// read it is a 503 that still says how the action before it went
/// (`outcome`), never a page claiming there are no peers.
async fn peers_page(state: &FederationState, headers: &HeaderMap, message: Option<String>, outcome: &str) -> Response {
    match access::list_peer_records(state.backend.as_ref(), &state.cipher).await {
        Ok(peers) => Html(render_page(
            &peers,
            &forwarded_csrf(headers),
            message,
            state.peer_transport,
        ))
        .into_response(),
        Err(e) => {
            tracing::error!(target: "gitquarry_federation::web::peers", error = %format!("{e:#}"), "couldn't list the peers");
            let outcome = message.as_deref().unwrap_or(outcome);
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Html(format!(
                    "<p>{}</p><p>the linked instances can't be read right now, try again later.</p>",
                    escape_html(outcome)
                )),
            )
                .into_response()
        }
    }
}

pub(crate) async fn handler_peers_get(State(state): State_, headers: HeaderMap) -> Response {
    if forwarded_user(&headers).is_none() {
        return unauthorized();
    }
    peers_page(&state, &headers, None, "").await
}

#[derive(Deserialize)]
pub(crate) struct PeersForm {
    action: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    web_base_url: String,
    #[serde(default)]
    git_base_url: String,
    #[serde(default)]
    access_level: String,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    rate_limit: String,
}

pub(crate) async fn handler_peers_post(
    State(state): State_,
    headers: HeaderMap,
    Form(form): Form<PeersForm>,
) -> Response {
    let Some(actor) = forwarded_user(&headers) else {
        return unauthorized();
    };
    let message = match form.action.as_str() {
        "add_peer" => {
            let name = form.name.trim();
            match domain::peer::add(
                state.backend.as_ref(),
                &state.cipher,
                name,
                form.web_base_url.trim(),
                form.git_base_url.trim(),
                PeerAccessLevel::Full,
                false,
                state.peer_transport,
            )
            .await
            {
                Ok(Some(_)) => None,
                Ok(None) => Some(format!("a peer named '{name}' already exists")),
                Err(e) => Some(explain("linking the peer", &e)),
            }
        }
        "delete_peer" => match domain::peer::delete(state.backend.as_ref(), &state.cipher, form.name.trim()).await {
            Ok(()) => None,
            Err(e) => Some(explain("unlinking the peer", &e)),
        },
        "set_access_level" => match parse_access_level(form.access_level.trim()) {
            None => Some(format!("invalid access level: {}", form.access_level)),
            Some(level) => {
                match domain::peer::set_access_level(state.backend.as_ref(), &state.cipher, form.name.trim(), level)
                    .await
                {
                    Ok(()) => None,
                    Err(e) => Some(explain("changing the access level", &e)),
                }
            }
        },
        "ban_peer" => {
            match domain::peer::ban(
                state.backend.as_ref(),
                &state.cipher,
                form.name.trim(),
                &form.reason,
                &actor,
                state.peer_transport,
            )
            .await
            {
                Ok(true) => None,
                Ok(false) => Some(format!("no such linked peer: {}", form.name.trim())),
                Err(e) => Some(explain("banning the peer", &e)),
            }
        }
        "unban_peer" => match domain::peer::unban(
            state.backend.as_ref(),
            &state.cipher,
            form.name.trim(),
            state.peer_transport,
        )
        .await
        {
            Ok(true) => None,
            Ok(false) => Some(format!("'{}' isn't currently banned", form.name.trim())),
            Err(e) => Some(explain("unbanning the peer", &e)),
        },
        "set_rate_limit" => match parse_rate_limit(&form.rate_limit) {
            None => Some(format!("invalid rate limit: {}", form.rate_limit)),
            Some(max) => {
                match domain::peer::set_rate_limit_override(
                    state.backend.as_ref(),
                    &state.cipher,
                    form.name.trim(),
                    max,
                )
                .await
                {
                    Ok(()) => None,
                    Err(e) => Some(explain("setting the rate limit", &e)),
                }
            }
        },
        "request_sister" => request_sister(&state, form.name.trim()).await,
        "end_sister" => match crate::sister::end(state.backend.as_ref(), &state.cipher, form.name.trim()).await {
            Ok(()) => None,
            Err(e) => Some(explain("ending the sister status", &e)),
        },
        other => Some(format!("unknown action: {other}")),
    };
    // Any of these can change whose address carries which override, and
    // which peers' repos core lists.
    state.peer_overrides.forget().await;
    state.peer_repos.forget();
    peers_page(&state, &headers, message, "the change was saved.").await
}

/// Section 7's initiator side: marks `sister_requested` locally, then
/// immediately attempts the handshake round-trip. `Ok(true)` back from the
/// other side means it already had `sister_requested` set for us too —
/// both sides confirm in that single round trip. Otherwise this side is
/// left in the "requested, waiting on the other admin" state, same as
/// [`crate::sister::request`]'s own doc comment describes.
async fn request_sister(state: &FederationState, name: &str) -> Option<String> {
    let secret = match crate::sister::request(state.backend.as_ref(), &state.cipher, name).await {
        Ok(secret) => secret,
        Err(e) => return Some(explain("requesting sister status", &e)),
    };
    let Some(peer) = access::get_peer(state.backend.as_ref(), &state.cipher, name)
        .await
        .ok()
        .flatten()
    else {
        return Some(format!("no such linked peer: {name}"));
    };
    let my_name = match &state.self_announce {
        Some(info) => info.name.clone(),
        None => {
            return Some(format!(
                "sister requested locally — this instance has no own_web_base_url/own_git_base_url configured, so it can't identify itself to '{name}'; set both to complete the handshake"
            ));
        }
    };
    match crate::instance_client::sister_handshake(&peer.web_base_url, &my_name, &secret, state.peer_transport).await {
        Ok(true) => {
            if let Err(e) =
                crate::sister::confirm_after_handshake(state.backend.as_ref(), &state.cipher, name, &secret).await
            {
                return Some(explain(
                    &format!("the handshake was confirmed by '{name}', but saving it here"),
                    &e,
                ));
            }
            None
        }
        Ok(false) => Some(format!(
            "sister requested — waiting for '{name}' to request sister status back before this confirms"
        )),
        Err(e) => Some(format!(
            "sister requested locally, but not confirmed: {}",
            explain(&format!("the handshake call to '{name}'"), &e)
        )),
    }
}

fn access_level_select(csrf: &str, name: &str, current: PeerAccessLevel) -> String {
    let mut options = String::new();
    for level in [
        PeerAccessLevel::BrowseOnly,
        PeerAccessLevel::BrowseAndFork,
        PeerAccessLevel::Full,
    ] {
        let selected = if level == current { " selected" } else { "" };
        options.push_str(&format!(
            "<option value=\"{}\"{selected}>{}</option>",
            access_level_value(level),
            access_level_label(level)
        ));
    }
    format!(
        "<form method=\"post\" action=\"/_peers\" class=\"inline-form\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <input type=\"hidden\" name=\"action\" value=\"set_access_level\">\
         <input type=\"hidden\" name=\"name\" value=\"{name}\">\
         <select name=\"access_level\" aria-label=\"access level\">{options}</select>\
         <button type=\"submit\">set</button>\
         </form>"
    )
}

fn rate_limit_control(csrf: &str, name: &str, current: Option<u32>) -> String {
    let value = current.map(|max| max.to_string()).unwrap_or_default();
    format!(
        "<form method=\"post\" action=\"/_peers\" class=\"inline-form\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <input type=\"hidden\" name=\"action\" value=\"set_rate_limit\">\
         <input type=\"hidden\" name=\"name\" value=\"{name}\">\
         <input aria-label=\"public requests per window\" name=\"rate_limit\" value=\"{value}\" size=\"6\" inputmode=\"numeric\" placeholder=\"default\">\
         <button type=\"submit\">set</button></form>"
    )
}

fn ban_control(csrf: &str, name: &str, peer: &Peer) -> String {
    if peer.banned {
        format!(
            "<span class=\"muted\">banned: {}</span><br>\
             <form method=\"post\" action=\"/_peers\" class=\"inline-form\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
             <input type=\"hidden\" name=\"action\" value=\"unban_peer\">\
             <input type=\"hidden\" name=\"name\" value=\"{name}\">\
             <button type=\"submit\">unban</button></form>",
            escape_html(peer.ban_reason.as_deref().unwrap_or(""))
        )
    } else {
        let note = if peer.sister_ban_overridden {
            "<span class=\"muted\">unbanned here, so sisters' bans for it are ignored until it is linked anew</span><br>"
        } else {
            ""
        };
        format!(
            "{note}<form method=\"post\" action=\"/_peers\" class=\"inline-form\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
             <input type=\"hidden\" name=\"action\" value=\"ban_peer\">\
             <input type=\"hidden\" name=\"name\" value=\"{name}\">\
             <input name=\"reason\" aria-label=\"ban reason\" placeholder=\"reason (required)\" size=\"20\">\
             <button type=\"submit\">ban</button></form>"
        )
    }
}

/// Section 7's mutual-consent status for one row — only offered at all for
/// a manually-linked peer (`!auto_linked`), matching [`crate::sister::request`]'s
/// own rejection of an auto-linked one.
fn sister_control(csrf: &str, name: &str, peer: &Peer) -> String {
    if peer.auto_linked {
        return "<span class=\"muted\">n/a (auto-linked)</span>".to_string();
    }
    if peer.sister_confirmed {
        return format!(
            "<span class=\"muted\">sisters</span><br>{}",
            end_sister_control(csrf, name, "end sister status")
        );
    }
    if peer.sister_requested {
        return format!(
            "<span class=\"muted\">requested, awaiting other side</span><br>{}",
            end_sister_control(csrf, name, "withdraw")
        );
    }
    format!(
        "<form method=\"post\" action=\"/_peers\" class=\"inline-form\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <input type=\"hidden\" name=\"action\" value=\"request_sister\">\
         <input type=\"hidden\" name=\"name\" value=\"{name}\">\
         <button type=\"submit\">request sister status</button></form>"
    )
}

fn end_sister_control(csrf: &str, name: &str, label: &str) -> String {
    format!(
        "<form method=\"post\" action=\"/_peers\" class=\"inline-form\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <input type=\"hidden\" name=\"action\" value=\"end_sister\">\
         <input type=\"hidden\" name=\"name\" value=\"{name}\">\
         <button type=\"submit\">{label}</button></form>"
    )
}

/// Empty for a peer this instance will talk to; otherwise why it won't, so a
/// peer stored with `http://` shows as refused instead of silently failing.
/// A banned peer is cut off anyway, and a sister's ban stub has no web URL.
fn transport_status(peer: &Peer, transport: PeerTransport) -> String {
    if peer.banned {
        return String::new();
    }
    match require_secure_transport(&peer.web_base_url, transport)
        .and_then(|()| require_secure_transport(&peer.git_base_url, transport))
    {
        Ok(()) => String::new(),
        Err(e) => format!("<br><strong>{}</strong>", escape_html(&e.to_string())),
    }
}

/// The delete button every row ends with.
fn delete_control(csrf: &str, name: &str) -> String {
    format!(
        "<form method=\"post\" action=\"/_peers\" class=\"inline-form\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <input type=\"hidden\" name=\"action\" value=\"delete_peer\">\
         <input type=\"hidden\" name=\"name\" value=\"{name}\">\
         <button type=\"submit\">delete</button></form>"
    )
}

fn render_page(peers: &[Peer], csrf: &str, message: Option<String>, transport: PeerTransport) -> String {
    let csrf = escape_html(csrf);
    let mut rows = String::new();
    if peers.is_empty() {
        rows.push_str("<tr><td colspan=\"9\"><em>no linked instances yet.</em></td></tr>");
    }
    for peer in peers {
        let name = escape_html(&peer.name);
        if peer.is_stub() && !peer.banned {
            let why = if peer.sister_ban_overridden {
                "not linked: unbanned here, so sisters' bans for it are ignored until it is deleted"
            } else {
                "not linked: left by a ban a sister lifted"
            };
            rows.push_str(&format!(
                "<tr><td>{name}</td><td colspan=\"7\"><span class=\"muted\">{why}</span></td><td>{}</td></tr>",
                delete_control(&csrf, &name)
            ));
            continue;
        }
        rows.push_str(&format!(
            "<tr><td>{name}{}</td><td><code>{}</code></td><td><code>{}</code></td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            transport_status(peer, transport),
            escape_html(&shown_url(&peer.web_base_url)),
            escape_html(&shown_url(&peer.git_base_url)),
            escape_html(&peer.linked_at),
            access_level_select(&csrf, &name, peer.access_level),
            rate_limit_control(&csrf, &name, peer.rate_limit_override),
            ban_control(&csrf, &name, peer),
            sister_control(&csrf, &name, peer),
            delete_control(&csrf, &name),
        ));
    }
    let banner = message
        .map(|m| format!("<p class=\"flash flash-warn\">{}</p>", escape_html(&m)))
        .unwrap_or_default();
    format!(
        "<p class=\"muted\">stored under <code>.conf/peers/&lt;name&gt;.json</code>.</p>\
         {banner}\
         <div class=\"table-scroll\"><table class=\"list\"><tr><th>name</th><th>web url</th><th>git url</th><th>linked</th><th>access level</th><th>public requests per window</th><th>ban</th><th>sister</th><th></th></tr>{rows}</table></div>\
         <section class=\"card card-pad settings-section\"><h3>add a peer</h3>\
         <form method=\"post\" action=\"/_peers\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <input type=\"hidden\" name=\"action\" value=\"add_peer\">\
         <div class=\"field\"><label for=\"peer-name\">name</label><input id=\"peer-name\" name=\"name\" size=\"30\"></div>\
         <div class=\"field\"><label for=\"peer-web_base_url\">web base url</label><input id=\"peer-web_base_url\" name=\"web_base_url\" size=\"50\" placeholder=\"https://otherhost:8080\"></div>\
         <div class=\"field\"><label for=\"peer-git_base_url\">git base url</label><input id=\"peer-git_base_url\" name=\"git_base_url\" size=\"50\" placeholder=\"ssh://otherhost:2222\"></div>\
         <button type=\"submit\">link</button></form></section>"
    )
}

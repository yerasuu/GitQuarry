//! `/_peers`: admin/moderator management of linked instances (federation
//! layer 1) — proxied from core, which already validated
//! session+CSRF+the admin-or-moderator gate before ever reaching here (see
//! `web::session`'s own doc comment). Core also confirms who asks before any
//! action but a ban reaches here, with a control it draws at
//! each [`IDENTITY_SLOT`] and [`IDENTITY_SLOT_INLINE`]. Same add/delete-only shape as the
//! single-binary predecessor: no edit flow, re-pointing an existing peer at
//! a different URL isn't something this design calls for.

use crate::entities::{Peer, PeerAccessLevel};
use crate::sister::EndNotice;
use crate::state::{FederationState, State_};
use crate::user_error::{explain_in, worded};
use crate::validate::{PeerTransport, require_usable_peer};
use crate::web::session::{escape_html, escape_text as text, forwarded_csrf, forwarded_locale, forwarded_user};
use crate::{access, domain};
use axum::extract::{Form, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::federation_peers as t;
use gitquarry_i18n::web::federation_tokens::no_such_peer;
use gitquarry_wire::address::shown_url;
use gitquarry_wire::without_contents;
use gitquarry_wire::{AuditNote, IDENTITY_SLOT, IDENTITY_SLOT_INLINE, with_audit};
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

fn access_level_label(level: PeerAccessLevel, locale: Locale) -> String {
    match level {
        PeerAccessLevel::BrowseOnly => t::browse_only(locale),
        PeerAccessLevel::BrowseAndFork => t::browse_and_fork(locale),
        PeerAccessLevel::Full => t::full_access(locale),
    }
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        "missing X-Gitquarry-User — this page must be reached through gitquarry-core's proxy",
    )
        .into_response()
}

/// The page over the peers as stored now, `message` on top and, in the form it
/// is of, what `refused` had typed. If they can't be
/// read it is a 503 that still says how the action before it went
/// (`outcome`), never a page claiming there are no peers.
async fn peers_page(
    state: &FederationState,
    headers: &HeaderMap,
    message: Option<String>,
    refused: Option<&PeersForm>,
    outcome: &str,
) -> Response {
    let locale = forwarded_locale(headers);
    match access::list_peer_records(state.backend.as_ref(), &state.cipher).await {
        Ok(peers) => Html(render_page(
            &peers,
            &forwarded_csrf(headers),
            message,
            refused,
            state.peer_transport,
            locale,
        ))
        .into_response(),
        Err(e) => {
            tracing::error!(target: "gitquarry_federation::web::peers", error = %without_contents(&e), "couldn't list the peers");
            let outcome = message.as_deref().unwrap_or(outcome);
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Html(format!(
                    "<p>{}</p><p>{}</p>",
                    escape_html(outcome),
                    text(t::unreadable(locale))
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
    peers_page(&state, &headers, None, None, "").await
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
    /// The action core refused, for `redisplay`.
    #[serde(default)]
    of: String,
}

impl PeersForm {
    /// The action whose form this one is shown again in.
    fn refused_action(&self) -> &str {
        match self.action.as_str() {
            "redisplay" => &self.of,
            refused => refused,
        }
    }
}

pub(crate) async fn handler_peers_post(
    State(state): State_,
    headers: HeaderMap,
    Form(form): Form<PeersForm>,
) -> Response {
    let Some(actor) = forwarded_user(&headers) else {
        return unauthorized();
    };
    // Core refused to confirm who asked, and says why itself: only what was
    // typed comes back.
    if form.action == "redisplay" {
        return peers_page(&state, &headers, None, Some(&form), "").await;
    }
    let locale = forwarded_locale(&headers);
    let name = form.name.trim();
    // What core writes in its audit trail, under the names `gitquarry
    // federation` gives the same actions.
    let mut done = None;
    let mut record = |action: &str, detail: Option<String>| {
        done = Some(AuditNote {
            action: format!("peer.{action}"),
            target: name.to_string(),
            detail,
        });
    };
    let message = match form.action.as_str() {
        "add_peer" => {
            let (web, git) = (form.web_base_url.trim(), form.git_base_url.trim());
            match domain::peer::add(
                state.backend.as_ref(),
                &state.cipher,
                name,
                web,
                git,
                PeerAccessLevel::Full,
                false,
                state.peer_transport,
            )
            .await
            {
                Ok(Some(_)) => {
                    record("add", Some(format!("web={} git={}", shown_url(web), shown_url(git))));
                    None
                }
                Ok(None) => Some(t::already_exists(locale, name)),
                Err(e) => Some(explain_in(locale, t::linking_failed, &e)),
            }
        }
        "delete_peer" => match telling_the_sister(
            &state,
            name,
            domain::peer::delete(state.backend.as_ref(), &state.cipher, name),
        )
        .await
        {
            Ok(true) => {
                record("remove", None);
                None
            }
            Ok(false) => Some(no_such_peer(locale, name)),
            Err(e) => {
                if let Some(partly) = domain::peer::PartlyUnlinked::of(&e) {
                    record("remove", Some(partly.audit_note()));
                }
                Some(explain_in(locale, t::unlinking_failed, &e))
            }
        },
        "set_access_level" => match parse_access_level(form.access_level.trim()) {
            None => Some(t::invalid_access_level(locale, &form.access_level)),
            Some(level) => {
                match domain::peer::set_access_level(state.backend.as_ref(), &state.cipher, name, level).await {
                    Ok(true) => {
                        record("access", Some(access_level_value(level).to_string()));
                        None
                    }
                    Ok(false) => Some(no_such_peer(locale, name)),
                    Err(e) => Some(explain_in(locale, t::access_level_failed, &e)),
                }
            }
        },
        "ban_peer" => {
            match domain::peer::ban(
                state.backend.as_ref(),
                &state.cipher,
                name,
                &form.reason,
                &actor,
                state.peer_transport,
            )
            .await
            {
                Ok(true) => {
                    record("ban", Some(form.reason.trim().to_string()));
                    None
                }
                Ok(false) => Some(no_such_peer(locale, name)),
                Err(e) => Some(explain_in(locale, t::banning_failed, &e)),
            }
        }
        "unban_peer" => {
            match domain::peer::unban(state.backend.as_ref(), &state.cipher, name, state.peer_transport).await {
                Ok(true) => {
                    record("unban", None);
                    None
                }
                Ok(false) => Some(t::not_banned(locale, name)),
                Err(e) => {
                    if let Some(partly) = domain::peer::PartlyUnbanned::of(&e) {
                        record("unban", Some(partly.audit_note()));
                    }
                    Some(explain_in(locale, t::unbanning_failed, &e))
                }
            }
        }
        "set_rate_limit" => match parse_rate_limit(&form.rate_limit) {
            None => Some(t::invalid_rate_limit(locale, &form.rate_limit)),
            Some(max) => {
                match domain::peer::set_rate_limit_override(state.backend.as_ref(), &state.cipher, name, max).await {
                    Ok(true) => {
                        record(
                            "rate_limit",
                            Some(max.map_or_else(|| "default".to_string(), |max| max.to_string())),
                        );
                        None
                    }
                    Ok(false) => Some(no_such_peer(locale, name)),
                    Err(e) => Some(explain_in(locale, t::rate_limit_failed, &e)),
                }
            }
        },
        "request_sister" => match crate::sister::request(state.backend.as_ref(), &state.cipher, name).await {
            Ok(secret) => {
                // Stored whatever becomes of the handshake.
                record("request_sister", None);
                offer_handshake(&state, name, &secret, locale).await
            }
            Err(e) => Some(explain_in(locale, t::sister_request_failed, &e)),
        },
        "end_sister" => match telling_the_sister(
            &state,
            name,
            crate::sister::end(state.backend.as_ref(), &state.cipher, name),
        )
        .await
        {
            Ok(()) => {
                record("end_sister", None);
                None
            }
            Err(e) => {
                if let Some(partly) = crate::sister::PartlyEnded::of(&e) {
                    record("end_sister", Some(partly.audit_note()));
                }
                Some(explain_in(locale, t::ending_sister_failed, &e))
            }
        },
        other => Some(gitquarry_i18n::shared::unknown_action(locale, other)),
    };
    // Whatever became of it: one that failed half-way may have changed a peer.
    state.forget_peers().await;
    let refused = message.is_some().then_some(&form);
    let page = peers_page(&state, &headers, message, refused, &t::change_saved(locale)).await;
    match &done {
        Some(note) => with_audit(page, note),
        None => page,
    }
}

/// Runs `ending`, which ends the relationship with `name` if it is a sister,
/// and then tells that sister.
async fn telling_the_sister<T>(state: &FederationState, name: &str, ending: impl Future<Output = T>) -> T {
    let (backend, cipher) = (state.backend.as_ref(), state.cipher.as_ref());
    let notice = EndNotice::prepare(backend, cipher, name).await;
    let ended = ending.await;
    if let Some(notice) = notice {
        notice.send(backend, cipher, state.peer_transport).await;
    }
    ended
}

/// Section 7's initiator side, once [`crate::sister::request`] marked
/// `sister_requested` locally: attempts the handshake round-trip with the
/// `secret` it staged. `Ok(true)` back from the
/// other side means it already had `sister_requested` set for us too —
/// both sides confirm in that single round trip. Otherwise this side is
/// left in the "requested, waiting on the other admin" state, same as
/// [`crate::sister::request`]'s own doc comment describes.
async fn offer_handshake(state: &FederationState, name: &str, secret: &str, locale: Locale) -> Option<String> {
    let Some(peer) = access::get_peer(state.backend.as_ref(), &state.cipher, name)
        .await
        .ok()
        .flatten()
    else {
        return Some(no_such_peer(locale, name));
    };
    let my_name = match &state.self_announce {
        Some(info) => info.name.clone(),
        None => return Some(t::sister_needs_own_urls(locale, name)),
    };
    match crate::instance_client::sister_handshake(&peer.web_base_url, &my_name, secret, state.peer_transport).await {
        Ok(true) => {
            if let Err(e) =
                crate::sister::confirm_after_handshake(state.backend.as_ref(), &state.cipher, name, secret).await
            {
                return Some(explain_in(locale, |l| t::handshake_save_failed(l, name), &e));
            }
            None
        }
        Ok(false) => Some(t::sister_awaiting(locale, name)),
        Err(e) => Some(t::sister_not_confirmed(
            locale,
            &explain_in(locale, |l| t::handshake_call_failed(l, name), &e),
        )),
    }
}

fn access_level_select(csrf: &str, name: &str, current: PeerAccessLevel, locale: Locale) -> String {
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
            text(access_level_label(level, locale))
        ));
    }
    format!(
        "<form method=\"post\" action=\"/_peers\" class=\"inline-form\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <input type=\"hidden\" name=\"action\" value=\"set_access_level\">\
         <input type=\"hidden\" name=\"name\" value=\"{name}\">\
         <select name=\"access_level\" aria-label=\"{}\">{options}</select>\
         {IDENTITY_SLOT_INLINE}\
         <button type=\"submit\">{}</button>\
         </form>",
        escape_html(&t::access_level(locale)),
        text(t::set_button(locale))
    )
}

/// `value` is what its box shows, escaped.
fn rate_limit_control(csrf: &str, name: &str, value: &str, locale: Locale) -> String {
    format!(
        "<form method=\"post\" action=\"/_peers\" class=\"inline-form\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <input type=\"hidden\" name=\"action\" value=\"set_rate_limit\">\
         <input type=\"hidden\" name=\"name\" value=\"{name}\">\
         <input aria-label=\"{}\" name=\"rate_limit\" value=\"{value}\" size=\"6\" inputmode=\"numeric\" placeholder=\"{}\">\
         {IDENTITY_SLOT_INLINE}\
         <button type=\"submit\">{}</button></form>",
        escape_html(&t::rate_limit_header(locale)),
        escape_html(&t::default_placeholder(locale)),
        text(t::set_button(locale))
    )
}

/// `ban` is the one that covers `peer`, which may be on another link; lifting
/// it from here lifts that one.
fn ban_control(csrf: &str, name: &str, peer: &Peer, ban: Option<&Peer>, locale: Locale) -> String {
    if let Some(ban) = ban {
        format!(
            "<span class=\"muted\">{}</span><br>\
             <form method=\"post\" action=\"/_peers\" class=\"inline-form\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
             <input type=\"hidden\" name=\"action\" value=\"unban_peer\">\
             <input type=\"hidden\" name=\"name\" value=\"{name}\">\
             {IDENTITY_SLOT_INLINE}\
             <button type=\"submit\">{}</button></form>",
            escape_html(&t::banned_because(locale, ban.ban_reason.as_deref().unwrap_or(""))),
            text(t::unban_button(locale))
        )
    } else {
        let note = if peer.sister_ban_overridden {
            format!(
                "<span class=\"muted\">{}</span><br>",
                text(t::ban_overridden_note(locale))
            )
        } else {
            String::new()
        };
        format!(
            "{note}<form method=\"post\" action=\"/_peers\" class=\"inline-form\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
             <input type=\"hidden\" name=\"action\" value=\"ban_peer\">\
             <input type=\"hidden\" name=\"name\" value=\"{name}\">\
             <input name=\"reason\" aria-label=\"{}\" placeholder=\"{}\" size=\"20\">\
             <button type=\"submit\">{}</button></form>",
            escape_html(&t::ban_reason_label(locale)),
            escape_html(&t::ban_reason_placeholder(locale)),
            text(t::ban_button(locale))
        )
    }
}

/// Section 7's mutual-consent status for one row — only offered at all for
/// a manually-linked peer (`!auto_linked`), matching [`crate::sister::request`]'s
/// own rejection of an auto-linked one.
fn sister_control(csrf: &str, name: &str, peer: &Peer, locale: Locale) -> String {
    if peer.auto_linked {
        return format!("<span class=\"muted\">{}</span>", text(t::sister_unavailable(locale)));
    }
    if peer.sister_confirmed {
        return format!(
            "<span class=\"muted\">{}</span><br>{}",
            text(t::sisters(locale)),
            end_sister_control(csrf, name, &t::end_sister_button(locale))
        );
    }
    if peer.sister_requested {
        return format!(
            "<span class=\"muted\">{}</span><br>{}",
            text(t::awaiting_other_side(locale)),
            end_sister_control(csrf, name, &t::withdraw_button(locale))
        );
    }
    format!(
        "<form method=\"post\" action=\"/_peers\" class=\"inline-form\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <input type=\"hidden\" name=\"action\" value=\"request_sister\">\
         <input type=\"hidden\" name=\"name\" value=\"{name}\">\
         {IDENTITY_SLOT_INLINE}\
         <button type=\"submit\">{}</button></form>",
        text(t::request_sister_button(locale))
    )
}

fn end_sister_control(csrf: &str, name: &str, label: &str) -> String {
    format!(
        "<form method=\"post\" action=\"/_peers\" class=\"inline-form\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <input type=\"hidden\" name=\"action\" value=\"end_sister\">\
         <input type=\"hidden\" name=\"name\" value=\"{name}\">\
         {IDENTITY_SLOT_INLINE}\
         <button type=\"submit\">{}</button></form>",
        text(label.to_string())
    )
}

/// Empty for a peer this instance will talk to; otherwise why it won't, so a
/// peer stored with `http://`, or with credentials in a URL, shows as refused
/// instead of silently failing.
/// A banned peer is cut off anyway, and a sister's ban stub has no web URL.
fn refusal_status(peer: &Peer, banned: bool, transport: PeerTransport, locale: Locale) -> String {
    if banned {
        return String::new();
    }
    match require_usable_peer(&peer.web_base_url, &peer.git_base_url, transport) {
        Ok(()) => String::new(),
        Err(e) => format!("<br><strong>{}</strong>", escape_html(&worded(locale, &e))),
    }
}

/// Empty for a peer whose instance is linked once. `ban` as for [`ban_control`].
fn linked_twice_status(peers: &[Peer], peer: &Peer, ban: Option<&Peer>, locale: Locale) -> String {
    access::other_links(peers, peer)
        .map(|other| {
            let note = if ban.is_some_and(|ban| ban.name == other.name) {
                t::twin_banned(locale, &other.name)
            } else {
                t::linked_twice(locale, &other.name)
            };
            format!("<br><strong>{}</strong>", escape_html(&note))
        })
        .collect()
}

/// The delete button every row ends with.
fn delete_control(csrf: &str, name: &str, locale: Locale) -> String {
    format!(
        "<form method=\"post\" action=\"/_peers\" class=\"inline-form\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <input type=\"hidden\" name=\"action\" value=\"delete_peer\">\
         <input type=\"hidden\" name=\"name\" value=\"{name}\">\
         {IDENTITY_SLOT_INLINE}\
         <button type=\"submit\">{}</button></form>",
        text(t::delete_button(locale))
    )
}

fn render_page(
    peers: &[Peer],
    csrf: &str,
    message: Option<String>,
    refused: Option<&PeersForm>,
    transport: PeerTransport,
    locale: Locale,
) -> String {
    let csrf = escape_html(csrf);
    let refused = |action: &str| refused.filter(|form| form.refused_action() == action);
    let adding = refused("add_peer");
    let typed = |field: fn(&PeersForm) -> &String| adding.map_or_else(String::new, |form| escape_html(field(form)));
    // One with a credential in it is refused too, and nothing secret comes back.
    let typed_url = |field: fn(&PeersForm) -> &String| {
        let kept = |url: &str| !url.contains('@') || shown_url(url) == url.trim();
        if adding.is_some_and(|form| kept(field(form))) {
            typed(field)
        } else {
            String::new()
        }
    };
    let mut rows = String::new();
    if peers.is_empty() {
        rows.push_str(&format!(
            "<tr><td colspan=\"9\"><em>{}</em></td></tr>",
            text(t::none_linked(locale))
        ));
    }
    for peer in peers {
        let name = escape_html(&peer.name);
        if peer.is_stub() && !peer.banned {
            let why = if peer.sister_ban_overridden {
                t::stub_ban_overridden(locale)
            } else {
                t::stub_ban_lifted(locale)
            };
            rows.push_str(&format!(
                "<tr><td>{name}</td><td colspan=\"7\"><span class=\"muted\">{}</span></td><td>{}</td></tr>",
                text(why),
                delete_control(&csrf, &name, locale)
            ));
            continue;
        }
        let ban = access::ban_covering(peers, peer);
        let rate_limit = refused("set_rate_limit")
            .filter(|form| form.name == peer.name)
            .map(|form| escape_html(&form.rate_limit))
            .or_else(|| peer.rate_limit_override.map(|max| max.to_string()))
            .unwrap_or_default();
        rows.push_str(&format!(
            "<tr><td>{name}{}{}</td><td><code>{}</code></td><td><code>{}</code></td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            refusal_status(peer, ban.is_some(), transport, locale),
            linked_twice_status(peers, peer, ban, locale),
            escape_html(&shown_url(peer.known_web_url())),
            escape_html(&shown_url(&peer.git_base_url)),
            escape_html(&peer.linked_at),
            access_level_select(
                &csrf,
                &name,
                refused("set_access_level")
                    .filter(|form| form.name == peer.name)
                    .and_then(|form| parse_access_level(&form.access_level))
                    .unwrap_or(peer.access_level),
                locale
            ),
            rate_limit_control(&csrf, &name, &rate_limit, locale),
            ban_control(&csrf, &name, peer, ban, locale),
            sister_control(&csrf, &name, peer, locale),
            delete_control(&csrf, &name, locale),
        ));
    }
    let banner = message
        .map(|m| format!("<p class=\"flash flash-warn\">{}</p>", escape_html(&m)))
        .unwrap_or_default();
    format!(
        "<p class=\"muted\">{stored} <code>.conf/peers/&lt;name&gt;.json</code>.</p>\
         {banner}\
         <div class=\"table-scroll\"><table class=\"list\"><tr><th>{h_name}</th><th>{h_web}</th><th>{h_git}</th><th>{h_linked}</th><th>{h_access}</th><th>{h_rate}</th><th>{h_ban}</th><th>{h_sister}</th><th></th></tr>{rows}</table></div>\
         <section class=\"card card-pad settings-section\"><h3>{h_add}</h3>\
         <form method=\"post\" action=\"/_peers\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <input type=\"hidden\" name=\"action\" value=\"add_peer\">\
         <div class=\"field\"><label for=\"peer-name\">{h_name}</label><input id=\"peer-name\" name=\"name\" size=\"30\" value=\"{typed_name}\"></div>\
         <div class=\"field\"><label for=\"peer-web_base_url\">{web_field}</label><input id=\"peer-web_base_url\" name=\"web_base_url\" size=\"50\" value=\"{typed_web}\" placeholder=\"https://otherhost:8080\"></div>\
         <div class=\"field\"><label for=\"peer-git_base_url\">{git_field}</label><input id=\"peer-git_base_url\" name=\"git_base_url\" size=\"50\" value=\"{typed_git}\" placeholder=\"ssh://otherhost:2222\"></div>\
         {IDENTITY_SLOT}\
         <button type=\"submit\">{link}</button></form></section>",
        stored = text(t::stored_under(locale)),
        h_name = text(t::name_header(locale)),
        h_web = text(t::web_url_header(locale)),
        h_git = text(t::git_url_header(locale)),
        h_linked = text(t::linked_header(locale)),
        h_access = text(t::access_level(locale)),
        h_rate = text(t::rate_limit_header(locale)),
        h_ban = text(t::ban_header(locale)),
        h_sister = text(t::sister_header(locale)),
        h_add = text(t::add_heading(locale)),
        web_field = text(t::web_base_url_field(locale)),
        git_field = text(t::git_base_url_field(locale)),
        link = text(t::link_button(locale)),
        typed_name = typed(|form| &form.name),
        typed_web = typed_url(|form| &form.web_base_url),
        typed_git = typed_url(|form| &form.git_base_url),
    )
}

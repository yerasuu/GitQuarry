//! `/_account/tokens`: self-service fine-grained personal access tokens
//! (federation layer 4) plus linked peer credentials — proxied from core,
//! which already validated the caller's session and resolved their own
//! identity before ever reaching here (see `web::session`'s own doc
//! comment) — no username in the URL, this always operates on whichever
//! account `X-Gitquarry-User`/`-Uid` names. One page, two entity kinds, same
//! as the single-binary predecessor: a token is a credential *this*
//! instance mints for someone else to use against it; a peer credential is
//! the reverse, opaque, minted by the peer.

use crate::entities::{AccessToken, Peer};
use crate::state::State_;
use crate::user_error::explain;
use crate::web::session::{escape_html, forwarded_csrf, forwarded_user, forwarded_user_uid};
use crate::{access, domain};
use anyhow::Context;
use axum::extract::{Form, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use serde::Deserialize;
use std::collections::BTreeSet;

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        "missing X-Gitquarry-User(-Uid) — this page must be reached through gitquarry-core's proxy",
    )
        .into_response()
}

/// `pub` unconditionally rather than the usual test-only-`pub` split other
/// whitebox-tested render functions in this codebase use: the gate that
/// actually matters is on the `tokens` module itself (`web::mod`'s
/// `pub mod tokens` vs. `mod tokens` split), so this struct is only ever
/// externally reachable when that module is public in the first place.
pub struct PageData {
    pub tokens: Vec<AccessToken>,
    pub peers: Vec<Peer>,
    pub peer_credentials: Vec<(String, access::PeerCredential)>,
    /// `None` while core can't be asked: the form then names no maximum.
    pub max_lifetime_days: Option<u32>,
}

async fn load_page_data(
    state: &crate::state::FederationState,
    username: &str,
    user_uid: &gitquarry_wire::Uid,
) -> anyhow::Result<PageData> {
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    // Only a hint on the form, checked again when a token is created: the page
    // must stay up without core, since it is where a token is revoked.
    let max_lifetime_days = match state.core.max_token_lifetime_days().await {
        Ok(days) => Some(days),
        Err(e) => {
            tracing::warn!(target: "gitquarry_federation::web::tokens", error = %format!("{e:#}"), "couldn't ask core for the longest token lifetime");
            None
        }
    };
    Ok(PageData {
        max_lifetime_days,
        tokens: domain::token::list_for_owner(backend, cipher, username)
            .await
            .context("listing the tokens")?,
        peers: access::list_all_peers(backend, cipher)
            .await
            .context("listing the peers")?,
        peer_credentials: domain::peer_credential::list(backend, cipher, user_uid)
            .await
            .context("listing the peer credentials")?,
    })
}

/// The page, or a 503 when it can't be read: an empty table would tell the
/// user they have no tokens. `message` and `pending_secret` are shown either
/// way, since what the user asked for is already done and the secret can't be
/// shown again.
async fn tokens_page(
    state: &crate::state::FederationState,
    headers: &HeaderMap,
    username: &str,
    user_uid: &gitquarry_wire::Uid,
    message: Option<&str>,
    pending_secret: Option<&str>,
) -> Response {
    match load_page_data(state, username, user_uid).await {
        Ok(data) => no_store(render_page(&data, &forwarded_csrf(headers), message, pending_secret)),
        Err(e) => {
            tracing::error!(target: "gitquarry_federation::web::tokens", error = %format!("{e:#}"), "couldn't read the token page");
            let body = format!(
                "{}<p>your tokens and credentials can't be read right now, try again later.</p>",
                render_outcome(message, pending_secret)
            );
            (StatusCode::SERVICE_UNAVAILABLE, no_store(body)).into_response()
        }
    }
}

/// A page that lists tokens, or shows a new secret once, must not be kept by
/// a browser or an intermediary: core's own `no-store` only covers
/// responses to a request with a session cookie.
fn no_store(html: String) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Html(html)).into_response()
}

pub(crate) async fn handler_tokens_get(State(state): State_, headers: HeaderMap) -> Response {
    let (Some(username), Some(user_uid)) = (forwarded_user(&headers), forwarded_user_uid(&headers)) else {
        return unauthorized();
    };
    tokens_page(&state, &headers, &username, &user_uid, None, None).await
}

#[derive(Deserialize)]
pub(crate) struct TokenForm {
    action: String,
    #[serde(default)]
    uid: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    repos: String,
    #[serde(default)]
    write: String,
    #[serde(default)]
    merge: String,
    #[serde(default)]
    expires_days: String,
    #[serde(default)]
    peer: String,
    #[serde(default)]
    secret: String,
}

pub(crate) async fn handler_tokens_post(
    State(state): State_,
    headers: HeaderMap,
    Form(form): Form<TokenForm>,
) -> Response {
    let (Some(username), Some(user_uid)) = (forwarded_user(&headers), forwarded_user_uid(&headers)) else {
        return unauthorized();
    };

    let mut pending_secret = None;
    let message = match form.action.as_str() {
        "create" => match create_token(&state, &username, &form).await {
            Ok(secret) => {
                pending_secret = Some(secret);
                "token created.".to_string()
            }
            Err(e) => e,
        },
        "revoke" => match domain::token::revoke(state.backend.as_ref(), &state.cipher, &username, &form.uid).await {
            Ok(true) => "revoked.".to_string(),
            Ok(false) => "no such token.".to_string(),
            Err(e) => explain("revoking the token", &e),
        },
        "link_peer" => {
            match domain::peer_credential::set(
                state.backend.as_ref(),
                &state.cipher,
                &user_uid,
                form.peer.trim(),
                form.secret.trim(),
                form.label.trim(),
            )
            .await
            {
                Ok(()) => "credential linked.".to_string(),
                Err(e) => explain("linking the credential", &e),
            }
        }
        "unlink_peer" => {
            match domain::peer_credential::delete(state.backend.as_ref(), &state.cipher, &user_uid, form.peer.trim())
                .await
            {
                Ok(()) => "credential unlinked.".to_string(),
                Err(e) => explain("unlinking the credential", &e),
            }
        }
        other => format!("unknown action: {other}"),
    };

    tokens_page(
        &state,
        &headers,
        &username,
        &user_uid,
        Some(&message),
        pending_secret.as_deref(),
    )
    .await
}

fn core_unavailable(error: &anyhow::Error) -> String {
    tracing::error!(target: "gitquarry_federation::web::tokens", error = %format!("{error:#}"), "core lookup failed while creating a token");
    "couldn't check the token with this server, try again later.".to_string()
}

/// Bounds what one form costs core, which no rate limit does for a single
/// request. The same number a personal API token may name.
const MAX_REPOS_PER_TOKEN: usize = 256;

/// Days a token lives when the form leaves the field empty, unless the
/// operator's maximum is lower.
const DEFAULT_LIFETIME_DAYS: u32 = 90;

/// A blank field means the default; anything else must be a whole number of
/// days in `1..=max_days`. A value that fails to parse must not fall
/// back to "no expiry", which would mint an immortal credential from a typo.
fn requested_lifetime(raw: &str, max_days: u32) -> Result<u32, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(DEFAULT_LIFETIME_DAYS.min(max_days));
    }
    raw.parse()
        .ok()
        .filter(|days| (1..=max_days).contains(days))
        .ok_or_else(|| format!("the lifetime must be a whole number of days from 1 to {max_days}."))
}

/// Resolves every comma-separated repo name to a uid via core (a token
/// scopes itself by uid — see `entities::AccessToken::repos`'s own doc
/// comment) — existence-only, same as the single-binary predecessor's
/// `resolve_repo_name`: whether `username` can actually access it is a
/// live decision made at *use* time (`/_internal/authorize`), not gated
/// again here.
async fn create_token(
    state: &crate::state::FederationState,
    username: &str,
    form: &TokenForm,
) -> Result<String, String> {
    let names: BTreeSet<&str> = form
        .repos
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect();
    if names.is_empty() {
        return Err("a token needs at least one repo.".to_string());
    }
    if names.len() > MAX_REPOS_PER_TOKEN {
        return Err(format!("a token names at most {MAX_REPOS_PER_TOKEN} repos."));
    }
    // One call for the lifetime, two for each repo.
    let core_calls = 1 + 2 * names.len() as u32;
    if !state.rate_limiter.check_token_form(
        username,
        core_calls,
        state.rate_limit_token_max,
        state.rate_limit_token_window,
    ) {
        return Err("too many tokens created in a short time, try again later.".to_string());
    }
    let max_days = state
        .core
        .max_token_lifetime_days()
        .await
        .map_err(|e| core_unavailable(&e))?;
    let expires_in_days = requested_lifetime(&form.expires_days, max_days)?;
    let mut repos = BTreeSet::new();
    for name in names {
        // A repo the user couldn't use anyway reads exactly like one that
        // doesn't exist: this form must not confirm which names exist.
        let not_found = || format!("repo doesn't exist: {name}");
        let uid = match state.core.uid_for_name(name).await {
            Ok(Some(uid)) => uid,
            Ok(None) => return Err(not_found()),
            Err(e) => return Err(core_unavailable(&e)),
        };
        match state.core.authorize(username, name, "reporter").await {
            Ok(true) => {
                repos.insert(uid);
            }
            Ok(false) => return Err(not_found()),
            Err(e) => return Err(core_unavailable(&e)),
        }
    }
    let ceiling = domain::token::Ceiling {
        write: form.write == "on",
        merge: form.merge == "on",
    };
    match domain::token::create(
        state.backend.as_ref(),
        &state.cipher,
        username,
        form.label.trim(),
        repos,
        ceiling,
        Some(expires_in_days),
    )
    .await
    {
        Ok(Some((_token, secret))) => Ok(secret),
        Ok(None) => Err("token id collided, try again.".to_string()),
        Err(e) => Err(explain("creating the token", &e)),
    }
}

fn render_outcome(message: Option<&str>, pending_secret: Option<&str>) -> String {
    let banner = message
        .map(|m| format!("<p class=\"flash\">{}</p>", escape_html(m)))
        .unwrap_or_default();
    let secret_banner = pending_secret
        .map(|s| {
            format!(
                "<section class=\"card card-pad settings-section\"><h3>your new token</h3><p>shown once, copy it now:</p><p><code>{}</code></p></section>",
                escape_html(s)
            )
        })
        .unwrap_or_default();
    format!("{banner}{secret_banner}")
}

/// Same "`pub` unconditionally, the module gate is what actually matters"
/// reasoning as [`PageData`]'s own doc comment.
pub fn render_page(data: &PageData, csrf: &str, message: Option<&str>, pending_secret: Option<&str>) -> String {
    let csrf = escape_html(csrf);
    let outcome = render_outcome(message, pending_secret);

    let mut token_rows = String::new();
    if data.tokens.is_empty() {
        token_rows.push_str("<tr><td colspan=\"7\"><em>no tokens yet.</em></td></tr>");
    }
    for token in &data.tokens {
        let scope = match (token.write, token.merge) {
            (false, false) => "read-only",
            (true, false) => "read+write",
            (false, true) => "read+merge",
            (true, true) => "read+write+merge",
        };
        token_rows.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{scope}</td><td>{}</td><td>{}</td><td>{}</td><td>\
             <form method=\"post\" class=\"inline-form\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
             <input type=\"hidden\" name=\"action\" value=\"revoke\">\
             <input type=\"hidden\" name=\"uid\" value=\"{}\">\
             <button type=\"submit\">revoke</button></form></td></tr>",
            escape_html(&token.label),
            token.repos.len(),
            escape_html(&token.created_at),
            token.expires_at.as_deref().unwrap_or("never"),
            token.last_used_at.as_deref().unwrap_or("never"),
            escape_html(token.uid.as_str()),
        ));
    }

    let mut credential_rows = String::new();
    if data.peer_credentials.is_empty() {
        credential_rows.push_str("<tr><td colspan=\"4\"><em>no linked peer credentials yet.</em></td></tr>");
    }
    for (peer_name, credential) in &data.peer_credentials {
        let peer_name = escape_html(peer_name);
        credential_rows.push_str(&format!(
            "<tr><td>{peer_name}</td><td>{}</td><td>{}</td><td>\
             <form method=\"post\" class=\"inline-form\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
             <input type=\"hidden\" name=\"action\" value=\"unlink_peer\">\
             <input type=\"hidden\" name=\"peer\" value=\"{peer_name}\">\
             <button type=\"submit\">unlink</button></form></td></tr>",
            escape_html(&credential.label),
            escape_html(&credential.linked_at),
        ));
    }

    let link_form = if data.peers.is_empty() {
        "<p class=\"muted\">no peers linked on this instance yet.</p>".to_string()
    } else {
        let mut options = String::new();
        for peer in &data.peers {
            let name = escape_html(&peer.name);
            options.push_str(&format!("<option value=\"{name}\">{name}</option>"));
        }
        format!(
            "<section class=\"card card-pad settings-section\"><h3>link a peer credential</h3>\
             <form method=\"post\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
             <input type=\"hidden\" name=\"action\" value=\"link_peer\">\
             <div class=\"field\"><label for=\"credential-peer\">peer</label><select id=\"credential-peer\" name=\"peer\">{options}</select></div>\
             <div class=\"field\"><label for=\"credential-secret\">secret</label><input id=\"credential-secret\" type=\"password\" autocomplete=\"off\" name=\"secret\" size=\"50\"></div>\
             <div class=\"field\"><label for=\"credential-label\">label</label><input id=\"credential-label\" name=\"label\" size=\"40\"></div>\
             <button type=\"submit\">link</button></form></section>"
        )
    };

    let (lifetime_range, lifetime_max) = match data.max_lifetime_days {
        Some(max) => (format!("1-{max}, "), format!(" max=\"{max}\"")),
        None => Default::default(),
    };
    let default_lifetime = DEFAULT_LIFETIME_DAYS.min(data.max_lifetime_days.unwrap_or(DEFAULT_LIFETIME_DAYS));

    format!(
        "{outcome}\
         <section class=\"card card-pad settings-section\"><h3>tokens</h3>\
         <div class=\"table-scroll\"><table class=\"list\"><tr><th>label</th><th>repos</th><th>scope</th><th>created</th><th>expires</th><th>last used</th><th></th></tr>{token_rows}</table></div></section>\
         <section class=\"card card-pad settings-section\"><h3>create a token</h3>\
         <form method=\"post\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <input type=\"hidden\" name=\"action\" value=\"create\">\
         <div class=\"field\"><label for=\"token-label\">label</label><input id=\"token-label\" name=\"label\" size=\"40\"></div>\
         <div class=\"field\"><label for=\"token-repos\">repos (comma-separated)</label><input id=\"token-repos\" name=\"repos\" size=\"60\"></div>\
         <p><label><input type=\"checkbox\" name=\"write\"> read+write (push, open merge requests, comment)</label></p>\
         <p><label><input type=\"checkbox\" name=\"merge\"> merge (land merge requests; read+write alone doesn't)</label></p>\
         <div class=\"field\"><label for=\"token-expires\">expires in days ({lifetime_range}default {default_lifetime})</label><input id=\"token-expires\" name=\"expires_days\" type=\"number\" min=\"1\"{lifetime_max}></div>\
         <button type=\"submit\">create</button></form></section>\
         <section class=\"card card-pad settings-section\"><h3>linked peer credentials</h3>\
         <div class=\"table-scroll\"><table class=\"list\"><tr><th>peer</th><th>label</th><th>linked</th><th></th></tr>{credential_rows}</table></div></section>\
         {link_form}"
    )
}

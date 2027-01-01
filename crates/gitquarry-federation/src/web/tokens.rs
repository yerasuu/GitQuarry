//! `/_account/tokens`: self-service fine-grained personal access tokens
//! (federation layer 4) plus linked peer credentials — proxied from core,
//! which already validated the caller's session, resolved their own identity
//! and, before a token is created, had them confirm it (see `web::session`'s
//! own doc comment) — no username in the URL, this always operates on
//! whichever account `X-Gitquarry-User`/`-Uid` names. One page, two entity
//! kinds, same as the single-binary predecessor: a token is a credential
//! *this* instance mints for someone else to use against it; a peer credential
//! is the reverse, opaque, minted by the peer.

use crate::entities::{AccessToken, Peer, TokenOwner};
use crate::state::State_;
use crate::user_error::explain_in;
use crate::web::session::{
    escape_html, escape_text as text, forwarded_csrf, forwarded_locale, forwarded_user, forwarded_user_uid,
};
use crate::{access, domain};
use anyhow::Context;
use axum::extract::{Form, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::federation_tokens as t;
use gitquarry_wire::token_limits::{DEFAULT_LIFETIME_DAYS, MAX_REPOS_PER_TOKEN, MAX_TOKEN_LABEL_LEN};
use gitquarry_wire::without_contents;
use gitquarry_wire::{AuditNote, IDENTITY_SLOT, with_audit};
use serde::Deserialize;
use std::collections::BTreeSet;

/// Whoever core proxies the page for.
fn forwarded_account(headers: &HeaderMap) -> Option<TokenOwner> {
    Some(TokenOwner {
        username: forwarded_user(headers)?,
        uid: forwarded_user_uid(headers)?,
    })
}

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

async fn load_page_data(state: &crate::state::FederationState, user: &TokenOwner) -> anyhow::Result<PageData> {
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    // Only a hint on the form, checked again when a token is created: the page
    // must stay up without core, since it is where a token is revoked.
    let max_lifetime_days = match state.core.max_token_lifetime_days().await {
        Ok(days) => Some(days),
        Err(e) => {
            tracing::warn!(target: "gitquarry_federation::web::tokens", error = %without_contents(&e), "couldn't ask core for the longest token lifetime");
            None
        }
    };
    Ok(PageData {
        max_lifetime_days,
        tokens: domain::token::list_for_owner(backend, cipher, user)
            .await
            .context("listing the tokens")?,
        peers: access::list_all_peers(backend, cipher)
            .await
            .context("listing the peers")?,
        peer_credentials: domain::peer_credential::list(backend, cipher, &user.uid)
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
    user: &TokenOwner,
    message: Option<&str>,
    pending_secret: Option<&str>,
    refused: Option<&TokenForm>,
) -> Response {
    let locale = forwarded_locale(headers);
    match load_page_data(state, user).await {
        Ok(data) => no_store(render_page(
            &data,
            &forwarded_csrf(headers),
            message,
            pending_secret,
            refused,
            locale,
        )),
        Err(e) => {
            tracing::error!(target: "gitquarry_federation::web::tokens", error = %without_contents(&e), "couldn't read the token page");
            let body = format!(
                "{}<p>{}</p>",
                render_outcome(message, pending_secret, locale),
                escape_html(&t::unreadable(locale))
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
    let Some(user) = forwarded_account(&headers) else {
        return unauthorized();
    };
    tokens_page(&state, &headers, &user, None, None, None).await
}

/// What one of the page's forms sent. A refused one is given back to
/// [`render_page`], which never writes its secret into the page.
#[derive(Deserialize)]
pub struct TokenForm {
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
    let Some(user) = forwarded_account(&headers) else {
        return unauthorized();
    };

    let locale = forwarded_locale(&headers);
    let mut pending_secret = None;
    let mut refused = false;
    // What core writes in its audit trail; a token's under the names `gitquarry
    // federation token` gives the same actions.
    let mut done = None;
    let mut record = |action: &str, target: &str, detail: Option<String>| {
        done = Some(AuditNote {
            action: action.to_string(),
            target: target.to_string(),
            detail,
        });
    };
    let owner = || Some(format!("owner={}", user.username));
    let peer = form.peer.trim();
    let message = match form.action.as_str() {
        "create" => match create_token(&state, &user, &form, locale).await {
            Ok((uid, secret)) => {
                record("federation_token.create", uid.as_str(), owner());
                pending_secret = Some(secret);
                t::token_created(locale)
            }
            Err(e) => {
                refused = true;
                e
            }
        },
        // Core refused to confirm who asked, and says why itself: only the
        // form comes back.
        "redisplay" => {
            refused = true;
            String::new()
        }
        "revoke" => {
            let (note, message) = revoke_token(&state, &user, &form.uid, locale).await;
            done = note;
            message
        }
        "link_peer" => match link_peer(&state, &user.uid, &form, locale).await {
            Ok(()) => {
                record("peer_credential.link", peer, None);
                t::credential_linked(locale)
            }
            Err(e) => {
                refused = true;
                e
            }
        },
        "unlink_peer" => {
            let (unlinked, message) = unlink_peer(&state, &user.uid, peer, locale).await;
            if unlinked {
                record("peer_credential.unlink", peer, None);
            }
            message
        }
        other => gitquarry_i18n::shared::unknown_action(locale, other),
    };

    let page = tokens_page(
        &state,
        &headers,
        &user,
        Some(message.as_str()).filter(|m| !m.is_empty()),
        pending_secret.as_deref(),
        refused.then_some(&form),
    )
    .await;
    match &done {
        Some(note) => with_audit(page, note),
        None => page,
    }
}

/// What to audit, and what the user is told. The two part ways when
/// [`domain::token::revoke`] fails after its delete, or without knowing whether
/// it was done: a retry may find no token to report.
async fn revoke_token(
    state: &crate::state::FederationState,
    user: &TokenOwner,
    uid: &str,
    locale: Locale,
) -> (Option<AuditNote>, String) {
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    let revoked = domain::token::revoke(backend, cipher, user, uid).await;
    let note = domain::token::audit_note(backend, cipher, &user.username, uid, &revoked).await;
    let message = match &revoked {
        Ok(true) => t::token_revoked(locale),
        Ok(false) => t::no_such_token(locale),
        Err(e) => explain_in(locale, t::revoking_failed, e),
    };
    (note, message)
}

/// Whether the peer credential is gone, and what the user is told. Its delete
/// also passes over one that isn't there.
async fn unlink_peer(
    state: &crate::state::FederationState,
    user_uid: &gitquarry_wire::Uid,
    peer: &str,
    locale: Locale,
) -> (bool, String) {
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    let is_held = async || -> anyhow::Result<bool> {
        let held = domain::peer_credential::list(backend, cipher, user_uid).await?;
        Ok(held.iter().any(|(name, _)| name == peer))
    };
    // Unknown counts as held: an entry too many beats a change without one.
    let held = is_held().await.unwrap_or(true);
    match domain::peer_credential::delete(backend, cipher, user_uid, peer).await {
        Ok(()) => (held, t::credential_unlinked(locale)),
        Err(e) => {
            let gone = held && matches!(is_held().await, Ok(false));
            (gone, explain_in(locale, t::unlinking_failed, &e))
        }
    }
}

/// The checks `domain::peer_credential::set` makes are repeated here only to
/// word their refusal in the viewer's language.
async fn link_peer(
    state: &crate::state::FederationState,
    user_uid: &gitquarry_wire::Uid,
    form: &TokenForm,
    locale: Locale,
) -> Result<(), String> {
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    let (peer, secret, label) = (form.peer.trim(), form.secret.trim(), form.label.trim());
    if access::validate_peer_credential(secret, label).is_err() {
        return Err(t::invalid_credential(locale));
    }
    match access::get_peer(backend, cipher, peer).await {
        Ok(Some(_)) => {}
        Ok(None) => return Err(t::no_such_peer(locale, peer)),
        Err(e) => return Err(explain_in(locale, t::linking_failed, &e)),
    }
    domain::peer_credential::set(backend, cipher, user_uid, peer, secret, label)
        .await
        .map_err(|e| explain_in(locale, t::linking_failed, &e))
}

fn core_unavailable(error: &anyhow::Error, locale: Locale) -> String {
    tracing::error!(target: "gitquarry_federation::web::tokens", error = %without_contents(error), "core lookup failed while creating a token");
    t::core_unavailable(locale)
}

/// A blank field means the default; anything else must be a whole number of
/// days in `1..=max_days`. A value that fails to parse must not fall
/// back to "no expiry", which would mint an immortal credential from a typo.
fn requested_lifetime(raw: &str, max_days: u32, locale: Locale) -> Result<u32, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(DEFAULT_LIFETIME_DAYS.min(max_days));
    }
    raw.parse()
        .ok()
        .filter(|days| (1..=max_days).contains(days))
        .ok_or_else(|| t::bad_lifetime(locale, max_days))
}

/// Resolves every comma-separated repo name to a uid via core (a token
/// scopes itself by uid — see `entities::AccessToken::repos`'s own doc
/// comment) — existence-only, same as the single-binary predecessor's
/// `resolve_repo_name`: whether `username` can actually access it is a
/// live decision made at *use* time (`/_internal/authorize`), not gated
/// again here. Returns the token's uid and its secret.
async fn create_token(
    state: &crate::state::FederationState,
    user: &TokenOwner,
    form: &TokenForm,
    locale: Locale,
) -> Result<(gitquarry_wire::Uid, String), String> {
    let names: BTreeSet<&str> = form
        .repos
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect();
    if names.is_empty() {
        return Err(t::needs_a_repo(locale));
    }
    // Also bounds what one form costs core, which no rate limit does for a
    // single request.
    if names.len() > MAX_REPOS_PER_TOKEN {
        return Err(t::too_many_repos(locale, MAX_REPOS_PER_TOKEN));
    }
    // One call for the lifetime, two for each repo.
    let core_calls = 1 + 2 * names.len() as u32;
    if !state.rate_limiter.check_token_form(
        &user.username,
        core_calls,
        state.rate_limit_token_max,
        state.rate_limit_token_window,
    ) {
        return Err(t::too_many_tokens(locale));
    }
    let max_days = state
        .core
        .max_token_lifetime_days()
        .await
        .map_err(|e| core_unavailable(&e, locale))?;
    let expires_in_days = requested_lifetime(&form.expires_days, max_days, locale)?;
    let mut repos = BTreeSet::new();
    for name in names {
        // A repo the user couldn't use anyway reads exactly like one that
        // doesn't exist: this form must not confirm which names exist.
        let not_found = || t::repo_not_found(locale, name);
        let uid = match state.core.uid_for_name(name).await {
            Ok(Some(uid)) => uid,
            Ok(None) => return Err(not_found()),
            Err(e) => return Err(core_unavailable(&e, locale)),
        };
        match state.core.authorize(user, name, "reporter").await {
            Ok(true) => {
                repos.insert(uid);
            }
            Ok(false) => return Err(not_found()),
            Err(e) => return Err(core_unavailable(&e, locale)),
        }
    }
    let label = form.label.trim();
    if access::validate_token_label(label).is_err() {
        return Err(t::invalid_label(locale, MAX_TOKEN_LABEL_LEN));
    }
    let ceiling = domain::token::Ceiling {
        write: form.write == "on",
        merge: form.merge == "on",
    };
    match domain::token::create(
        state.backend.as_ref(),
        &state.cipher,
        user,
        label,
        repos,
        ceiling,
        Some(expires_in_days),
    )
    .await
    {
        Ok(Some((token, secret))) => Ok((token.uid, secret)),
        Ok(None) => Err(t::id_collision(locale)),
        Err(e) => Err(explain_in(locale, t::creating_failed, &e)),
    }
}

fn render_outcome(message: Option<&str>, pending_secret: Option<&str>, locale: Locale) -> String {
    let banner = message
        .map(|m| format!("<p class=\"flash\">{}</p>", escape_html(m)))
        .unwrap_or_default();
    let secret_banner = pending_secret
        .map(|s| {
            format!(
                "<section class=\"card card-pad settings-section\"><h3>{}</h3><p>{}</p>{}</section>",
                text(t::new_token_heading(locale)),
                text(t::shown_once(locale)),
                secret_field(s, locale)
            )
        })
        .unwrap_or_default();
    format!("{banner}{secret_banner}")
}

/// The markup of core's `webui::page_chrome::secret_field`, which this process
/// can't call: core frames this fragment with the styles and the script that
/// hide, show and copy it.
fn secret_field(value: &str, locale: Locale) -> String {
    format!(
        "<div class=\"secret\" data-secret><details><summary class=\"btn secondary\">\
         <span class=\"secret-show\">{show}</span><span class=\"secret-hide\">{hide}</span></summary>\
         <pre>{value}</pre></details><span class=\"secret-mask\" aria-hidden=\"true\">••••••••••••</span>\
         <button type=\"button\" class=\"btn secondary secret-copy\" data-secret-copy data-copied-label=\"{copied}\">{copy}</button></div>",
        show = text(gitquarry_i18n::shared::show_secret(locale)),
        hide = text(gitquarry_i18n::shared::hide_secret(locale)),
        value = escape_html(value),
        copied = text(gitquarry_i18n::shared::copied_label(locale)),
        copy = text(gitquarry_i18n::shared::copy_button(locale)),
    )
}

/// Same "`pub` unconditionally, the module gate is what actually matters"
/// reasoning as [`PageData`]'s own doc comment.
pub fn render_page(
    data: &PageData,
    csrf: &str,
    message: Option<&str>,
    pending_secret: Option<&str>,
    refused: Option<&TokenForm>,
    locale: Locale,
) -> String {
    let csrf = escape_html(csrf);
    let outcome = render_outcome(message, pending_secret, locale);
    let never = text(t::never(locale));
    let revoke = text(t::revoke_button(locale));
    let unlink = text(t::unlink_button(locale));

    let mut token_rows = String::new();
    if data.tokens.is_empty() {
        token_rows.push_str(&format!(
            "<tr><td colspan=\"7\"><em>{}</em></td></tr>",
            text(t::no_tokens(locale))
        ));
    }
    for token in &data.tokens {
        let scope = match (token.write, token.merge) {
            (false, false) => t::scope_read(locale),
            (true, false) => t::scope_write(locale),
            (false, true) => t::scope_merge(locale),
            (true, true) => t::scope_write_merge(locale),
        };
        let scope = match token.is_ownerless() {
            true => text(t::token_ownerless(locale)),
            false => text(scope),
        };
        token_rows.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{scope}</td><td>{}</td><td>{}</td><td>{}</td><td>\
             <form method=\"post\" class=\"inline-form\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
             <input type=\"hidden\" name=\"action\" value=\"revoke\">\
             <input type=\"hidden\" name=\"uid\" value=\"{}\">\
             <button type=\"submit\">{revoke}</button></form></td></tr>",
            escape_html(&token.label),
            token.repos.len(),
            escape_html(&token.created_at),
            token.expires_at.as_deref().unwrap_or(&never),
            token.last_used_at.as_deref().unwrap_or(&never),
            escape_html(token.uid.as_str()),
        ));
    }

    let mut credential_rows = String::new();
    if data.peer_credentials.is_empty() {
        credential_rows.push_str(&format!(
            "<tr><td colspan=\"4\"><em>{}</em></td></tr>",
            text(t::no_credentials(locale))
        ));
    }
    for (peer_name, credential) in &data.peer_credentials {
        let peer_name = escape_html(peer_name);
        credential_rows.push_str(&format!(
            "<tr><td>{peer_name}</td><td>{}</td><td>{}</td><td>\
             <form method=\"post\" class=\"inline-form\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
             <input type=\"hidden\" name=\"action\" value=\"unlink_peer\">\
             <input type=\"hidden\" name=\"peer\" value=\"{peer_name}\">\
             <button type=\"submit\">{unlink}</button></form></td></tr>",
            escape_html(&credential.label),
            escape_html(&credential.linked_at),
        ));
    }

    let link = refused.filter(|form| form.action == "link_peer");
    let create = refused.filter(|form| form.action != "link_peer");
    let typed = |form: Option<&TokenForm>, field: fn(&TokenForm) -> &str| {
        form.map(|form| format!(" value=\"{}\"", escape_html(field(form))))
            .unwrap_or_default()
    };
    let checked = |on: fn(&TokenForm) -> bool| if create.is_some_and(on) { " checked" } else { "" };

    let link_form = if data.peers.is_empty() {
        format!("<p class=\"muted\">{}</p>", text(t::no_peers(locale)))
    } else {
        let mut options = String::new();
        for peer in &data.peers {
            let name = escape_html(&peer.name);
            let selected = if link.is_some_and(|form| form.peer.trim() == peer.name) {
                " selected"
            } else {
                ""
            };
            options.push_str(&format!("<option value=\"{name}\"{selected}>{name}</option>"));
        }
        format!(
            "<section class=\"card card-pad settings-section\"><h3>{heading}</h3>\
             <form method=\"post\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
             <input type=\"hidden\" name=\"action\" value=\"link_peer\">\
             <div class=\"field\"><label for=\"credential-peer\">{peer}</label><select id=\"credential-peer\" name=\"peer\">{options}</select></div>\
             <div class=\"field\"><label for=\"credential-secret\">{secret}</label><input id=\"credential-secret\" type=\"password\" autocomplete=\"off\" name=\"secret\" size=\"50\"></div>\
             <div class=\"field\"><label for=\"credential-label\">{label}</label><input id=\"credential-label\" name=\"label\" size=\"40\"{typed_label}></div>\
             <button type=\"submit\">{button}</button></form></section>",
            typed_label = typed(link, |form| &form.label),
            heading = text(t::link_heading(locale)),
            peer = text(t::peer_header(locale)),
            secret = text(t::secret_field(locale)),
            label = text(t::label_header(locale)),
            button = text(t::link_button(locale)),
        )
    };

    let default_lifetime = DEFAULT_LIFETIME_DAYS.min(data.max_lifetime_days.unwrap_or(DEFAULT_LIFETIME_DAYS));
    let (expires_field, lifetime_max) = match data.max_lifetime_days {
        Some(max) => (
            t::expires_field_up_to(locale, max, default_lifetime),
            format!(" max=\"{max}\""),
        ),
        None => (t::expires_field(locale, default_lifetime), String::new()),
    };

    format!(
        "{outcome}\
         <section class=\"card card-pad settings-section\"><h3>{h_tokens}</h3>\
         <div class=\"table-scroll\"><table class=\"list\"><tr><th>{h_label}</th><th>{h_repos}</th><th>{h_scope}</th><th>{h_created}</th><th>{h_expires}</th><th>{h_last_used}</th><th></th></tr>{token_rows}</table></div></section>\
         <section class=\"card card-pad settings-section\"><h3>{h_create}</h3>\
         <form method=\"post\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <input type=\"hidden\" name=\"action\" value=\"create\">\
         <div class=\"field\"><label for=\"token-label\">{h_label}</label><input id=\"token-label\" name=\"label\" size=\"40\"{typed_label}></div>\
         <div class=\"field\"><label for=\"token-repos\">{repos_field}</label><input id=\"token-repos\" name=\"repos\" size=\"60\"{typed_repos}></div>\
         <p><label><input type=\"checkbox\" name=\"write\"{write_on}> {write_box}</label></p>\
         <p><label><input type=\"checkbox\" name=\"merge\"{merge_on}> {merge_box}</label></p>\
         <div class=\"field\"><label for=\"token-expires\">{expires_field}</label><input id=\"token-expires\" name=\"expires_days\" type=\"number\" min=\"1\"{lifetime_max}{typed_days}></div>\
         {IDENTITY_SLOT}\
         <button type=\"submit\">{create}</button></form></section>\
         <section class=\"card card-pad settings-section\"><h3>{h_credentials}</h3>\
         <div class=\"table-scroll\"><table class=\"list\"><tr><th>{h_peer}</th><th>{h_label}</th><th>{h_linked}</th><th></th></tr>{credential_rows}</table></div></section>\
         {link_form}",
        typed_label = typed(create, |form| &form.label),
        typed_repos = typed(create, |form| &form.repos),
        typed_days = typed(create, |form| &form.expires_days),
        write_on = checked(|form| form.write == "on"),
        merge_on = checked(|form| form.merge == "on"),
        h_tokens = text(t::tokens_heading(locale)),
        h_label = text(t::label_header(locale)),
        h_repos = text(t::repos_header(locale)),
        h_scope = text(t::scope_header(locale)),
        h_created = text(t::created_header(locale)),
        h_expires = text(t::expires_header(locale)),
        h_last_used = text(t::last_used_header(locale)),
        h_create = text(t::create_heading(locale)),
        repos_field = text(t::repos_field(locale)),
        write_box = text(t::write_box(locale)),
        merge_box = text(t::merge_box(locale)),
        expires_field = text(expires_field),
        create = text(t::create_button(locale)),
        h_credentials = text(t::credentials_heading(locale)),
        h_peer = text(t::peer_header(locale)),
        h_linked = text(t::linked_header(locale)),
    )
}

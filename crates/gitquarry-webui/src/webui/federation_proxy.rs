//! Outbound proxy routes to `gitquarry-federation`'s own loopback API
//! (`docs/federation-binary-split-concept.md` section 3A). Two shapes:
//!
//! - **Byte passthrough** (`/_api/*`): no session concerns at all — a
//!   `Bearer` token in `Authorization`, if any, rides straight through
//!   unchanged; federation resolves it itself.
//! - **Session-gated** (`/_peers`, `/_account/tokens`,
//!   `/_remote_pulls/comment`, and `/_remote_pulls/create` in
//!   [`super::remote_new_merge`]): core validates session + CSRF + whatever
//!   page-specific gate applies *before* ever forwarding anything, then
//!   asserts the result to federation via `X-Gitquarry-User`/
//!   `X-Gitquarry-User-Uid`/`X-Gitquarry-Csrf` — federation trusts these
//!   unconditionally (see `gitquarry-federation`'s own `web::session`
//!   module doc comment), since it has no session state of its own to
//!   validate against.
//!
//! A sister that ends the relationship through `/_federation/sister/end` is the
//! one public call that is audited, under the sister's name ([`end_by_sister`]).
//!
//! What an action on `/_peers` or `/_account/tokens` changed, only federation
//! knows; it says so in [`gitquarry_wire::AUDIT_HEADER`], which this side
//! records under the session's user and never relays. An action whose answer
//! never comes is recorded too, as `unconfirmed`, and so is a write of
//! `/_remote_pulls` that the peer itself never confirmed ([`write_on_peer`]).
//!
//! Every request also carries `X-Internal-Token`, matching
//! [`gitquarry_core::app::FederationLink::internal_token`] — federation's entire
//! router requires it (its own `web` module doc comment explains why: core
//! is the only legitimate caller of any route on that port).

use super::flash::{Flash, render_flash};
use super::guards::{by_what_is_stored_now, require_login};
use super::loopback_url::{self, LoopbackUrlError};
use super::{
    AppError, State_, account_settings_page, admin_header, csrf_field, effective_locale, federation_ui_active,
    layout_for_viewer, require_csrf, url_encode,
};
use crate::auth::web::{login, reauth};
use crate::settings::web::require_admin_or_federation_moderator;
use crate::validate::require_comment;
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_core::app::{AppContext, FederationLink};
use gitquarry_core::auth::entities::User;
use gitquarry_core::validate;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::{federation_peers, remote_pulls};
use gitquarry_wire::AuditNote;
use gitquarry_wire::ipc::{SignedRequestBuilderExt, json_error};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

const TOKENS_URL: &str = "/_account/tokens";
const PEERS_URL: &str = "/_peers";
const USER_HEADER: &str = "x-gitquarry-user";
const USER_UID_HEADER: &str = "x-gitquarry-user-uid";
const CSRF_HEADER: &str = "x-gitquarry-csrf";
/// The language federation words its page in: it has no session of its own to
/// resolve it from.
const LOCALE_HEADER: &str = "x-gitquarry-locale";
/// The client federation's `PeerRateLimiter` counts a public request
/// against — federation's own loopback bind never sees anything but *this*
/// process's address, since it's never reachable except through this proxy
/// (see this module's own doc comment). Always set here, never passed on
/// from the client: it is [`gitquarry_core::api::limits::client`], the key
/// core's own limits use, so a reverse proxy in front of core
/// (`trust_forwarded_for`) doesn't fold every caller into its one address
/// and an IPv6 host can't rotate through its /64.
const CLIENT_IP_HEADER: &str = "x-forwarded-for";
/// The first segment of every route [`proxy_public`] serves.
const PUBLIC_PREFIXES: [&str; 2] = ["_api", "_federation"];

/// How long an action on federation's pages may take. More than the ordinary
/// loopback timeout, because it may look up and call another instance, for up
/// to ten seconds each, besides what it reads and writes in the bucket.
const ACTION_TIMEOUT: Duration = Duration::from_secs(2 * 60);

pub(super) fn federation_unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "federation is not configured on this instance",
    )
        .into_response()
}

/// Headers that describe *this specific hop* (connection framing, the
/// original host) rather than the request/response payload — stripped both
/// ways so forwarding doesn't leak or corrupt them, same reasoning any
/// reverse proxy applies.
pub fn is_hop_by_hop(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection" | "host" | "content-length" | "transfer-encoding" | "keep-alive" | "upgrade"
    )
}

/// Federation's answer as the client gets it. What it says it did
/// ([`gitquarry_wire::AUDIT_HEADER`]) is dropped here: only
/// [`send_for_user`] and [`end_by_sister`] know for whom it was.
pub async fn send(
    federation: &FederationLink,
    method: reqwest::Method,
    url: reqwest::Url,
    extra_headers: &[(&str, String)],
    body: Bytes,
) -> Response {
    match exchange(federation, method, url, extra_headers, body, None).await {
        Ok((response, _note)) => response,
        Err(e) => unanswered(e),
    }
}

fn unanswered(e: reqwest::Error) -> Response {
    // The error names federation's loopback address, and `/_api/*`
    // answers anyone.
    tracing::warn!(target: "webui::federation_proxy", error = %format!("{:#}", anyhow::Error::new(e)), "couldn't reach gitquarry-federation");
    (StatusCode::BAD_GATEWAY, "federation is unreachable, try again later").into_response()
}

/// A request of the logged-in `username` to one of federation's own pages.
struct UserRequest {
    username: String,
    method: reqwest::Method,
    url: reqwest::Url,
    headers: Vec<(&'static str, String)>,
    body: Bytes,
    /// What the actions of this page may be called in the audit trail, so that
    /// a module can't write an entry about anything else.
    audited_as: &'static [&'static str],
    /// What it cost the user to confirm it, given back if federation never
    /// took the request.
    confirmed: reauth::Confirmed,
}

impl UserRequest {
    /// What the audit trail says of an action that got no answer: it may have
    /// been done or not. Named as federation names the rest of its kind, with
    /// what the user typed, which nothing has checked.
    fn unconfirmed(&self) -> AuditNote {
        let typed = |key: &str| {
            let value = form_urlencoded::parse(&self.body).find(|(name, _)| name == key)?.1;
            Some(auditable(&value)).filter(|value| !value.is_empty())
        };
        let action = typed("action").unwrap_or_default();
        let area = match action.as_str() {
            "link_peer" | "unlink_peer" => "peer_credential.",
            _ => self.audited_as.first().copied().unwrap_or_default(),
        };
        AuditNote {
            action: format!("{area}unconfirmed"),
            target: ["name", "uid", "peer", "label"]
                .into_iter()
                .find_map(typed)
                .unwrap_or_default(),
            detail: Some(format!("action={action}, {NO_ANSWER}")),
        }
    }
}

/// Why an action is recorded as `unconfirmed` when it was federation that left
/// it open.
const NO_ANSWER: &str = "no answer from federation";

/// What a user typed, as the audit trail keeps it when nothing has checked it.
fn auditable(typed: &str) -> String {
    typed.trim().chars().filter(|c| !c.is_control()).take(200).collect()
}

/// A write of `/_remote_pulls` that a user asks for.
pub(super) struct PeerWrite<'a, B> {
    /// The last segment of its route, and what its audit entry calls it.
    pub(super) action: &'static str,
    pub(super) peer: &'a str,
    pub(super) repo: &'a str,
    /// The merge request it is about, unless it opens one.
    pub(super) number: Option<u64>,
    pub(super) body: &'a B,
}

impl<B> PeerWrite<'_, B> {
    /// The target of its audit entries.
    pub(super) fn target(&self) -> String {
        let number = self.number.map(|number| format!("!{number}")).unwrap_or_default();
        format!("_remote/{}/{}{number}", auditable(self.peer), auditable(self.repo))
    }
}

/// [`send`], with what federation says it changed written to the audit trail
/// under the user who asked, or that it never said. To its end even if the
/// browser leaves, which would otherwise be a way to act without an entry.
async fn send_for_user(ctx: &Arc<AppContext>, request: UserRequest) -> anyhow::Result<Response> {
    let shutdown = ctx.shutdown.clone();
    let ctx = Arc::clone(ctx);
    shutdown
        .run_to_end(async move {
            let Some(federation) = &ctx.federation else {
                request.confirmed.give_back(&ctx).await;
                return federation_unavailable();
            };
            let acts = request.method == reqwest::Method::POST;
            let answer = exchange(
                federation,
                request.method.clone(),
                request.url.clone(),
                &request.headers,
                request.body.clone(),
                acts.then_some(ACTION_TIMEOUT),
            )
            .await;
            // Without a connection federation never got the request, and a 409 is
            // its door turning away another release ([`explained`]). An answer
            // without a note doesn't say as much: a link whose write failed may
            // have been stored.
            let untaken = match &answer {
                Ok((response, _note)) => response.status() == StatusCode::CONFLICT,
                Err(e) => e.is_connect(),
            };
            let (response, note) = match answer {
                Ok(answer) => answer,
                Err(e) => {
                    let note = (acts && !untaken).then(|| request.unconfirmed());
                    (unanswered(e), note)
                }
            };
            request.confirmed.give_back_if(&ctx, untaken).await;
            let Some(note) = note else {
                return response;
            };
            if !acts || !request.audited_as.iter().any(|area| note.action.starts_with(area)) {
                tracing::warn!(target: "webui::federation_proxy", action = note.action, "federation reported an action that isn't this page's, it is not in the audit trail");
                return response;
            }
            gitquarry_core::storage::audit::record(
                ctx.backend().as_ref(),
                &ctx.cipher,
                &request.username,
                &note.action,
                &note.target,
                note.detail,
            )
            .await;
            response
        })
        .await
}

/// Asks federation for `write`, made on the peer with the credential of `user`.
/// Waits for it as long as for any other action that calls a peer.
///
/// One that is done is the caller's to audit. One that may have been, because
/// the peer or federation didn't say, is recorded here as
/// `merge_request.unconfirmed`.
///
/// # Errors
///
/// Why it isn't known to be done, as federation worded it for the user; `None`
/// when it said nothing that can be read.
pub(super) async fn write_on_peer<T: DeserializeOwned>(
    ctx: &AppContext,
    federation: &FederationLink,
    user: &User,
    write: &PeerWrite<'_, impl Serialize>,
    locale: Locale,
) -> Result<T, Option<String>> {
    let refusal = match ask(federation, user, write, locale).await {
        Ok(done) => return Ok(done),
        Err(refusal) => refusal,
    };
    if let Some(open) = refusal.left_open_by {
        gitquarry_core::storage::audit::record(
            ctx.backend().as_ref(),
            &ctx.cipher,
            &user.username,
            "merge_request.unconfirmed",
            &write.target(),
            Some(format!("action={}, {open}", write.action)),
        )
        .await;
    }
    Err(refusal.message)
}

struct NotDone {
    message: Option<String>,
    /// Who didn't say whether it was done, for the audit trail; `None` if it
    /// wasn't.
    left_open_by: Option<&'static str>,
}

async fn ask<T: DeserializeOwned>(
    federation: &FederationLink,
    user: &User,
    write: &PeerWrite<'_, impl Serialize>,
    locale: Locale,
) -> Result<T, NotDone> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Answer<T> {
        Refused {
            error: String,
            #[serde(default)]
            unconfirmed: bool,
        },
        Done(T),
    }
    let action = write.action;
    let unanswered = |error: String, received: bool| {
        tracing::warn!(target: "webui::federation_proxy", action, error, "no answer to a write on a peer");
        NotDone {
            message: None,
            left_open_by: received.then_some(NO_ANSWER),
        }
    };
    let url = loopback_url::from_segments(&federation.base_url, &["_remote_pulls", action], &[])
        .map_err(|_| unanswered("invalid federation address".to_string(), false))?;
    let answer = async {
        let request = federation
            .http
            .post(url)
            .signed(&federation.internal_token)
            .header(USER_UID_HEADER, user.uid.as_str())
            .header(LOCALE_HEADER, locale.code())
            .timeout(ACTION_TIMEOUT)
            .json(write.body);
        request.send().await?.bytes().await
    };
    let answer = answer.await.map_err(|e| {
        // Without a connection federation never got the request.
        let received = !e.is_connect();
        unanswered(format!("{:#}", anyhow::Error::new(e)), received)
    })?;
    match serde_json::from_slice(&answer) {
        Ok(Answer::Done(done)) => Ok(done),
        Ok(Answer::Refused { error, unconfirmed }) => Err(NotDone {
            message: Some(error),
            left_open_by: unconfirmed.then_some("not confirmed by the peer"),
        }),
        Err(e) => Err(unanswered(e.to_string(), true)),
    }
}

/// `timeout` replaces the one of the link's client.
async fn exchange(
    federation: &FederationLink,
    method: reqwest::Method,
    url: reqwest::Url,
    extra_headers: &[(&str, String)],
    body: Bytes,
    timeout: Option<Duration>,
) -> reqwest::Result<(Response, Option<AuditNote>)> {
    let mut req = federation
        .http
        .request(method, url)
        .signed(&federation.internal_token)
        .body(body);
    for (name, value) in extra_headers {
        req = req.header(*name, value);
    }
    if let Some(timeout) = timeout {
        req = req.timeout(timeout);
    }
    let mut resp = req.send().await?;
    let note = gitquarry_wire::take_audit(resp.headers_mut());
    let status = resp.status();
    let mut builder = Response::builder().status(status.as_u16());
    for (name, value) in resp.headers() {
        if !is_hop_by_hop(name) {
            builder = builder.header(name, value);
        }
    }
    let bytes = resp.bytes().await.unwrap_or_default();
    let answer = builder
        .body(axum::body::Body::from(bytes))
        .unwrap_or_else(|_| (StatusCode::BAD_GATEWAY, "malformed response from federation").into_response());
    Ok((answer, note))
}

/// `/_federation/sister/end`. Federation checks the caller's secret and names
/// the sister in its report, so the entry's actor is `sister:<name>`. Waited for
/// like any other action, and to its end even if the sister stops waiting, which
/// would otherwise leave bans lifted here with no entry.
async fn end_by_sister(
    ctx: Arc<AppContext>,
    url: reqwest::Url,
    headers: Vec<(&'static str, String)>,
    body: Bytes,
) -> Response {
    let shutdown = ctx.shutdown.clone();
    let ended = shutdown
        .run_to_end(async move {
            let Some(federation) = &ctx.federation else {
                return federation_unavailable();
            };
            let post = reqwest::Method::POST;
            let (response, note) = match exchange(federation, post, url, &headers, body, Some(ACTION_TIMEOUT)).await {
                Ok(answer) => answer,
                Err(e) => return unanswered(e),
            };
            if let Some(note) = note.filter(|note| note.action == "peer.end_sister") {
                gitquarry_core::storage::audit::record(
                    ctx.backend().as_ref(),
                    &ctx.cipher,
                    &format!("sister:{}", note.target),
                    &note.action,
                    &note.target,
                    note.detail,
                )
                .await;
            }
            response
        })
        .await;
    ended.unwrap_or_else(|e| {
        tracing::error!(target: "webui::federation_proxy", error = %format!("{e:#}"), "a sister's ending didn't finish");
        StatusCode::INTERNAL_SERVER_ERROR.into_response()
    })
}

/// Forwards `Authorization` (a `Bearer` fine-grained token, if present) and
/// nothing else session-related — this group has no session concerns at
/// all, see this module's own doc comment.
pub fn passthrough_headers(headers: &HeaderMap) -> Vec<(&'static str, String)> {
    let mut out: Vec<(&'static str, String)> = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(|v| vec![("authorization", v.to_string())])
        .unwrap_or_default();
    out.extend(content_type_header(headers));
    out
}

/// The original request's `Content-Type`, forwarded verbatim whenever the
/// original body rides along unchanged too (every proxy here that doesn't
/// re-encode the body itself) — without this, a proxied
/// `application/x-www-form-urlencoded` POST arrives at federation with no
/// `Content-Type` at all, and axum's `Form` extractor there 415s on it.
pub fn content_type_header(headers: &HeaderMap) -> Vec<(&'static str, String)> {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| vec![("content-type", v.to_string())])
        .unwrap_or_default()
}

/// Same ceiling axum's `DefaultBodyLimit` puts on every extractor-read
/// body. These handlers take the raw `Request` instead, which that limit
/// never reaches, and `/_api/*` is open to anonymous callers — so without
/// this one request could make core buffer an arbitrarily large body.
const MAX_PROXIED_BODY_BYTES: usize = 2 * 1024 * 1024;

/// `Err` is a ready 413. A body that fails mid-stream for another reason
/// (client hung up) gets the same answer, since nobody is left to read it.
async fn capped_body(req: Request) -> Result<Bytes, Box<Response>> {
    axum::body::to_bytes(req.into_body(), MAX_PROXIED_BODY_BYTES)
        .await
        .map_err(|_| Box::new((StatusCode::PAYLOAD_TOO_LARGE, "request body too large").into_response()))
}

/// `page` with the form of `req` in memory, judged by what is stored once all of
/// it is in. The caller has checked the session already, so that nobody else's
/// body is read; `page` checks it again.
async fn once_its_form_is_in(
    ctx: Arc<AppContext>,
    req: Request,
    page: impl AsyncFnOnce(State_, Request) -> Result<Response, AppError>,
) -> Result<Response, AppError> {
    if req.method().is_safe() {
        return page(State(ctx), req).await;
    }
    let (parts, body) = req.into_parts();
    let body = match capped_body(Request::new(body)).await {
        Ok(body) => body,
        Err(resp) => return Ok(*resp),
    };
    let req = Request::from_parts(parts, body.into());
    by_what_is_stored_now(&ctx, page(State(Arc::clone(&ctx)), req)).await
}

pub(crate) async fn proxy_public(State(ctx): State_, req: Request) -> Response {
    let Some(federation) = &ctx.federation else {
        return federation_unavailable();
    };
    let method = req.method().clone();
    // The one proxy here whose path is the client's (the `/_api/repos/{*name}`
    // capture), forwarded from the raw URI with no normalizing layer in
    // front of the router: see `loopback_url` for what it could otherwise
    // reach behind core's own `X-Internal-Token`.
    let path = req.uri().path();
    let Some((prefix, tail)) = PUBLIC_PREFIXES.iter().find_map(|prefix| {
        Some((
            *prefix,
            path.strip_prefix('/')?.strip_prefix(prefix)?.strip_prefix('/')?,
        ))
    }) else {
        return LoopbackUrlError::Segment.into_response();
    };
    let url = match loopback_url::from_raw_tail(&federation.base_url, &[prefix], tail, req.uri().query()) {
        Ok(url) => url,
        Err(e) => return e.into_response(),
    };
    let mut headers = passthrough_headers(req.headers());
    headers.push((
        CLIENT_IP_HEADER,
        gitquarry_core::api::limits::client(&ctx, req.headers(), req.extensions()),
    ));
    let ends_sister = method == axum::http::Method::POST && (prefix, tail) == ("_federation", "sister/end");
    let body = match capped_body(req).await {
        Ok(body) => body,
        Err(resp) => return *resp,
    };
    let method = reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(reqwest::Method::GET);
    let answer = if ends_sister {
        end_by_sister(Arc::clone(&ctx), url, headers, body).await
    } else {
        send(federation, method, url, &headers, body).await
    };
    explained_to_a_program(answer)
}

/// `/_peers`: admin-or-`is_federation_moderator`-gated
/// (`docs/federation-binary-split-concept.md` section 6). Forwards
/// `X-Gitquarry-User` (audit/display only — federation never uses it for
/// an access decision, `/_peers` mutations don't touch per-repo
/// permissions) and `X-Gitquarry-Csrf` (so federation's rendered form
/// embeds a token core's own `require_csrf` will accept on the follow-up
/// POST).
///
/// Federation can't ask who is there, so what may give an instance access is
/// confirmed here ([`needs_confirmation`]), and what was typed for it goes no
/// further.
pub(crate) async fn proxy_peers(State(ctx): State_, req: Request) -> Result<Response, AppError> {
    if let Some(resp) = require_admin_or_federation_moderator(&ctx, req.headers(), PEERS_URL).await {
        return Ok(resp);
    }
    once_its_form_is_in(ctx, req, peers_page).await
}

async fn peers_page(State(ctx): State_, req: Request) -> Result<Response, AppError> {
    let headers = req.headers().clone();
    if let Some(resp) = require_admin_or_federation_moderator(&ctx, &headers, PEERS_URL).await {
        return Ok(resp);
    }
    let Some(federation) = &ctx.federation else {
        return Ok(federation_unavailable());
    };
    let username = login::current_user(&ctx, &headers)
        .await
        .map(|u| u.username)
        .unwrap_or_default();
    let mut extra = vec![
        (USER_HEADER, username.clone()),
        (CSRF_HEADER, session_csrf_value(&headers)),
        (LOCALE_HEADER, effective_locale(&ctx, &headers).await.code().to_string()),
    ];
    extra.extend(content_type_header(&headers));
    let method = reqwest::Method::from_bytes(req.method().as_str().as_bytes()).unwrap_or(reqwest::Method::GET);
    let mut body = match capped_body(req).await {
        Ok(body) => body,
        Err(resp) => return Ok(*resp),
    };
    require_proxied_csrf(&headers, &method, &body)?;
    let url = match loopback_url::from_segments(&federation.base_url, &["_peers"], &[]) {
        Ok(url) => url,
        Err(e) => return Ok(e.into_response()),
    };
    let mut confirmed = reauth::Confirmed::default();
    if let Some(action) = needs_confirmation(&body) {
        let locale = effective_locale(&ctx, &headers).await;
        let (attempt, rest) = split_reauth(&body);
        confirmed = match reauth::confirm_access_change(&ctx, &headers, &attempt, locale).await {
            Ok(confirmed) => confirmed,
            Err(message) => {
                let form = redisplay(&rest, &[("of", &action)], &PEER_FIELDS);
                let Some(answer) = shown_again(federation, url, &extra, form).await else {
                    return Err(AppError::flash_back(&headers, PEERS_URL, anyhow::anyhow!(message)));
                };
                let error = render_flash(Some(Flash::Err(&message)), locale);
                return Ok(refused(peers_frame(&ctx, &headers, answer, &error).await));
            }
        };
        body = rest;
    }
    let request = UserRequest {
        username,
        method,
        url,
        headers: extra,
        body,
        audited_as: &["peer."],
        confirmed,
    };
    let answer = send_for_user(&ctx, request).await?;
    Ok(peers_frame(&ctx, &headers, answer, "").await)
}

/// Federation's page of linked instances inside this site's, with `above` over
/// it and the control to confirm who is there where it asks for one.
async fn peers_frame(ctx: &AppContext, headers: &HeaderMap, answer: Response, above: &str) -> Response {
    let answer = explained(ctx, headers, answer).await;
    framed(answer, async |content| {
        let locale = effective_locale(ctx, headers).await;
        let control = reauth::Control::for_access_change(ctx, headers, PEERS_URL).await;
        let content = content
            .replacen(
                gitquarry_wire::IDENTITY_SLOT,
                &control.field("peer-reauth", locale).into_string(),
                1,
            )
            .replace(
                gitquarry_wire::IDENTITY_SLOT_INLINE,
                &control.inline(locale).into_string(),
            );
        layout_for_viewer(
            ctx,
            headers,
            "peers",
            &admin_header("peers", federation_ui_active(ctx), locale),
            &format!("{above}{content}"),
            &login::topnav(ctx, headers).await,
            locale,
        )
        .await
    })
    .await
}

/// The first `action` of `body` on `/_peers` that the user has to confirm, if
/// any: which of several federation reads is not for core to guess. That is all
/// but a ban, which can only cut an instance off. A rate limit may be raised as
/// well as lowered, and only federation knows which. Unlinking a sister, or
/// ending with one, also lifts the bans that came from it.
fn needs_confirmation(body: &Bytes) -> Option<String> {
    form_urlencoded::parse(body)
        .filter(|(key, _)| key == "action")
        .map(|(_, action)| action.into_owned())
        .find(|action| action != "ban_peer")
}

/// `/_account/tokens`: self-service, no username in the URL — always the
/// logged-in session's own tokens, same as every other `/_account/*`
/// section (see `crate::webui::account_settings_page`'s own doc comment).
/// Also forwards `X-Gitquarry-User-Uid` — federation's `PeerCredential`
/// storage is keyed by uid, not username (see `gitquarry-federation`'s own
/// `access::peer_tokens` doc comment).
///
/// Federation can't ask who is there, so creating a token is confirmed here,
/// as at `/_account/pat`, and what was typed for it goes no further.
pub(crate) async fn proxy_tokens(State(ctx): State_, req: Request) -> Result<Response, AppError> {
    if let Err(resp) = require_login(&ctx, req.headers(), TOKENS_URL).await {
        return Ok(*resp);
    }
    once_its_form_is_in(ctx, req, tokens_page).await
}

async fn tokens_page(State(ctx): State_, req: Request) -> Result<Response, AppError> {
    let headers = req.headers().clone();
    let user = match require_login(&ctx, &headers, TOKENS_URL).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    let Some(federation) = &ctx.federation else {
        return Ok(federation_unavailable());
    };
    let mut extra = vec![
        (USER_HEADER, user.username.clone()),
        (USER_UID_HEADER, user.uid.to_string()),
        (CSRF_HEADER, session_csrf_value(&headers)),
        (LOCALE_HEADER, effective_locale(&ctx, &headers).await.code().to_string()),
    ];
    extra.extend(content_type_header(&headers));
    let method = reqwest::Method::from_bytes(req.method().as_str().as_bytes()).unwrap_or(reqwest::Method::GET);
    let mut body = match capped_body(req).await {
        Ok(body) => body,
        Err(resp) => return Ok(*resp),
    };
    require_proxied_csrf(&headers, &method, &body)?;
    let url = match loopback_url::from_segments(&federation.base_url, &["_account", "tokens"], &[]) {
        Ok(url) => url,
        Err(e) => return Ok(e.into_response()),
    };
    let mut confirmed = reauth::Confirmed::default();
    if creates_token(&body) {
        let locale = effective_locale(&ctx, &headers).await;
        let (attempt, rest) = split_reauth(&body);
        confirmed = match reauth::confirm_credential_change(&ctx, &headers, &user, &attempt, locale).await {
            Ok(confirmed) => confirmed,
            Err(message) => {
                let form = redisplay(&rest, &[], &TOKEN_FIELDS);
                let Some(answer) = shown_again(federation, url, &extra, form).await else {
                    return Err(AppError::flash_back(&headers, TOKENS_URL, anyhow::anyhow!(message)));
                };
                let error = render_flash(Some(Flash::Err(&message)), locale);
                return Ok(refused(tokens_frame(&ctx, &headers, &user, answer, &error).await));
            }
        };
        body = rest;
    }
    let request = UserRequest {
        username: user.username.clone(),
        method,
        url,
        headers: extra,
        body,
        audited_as: &["federation_token.", "peer_credential."],
        confirmed,
    };
    let answer = send_for_user(&ctx, request).await?;
    Ok(tokens_frame(&ctx, &headers, &user, answer, "").await)
}

/// Federation's token page inside this site's, with `above` over it and the
/// control to confirm who is creating a token where it asks for one.
async fn tokens_frame(ctx: &AppContext, headers: &HeaderMap, user: &User, answer: Response, above: &str) -> Response {
    let answer = explained(ctx, headers, answer).await;
    framed(answer, async |content| {
        let locale = effective_locale(ctx, headers).await;
        let control = reauth::Control::of(ctx, headers, user, TOKENS_URL).await;
        let content = content.replacen(
            gitquarry_wire::IDENTITY_SLOT,
            &control.field("federation-token-reauth", locale).into_string(),
            1,
        );
        // XSS-SAFETY: the federation module escapes the fragments it answers.
        let content = maud::Html::from_already_escaped(format!("{above}{content}"));
        layout_for_viewer(
            ctx,
            headers,
            "tokens",
            "",
            &account_settings_page("tokens", content, federation_ui_active(ctx), locale).into_string(),
            &login::topnav(ctx, headers).await,
            locale,
        )
        .await
    })
    .await
}

/// Whether federation could take `body` for the creation of a token. Any
/// `action` counts: which of several it reads is not for core to guess.
fn creates_token(body: &Bytes) -> bool {
    form_urlencoded::parse(body).any(|(key, value)| key == "action" && value == "create")
}

/// The fields of a new token that are shown again when it is refused.
const TOKEN_FIELDS: [&str; 5] = ["label", "repos", "write", "merge", "expires_days"];
/// Those of the forms of `/_peers`.
const PEER_FIELDS: [&str; 5] = ["name", "web_base_url", "git_base_url", "access_level", "rate_limit"];

/// The `kept` fields of `body`, and `also`, under an action that only shows them
/// again. Named one by one, so that neither an `action` that changes something
/// nor anything secret goes along.
fn redisplay(body: &Bytes, also: &[(&str, &str)], kept: &[&str]) -> Bytes {
    let mut form = form_urlencoded::Serializer::new(String::new());
    form.append_pair("action", "redisplay").extend_pairs(also);
    for (key, value) in form_urlencoded::parse(body) {
        if kept.contains(&&*key) {
            form.append_pair(&key, &value);
        }
    }
    form.finish().into()
}

/// Federation's page over `form`, which [`redisplay`] made. `None` if it doesn't
/// answer with one.
async fn shown_again(
    federation: &FederationLink,
    url: reqwest::Url,
    headers: &[(&str, String)],
    form: Bytes,
) -> Option<Response> {
    let answer = send(federation, reqwest::Method::POST, url, headers, form).await;
    (answer.status().is_success() && is_html(&answer)).then_some(answer)
}

/// `page`, which shows why a change wasn't made, answered as the refusal it is.
fn refused(mut page: Response) -> Response {
    *page.status_mut() = StatusCode::BAD_REQUEST;
    page
}

/// What was typed to confirm who is there, and the form without it.
fn split_reauth(body: &Bytes) -> (String, Bytes) {
    let mut attempt = String::new();
    let mut rest = form_urlencoded::Serializer::new(String::new());
    for (key, value) in form_urlencoded::parse(body) {
        if key == "reauth" {
            attempt = value.into_owned();
        } else {
            rest.append_pair(&key, &value);
        }
    }
    (attempt, rest.finish().into())
}

fn is_html(answer: &Response) -> bool {
    answer
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/html"))
}

/// `answer`, or why there is none when the module refused the call for being of
/// another release ([`gitquarry_wire::ipc::require_internal_token`]), which it
/// says as JSON meant for a program. None of its pages answers a 409 itself.
async fn explained(ctx: &AppContext, headers: &HeaderMap, answer: Response) -> Response {
    if answer.status() != StatusCode::CONFLICT {
        return answer;
    }
    let locale = effective_locale(ctx, headers).await;
    let message = federation_peers::module_of_another_release(locale);
    let page = axum::response::Html(render_flash(Some(Flash::Err(&message)), locale));
    (StatusCode::SERVICE_UNAVAILABLE, page).into_response()
}

/// [`explained`] for `/_api/*` and `/_federation/*`, whose callers are other
/// instances and scripts: what the module says of its release is meant for this
/// server. None of these routes answers a 409 itself either.
fn explained_to_a_program(answer: Response) -> Response {
    if answer.status() != StatusCode::CONFLICT {
        return answer;
    }
    let message = federation_peers::module_of_another_release(Locale::En);
    json_error(StatusCode::SERVICE_UNAVAILABLE, &message)
}

/// Federation's own pages are only their content: it knows nothing of the
/// session's theme, language or menus, nor of this server's stylesheet. Its
/// HTML goes inside this site's page; status and headers stay, and anything
/// that isn't HTML passes unchanged.
async fn framed(answer: Response, page: impl AsyncFnOnce(&str) -> String) -> Response {
    if !is_html(&answer) {
        return answer;
    }
    let (parts, body) = answer.into_parts();
    let Ok(content) = axum::body::to_bytes(body, usize::MAX).await else {
        return (StatusCode::BAD_GATEWAY, "malformed response from federation").into_response();
    };
    (parts, page(&String::from_utf8_lossy(&content)).await).into_response()
}

#[derive(Deserialize)]
pub(crate) struct RemoteCommentForm {
    #[serde(default)]
    csrf: String,
    peer: String,
    repo: String,
    number: u64,
    #[serde(default)]
    body: String,
}

/// `POST /_remote_pulls/comment`: logged-in-only (same as before the
/// split), CSRF-checked *here* since federation has no session state to
/// validate a submitted token against — only core's own session cookie
/// can do that. Goes back to the merge request, with the reason if the comment
/// wasn't taken. An account over its rate of merge request views and comments
/// gets a 429.
pub(crate) async fn proxy_remote_comment(
    State(ctx): State_,
    headers: HeaderMap,
    axum::extract::Form(form): axum::extract::Form<RemoteCommentForm>,
) -> Result<Response, AppError> {
    let user = match require_login(&ctx, &headers, "/_peers").await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let Some(federation) = &ctx.federation else {
        return Ok(federation_unavailable());
    };
    // With the visits of `/_remote`: a comment costs the peer a request too,
    // and may name any repo or number. Before anything of the form is looked
    // at, so that being refused tells nothing about it.
    if !ctx.remote_merges_rate_limiter.check_authenticated(&user.username) {
        return Ok(AppError::over_rate_limit(effective_locale(&ctx, &headers).await));
    }
    let locale = effective_locale(&ctx, &headers).await;
    let merge = format!(
        "/_remote/{}/{}?view=merge&number={}",
        url_encode(&form.peer),
        url_encode(&form.repo),
        form.number
    );
    // The peer refuses it too, but without saying why.
    let text = validate::normalize_newlines(&form.body);
    let text = validate::trim_blank_lines(&text);
    require_comment(text, locale)
        .and_then(|()| validate::validate_text_body(text))
        .map_err(|e| AppError::flash_back(&headers, &merge, e))?;
    #[derive(Deserialize)]
    struct Commented {
        #[allow(dead_code)]
        ok: bool,
    }
    let comment = serde_json::json!({
        "peer": form.peer, "repo": form.repo, "number": form.number, "body": text,
    });
    let write = PeerWrite {
        action: "comment",
        peer: &form.peer,
        repo: &form.repo,
        number: Some(form.number),
        body: &comment,
    };
    write_on_peer::<Commented>(&ctx, federation, &user, &write, locale)
        .await
        .map_err(|refusal| {
            let refusal = refusal.unwrap_or_else(|| remote_pulls::comment_unconfirmed(locale));
            AppError::flash_back(&headers, &merge, anyhow::anyhow!(refusal))
        })?;
    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &user.username,
        "merge_request.comment",
        &write.target(),
        None,
    )
    .await;
    Ok(Redirect::to(&merge).into_response())
}

/// The `csrf` field of a proxied `application/x-www-form-urlencoded` body,
/// read out of the already-buffered bytes so the body itself still rides
/// through to federation byte-for-byte (unlike
/// [`proxy_remote_comment`], which re-encodes and can afford axum's `Form`
/// extractor). Empty string when absent, which [`require_csrf`] rejects.
pub fn proxied_csrf(body: &Bytes) -> String {
    form_urlencoded::parse(body)
        .find(|(key, _)| key == "csrf")
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default()
}

/// Rejects a proxied mutation whose `csrf` field doesn't match this
/// request's own session cookie. Federation renders the token into its own
/// forms ([`session_csrf_value`]) but never validates it — it has no
/// session state to validate against, so this side has to, on the way back
/// in. A non-POST is left alone: these proxies' GET half only renders a
/// page.
fn require_proxied_csrf(headers: &HeaderMap, method: &reqwest::Method, body: &Bytes) -> Result<(), AppError> {
    if method != reqwest::Method::POST {
        return Ok(());
    }
    require_csrf(headers, &proxied_csrf(body))
}

pub fn session_csrf_value(headers: &HeaderMap) -> String {
    // `csrf_field` renders a whole `<input>` element; the raw value is the
    // only part federation needs to embed in its own rendered forms.
    let field = csrf_field(headers);
    field
        .split("value=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap_or_default()
        .to_string()
}

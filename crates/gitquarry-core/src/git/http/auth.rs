//! Who a smart-HTTP or LFS request comes from, what it may do, and how it is refused.

use super::route::Kind;
use crate::app::{AppContext, Attempt};
use crate::auth::access;
use crate::auth::entities::{Permission, User};
use crate::storage::entities::Visibility;
use crate::storage::uid::Uid;
use anyhow::{Context, Result};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;

/// What the anonymous rate limiter counts against: the socket address, or
/// — only when the instance says a proxy owns the header
/// ([`AppContext::trust_forwarded_for`]) — the last `X-Forwarded-For` hop.
///
/// Behind a reverse proxy the socket address is the proxy's, so every
/// anonymous client in the world shares one bucket and one of them can
/// spend it for everybody. Trusting the header without a proxy that
/// overwrites it is the opposite failure: each request picks its own
/// bucket, and the limit stops existing. Neither is safe to guess, hence
/// the setting.
pub(crate) fn client_key(ctx: &AppContext, headers: &HeaderMap, socket_ip: std::net::IpAddr) -> String {
    if !ctx.trust_forwarded_for {
        return socket_ip.to_string();
    }
    headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        // The last entry, because it is the one the trusted proxy appended
        // from its own socket; everything before it arrived in the client's
        // request and is whatever the client chose to send.
        .and_then(|v| v.rsplit(',').next())
        .map(str::trim)
        .filter(|hop| !hop.is_empty())
        .map_or_else(|| socket_ip.to_string(), str::to_string)
}

#[derive(Debug)]
pub(super) enum Authz {
    Allowed(Option<String>),
    Denied(Denial),
}

/// Why `authorize()` refused a request — carried as a
/// plain reason, not a pre-built [`Response`], so each caller can render it
/// in whatever shape its own protocol expects: plain-text + a bare status
/// for git-smart-HTTP (git doesn't parse the body), a
/// `application/vnd.git-lfs+json` `{"message": "..."}` envelope for the LFS
/// endpoints (its spec expects exactly that shape on every error response,
/// not just inside a 200 batch reply's per-object `error` fields — see
/// [`denial_response`](crate::git::lfs::denial_response)).
#[derive(Debug)]
pub(in crate::git) enum Denial {
    Unauthorized,
    /// The caller can see the repo but not do this to it.
    Forbidden,
    /// The caller is known and can't see the repo, or there is none.
    NotFound,
    /// [`crate::app::LoginAttempts::begin`] refused the password attempt, or
    /// [`crate::app::GitRateLimiter::token_guesses_spent`] the token, before
    /// checking it.
    TooManyAttempts,
    /// The password matched, but the account has two-factor authentication
    /// on, and Basic auth has no way to carry the second factor.
    NeedsToken,
    /// The credential is a federation token and federation can't say whether
    /// it is a good one.
    Unavailable,
}

impl Denial {
    /// git-smart-HTTP's own rendering — unchanged from before this type
    /// existed, just moved out of `authorize()` so it's no longer the only
    /// possible shape a denial can take.
    pub(super) fn into_git_response(self) -> Response {
        match self {
            Denial::Unauthorized => unauthorized(),
            Denial::Forbidden => forbidden(),
            Denial::NotFound => (StatusCode::NOT_FOUND, "repository not found").into_response(),
            Denial::TooManyAttempts => too_many_requests(),
            Denial::NeedsToken => unauthorized_with(NEEDS_TOKEN),
            Denial::Unavailable => (StatusCode::SERVICE_UNAVAILABLE, TOKEN_UNCHECKED).into_response(),
        }
    }

    pub(super) fn into_response_for(self, kind: Kind) -> Response {
        match kind {
            Kind::InfoRefs | Kind::UploadPack | Kind::ReceivePack => self.into_git_response(),
            Kind::LfsBatch | Kind::LfsObject | Kind::LfsLocks | Kind::LfsLocksVerify | Kind::LfsLockUnlock => {
                crate::git::lfs::denial_response(self)
            }
        }
    }
}

/// Same gate `ssh.rs` applies, just over HTTP Basic instead of a pubkey: a
/// `Public` or `Unlisted` repo's read side stays reachable with no
/// credentials at all (matching the web UI's anonymous browsing); everything
/// else — any write (a push, or an LFS upload), or reading a `Limited`/
/// `Private` repo — needs
/// either a valid `username`/`password_hash` pair (the same credential the
/// web login form uses, refused for an account with two-factor
/// authentication on — see [`Denial::NeedsToken`]) or a fine-grained token (federation layer 4,
/// `docs/federation-concept.md`'s "Capa 4") naming this exact repo — and at
/// least `required` either way.
///
/// The token path needs `ctx.federation` configured (`AccessToken` storage
/// moved to `gitquarry-federation` — `docs/federation-binary-split-concept.md`
/// section 2): without it, a token-shaped `username` just falls through to
/// the password path and fails there, same as before federation existed at
/// all.
pub(super) async fn authorize(
    ctx: &AppContext,
    headers: &HeaderMap,
    client: &str,
    name: &str,
    repo_uid: &Uid,
    visibility: Visibility,
    required: Permission,
) -> Result<Authz> {
    if required == Permission::Reporter && visibility.is_readable_by_link() {
        return Ok(Authz::Allowed(None));
    }
    let credential = match authenticate(ctx, headers, client, repo_uid).await? {
        Ok(credential) => credential,
        Err(denial) => return Ok(Authz::Denied(denial)),
    };
    let (username, perm) = match credential {
        Credential::Password(user) => {
            let perm = access::effective_permission_for_user(ctx.backend().as_ref(), &ctx.cipher, &user, name).await?;
            (user.username, perm)
        }
        Credential::Token { username, write } => {
            let Some(user) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, &username)
                .await?
                .0
            else {
                return Ok(Authz::Denied(Denial::Forbidden));
            };
            let mut perm =
                access::effective_permission_for_user(ctx.backend().as_ref(), &ctx.cipher, &user, name).await?;
            // `write: false` caps at read-only regardless of the owner's
            // real tier — never higher just because the token happens to
            // belong to an admin. `write: true` is capped only at the
            // owner's own real permission, never artificially raised.
            if !write {
                perm = perm.map(|p| p.min(Permission::Reporter));
            }
            (username, perm)
        }
        Credential::Pat { username, ceiling } => {
            let Some(user) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, &username)
                .await?
                .0
            else {
                return Ok(Authz::Denied(Denial::Forbidden));
            };
            // Same "never exceed the owner's real permission" capping as
            // `Token` above — here the cap is the token's own per-repo
            // `Permission` ceiling instead of a plain read/write bool.
            let perm = access::effective_permission_for_user(ctx.backend().as_ref(), &ctx.cipher, &user, name)
                .await?
                .map(|p| p.min(ceiling));
            (username, perm)
        }
    };
    match perm {
        Some(p) if p >= required => Ok(Authz::Allowed(Some(username))),
        Some(p) if p >= Permission::Reporter => Ok(Authz::Denied(Denial::Forbidden)),
        // Anyone can already see that a repo readable by link exists.
        _ if visibility.is_readable_by_link() => Ok(Authz::Denied(Denial::Forbidden)),
        _ => Ok(Authz::Denied(Denial::NotFound)),
    }
}

pub(super) enum Credential {
    Password(Box<User>),
    Token { username: String, write: bool },
    Pat { username: String, ceiling: Permission },
}

pub(super) fn basic_credentials(headers: &HeaderMap) -> Option<(String, String)> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let encoded = value.strip_prefix("Basic ")?;
    let decoded = BASE64.decode(encoded).ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let (user, pass) = text.split_once(':')?;
    Some((user.to_string(), pass.to_string()))
}

/// The username GitHub's convention puts next to a token, which GitQuarry's own
/// mirrors send too. It names nobody. An account can still be called this: whose
/// a token is comes from the token, and the account's password isn't
/// [shaped like one](is_token), so neither passes for the other.
const ANY_OWNER: &str = "x-access-token";

/// A secret sent where a token may be, and whose it has to be.
#[derive(Clone, Copy)]
struct Presented<'a> {
    secret: &'a str,
    /// The username typed next to a token sent as the password, compared as
    /// it is: usernames are case-sensitive. `None` for a token sent as the
    /// username or next to [`ANY_OWNER`], which name nobody.
    owner: Option<&'a str>,
}

impl Presented<'_> {
    fn belongs_to(self, username: &str) -> bool {
        self.owner.is_none_or(|owner| owner == username)
    }
}

/// Whether `secret` has the shape of a token this server could take, so that
/// it is checked as one and never as a password. A federation token is one
/// only while there is a federation to ask.
fn is_token(ctx: &AppContext, secret: &str) -> bool {
    crate::api::auth::well_formed_secret(secret)
        || (ctx.federation.is_some() && crate::auth::federation_token::is_token_shaped(secret))
}

/// Resolves whichever credential `git clone`/`push` sent as HTTP Basic auth.
/// A token is taken as the username (GitHub's own `https://<token>@host/...`
/// convention, where the password is unused, often empty or a placeholder) or
/// as the password next to its owner's username, what git's credential prompt
/// and most forges ask for, or next to [`ANY_OWNER`]. Whose the token is comes
/// from the token alone: with anyone else's username it is refused as an unknown one is. A password that
/// isn't [shaped like a token](is_token) is never looked up as one, nor
/// sent to federation.
///
/// A local personal access token (`gqpat_...`, resolved entirely within core,
/// no federation dependency) is tried first, then a federation-issued fine-grained token
/// via `POST /_internal-out/tokens/resolve` on `ctx.federation` if
/// configured; falling through to the plain username/password path covers
/// every existing local-password client unchanged. That fallback is
/// rate-limited per submitted username and per `client` via
/// [`crate::app::LoginAttempts`], the same gate the web login form applies,
/// decided before Argon2 even runs so a refused attempt costs nothing.
///
/// Either field shaped like a token never gets there: a wrong, expired or
/// out-of-scope token is no guessed password, and counting it as one would
/// refuse the passwords sent from the same address. Guessing one is capped per
/// `client` by [`crate::app::GitRateLimiter::token_guesses_spent`] instead, and
/// past that cap no token is looked up, a good one included, so that the answer
/// never says which guess was right.
pub(super) async fn authenticate(
    ctx: &AppContext,
    headers: &HeaderMap,
    client: &str,
    repo_uid: &Uid,
) -> Result<Result<Credential, Denial>> {
    let Some((username, password)) = basic_credentials(headers) else {
        return Ok(Err(Denial::Unauthorized));
    };
    let presented = if !is_token(ctx, &username) && is_token(ctx, &password) {
        Presented {
            secret: &password,
            owner: Some(username.as_str()).filter(|&name| name != ANY_OWNER),
        }
    } else {
        Presented {
            secret: &username,
            owner: None,
        }
    };
    let is_local_token = crate::api::auth::well_formed_secret(presented.secret);
    let is_token = is_token(ctx, presented.secret);
    if is_token && ctx.git_rate_limiter.token_guesses_spent(client) {
        return Ok(Err(Denial::TooManyAttempts));
    }
    if let Some(cred) = resolve_local_pat(ctx, presented, repo_uid).await? {
        return Ok(Ok(cred));
    }
    if let Some(federation) = ctx.federation.as_ref().filter(|_| !is_local_token) {
        match crate::auth::federation_token::resolve_token(federation, presented.secret, repo_uid).await {
            Ok(outcome) => {
                if outcome.ok
                    && let Some(resolved_username) = outcome.username
                    && presented.belongs_to(&resolved_username)
                {
                    return Ok(Ok(Credential::Token {
                        username: resolved_username,
                        write: outcome.write.unwrap_or(false),
                    }));
                }
            }
            Err(e) => {
                tracing::warn!(target: "gitquarry::http", error = %format!("{e:#}"), "couldn't ask federation about a git credential");
                // Tried as a password it would count against the client, and
                // the 401 would make git forget a token that may be good.
                // Anything else is a username: passwords don't need federation.
                if is_token {
                    return Ok(Err(Denial::Unavailable));
                }
            }
        }
    }
    if is_token {
        ctx.git_rate_limiter.count_refused_token(client);
        return Ok(Err(Denial::Unauthorized));
    }
    match ctx.login_attempts.begin(Some(client), &username) {
        Attempt::After(wait) => tokio::time::sleep(wait).await,
        Attempt::Refused => return Ok(Err(Denial::TooManyAttempts)),
    }
    let user = access::get_user(ctx.backend().as_ref(), &ctx.cipher, &username)
        .await?
        .0;
    let hash = user.as_ref().and_then(|u| u.password_hash.as_deref());
    if !crate::auth::password::verify_or_dummy(&password, hash).await {
        return Ok(Err(Denial::Unauthorized));
    }
    let user = user.context("a password matched for a user that wasn't loaded")?;
    ctx.login_attempts.succeeded(Some(client), &username);
    // Otherwise a leaked password alone would clone and push what the web
    // login guards with the second factor.
    if user.totp_enabled {
        return Ok(Err(Denial::NeedsToken));
    }
    Ok(Ok(Credential::Password(Box::new(user))))
}

/// Tries what Basic auth presented as a local personal access token secret —
/// recognizable by its `gqpat_` prefix, so a real password or a real
/// federation token never even reaches the hash lookup below. `None` on any
/// mismatch (wrong prefix, unknown/expired secret, an API token,
/// `repo_uid` outside the token's `scopes`, or another user's token) —
/// deliberately not distinguished from "not a PAT at all": the caller answers
/// every one of them alike.
async fn resolve_local_pat(ctx: &AppContext, presented: Presented<'_>, repo_uid: &Uid) -> Result<Option<Credential>> {
    if !presented.secret.starts_with("gqpat_") {
        return Ok(None);
    }
    let Some(token) = access::resolve_by_secret(ctx.backend().as_ref(), &ctx.cipher, presented.secret).await? else {
        return Ok(None);
    };
    // An API token is never a git credential (decision #144), so it is
    // refused like any other secret that isn't one.
    if token.api.is_some() {
        return Ok(None);
    }
    let Some(&ceiling) = token.scopes.get(repo_uid) else {
        return Ok(None);
    };
    let Some(user) = access::resolve_user_uid(ctx.backend().as_ref(), &ctx.cipher, &token.owner_uid).await? else {
        return Ok(None);
    };
    if !presented.belongs_to(&user.username) {
        return Ok(None);
    }
    access::touch_pat_last_used(ctx.backend().as_ref(), &ctx.cipher, &token).await;
    Ok(Some(Credential::Pat {
        username: user.username,
        ceiling,
    }))
}

/// What git shows the user when [`Denial::NeedsToken`] refuses a password.
pub(in crate::git) const NEEDS_TOKEN: &str =
    "this account uses two-factor authentication: sign in with a personal access token instead of the password";

/// What git shows the user when [`Denial::Unavailable`] refuses a token.
pub(in crate::git) const TOKEN_UNCHECKED: &str = "the token can't be checked right now, try again later";

fn unauthorized() -> Response {
    unauthorized_with("credentials required")
}

fn unauthorized_with(message: &'static str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Basic realm=\"gitquarry\"")],
        message,
    )
        .into_response()
}

fn forbidden() -> Response {
    (StatusCode::FORBIDDEN, "no permission").into_response()
}

pub(super) fn too_many_requests() -> Response {
    (StatusCode::TOO_MANY_REQUESTS, "rate limit exceeded, slow down").into_response()
}

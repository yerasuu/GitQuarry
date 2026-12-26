//! Who a smart-HTTP or LFS request comes from, what it may do, and how it is refused.

use super::route::Kind;
use crate::app::{AppContext, Attempt};
use crate::auth::access;
use crate::auth::entities::{Permission, PersonalAccessToken, User};
use crate::crypto::Cipher;
use crate::storage::entities::{RepoConfig, Visibility};
use crate::storage::uid::Uid;
use crate::storage::{Backend, settings};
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

pub(super) enum Authz {
    /// `None` for a read that needs no credential, whether or not one was sent.
    Allowed(Option<Caller>),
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
    let caller = match authenticate(ctx, headers, client, repo_uid).await? {
        Ok(caller) => caller,
        Err(denial) => return Ok(Authz::Denied(denial)),
    };
    let perm = caller.permission_on(ctx.backend().as_ref(), &ctx.cipher, name).await?;
    Ok(match refusal(perm, required, visibility) {
        None => Authz::Allowed(Some(caller)),
        Some(denial) => Authz::Denied(denial),
    })
}

fn refusal(held: Option<Permission>, required: Permission, visibility: Visibility) -> Option<Denial> {
    match held {
        Some(p) if p >= required => None,
        Some(p) if p >= Permission::Reporter => Some(Denial::Forbidden),
        // Anyone can already see that a repo readable by link exists.
        _ if visibility.is_readable_by_link() => Some(Denial::Forbidden),
        _ => Some(Denial::NotFound),
    }
}

/// [`authorize`] once more for a write whose body is in: by the credential,
/// the account, the grants and the repo stored now, past every cache. The
/// sender decides how long a body takes, and what let `caller` through may have
/// been taken away meanwhile. Neither the password nor a rate limit is checked
/// again.
///
/// Returns the repo's config, for what else the write depends on.
pub(super) async fn still_authorized(
    ctx: &AppContext,
    caller: &Caller,
    repo_uid: &Uid,
    required: Permission,
) -> Result<Result<RepoConfig, Denial>> {
    let backend = ctx.latest_backend();
    let caller = match caller.as_stored_in(ctx, backend.as_ref(), repo_uid).await? {
        Ok(caller) => caller,
        Err(denial) => return Ok(Err(denial)),
    };
    let config = settings::find_repo_config(backend.as_ref(), repo_uid.as_str(), &ctx.cipher).await?;
    let Some((config, _etag)) = config.filter(|(config, _etag)| config.deleted_at.is_none()) else {
        return Ok(Err(Denial::NotFound));
    };
    // By the name it has now: a repo renamed meanwhile is still the same one.
    let perm = caller
        .permission_on(backend.as_ref(), &ctx.cipher, &config.full_name)
        .await?;
    Ok(match refusal(perm, required, config.visibility) {
        None => Ok(config),
        Some(denial) => Err(denial),
    })
}

/// Who sent a request, and what they proved it with.
pub(super) struct Caller {
    user: Box<User>,
    proof: Proof,
}

enum Proof {
    Password,
    FederationToken {
        secret: String,
        write: bool,
    },
    Pat {
        token: Box<PersonalAccessToken>,
        ceiling: Permission,
    },
}

impl Caller {
    pub(super) fn username(&self) -> &str {
        &self.user.username
    }

    pub(super) fn into_username(self) -> String {
        self.user.username
    }

    /// The user's own permission on the repo called `name`, capped at what the
    /// token gives: never higher just because it happens to belong to an admin.
    async fn permission_on(&self, backend: &dyn Backend, cipher: &Cipher, name: &str) -> Result<Option<Permission>> {
        let held = access::effective_permission_for_user(backend, cipher, &self.user, name).await?;
        Ok(match &self.proof {
            Proof::Password | Proof::FederationToken { write: true, .. } => held,
            Proof::FederationToken { write: false, .. } => held.map(|p| p.min(Permission::Reporter)),
            Proof::Pat { ceiling, .. } => held.map(|p| p.min(*ceiling)),
        })
    }

    /// This caller by the account and the token `backend` has, or why they are
    /// no longer let in.
    async fn as_stored_in(
        &self,
        ctx: &AppContext,
        backend: &dyn Backend,
        repo_uid: &Uid,
    ) -> Result<Result<Caller, Denial>> {
        let (user, _etag) = access::get_user(backend, &ctx.cipher, &self.user.username).await?;
        // Not whoever has taken the name since.
        let Some(user) = user.filter(|user| user.uid == self.user.uid) else {
            return Ok(Err(Denial::Unauthorized));
        };
        let proof = match &self.proof {
            Proof::Password if user.password_hash != self.user.password_hash => None,
            Proof::Password if user.totp_enabled => return Ok(Err(Denial::NeedsToken)),
            Proof::Password => Some(Proof::Password),
            Proof::FederationToken { secret, .. } => {
                let Some(federation) = &ctx.federation else {
                    return Ok(Err(Denial::Unauthorized));
                };
                match crate::auth::federation_token::resolve_token(federation, secret, repo_uid).await {
                    Ok(now) => {
                        (now.ok && now.username.as_ref() == Some(&user.username)).then(|| Proof::FederationToken {
                            secret: secret.clone(),
                            write: now.write.unwrap_or(false),
                        })
                    }
                    Err(e) => {
                        warn_federation_unavailable(&e);
                        return Ok(Err(Denial::Unavailable));
                    }
                }
            }
            Proof::Pat { token, .. } => access::reread_pat(backend, &ctx.cipher, token)
                .await?
                .and_then(|token| {
                    Some(Proof::Pat {
                        ceiling: git_ceiling(&token, repo_uid)?,
                        token: Box::new(token),
                    })
                }),
        };
        Ok(proof
            .map(|proof| Caller {
                user: Box::new(user),
                proof,
            })
            .ok_or(Denial::Unauthorized))
    }
}

/// What `token` gives its owner on the repo `repo_uid` over git, if anything.
/// An API token is never a git credential (decision #144), so it is refused
/// like any other secret that isn't one.
fn git_ceiling(token: &PersonalAccessToken, repo_uid: &Uid) -> Option<Permission> {
    match token.api {
        Some(_) => None,
        None => token.scopes.get(repo_uid).copied(),
    }
}

fn warn_federation_unavailable(e: &anyhow::Error) {
    tracing::warn!(target: "gitquarry::http", error = %format!("{e:#}"), "couldn't ask federation about a git credential");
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
) -> Result<Result<Caller, Denial>> {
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
    if let Some(caller) = resolve_local_pat(ctx, presented, repo_uid).await? {
        return Ok(Ok(caller));
    }
    if let Some(federation) = ctx.federation.as_ref().filter(|_| !is_local_token) {
        match crate::auth::federation_token::resolve_token(federation, presented.secret, repo_uid).await {
            Ok(outcome) => {
                if outcome.ok
                    && let Some(resolved_username) = outcome.username
                    && presented.belongs_to(&resolved_username)
                {
                    let (user, _etag) =
                        access::get_user(ctx.backend().as_ref(), &ctx.cipher, &resolved_username).await?;
                    let proof = Proof::FederationToken {
                        secret: presented.secret.to_string(),
                        write: outcome.write.unwrap_or(false),
                    };
                    return Ok(user
                        .map(|user| Caller {
                            user: Box::new(user),
                            proof,
                        })
                        .ok_or(Denial::Forbidden));
                }
            }
            Err(e) => {
                warn_federation_unavailable(&e);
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
    Ok(Ok(Caller {
        user: Box::new(user),
        proof: Proof::Password,
    }))
}

/// Tries what Basic auth presented as a local personal access token secret —
/// recognizable by its `gqpat_` prefix, so a real password or a real
/// federation token never even reaches the hash lookup below. `None` on any
/// mismatch (wrong prefix, unknown/expired secret, an API token,
/// `repo_uid` outside the token's `scopes`, or another user's token) —
/// deliberately not distinguished from "not a PAT at all": the caller answers
/// every one of them alike.
async fn resolve_local_pat(ctx: &AppContext, presented: Presented<'_>, repo_uid: &Uid) -> Result<Option<Caller>> {
    if !presented.secret.starts_with("gqpat_") {
        return Ok(None);
    }
    let Some(token) = access::resolve_by_secret(ctx.backend().as_ref(), &ctx.cipher, presented.secret).await? else {
        return Ok(None);
    };
    let Some(ceiling) = git_ceiling(&token, repo_uid) else {
        return Ok(None);
    };
    let Some(user) = access::resolve_user_uid(ctx.backend().as_ref(), &ctx.cipher, &token.owner_uid).await? else {
        return Ok(None);
    };
    if !presented.belongs_to(&user.username) {
        return Ok(None);
    }
    access::touch_pat_last_used(ctx.backend().as_ref(), &ctx.cipher, &token).await;
    Ok(Some(Caller {
        user: Box::new(user),
        proof: Proof::Pat {
            token: Box::new(token),
            ceiling,
        },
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

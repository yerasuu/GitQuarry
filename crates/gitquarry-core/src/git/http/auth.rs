//! Who a smart-HTTP or LFS request comes from, what it may do, and how it is refused.

use super::credential::{Credential, Proof, federation_ceiling, git_ceiling};
use super::route::Kind;
use crate::app::{AppContext, Attempt};
use crate::auth::access;
use crate::auth::entities::{Permission, PersonalAccessToken, User};
use crate::domain::repo_lookup::{Asker, NamedRepo, RepoLookup};
use crate::storage::entities::{RepoConfig, Visibility};
use crate::storage::remote::AccessLost;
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

impl From<AccessLost> for Denial {
    fn from(lost: AccessLost) -> Self {
        match lost {
            AccessLost::Credential => Denial::Unauthorized,
            AccessLost::Repo => Denial::NotFound,
            AccessLost::Permission | AccessLost::Archived => Denial::Forbidden,
            AccessLost::Unchecked => Denial::Unavailable,
        }
    }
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
///
/// `lookup` is the one that found `repo`. Whoever may not know of it is refused
/// after the same reads, and by the same answer, as for a name of no repo
/// ([`refuse_missing`](super::unreadable::refuse_missing)). `visibility` is what `repo` counts as here.
pub(super) async fn authorize(
    ctx: &AppContext,
    lookup: &mut RepoLookup<'_>,
    headers: &HeaderMap,
    client: &str,
    repo: &NamedRepo,
    visibility: Visibility,
    required: Permission,
) -> Result<Authz> {
    if required == Permission::Reporter && visibility.is_readable_by_link() {
        return Ok(Authz::Allowed(None));
    }
    let is_open = visibility.is_readable_by_link();
    let asker = unknown_asker(headers);
    if matches!(asker, Asker::Refused) && !is_open {
        lookup.check_asked_groups().await?;
    }
    let caller = match authenticate(ctx, lookup, headers, client, Some(repo)).await? {
        Ok(caller) => caller,
        Err(denial) => {
            if !is_open {
                lookup.refuse(asker).await?;
            }
            return Ok(Authz::Denied(denial));
        }
    };
    let held = lookup.permission(&caller.user, repo).await?;
    let refused = refusal(held.map(|p| p.min(caller.ceiling)), required, visibility);
    // Not for a repo its owner can't see: a name of no repo doesn't count as a use.
    if !matches!(refused, Some(Denial::NotFound))
        && let Some(token) = &caller.token
    {
        access::touch_pat_last_used(ctx.backend().as_ref(), &ctx.cipher, token).await;
    }
    let Some(denial) = refused else {
        return Ok(Authz::Allowed(Some(caller)));
    };
    if matches!(denial, Denial::NotFound) {
        lookup.refuse(Asker::User(&caller.user)).await?;
        // A token that gives less than its owner has keeps nothing from them.
        let is_known = held >= Some(Permission::Reporter);
        return Ok(Authz::Denied(match is_known {
            true => denial,
            false => caller.missing_repo(ctx, client),
        }));
    }
    Ok(Authz::Denied(denial))
}

/// Who `headers` come from, while no credential in them has been accepted.
pub(super) fn unknown_asker(headers: &HeaderMap) -> Asker<'static> {
    match basic_credentials(headers) {
        Some(_) => Asker::Refused,
        None => Asker::Anonymous,
    }
}

pub(super) fn refusal(held: Option<Permission>, required: Permission, visibility: Visibility) -> Option<Denial> {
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
    caller
        .credential
        .judge(
            ctx.latest_backend().as_ref(),
            &ctx.cipher,
            ctx.federation.as_ref(),
            repo_uid,
            required,
        )
        .await
}

/// Who sent a request, and what they proved it with.
pub(super) struct Caller {
    user: Box<User>,
    credential: Credential,
    /// The most the credential allows: never what its owner may do just because
    /// it happens to belong to an admin.
    ceiling: Permission,
    /// The local token it came with, to note that it was used.
    token: Option<Box<PersonalAccessToken>>,
}

impl Caller {
    fn new(user: User, proof: Proof, ceiling: Permission) -> Self {
        Caller {
            credential: Credential::new(&user, proof),
            user: Box::new(user),
            ceiling,
            token: None,
        }
    }

    pub(super) fn username(&self) -> &str {
        &self.user.username
    }

    pub(super) fn into_parts(self) -> (String, Credential) {
        (self.user.username, self.credential)
    }

    pub(super) fn user(&self) -> &User {
        &self.user
    }

    /// How the credential, accepted for a repo its owner can't see, is refused by a
    /// name of no repo: a token covers none, and the owner of a password is known.
    pub(super) fn missing_repo(&self, ctx: &AppContext, client: &str) -> Denial {
        if self.credential.is_token() {
            ctx.git_rate_limiter.count_refused_token(client);
            return Denial::Unauthorized;
        }
        Denial::NotFound
    }
}

pub(super) fn warn_federation_unavailable(e: &anyhow::Error) {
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
///
/// `repo` is what `lookup` found, `None` for a name of no repo, which no token covers.
pub(super) async fn authenticate(
    ctx: &AppContext,
    lookup: &mut RepoLookup<'_>,
    headers: &HeaderMap,
    client: &str,
    repo: Option<&NamedRepo>,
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
    if let Some(caller) = resolve_local_pat(ctx, lookup, presented, repo).await? {
        return Ok(Ok(caller));
    }
    if let Some(federation) = ctx.federation.as_ref().filter(|_| !is_local_token) {
        // The default uid is never a real repo's.
        let repo_uid = repo.map(|repo| repo.resolved.uid.clone()).unwrap_or_default();
        match crate::auth::federation_token::resolve_token(federation, presented.secret, &repo_uid).await {
            Ok(outcome) => {
                let named = outcome.username.as_ref().filter(|_| outcome.ok);
                let user = match named.filter(|name| presented.belongs_to(name)) {
                    Some(name) => access::get_user(ctx.backend().as_ref(), &ctx.cipher, name).await?.0,
                    None => None,
                };
                // Without the account that made it, refused as an unknown one is.
                if let Some(user) = user.filter(|user| outcome.is_of(user)) {
                    let proof = Proof::FederationToken {
                        secret: presented.secret.to_string(),
                    };
                    let ceiling = federation_ceiling(outcome.write.unwrap_or(false));
                    return Ok(Ok(Caller::new(user, proof, ceiling)));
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
    let proof = Proof::password_of(&user);
    Ok(Ok(Caller::new(user, proof, Permission::Owner)))
}

/// Tries what Basic auth presented as a local personal access token secret —
/// recognizable by its `gqpat_` prefix, so a real password or a real
/// federation token never even reaches the hash lookup below. `None` on any
/// mismatch (wrong prefix, unknown/expired secret, an API token,
/// `repo` outside what the token selects, or another user's token) —
/// deliberately not distinguished from "not a PAT at all": the caller answers
/// every one of them alike.
async fn resolve_local_pat(
    ctx: &AppContext,
    lookup: &mut RepoLookup<'_>,
    presented: Presented<'_>,
    repo: Option<&NamedRepo>,
) -> Result<Option<Caller>> {
    if !presented.secret.starts_with("gqpat_") {
        return Ok(None);
    }
    let Some(token) = access::resolve_by_secret(ctx.backend().as_ref(), &ctx.cipher, presented.secret).await? else {
        return Ok(None);
    };
    // Before what the token gives, or only one for a repo that exists would read it.
    let Some(user) = access::resolve_user_uid(ctx.backend().as_ref(), &ctx.cipher, &token.owner_uid).await? else {
        return Ok(None);
    };
    let Some(repo) = repo else {
        return Ok(None);
    };
    let backend = ctx.backend();
    // A place is told by the groups in the repo's name: a damaged one where a moved repo
    // is now must not fail a request that only knows its former name.
    let ceiling = git_ceiling(backend.as_ref(), &ctx.cipher, &token, &repo.resolved.uid);
    let Some(ceiling) = lookup.judge(repo, ceiling).await? else {
        return Ok(None);
    };
    if !presented.belongs_to(&user.username) {
        return Ok(None);
    }
    let mut caller = Caller::new(user, Proof::pat(&token), ceiling);
    caller.token = Some(Box::new(token));
    Ok(Some(caller))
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

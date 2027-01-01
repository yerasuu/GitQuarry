//! The public package registry, `/_packages/*`: core authenticates the
//! client and forwards the request to `gitquarry-artifacts`' loopback
//! listener (`docs/artifacts-concept.md`), which serves the routes.
//!
//! # Public URL shape
//!
//! `/_packages/<namespace>/<format>/<rest>` maps onto artifacts'
//! `/_packages/<format>/<rest>`, with `<namespace>` sent as the owner:
//!
//! - raw: `/_packages/<namespace>/raw/<name>/<version>/<filename>` (`GET`,
//!   `HEAD`, `PUT`).
//! - npm: `/_packages/<namespace>/npm/<name>` (packument `GET`, publish
//!   `PUT`) and `/_packages/<namespace>/npm/<name>/-/<filename>` (tarball);
//!   `npm unpublish` sends `PUT` and `DELETE` to either with `/-rev/<rev>`
//!   after it.
//!   The registry an npm client is configured with is
//!   `<public url>/_packages/<namespace>/npm/`.
//!
//! `<namespace>` is one segment: a username or a group, with a nested
//! group's `/` written `%2F`. Its decoded name also goes to artifacts,
//! re-encoded canonically ([`NAMESPACE_ENCODE`]), because an npm scope must
//! be exactly the name of the namespace it is published through. `<rest>` is split from the raw URI and
//! rebuilt segment by segment ([`super::loopback_url`]), so a scoped npm
//! name (`@scope%2fname`) stays one segment and a dot segment, a `\` or an
//! encoded separator is refused with a 400 before reqwest could resolve it
//! out of `/_packages/<format>/`.
//!
//! # Who the caller is
//!
//! A request with `Authorization` must carry an API personal access token
//! as a bearer, resolved, rate limited and counted against failed
//! credentials exactly as `/_api/v1` does
//! ([`gitquarry_core::api::auth::ApiPrincipal`]). Downloading needs
//! `packages:read`, publishing and unpublishing `packages:write`; without
//! them the answer is a 403. In a namespace the token doesn't hold them over,
//! another user's and a group the caller isn't in, the answer is that of a name
//! nobody has. The permission that applies is the lower of the token's and the
//! owner's (kb #197, #233): the token's is checked here, the owner's by
//! artifacts, which asks core about the namespace. Both are checked again once a
//! publish's body is in. Basic credentials are not taken: a password sent on
//! every package request would sit in `.npmrc` files, which is what tokens are
//! for.
//!
//! Without `Authorization` the browser session counts, with the user's own
//! permission. Publishing or deleting with a cookie can't be driven
//! cross-site: it is a `PUT` or a `DELETE`, which a browser only sends
//! cross-origin after a CORS preflight this server never answers, and the cookie is `SameSite=Lax`.
//!
//! Anonymous requests get a 401, downloads of public packages included,
//! until packages have a visibility of their own.
//!
//! # What reaches artifacts
//!
//! Artifacts trusts the identity headers of any request carrying the
//! internal token (its `web` module doc), so every client copy of them, of
//! `X-Internal-Token`, of any other `x-gitquarry-*` header and of the
//! forwarding and hop-by-hop headers is dropped before core sets its own.
//! The client's `Authorization` and `Cookie` never leave core either.
//!
//! Errors are `{"code", "message", "hint"}` JSON, as artifacts' own and
//! `/_api/v1`'s are, so a client parses one shape whichever side refused.

use crate::auth::web::login;
use crate::webui::State_;
use crate::webui::guards::by_what_is_stored_now;
use crate::webui::loopback_url::{self, LoopbackUrlError};
use axum::body::Body;
use axum::extract::{FromRequestParts, Request};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, header};
use axum::response::{IntoResponse, Response};
use futures::{Stream, StreamExt};
use gitquarry_core::api::auth::ApiPrincipal;
use gitquarry_core::api::error::{ApiError, ErrorCode};
use gitquarry_core::app::{AppContext, ArtifactsLink};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::group_lookup;
use gitquarry_core::auth::entities::{Group, Permission, User};
use gitquarry_core::auth::username_lookups::Lookup;
use gitquarry_core::client_url;
use gitquarry_core::storage::entities::OwnerRef;
use gitquarry_core::validate::validate_package_namespace;
use gitquarry_wire::artifacts::{
    CALLER_HEADER, CALLER_TOKEN_HEADER, CALLER_UID_HEADER, NAMESPACE_HEADER, NO_SUCH_PACKAGE, NO_SUCH_PACKAGE_HINT,
    NPM_REGISTRY_URL_HEADER, NamespaceOwner, OWNER_HEADER,
};
use gitquarry_wire::ipc::SignedRequestBuilderExt;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use reqwest::Url;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tracing::warn;

const PREFIX: &str = "/_packages/";

/// Everything but RFC 3986's unreserved characters, the canonical form
/// [`NAMESPACE_HEADER`] promises: the client's own spelling of the segment
/// (`al%69ce`, `%2f` against `%2F`) never reaches artifacts.
const NAMESPACE_ENCODE: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');

/// How long a forwarded request may go without a byte moving: none of the
/// client's body pulled, no response headers, no response chunk. Not a
/// total timeout, which would cut a large blob still in transit. Long
/// because the quiet spell after an upload's last byte is artifacts
/// verifying the blob and writing it to the bucket, which for a blob at its
/// 4 GiB ceiling takes minutes; a wedged artifacts holds a request this
/// long at most.
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// What downloading and publishing need, the same tiers artifacts asks core
/// for (`gitquarry_artifacts::web::caller`). Deleting asks the token for no
/// more than publishing, since no `packages:*` scope is above
/// `packages:write`; that the owner is a maintainer is artifacts' check.
const READ: Permission = Permission::Reporter;
const PUBLISH: Permission = Permission::Developer;

/// `Connection`-scoped headers (RFC 9110 section 7.6.1), plus `host` and
/// `content-length`, which reqwest sets for its own hop, and `expect`, which
/// hyper already answered on the client's.
fn is_hop_by_hop(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-connection"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "host"
            | "content-length"
            | "expect"
    )
}

/// A client header artifacts could take as core's word, or one that carries
/// the client's credentials. `x-gitquarry-*` covers the identity headers and
/// the wire version, today's and any added later.
fn is_reserved(name: &HeaderName) -> bool {
    let name = name.as_str();
    name == gitquarry_wire::ipc::INTERNAL_TOKEN_HEADER
        || name.starts_with("x-gitquarry-")
        || name == "forwarded"
        || name.starts_with("x-forwarded-")
        || name == "authorization"
        || name == "cookie"
}

/// Header names the client's `Connection` header lists, which RFC 9110
/// section 7.6.1 makes hop-by-hop too.
fn connection_listed(headers: &HeaderMap) -> impl Iterator<Item = String> + '_ {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|name| name.trim().to_ascii_lowercase())
}

fn forwarded_headers(client: &HeaderMap) -> HeaderMap {
    let listed: Vec<String> = connection_listed(client).collect();
    let mut out = HeaderMap::with_capacity(client.len());
    for (name, value) in client {
        if !is_hop_by_hop(name) && !is_reserved(name) && !listed.iter().any(|l| l == name.as_str()) {
            out.append(name, value.clone());
        }
    }
    out
}

/// A `/_packages/<namespace>/<format>/<rest>` URL, split from the raw URI
/// so the client's percent-encoding survives where it has to.
struct PackageUrl<'a> {
    /// As the client wrote it, for the npm registry URL.
    namespace_segment: &'a str,
    /// Artifacts' `/_packages/<format>/<rest>`, with the query.
    upstream: Url,
    is_npm: bool,
    /// An `npm unpublish` request, `…/-rev/<rev>`.
    deletes: bool,
}

/// A 404 for an unknown format or an empty `<rest>`, a 400 for a `<rest>`
/// that could leave `/_packages/<format>/` at artifacts.
fn package_url<'a>(base_url: &str, uri: &'a axum::http::Uri) -> Result<PackageUrl<'a>, ApiError> {
    let (namespace_segment, format, tail) = uri
        .path()
        .strip_prefix(PREFIX)
        .and_then(|path| path.split_once('/'))
        .and_then(|(namespace, rest)| Some((namespace, rest.split_once('/')?)))
        .map(|(namespace, (format, tail))| (namespace, format, tail))
        .filter(|(_, format, tail)| matches!(*format, "raw" | "npm") && !tail.is_empty())
        .ok_or_else(not_found)?;
    let is_npm = format == "npm";
    let prefix = ["_packages", format];
    let upstream = if is_npm {
        loopback_url::from_raw_npm_tail(base_url, &prefix, tail, uri.query())
    } else {
        loopback_url::from_raw_tail(base_url, &prefix, tail, uri.query())
    };
    let upstream = upstream.map_err(|e| match e {
        LoopbackUrlError::Segment => ApiError::new(ErrorCode::InvalidParameter, "the package path can't be forwarded")
            .with_hint("each path segment must be a plain name: no dot segments, backslashes or encoded separators"),
        LoopbackUrlError::Base => {
            warn!(target: "webui::artifacts_proxy", base_url, "the [artifacts] URL can't carry a path");
            ApiError::new(ErrorCode::ArtifactsUnreachable, "the package registry's URL is invalid")
                .with_hint("an operator should check the [artifacts] section of gitquarry.toml")
        }
    })?;
    // Off the rebuilt path, where `%2Drev` is already `-rev`.
    let deletes = is_npm && upstream.path().contains("/-rev/");
    Ok(PackageUrl {
        namespace_segment,
        upstream,
        is_npm,
        deletes,
    })
}

fn unavailable() -> Response {
    ApiError::new(
        ErrorCode::ArtifactsUnavailable,
        "the package registry is not configured on this instance",
    )
    .with_hint("an operator enables it with an [artifacts] section in gitquarry.toml")
    .into_response()
}

fn unreachable() -> Response {
    ApiError::new(ErrorCode::ArtifactsUnreachable, "the package registry did not answer")
        .with_hint("retry later; if it persists, an operator should check gitquarry-artifacts")
        .into_response()
}

fn not_found() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such package route")
        .with_hint("package URLs are /_packages/<namespace>/raw/... or /_packages/<namespace>/npm/...")
}

fn too_large(max: u64) -> Response {
    ApiError::new(
        ErrorCode::RequestTooLarge,
        format!("the request body is over {max} bytes"),
    )
    .into_response()
}

/// What the caller proved who they are with.
enum Credential {
    /// A browser session: only the user's permission applies.
    Session,
    /// An API token, capped at its `packages:*` scopes before the owner's own
    /// permission over the namespace applies.
    Token(Box<ApiPrincipal>),
}

impl Credential {
    /// # Errors
    ///
    /// `forbidden` for a token whose scopes don't reach `needed`.
    fn require(&self, needed: Permission) -> Result<(), ApiError> {
        let Credential::Token(principal) = self else {
            return Ok(());
        };
        if principal.packages_ceiling() >= Some(needed) {
            return Ok(());
        }
        let scope = if needed == PUBLISH {
            "packages:write"
        } else {
            "packages:read"
        };
        Err(
            ApiError::new(ErrorCode::Forbidden, format!("this token lacks the {scope} scope"))
                .with_hint("create an API token with the packages scope this request needs"),
        )
    }

    /// Whether this credential goes for the packages of `namespace` at all,
    /// whatever its user may do there.
    async fn reaches(&self, ctx: &AppContext, namespace: &OwnerRef) -> anyhow::Result<bool> {
        match self {
            Credential::Session => Ok(true),
            Credential::Token(principal) => Ok(principal.packages_ceiling_in(ctx, namespace).await?.is_some()),
        }
    }
}

impl Credential {
    /// [`Self::reaches`] for the last group of `chain`, its ancestors and itself.
    fn reaches_group(&self, chain: &[Group]) -> bool {
        match self {
            Credential::Session => true,
            Credential::Token(principal) => principal.packages_ceiling_over(chain).is_some(),
        }
    }
}

/// The answer for a name nobody has, and for a namespace the caller must not
/// tell from one.
fn no_such_namespace() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such namespace")
        .with_hint("check the name, that you can read that namespace, and which ones the token's `packages_in` reaches")
}

/// The credential a publish to `owner` came in with, to be looked at again once
/// its body has passed: that takes as long as the sender likes, and a session is
/// nothing artifacts, which asks about the rest again, knows of.
struct Admission {
    ctx: Arc<AppContext>,
    headers: HeaderMap,
    credential: Credential,
    owner: OwnerRef,
}

impl Admission {
    /// # Errors
    ///
    /// Why the credential no longer publishes, by what is stored now.
    async fn still_holds(self) -> Result<(), ApiError> {
        let ctx = &self.ctx;
        by_what_is_stored_now(ctx, async {
            match &self.credential {
                Credential::Session => match login::current_user(ctx, &self.headers).await {
                    Some(_) => Ok(()),
                    None => Err(
                        ApiError::new(ErrorCode::Unauthenticated, "the session ended before the upload did")
                            .with_hint("log in and publish again"),
                    ),
                },
                Credential::Token(principal) => {
                    let now = Credential::Token(Box::new(principal.as_stored_now(ctx).await?));
                    now.require(PUBLISH)?;
                    match now.reaches(ctx, &self.owner).await {
                        Ok(true) => Ok(()),
                        Ok(false) => Err(no_such_namespace()),
                        Err(e) => Err(ApiError::internal(&e)),
                    }
                }
            }
        })
        .await
    }
}

/// A session is consulted only without `Authorization`, so a token sent by
/// a client that also holds a cookie is what the request acts as. Anything
/// else goes through [`ApiPrincipal`], which answers a missing credential
/// with the 401 a client needs and counts it as a failed one.
async fn authenticate(ctx: &Arc<AppContext>, parts: &mut Parts) -> Result<(User, Credential), ApiError> {
    if !parts.headers.contains_key(header::AUTHORIZATION)
        && let Some(user) = login::current_user(ctx, &parts.headers).await
    {
        return Ok((user, Credential::Session));
    }
    let principal = ApiPrincipal::from_request_parts(parts, ctx).await?;
    Ok((principal.user().clone(), Credential::Token(Box::new(principal))))
}

/// The registry URL npm clients use for this namespace, which artifacts
/// writes tarball URLs under: the instance's public URL when it is set,
/// else the scheme and host this request came in on.
async fn npm_registry_url(ctx: &AppContext, headers: &HeaderMap, namespace_segment: &str) -> Option<HeaderValue> {
    let public = match gitquarry_core::storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher).await {
        Ok((settings, _)) => settings.public_url,
        Err(e) => {
            warn!(target: "webui::artifacts_proxy", error = %e, "couldn't read settings; npm registry URL from Host");
            None
        }
    };
    let base = match public {
        Some(url) => url.trim_end_matches('/').to_string(),
        None => client_url::base_url(headers)?,
    };
    HeaderValue::from_str(&format!("{base}{PREFIX}{namespace_segment}/npm")).ok()
}

/// When a byte last moved through a forwarded request, so one idle timer
/// spans the upload and the wait for the response headers.
struct Activity {
    start: Instant,
    last_millis: AtomicU64,
}

impl Activity {
    fn new() -> Self {
        Activity {
            start: Instant::now(),
            last_millis: AtomicU64::new(0),
        }
    }

    fn touch(&self) {
        let millis = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_millis.store(millis, Ordering::Relaxed);
    }

    fn idle_deadline(&self) -> Instant {
        self.start + Duration::from_millis(self.last_millis.load(Ordering::Relaxed)) + IDLE_TIMEOUT
    }
}

/// The client's body as a stream reqwest can send, ending in an error once
/// it passes `max` bytes (and flagging `over` so the 413 can be told apart
/// from a transport failure). Never buffered: each chunk goes on as it
/// arrives.
fn capped_body(
    body: Body,
    max: u64,
    over: Arc<AtomicBool>,
    activity: Arc<Activity>,
) -> impl Stream<Item = std::io::Result<axum::body::Bytes>> {
    let mut sent = 0u64;
    body.into_data_stream().map(move |chunk| {
        let chunk = chunk.map_err(std::io::Error::other)?;
        sent = sent.saturating_add(chunk.len() as u64);
        if sent > max {
            over.store(true, Ordering::Relaxed);
            return Err(std::io::Error::other("request body over the proxy's cap"));
        }
        activity.touch();
        Ok(chunk)
    })
}

/// The response body, ended with an error if artifacts goes quiet for
/// [`IDLE_TIMEOUT`] in the middle of it, which drops the client's
/// connection rather than leaving it waiting on a stalled download.
///
/// Fused because `CompressionLayer` polls the body again after its end, and
/// a bare `unfold` panics when polled past `Ready(None)`.
fn idle_bounded(
    upstream: impl Stream<Item = reqwest::Result<axum::body::Bytes>> + Send + 'static,
) -> impl Stream<Item = std::io::Result<axum::body::Bytes>> {
    futures::stream::unfold(Some(Box::pin(upstream)), |state| async move {
        let mut upstream = state?;
        match tokio::time::timeout(IDLE_TIMEOUT, upstream.next()).await {
            Ok(Some(Ok(chunk))) => Some((Ok(chunk), Some(upstream))),
            Ok(Some(Err(e))) => Some((Err(std::io::Error::other(e)), None)),
            Ok(None) => None,
            Err(elapsed) => Some((Err(std::io::Error::new(std::io::ErrorKind::TimedOut, elapsed)), None)),
        }
    })
    .fuse()
}

/// The owner `namespace` names, or `None` for another account, a group `user` holds no
/// role in and a namespace `credential` doesn't reach. Those have to look like, take the
/// reads of and count against the lookup limit as a name nobody has, so an account isn't
/// even looked for: nobody has a role over the packages of another's. Being a global
/// admin raises nothing over packages, so it doesn't here either.
async fn visible_owner(
    ctx: &AppContext,
    user: &User,
    credential: &Credential,
    namespace: &str,
) -> anyhow::Result<Option<OwnerRef>> {
    if namespace == user.username {
        let owner = OwnerRef::User(user.uid.clone());
        return Ok(credential.reaches(ctx, &owner).await?.then_some(owner));
    }
    let chain = group_lookup::chain_at(ctx, namespace, false, |chain| {
        chain.last().is_some_and(|group| group.name == namespace)
            && access::is_group_member(&user.uid, chain)
            && credential.reaches_group(chain)
    });
    let group = chain.await?.and_then(|mut chain| chain.pop());
    Ok(group.map(|group| OwnerRef::Group(group.uid)))
}

/// Every `/_packages/*` request. See the module doc for the URL shape and
/// what is checked before anything is forwarded.
pub(crate) async fn proxy(axum::extract::State(ctx): State_, req: Request) -> Response {
    let Some(artifacts) = &ctx.artifacts else {
        return unavailable();
    };
    let (mut parts, body) = req.into_parts();
    let needed = match parts.method {
        Method::GET | Method::HEAD => READ,
        Method::PUT | Method::DELETE => PUBLISH,
        _ => {
            return ApiError::new(
                ErrorCode::MethodNotAllowed,
                "package routes take GET, HEAD, PUT and DELETE",
            )
            .into_response();
        }
    };
    let uri = parts.uri.clone();
    let url = match package_url(&artifacts.base_url, &uri) {
        Ok(url) => url,
        Err(e) => return e.into_response(),
    };
    if parts.method == Method::DELETE && !url.deletes {
        return ApiError::new(ErrorCode::MethodNotAllowed, "this package route takes no DELETE")
            .with_hint("delete with `npm unpublish` or `DELETE /_api/v1/packages/{namespace}/{format}/{package}`")
            .into_response();
    }
    let Ok(namespace) = percent_decode_str(url.namespace_segment).decode_utf8() else {
        return ApiError::new(ErrorCode::InvalidParameter, "the namespace is not valid UTF-8").into_response();
    };
    if let Err(e) = validate_package_namespace(&namespace) {
        return ApiError::new(ErrorCode::InvalidParameter, e.to_string()).into_response();
    }
    let declared_len = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared_len.is_some_and(|len| len > artifacts.max_request_bytes) {
        return too_large(artifacts.max_request_bytes);
    }

    let (user, credential) = match authenticate(&ctx, &mut parts).await {
        Ok(caller) => caller,
        Err(e) => return e.into_response(),
    };
    if let Err(e) = credential.require(needed) {
        return e.into_response();
    }
    let lookup = visible_owner(&ctx, &user, &credential, &namespace);
    // The caller's own namespace gives nothing away, so being over the limit
    // must not cut them off from their own packages.
    let found = if namespace == user.username {
        lookup.await.map(|owner| owner.map_or(Lookup::Unknown, Lookup::Found))
    } else {
        ctx.username_lookups.find(&user.username, lookup).await
    };
    let owner = match found {
        Ok(Lookup::Found(owner)) => owner,
        Ok(Lookup::Refused { retry_after }) => {
            return gitquarry_core::api::limits::too_many_unknown_names(retry_after);
        }
        // As artifacts answers for a namespace the caller can't read.
        Ok(Lookup::Unknown) if url.deletes => {
            return ApiError::new(ErrorCode::NotFound, NO_SUCH_PACKAGE)
                .with_hint(NO_SUCH_PACKAGE_HINT)
                .into_response();
        }
        Ok(Lookup::Unknown) => return no_such_namespace().into_response(),
        Err(e) => return ApiError::internal(&e).into_response(),
    };

    let mut headers = forwarded_headers(&parts.headers);
    let addressed = match owner.clone() {
        OwnerRef::User(uid) => NamespaceOwner::User(uid),
        OwnerRef::Group(uid) => NamespaceOwner::Group(uid),
    };
    let token = match &credential {
        Credential::Session => None,
        Credential::Token(principal) => Some(HeaderValue::from_str(principal.token().uid.as_str())),
    };
    let (Ok(caller), Ok(caller_uid), Ok(token), Ok(addressed), Ok(namespace)) = (
        HeaderValue::from_str(&user.username),
        HeaderValue::from_str(user.uid.as_str()),
        token.transpose(),
        HeaderValue::from_str(&addressed.to_string()),
        HeaderValue::from_str(&utf8_percent_encode(&namespace, NAMESPACE_ENCODE).to_string()),
    ) else {
        return ApiError::new(ErrorCode::InvalidParameter, "the caller can't be named in a header").into_response();
    };
    headers.insert(CALLER_HEADER, caller);
    headers.insert(CALLER_UID_HEADER, caller_uid);
    if let Some(token) = token {
        headers.insert(CALLER_TOKEN_HEADER, token);
    }
    headers.insert(OWNER_HEADER, addressed);
    headers.insert(NAMESPACE_HEADER, namespace);
    if url.is_npm {
        client_url::settle_host(&mut parts.headers, &parts.uri);
        let Some(registry) = npm_registry_url(&ctx, &parts.headers, url.namespace_segment).await else {
            return ApiError::new(ErrorCode::InvalidParameter, "the request names no host")
                .with_hint("an operator can set the instance's public URL in /_settings/network")
                .into_response();
        };
        headers.insert(NPM_REGISTRY_URL_HEADER, registry);
    }
    let admission = Admission {
        ctx: Arc::clone(&ctx),
        headers: parts.headers,
        credential,
        owner,
    };
    forward(artifacts, parts.method, url.upstream, headers, body, admission).await
}

/// A `PUT` whose `admission` no longer holds once its body has passed is cut off
/// before its end, which artifacts takes for a client that left.
async fn forward(
    artifacts: &ArtifactsLink,
    method: Method,
    url: Url,
    headers: HeaderMap,
    body: Body,
    admission: Admission,
) -> Response {
    let (refuse, mut refusal) = oneshot::channel();
    let activity = Arc::new(Activity::new());
    let over = Arc::new(AtomicBool::new(false));
    let mut request = artifacts
        .http
        .request(method.clone(), url.as_str())
        .headers(headers)
        .signed(&artifacts.internal_token);
    if method == Method::PUT {
        let stream = capped_body(
            body,
            artifacts.max_request_bytes,
            Arc::clone(&over),
            Arc::clone(&activity),
        );
        let last_check = futures::stream::once(async move {
            let refused = admission.still_holds().await.err()?;
            let _ = refuse.send(refused);
            Some(Err(std::io::Error::other("the credential was taken away")))
        });
        let stream = stream.chain(last_check.filter_map(std::future::ready));
        request = request.body(reqwest::Body::wrap_stream(stream));
    }

    let send = request.send();
    tokio::pin!(send);
    let sent = loop {
        tokio::select! {
            sent = &mut send => break sent,
            () = tokio::time::sleep_until(activity.idle_deadline()) => {
                if Instant::now() >= activity.idle_deadline() {
                    warn!(target: "webui::artifacts_proxy", %url, "gitquarry-artifacts stalled before answering");
                    return unreachable();
                }
            }
        }
    };
    if let Ok(refused) = refusal.try_recv() {
        return refused.into_response();
    }
    let upstream_response = match sent {
        Ok(response) => response,
        Err(_) if over.load(Ordering::Relaxed) => return too_large(artifacts.max_request_bytes),
        Err(e) => {
            warn!(target: "webui::artifacts_proxy", %url, error = %e, "couldn't reach gitquarry-artifacts");
            return unreachable();
        }
    };

    let mut response = Response::builder().status(upstream_response.status());
    for (name, value) in upstream_response.headers() {
        if !is_hop_by_hop(name) || name == header::CONTENT_LENGTH {
            response = response.header(name, value);
        }
    }
    response
        .body(Body::from_stream(idle_bounded(upstream_response.bytes_stream())))
        .unwrap_or_else(|_| unreachable())
}

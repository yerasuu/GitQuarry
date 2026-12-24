//! Applies [`crate::rate_limit::PeerRateLimiter`] to `web::public_routes`
//! (section 6). See `rate_limit`'s own module doc comment for where the
//! caller IP this keys on actually comes from (`X-Forwarded-For`, set by
//! `gitquarry-core`'s proxy to the client its own limits count — never this
//! process's own `ConnectInfo`, which would just see core's loopback
//! address).

use crate::access;
use crate::state::FederationState;
use axum::extract::Request;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

const CLIENT_IP_HEADER: &str = "x-forwarded-for";

fn bearer_token(req: &Request) -> Option<String> {
    let value = req.headers().get(header::AUTHORIZATION)?.to_str().ok()?;
    Some(value.strip_prefix("Bearer ")?.trim().to_string())
}

/// The key core's proxy has for the client: its address, or an IPv6 one's /64.
pub(super) fn client_ip(headers: &HeaderMap) -> String {
    headers
        .get(CLIENT_IP_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unknown")
        .to_string()
}

/// How many calls to core a request makes at most, by whether its token
/// resolves: what it counts for in the caller's bucket.
#[derive(Clone, Copy)]
struct CoreCalls {
    public: u32,
    token: u32,
    /// On top of `token`, for each repo the token names.
    per_token_repo: u32,
}

impl CoreCalls {
    const fn new(public: u32, token: u32) -> Self {
        Self {
            public,
            token,
            per_token_repo: 0,
        }
    }

    fn with_token(self, repos: usize) -> u32 {
        let repos = u32::try_from(repos).unwrap_or(u32::MAX);
        self.token.saturating_add(self.per_token_repo.saturating_mul(repos))
    }
}

/// Only the merge request and repo routes make several, and a token's more
/// than an anonymous caller's: without one a write is refused before asking
/// core, and a read stops at what is public. Must follow what
/// [`super::api_pulls`] and [`super::api`] do.
fn core_calls(method: &Method, path: &str) -> CoreCalls {
    match (method.as_str(), path) {
        ("POST", "/_api/pulls") => CoreCalls::new(1, 6),
        ("POST", "/_api/pulls/comment" | "/_api/pulls/merge") => CoreCalls::new(1, 3),
        (_, "/_api/pulls" | "/_api/pulls/detail") => CoreCalls::new(2, 4),
        (_, "/_api/repos") => CoreCalls {
            per_token_repo: 1,
            ..CoreCalls::new(1, 1)
        },
        (_, path) if path.starts_with("/_api/repos/") => CoreCalls::new(1, 3),
        _ => CoreCalls::new(1, 1),
    }
}

/// Takes the already-extracted bearer/IP strings, never the `Request`
/// itself — holding a `&Request` across the `await`s below would make the
/// enclosing future non-`Send` (its body type isn't `Sync`), which
/// `axum::middleware::from_fn`'s boxed future requires.
///
/// `bearer` must be one still worth a lookup ([`ignores_token`]).
async fn check(state: &FederationState, bearer: Option<String>, ip: String, cost: CoreCalls) -> bool {
    let (public_max, public_window) = (state.rate_limit_public_max, state.rate_limit_public_window);
    if let Some(secret) = bearer {
        match access::resolve_by_token(state.backend.as_ref(), &state.cipher, &secret).await {
            Ok(Some((owner, token))) => {
                state.rate_limiter.remember_token(token.token_hash);
                return state.rate_limiter.check_token(
                    &owner,
                    cost.with_token(token.repos.len()),
                    state.rate_limit_token_max,
                    state.rate_limit_token_window,
                );
            }
            Ok(None) => {
                state.rate_limiter.forget_token(&access::hash_token(&secret));
                state
                    .rate_limiter
                    .record_unresolved_token(&ip, public_max, public_window);
            }
            // Nobody knows whether this one is a token, so it says nothing
            // against whoever shares the address; the handler reports the error.
            Err(_) => {}
        }
    }
    // No bearer token, or one that didn't resolve — the public bucket,
    // keyed by IP either way: a garbage `Authorization` header must not
    // let a caller dodge the public ceiling entirely.
    let max = if state.rate_limit_peer_override_by_ip {
        state
            .peer_overrides
            .for_ip(state.backend.as_ref(), &state.cipher, state.peer_transport, &ip)
            .await
            .unwrap_or(public_max)
    } else {
        public_max
    };
    state.rate_limiter.check_public(&ip, cost.public, max, public_window)
}

/// Whether `ip` has sent so many unknown tokens that `secret`, which hasn't
/// resolved lately either, is not looked up.
fn ignores_token(state: &FederationState, ip: &str, secret: &str) -> bool {
    let limiter = &state.rate_limiter;
    !limiter.may_look_up_token(ip, state.rate_limit_public_max, state.rate_limit_public_window)
        && !limiter.resolved_lately(&access::hash_token(secret))
}

/// Whether the answer on `path` depends on the access token sent with it. Must
/// follow which handlers of [`super::api`] and [`super::api_pulls`] read one.
fn takes_token(path: &str) -> bool {
    path.starts_with("/_api/repos") || path.starts_with("/_api/pulls")
}

fn too_many_requests() -> Response {
    (StatusCode::TOO_MANY_REQUESTS, "rate limit exceeded").into_response()
}

type BoxResponseFuture = Pin<Box<dyn Future<Output = Response> + Send>>;

/// Returns the closure `axum::middleware::from_fn` wants, with `state`
/// captured — same pattern `web::require_internal_token`'s own caller
/// uses for its captured secret.
pub(super) fn layer(state: Arc<FederationState>) -> impl Fn(Request, Next) -> BoxResponseFuture + Clone {
    move |req: Request, next: Next| {
        let state = Arc::clone(&state);
        let ip = client_ip(req.headers());
        // Elsewhere the header holds a sister's secret, which is no access
        // token: looked up as one it would count as unknown, against the tokens
        // of everybody on that instance. Its routes check it themselves.
        let mut bearer = bearer_token(&req).filter(|_| req.uri().path().starts_with("/_api/"));
        if bearer
            .as_deref()
            .is_some_and(|secret| ignores_token(&state, &ip, secret))
        {
            // It may be a real token, of somebody behind the same address as
            // whoever sent the unknown ones. Answered as if it weren't there, its
            // owner would read a 401 as a revoked token and a list without its
            // repos as repos that are gone.
            if takes_token(req.uri().path()) {
                return Box::pin(async { too_many_requests() });
            }
            bearer = None;
        }
        let cost = core_calls(req.method(), req.uri().path());
        Box::pin(async move {
            if !check(&state, bearer, ip, cost).await {
                return too_many_requests();
            }
            next.run(req).await
        })
    }
}

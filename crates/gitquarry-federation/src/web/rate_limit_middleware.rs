//! Applies [`crate::rate_limit::PeerRateLimiter`] to `web::public_routes`
//! (section 6). See `rate_limit`'s own module doc comment for where the
//! caller IP this keys on actually comes from (`X-Forwarded-For`, set by
//! `gitquarry-core`'s proxy to the client its own limits count — never this
//! process's own `ConnectInfo`, which would just see core's loopback
//! address).

use crate::access;
use crate::state::FederationState;
use axum::extract::Request;
use axum::http::{StatusCode, header};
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

fn client_ip(req: &Request) -> String {
    req.headers()
        .get(CLIENT_IP_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unknown")
        .to_string()
}

/// Takes the already-extracted bearer/IP strings, never the `Request`
/// itself — holding a `&Request` across the `await`s below would make the
/// enclosing future non-`Send` (its body type isn't `Sync`), which
/// `axum::middleware::from_fn`'s boxed future requires.
async fn check(state: &FederationState, bearer: Option<String>, ip: String) -> bool {
    let (public_max, public_window) = (state.rate_limit_public_max, state.rate_limit_public_window);
    if let Some(secret) = bearer
        && state.rate_limiter.may_look_up_token(&ip, public_max, public_window)
    {
        if let Ok(Some((owner, _token))) =
            access::resolve_by_token(state.backend.as_ref(), &state.cipher, &secret).await
        {
            return state
                .rate_limiter
                .check_token(&owner, state.rate_limit_token_max, state.rate_limit_token_window);
        }
        state
            .rate_limiter
            .record_unresolved_token(&ip, public_max, public_window);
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
    state.rate_limiter.check_public(&ip, max, public_window)
}

type BoxResponseFuture = Pin<Box<dyn Future<Output = Response> + Send>>;

/// Returns the closure `axum::middleware::from_fn` wants, with `state`
/// captured — same pattern `web::require_internal_token`'s own caller
/// uses for its captured secret.
pub(super) fn layer(state: Arc<FederationState>) -> impl Fn(Request, Next) -> BoxResponseFuture + Clone {
    move |req: Request, next: Next| {
        let state = Arc::clone(&state);
        let bearer = bearer_token(&req);
        let ip = client_ip(&req);
        Box::pin(async move {
            if !check(&state, bearer, ip).await {
                return (StatusCode::TOO_MANY_REQUESTS, "rate limit exceeded").into_response();
            }
            next.run(req).await
        })
    }
}

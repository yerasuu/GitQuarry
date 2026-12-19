use super::record::DeliveryFailure;
use super::sign::signature;
use crate::webhooks::{DestinationError, DestinationPolicy, Resolver, WebhookEvent, WebhookSecret};
use std::time::{Duration, Instant};

/// Connect timeout of one attempt (v1 fixed value).
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Whole-request timeout of one attempt, response included (v1 fixed value).
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// How long resolving the destination may take before the attempt fails
/// as [`DeliveryFailure::Dns`], so a hung resolver can't outlast the claim
/// lease (v1 fixed value).
pub const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);
/// Bytes of a receiver's answer read before it is dropped (v1 fixed value).
/// Nothing of it is stored.
pub const MAX_RESPONSE_READ: usize = 4 * 1024;

pub(crate) struct Attempt<'a> {
    pub(crate) url: &'a str,
    pub(crate) secret: &'a WebhookSecret,
    pub(crate) event: WebhookEvent,
    pub(crate) delivery_id: &'a str,
    pub(crate) body: &'a str,
    pub(crate) redelivery: bool,
    pub(crate) timestamp: u64,
}

#[derive(Clone, Copy)]
pub(crate) enum Outcome {
    Delivered {
        status: u16,
    },
    /// Worth another attempt, if any are left.
    Retry {
        failure: DeliveryFailure,
        status: Option<u16>,
    },
    /// Never worth another attempt.
    Refused(DeliveryFailure),
}

/// One attempt: re-checks the destination against `policy` (it may resolve
/// elsewhere since it was saved), then POSTs to exactly the addresses that
/// check returned, with redirects off and no proxy, so the connection can
/// only reach what the policy allowed.
pub(crate) async fn send(
    policy: &DestinationPolicy,
    resolver: &dyn Resolver,
    attempt: Attempt<'_>,
) -> (Outcome, Duration) {
    let started = Instant::now();
    let outcome = attempt_once(policy, resolver, &attempt).await;
    (outcome, started.elapsed())
}

async fn attempt_once(policy: &DestinationPolicy, resolver: &dyn Resolver, attempt: &Attempt<'_>) -> Outcome {
    let checked = match tokio::time::timeout(RESOLVE_TIMEOUT, policy.check(attempt.url, resolver)).await {
        Ok(Ok(checked)) => checked,
        // The outer `Err` is the resolve running past its timeout.
        Ok(Err(DestinationError::Lookup(_) | DestinationError::NoAddresses)) | Err(_) => {
            return Outcome::Retry {
                failure: DeliveryFailure::Dns,
                status: None,
            };
        }
        Ok(Err(e)) => {
            tracing::warn!(target: "gitquarry::webhooks", delivery = attempt.delivery_id, error = %e,
                "webhook destination refused at send time");
            return Outcome::Refused(DeliveryFailure::DestinationRefused);
        }
    };
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .resolve_to_addrs(checked.destination.host(), &checked.addresses)
        .build()
    {
        Ok(client) => client,
        Err(e) => {
            tracing::warn!(target: "gitquarry::webhooks", error = %e, "couldn't build the webhook HTTP client");
            return Outcome::Retry {
                failure: DeliveryFailure::Request,
                status: None,
            };
        }
    };
    let mut request = client
        .post(checked.destination.url())
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(reqwest::header::USER_AGENT, "GitQuarry-Webhook")
        .header("X-GitQuarry-Event", attempt.event.as_str())
        .header("X-GitQuarry-Delivery", attempt.delivery_id)
        .header("X-GitQuarry-Timestamp", attempt.timestamp.to_string())
        .header(
            "X-GitQuarry-Signature",
            signature(attempt.secret, attempt.timestamp, attempt.body.as_bytes()),
        )
        .body(attempt.body.to_owned());
    if attempt.redelivery {
        request = request.header("X-GitQuarry-Redelivery", "true");
    }
    let mut response = match request.send().await {
        Ok(response) => response,
        Err(e) => return transport_failure(&e),
    };
    let status = response.status();
    let mut read = 0;
    while read < MAX_RESPONSE_READ {
        match response.chunk().await {
            Ok(Some(chunk)) => read += chunk.len(),
            // The status line already decided the outcome; a body cut short
            // changes nothing.
            Ok(None) | Err(_) => break,
        }
    }
    if status.is_success() {
        Outcome::Delivered {
            status: status.as_u16(),
        }
    } else {
        Outcome::Retry {
            failure: if status.is_redirection() {
                DeliveryFailure::Redirect
            } else {
                DeliveryFailure::HttpStatus
            },
            status: Some(status.as_u16()),
        }
    }
}

fn transport_failure(e: &reqwest::Error) -> Outcome {
    let failure = if e.is_timeout() {
        DeliveryFailure::Timeout
    } else if e.is_connect() {
        DeliveryFailure::Connect
    } else {
        DeliveryFailure::Request
    };
    Outcome::Retry { failure, status: None }
}

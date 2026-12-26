use crate::storage::uid::Uid;
use crate::storage::{INDEX_PREFIX, REPOS_PREFIX};
use crate::webhooks::{WebhookEvent, WebhookId};
use s3db::Collection;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// A delivery's id, also its `X-GitQuarry-Delivery` header: a UUIDv7 in
/// lowercase hyphenated form. Its first 48 bits are the creation time in
/// milliseconds, so ids sort by age and "newest first" is a sort of the
/// names a listing returns, without reading a record. Parsing one is how an
/// id taken from a request is validated before it names an S3 key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DeliveryId(String);

impl DeliveryId {
    pub(crate) fn generate(now_ms: u64) -> Self {
        let random = rand::random::<u128>();
        let mut bits = (u128::from(now_ms & 0xffff_ffff_ffff) << 80) | (random & ((1 << 80) - 1));
        bits = (bits & !(0xf << 76)) | (0x7 << 76);
        bits = (bits & !(0x3 << 62)) | (0x2 << 62);
        let hex = format!("{bits:032x}");
        DeliveryId(format!(
            "{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        ))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for DeliveryId {
    type Err = InvalidDeliveryId;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let valid = text.len() == 36
            && text.bytes().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => b == b'-',
                _ => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
            });
        if valid {
            Ok(DeliveryId(text.to_string()))
        } else {
            Err(InvalidDeliveryId)
        }
    }
}

impl fmt::Display for DeliveryId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A string that isn't a [`DeliveryId`].
#[derive(Debug)]
pub struct InvalidDeliveryId;

impl fmt::Display for InvalidDeliveryId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not a delivery id")
    }
}

impl std::error::Error for InvalidDeliveryId {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    /// Waiting for its next attempt, or being attempted.
    Pending,
    Succeeded,
    /// Out of attempts, or refused for good.
    Failed,
}

/// Why the last attempt failed: a fixed vocabulary, so nothing a receiver
/// or a resolver said ever reaches the stored record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DeliveryFailure {
    /// The URL no longer passes `[webhooks]`, or its host now resolves to a
    /// forbidden address. Permanent: never retried.
    DestinationRefused,
    /// The host didn't resolve, or resolved to nothing.
    Dns,
    /// The connection failed, including a TLS handshake that rejects the
    /// certificate (reqwest reports that as a connect error).
    Connect,
    Timeout,
    /// A 3xx answer: redirects are never followed.
    Redirect,
    /// Any other answer outside 2xx.
    HttpStatus,
    /// The request failed after connecting, for example on a broken response.
    Request,
    /// The webhook was disabled before this delivery went out. Permanent,
    /// and not counted against the webhook.
    WebhookInactive,
    /// The webhook stopped subscribing to the event before this delivery went
    /// out. Permanent, and not counted against the webhook.
    EventUnsubscribed,
}

impl DeliveryFailure {
    pub fn as_str(self) -> &'static str {
        match self {
            DeliveryFailure::DestinationRefused => "destination_refused",
            DeliveryFailure::Dns => "dns",
            DeliveryFailure::Connect => "connect",
            DeliveryFailure::Timeout => "timeout",
            DeliveryFailure::Redirect => "redirect",
            DeliveryFailure::HttpStatus => "http_status",
            DeliveryFailure::Request => "request",
            DeliveryFailure::WebhookInactive => "webhook_inactive",
            DeliveryFailure::EventUnsubscribed => "event_unsubscribed",
        }
    }
}

impl fmt::Display for DeliveryFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One delivery as stored at `repos/<uid>/webhook-deliveries/<webhook>/<id>`,
/// written with plain `put` under compare-and-swap. It holds the final body
/// (ids, names and shas only, see [`super::payload`]) and never the secret:
/// the signature is computed at send time from the webhook's current one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Delivery {
    pub(crate) id: DeliveryId,
    pub(crate) webhook_id: WebhookId,
    pub(crate) event: WebhookEvent,
    pub(crate) payload: String,
    pub(crate) created_at_ms: u64,
    pub(crate) status: DeliveryStatus,
    pub(crate) attempts: u32,
    pub(crate) next_attempt_at_ms: u64,
    /// A worker that claimed this attempt owns it until then; past it, the
    /// attempt is abandoned and anyone may claim it again.
    pub(crate) claimed_until_ms: u64,
    /// The claiming worker's random token, 0 when unclaimed: what lets a
    /// worker tell, after its send, that the record is still its claim and
    /// not one another worker took over after the lease ran out.
    pub(crate) claim: u64,
    pub(crate) last_status_code: Option<u16>,
    pub(crate) last_error: Option<DeliveryFailure>,
    pub(crate) last_duration_ms: Option<u64>,
    pub(crate) redelivery: bool,
}

/// `Collection::get` needs a `Default`; no stored record is ever this one.
impl Default for Delivery {
    fn default() -> Self {
        Delivery {
            id: DeliveryId(String::new()),
            webhook_id: WebhookId::default(),
            event: WebhookEvent::Push,
            payload: String::new(),
            created_at_ms: 0,
            status: DeliveryStatus::Pending,
            attempts: 0,
            next_attempt_at_ms: 0,
            claimed_until_ms: 0,
            claim: 0,
            last_status_code: None,
            last_error: None,
            last_duration_ms: None,
            redelivery: false,
        }
    }
}

/// A delivery as [`super::list_deliveries`] returns it: everything but the
/// body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliverySummary {
    pub id: DeliveryId,
    pub webhook_id: WebhookId,
    pub event: WebhookEvent,
    /// Unix seconds.
    pub created_at: u64,
    pub status: DeliveryStatus,
    pub attempts: u32,
    /// Unix seconds; meaningful while [`DeliveryStatus::Pending`].
    pub next_attempt_at: u64,
    pub last_status_code: Option<u16>,
    pub last_error: Option<DeliveryFailure>,
    pub last_duration_ms: Option<u64>,
    pub redelivery: bool,
}

impl From<Delivery> for DeliverySummary {
    fn from(d: Delivery) -> Self {
        DeliverySummary {
            id: d.id,
            webhook_id: d.webhook_id,
            event: d.event,
            created_at: d.created_at_ms / 1000,
            status: d.status,
            attempts: d.attempts,
            next_attempt_at: d.next_attempt_at_ms / 1000,
            last_status_code: d.last_status_code,
            last_error: d.last_error,
            last_duration_ms: d.last_duration_ms,
            redelivery: d.redelivery,
        }
    }
}

/// Every delivery of one webhook, named by [`DeliveryId`].
pub(crate) fn deliveries(repo_uid: &Uid, webhook_id: &WebhookId) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{repo_uid}/webhook-deliveries/{webhook_id}")).without_history()
}

pub(crate) fn deliveries_root(repo_uid: &Uid) -> String {
    format!("{REPOS_PREFIX}/{repo_uid}/webhook-deliveries")
}

/// A repo's pending deliveries, one empty entry named `<webhook>/<delivery>`
/// each, so the worker reads only what is still owed and never a
/// webhook's whole history. A pointer may outlive its delivery's last
/// attempt (a crash between the two writes); the worker drops any whose
/// record is no longer pending.
pub(crate) fn queue(repo_uid: &Uid) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{repo_uid}/webhook-queue")).without_history()
}

pub(crate) fn queue_name(webhook_id: &WebhookId, id: &DeliveryId) -> String {
    format!("{webhook_id}/{id}")
}

pub(crate) fn parse_queue_name(name: &str) -> Option<(WebhookId, DeliveryId)> {
    let (hook, id) = name.split_once('/')?;
    Some((hook.parse().ok()?, id.parse().ok()?))
}

/// `.conf/index/webhook-queues/<uid>`: the repos whose queue may hold
/// something, so the recovery sweep lists one small prefix instead of every
/// repo. A hint, not a fact: an entry for an empty queue costs the worker one
/// listing, after which it removes the entry.
pub(crate) fn queued_repos() -> Collection {
    Collection::new_owned(format!("{INDEX_PREFIX}/webhook-queues")).without_history()
}

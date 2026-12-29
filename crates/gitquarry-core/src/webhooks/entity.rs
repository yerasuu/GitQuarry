use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

/// Most webhooks one repo may hold.
pub const MAX_WEBHOOKS_PER_REPO: usize = 20;

/// Bounds of a user-supplied secret, in bytes.
pub const MIN_SECRET_LEN: usize = 16;
pub const MAX_SECRET_LEN: usize = 128;

/// What a webhook is delivered for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebhookEvent {
    Push,
    Issue,
    /// Every merge request event except commits reaching its source branch.
    MergeRequest,
    /// Commits reaching an open merge request's source branch
    /// ([`crate::events::MergeRequestAction::SourceMoved`]), kept apart from
    /// `MergeRequest` so webhooks stored before it existed don't start
    /// receiving one delivery per push.
    MergeRequestUpdated,
    MergeRequestComment,
    MergeRequestReview,
}

impl WebhookEvent {
    pub const ALL: [WebhookEvent; 6] = [
        WebhookEvent::Push,
        WebhookEvent::Issue,
        WebhookEvent::MergeRequest,
        WebhookEvent::MergeRequestUpdated,
        WebhookEvent::MergeRequestComment,
        WebhookEvent::MergeRequestReview,
    ];

    /// The stored name, also the form value.
    pub fn as_str(self) -> &'static str {
        match self {
            WebhookEvent::Push => "push",
            WebhookEvent::Issue => "issue",
            WebhookEvent::MergeRequest => "merge_request",
            WebhookEvent::MergeRequestUpdated => "merge_request_updated",
            WebhookEvent::MergeRequestComment => "merge_request_comment",
            WebhookEvent::MergeRequestReview => "merge_request_review",
        }
    }
}

impl fmt::Display for WebhookEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A webhook's id: 16 lowercase hex digits, generated server side. Parsing
/// one is how an id taken from a request is validated before it names an
/// S3 key.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WebhookId(String);

impl WebhookId {
    pub(crate) fn generate() -> Self {
        WebhookId(format!("{:016x}", rand::random::<u64>()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for WebhookId {
    type Err = InvalidWebhookId;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.len() == 16 && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
            Ok(WebhookId(text.to_string()))
        } else {
            Err(InvalidWebhookId)
        }
    }
}

impl fmt::Display for WebhookId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A string that isn't a [`WebhookId`].
#[derive(Debug)]
pub struct InvalidWebhookId;

impl fmt::Display for InvalidWebhookId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not a webhook id")
    }
}

impl std::error::Error for InvalidWebhookId {}

/// The key a receiver verifies deliveries with. Its `Debug` prints
/// `WebhookSecret(***)` and it has no `Display`, so a struct holding one can
/// be logged or put in an error without leaking it; [`Self::expose`] is the
/// only way to read it.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WebhookSecret(String);

impl WebhookSecret {
    /// 32 bytes from the same CSPRNG personal access tokens use, hex-encoded.
    /// Public so that a caller can deliver a secret before it replaces one, and
    /// then set it as [`crate::domain::webhook::SecretChoice::Own`].
    pub fn generate() -> Self {
        let raw: [u8; 32] = rand::random();
        WebhookSecret(raw.iter().map(|b| format!("{b:02x}")).collect())
    }

    /// A user-chosen secret: [`MIN_SECRET_LEN`] to [`MAX_SECRET_LEN`] bytes
    /// of printable ASCII without spaces, so it survives being pasted into a
    /// form and a receiver's config unchanged.
    pub(crate) fn own(text: &str) -> Result<Self, SecretError> {
        if !(MIN_SECRET_LEN..=MAX_SECRET_LEN).contains(&text.len()) {
            return Err(SecretError::Length);
        }
        if !text.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(SecretError::Characters);
        }
        Ok(WebhookSecret(text.to_string()))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for WebhookSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WebhookSecret(***)")
    }
}

/// Why a user-supplied secret is refused. Neither variant carries the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretError {
    Length,
    /// A space, control or non-ASCII character.
    Characters,
}

/// One webhook as every list and get returns it: everything but the secret,
/// which stays in the stored record and is only ever handed out once, by
/// the create or rotate that set it.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Webhook {
    pub id: WebhookId,
    pub url: String,
    /// Never empty once stored.
    pub events: BTreeSet<WebhookEvent>,
    pub active: bool,
    pub created_by: String,
    pub created_at: String,
    pub updated_at: String,
    /// Deliveries failed in a row since the last success; delivery disables
    /// the webhook once this reaches its limit.
    pub consecutive_failures: u32,
    /// Why delivery disabled the webhook, if it did.
    pub disabled_reason: Option<String>,
}

impl std::fmt::Debug for Webhook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Exhaustive on purpose: a new field has to be judged here for whether it may be printed.
        let Self {
            id,
            url: _,
            events,
            active,
            created_by,
            created_at,
            updated_at,
            consecutive_failures,
            disabled_reason,
        } = self;
        f.debug_struct("Webhook")
            .field("id", id)
            .field("url", &"***")
            .field("events", events)
            .field("active", active)
            .field("created_by", created_by)
            .field("created_at", created_at)
            .field("updated_at", updated_at)
            .field("consecutive_failures", consecutive_failures)
            .field("disabled_reason", disabled_reason)
            .finish()
    }
}

impl Webhook {
    /// The URL without its scheme, query or fragment.
    pub fn target(&self) -> &str {
        let rest = self.url.split_once("://").map_or(self.url.as_str(), |(_, rest)| rest);
        rest.split(['?', '#']).next().unwrap_or_default()
    }

    /// The host alone, without port, path or query: the part that is never a
    /// credential. A stored URL passed `DestinationPolicy::validate_url`, so
    /// there is no userinfo to skip.
    pub fn host(&self) -> &str {
        let authority = self.target().split('/').next().unwrap_or_default();
        match authority.strip_prefix('[') {
            Some(v6) => v6.split(']').next().unwrap_or_default(),
            None => authority.split(':').next().unwrap_or_default(),
        }
    }

    /// What an audit entry about this webhook says of it.
    pub fn audit_detail(&self) -> String {
        format!("id={} host={}", self.id, self.host())
    }
}

impl std::str::FromStr for WebhookEvent {
    type Err = UnknownEvent;

    fn from_str(name: &str) -> Result<Self, UnknownEvent> {
        Self::ALL
            .into_iter()
            .find(|event| event.as_str() == name)
            .ok_or_else(|| UnknownEvent(name.to_owned()))
    }
}

/// A name that is none of [`WebhookEvent::ALL`]'s.
#[derive(Debug)]
pub struct UnknownEvent(pub String);

impl fmt::Display for UnknownEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let known = WebhookEvent::ALL.map(WebhookEvent::as_str).join(", ");
        write!(f, "'{}' is no webhook event (one of: {known})", self.0)
    }
}

impl std::error::Error for UnknownEvent {}

/// The stored record. In a collection `without_history`: an archived
/// copy would be an old secret at rest; see
/// [`crate::storage::history`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct StoredWebhook {
    #[serde(flatten)]
    pub(crate) hook: Webhook,
    pub(crate) secret: WebhookSecret,
    /// When the last manual redelivery was queued, in Unix milliseconds; what
    /// rate-limits them across processes.
    pub(crate) redelivered_at_ms: u64,
}

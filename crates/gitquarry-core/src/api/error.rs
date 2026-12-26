use crate::storage::ConditionalDeleteRefused;
use crate::storage::remote::AccessLost;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use gitquarry_wire::without_contents;
use serde::Serialize;
use std::borrow::Cow;
use tracing::error;

/// The machine-readable half of an [`ApiError`]. Clients branch on
/// [`Self::as_str`], so a variant's string never changes once released; a
/// new failure gets a new variant instead of reusing a close one.
///
/// The list is closed: [`Self::ALL`] holds every code a `/_api/v1` or
/// `/_packages/*` answer made by core can carry, each with the one status
/// [`Self::status`] gives it, whatever the endpoint. A new code is added to
/// `ALL` in the same change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorCode {
    /// No `Authorization: Bearer` credential at all.
    Unauthenticated,
    /// A bearer credential that is malformed, unknown, revoked, expired, or
    /// whose owner no longer exists. Not split further, so a caller probing
    /// secrets learns nothing about which of those it hit.
    InvalidToken,
    Forbidden,
    NotFound,
    MethodNotAllowed,
    /// A `cursor` this server did not issue for this listing.
    InvalidCursor,
    InvalidParameter,
    /// A request body over the size a write accepts.
    RequestTooLarge,
    /// An `Idempotency-Key` this token already used for a different request.
    IdempotencyKeyReused,
    /// An `Idempotency-Key` whose first request is still running.
    IdempotencyKeyInUse,
    /// Over a rate limit: the token's own, its client address's for failed
    /// credentials, or a fork's turn that never came
    /// ([`crate::copy_slots`]). `Retry-After` says when to try again.
    RateLimited,
    /// The answer is over the instance's `[api] max_response_bytes`; a
    /// smaller `limit` or a narrower path asks for less.
    ResponseTooLarge,
    /// A create or fork whose destination name a live repo already holds,
    /// or a branch a commit would create that already exists.
    AlreadyExists,
    /// The thing being changed was changed by someone else between this
    /// request reading it and writing it; nothing was written. A retry
    /// (under a new `Idempotency-Key`) applies on top of the newer state.
    EditConflict,
    /// An `If-Match` that names none of the resource's current version:
    /// someone changed it since the client read it. Nothing was written;
    /// read it again for the new `ETag`.
    PreconditionFailed,
    /// The merge request isn't in a status or draft state that allows the
    /// action: closing a closed one, editing or merging a merged one,
    /// merging a draft.
    InvalidState,
    /// A review names a source head that is no longer the source branch's
    /// head, or a commit's `base_sha` is no longer its branch's head: read
    /// the branch again and act on what is there now.
    StaleHead,
    /// A merge a gate refuses for now: changes requested, required
    /// reviewers missing, a fast-forward of diverged branches, a branch
    /// that is gone.
    MergeBlocked,
    /// The merge would conflict; nothing was written. The message names
    /// the conflicting paths.
    MergeConflict,
    /// Adding the repos would take the token past the most repos one token
    /// may name; nothing was added.
    TokenScopeFull,
    /// The change would leave a group with no owner; nothing was written.
    LastOwner,
    /// `/_packages/*` or `/_api/v1/packages` on an instance without
    /// `[artifacts]`.
    ArtifactsUnavailable,
    /// `/_packages/*` or `/_api/v1/packages` couldn't reach
    /// `gitquarry-artifacts`, or it took too long to answer.
    ArtifactsUnreachable,
    /// A tracker endpoint on an instance without `[tracker]`, or whose
    /// `gitquarry-tracker` didn't answer, refused core's own call or failed
    /// on it. Nothing in the request is at fault.
    TrackerUnavailable,
    Internal,
}

impl ErrorCode {
    /// Every code, in the order the docs/api.md table lists them.
    pub const ALL: [ErrorCode; 25] = [
        ErrorCode::Unauthenticated,
        ErrorCode::InvalidToken,
        ErrorCode::Forbidden,
        ErrorCode::NotFound,
        ErrorCode::MethodNotAllowed,
        ErrorCode::InvalidCursor,
        ErrorCode::InvalidParameter,
        ErrorCode::RequestTooLarge,
        ErrorCode::IdempotencyKeyReused,
        ErrorCode::IdempotencyKeyInUse,
        ErrorCode::RateLimited,
        ErrorCode::ResponseTooLarge,
        ErrorCode::AlreadyExists,
        ErrorCode::EditConflict,
        ErrorCode::PreconditionFailed,
        ErrorCode::InvalidState,
        ErrorCode::StaleHead,
        ErrorCode::MergeBlocked,
        ErrorCode::MergeConflict,
        ErrorCode::TokenScopeFull,
        ErrorCode::LastOwner,
        ErrorCode::ArtifactsUnavailable,
        ErrorCode::ArtifactsUnreachable,
        ErrorCode::TrackerUnavailable,
        ErrorCode::Internal,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::Unauthenticated => "unauthenticated",
            ErrorCode::InvalidToken => "invalid_token",
            ErrorCode::Forbidden => "forbidden",
            ErrorCode::NotFound => "not_found",
            ErrorCode::MethodNotAllowed => "method_not_allowed",
            ErrorCode::InvalidCursor => "invalid_cursor",
            ErrorCode::InvalidParameter => "invalid_parameter",
            ErrorCode::RequestTooLarge => "request_too_large",
            ErrorCode::IdempotencyKeyReused => "idempotency_key_reused",
            ErrorCode::IdempotencyKeyInUse => "idempotency_key_in_use",
            ErrorCode::RateLimited => "rate_limited",
            ErrorCode::ResponseTooLarge => "response_too_large",
            ErrorCode::AlreadyExists => "already_exists",
            ErrorCode::EditConflict => "edit_conflict",
            ErrorCode::PreconditionFailed => "precondition_failed",
            ErrorCode::InvalidState => "invalid_state",
            ErrorCode::StaleHead => "stale_head",
            ErrorCode::MergeBlocked => "merge_blocked",
            ErrorCode::MergeConflict => "merge_conflict",
            ErrorCode::TokenScopeFull => "token_scope_full",
            ErrorCode::LastOwner => "last_owner",
            ErrorCode::ArtifactsUnavailable => "artifacts_unavailable",
            ErrorCode::ArtifactsUnreachable => "artifacts_unreachable",
            ErrorCode::TrackerUnavailable => "tracker_unavailable",
            ErrorCode::Internal => "internal",
        }
    }

    pub fn status(self) -> StatusCode {
        match self {
            ErrorCode::Unauthenticated | ErrorCode::InvalidToken => StatusCode::UNAUTHORIZED,
            ErrorCode::Forbidden => StatusCode::FORBIDDEN,
            ErrorCode::NotFound => StatusCode::NOT_FOUND,
            ErrorCode::MethodNotAllowed => StatusCode::METHOD_NOT_ALLOWED,
            ErrorCode::InvalidCursor | ErrorCode::InvalidParameter | ErrorCode::ResponseTooLarge => {
                StatusCode::BAD_REQUEST
            }
            ErrorCode::RequestTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            ErrorCode::IdempotencyKeyReused => StatusCode::UNPROCESSABLE_ENTITY,
            ErrorCode::IdempotencyKeyInUse
            | ErrorCode::AlreadyExists
            | ErrorCode::EditConflict
            | ErrorCode::InvalidState
            | ErrorCode::StaleHead
            | ErrorCode::MergeBlocked
            | ErrorCode::MergeConflict
            | ErrorCode::TokenScopeFull
            | ErrorCode::LastOwner => StatusCode::CONFLICT,
            ErrorCode::PreconditionFailed => StatusCode::PRECONDITION_FAILED,
            ErrorCode::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            ErrorCode::ArtifactsUnavailable | ErrorCode::TrackerUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::ArtifactsUnreachable => StatusCode::BAD_GATEWAY,
            ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// What the code means, for the docs/api.md table and `gq` help.
    pub fn description(self) -> &'static str {
        match self {
            ErrorCode::Unauthenticated => "No bearer credential was sent.",
            ErrorCode::InvalidToken => "The bearer token is malformed, unknown, revoked, expired or its owner is gone.",
            ErrorCode::Forbidden => "The token's scopes, ceiling, paths or owner's permission don't allow this.",
            ErrorCode::NotFound => {
                "No such endpoint, repo, revision, path, merge request, release, package, user, group or token for this token."
            }
            ErrorCode::MethodNotAllowed => "The endpoint doesn't take that HTTP method.",
            ErrorCode::InvalidCursor => "The `cursor` was not issued for this listing.",
            ErrorCode::InvalidParameter => "A query parameter, header, path or JSON body field is missing or invalid.",
            ErrorCode::RequestTooLarge => "The request body is over what the write accepts.",
            ErrorCode::IdempotencyKeyReused => "The `Idempotency-Key` was already used for a different request.",
            ErrorCode::IdempotencyKeyInUse => "The first request with this `Idempotency-Key` is still running.",
            ErrorCode::RateLimited => {
                "Over the token's rate limit, the client address's for failed credentials, or the limit of copies at once."
            }
            ErrorCode::ResponseTooLarge => "The answer is over the instance's `[api] max_response_bytes`.",
            ErrorCode::AlreadyExists => "A repo, release, branch, user or group with that name already exists.",
            ErrorCode::EditConflict => "The thing changed between the read and the write; nothing was written.",
            ErrorCode::PreconditionFailed => "`If-Match` names an older version of the resource; nothing was written.",
            ErrorCode::InvalidState => {
                "The merge request's status or draft state, or a group's subgroups, don't allow the action."
            }
            ErrorCode::StaleHead => "The review or commit names a head that is no longer the branch's head.",
            ErrorCode::MergeBlocked => {
                "A gate refuses the merge for now: reviews, a diverged fast-forward, a gone branch."
            }
            ErrorCode::MergeConflict => "The merge would conflict; nothing was written.",
            ErrorCode::TokenScopeFull => "Adding the repos would pass the most repos one token may name.",
            ErrorCode::LastOwner => "The change would leave a group without an owner; nothing was written.",
            ErrorCode::ArtifactsUnavailable => "A package request on an instance without `[artifacts]`.",
            ErrorCode::ArtifactsUnreachable => "The package registry didn't answer or stalled.",
            ErrorCode::TrackerUnavailable => "The issue tracker isn't configured, or didn't answer core.",
            ErrorCode::Internal => "A server-side failure; the details are in the server log, not in the answer.",
        }
    }

    /// The next step when the failing site has no more specific one: what
    /// the caller does to fix the request, or to get the same answer again.
    pub fn default_hint(self) -> &'static str {
        match self {
            ErrorCode::Unauthenticated => "send `Authorization: Bearer <token>` with an API access token",
            ErrorCode::InvalidToken => "create an API token with `gq login` or in the web UI and send it whole",
            ErrorCode::Forbidden => "use a token whose scopes and ceiling allow this, see `GET /_api/v1/whoami`",
            ErrorCode::NotFound => {
                "check the path, repo name and `rev`; `GET /_api/v1/whoami` lists what the token names"
            }
            ErrorCode::MethodNotAllowed => "use the method the endpoint documents",
            ErrorCode::InvalidCursor => "pass back `next_cursor` from the previous page unchanged, or omit `cursor`",
            ErrorCode::InvalidParameter => "fix the field the message names and resend the request",
            ErrorCode::RequestTooLarge => "send a smaller body",
            ErrorCode::IdempotencyKeyReused => "use a new `Idempotency-Key` for a new request",
            ErrorCode::IdempotencyKeyInUse => "retry the same request in a few seconds to get its answer",
            ErrorCode::RateLimited => "wait the seconds `Retry-After` gives, then retry",
            ErrorCode::ResponseTooLarge => "ask for fewer items with `limit`, or for a narrower path",
            ErrorCode::AlreadyExists => "pick another name",
            ErrorCode::EditConflict => "read the current state and retry under a new `Idempotency-Key`",
            ErrorCode::PreconditionFailed => {
                "GET the resource again and retry with its new `ETag` under a new `Idempotency-Key`"
            }
            ErrorCode::InvalidState => "view the merge request and act on the state it is in now",
            ErrorCode::StaleHead => {
                "read the current head again (the merge request's `head_sha`, or the branch's) and retry on it"
            }
            ErrorCode::MergeBlocked => "view the merge request, satisfy what the message names, then retry",
            ErrorCode::MergeConflict => {
                "merge the target branch into the source, resolve the conflicts, push and retry"
            }
            ErrorCode::TokenScopeFull => "use another token for the rest of the repos",
            ErrorCode::LastOwner => "make another member an owner first, then retry",
            ErrorCode::ArtifactsUnavailable => "an operator enables it with an `[artifacts]` section in gitquarry.toml",
            ErrorCode::ArtifactsUnreachable => {
                "retry later; if it persists, an operator should check gitquarry-artifacts"
            }
            ErrorCode::TrackerUnavailable => {
                "retry later; an operator enables `[tracker]` in gitquarry.toml or checks gitquarry-tracker"
            }
            ErrorCode::Internal => "retry later; if it persists, an operator should check the server log",
        }
    }
}

/// Every `/_api/v1` failure, answered as `{"code", "message", "hint"}` with
/// the status [`ErrorCode::status`] gives. `hint` is always a string: the
/// one set with [`Self::with_hint`], else [`ErrorCode::default_hint`].
/// `message` and `hint` are for a human or an agent to read and may be
/// reworded; only `code` is part of the contract.
#[derive(Debug)]
pub struct ApiError {
    code: ErrorCode,
    message: Cow<'static, str>,
    hint: Option<Cow<'static, str>>,
}

#[derive(Serialize)]
struct Body<'a> {
    code: &'static str,
    message: &'a str,
    hint: &'a str,
}

impl ApiError {
    pub fn new(code: ErrorCode, message: impl Into<Cow<'static, str>>) -> Self {
        ApiError {
            code,
            message: message.into(),
            hint: None,
        }
    }

    pub fn with_hint(mut self, hint: impl Into<Cow<'static, str>>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Logs `err` and answers with a generic message: a storage or
    /// decryption failure can name keys and internals the caller has no
    /// business seeing. A [`ConditionalDeleteRefused`] is the exception, since
    /// retrying never helps and the operator may be the one asking. So is an
    /// [`AccessLost`], which is a refusal and no failure: any write can end in
    /// one, and its message is meant for the caller.
    pub fn internal(err: &anyhow::Error) -> Self {
        if let Some(lost) = AccessLost::of(err) {
            return lost.into();
        }
        error!(error = %without_contents(err), "api request failed");
        if err.is::<ConditionalDeleteRefused>() {
            return ApiError::new(ErrorCode::Internal, "the bucket refused the delete").with_hint(
                "an operator has to set `allow_unconditional_delete` for the bucket, see docs/configuration.md",
            );
        }
        ApiError::new(ErrorCode::Internal, "internal error")
    }

    pub fn code(&self) -> ErrorCode {
        self.code
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn hint(&self) -> &str {
        self.hint.as_deref().unwrap_or_else(|| self.code.default_hint())
    }
}

impl From<AccessLost> for ApiError {
    fn from(lost: AccessLost) -> Self {
        let code = match lost {
            AccessLost::Credential => ErrorCode::InvalidToken,
            AccessLost::Repo => return super::repos::no_such_repo(),
            AccessLost::Archived => return super::repos::archived(),
            AccessLost::Permission => ErrorCode::Forbidden,
            AccessLost::Unchecked => ErrorCode::Internal,
        };
        ApiError::new(code, lost.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = Body {
            code: self.code.as_str(),
            message: &self.message,
            hint: self.hint(),
        };
        let bytes = serde_json::to_vec(&body)
            .unwrap_or_else(|_| br#"{"code":"internal","message":"internal error","hint":""}"#.to_vec());
        let mut response = (
            self.code.status(),
            [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
            bytes,
        )
            .into_response();
        // RFC 6750 section 3: a 401 names the scheme it wants, and a
        // rejected token says so with `error="invalid_token"`.
        let challenge = match self.code {
            ErrorCode::Unauthenticated => Some(r#"Bearer realm="gitquarry""#),
            ErrorCode::InvalidToken => Some(r#"Bearer realm="gitquarry", error="invalid_token""#),
            _ => None,
        };
        if let Some(challenge) = challenge {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static(challenge));
        }
        response
    }
}

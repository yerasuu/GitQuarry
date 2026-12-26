//! Every failure a `/_packages/*` route answers, as `{"code", "message",
//! "hint"}` JSON: the shape core's `/_api/v1` uses, so core's proxy can pass
//! the body through untouched. Clients branch on `code` only; `message` and
//! `hint` may be reworded.

use crate::core_client::CoreUnavailable;
use crate::error::Refused;
use crate::storage::cas::Contended;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use gitquarry_config::ConditionalDeleteRefused;
use gitquarry_wire::artifacts::NO_SUCH_PACKAGE_HINT;
use gitquarry_wire::without_contents;
use serde::Serialize;
use std::borrow::Cow;
use tokio::sync::TryAcquireError;

/// What a `busy` answer tells the client to wait
/// ([RFC 9110 section 10.2.3](https://www.rfc-editor.org/rfc/rfc9110#section-10.2.3)).
/// A lost compare-and-swap clears within milliseconds and a transfer slot
/// whenever one finishes, so this is a floor, not a promise.
const RETRY_AFTER_SECS: &str = "2";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ErrorCode {
    /// No caller identity: the request reached artifacts anonymously.
    Unauthenticated,
    Forbidden,
    NotFound,
    InvalidParameter,
    /// An upload whose bytes don't match its declared sha256, sha1 or
    /// integrity.
    IntegrityMismatch,
    RequestTooLarge,
    QuotaExceeded,
    /// The packument is over `max_packument_bytes`.
    PackumentTooLarge,
    VersionExists,
    /// The package has `max_versions_per_package` versions already.
    TooManyVersions,
    /// The package name belongs to another namespace.
    PackageNameTaken,
    /// A delete of the package has started and not finished.
    PackageDeleting,
    /// An npm unpublish based on a packument that is no longer current.
    StaleRevision,
    /// An npm scope published through a namespace of another name.
    ScopeMismatch,
    /// Core couldn't be asked for the permission decision.
    CoreUnavailable,
    /// Too many concurrent writes to one owner's or package's record, or
    /// every download or publish slot is taken; the same request can simply
    /// be sent again, after the `Retry-After` the answer carries.
    Busy,
    Internal,
}

impl ErrorCode {
    fn as_str(self) -> &'static str {
        match self {
            ErrorCode::Unauthenticated => "unauthenticated",
            ErrorCode::Forbidden => "forbidden",
            ErrorCode::NotFound => "not_found",
            ErrorCode::InvalidParameter => "invalid_parameter",
            ErrorCode::IntegrityMismatch => "integrity_mismatch",
            ErrorCode::RequestTooLarge => "request_too_large",
            ErrorCode::QuotaExceeded => "quota_exceeded",
            ErrorCode::PackumentTooLarge => "packument_too_large",
            ErrorCode::VersionExists => "version_exists",
            ErrorCode::TooManyVersions => "too_many_versions",
            ErrorCode::PackageNameTaken => "package_name_taken",
            ErrorCode::PackageDeleting => "package_deleting",
            ErrorCode::StaleRevision => "stale_revision",
            ErrorCode::ScopeMismatch => "scope_mismatch",
            ErrorCode::CoreUnavailable => "core_unavailable",
            ErrorCode::Busy => "busy",
            ErrorCode::Internal => "internal",
        }
    }

    fn status(self) -> StatusCode {
        match self {
            ErrorCode::Unauthenticated => StatusCode::UNAUTHORIZED,
            ErrorCode::Forbidden | ErrorCode::ScopeMismatch => StatusCode::FORBIDDEN,
            ErrorCode::NotFound => StatusCode::NOT_FOUND,
            ErrorCode::InvalidParameter | ErrorCode::IntegrityMismatch => StatusCode::BAD_REQUEST,
            ErrorCode::RequestTooLarge | ErrorCode::QuotaExceeded | ErrorCode::PackumentTooLarge => {
                StatusCode::PAYLOAD_TOO_LARGE
            }
            ErrorCode::VersionExists
            | ErrorCode::TooManyVersions
            | ErrorCode::PackageNameTaken
            | ErrorCode::PackageDeleting
            | ErrorCode::StaleRevision => StatusCode::CONFLICT,
            ErrorCode::CoreUnavailable => StatusCode::BAD_GATEWAY,
            ErrorCode::Busy => StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

#[derive(Debug)]
pub(crate) struct ApiError {
    code: ErrorCode,
    message: Cow<'static, str>,
    hint: Option<Cow<'static, str>>,
}

#[derive(Serialize)]
struct Body<'a> {
    code: &'static str,
    message: &'a str,
    hint: Option<&'a str>,
}

impl ApiError {
    pub(crate) fn new(code: ErrorCode, message: impl Into<Cow<'static, str>>) -> Self {
        ApiError {
            code,
            message: message.into(),
            hint: None,
        }
    }

    pub(crate) fn with_hint(mut self, hint: impl Into<Cow<'static, str>>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// For an error from `crate::validate`, whose messages name the field
    /// and the rule but never the value, so they are safe to send back.
    pub(crate) fn invalid(err: &anyhow::Error) -> Self {
        ApiError::new(ErrorCode::InvalidParameter, err.to_string())
    }

    pub(crate) fn code(&self) -> ErrorCode {
        self.code
    }

    pub(crate) fn not_found(what: &'static str) -> Self {
        ApiError::new(ErrorCode::NotFound, what)
    }

    pub(crate) fn refused(refused: &Refused) -> Self {
        let code = match refused {
            Refused::BlobTooLarge { .. } | Refused::ManifestTooLarge { .. } => ErrorCode::RequestTooLarge,
            Refused::QuotaExceeded { .. } => ErrorCode::QuotaExceeded,
            Refused::PackumentTooLarge { .. } => ErrorCode::PackumentTooLarge,
            Refused::VersionExists => ErrorCode::VersionExists,
            Refused::TooManyVersions { .. } => ErrorCode::TooManyVersions,
            Refused::PackageOwnedElsewhere => ErrorCode::PackageNameTaken,
            Refused::PackageBeingDeleted => ErrorCode::PackageDeleting,
            Refused::NoSuchPackage => ErrorCode::NotFound,
            Refused::AccessLost => ErrorCode::Forbidden,
            Refused::DigestMismatch => ErrorCode::IntegrityMismatch,
        };
        let error = ApiError::new(code, refused.to_string());
        match refused {
            Refused::VersionExists => error.with_hint("publish it under a new version"),
            Refused::TooManyVersions { .. } => {
                error.with_hint("delete old versions (npm unpublish, or DELETE under /_api/v1/packages; a maintainer of the namespace can) or ask an operator to raise max_versions_per_package")
            }
            Refused::ManifestTooLarge { .. } => error.with_hint("shorten the readme or other large manifest fields"),
            Refused::QuotaExceeded { .. } => {
                error.with_hint("delete unused packages or versions (npm unpublish, or DELETE under /_api/v1/packages; a maintainer of the namespace can) or ask an operator for more quota")
            }
            Refused::PackageBeingDeleted => {
                error.with_hint("retry once it is deleted; if this persists, the delete failed part-way: send it again")
            }
            Refused::NoSuchPackage => error.with_hint(NO_SUCH_PACKAGE_HINT),
            Refused::PackumentTooLarge { .. } => error.with_hint(
                "ask an operator to raise max_packument_bytes, or keep the package's version count down; npm install is sent the abbreviated metadata instead, other clients can ask for application/vnd.npm.install-v1+json",
            ),
            _ => error,
        }
    }
}

/// A full set of transfer slots (`max_concurrent_downloads`,
/// `max_concurrent_publishes`) is load, the same answer as a [`Contended`]
/// record.
impl From<TryAcquireError> for ApiError {
    fn from(err: TryAcquireError) -> Self {
        match err {
            TryAcquireError::NoPermits => ApiError::new(
                ErrorCode::Busy,
                "this server is running as many downloads or publishes as it allows",
            )
            .with_hint("retry the request"),
            // Nothing closes the state's semaphores, so this would be a bug here.
            TryAcquireError::Closed => {
                tracing::error!(target: "gitquarry_artifacts::web", "transfer slots closed");
                ApiError::new(ErrorCode::Internal, "internal error")
            }
        }
    }
}

/// A [`Refused`] is the client's to act on and says so; a [`CoreUnavailable`]
/// is a 502 and a [`Contended`] a 503 to retry. Anything else can quote an S3 key or core's URL, so it is
/// logged in full and answered with a fixed sentence, which for a
/// [`ConditionalDeleteRefused`] says what an operator has to do.
impl From<anyhow::Error> for ApiError {
    fn from(err: anyhow::Error) -> Self {
        if let Some(refused) = err.downcast_ref::<Refused>() {
            return ApiError::refused(refused);
        }
        if err.is::<Contended>() {
            tracing::warn!(target: "gitquarry_artifacts::web", error = %without_contents(&err), "package request lost to concurrent writes");
            return ApiError::new(ErrorCode::Busy, Contended.to_string()).with_hint("retry the request");
        }
        if err.is::<CoreUnavailable>() {
            tracing::error!(target: "gitquarry_artifacts::web", error = %format!("{err:#}"), "call to gitquarry-core failed");
            return ApiError::new(ErrorCode::CoreUnavailable, "gitquarry-core request failed");
        }
        tracing::error!(target: "gitquarry_artifacts::web", error = %without_contents(&err), "package request failed");
        if err.is::<ConditionalDeleteRefused>() {
            return ApiError::new(ErrorCode::Internal, "the bucket refused the delete").with_hint(
                "an operator has to set `allow_unconditional_delete` in gitquarry-artifacts.toml, see docs/configuration.md",
            );
        }
        ApiError::new(ErrorCode::Internal, "internal error")
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = Body {
            code: self.code.as_str(),
            message: &self.message,
            hint: self.hint.as_deref(),
        };
        let bytes = serde_json::to_vec(&body).unwrap_or_else(|_| br#"{"code":"internal"}"#.to_vec());
        let mut response = (
            self.code.status(),
            [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
            bytes,
        )
            .into_response();
        // RFC 9110 section 15.5.2: a 401 must carry a challenge.
        if self.code == ErrorCode::Unauthenticated {
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static(r#"Bearer realm="gitquarry""#),
            );
        }
        if self.code == ErrorCode::Busy {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static(RETRY_AFTER_SECS));
        }
        response
    }
}

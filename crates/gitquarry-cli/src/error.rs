//! Every failure `gq` reports, and the exit code each class maps to. The
//! codes are a contract for scripts and agents: a class keeps its number
//! once released, and a new class gets a new number.

use serde_json::{Value, json};
use std::fmt;

/// The exit-code table `gq --help` and docs/cli.md print.
pub const EXIT_CODES_HELP: &str = "\
Exit codes:
  0  success
  1  any other error (bad response, local file, config, aborted)
  2  usage error, or a destructive command without --yes and without a terminal
  3  not authenticated or not allowed (HTTP 401, 403, no token configured)
  4  not found (HTTP 404)
  5  conflict or failed precondition (HTTP 409, 412)
  6  rate limited (HTTP 429; the message says when to retry)
  7  network or transport failure (DNS, refused connection, TLS, timeout)
  8  server error (HTTP 5xx)

With --json, a failure also prints {\"error\": {\"status\", \"code\", \"message\", \"hint\"}} on stdout.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Generic,
    Usage,
    Auth,
    NotFound,
    Conflict,
    RateLimited,
    Network,
    Server,
}

impl Class {
    fn exit_code(self) -> u8 {
        match self {
            Class::Generic => 1,
            Class::Usage => 2,
            Class::Auth => 3,
            Class::NotFound => 4,
            Class::Conflict => 5,
            Class::RateLimited => 6,
            Class::Network => 7,
            Class::Server => 8,
        }
    }

    fn of_status(status: u16) -> Class {
        match status {
            401 | 403 => Class::Auth,
            404 => Class::NotFound,
            409 | 412 => Class::Conflict,
            429 => Class::RateLimited,
            500..=599 => Class::Server,
            _ => Class::Generic,
        }
    }
}

/// One failure. `code` is the server's error code for an HTTP error and a
/// client-side one otherwise (`usage`, `not_logged_in`, `config`,
/// `network`, `io`, `invalid_response`, `aborted`); `message` and `hint`
/// are for a reader and never hold the token.
#[derive(Debug)]
pub struct Error {
    class: Class,
    status: Option<u16>,
    code: String,
    message: String,
    hint: Option<String>,
    retry_after: Option<String>,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    fn new(class: Class, code: &str, message: impl Into<String>) -> Error {
        Error {
            class,
            status: None,
            code: code.to_string(),
            message: message.into(),
            hint: None,
            retry_after: None,
        }
    }

    pub fn is_not_found(&self) -> bool {
        self.class == Class::NotFound
    }

    /// Whether the request got no usable answer, so that a write may or may
    /// not have been made. Repeating it under the same `Idempotency-Key`
    /// settles it.
    pub fn is_answer_lost(&self) -> bool {
        self.class == Class::Network || matches!(self.code.as_str(), "idempotency_key_in_use" | "invalid_response")
    }

    /// Whether the answer wasn't in the shape every GitQuarry endpoint gives its
    /// errors, so that something else wrote it: a proxy, or a page.
    pub fn is_foreign(&self) -> bool {
        self.code == "invalid_response" || self.code.starts_with("http_")
    }

    pub fn is_server_failure(&self) -> bool {
        self.class == Class::Server
    }

    /// The `Retry-After` of a 429, which refused the request before running
    /// it. Not a 503's: a write behind one may have been made.
    pub fn rate_limit_wait(&self) -> Option<&str> {
        self.retry_after.as_deref().filter(|_| self.class == Class::RateLimited)
    }

    pub fn map_hint(mut self, change: impl FnOnce(String) -> String) -> Error {
        self.hint = Some(change(self.hint.unwrap_or_default()));
        self
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Error {
        self.hint = Some(hint.into());
        self
    }

    pub fn usage(message: impl Into<String>) -> Error {
        Error::new(Class::Usage, "usage", message)
    }

    pub fn not_logged_in(message: impl Into<String>) -> Error {
        Error::new(Class::Auth, "not_logged_in", message)
    }

    pub fn config(message: impl Into<String>) -> Error {
        Error::new(Class::Generic, "config", message)
    }

    pub fn network(message: impl Into<String>) -> Error {
        Error::new(Class::Network, "network", message)
    }

    pub fn io(message: impl Into<String>) -> Error {
        Error::new(Class::Generic, "io", message)
    }

    pub fn invalid_response(message: impl Into<String>) -> Error {
        Error::new(Class::Generic, "invalid_response", message)
    }

    /// A repo name that resolves to no repo the token can read. Classed and
    /// coded as the server's `not_found`, with no HTTP status: the lookup
    /// itself succeeded, with no match.
    pub fn repo_not_found(repo: &impl fmt::Display) -> Error {
        Error::new(Class::NotFound, "not_found", format!("no repo {repo} for this token"))
            .with_hint("check the name (namespace/name); the token must name the repo, see `gq api GET /whoami`")
    }

    /// A user or group name that resolves to nothing the token sees,
    /// classed and coded as [`Self::repo_not_found`] is.
    pub fn name_not_found(message: impl Into<String>, hint: impl Into<String>) -> Error {
        Error::new(Class::NotFound, "not_found", message).with_hint(hint)
    }

    pub fn aborted() -> Error {
        Error::new(Class::Generic, "aborted", "aborted, nothing was changed")
    }

    /// An HTTP error answer. `body` is the server's `{code, message, hint}`
    /// when it sent one; anything else (a proxy's HTML page) keeps only the
    /// status.
    pub fn http(status: u16, body: &[u8], retry_after: Option<String>) -> Error {
        let parsed: Option<Value> = serde_json::from_slice(body).ok();
        let text = |key: &str| {
            parsed
                .as_ref()
                .and_then(|v| v.get(key))
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        let code = text("code").unwrap_or_else(|| format!("http_{status}"));
        let message = text("message").unwrap_or_else(|| format!("the server answered HTTP {status}"));
        let mut error = Error::new(Class::of_status(status), &code, message);
        error.status = Some(status);
        error.hint = text("hint");
        if let Some(after) = &retry_after
            && error.hint.is_none()
        {
            error.hint = Some(format!("retry after {after} seconds"));
        }
        error.retry_after = retry_after;
        error
    }

    pub fn exit_code(&self) -> u8 {
        self.class.exit_code()
    }

    /// The `{"error": {...}}` document `--json` prints on stdout.
    pub fn to_json(&self) -> Value {
        let mut error = json!({
            "status": self.status,
            "code": self.code,
            "message": self.message,
            "hint": self.hint,
        });
        if let Some(after) = &self.retry_after {
            error["retry_after"] = json!(after);
        }
        json!({ "error": error })
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.status {
            Some(status) => write!(f, "HTTP {status} {}: {}", self.code, self.message)?,
            None => write!(f, "{}", self.message)?,
        }
        if let Some(after) = &self.retry_after {
            write!(f, " (Retry-After: {after}s)")?;
        }
        if let Some(hint) = &self.hint {
            write!(f, " (hint: {hint})")?;
        }
        Ok(())
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Error {
        Error::io(e.to_string())
    }
}

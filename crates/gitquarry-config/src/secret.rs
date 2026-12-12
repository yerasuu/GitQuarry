//! Secret config values and where they come from.
//!
//! A secret string in any gitquarry config may be written three ways:
//!
//! - a literal: `passphrase = "hunter2"`;
//! - `env:NAME`: the value of environment variable `NAME`;
//! - `file:/abs/path`: the file's contents, minus one trailing newline
//!   (`\n` or `\r\n`), as Docker secrets and systemd credentials write them.
//!
//! A literal that itself starts with `env:`, `file:` or `literal:` is written
//! with a `literal:` prefix, which is stripped once: `"literal:env:x"` is the
//! literal `env:x`.
//!
//! Sources apply to every [`Secret`] field, and to the S3/R2 credentials of an
//! `s3db` backend table (any table with a `driver` key): `access_key_id` and
//! `secret_access_key`.

use serde::{Deserialize, Deserializer};
use std::borrow::Cow;
use std::fmt;
use std::path::Path;

/// `BackendConfig` is defined in `s3db` with plain `String` fields, so its
/// credentials can't be [`Secret`]s: these keys are resolved on the parsed
/// TOML before it reaches that type, and keep their type there.
const BACKEND_SECRET_KEYS: [&str; 2] = ["access_key_id", "secret_access_key"];

/// A secret config value, already resolved from its source.
///
/// Its `Debug` prints `Secret(***)` and it has neither `Display` nor
/// `Serialize`, so a config struct holding one can be logged or put in an
/// error without leaking it; [`Secret::expose`] is the only way to read it.
///
/// Deserialising one resolves its source (see the module doc), so a missing
/// variable or an unreadable, empty or relative file fails the whole config
/// load. The error names the source, never a value.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    /// The resolved value, for handing to whatever authenticates with it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

/// A value built in code is taken as a literal: no source is resolved.
impl From<String> for Secret {
    fn from(value: String) -> Self {
        Secret(value)
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        resolve(&raw).map(Secret).map_err(serde::de::Error::custom)
    }
}

/// How a value written into a config file must be spelled to be read back
/// as exactly that literal: prefixed with `literal:` when it would otherwise
/// be taken for a source.
pub fn literal_source(value: &str) -> Cow<'_, str> {
    if ["literal:", "env:", "file:"]
        .iter()
        .any(|prefix| value.starts_with(prefix))
    {
        Cow::Owned(format!("literal:{value}"))
    } else {
        Cow::Borrowed(value)
    }
}

/// Resolves `raw` per the module doc. The error text names the source and
/// never holds a resolved value.
pub(crate) fn resolve(raw: &str) -> Result<String, String> {
    if let Some(literal) = raw.strip_prefix("literal:") {
        return Ok(literal.to_owned());
    }
    let value = if let Some(name) = raw.strip_prefix("env:") {
        match std::env::var(name) {
            Ok(value) => value,
            Err(std::env::VarError::NotPresent) => {
                return Err(format!(
                    "secret source `{raw}`: environment variable `{name}` is not set"
                ));
            }
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(format!(
                    "secret source `{raw}`: environment variable `{name}` is not valid UTF-8"
                ));
            }
        }
    } else if let Some(path) = raw.strip_prefix("file:") {
        read_file(raw, Path::new(path))?
    } else {
        return Ok(raw.to_owned());
    };
    if value.is_empty() {
        return Err(format!("secret source `{raw}` is empty"));
    }
    Ok(value)
}

fn read_file(raw: &str, path: &Path) -> Result<String, String> {
    // A relative path would resolve against whatever cwd the process (or a
    // git hook it spawns) happens to run in.
    if !path.is_absolute() {
        return Err(format!("secret source `{raw}`: the path must be absolute"));
    }
    let mut text = std::fs::read_to_string(path).map_err(|e| format!("secret source `{raw}`: {e}"))?;
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    Ok(text)
}

/// Resolves [`BACKEND_SECRET_KEYS`] in every table, at any depth, that has a
/// `driver` key; `prefix` is the dotted path of `table` plus a trailing dot,
/// or empty at the root.
pub(crate) fn resolve_backend_secrets(table: &mut toml::Table, prefix: &str) -> Result<(), String> {
    if table.contains_key("driver") {
        for key in BACKEND_SECRET_KEYS {
            if let Some(toml::Value::String(raw)) = table.get_mut(key) {
                *raw = resolve(raw).map_err(|e| format!("{e}\nin `{prefix}{key}`"))?;
            }
        }
    }
    for (key, value) in table.iter_mut() {
        if let toml::Value::Table(inner) = value {
            resolve_backend_secrets(inner, &format!("{prefix}{key}."))?;
        }
    }
    Ok(())
}

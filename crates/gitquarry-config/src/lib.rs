//! Where each gitquarry binary finds its TOML config file, and how it reads
//! one. The lookup and the read/parse step, with their error wording, live
//! here, along with the schemas of the two modules the server doesn't link
//! ([`tracker`] and [`artifacts`]; the other binaries keep theirs),
//! [`Secret`], the type of every secret value in those schemas,
//! [`child_command`], the environment every child process starts from, and
//! [`open_bucket`], the bucket each config names, and [`open_module_cipher`],
//! which refuses one written by a release this one can't read.

mod absent;
pub mod artifacts;
mod bucket;
mod child_env;
mod cli;
mod data_version;
mod driver;
mod files_keys;
mod overrides;
mod perms;
mod secret;
pub mod tracker;
mod unknown;

use anyhow::{Context, Result, anyhow, bail};
use serde::de::DeserializeOwned;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use tracing::warn;

pub use bucket::open_bucket;
pub use child_env::{NETWORK_ENV, child_command, inherit, inherit_env_sources};
pub use cli::{Parsed, module_args, parse_args};
pub use data_version::{
    CONFIDENTIAL_READER_FLOOR, CURRENT_DATA_VERSION, DATA_VERSION, DATA_VERSION_KEY, QUESTION_READER_FLOOR,
    ReaderFloorError, TIME_READER_FLOOR, open_module_cipher, reader_floor,
};
pub use overrides::set_cli;
pub use secret::{Secret, literal_source};
pub use unknown::{driver_fields, fields, take_unclaimed, take_unclaimed_beside_backend, warn_unknown_keys};

/// The names one binary's config file goes by.
#[derive(Debug)]
pub struct ConfigFile {
    /// Variable naming the file outright; a relative value is taken against
    /// the cwd at resolution time.
    pub env_var: &'static str,
    /// Name looked for in the cwd, then at the root of the enclosing git
    /// repository.
    pub local_name: &'static str,
    /// Name under the user's `<config dir>/gitquarry/` when nothing local is
    /// found.
    pub global_name: &'static str,
}

impl ConfigFile {
    /// Resolution order: `--config` > `env_var` > `local_name` in the cwd > `local_name`
    /// at the git repo root (`git rev-parse --show-toplevel`) >
    /// `<config dir>/gitquarry/<global_name>`, with no further fallback.
    ///
    /// The result is absolute (unless the cwd itself can't be read), since
    /// callers hand it to subprocesses such as git hooks that run with a
    /// different cwd. Only the cwd and git root candidates are checked for
    /// existence: an env path or the user global one is returned as is, so
    /// opening it is what reports a missing file.
    ///
    /// # Errors
    ///
    /// When it falls through to the user global path and the platform has
    /// no user config directory.
    pub fn resolve_path(&self) -> Result<PathBuf> {
        if let Some(from_cli) = overrides::cli_config(self.env_var) {
            return Ok(absolutize(from_cli));
        }
        if let Some(from_env) = std::env::var_os(self.env_var) {
            return Ok(absolutize(PathBuf::from(from_env)));
        }
        if let Some(local) = self.find_local() {
            return Ok(local);
        }
        let base = dirs::config_dir().context("couldn't find the system config directory")?;
        Ok(base.join("gitquarry").join(self.global_name))
    }

    /// [`load_toml`] of this binary's file, with the `--set` flags and
    /// `<PREFIX>__KEY` variables that name its keys applied first
    /// (see [`set_cli`]).
    ///
    /// # Errors
    ///
    /// Those of [`load_toml`], plus an override that can't be applied.
    pub fn load<T: DeserializeOwned>(&self, path: &Path, read_hint: &str) -> Result<T> {
        self.load_prepared(path, read_hint, |_| Ok(()))
    }

    /// [`ConfigFile::load`], handing `prepare` the keys as written, overrides
    /// applied, before the schema or any secret source is looked at: what it
    /// changes is what gets read. It runs even if the load fails after that,
    /// and never for a file that can't be read or isn't TOML.
    ///
    /// # Errors
    ///
    /// Those of [`ConfigFile::load`], and any of `prepare`, as it is.
    pub fn load_prepared<T: DeserializeOwned>(
        &self,
        path: &Path,
        read_hint: &str,
        prepare: impl FnOnce(&mut toml::Table) -> Result<()>,
    ) -> Result<T> {
        load(path, read_hint, Readable::Warn, Some(self.env_var), prepare)
    }

    /// [`ConfigFile::load_prepared`] without the warnings, as
    /// [`load_toml_quiet`].
    ///
    /// # Errors
    ///
    /// Those of [`ConfigFile::load_prepared`].
    pub fn load_quiet<T: DeserializeOwned>(
        &self,
        path: &Path,
        read_hint: &str,
        prepare: impl FnOnce(&mut toml::Table) -> Result<()>,
    ) -> Result<T> {
        load(path, read_hint, Readable::Quiet, Some(self.env_var), prepare)
    }

    /// The keys `--set` and `<PREFIX>__KEY` variables give this binary, as
    /// [`ConfigFile::load`] would apply them to an empty file.
    ///
    /// # Errors
    ///
    /// An override that can't be applied.
    pub fn overrides(&self) -> Result<toml::Table> {
        let mut table = toml::Table::new();
        overrides::apply(&mut table, self.env_var)?;
        Ok(table)
    }

    fn find_local(&self) -> Option<PathBuf> {
        let cwd_candidate = PathBuf::from(self.local_name);
        if cwd_candidate.is_file() {
            return Some(absolutize(cwd_candidate));
        }
        let out = child_command("git")
            .args(["rev-parse", "--show-toplevel"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let root = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if root.is_empty() {
            return None;
        }
        let candidate = PathBuf::from(root).join(self.local_name);
        candidate.is_file().then_some(candidate)
    }
}

fn absolutize(path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        return path;
    }
    match std::env::current_dir() {
        Ok(cwd) => cwd.join(path),
        // Left relative since an unreadable cwd leaves nothing to anchor it
        // to; whatever opens the path next reports the real failure.
        Err(_) => path,
    }
}

/// Reads `path` and parses it as `T`, with no validation beyond the schema.
///
/// Secret sources (`env:`, `file:`, see [`Secret`]) are resolved here: in the
/// [`Secret`] fields of `T`, and in the `access_key_id`/`secret_access_key`
/// of any table with a `driver` key (an `s3db` backend).
///
/// When any of those secrets is written as a literal, the mode of
/// `path` matters too: group or other write is refused, any other group or
/// other bit logs one warning. A file whose secrets are all sources is not
/// checked. Modes are the target's when a path is a symlink.
///
/// `allow_unconditional_delete` beside a `driver` is left out, with a warning:
/// the builds before v0.8.0 needed it on MinIO and R2, and `s3db` refuses it now.
///
/// # Errors
///
/// `couldn't read config <path> (<read_hint>)` when the file can't be read,
/// so `read_hint` should tell the operator how to create one (a permission
/// error names the fix instead of `read_hint`);
/// `invalid config in <path>` when it isn't valid TOML for `T` or a secret
/// source can't be resolved (including a `file:` source group or others can
/// write), with the parser's message (or the source and its key) as the
/// cause, never the line or the value it stopped at, which may be a secret;
/// an error naming `path` and its mode when it holds a literal secret
/// and group or others can write it.
pub fn load_toml<T: DeserializeOwned>(path: &Path, read_hint: &str) -> Result<T> {
    load(path, read_hint, Readable::Warn, None, |_| Ok(()))
}

/// [`load_toml`] without its warnings for a config or `file:` secret that
/// group or others can read; every error stays. For a process that loads the
/// config once per run and repeats it on every run (the pre-receive hook, a
/// new process per push), where the long-running server's own load and
/// `gitquarry config check` already report the same mode.
///
/// # Errors
///
/// Those of [`load_toml`].
pub fn load_toml_quiet<T: DeserializeOwned>(path: &Path, read_hint: &str) -> Result<T> {
    load(path, read_hint, Readable::Quiet, None, |_| Ok(()))
}

/// What a load does about secrets that group or others can read; writable
/// ones are refused either way.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Readable {
    Warn,
    Quiet,
}

fn load<T: DeserializeOwned>(
    path: &Path,
    read_hint: &str,
    readable: Readable,
    overrides: Option<&str>,
    prepare: impl FnOnce(&mut toml::Table) -> Result<()>,
) -> Result<T> {
    let unreadable = || format!("couldn't read config {} ({read_hint})", path.display());
    // A file that exists but this user can't open is not one to create: the
    // usual case is a host file mode 0600 owned by the operator, mounted into
    // a container whose process isn't root.
    let mut file = File::open(path).map_err(|e| match e.kind() {
        ErrorKind::PermissionDenied => anyhow!(e).context(format!(
            "couldn't read config {} (the user this process runs as has no read permission on it: \
             make that user its owner, mode 0600; the container image runs as uid 10001)",
            path.display()
        )),
        _ => anyhow!(e).context(unreadable()),
    })?;
    let mode = perms::mode(&file).with_context(unreadable)?;
    let mut text = String::new();
    file.read_to_string(&mut text).with_context(unreadable)?;
    let invalid = || format!("invalid config in {}", path.display());
    let mut table = parse_table(&text).with_context(invalid)?;
    if let Some(env_var) = overrides {
        overrides::apply(&mut table, env_var).with_context(invalid)?;
    }
    let retired = unknown::take_retired(&mut table, "");
    if readable == Readable::Warn {
        for key in retired {
            warn!(
                path = %path.display(),
                key,
                "config key without effect, remove it: a delete takes only the version that was read, whether or not \
                 the endpoint has conditional deletes"
            );
        }
    }
    prepare(&mut table)?;
    let (config, literal_seen) = secret::scoped(readable, || {
        secret::resolve_backend_secrets(&mut table, "")
            .map_err(|e| anyhow!(e))
            .with_context(invalid)?;
        table
            .try_into()
            .map_err(|e: toml::de::Error| anyhow!(without_value(&e.to_string())))
            .with_context(invalid)
    });
    let config = config?;
    if literal_seen {
        if mode & perms::GROUP_OTHER_WRITE != 0 {
            bail!(
                "config {} has mode {mode:04o} and holds literal secrets: group or others can write it \
                 (`chmod go-w`, or move the secrets to `env:`/`file:` sources)",
                path.display()
            );
        }
        if mode & perms::GROUP_OTHER_ANY != 0 && readable == Readable::Warn {
            warn!(
                path = %path.display(),
                mode = %format_args!("{mode:04o}"),
                "config holds literal secrets and is not private; consider `chmod 600` or `env:`/`file:` sources"
            );
        }
    }
    Ok(config)
}

/// `text` as TOML, before any schema or secret source.
///
/// # Errors
///
/// `not valid TOML at line N: <reason>`. The parser's own error quotes the
/// whole line, which in these files may hold a secret.
pub fn parse_table(text: &str) -> Result<toml::Table> {
    text.parse().map_err(|e: toml::de::Error| {
        let at = e
            .span()
            .and_then(|span| text.get(..span.start))
            .map(|before| format!(" at line {}", before.matches('\n').count() + 1))
            .unwrap_or_default();
        anyhow!("not valid TOML{at}: {}", e.message())
    })
}

/// serde's "invalid type", "invalid value" and "unknown variant" errors without
/// the value they quote, which may be a secret: unquoted, or under the wrong key.
fn without_value(error: &str) -> String {
    if let Some((_, expected)) = error
        .strip_prefix("unknown variant `")
        .and_then(|e| e.rsplit_once("`, expected "))
    {
        return format!("unknown variant, expected {expected}");
    }
    for what in ["invalid type: ", "invalid value: "] {
        // The last one, since the value may contain the same words.
        if let Some((found, expected)) = error.strip_prefix(what).and_then(|e| e.rsplit_once(", expected ")) {
            let kind = found.split(['"', '`']).next().unwrap_or_default().trim_end();
            return format!("{what}{kind}, expected {expected}");
        }
    }
    error.to_owned()
}

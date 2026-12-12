//! Where each gitquarry binary finds its TOML config file, and how it reads
//! one. Each binary keeps its own schema and validation; only the lookup
//! and the read/parse step, with their error wording, live here, along with
//! [`Secret`], the type of every secret value in those schemas.

mod secret;

use anyhow::{Context, Result, anyhow};
use serde::de::DeserializeOwned;
use std::path::{Path, PathBuf};

pub use secret::{Secret, literal_source};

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
    /// Resolution order: `env_var` > `local_name` in the cwd > `local_name`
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
        if let Some(from_env) = std::env::var_os(self.env_var) {
            return Ok(absolutize(PathBuf::from(from_env)));
        }
        if let Some(local) = self.find_local() {
            return Ok(local);
        }
        let base = dirs::config_dir().context("couldn't find the system config directory")?;
        Ok(base.join("gitquarry").join(self.global_name))
    }

    fn find_local(&self) -> Option<PathBuf> {
        let cwd_candidate = PathBuf::from(self.local_name);
        if cwd_candidate.is_file() {
            return Some(absolutize(cwd_candidate));
        }
        let out = std::process::Command::new("git")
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
/// # Errors
///
/// `couldn't read config <path> (<read_hint>)` when the file can't be read,
/// so `read_hint` should tell the operator how to create one;
/// `invalid config in <path>` when it isn't valid TOML for `T` or a secret
/// source can't be resolved, with the parser's message (or the source and
/// its key) as the cause.
pub fn load_toml<T: DeserializeOwned>(path: &Path, read_hint: &str) -> Result<T> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("couldn't read config {} ({read_hint})", path.display()))?;
    let invalid = || format!("invalid config in {}", path.display());
    let mut table: toml::Table = text.parse().with_context(invalid)?;
    secret::resolve_backend_secrets(&mut table, "")
        .map_err(|e| anyhow!(e))
        .with_context(invalid)?;
    table.try_into().with_context(invalid)
}

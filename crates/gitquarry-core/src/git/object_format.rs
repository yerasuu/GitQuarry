//! A repository's hash algorithm (`extensions.objectFormat`).
//!
//! Every repository this server creates names its format explicitly:
//! `git init` without `--object-format` takes `init.defaultObjectFormat`
//! from whatever git config the server runs under, and git 3.0 moves that
//! default to SHA-256. A repository's format can never change after
//! creation, and a SHA-1 and a SHA-256 repository can't fetch from or push
//! to each other ("the receiving end does not support this repository's
//! hash algorithm"), so leaving the choice to the server's git would split
//! one instance's repos, and the forges they mirror to, by the date each
//! mirror happened to be created. See
//! [git: hash-function-transition](https://git-scm.com/docs/hash-function-transition).

use super::peer_fetch::{run_peer, weigh_refs};
use super::remote_output::MAX_STDOUT;
use super::run_text;
use crate::peer_guard::CheckedPeerUrl;
use anyhow::{Result, bail};
use std::ffi::OsStr;
use std::fmt;
use std::path::Path;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectFormat {
    Sha1,
    Sha256,
}

impl ObjectFormat {
    /// The format whose object ids are as long as `oid`, `None` for a length
    /// neither has. The length alone decides: callers hand this ids git
    /// itself produced (a ref's target, a pack's name), never user input.
    pub fn of_oid(oid: &str) -> Option<Self> {
        match oid.len() {
            40 => Some(ObjectFormat::Sha1),
            64 => Some(ObjectFormat::Sha256),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ObjectFormat::Sha1 => "sha1",
            ObjectFormat::Sha256 => "sha256",
        }
    }
}

impl fmt::Display for ObjectFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ObjectFormat {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "sha1" => Ok(ObjectFormat::Sha1),
            "sha256" => Ok(ObjectFormat::Sha256),
            other => bail!("unknown git object format '{other}'"),
        }
    }
}

/// `git_dir`'s own format, as git reads it from the repository's config.
pub async fn object_format(git_dir: &Path) -> Result<ObjectFormat> {
    run_text(
        Some(git_dir),
        &[OsStr::new("rev-parse"), OsStr::new("--show-object-format")],
    )
    .await?
    .parse()
}

/// The format of the repository at `url`, read off the length of the ids
/// it advertises. A repository with no refs advertises none and reads as
/// SHA-1, the format every repository this server creates starts in.
///
/// # Errors
///
/// git failing, or [`super::remote_output::RemoteFlood`] for a repository with
/// more refs than [`super::fetch_remote_url`] accepts: it is what a first
/// fetch starts with, and refusing here saves the pack.
pub async fn remote_object_format(peer: &CheckedPeerUrl) -> Result<ObjectFormat> {
    let url = peer.url();
    let args = [OsStr::new("ls-remote"), OsStr::new("--end-of-options"), OsStr::new(url)];
    let limits = super::PeerFetchLimits::default();
    let out = run_peer(None, peer, &args, &limits, MAX_STDOUT).await?;
    let out = String::from_utf8_lossy(&out);
    // A tag's `^{}` line is not a ref of its own.
    let names = out
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(_, name)| name)
        .filter(|name| !name.ends_with("^{}"));
    limits.check_refs(weigh_refs(names))?;
    let Some(oid) = out.lines().find_map(|line| line.split_whitespace().next()) else {
        return Ok(ObjectFormat::Sha1);
    };
    match ObjectFormat::of_oid(oid) {
        Some(format) => Ok(format),
        None => bail!("{url} advertised an object id of unknown length: {oid}"),
    }
}

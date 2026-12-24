//! How a command takes a public key: an ssh one as an argument, since it is no
//! secret, or from the `.pub` file `ssh-keygen` left, and an OpenPGP one, many
//! lines long, from a file or stdin.

use anyhow::{Context, Result, bail};
use gitquarry_core::auth::access;
use std::path::PathBuf;

/// Where a public key comes from.
pub enum Source {
    Argument(String),
    File(PathBuf),
}

/// The one OpenSSH public key at `source`.
///
/// # Errors
///
/// A file that can't be read, or anything but one key. The text is never part
/// of the error: a private key may have been given by mistake.
pub fn read_ssh(source: Source) -> Result<String> {
    let text = match source {
        Source::Argument(text) => text,
        Source::File(path) => {
            std::fs::read_to_string(&path).with_context(|| format!("couldn't read {}", path.display()))?
        }
    };
    let key = text.trim();
    if key.contains(['\n', '\r']) || access::key_fingerprint(key).is_err() {
        bail!("that is not one OpenSSH public key, such as the line in ~/.ssh/id_ed25519.pub; nothing was changed");
    }
    Ok(key.to_string())
}

/// The armored OpenPGP public key in `file`, else in stdin.
///
/// # Errors
///
/// Text that can't be read, or that holds a private key or no public one. It
/// is never part of the error.
pub async fn read_gpg(file: Option<PathBuf>) -> Result<String> {
    let text = tokio::task::spawn_blocking(move || match file {
        Some(path) => std::fs::read_to_string(&path).with_context(|| format!("couldn't read {}", path.display())),
        None => std::io::read_to_string(std::io::stdin()).context("couldn't read the key from stdin"),
    })
    .await
    .context("reading the key")??;
    let key = text.trim();
    if key.contains("PRIVATE KEY") || !key.contains("BEGIN PGP PUBLIC KEY BLOCK") {
        bail!("that is not an armored OpenPGP public key, as `gpg --armor --export` writes it; nothing was changed");
    }
    Ok(key.to_string())
}

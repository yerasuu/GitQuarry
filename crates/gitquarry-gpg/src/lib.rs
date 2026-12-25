//! Shells out to the system `gpg` binary for OpenPGP key validation and
//! detached-signature verification — same "trust a well-known external
//! tool over reimplementing its crypto" call this codebase already makes
//! for `git` itself (see `git::run`'s own doc comment). Used by release-
//! asset signature verification (`domain::release`); a future commit-
//! signature "Verified" badge would reuse [`verify_detached_signature`]
//! the same way.
//!
//! The binary being absent is reported once, loudly, by [`spawn_error`]
//! rather than per call: it is an operator condition (a deploy image
//! without `gnupg`), and the failure it otherwise produces is
//! indistinguishable from "this signature doesn't match any key" — the two
//! look identical to every caller, so a missing binary silently turned
//! every commit unverified with nothing to explain it.
//!
//! Every operation runs against a fresh, per-call temp `--homedir` that's
//! discarded when the function returns — nothing here ever touches a
//! shared/system GPG keyring, so concurrent requests (and unrelated users'
//! keys) never interfere with each other, and a request never accidentally
//! trusts a key some other request imported.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::process::Command;
use tracing::{error, warn};

/// Same tempdir every call here starts from — `0700` explicitly rather
/// than relying on the process umask, since `gpg` itself warns (and some
/// distro builds refuse to operate at all) on a homedir any other user on
/// the box could read.
///
/// Creation runs on the blocking pool because every caller is async and it is
/// plain filesystem syscalls that would otherwise stall a runtime worker.
struct ScratchHome(PathBuf);

impl ScratchHome {
    async fn new() -> Result<Self> {
        tokio::task::spawn_blocking(|| {
            let dir = tempfile::tempdir().context("creating a scratch gpg homedir")?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                    .context("setting scratch gpg homedir permissions")?;
            }
            Ok(Self(dir.keep()))
        })
        .await
        .context("scratch gpg homedir task panicked")?
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

/// Removes inline: work handed to the runtime from a drop is discarded when the
/// runtime is shutting down, and a keyring is only a few small files.
impl Drop for ScratchHome {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_dir_all(&self.0) {
            warn!(path = %self.0.display(), %err, "couldn't remove scratch gpg homedir");
        }
    }
}

/// Whether the "gpg isn't installed" line has already been printed. One
/// warning per process, not per call: a single commit-list page can ask for
/// dozens of verifications, and a page's worth of identical lines would
/// bury the one thing worth reading.
static WARNED_MISSING: AtomicBool = AtomicBool::new(false);

/// Turns a failure to *spawn* `gpg` into an error that says what to do
/// about it, and warns on stderr the first time.
///
/// Worth separating from every other error here because it is the only one
/// an operator can fix, and the only one that isn't about the key or
/// signature at all: without this, a deploy image missing `gnupg` reads
/// exactly like a signature that doesn't verify.
fn spawn_error(action: &str, err: std::io::Error) -> anyhow::Error {
    if err.kind() == std::io::ErrorKind::NotFound {
        if !WARNED_MISSING.swap(true, Ordering::Relaxed) {
            error!(
                "`gpg` isn't on PATH — GPG key registration fails and no commit or release \
                 signature can be verified. Install gnupg in the deploy image."
            );
        }
        return anyhow::anyhow!("`gpg` isn't installed on this server, so {action} can't be checked");
    }
    anyhow::Error::new(err).context(format!("couldn't run gpg for {action}"))
}

/// `gpg` over `homedir`. Only public keys are ever handled, so no agent is
/// needed, and one started here (with its `scdaemon`) would stay behind if the
/// homedir's removal never ran. A dropped call kills its `gpg`, which would
/// otherwise keep writing into a homedir being removed.
fn gpg(homedir: &Path) -> Command {
    let mut cmd = Command::from(gitquarry_config::child_command("gpg"));
    cmd.arg("--homedir")
        .arg(homedir)
        .args(["--no-autostart", "--batch", "--no-tty"])
        .kill_on_drop(true);
    cmd
}

async fn import(homedir: &Path, armored_key: &str) -> Result<()> {
    let key_path = homedir.join("key.asc");
    tokio::fs::write(&key_path, armored_key)
        .await
        .context("writing a scratch gpg key file")?;
    let out = gpg(homedir)
        .args(["--yes", "--import"])
        .arg(&key_path)
        .output()
        .await
        .map_err(|e| spawn_error("this key", e))?;
    if !out.status.success() {
        bail!(
            "not a valid OpenPGP public key: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// What [`fingerprint`] refuses before `gpg` sees it. Never holds the text:
/// callers show the error, and a private key may have been given by mistake.
#[derive(Debug)]
pub struct NotAPublicKey;

impl std::fmt::Display for NotAPublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "that is not an armored OpenPGP public key, as `gpg --armor --export` writes it; nothing was changed",
        )
    }
}

impl std::error::Error for NotAPublicKey {}

/// Whether there is a private key in `armored_key`, by its header alone:
/// nothing is imported, so it says nothing about whether the key is valid.
/// Callers remove what it is true for, so a public key whose comment speaks of
/// a private one isn't taken for one.
pub fn holds_private_key(armored_key: &str) -> bool {
    // `SECRET KEY` is the header old versions of PGP wrote, which `gpg` still
    // imports.
    armored_key.contains("BEGIN PGP PRIVATE KEY BLOCK") || armored_key.contains("BEGIN PGP SECRET KEY BLOCK")
}

/// Stricter than [`holds_private_key`]: refusing a key costs its owner a second
/// try, and storing a private one exposes it.
fn holds_only_public_keys(armored_key: &str) -> bool {
    armored_key.contains("BEGIN PGP PUBLIC KEY BLOCK")
        && !armored_key.contains("PRIVATE KEY")
        && !armored_key.contains("SECRET KEY")
}

/// Imports `armored_key` into a scratch keyring and returns its primary
/// key's fingerprint (40 hex chars) — `Err` if it isn't a well-formed
/// OpenPGP public key block, or if it holds more than one primary key.
/// [`NotAPublicKey`] for text with a private key in it: `gpg` would import
/// that too, and callers store the text they had fingerprinted.
/// Used both to validate a key at add-time
/// (`auth::domain::user::add_gpg_key`) and to show/remove-by-fingerprint
/// the same way SSH pubkeys already work (`auth::access::key_fingerprint`,
/// a pure function — unlike that one, this needs `gpg` itself: there's no
/// pure-Rust OpenPGP packet parsing here to compute one otherwise).
pub async fn fingerprint(armored_key: &str) -> Result<String> {
    if !holds_only_public_keys(armored_key) {
        return Err(NotAPublicKey.into());
    }
    let dir = ScratchHome::new().await?;
    import(dir.path(), armored_key).await?;
    let out = gpg(dir.path())
        .args(["--with-colons", "--list-keys"])
        .output()
        .await
        .map_err(|e| spawn_error("this key", e))?;
    if !out.status.success() {
        bail!(
            "gpg --list-keys failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let text = String::from_utf8_lossy(&out.stdout);
    // The whole blob is what gets stored and later imported to verify, so a
    // second primary key riding along would verify its signatures under the
    // one fingerprint recorded here — reject it rather than record only one.
    let primaries = text.lines().filter(|l| l.starts_with("pub:")).count();
    if primaries != 1 {
        bail!("expected exactly one OpenPGP public key, found {primaries}; add each key separately");
    }
    // `fpr:::::::::<fingerprint>:` — the first `fpr` record belongs to the
    // primary key just imported (a fresh homedir has nothing else in it).
    text.lines()
        .find(|l| l.starts_with("fpr:"))
        .and_then(|l| l.split(':').nth(9))
        .map(str::to_string)
        .context("gpg --list-keys returned no fingerprint")
}

/// `Ok(true)` if `signature` is a valid detached OpenPGP signature over
/// `data` made by one of `armored_keys`. Never `Err` for "the signature
/// doesn't verify" — only for an operational failure (couldn't spawn
/// `gpg`, couldn't write the scratch files); a bad/mismatched signature,
/// or an unparseable one, is `Ok(false)`, same "a failed check is a normal
/// outcome, not an error" convention `password::verify_password` already
/// follows. A key in `armored_keys` that fails to import (garbled/expired)
/// is skipped rather than failing the whole call — it simply can't verify
/// anything, same as if it weren't offered at all.
pub async fn verify_detached_signature(data: &[u8], signature: &str, armored_keys: &[String]) -> Result<bool> {
    if armored_keys.is_empty() {
        return Ok(false);
    }
    let dir = ScratchHome::new().await?;
    for key in armored_keys {
        let _ = import(dir.path(), key).await;
    }
    let data_path = dir.path().join("data");
    let sig_path = dir.path().join("data.sig");
    tokio::fs::write(&data_path, data)
        .await
        .context("writing scratch signed-data file")?;
    tokio::fs::write(&sig_path, signature)
        .await
        .context("writing scratch signature file")?;
    let out = gpg(dir.path())
        .args(["--status-fd=1", "--verify"])
        .arg(&sig_path)
        .arg(&data_path)
        .output()
        .await
        .map_err(|e| spawn_error("this signature", e))?;
    Ok(status_says_good(&String::from_utf8_lossy(&out.stdout)))
}

/// Reads `gpg`'s machine-readable status output and answers the one
/// question this crate asks of it.
///
/// The exit status alone is not that answer: `gpg --verify` exits 0 for a
/// signature made by an *expired* key (it prints `EXPKEYSIG` and calls it a
/// day), so trusting the status code rendered a commit signed by a key that
/// has since lapsed exactly as verified as one signed by a live key. A
/// revoked key (`REVKEYSIG`) is the same shape of problem, and the one that
/// actually matters: revocation is how someone says "this key is no longer
/// mine".
fn status_says_good(status: &str) -> bool {
    let mut good = false;
    for line in status.lines() {
        let Some(rest) = line.strip_prefix("[GNUPG:] ") else {
            continue;
        };
        let keyword = rest.split_whitespace().next().unwrap_or("");
        match keyword {
            "GOODSIG" => good = true,
            // Any of these means gpg had something to say about the key
            // beyond "it signed this", and none of them are a yes.
            "EXPKEYSIG" | "REVKEYSIG" | "BADSIG" | "ERRSIG" | "EXPSIG" | "NO_PUBKEY" => return false,
            _ => {}
        }
    }
    good
}

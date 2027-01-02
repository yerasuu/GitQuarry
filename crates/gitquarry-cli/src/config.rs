//! Which server `gq` talks to and with which token.
//!
//! Host: `--host` > `GQ_HOST` > the file's `default`. Token: `GQ_TOKEN` >
//! the file's entry for that host. There is deliberately no `--token` flag:
//! a secret on the command line ends up in shell history and in every
//! process listing. The file is `$XDG_CONFIG_HOME/gq/hosts.toml` (or
//! `~/.config/gq/hosts.toml`, and `%APPDATA%\gq\hosts.toml` on Windows). An
//! entry either holds its token or says the system keyring does; since it may
//! hold tokens, the file is written 0600 in a 0700 directory and refused when
//! group or others can read it. Where the file can't be checked like that
//! ([`FILE_MAY_HOLD_TOKENS`]), tokens are kept in the keyring only.

use crate::error::{Error, Result};
use crate::keyring_store::Item;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{File, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Windows guards a file with an ACL, which std can't read, so `gq` can't tell
/// whether others can read a token there. It then never adds one to the hosts
/// file and never uses one it finds in it.
const FILE_MAY_HOLD_TOKENS: bool = cfg!(unix);

/// A bearer token. Never printed: `Debug` is redacted, and the only way to
/// the secret is [`Token::expose`], for the `Authorization` header.
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Token(String);

impl Token {
    /// `None` for an empty or blank value, which counts as unset.
    pub fn new(raw: &str) -> Option<Token> {
        let raw = raw.trim();
        (!raw.is_empty()).then(|| Token(raw.to_string()))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(<redacted>)")
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HostsFile {
    /// The host commands use when neither `--host` nor `GQ_HOST` names one:
    /// the last one logged in to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    default: Option<String>,
    #[serde(default)]
    hosts: BTreeMap<String, HostEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HostEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token: Option<Token>,
    /// Absent in a file written before `gq` could use the keyring, whose
    /// tokens are all in the file.
    #[serde(default, skip_serializing_if = "Place::is_file")]
    store: Place,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    user: Option<String>,
}

/// Where a stored token is.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Place {
    #[default]
    File,
    Keyring,
}

impl Place {
    fn is_file(&self) -> bool {
        *self == Place::File
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Place::File => "file",
            Place::Keyring => "keyring",
        }
    }
}

/// Where `gq auth login` is asked to put the token.
#[derive(Debug, Clone, Copy, PartialEq, clap::ValueEnum)]
pub enum StoreChoice {
    /// The system keyring, or the hosts file when there is none (on Windows, or fail)
    Auto,
    /// The system keyring, or fail
    Keyring,
    /// The hosts file, in plain text; the keyring is not contacted (refused on Windows)
    File,
}

impl StoreChoice {
    /// For `gq auth login` to call before it reads or sends the token.
    ///
    /// # Errors
    ///
    /// `usage` for [`StoreChoice::File`] where the hosts file may not hold
    /// tokens.
    pub fn check_supported(self) -> Result<()> {
        if self == StoreChoice::File && !FILE_MAY_HOLD_TOKENS {
            return Err(Error::usage(
                "gq doesn't keep tokens in the hosts file on Windows: it can't check who can read it",
            )
            .with_hint("leave out --token-store to use Credential Manager, or set GQ_TOKEN instead of logging in"));
        }
        Ok(())
    }
}

/// Where the token in use came from, for `gq auth status`.
#[derive(Debug, Clone, Copy)]
pub enum TokenSource {
    Env,
    Stored(Place),
}

impl TokenSource {
    pub fn as_str(self) -> &'static str {
        match self {
            TokenSource::Env => "env",
            TokenSource::Stored(place) => place.as_str(),
        }
    }
}

/// A server base URL as `gq` keys it: `http` or `https`, no credentials,
/// query or fragment, no trailing slash. `git.example.com` means
/// `https://git.example.com`.
///
/// # Errors
///
/// `usage` for anything that doesn't parse as such a URL, and for plain
/// `http://` to anything but loopback unless `allow_http`.
pub fn normalize_host(raw: &str, allow_http: bool) -> Result<Url> {
    let raw = raw.trim();
    let with_scheme = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("https://{raw}")
    };
    let bad = || Error::usage(format!("`{raw}` is not a server URL")).with_hint("pass it as https://host[:port]");
    let mut url = Url::parse(&with_scheme).map_err(|_| bad())?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(bad());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Error::usage("the server URL must not hold credentials")
            .with_hint("log in with `gq auth login --web` or `--with-token` instead"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(bad());
    }
    if url.scheme() == "http" && !allow_http && !is_loopback(&url) {
        return Err(Error::usage(format!(
            "refusing to send a token over plain http to {}",
            url.host_str().unwrap_or_default()
        ))
        .with_hint("use https://, or pass --allow-http if this network is trusted"));
    }
    let trimmed = url.path().trim_end_matches('/').to_string();
    url.set_path(&trimmed);
    Ok(url)
}

pub(crate) fn is_loopback(url: &Url) -> bool {
    matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

/// The key a host is stored under in the file.
pub fn host_key(host: &Url) -> String {
    host.as_str().trim_end_matches('/').to_string()
}

pub fn file_path() -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from) {
        Some(dir) if dir.is_absolute() => dir,
        _ => user_config_dir()?,
    };
    Ok(base.join("gq").join("hosts.toml"))
}

#[cfg(not(windows))]
fn user_config_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".config"))
        .ok_or_else(|| Error::config("neither XDG_CONFIG_HOME nor HOME is set"))
}

/// `HOME` is not looked at: Git Bash sets it and PowerShell doesn't, and `gq`
/// must find the same logins from both.
#[cfg(windows)]
fn user_config_dir() -> Result<PathBuf> {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .ok_or_else(|| Error::config("neither XDG_CONFIG_HOME nor APPDATA is set to an absolute path"))
}

fn token_from_env() -> Option<Token> {
    std::env::var("GQ_TOKEN").ok().as_deref().and_then(Token::new)
}

fn read_file(path: &Path) -> Result<HostsFile> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(HostsFile::default()),
        Err(e) => return Err(Error::config(format!("cannot read {}: {e}", path.display()))),
    };
    #[cfg(unix)]
    check_private(path)?;
    toml::from_str(&raw).map_err(|e| {
        // Only where, never `e` itself: it quotes the line, or the value of
        // the wrong type, and that may be a token.
        let at = e
            .span()
            .and_then(|span| raw.get(..span.start))
            .map(|before| format!(" (line {})", before.matches('\n').count() + 1))
            .unwrap_or_default();
        Error::config(format!("{} is not a valid gq hosts file{at}", path.display()))
            .with_hint("fix it, or delete it and log in again")
    })
}

#[cfg(unix)]
fn check_private(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)
        .map_err(|e| Error::config(format!("cannot stat {}: {e}", path.display())))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        return Err(Error::config(format!(
            "{} holds tokens but has mode {:o}, open to group or others",
            path.display(),
            mode & 0o777
        ))
        .with_hint(format!("run `chmod 600 {}`", path.display())));
    }
    Ok(())
}

const TEMPORARY_PREFIX: &str = ".hosts.toml.";
const TEMPORARY_SUFFIX: &str = ".tmp";

/// How long to wait for another `gq`. A change takes a second on Windows, 20 at
/// worst, and nothing elsewhere, so several in a row fit. One that takes longer
/// is likely at an unlock prompt that nobody may ever answer.
const LOCK_WAIT: Duration = Duration::from_secs(30);

/// Held while the hosts file or a credential it leads to changes, so that no
/// other `gq` writes back what it read before the change. Released on drop.
///
/// Taking it twice in one process fails after [`LOCK_WAIT`]: what runs under it
/// is given it by reference instead. Reading the hosts file doesn't need it, as
/// [`write_file`] replaces it whole.
pub struct HostsLock {
    _file: File,
}

impl HostsLock {
    /// Waits up to [`LOCK_WAIT`] for whoever holds it, and says so on stderr.
    ///
    /// # Errors
    ///
    /// `config` when the lock file can't be created or locked, or another `gq`
    /// still holds it after that time.
    pub fn acquire(hosts_file: &Path) -> Result<HostsLock> {
        create_private_dir(parent(hosts_file)?)?;
        // Not the hosts file itself, which each write replaces with another
        // one. It stays there: deleting it would let a `gq` that waits for the
        // deleted one and a `gq` that creates it anew both go ahead.
        let path = hosts_file.with_file_name(".credentials.lock");
        let failed = |e| Error::config(format!("cannot lock {}: {e}", path.display()));
        // Windows refuses to lock a file opened only to append.
        let file = private_options()
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(failed)?;
        let start = Instant::now();
        let mut noted = false;
        loop {
            match file.try_lock() {
                Ok(()) => {
                    remove_abandoned(hosts_file);
                    return Ok(HostsLock { _file: file });
                }
                Err(TryLockError::WouldBlock) if start.elapsed() >= LOCK_WAIT => {
                    return Err(Error::config(format!(
                        "another gq has been logging in or out for more than {} seconds",
                        LOCK_WAIT.as_secs()
                    ))
                    .with_hint("answer the keyring's unlock prompt it may be waiting at, or stop it, and try again"));
                }
                Err(TryLockError::WouldBlock) => {
                    if !noted {
                        crate::output::note("note: waiting for another gq to finish logging in or out");
                        noted = true;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(TryLockError::Error(e)) => return Err(failed(e)),
            }
        }
    }
}

fn parent(path: &Path) -> Result<&Path> {
    path.parent()
        .ok_or_else(|| Error::config(format!("{} has no parent directory", path.display())))
}

/// The copies [`write_file`] makes before renaming them. One that isn't being
/// written now was left by a `gq` that was killed, and may hold tokens.
fn temporary_copies(hosts_file: &Path) -> impl Iterator<Item = PathBuf> {
    let entries = hosts_file.parent().and_then(|dir| std::fs::read_dir(dir).ok());
    entries.into_iter().flatten().flatten().filter_map(|entry| {
        let name = entry.file_name();
        let name = name.to_str()?;
        (name.starts_with(TEMPORARY_PREFIX) && name.ends_with(TEMPORARY_SUFFIX)).then(|| entry.path())
    })
}

/// Only for who holds the lock: nobody else is writing one then.
fn remove_abandoned(hosts_file: &Path) {
    for copy in temporary_copies(hosts_file) {
        if let Err(e) = std::fs::remove_file(&copy)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            crate::output::note(&format!(
                "note: cannot delete {}, which an interrupted gq left and may hold tokens: {e}",
                copy.display()
            ));
        }
    }
}

/// Replaces the file whole: written to a 0600 sibling first, then renamed
/// over it, so a crash never leaves half a file or a moment where it is
/// readable by others.
fn write_file(path: &Path, file: &HostsFile, _held: &HostsLock) -> Result<()> {
    let dir = parent(path)?;
    let body = toml::to_string(file).map_err(|e| Error::config(format!("cannot encode the hosts file: {e}")))?;
    let tmp = dir.join(format!("{TEMPORARY_PREFIX}{}{TEMPORARY_SUFFIX}", std::process::id()));
    let written = (|| {
        let mut out = private_options().create_new(true).open(&tmp)?;
        out.write_all(if FILE_MAY_HOLD_TOKENS {
            b"# Written by gq. May hold API tokens: keep it mode 0600.\n".as_slice()
        } else {
            b"# Written by gq. Tokens belong in Credential Manager, not here.\n"
        })?;
        out.write_all(body.as_bytes())?;
        out.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    written.map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        Error::config(format!("cannot write {}: {e}", path.display()))
    })
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| Error::config(format!("cannot create {}: {e}", dir.display())))
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).map_err(|e| Error::config(format!("cannot create {}: {e}", dir.display())))
}

/// To write a file that only its owner can read if this creates it.
fn private_options() -> std::fs::OpenOptions {
    let mut options = File::options();
    options.write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

/// A host and the token to use on it.
#[derive(Debug)]
pub struct Credentials {
    pub host: Url,
    pub token: Token,
    pub source: TokenSource,
}

/// The host `--host`/`GQ_HOST` named (`flag`), or the file's default.
/// The file is not read at all when both `GQ_HOST`/`--host` and
/// `GQ_TOKEN` are set.
///
/// # Errors
///
/// `not_logged_in` when no host or no token for it is configured; `config`
/// for an unreadable or too open file, a token in a file that may not hold
/// any (Windows), or a keyring that can't be read;
/// `usage` for a bad host URL.
pub fn resolve(flag: Option<&str>, allow_http: bool) -> Result<Credentials> {
    let env_token = token_from_env();
    if let (Some(host), Some(token)) = (flag, env_token.clone()) {
        return Ok(Credentials {
            host: normalize_host(host, allow_http)?,
            token,
            source: TokenSource::Env,
        });
    }
    let path = file_path()?;
    let file = read_file(&path)?;
    let host = match flag.or(file.default.as_deref()) {
        Some(host) => normalize_host(host, allow_http)?,
        None => {
            return Err(Error::not_logged_in("no GitQuarry server configured")
                .with_hint("pass --host or set GQ_HOST, and run `gq auth login --web` or set GQ_TOKEN"));
        }
    };
    if let Some(token) = env_token {
        return Ok(Credentials {
            host,
            token,
            source: TokenSource::Env,
        });
    }
    let key = host_key(&host);
    let entry = file.hosts.get(&key).ok_or_else(|| {
        Error::not_logged_in(format!("not logged in to {key}"))
            .with_hint("run `gq auth login --web` or `gq auth login --with-token < token-file`, or set GQ_TOKEN")
    })?;
    Ok(Credentials {
        token: stored_token(&path, &key, entry)?,
        host,
        source: TokenSource::Stored(entry.store),
    })
}

fn stored_token(path: &Path, key: &str, entry: &HostEntry) -> Result<Token> {
    match (entry.store, &entry.token) {
        (Place::File, Some(_)) if !FILE_MAY_HOLD_TOKENS => Err(Error::config(format!(
            "refusing the token for {key} in {}: gq can't check on Windows who can read that file",
            path.display()
        ))
        .with_hint(
            "log in again to replace it with one in Credential Manager, and revoke it if others could read the file",
        )),
        (Place::File, Some(token)) => Ok(token.clone()),
        (Place::Keyring, None) => Item::new(path, key)
            .load()
            .map_err(|reason| {
                Error::config(format!(
                    "cannot read the token for {key} from the system keyring: {reason}"
                ))
                .with_hint(if FILE_MAY_HOLD_TOKENS {
                    "unlock the keyring, set GQ_TOKEN, or log in again with `gq auth login --web --token-store file`"
                } else {
                    "set GQ_TOKEN, or log in again from a session that can use Credential Manager"
                })
            })?
            .ok_or_else(|| {
                Error::not_logged_in(format!("the system keyring no longer holds a token for {key}")).with_hint(
                    "run `gq auth login --web` or `gq auth login --with-token < token-file`, or set GQ_TOKEN",
                )
            }),
        (Place::File, None) | (Place::Keyring, Some(_)) => Err(Error::config(format!(
            "the entry for {key} in {} needs either a token or store = \"keyring\"",
            path.display()
        ))
        .with_hint("log in to it again")),
    }
}

/// The host and token of `GQ_HOST` and `GQ_TOKEN` alone, for `gq mcp`: an
/// agent must never inherit the personal token `gq auth login` stored, so
/// the hosts file is not read, and there is no way to allow plain http.
///
/// # Errors
///
/// `not_logged_in` when either variable is unset or blank; `usage` for a bad
/// host URL, or plain `http://` to anything but loopback.
pub fn from_env() -> Result<Credentials> {
    let missing = |name: &str| {
        Error::not_logged_in(format!("{name} is not set"))
            .with_hint("`gq mcp` takes its server and token from GQ_HOST and GQ_TOKEN only, never from hosts.toml")
    };
    let host = std::env::var("GQ_HOST")
        .ok()
        .filter(|host| !host.trim().is_empty())
        .ok_or_else(|| missing("GQ_HOST"))?;
    let token = token_from_env().ok_or_else(|| missing("GQ_TOKEN"))?;
    let host = normalize_host(&host, false).map_err(|e| {
        e.with_hint("set GQ_HOST to https://host[:port]; http:// is only for localhost, 127.0.0.1 and [::1]")
    })?;
    Ok(Credentials {
        host,
        token,
        source: TokenSource::Env,
    })
}

/// What [`store`] did.
pub struct Stored {
    pub path: PathBuf,
    pub place: Place,
    /// What the user should know: the keyring couldn't be used, or still
    /// holds the token this login replaced.
    pub note: Option<String>,
}

/// Stores `token` for `host` where `choice` says and makes it the default
/// host. The token `host` had before is removed from wherever it was, so
/// logging in again is what moves one between the file and the keyring.
///
/// # Errors
///
/// `config` when the file can't be read or written, or when there is
/// no usable keyring for [`StoreChoice::Keyring`], or for any choice where
/// the hosts file may not hold tokens; `usage` as
/// [`StoreChoice::check_supported`].
pub fn store(host: &Url, token: Token, user: Option<String>, choice: StoreChoice) -> Result<Stored> {
    choice.check_supported()?;
    let path = file_path()?;
    let lock = HostsLock::acquire(&path)?;
    let mut file = read_file(&path)?;
    let key = host_key(host);
    let item = Item::new(&path, &key);
    let was_in_keyring = file.hosts.get(&key).is_some_and(|entry| entry.store == Place::Keyring);

    let (place, mut note) = if choice == StoreChoice::File {
        (Place::File, None)
    } else {
        match item.save(&token, &lock) {
            Ok(()) => (Place::Keyring, None),
            Err(reason) if choice == StoreChoice::Keyring || !FILE_MAY_HOLD_TOKENS => {
                return Err(
                    Error::config(format!("cannot use the system keyring: {reason}")).with_hint(
                        if FILE_MAY_HOLD_TOKENS {
                            "pass --token-store file to keep the token in the hosts file, in plain text"
                        } else {
                            "log in from a session that can use Credential Manager, or set GQ_TOKEN"
                        },
                    ),
                );
            }
            Err(reason) => (
                Place::File,
                Some(format!(
                    "the system keyring can't be used ({reason}), so the token is in plain text in {}",
                    path.display()
                )),
            ),
        }
    };

    let entry = HostEntry {
        token: (place == Place::File).then_some(token),
        store: place,
        user,
    };
    file.hosts.insert(key.clone(), entry);
    file.default = Some(key);
    if let Err(e) = write_file(&path, &file, &lock) {
        // No entry of the file leads to it, so `logout` could never remove it.
        if place == Place::Keyring && !was_in_keyring {
            let _ = item.delete(&lock);
        }
        return Err(e);
    }
    if place == Place::File
        && was_in_keyring
        && let Err(reason) = item.delete(&lock)
    {
        let left = format!("the previous token is still in the system keyring ({reason}); revoke it if unused");
        note = Some(match note {
            Some(note) => format!("{note}; {left}"),
            None => left,
        });
    }
    Ok(Stored { path, place, note })
}

/// The host `--host`/`GQ_HOST` named, or the file's default, for logout.
pub fn logout_target(flag: Option<&str>, allow_http: bool) -> Result<Url> {
    if let Some(host) = flag {
        return normalize_host(host, allow_http);
    }
    let file = read_file(&file_path()?)?;
    let host = file
        .default
        .ok_or_else(|| Error::not_logged_in("not logged in to any host"))?;
    normalize_host(&host, true)
}

/// Removes `host`'s token. Whether there was one to remove.
///
/// # Errors
///
/// `config` when the file or the keyring can't be changed; the entry then
/// stays, so that logging out again can finish the job.
pub fn forget(host: &Url) -> Result<bool> {
    let path = file_path()?;
    let key = host_key(host);
    // The lock creates a file, which a logout with nothing to remove shouldn't.
    if !read_file(&path)?.hosts.contains_key(&key) && temporary_copies(&path).next().is_none() {
        return Ok(false);
    }
    let lock = HostsLock::acquire(&path)?;
    let mut file = read_file(&path)?;
    let Some(entry) = file.hosts.remove(&key) else {
        return Ok(false);
    };
    if entry.store == Place::Keyring {
        Item::new(&path, &key).delete(&lock).map_err(|reason| {
            Error::config(format!(
                "cannot remove the token for {key} from the system keyring: {reason}"
            ))
            .with_hint("unlock the keyring and log out again")
        })?;
    }
    if file.default.as_deref() == Some(key.as_str()) {
        file.default = file.hosts.keys().next().cloned();
    }
    write_file(&path, &file, &lock)?;
    Ok(true)
}

pub fn env_token_set() -> bool {
    token_from_env().is_some()
}

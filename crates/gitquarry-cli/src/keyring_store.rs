//! The system keyring: Secret Service on Linux, the Keychain on macOS,
//! Credential Manager on Windows.
//!
//! Nothing here runs unless a login may use the keyring or an entry of the
//! hosts file says its token is there, so a headless machine that keeps its
//! tokens in the file never waits for D-Bus or for an unlock prompt.

use crate::config::Token;
use keyring::{Entry, Error};
#[cfg(windows)]
use std::collections::HashMap;
use std::path::Path;
#[cfg(windows)]
use std::{
    fs::File,
    path::PathBuf,
    time::{Duration, Instant},
};

const SERVICE: &str = "gq";

/// Why the keyring couldn't be used, for a reader. Never holds a token.
pub type Reason = String;

/// The keyring entry of one host of one hosts file. The file's path is part
/// of the name so that a second `XDG_CONFIG_HOME`, such as an agent's with a
/// narrower token, never reads, replaces or deletes this one's.
pub struct Item {
    name: String,
    /// Held while the credential changes, see [`settle`].
    #[cfg(windows)]
    lock: PathBuf,
}

impl Item {
    pub fn new(hosts_file: &Path, host_key: &str) -> Item {
        Item {
            name: format!("{host_key} ({})", hosts_file.display()),
            #[cfg(windows)]
            lock: hosts_file.with_file_name(".credentials.lock"),
        }
    }

    /// Keeps every other `gq` of this hosts file from changing its credentials
    /// until the file is dropped. Without it two logins at once would each
    /// take the other's token for a write Windows lost, and a read could write
    /// back the token a logout is deleting.
    #[cfg(windows)]
    fn lock(&self) -> Result<File, Reason> {
        let locked = || {
            if let Some(dir) = self.lock.parent() {
                std::fs::create_dir_all(dir)?;
            }
            // Windows refuses to lock a file opened only to append.
            let file = File::options()
                .create(true)
                .write(true)
                .truncate(false)
                .open(&self.lock)?;
            file.lock()?;
            Ok(file)
        };
        locked().map_err(|e: std::io::Error| format!("cannot lock {}: {e}", self.lock.display()))
    }

    fn entry(&self) -> Result<Entry, Reason> {
        // `Entry::new` drops the cause when there is no keyring to talk to.
        if let Err(e) = Entry::store_status() {
            return Err(reason(e));
        }
        self.open().map_err(|e| reason(&e))
    }

    #[cfg(not(windows))]
    fn open(&self) -> keyring::Result<Entry> {
        Entry::new(SERVICE, &self.name)
    }

    /// Whatever is written through it stays on this machine: the library's
    /// default, `Enterprise`, follows a roaming profile to every computer of
    /// the domain the user signs in to. The persistence is not part of the
    /// credential's name, so entries saved with the default are found too.
    #[cfg(windows)]
    fn open(&self) -> keyring::Result<Entry> {
        let local = HashMap::from([("persistence", "Local")]);
        keyring_core::Entry::new_with_modifiers(SERVICE, &self.name, &local).map(|inner| Entry { inner })
    }

    pub fn save(&self, token: &Token) -> Result<(), Reason> {
        let entry = self.entry()?;
        #[cfg(windows)]
        let _lock = self.lock()?;
        write(&entry, token)
    }

    /// `None` when the keyring works but holds no such entry.
    pub fn load(&self) -> Result<Option<Token>, Reason> {
        let entry = self.entry()?;
        match entry.get_password() {
            Ok(raw) => {
                #[cfg(windows)]
                self.stop_roaming(&entry);
                Ok(Token::new(&raw))
            }
            Err(Error::NoEntry) => Ok(None),
            Err(e) => Err(reason(&e)),
        }
    }

    /// Idempotent: an entry that is already gone is a success.
    pub fn delete(&self) -> Result<(), Reason> {
        let entry = self.entry()?;
        #[cfg(windows)]
        let _lock = self.lock()?;
        delete(&entry)
    }

    /// Replaces a credential that an earlier `gq` let roam with one of this
    /// machine. Called after the token was read: a failure here may lose it for
    /// the next command, never for this one.
    #[cfg(windows)]
    fn stop_roaming(&self, entry: &Entry) {
        let roams = || Ok(persistence(entry)?.as_deref() == Some("Enterprise"));
        let replace = || {
            if !roams().map_err(|e| reason(&e))? {
                return Ok(());
            }
            let _lock = self.lock()?;
            // Another `gq` may have replaced or deleted it while this one
            // waited, so the token read before may be out of date.
            if !roams().map_err(|e| reason(&e))? {
                return Ok(());
            }
            let stored = match entry.get_password() {
                Ok(raw) => Token::new(&raw),
                Err(Error::NoEntry) => None,
                Err(e) => return Err(reason(&e)),
            };
            match stored.map(|token| store_local(entry, &token)) {
                None | Some(Ok(true)) => Ok(()),
                Some(Ok(false)) => Err("Windows keeps it that way".to_string()),
                Some(Err(e)) => Err(reason(&e)),
            }
        };
        if let Err(why) = replace() {
            crate::output::note(&format!(
                "note: the token in Credential Manager may be copied to other computers of your domain, \
                 and gq can't change that ({why}); log out and in again"
            ));
        }
    }
}

#[cfg(not(windows))]
fn write(entry: &Entry, token: &Token) -> Result<(), Reason> {
    entry.set_password(token.expose()).map_err(|e| reason(&e))
}

/// How long a change has to be read back without a break to count as done.
/// With four processes writing at once on Windows 11, a credential that already
/// read as changed went back to its old state up to 0.2 s later.
#[cfg(windows)]
const SETTLED: Duration = Duration::from_secs(1);

/// When to give up on a change that Windows keeps undoing.
#[cfg(windows)]
const GIVE_UP: Duration = Duration::from_secs(10);

/// Makes `change` until `done` holds for [`SETTLED`]; `false` when it still
/// doesn't after [`GIVE_UP`].
///
/// One successful call proves nothing while any other process, not only `gq`,
/// writes its own credentials: Credential Manager then reads as before the
/// change for a while, loses it for good although it reported success, or says
/// that a credential which is still stored doesn't exist. So `change` must be
/// safe to repeat, and its `NoEntry` is not taken for an answer.
#[cfg(windows)]
fn settle(change: impl Fn() -> keyring::Result<()>, done: impl Fn() -> keyring::Result<bool>) -> keyring::Result<bool> {
    let start = Instant::now();
    while start.elapsed() < GIVE_UP {
        match change() {
            Ok(()) | Err(Error::NoEntry) => {}
            Err(e) => return Err(e),
        }
        let changed = Instant::now();
        while done()? {
            if changed.elapsed() >= SETTLED {
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(false)
}

/// Whether Windows kept `token` in this credential, on this machine only.
#[cfg(windows)]
fn store_local(entry: &Entry, token: &Token) -> keyring::Result<bool> {
    settle(
        || {
            // Never written over: a `Local` write leaves the roaming copy
            // stored, and Windows brings it back seconds later, when another
            // process writes any credential.
            if persistence(entry)?.as_deref() == Some("Enterprise") {
                entry.delete_credential()?;
            }
            entry.set_password(token.expose())
        },
        || {
            if persistence(entry)?.as_deref() != Some("Local") {
                return Ok(false);
            }
            match entry.get_password() {
                Ok(stored) => Ok(stored == token.expose()),
                Err(Error::NoEntry) => Ok(false),
                Err(e) => Err(e),
            }
        },
    )
}

/// Fails rather than leave a credential that roams.
#[cfg(windows)]
fn write(entry: &Entry, token: &Token) -> Result<(), Reason> {
    let why = match store_local(entry, token) {
        Ok(true) => return Ok(()),
        Ok(false) => "Windows didn't keep the token on this computer only".to_string(),
        Err(e) => {
            // The token of an earlier login may still be there, as it was.
            if matches!(
                persistence(entry).as_ref().map(Option::as_deref),
                Ok(None | Some("Local"))
            ) {
                return Err(reason(&e));
            }
            reason(&e)
        }
    };
    delete(entry).map_err(|left| format!("{why}, and the token may still be there ({left}): revoke it"))?;
    Err(why)
}

/// `Local`, `Enterprise` (roams) or `Session`; `None` when there is no such
/// credential.
#[cfg(windows)]
fn persistence(entry: &Entry) -> keyring::Result<Option<String>> {
    match entry.inner.get_attributes() {
        Ok(mut attributes) => Ok(attributes.remove("persistence")),
        Err(Error::NoEntry) => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(not(windows))]
fn delete(entry: &Entry) -> Result<(), Reason> {
    match entry.delete_credential() {
        Ok(()) | Err(Error::NoEntry) => Ok(()),
        Err(e) => Err(reason(&e)),
    }
}

#[cfg(windows)]
fn delete(entry: &Entry) -> Result<(), Reason> {
    match settle(|| entry.delete_credential(), || Ok(persistence(entry)?.is_none())) {
        Ok(true) => Ok(()),
        Ok(false) => Err("Windows keeps bringing the token back".to_string()),
        Err(e) => Err(reason(&e)),
    }
}

/// Only the platform's own message is quoted: other variants carry the bytes
/// that were read, which may be the token.
fn reason(error: &Error) -> Reason {
    match error {
        Error::PlatformFailure(e) | Error::NoStorageAccess(e) => e.to_string(),
        Error::Ambiguous(_) => "it holds more than one entry for this host".to_string(),
        Error::TooLong(..) => "the entry is too long for it".to_string(),
        _ => "it gave an unexpected answer".to_string(),
    }
}

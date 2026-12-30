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

const SERVICE: &str = "gq";

/// Why the keyring couldn't be used, for a reader. Never holds a token.
pub type Reason = String;

/// The keyring entry of one host of one hosts file. The file's path is part
/// of the name so that a second `XDG_CONFIG_HOME`, such as an agent's with a
/// narrower token, never reads, replaces or deletes this one's.
pub struct Item(String);

impl Item {
    pub fn new(hosts_file: &Path, host_key: &str) -> Item {
        Item(format!("{host_key} ({})", hosts_file.display()))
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
        Entry::new(SERVICE, &self.0)
    }

    /// Whatever is written through it stays on this machine: the library's
    /// default, `Enterprise`, follows a roaming profile to every computer of
    /// the domain the user signs in to. The persistence is not part of the
    /// credential's name, so entries saved with the default are found too.
    #[cfg(windows)]
    fn open(&self) -> keyring::Result<Entry> {
        let local = HashMap::from([("persistence", "Local")]);
        keyring_core::Entry::new_with_modifiers(SERVICE, &self.0, &local).map(|inner| Entry { inner })
    }

    pub fn save(&self, token: &Token) -> Result<(), Reason> {
        self.entry()?.set_password(token.expose()).map_err(|e| reason(&e))
    }

    /// `None` when the keyring works but holds no such entry.
    pub fn load(&self) -> Result<Option<Token>, Reason> {
        let entry = self.entry()?;
        match entry.get_password() {
            Ok(raw) => {
                #[cfg(windows)]
                stop_roaming(&entry);
                Ok(Token::new(&raw))
            }
            Err(Error::NoEntry) => Ok(None),
            Err(e) => Err(reason(&e)),
        }
    }

    /// Idempotent: an entry that is already gone is a success.
    pub fn delete(&self) -> Result<(), Reason> {
        match self.entry()?.delete_credential() {
            Ok(()) | Err(Error::NoEntry) => Ok(()),
            Err(e) => Err(reason(&e)),
        }
    }
}

/// Rewrites a credential that an earlier `gq` let roam as one of this machine.
/// Called after the token was read, which a failure here doesn't lose: the old
/// credential stays as it was and the next read tries again.
#[cfg(windows)]
fn stop_roaming(entry: &Entry) {
    let rewritten = entry.inner.get_attributes().and_then(|attributes| {
        if attributes.get("persistence").is_none_or(|kind| kind != "Enterprise") {
            return Ok(());
        }
        // Writes back what is stored now, not the token read before, so a
        // logout or a login of another `gq` in between isn't undone.
        entry.inner.update_attributes(&HashMap::new())
    });
    match rewritten {
        Ok(()) | Err(Error::NoEntry) => {}
        Err(e) => crate::output::note(&format!(
            "note: the token in Credential Manager may be copied to other computers of your domain, \
             and gq can't change that ({}); log out and in again",
            reason(&e)
        )),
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

//! The system keyring: Secret Service on Linux, the Keychain on macOS,
//! Credential Manager on Windows.
//!
//! Nothing here runs unless a login may use the keyring or an entry of the
//! hosts file says its token is there, so a headless machine that keeps its
//! tokens in the file never waits for D-Bus or for an unlock prompt.

use crate::config::Token;
use keyring::{Entry, Error};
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
        Entry::new(SERVICE, &self.0).map_err(|e| reason(&e))
    }

    pub fn save(&self, token: &Token) -> Result<(), Reason> {
        self.entry()?.set_password(token.expose()).map_err(|e| reason(&e))
    }

    /// `None` when the keyring works but holds no such entry.
    pub fn load(&self) -> Result<Option<Token>, Reason> {
        match self.entry()?.get_password() {
            Ok(raw) => Ok(Token::new(&raw)),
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

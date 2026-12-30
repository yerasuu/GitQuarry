//! The logins of `gq auth login --web`: `gq` asks for one, the account's owner
//! approves it in a browser, and `gq` collects the token, which nobody sees.
//!
//! It is the device flow of [RFC 8628](https://www.rfc-editor.org/rfc/rfc8628)
//! with the verifier of [RFC 7636](https://www.rfc-editor.org/rfc/rfc7636), and
//! three values keep it safe:
//!
//! - the *code* names the login and travels in the URL, so it is worth nothing
//!   by itself;
//! - the *verifier* never leaves `gq` until it collects. Only its hash is kept
//!   here, and without it a login is answered as one that doesn't exist;
//! - the *confirmation* is shown by `gq` and typed on the page. It is not in the
//!   URL, so a link sent to somebody else can't be approved by following it
//!   (RFC 8628, section 5.4).
//!
//! An approval holds what the token will be, not a token: that is made when it
//! is collected, so an approval nobody collects leaves none behind.
//!
//! In memory and per process, so a restart ends every login under way and all of
//! one has to reach the same process.

use crate::api::limits::Windows;
use crate::auth::domain::pat::{EditedBy, Lifetime, Selection};
use crate::auth::entities::ApiGrant;
use crate::auth::token_permissions::TokenUse;
use crate::storage::uid::Uid;
use gitquarry_wire::hex;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use subtle::ConstantTimeEq;
// The clock a test can pause, as in `api::limits`.
use tokio::time::Instant;

/// How long a login waits to be approved: enough to sign in, confirm it through
/// a provider and choose the repos.
pub const APPROVE_WITHIN: Duration = Duration::from_secs(10 * 60);
/// How long an approval waits for `gq`, which asks every [`POLL_EVERY`].
pub const COLLECT_WITHIN: Duration = Duration::from_secs(2 * 60);
pub const POLL_EVERY: Duration = Duration::from_secs(3);

/// Logins one address may start per minute.
pub const STARTS_PER_MINUTE: u32 = 10;
/// Codes that open nothing one address may collect, or one account may look up,
/// per minute.
pub const MISSES_PER_MINUTE: u32 = 20;
/// Wrong confirmations that end a login.
pub const MAX_WRONG_CONFIRMATIONS: u8 = 5;

/// Without `trust_forwarded_for` everybody behind a proxy is one address, so not
/// as few as one person needs.
const MAX_PER_ADDRESS: usize = 30;
const MAX_LOGINS: usize = 2000;

/// No vowels, so that it spells no word, and nothing easily misread.
const ALPHABET: &[u8; 28] = b"23456789BCDFGHJKMNPQRSTVWXYZ";
const CODE_LEN: usize = 8;
const CONFIRMATION_LEN: usize = 4;

/// The SHA-256 of a verifier.
#[derive(Debug, Clone)]
pub struct Challenge(String);

impl Challenge {
    /// `None` unless `raw` is 64 lowercase hex digits.
    pub fn parse(raw: &str) -> Option<Challenge> {
        let valid = raw.len() == 64 && raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        valid.then(|| Challenge(raw.to_string()))
    }

    fn of(verifier: &str) -> Challenge {
        Challenge(hex::encode(&Sha256::digest(verifier.as_bytes())))
    }

    fn matches(&self, other: &Challenge) -> bool {
        self.0.as_bytes().ct_eq(other.0.as_bytes()).into()
    }
}

/// What `gq` asks for. Nobody has vouched for any of it, and it gives nothing:
/// it only fills in the form that is approved.
#[derive(Debug, Clone)]
pub struct Request {
    pub token_use: &'static TokenUse,
    pub repos: Vec<String>,
    pub groups: Vec<String>,
    /// What the computer calls itself.
    pub device: Option<String>,
    /// Where it came from, as [`crate::api::limits::client`] has it.
    pub address: String,
}

/// A login just started, for `gq` alone.
#[derive(Debug)]
pub struct Started {
    pub code: String,
    pub confirmation: String,
}

/// A login that waits to be approved.
#[derive(Debug)]
pub struct Waiting {
    /// As `gq` shows it, whatever it was looked up as.
    pub code: String,
    pub request: Request,
    pub age: Duration,
}

/// The token its owner approved, to be made when it is collected.
#[derive(Debug)]
pub struct Approval {
    pub owner: Uid,
    /// [`crate::auth::entities::User::session_epoch`] when they approved it: if
    /// they closed their sessions since, it no longer counts.
    pub session_epoch: u64,
    pub label: String,
    pub selection: Selection,
    pub api: ApiGrant,
    pub lifetime: Lifetime,
    pub by: EditedBy<'static>,
}

#[derive(Debug)]
pub enum Collected {
    /// Nobody has answered yet.
    Waiting,
    Denied,
    /// Handed over once: the login is gone.
    Approved(Box<Approval>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// No such login: unknown, expired, answered already, or asked for without
    /// its verifier. Not told apart, so that a guess learns nothing.
    Gone,
    WrongConfirmation,
    TooMany {
        /// Seconds.
        retry_after: u64,
    },
}

enum Answer {
    None,
    Denied,
    Approved(Box<Approval>),
}

struct Login {
    challenge: Challenge,
    confirmation: String,
    wrong: u8,
    request: Request,
    started: Instant,
    expires: Instant,
    answer: Answer,
}

/// Every login under way, held by [`crate::app::AppContext::gq_logins`].
#[derive(Default)]
pub struct GqLogins {
    by_code: Mutex<HashMap<String, Login>>,
    starts: Windows,
    misses: Windows,
}

impl fmt::Debug for GqLogins {
    /// Not the logins, whose confirmations are for `gq` alone.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GqLogins").finish_non_exhaustive()
    }
}

impl GqLogins {
    /// # Errors
    ///
    /// [`Refused::TooMany`], for this address or for the whole server.
    pub fn start(&self, challenge: Challenge, request: Request) -> Result<Started, Refused> {
        let quota = self.starts.hit(&request.address, STARTS_PER_MINUTE);
        if quota.exceeded() {
            return Err(Refused::TooMany {
                retry_after: quota.reset(),
            });
        }
        let mut logins = self.live();
        let from_there = logins.values().filter(|login| login.request.address == request.address);
        if logins.len() >= MAX_LOGINS || from_there.count() >= MAX_PER_ADDRESS {
            return Err(Refused::TooMany { retry_after: 60 });
        }
        let mut code = random_text(CODE_LEN);
        while logins.contains_key(&code) {
            code = random_text(CODE_LEN);
        }
        let started = Started {
            code: shown(&code),
            confirmation: random_text(CONFIRMATION_LEN),
        };
        let now = Instant::now();
        logins.insert(
            code,
            Login {
                challenge,
                confirmation: started.confirmation.clone(),
                wrong: 0,
                request,
                started: now,
                expires: now + APPROVE_WITHIN,
                answer: Answer::None,
            },
        );
        Ok(started)
    }

    /// The login `code` names, for `account` to approve or not.
    ///
    /// # Errors
    ///
    /// [`Refused::Gone`], or [`Refused::TooMany`] for an account that has asked
    /// for too many that aren't there.
    pub fn look_up(&self, account: &Uid, code: &str) -> Result<Waiting, Refused> {
        self.limited(&format!("account:{account}"), || {
            let code = normalized(code);
            let logins = self.live();
            let login = logins.get(&code).filter(|login| login.is_waiting())?;
            Some(Waiting {
                code: shown(&code),
                request: login.request.clone(),
                age: login.started.elapsed(),
            })
        })
    }

    /// Checks what was typed on the page against the confirmation `gq` shows.
    ///
    /// # Errors
    ///
    /// [`Refused::WrongConfirmation`], and [`Refused::Gone`] from the
    /// [`MAX_WRONG_CONFIRMATIONS`]th on, which ends the login.
    pub fn confirm(&self, code: &str, typed: &str) -> Result<(), Refused> {
        let code = normalized(code);
        let mut logins = self.live();
        let login = logins
            .get_mut(&code)
            .filter(|login| login.is_waiting())
            .ok_or(Refused::Gone)?;
        if login.confirmation == normalized(typed) {
            return Ok(());
        }
        login.wrong += 1;
        if login.wrong < MAX_WRONG_CONFIRMATIONS {
            return Err(Refused::WrongConfirmation);
        }
        logins.remove(&code);
        Err(Refused::Gone)
    }

    /// Whether the login was still waiting, and is now approved. Only after
    /// [`Self::confirm`] and once its owner has confirmed who they are.
    #[must_use]
    pub fn approve(&self, code: &str, approval: Approval) -> bool {
        self.answer(code, Answer::Approved(Box::new(approval)))
    }

    /// Whether the login was still waiting, and is now denied.
    pub fn deny(&self, code: &str) -> bool {
        self.answer(code, Answer::Denied)
    }

    fn answer(&self, code: &str, answer: Answer) -> bool {
        let mut logins = self.live();
        let Some(login) = logins.get_mut(&normalized(code)).filter(|login| login.is_waiting()) else {
            return false;
        };
        login.answer = answer;
        login.expires = Instant::now() + COLLECT_WITHIN;
        true
    }

    /// What became of the login `code`, for whoever has its `verifier`. An answer
    /// is given once, however many ask at the same time.
    ///
    /// # Errors
    ///
    /// [`Refused::Gone`], or [`Refused::TooMany`] for an address that has asked
    /// for too many that aren't there.
    pub fn collect(&self, address: &str, code: &str, verifier: &str) -> Result<Collected, Refused> {
        self.limited(&format!("address:{address}"), || {
            let (code, asked) = (normalized(code), Challenge::of(verifier));
            let mut logins = self.live();
            let login = logins.get(&code).filter(|login| login.challenge.matches(&asked))?;
            if login.is_waiting() {
                return Some(Collected::Waiting);
            }
            match logins.remove(&code)?.answer {
                Answer::None => Some(Collected::Waiting),
                Answer::Denied => Some(Collected::Denied),
                Answer::Approved(approval) => Some(Collected::Approved(approval)),
            }
        })
    }

    /// Runs `find` unless `who` is over [`MISSES_PER_MINUTE`], and counts it if
    /// it finds nothing.
    fn limited<T>(&self, who: &str, find: impl FnOnce() -> Option<T>) -> Result<T, Refused> {
        let quota = self.misses.peek(who, MISSES_PER_MINUTE);
        if quota.exceeded() {
            return Err(Refused::TooMany {
                retry_after: quota.reset(),
            });
        }
        find().ok_or_else(|| {
            let _ = self.misses.hit(who, MISSES_PER_MINUTE);
            Refused::Gone
        })
    }

    /// The logins that haven't expired; the others are dropped.
    fn live(&self) -> MutexGuard<'_, HashMap<String, Login>> {
        let mut logins = self.by_code.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        logins.retain(|_, login| login.expires > now);
        logins
    }
}

impl Login {
    fn is_waiting(&self) -> bool {
        matches!(self.answer, Answer::None)
    }
}

/// `raw` as it was made, however it was typed.
fn normalized(raw: &str) -> String {
    raw.chars()
        .filter(char::is_ascii_alphanumeric)
        .take(CODE_LEN + 1)
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// `code` in two halves, for a person to compare.
fn shown(code: &str) -> String {
    match code.split_at_checked(CODE_LEN / 2) {
        Some((start, end)) => format!("{start}-{end}"),
        None => code.to_string(),
    }
}

fn random_text(len: usize) -> String {
    (0..len)
        .map(|_| char::from(ALPHABET[rand::random_range(0..ALPHABET.len())]))
        .collect()
}

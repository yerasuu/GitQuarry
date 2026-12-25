//! In-memory limiters: password attempts, git clones and fetches, composer lookups.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Per-username failed-password-login tracker for every place a password,
/// a TOTP code or a passkey is guessed at: `auth::web::login`'s forms,
/// re-authentication, and git-smart-HTTP's Basic auth. In-memory only, a
/// restart clears it, same as every other session-related thing in this
/// process. Defense-in-depth against brute-forcing one specific account:
/// Argon2id already makes each guess expensive, this caps how many guesses
/// a window allows regardless.
///
/// Keyed by the submitted username, plus a per-client cap on failures
/// (the address [`crate::api::limits::client`] resolves) so one client
/// can't spray guesses across many names, or fill this map with them. The
/// address is a heuristic behind a proxy, not an identity — see
/// `webui::set_cookie`'s doc comment.
#[derive(Debug, Default)]
pub struct LoginAttempts {
    inner: Mutex<TrackedNames>,
    failures_by_client: crate::api::limits::Windows,
}

#[derive(Debug, Default)]
struct TrackedNames {
    by_name: HashMap<String, TrackedName>,
    last_sweep: Option<Instant>,
}

#[derive(Debug)]
struct TrackedName {
    /// When each attempt in the window was admitted. Entered before the
    /// credential is checked, removed by [`LoginAttempts::succeeded`].
    attempts: Vec<Instant>,
    /// When the latest admitted attempt may start; may lie in the future.
    last_start: Instant,
}

const LOGIN_MAX_ATTEMPTS: usize = 5;

const LOGIN_WINDOW: Duration = Duration::from_secs(15 * 60);

/// Ceiling on [`LoginAttempts::penalty`], and on how far ahead
/// [`LoginAttempts::begin`] schedules an attempt. Long enough that guessing
/// is hopeless, short enough that a pile of stalled attempts can't be turned
/// into a connection-exhaustion attack of its own.
const LOGIN_MAX_PENALTY: Duration = Duration::from_secs(10);

/// Failed attempts one client address may make per minute, across every
/// username it tries.
const LOGIN_MAX_FAILURES_PER_CLIENT: u32 = 30;

/// Usernames tracked at once. Past this an attempt on a name not yet
/// tracked is refused: failing closed only costs fresh names their attempts
/// while the table is full, failing open would leave them unthrottled.
const LOGIN_MAX_TRACKED_NAMES: usize = 100_000;

const LOGIN_SWEEP_EVERY: Duration = Duration::from_secs(60);

/// What [`LoginAttempts::begin`] decided about one attempt.
#[derive(Debug, PartialEq, Eq)]
#[must_use]
pub enum Attempt {
    /// Wait this long, then check the credential, then report the outcome:
    /// [`LoginAttempts::succeeded`] on a match, nothing on a mismatch.
    After(Duration),
    /// Too many attempts already queued for this name, or failed from this
    /// client: answer without checking the credential at all.
    Refused,
}

impl LoginAttempts {
    /// Admits one attempt at `username` from `client` and counts it as a
    /// failure until [`Self::succeeded`] says otherwise. `client` is `None`
    /// where the caller is already an authenticated session, so only the
    /// username's own limit applies.
    ///
    /// Counting before the check is what makes the limit hold under
    /// concurrency: were the failure only noted once the check came back, N
    /// requests sent at once would all read the same count and all be
    /// checked. For the same reason each attempt past [`LOGIN_MAX_ATTEMPTS`]
    /// is scheduled its penalty after the previous one's start, not after
    /// now, so parallel attempts at one name run one per penalty, and one
    /// that would start more than [`LOGIN_MAX_PENALTY`] from now is refused.
    ///
    /// A delay rather than the flat rejection a lockout would be: a lockout
    /// keyed on the username alone is a denial of service anyone can aim at
    /// anyone. A delay costs a guesser as much (a few attempts per minute is
    /// not a brute force) while still letting the account's owner in once
    /// the burst is over.
    pub fn begin(&self, client: Option<&str>, username: &str) -> Attempt {
        if let Some(client) = client
            && self
                .failures_by_client
                .hit(client, LOGIN_MAX_FAILURES_PER_CLIENT)
                .exceeded()
        {
            return Attempt::Refused;
        }
        let admitted = self.admit(username);
        if admitted == Attempt::Refused
            && let Some(client) = client
        {
            self.failures_by_client.refund(client);
        }
        admitted
    }

    fn admit(&self, username: &str) -> Attempt {
        let mut tracked = self.lock();
        let now = Instant::now();
        if !tracked.by_name.contains_key(username) && tracked.by_name.len() >= LOGIN_MAX_TRACKED_NAMES {
            return Attempt::Refused;
        }
        let entry = tracked
            .by_name
            .entry(username.to_string())
            .or_insert_with(|| TrackedName {
                attempts: Vec::new(),
                last_start: now,
            });
        entry.attempts.retain(|t| now.duration_since(*t) < LOGIN_WINDOW);
        let start = entry.last_start.max(now) + Self::penalty_for(entry.attempts.len());
        let wait = start - now;
        if wait > LOGIN_MAX_PENALTY {
            return Attempt::Refused;
        }
        entry.last_start = start;
        entry.attempts.push(now);
        Attempt::After(wait)
    }

    /// Sweeps expired names at most once per [`LOGIN_SWEEP_EVERY`], so
    /// the cost of the sweep doesn't grow with every attempt.
    fn lock(&self) -> std::sync::MutexGuard<'_, TrackedNames> {
        let mut tracked = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        if tracked
            .last_sweep
            .is_none_or(|last| now.duration_since(last) >= LOGIN_SWEEP_EVERY)
        {
            tracked.by_name.retain(|_, name| {
                name.attempts.retain(|t| now.duration_since(*t) < LOGIN_WINDOW);
                !name.attempts.is_empty() || name.last_start > now
            });
            tracked.last_sweep = Some(now);
        }
        tracked
    }

    /// The penalty the next attempt at `username` pays: zero until
    /// [`LOGIN_MAX_ATTEMPTS`] failures inside the window, then doubling per
    /// further failure up to [`LOGIN_MAX_PENALTY`].
    pub fn penalty(&self, username: &str) -> Duration {
        let tracked = self.lock();
        let now = Instant::now();
        let recent = tracked.by_name.get(username).map_or(0, |name| {
            name.attempts
                .iter()
                .filter(|t| now.duration_since(**t) < LOGIN_WINDOW)
                .count()
        });
        Self::penalty_for(recent)
    }

    fn penalty_for(recent_failures: usize) -> Duration {
        let Some(over) = recent_failures.checked_sub(LOGIN_MAX_ATTEMPTS) else {
            return Duration::ZERO;
        };
        let secs = 1u64.checked_shl(over.min(16) as u32).unwrap_or(u64::MAX);
        Duration::from_secs(secs).min(LOGIN_MAX_PENALTY)
    }

    /// The attempt [`Self::begin`] admitted matched: forgets `username`'s
    /// failures, and takes the attempt back from `client`'s, which counts
    /// failures only.
    pub fn succeeded(&self, client: Option<&str>, username: &str) {
        self.lock().by_name.remove(username);
        if let Some(client) = client {
            self.failures_by_client.refund(client);
        }
    }

    /// How many distinct usernames are currently paying a penalty — for
    /// `webui::health`'s `/_metrics` gauge, a cheap operational signal that
    /// something (a brute-force attempt, or just someone repeatedly
    /// mistyping their own password) is actively tripping the limiter.
    pub fn locked_count(&self) -> usize {
        let tracked = self.lock();
        let now = Instant::now();
        tracked
            .by_name
            .values()
            .filter(|name| {
                name.attempts
                    .iter()
                    .filter(|t| now.duration_since(**t) < LOGIN_WINDOW)
                    .count()
                    >= LOGIN_MAX_ATTEMPTS
            })
            .count()
    }
}

/// Clone/fetch flood + scraping tracker for `git::http`'s `info/refs`/
/// `upload-pack` handlers (a plain `git clone`/`fetch` over the smart-HTTP
/// transport) — same in-memory sliding-window shape [`LoginAttempts`]
/// already uses, just two independent buckets instead of one: an
/// authenticated caller (resolved username, from a pubkey or HTTP basic
/// auth) gets a higher ceiling than an anonymous one (keyed by client IP,
/// same "not a cryptographic guarantee, good enough as a heuristic behind
/// a trusted proxy" caveat `webui::set_cookie`'s own doc comment already
/// makes for IP-based checks in this codebase). `ssh://` isn't covered
/// here: every `ssh://` connection is already authenticated by construction
/// (no anonymous git+ssh in this codebase), so its own per-account abuse
/// case is thinner, and — unlike smart-HTTP, which shares this app's one
/// HTTP port and middleware stack — it would need its own separate
/// plumbing to reach the same check.
#[derive(Debug, Default)]
pub struct GitRateLimiter {
    by_ip: Mutex<HashMap<String, Vec<Instant>>>,
    by_user: Mutex<HashMap<String, Vec<Instant>>>,
    refused_tokens_by_client: crate::api::limits::Windows,
}

/// Refused tokens one client address may send per minute before none of its
/// tokens is looked up: as many as failed passwords
/// ([`LOGIN_MAX_FAILURES_PER_CLIENT`]). It spares the lookups more than it
/// protects the secrets, 160 random bits each.
const GIT_TOKEN_MAX_FAILURES_PER_CLIENT: u32 = 30;

const GIT_RATE_LIMIT_ANONYMOUS_MAX: usize = 30;

const GIT_RATE_LIMIT_AUTHENTICATED_MAX: usize = 120;

const GIT_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);

fn rate_limit_check(map: &Mutex<HashMap<String, Vec<Instant>>>, key: &str, max: usize) -> bool {
    let mut map = map.lock().expect("git rate limiter mutex poisoned");
    let now = Instant::now();
    // Prunes every key's expired timestamps while the lock is held anyway,
    // so this never grows unbounded from one-off IPs/usernames.
    map.retain(|_, attempts| {
        attempts.retain(|t| now.duration_since(*t) < GIT_RATE_LIMIT_WINDOW);
        !attempts.is_empty()
    });
    let attempts = map.entry(key.to_string()).or_default();
    if attempts.len() >= max {
        return false;
    }
    attempts.push(now);
    true
}

impl GitRateLimiter {
    /// `true` if `ip` is still under [`GIT_RATE_LIMIT_ANONYMOUS_MAX`] clone/
    /// fetch requests within the current window — checked before opening
    /// the local mirror, so a caller already at the ceiling doesn't cost
    /// anything extra.
    pub fn check_anonymous(&self, ip: &str) -> bool {
        rate_limit_check(&self.by_ip, ip, GIT_RATE_LIMIT_ANONYMOUS_MAX)
    }

    /// Same as [`Self::check_anonymous`], keyed by the already-resolved
    /// username instead, at [`GIT_RATE_LIMIT_AUTHENTICATED_MAX`].
    pub fn check_authenticated(&self, username: &str) -> bool {
        rate_limit_check(&self.by_user, username, GIT_RATE_LIMIT_AUTHENTICATED_MAX)
    }

    /// Whether `client` sent so many refused tokens within the last minute that
    /// its next one must be refused unchecked.
    pub(crate) fn token_guesses_spent(&self, client: &str) -> bool {
        self.refused_tokens_by_client
            .peek(client, GIT_TOKEN_MAX_FAILURES_PER_CLIENT)
            .exceeded()
    }

    /// Counts one token from `client` that opened nothing. Not for one that
    /// couldn't be checked: that says nothing about the token.
    pub(crate) fn count_refused_token(&self, client: &str) {
        let _ = self
            .refused_tokens_by_client
            .hit(client, GIT_TOKEN_MAX_FAILURES_PER_CLIENT);
    }

    /// How many distinct IPs/usernames are currently at the ceiling — for
    /// `webui::health`'s `/_metrics` gauge, same operational-signal
    /// reasoning as [`LoginAttempts::locked_count`].
    pub fn limited_count(&self) -> usize {
        let now = Instant::now();
        let count_limited = |map: &Mutex<HashMap<String, Vec<Instant>>>, max: usize| {
            map.lock()
                .expect("git rate limiter mutex poisoned")
                .values()
                .filter(|attempts| {
                    attempts
                        .iter()
                        .filter(|t| now.duration_since(**t) < GIT_RATE_LIMIT_WINDOW)
                        .count()
                        >= max
                })
                .count()
        };
        count_limited(&self.by_ip, GIT_RATE_LIMIT_ANONYMOUS_MAX)
            + count_limited(&self.by_user, GIT_RATE_LIMIT_AUTHENTICATED_MAX)
    }
}

/// Limit on the composer's `#` and `@` completion (`/_issues/suggest`,
/// `/_users/suggest`), per account: each lookup moves the repo's whole issue
/// list over loopback, or reads the accounts holding a grant on it, to
/// answer ten rows. Same sliding window as [`GitRateLimiter`], with a count
/// of its own so typing never uses up an account's clones.
#[derive(Debug, Default)]
pub struct SuggestRateLimiter {
    by_user: Mutex<HashMap<String, Vec<Instant>>>,
}

/// Two a second for the whole window, more than the composer's debounce
/// lets sustained typing send.
const SUGGEST_RATE_LIMIT_MAX: usize = 120;

impl SuggestRateLimiter {
    /// Counts one lookup by `username`; `false` if it is over the limit.
    pub fn check(&self, username: &str) -> bool {
        rate_limit_check(&self.by_user, username, SUGGEST_RATE_LIMIT_MAX)
    }
}

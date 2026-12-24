//! Shared state for the ssh:// server and the web UI (browsing + git
//! smart-HTTP).
//!
//! Both run in the same process and work over the same bucket and the same
//! local mirrors, so they share a single `AppContext`: one storage backend
//! (cheaply `Clone`, brings its own connection pool) and one lock registry,
//! without which a clone and a UI render could touch the same mirror at the
//! same time.

use crate::crypto::Cipher;
use crate::storage::Backend;
use crate::storage::remote::{Manifest, Remote};
use crate::storage::uid::Uid;
use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock as AsyncRwLock};
use tracing::warn;

tokio::task_local! {
    /// Per-request `s3db::RequestCache`-wrapped backend, scoped by
    /// `webui::request_cache_middleware` for the lifetime of one HTTP
    /// request — so a repeat read of the same key within one page render
    /// (the session's own `User`, `ServerSettings`, a repo's `RepoConfig`,
    /// ...) is served from memory instead of a second real S3 round trip.
    /// [`AppContext::backend`] reads this first, falling back to the
    /// shared long-lived backend outside any request (background sweeps,
    /// ssh:// -- which already has its own separate per-connection cache,
    /// see `git::ssh::ConnHandler::cache`). Deliberately task-local, not
    /// process-wide, for the same reason `RequestCache`'s own doc comment
    /// gives: gitquarry runs multiple instances against the same bucket, a
    /// cache that outlived one request could let a revoked permission
    /// stay "live" longer than it should.
    pub static REQUEST_BACKEND: Arc<dyn Backend>;
}

#[derive(Debug)]
pub struct AppContext {
    pub bucket: String,
    /// The address the ssh:// server actually bound at startup (CLI flag >
    /// remote settings > default — see `crate::serve::run`), regardless of
    /// whether that value ever got persisted to `.conf/global.json`. The
    /// web UI's clone-URL widget reads this, not the remote settings
    /// directly — most deployments never save `ssh_bind` there at all
    /// (running on the CLI default is the common case), and deriving the
    /// clone instructions from a field that's usually unset would silently
    /// drop the ssh:// row from a repo whose ssh:// access works fine.
    pub ssh_bind: String,
    pub mirrors_root: PathBuf,
    /// Absolute path to the config: propagated to git hooks, which run with
    /// a different cwd and wouldn't resolve it the same way.
    pub config_path: PathBuf,
    /// Absolute path to this binary, so the `pre-receive` hook doesn't
    /// depend on `gitquarry` being in PATH.
    pub exe_path: PathBuf,
    pub backend: Arc<dyn Backend>,
    pub locks: Locks,
    /// Held by every repo creation and move while it takes a name, see
    /// [`crate::names_in_creation`].
    pub names_in_creation: crate::names_in_creation::NamesInCreation,
    /// Taken by every copy of a whole repo, see [`crate::copy_slots`].
    pub copy_slots: crate::copy_slots::CopySlots,
    /// Held by every copy and move of a repo, and every new release asset,
    /// until its owner is charged for it, see [`crate::owner_quota`].
    pub incoming_bytes: crate::owner_quota::IncomingBytes,
    /// Encrypts everything this process uploads to the bucket. Derived once
    /// at startup (see [`crate::crypto::bootstrap::get_or_create_cipher`])
    /// and shared between the ssh:// server and the web UI (browsing + git
    /// smart-HTTP).
    pub cipher: Arc<Cipher>,
    /// A mirror not queried in longer than this gets evicted by
    /// [`crate::mirror::gc::run_periodic_sweep`].
    pub mirror_max_age: Duration,
    /// Soft cap on `mirrors_root`'s total size: once age-based eviction
    /// runs, least-recently-queried survivors get evicted until back under
    /// this, if still over it.
    pub mirror_max_size_bytes: u64,
    /// A mirror at or above this size is exempt from age-based eviction —
    /// it still fully participates in the size-based pass, so
    /// `mirror_max_size_bytes` is never bypassed. Always has a value (no
    /// external wiring needed to be safe, unlike `oidc`/`mirror_sync`): it
    /// only ever makes eviction more conservative.
    pub mirror_large_repo_threshold_bytes: u64,
    /// `None` unless all four `oidc_*` settings are configured — see
    /// [`gitquarry_auth_crypto::oidc::discover`]. Web UI admin pages and
    /// reading `private` repos over the web both stay exactly as open as
    /// they've always been when this is `None`.
    pub oidc: Option<gitquarry_auth_crypto::oidc::OidcClient>,
    /// Searches at `/_search`, which reads every repo the caller can see.
    /// Its own count, so searching never uses up a caller's clones.
    pub search_rate_limiter: GitRateLimiter,
    /// Issue, milestone and board writes sent through the web, by account;
    /// the API's own are counted by [`Self::api_limits`].
    pub tracker_write_rate_limiter: GitRateLimiter,
    /// Failed-password-login tracker for `auth::web::login`'s local password
    /// form — see [`LoginAttempts`].
    pub login_attempts: LoginAttempts,
    /// Limits the nonexistent accounts one account may name — see
    /// [`crate::auth::username_lookups`].
    pub username_lookups: crate::auth::username_lookups::UsernameLookups,
    /// `None` unless `[federation]` is configured — see
    /// [`FederationLink`]. Every outbound proxy route in `webui` checks
    /// this before forwarding anything; absent, those routes simply don't
    /// exist (see `config::FederationSection`'s own doc comment on the
    /// "`None` = feature fully off" pattern).
    pub federation: Option<FederationLink>,
    /// `None` unless `[tracker]` is configured — see [`TrackerLink`]. Every
    /// issue/board/milestone route in `webui` checks this before forwarding
    /// anything, same "`None` = feature fully off" pattern
    /// `oidc: Option<OidcClient>` already establishes:
    /// `docs/tracker-binary-split-concept.md`.
    pub tracker: Option<TrackerLink>,
    /// `None` unless `[artifacts]` is configured — see [`ArtifactsLink`].
    /// The `/_packages/*` proxy in `webui` answers 503 without it.
    pub artifacts: Option<ArtifactsLink>,
    /// `[web] enabled` — `false` leaves every page, web login and asset out
    /// of `webui::router`, whose machine endpoints stay.
    pub web_enabled: bool,
    /// `config::Config::allow_push_create` — gates the ssh:// receive-pack
    /// handler's implicit "first push creates the repo" branch. `false` by
    /// default (see that field's doc comment for why).
    pub allow_push_create: bool,
    /// `config::Config::trust_forwarded_for` — whether `git::http`'s
    /// anonymous rate limiter may key on `X-Forwarded-For` instead of the
    /// socket address. `false` by default; see that field for why it can't
    /// be on unless a proxy owns the header.
    pub trust_forwarded_for: bool,
    /// `config::Config::webhooks`: where repo webhooks may point, checked
    /// when one is saved.
    pub webhooks: crate::webhooks::DestinationPolicy,
    /// `config::MirrorsSection::asset_trust`: networks a release asset
    /// redirect from each forge host may reach.
    pub mirror_asset_trust: crate::config::AssetTrust,
    /// `config::MirrorsSection::pack_max_memory`, in bytes.
    pub mirror_pack_memory: Option<u64>,
    /// Clone/fetch flood tracker for `git::http`'s `info/refs`/`upload-pack`
    /// handlers — see [`GitRateLimiter`].
    pub git_rate_limiter: GitRateLimiter,
    /// Per-account limit on the composer's completion lookups — see
    /// [`SuggestRateLimiter`].
    pub suggest_rate_limiter: SuggestRateLimiter,
    /// `/_api/v1`'s per-token and failed-authentication rate limits, from
    /// `[api]` in `gitquarry.toml` — see [`crate::api::limits`].
    pub api_limits: crate::api::limits::ApiLimits,
    /// Git LFS object transfer bounds, from `[lfs]` in `gitquarry.toml` —
    /// see [`crate::git::LfsLimits`].
    pub lfs_limits: crate::git::LfsLimits,
    /// Fan-out point for domain state changes (push, MR, issue, release) —
    /// see [`crate::events`].
    pub events: crate::events::EventBus,
    /// `None` unless `gitquarry-server` wired one in at startup — see
    /// [`crate::mirror::MirrorSyncHook`]'s own doc comment for why this is
    /// a trait object rather than a direct dependency on
    /// `gitquarry-mirror-external`.
    pub mirror_sync: Option<Arc<dyn crate::mirror::MirrorSyncHook>>,
    /// Short-TTL cache for [`Self::visible_repo_uids`] — see that method.
    pub visible_repo_uids_cache: VisibleRepoUidsCache,
    /// Short-TTL cache for the repo index's other listings — see
    /// [`crate::home_page`].
    pub home_page_cache: crate::home_page::HomePageCache,
    /// Drain state shared by both listeners, the post-push tasks and the
    /// sweeps — see [`crate::shutdown`].
    pub shutdown: crate::shutdown::Shutdown,
    /// What `/_readyz` checks and its cached verdict — see
    /// [`crate::readiness`].
    pub readiness: crate::readiness::Readiness,
}

/// What core needs to reach `gitquarry-federation`'s own loopback API —
/// the *outbound* half of the IPC boundary (the *inbound* half,
/// `gitquarry-core`'s own `/_internal/*` server, is [`crate::internal_api::run_server`]).
#[derive(Debug, Clone)]
pub struct FederationLink {
    /// `gitquarry-federation.toml`'s `listen` address, as a full
    /// `http://host:port` base URL — `config::FederationSection::federation_url`.
    pub base_url: String,
    /// Shared secret sent as `X-Internal-Token` on every proxied request —
    /// must equal federation's own `internal_token`.
    pub internal_token: String,
    pub http: reqwest::Client,
    /// `config::FederationSection::allow_insecure_peers` — what
    /// [`crate::peer_guard::check`] lets through when core dials a peer
    /// itself (the layer-2 fetch, the PR tab).
    pub peer_transport: crate::peer_guard::PeerTransport,
}

/// What core needs to reach `gitquarry-tracker`'s own loopback API — the
/// *outbound* half of a bidirectional IPC leg: `webui` calls into tracker for issue/board/milestone CRUD via
/// `core_client.rs`-style calls (through `ctx.tracker`), and core pushes a
/// PR-merge notification back through this same link — see
/// `docs/tracker-binary-split-concept.md`.
#[derive(Debug, Clone)]
pub struct TrackerLink {
    /// `gitquarry-tracker.toml`'s `listen` address, as a full
    /// `http://host:port` base URL — `config::TrackerSection::tracker_url`.
    pub base_url: String,
    /// Shared secret sent as `X-Internal-Token` — must equal
    /// `gitquarry-tracker`'s own `internal_token`.
    pub internal_token: String,
    pub http: reqwest::Client,
}

impl TrackerLink {
    /// # Errors
    ///
    /// The HTTP client can't be built.
    pub fn new(section: &crate::config::TrackerSection) -> Result<Self> {
        Ok(Self {
            base_url: section.tracker_url.clone(),
            internal_token: section.internal_token.expose().to_owned(),
            http: gitquarry_wire::ipc::loopback_client().context("building the HTTP client for the tracker")?,
        })
    }
}

/// What core needs to reach `gitquarry-artifacts`'s own loopback API — the
/// outbound half; the inbound half, artifacts asking core for a permission
/// decision, is [`crate::artifacts_api::run_server`]. See
/// `docs/artifacts-concept.md`.
#[derive(Debug, Clone)]
pub struct ArtifactsLink {
    /// `gitquarry-artifacts.toml`'s `listen` address, as a full
    /// `http://host:port` base URL — `config::ArtifactsSection::artifacts_url`.
    pub base_url: String,
    /// Shared secret sent as `X-Internal-Token` — must equal
    /// `gitquarry-artifacts`'s own `internal_token`.
    pub internal_token: String,
    /// Built by [`gitquarry_wire::ipc::streaming_loopback_client`]: package
    /// bodies run to gigabytes, so it has no total timeout, and the
    /// `/_packages/*` proxy bounds inactivity itself.
    pub http: reqwest::Client,
    /// Largest request body the proxy forwards; [`ARTIFACTS_MAX_REQUEST_BYTES`]
    /// in production.
    pub max_request_bytes: u64,
}

/// The biggest body `gitquarry-artifacts` can accept at its highest
/// `max_blob_bytes` (4 GiB): an npm publish carries the tarball in base64
/// plus up to 1 MiB of JSON around it. Artifacts enforces its own,
/// usually far lower, configured limit; this only keeps the proxy from
/// streaming an unbounded body at it.
pub const ARTIFACTS_MAX_REQUEST_BYTES: u64 = (4u64 << 30).div_ceil(3) * 4 + (1 << 20);

/// Backs [`AppContext::visible_repo_uids`]: the anonymous repo index (the
/// site's highest-traffic page) lists every visible repo uid on every
/// render, which is a real `list_prefix` call against the backend —
/// `s3db::CachedBackend` (wired in by [`crate::storage::build_backend`])
/// forwards list operations to the driver uncached, it only caches point
/// `get`s. A few seconds of staleness here is the same "hint, not a fact"
/// tolerance [`crate::storage::settings::list_visible_repo_uids`]'s own doc
/// comment already describes — a repo that just turned visible (or private)
/// shows up a few seconds late either way, self-heals on the next read past
/// the TTL, and `webui::repo::list_visible_repos` re-checks each uid's real
/// `RepoConfig::visibility` regardless, so this can never do worse than that
/// existing lag.
#[derive(Debug, Default)]
pub struct VisibleRepoUidsCache {
    inner: Mutex<Option<(Instant, Vec<Uid>)>>,
}

const VISIBLE_REPO_UIDS_TTL: Duration = Duration::from_secs(10);

/// How long whoever only reads what is mirrored of a peer, a search included,
/// waits for a fetch of it. Enough for an ordinary refresh; a large or stalled
/// one goes on for minutes, with nobody left who asked for it.
const PEER_MIRROR_WAIT: Duration = Duration::from_secs(5);

/// Local mirror ready to use, with the repo's lock held: exclusively from
/// [`AppContext::open_mirror`], shared from [`AppContext::open_mirror_read`].
#[derive(Debug)]
pub struct Mirror {
    pub remote: Remote,
    pub path: PathBuf,
    _guard: MirrorGuard,
}

/// A linked peer's specific repo, synced via a real `git fetch` against the
/// peer's own URL instead of S3 — federation layer 2
/// (`docs/federation-concept.md`), [`AppContext::open_remote_mirror`]'s
/// return type. No `remote: Remote` field like [`Mirror`] has: there's no
/// local S3 storage for this content until someone forks it (not built
/// yet) — only ever a disposable local git mirror, same as [`Mirror`]'s
/// `path` but with nothing backing it in this bucket.
///
/// Holds the mirror's lock shared, so its holder must not change the mirror's
/// refs, objects or HEAD. While it lives, no fetch moves them and neither a
/// failed fetch nor `gc` removes the directory.
#[derive(Debug)]
pub struct PeerMirror {
    pub path: PathBuf,
    _guard: OwnedRwLockReadGuard<()>,
}

/// Which half of [`Locks`] a live [`Mirror`] is holding. An enum rather than
/// two `Mirror` types because every caller uses the mirror identically; all
/// that differs is whether anyone else may be reading it at the same time.
/// Whether an `open_mirror_common` call is somebody actually querying the
/// repo or the startup prewarm refilling a cold cache. Only a query stamps
/// the last-access marker and the bucket-side recent index: a prewarm that
/// stamped them would keep an idle repo warm forever, one restart at a time.
#[derive(Debug, Clone, Copy)]
enum Access {
    Query,
    Warm,
}

#[derive(Debug)]
enum MirrorGuard {
    Shared(#[allow(dead_code)] OwnedRwLockReadGuard<()>),
    Exclusive(#[allow(dead_code)] OwnedRwLockWriteGuard<()>),
}

/// A lock per repo. The local mirror (`mirrors_root/<repo>`) is shared
/// state, but only *mutating* it conflicts: `git init`, a pack download and
/// `update-ref` must not run twice over the same directory at once, while
/// any number of `git log`/`ls-tree`/`upload-pack` readers over an
/// unchanging directory are fine together.
///
/// Hence a read/write lock rather than the plain mutex this used to be:
/// under that mutex a page holding the lock for its whole render blocked
/// every other view of the same repo, measured at 11ms → 920ms for a fast
/// page opened while a slow one was in flight.
#[derive(Debug, Default)]
pub struct Locks {
    inner: Mutex<HashMap<String, Arc<AsyncRwLock<()>>>>,
}

impl Locks {
    /// Exclusive: nothing else touches this repo's mirror while the guard
    /// lives. What every mutation (push, sync, eviction, MR merge) takes.
    pub async fn lock(&self, repo: &str) -> OwnedRwLockWriteGuard<()> {
        self.entry(repo).write_owned().await
    }

    /// Shared: other readers of the same mirror proceed concurrently, no
    /// writer can start. Whether the mirror is fit to be read has to be
    /// checked with the guard held: that it matches the bucket
    /// ([`AppContext::open_mirror_read`]), or for a peer's that its last
    /// fetch is complete ([`AppContext::open_existing_remote_mirror`]).
    pub async fn lock_shared(&self, repo: &str) -> OwnedRwLockReadGuard<()> {
        self.entry(repo).read_owned().await
    }

    fn entry(&self, repo: &str) -> Arc<AsyncRwLock<()>> {
        // The sync Mutex only protects the HashMap; it's never held across
        // an await, so it can't deadlock with the async one.
        let mut map = self.inner.lock().expect("locks mutex poisoned");
        // Repos nobody is using (only the map's own ref left) get dropped:
        // without this the map grows with every distinct path requested.
        map.retain(|_, m| Arc::strong_count(m) > 1);
        Arc::clone(map.entry(repo.to_string()).or_default())
    }
}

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

/// A repo resolved to its stable identity — the uid that's actually its S3
/// storage prefix (`repos/<uid>/...`), plus a [`Remote`] already built
/// against that prefix. Everything past [`AppContext::resolve_repo`]/
/// [`AppContext::create_repo`] operates on this, never on the display name
/// again: the name was only ever needed to find this in the first place
/// (via the `.conf/index/repo-name/...` index), and nothing downstream —
/// git data, the local mirror, the lock — is keyed by it, which is what
/// makes renaming a repo a pure metadata update (see
/// `webui::repo_settings::move_repo`) instead of relocating any data.
pub struct ResolvedRepo {
    pub uid: Uid,
    pub remote: Remote,
}

impl AppContext {
    /// The backend to actually read/write through: inside a web request,
    /// the per-request `RequestCache`-wrapped one scoped by
    /// `webui::request_cache_middleware` (see [`REQUEST_BACKEND`]); outside
    /// one, the shared long-lived backend below. Everywhere in this codebase
    /// that used to read the `backend` field directly now calls this
    /// instead, so a `Remote` built from `resolve_repo`/`create_repo`/
    /// `remote_for_uid` — and every direct `ctx.backend()` call in
    /// `web`/`domain` — automatically benefits within one request without
    /// needing to know whether it's in one.
    pub fn backend(&self) -> Arc<dyn Backend> {
        REQUEST_BACKEND
            .try_with(Arc::clone)
            .unwrap_or_else(|_| Arc::clone(&self.backend))
    }

    /// Every repo uid currently indexed as visible
    /// ([`crate::storage::settings::list_visible_repo_uids`]), through a
    /// short-TTL in-process cache (see [`VisibleRepoUidsCache`]'s own doc
    /// comment for why that's safe here) instead of a real backend list
    /// call on every call. `gitquarry-server`'s startup sequence calls this
    /// once before binding its listeners so the very first request doesn't
    /// pay for a cold list — see `serve::run`.
    pub async fn visible_repo_uids(&self) -> Result<Vec<Uid>> {
        {
            let cached = self.visible_repo_uids_cache.inner.lock().expect("cache mutex poisoned");
            if let Some((fetched_at, uids)) = cached.as_ref()
                && fetched_at.elapsed() < VISIBLE_REPO_UIDS_TTL
            {
                return Ok(uids.clone());
            }
        }
        let uids = crate::storage::settings::list_visible_repo_uids(self.backend().as_ref()).await?;
        *self.visible_repo_uids_cache.inner.lock().expect("cache mutex poisoned") =
            Some((Instant::now(), uids.clone()));
        Ok(uids)
    }

    /// `pub`, not private: `webui::repo_settings::move_repo` (in the
    /// `gitquarry-webui` crate) also needs to build a `Remote` for an
    /// arbitrary uid (checking whether a repo-name claim it's about to
    /// reclaim is genuinely stale), the same primitive
    /// [`Self::create_repo`]'s own self-heal check uses.
    pub fn remote_for_uid(&self, uid: &Uid) -> Remote {
        Remote::new(
            self.backend(),
            format!("{}/{uid}", crate::storage::REPOS_PREFIX),
            Arc::clone(&self.cipher),
        )
    }

    /// Top-level `avatars/` prefix, sibling of [`crate::storage::REPOS_PREFIX`]
    /// rather than nested under any one repo's — an avatar belongs to a user
    /// account, not a repo.
    pub fn avatar_remote(&self) -> Remote {
        Remote::new(self.backend(), "avatars".to_string(), Arc::clone(&self.cipher))
    }

    /// Resolves an already-[`crate::validate::sanitize_path`]d display name
    /// to the repo called that, via the repo-name index — `None` if there is
    /// none, a name the repo had before a move included
    /// ([`crate::storage::settings::resolve_repo_name`]). Costs one GET of the
    /// index and one of the config, which the caller reads next anyway.
    pub async fn resolve_repo(&self, full_name: &str) -> Result<Option<ResolvedRepo>> {
        let Some(uid) =
            crate::storage::settings::resolve_repo_name(self.backend().as_ref(), &self.cipher, full_name).await?
        else {
            return Ok(None);
        };
        Ok(Some(ResolvedRepo {
            remote: self.remote_for_uid(&uid),
            uid,
        }))
    }

    /// Mints a fresh uid and claims `full_name` for it, self-healing a name
    /// squatted by a since-deleted repo (see
    /// `storage::settings::claim_repo_name_self_healing`) — the "new repo
    /// identity" primitive shared by `/_new`, fork's destination, and SSH's
    /// implicit create-on-first-push. `None` if `full_name` is genuinely
    /// claimed by a repo that still exists, or if it names a user/group
    /// namespace: a repo at `acme/team` and a subgroup called `acme/team`
    /// would both answer to `/acme/team`, so whichever exists first wins
    /// (see `auth::access::namespace_reserved`).
    ///
    /// Only the identity: no `RepoConfig` is written, so until the caller
    /// writes one the repo has no `full_name` and renders unlinked. The claim
    /// isn't safe either before the repo has a manifest: another call may take
    /// it for a dead one, unless the caller holds the name in
    /// [`Self::names_in_creation`]. Go through `domain::repo::create`, or
    /// `fork` and the others in `domain`, which settle all of it.
    pub async fn create_repo(&self, full_name: &str) -> Result<Option<ResolvedRepo>> {
        if crate::auth::access::namespace_reserved(self.backend().as_ref(), &self.cipher, full_name).await? {
            return Ok(None);
        }
        let uid = Uid::new();
        let claimed = crate::storage::settings::claim_repo_name_self_healing(
            self.backend().as_ref(),
            &self.cipher,
            full_name,
            &uid,
            |existing_uid| {
                let remote = self.remote_for_uid(existing_uid);
                async move { remote.exists().await }
            },
        )
        .await?;
        if !claimed {
            return Ok(None);
        }
        // A group made since the check above holds the same path.
        if crate::auth::access::namespace_reserved_since(self.backend().as_ref(), full_name).await? {
            crate::storage::settings::release_repo_name(self.backend().as_ref(), &self.cipher, full_name, &uid).await?;
            return Ok(None);
        }
        Ok(Some(ResolvedRepo {
            remote: self.remote_for_uid(&uid),
            uid,
        }))
    }

    /// Where `key`'s mirror lives, rejecting anything that would escape
    /// `mirrors_root` — `key` reaches here from a repo uid, but this is the
    /// one place that turns it into a path, so the check belongs here rather
    /// than at each caller.
    fn mirror_path(&self, key: &str) -> Result<PathBuf> {
        let path = self.mirrors_root.join(key);
        // `starts_with` compares components without resolving `..`, so
        // `_remote/../<uid>` passes it while the OS lands on a local mirror.
        let only_names = Path::new(key)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
        if !only_names || !path.starts_with(&self.mirrors_root) {
            bail!(
                "invalid mirror path: {} is outside {}",
                path.display(),
                self.mirrors_root.display()
            );
        }
        Ok(path)
    }

    /// The bucket's side of what [`Self::open_remote_mirror_at`] does for a
    /// peer: validate path, lock, [`MirrorSetup::bring_up_to_date`].
    async fn open_mirror_common<S: crate::mirror::SyncStrategy>(
        &self,
        key: &str,
        sync: S,
        access: Access,
    ) -> Result<(PathBuf, OwnedRwLockWriteGuard<()>, S::Source)> {
        let path = self.mirror_path(key)?;
        let guard = self.locks.lock(key).await;
        let source = self
            .mirror_setup(self.backend())
            .bring_up_to_date(&path, sync, access)
            .await?;
        if matches!(access, Access::Query) {
            self.note_mirror_use(key);
        }
        Ok((path, guard, source))
    }

    fn mirror_setup(&self, backend: Arc<dyn Backend>) -> MirrorSetup {
        MirrorSetup {
            exe_path: self.exe_path.clone(),
            backend,
            cipher: Arc::clone(&self.cipher),
        }
    }

    /// Records, in the bucket, that `key` was just used — the index
    /// [`crate::mirror::gc::prewarm_recent_mirrors`] reads at startup.
    ///
    /// Detached, and through the long-lived backend rather than
    /// [`Self::backend`]: the write outlives the request that triggered it,
    /// so it must not borrow that request's own cached backend, and no
    /// browse or clone should ever wait on a bucket round trip that only
    /// exists to make the *next* restart faster.
    fn note_mirror_use(&self, key: &str) {
        let backend = Arc::clone(&self.backend);
        let cipher = Arc::clone(&self.cipher);
        let uid = Uid::from(key.to_string());
        self.shutdown.spawn(async move {
            crate::mirror::recent::record_use(backend.as_ref(), &cipher, &uid).await;
        });
    }

    /// Brings `uid`'s mirror up to date without counting as a query — what
    /// the startup prewarm calls. Same work [`Self::open_mirror`] does
    /// (lock, create, sync), minus the two things that would make a restart
    /// look like traffic: it neither refreshes an existing last-access
    /// marker nor re-records the repo as recently used.
    pub async fn warm_mirror(&self, uid: &Uid) -> Result<()> {
        let remote = self.remote_for_uid(uid);
        let sync = crate::mirror::FromBucket { remote: &remote };
        self.open_mirror_common(uid.as_str(), sync, Access::Warm).await?;
        Ok(())
    }

    /// Keyed by `resolved.uid`, not the display name — the local mirror
    /// survives a rename untouched, unlike before this uid scheme existed (a
    /// `move_repo` never touched `mirrors_root`, so a renamed repo's old
    /// mirror just sat there until `mirror::gc` aged it out; now there's
    /// nothing to orphan).
    ///
    /// For a caller that may write to the repo. What the mirror has and the
    /// bucket never got is kept first
    /// ([`crate::mirror::MirrorSyncHook::keep_unsaved_refs`]).
    pub async fn open_mirror(&self, resolved: &ResolvedRepo) -> Result<Mirror> {
        let (mirror, manifest) = self.open_mirror_with_manifest(resolved).await?;
        if let Some(hook) = &self.mirror_sync {
            hook.keep_unsaved_refs(self, resolved, &mirror.path, &manifest).await;
        }
        Ok(mirror)
    }

    /// What [`Self::open_mirror`] keeps before a write, for one that goes
    /// straight to the manifest, such as deleting a branch. It downloads
    /// nothing: in a mirror that is missing or behind the bucket there is
    /// nothing left to tell apart. Only when there is something to keep does it
    /// wait for whoever is reading the mirror.
    ///
    /// The caller must hold no [`Mirror`] of the repo. A failure is only
    /// logged: the write goes on either way.
    pub async fn keep_unsaved_refs(&self, resolved: &ResolvedRepo) {
        if self.mirror_sync.is_none() {
            return;
        }
        let kept = async {
            if self.serves_refs_the_manifest_lacks(resolved).await? {
                self.open_mirror(resolved).await?;
            }
            anyhow::Ok(())
        };
        if let Err(e) = kept.await {
            warn!(repo = %resolved.uid, error = %format!("{e:#}"), "couldn't look for refs pulled earlier and never stored");
        }
    }

    async fn serves_refs_the_manifest_lacks(&self, resolved: &ResolvedRepo) -> Result<bool> {
        let key = resolved.uid.as_str();
        let path = self.mirror_path(key)?;
        let _shared = self.locks.lock_shared(key).await;
        if !crate::mirror::is_synced(&resolved.remote, &path).await? {
            return Ok(false);
        }
        let (manifest, _etag) = resolved.remote.get_manifest().await?;
        let served = crate::git::list_refs_with_oids(&path).await?;
        Ok(served.iter().any(|(name, sha)| manifest.refs.get(name) != Some(sha)))
    }

    /// [`Self::open_mirror`], with the manifest the mirror was synced to, for
    /// the sync that deals with what the bucket never got itself. A manifest
    /// read afterwards may be a later one, which another host has written since,
    /// and can't tell what that is.
    ///
    /// It can lag behind the bucket and the mirror both: a push made through
    /// this server up to a cache TTL ago has moved the mirror already.
    pub async fn open_mirror_with_manifest(&self, resolved: &ResolvedRepo) -> Result<(Mirror, Manifest)> {
        let sync = crate::mirror::FromBucket {
            remote: &resolved.remote,
        };
        let (path, guard, manifest) = self
            .open_mirror_common(resolved.uid.as_str(), sync, Access::Query)
            .await?;
        let mirror = Mirror {
            remote: resolved.remote.clone(),
            path,
            _guard: MirrorGuard::Exclusive(guard),
        };
        Ok((mirror, manifest))
    }

    /// Same lock/ensure/sync/touch shape as [`Self::open_mirror`], but for a
    /// linked peer's repo instead of one in this bucket — federation layer 2
    /// (`docs/federation-concept.md`). Keyed by `_remote/<peer_label>/<repo>`
    /// (both already validated: `peer_label` via `access::validate_peer_name`
    /// at add time, `repo_name` by the caller's own
    /// `validate::sanitize_path` before this is ever called), so it can
    /// never collide with a local mirror's own uid-keyed path or lock —
    /// uids are opaque hex, never containing `/`. Fetched unless it was
    /// fetched within [`crate::mirror::peer::PEER_REFETCH_INTERVAL`], with at
    /// most a few fetches from peers running at once and each one bounded
    /// ([`crate::git::PeerFetchLimits`]).
    ///
    /// A caller dropped while it waits its turn starts no fetch. Once started,
    /// a fetch goes on without its caller, holding the mirror's lock, so
    /// whoever opens the repo next waits for that one: a large repo would never
    /// arrive if each visitor who gives up made the next one begin again. A
    /// drain ends it if nobody waits for it any more.
    ///
    /// Takes a bare `(peer_label, git_base_url)` pair rather than a
    /// `crate::federation::entities::Peer` — after the core/federation
    /// binary split (`docs/federation-binary-split-concept.md` section 14)
    /// core no longer keeps that type around just to call this; every
    /// caller that still has an old `Peer` value passes its two fields
    /// explicitly instead.
    ///
    /// # Errors
    ///
    /// The URL refused by [`crate::peer_guard::check`], a new mirror past
    /// [`crate::mirror::peer::MAX_MIRRORS_PER_PEER`] for this peer,
    /// [`crate::mirror::peer::PeerFetchBusy`], or a failed fetch. A mirror
    /// left without a complete fetch is removed, and so is any whose peer sent
    /// more than a repository needs
    /// ([`crate::git::remote_output::RemoteFlood`]). One whose fetch was cut by
    /// a drain stays, also past a failed call while its git is still writing,
    /// but no call returns it before a fetch completes.
    pub async fn open_remote_mirror_at(
        &self,
        peer_label: &str,
        git_base_url: &str,
        repo_name: &str,
    ) -> Result<PeerMirror> {
        let rel = format!("_remote/{peer_label}/{repo_name}");
        let path = self.mirror_path(&rel)?;
        if !tokio::fs::try_exists(path.join("HEAD")).await.unwrap_or(false) {
            let peer_root = self.mirror_path(&format!("_remote/{peer_label}"))?;
            if crate::mirror::peer::count_mirrors(&peer_root).await >= crate::mirror::peer::MAX_MIRRORS_PER_PEER {
                bail!(
                    "this server already mirrors {} repos of {peer_label}",
                    crate::mirror::peer::MAX_MIRRORS_PER_PEER
                );
            }
        }
        let url = format!("{}/{repo_name}", git_base_url.trim_end_matches('/'));
        let peer = crate::peer_guard::check(&url, self.peer_transport()).await?;
        let shared = self.locks.lock_shared(&rel).await;
        if crate::mirror::peer::fetched_recently(&path).await {
            return Ok(Self::read_peer_mirror(path, shared).await);
        }
        drop(shared);
        let guard = self.locks.lock(&rel).await;
        // Another caller's fetch may have ended while this one waited.
        if crate::mirror::peer::fetched_recently(&path).await {
            return Ok(Self::read_peer_mirror(path, guard.downgrade()).await);
        }
        let slot = match crate::mirror::peer::fetch_slot(peer_label).await {
            Ok(slot) => slot,
            Err(e) => {
                discard_incomplete_peer_mirror(&path, &guard).await;
                return Err(e);
            }
        };
        let sync = crate::mirror::FromRemoteUrl { peer, slot };
        let guard = self.fetch_peer_mirror(path.clone(), guard, sync).await?;
        self.note_mirror_use(&rel);
        Ok(PeerMirror {
            path,
            // Atomic, so no other fetch gets in before this caller has read
            // what its own brought.
            _guard: guard.downgrade(),
        })
    }

    /// Fetches the peer mirror at `path`, whose lock is `guard`, in a task of
    /// its own that a dropped caller leaves running, and gives the lock back.
    async fn fetch_peer_mirror(
        &self,
        path: PathBuf,
        guard: OwnedRwLockWriteGuard<()>,
        sync: crate::mirror::FromRemoteUrl,
    ) -> Result<OwnedRwLockWriteGuard<()>> {
        // Not the request's backend, whose cache is meant to end with it.
        let setup = self.mirror_setup(Arc::clone(&self.backend));
        let draining = self.shutdown.drain_started_owned();
        let (mut done, outcome) = tokio::sync::oneshot::channel();
        self.shutdown.spawn(async move {
            let fetch = async {
                let fetched = setup.bring_up_to_date(&path, sync, Access::Query).await;
                if fetched.is_err() {
                    discard_incomplete_peer_mirror(&path, &guard).await;
                }
                fetched
            };
            let unwanted = async {
                draining.await;
                done.closed().await;
            };
            let fetched = tokio::select! {
                fetched = fetch => fetched,
                // The next start can fetch it again, and up to ten minutes of
                // this one would only hold up the restart.
                () = unwanted => return,
            };
            if let Err(Err(e)) = done.send(fetched.map(|()| guard)) {
                warn!(path = %path.display(), error = %format!("{e:#}"), "a peer's fetch failed after its visitor left");
            }
        });
        outcome.await.context("the fetch from the peer was cut")?
    }

    /// [`Self::open_remote_mirror_at`] without the fetch, for a visitor who
    /// may only read what is already mirrored: `None` when nothing is, or
    /// only part of a fetch that was cut, and nothing is created. Also `None`
    /// while a fetch keeps the mirror for longer than [`PEER_MIRROR_WAIT`].
    ///
    /// # Errors
    ///
    /// `peer_label`/`repo_name` making a path outside `mirrors_root`.
    pub async fn open_existing_remote_mirror(&self, peer_label: &str, repo_name: &str) -> Result<Option<PeerMirror>> {
        let rel = format!("_remote/{peer_label}/{repo_name}");
        let path = self.mirror_path(&rel)?;
        let Ok(shared) = tokio::time::timeout(PEER_MIRROR_WAIT, self.locks.lock_shared(&rel)).await else {
            return Ok(None);
        };
        if !crate::mirror::peer::is_complete(&path).await {
            return Ok(None);
        }
        Ok(Some(Self::read_peer_mirror(path, shared).await))
    }

    /// `path` for a caller that found it complete with `shared` held.
    async fn read_peer_mirror(path: PathBuf, shared: OwnedRwLockReadGuard<()>) -> PeerMirror {
        // Best-effort for the reason `open_mirror_read` gives.
        if let Err(e) = crate::mirror::gc::touch_last_access_if_stale(&path).await {
            warn!(error = %e, "couldn't touch mirror last-access marker");
        }
        PeerMirror { path, _guard: shared }
    }

    /// How core may reach a peer: [`FederationLink::peer_transport`], and
    /// [`crate::peer_guard::PeerTransport::SecureOnly`] without `[federation]`.
    pub fn peer_transport(&self) -> crate::peer_guard::PeerTransport {
        self.federation
            .as_ref()
            .map_or(crate::peer_guard::PeerTransport::SecureOnly, |link| link.peer_transport)
    }

    /// [`Self::open_mirror`] for a request that only reads the mirror — a
    /// web UI page, a clone. Holds the repo's lock *shared* whenever the
    /// mirror already matches the manifest in the bucket, which is every
    /// view of a repo nobody has pushed to since the last one, so
    /// concurrent readers of the same repo stop queueing behind each other.
    ///
    /// Falls back to the exclusive path when the mirror is missing or
    /// stale, because bringing it up to date *is* a write (`git init`, pack
    /// downloads, `update-ref`). Once it has, the lock goes back to shared
    /// in one step, so no writer gets in before this caller has read what
    /// it synced.
    ///
    /// The holder must not change the mirror's refs or HEAD, nor remove
    /// anything from it: others may be reading. Adding objects is fine, git
    /// never overwrites one.
    pub async fn open_mirror_read(&self, resolved: &ResolvedRepo) -> Result<Mirror> {
        let key = resolved.uid.as_str();
        let path = self.mirror_path(key)?;
        let shared = self.locks.lock_shared(key).await;
        if crate::mirror::is_synced(&resolved.remote, &path).await? {
            // Debounced, unlike the exclusive path's unconditional touch:
            // without it a repo that's browsed constantly but never pushed
            // to would age out of `mirror::gc`'s sweep and be re-downloaded
            // for no reason. Best-effort for the same reason it is there.
            if let Err(e) = crate::mirror::gc::touch_last_access_if_stale(&path).await {
                warn!(error = %e, "couldn't touch mirror last-access marker");
            }
            // Debounced the same way inside `recent::record_use`, and for
            // the same reason: this is the path most repo traffic takes.
            self.note_mirror_use(key);
            return Ok(Mirror {
                remote: resolved.remote.clone(),
                path,
                _guard: MirrorGuard::Shared(shared),
            });
        }
        drop(shared);
        let sync = crate::mirror::FromBucket {
            remote: &resolved.remote,
        };
        let (path, guard, _manifest) = self.open_mirror_common(key, sync, Access::Query).await?;
        Ok(Mirror {
            remote: resolved.remote.clone(),
            path,
            _guard: MirrorGuard::Shared(guard.downgrade()),
        })
    }
}

/// Removes the mirror a failed fetch left at `path`, unless it is complete
/// from before: without this every failed name would stay on disk, and count
/// against the peer's limit, until `gc`.
///
/// Also left alone while a git that outlived its fetch still writes in it,
/// which can take minutes: that git would fail halfway, or put back part of the
/// directory. The next fetch waits for it and goes on from what it left.
async fn discard_incomplete_peer_mirror(path: &Path, _lock: &OwnedRwLockWriteGuard<()>) {
    if crate::mirror::peer::is_complete(path).await || crate::git::stale_locks::is_being_written(path) {
        return;
    }
    if let Err(e) = tokio::fs::remove_dir_all(path).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        warn!(path = %path.display(), error = %e, "couldn't remove a peer mirror whose fetch failed");
    }
}

/// What bringing a mirror up to date takes from the [`AppContext`], owned so
/// that it can go on in a task of its own.
struct MirrorSetup {
    exe_path: PathBuf,
    backend: Arc<dyn Backend>,
    cipher: Arc<Cipher>,
}

impl MirrorSetup {
    /// Creates the mirror at `path` if it isn't there and syncs it. `sync` is
    /// the one seam between a repo of this bucket and a peer's: which of the
    /// two real sync mechanisms applies, see [`crate::mirror::SyncStrategy`].
    /// The caller must hold the mirror's exclusive lock.
    async fn bring_up_to_date<S: crate::mirror::SyncStrategy>(
        &self,
        path: &Path,
        sync: S,
        access: Access,
    ) -> Result<S::Source> {
        crate::mirror::ensure_bare_repo(path, &self.exe_path, sync.object_format()).await?;
        // Best-effort: without it, commits this instance signed show as
        // unsigned rather than verified. That's a worse-looking page, never
        // a broken repository, and must not stop a clone or a push.
        if let Err(e) = self.install_allowed_signers(path).await {
            warn!(error = %e, "couldn't teach the mirror this instance's signing key");
        }
        let source = sync.sync(path).await?;
        // Marks this mirror as just-queried so the periodic sweep
        // (`crate::mirror::gc`) doesn't evict it as stale. Best-effort: a failure
        // here would just make this mirror a slightly earlier eviction
        // candidate, not worth failing the whole request over.
        let touched = match access {
            Access::Query => crate::mirror::gc::touch_last_access(path).await,
            // A mirror the prewarm just created has no marker at all, which
            // `gc` reads as maximally stale — the next sweep would evict
            // what startup had just paid to download. Anything already on
            // disk keeps the mtime it had, so a restart can't reset the
            // eviction order.
            Access::Warm => crate::mirror::gc::touch_last_access_if_missing(path).await,
        };
        if let Err(e) = touched {
            warn!(error = %e, "couldn't touch mirror last-access marker");
        }
        Ok(source)
    }

    /// Wires [`crate::git::signing::install_allowed_signers`] up with the key
    /// this bucket owns.
    async fn install_allowed_signers(&self, bare_repo: &Path) -> Result<()> {
        // The presence check first, and only then the key: `install_allowed_signers`
        // returns early for a mirror that already has the file, but reading the
        // key to hand it one costs a bucket `get` (and, the very first time,
        // *creates* the key) — paid on every open of every already-configured
        // mirror before this check moved up here.
        if crate::git::signing::allowed_signers_installed(bare_repo).await {
            return Ok(());
        }
        let key = crate::git::signing::load_or_create(self.backend.as_ref(), &self.cipher).await?;
        crate::git::signing::install_allowed_signers(bare_repo, &key).await
    }
}

pub fn default_mirrors_root(bucket: &str) -> PathBuf {
    let sanitized: String = bucket
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' { c } else { '_' })
        .collect();
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("gitquarry")
        .join("mirrors")
        .join(sanitized)
}

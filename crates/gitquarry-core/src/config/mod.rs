//! Local `gitquarry.toml` loading. The first-run wizard that creates one
//! when it's missing now lives in `gitquarry-server` (as `setup`), not
//! here — it needs `gitquarry-webui`'s `esc`/`layout`/`non_empty` to render
//! its form, and this crate can't depend on that without a cycle.

use crate::storage::entities::Visibility;
use anyhow::{Context, Result, bail};
use gitquarry_config::{ConfigFile, Secret, warn_unknown_keys};
use gitquarry_wire::ipc::AcceptedTokens;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

mod mirrors;
mod renamed;
mod unknown;

pub use mirrors::{AssetTrust, MirrorsSection};

// Which storage driver a bucket uses, and that driver's connection
// parameters, now live in the `s3db` crate (it needs them to build a
// `Backend` without depending on gitquarry) — re-exported here so
// `gitquarry.toml` parsing and every existing call site keep working
// unchanged.
pub use s3db::{BackendConfig, LocalEngine, LocalParams, R2Params, ResilienceConfig, S3Params};

/// The main toml (buckets/credentials/passphrase) lives loose at the project
/// root, NOT under `.conf/`: `.conf/` is for everything else (remote config
/// on the bucket side in the storage backend, see
/// `storage::settings`/`auth::access`/`crypto::bootstrap` — a different
/// namespace, backend keys, not local filesystem). The user global one is
/// `config.toml`, unlike the module binaries, whose global file keeps their
/// local name.
const CONFIG_FILE: ConfigFile = ConfigFile {
    env_var: "GITQUARRY_CONFIG",
    local_name: "gitquarry.toml",
    global_name: "config.toml",
};

const READ_HINT: &str = "create the file with [buckets.<name>] sections";

#[derive(Debug, Clone, Deserialize)]
pub struct BucketConfig {
    #[serde(flatten)]
    pub backend: BackendConfig,
    /// Passphrase that encrypts everything this bucket uploads (packs,
    /// refs, settings, SSH keys — everything except object names). Required
    /// regardless of driver: the storage provider is an intermediary, it
    /// must never be able to read anything in the clear. Never stored on
    /// the backend; only the salt derived from it (see
    /// [`crate::crypto::bootstrap`]).
    pub passphrase: Secret,
    /// Concurrency caps, retry/backoff, circuit breaker, and the
    /// cross-request raw-bytes LRU (`resilience.cache.*`) that
    /// [`crate::storage::build_backend`] wraps this bucket's driver in.
    /// Missing entirely from `gitquarry.toml` (or any field within it) falls
    /// back to `s3db`'s own defaults — a 10k-entry/30s-TTL cache and
    /// 64/32/16 concurrent get/put/list. `cache.ttl` doesn't lengthen the
    /// two seconds authentication and permission reads are cached for.
    #[serde(default)]
    pub resilience: ResilienceConfig,
}

/// `[federation]` in `gitquarry.toml` — optional. Absent means core runs
/// standalone: no `/_internal/*` loopback server, no outbound proxy routes,
/// no `/_remote/*` lookups registered. Same "`None` = feature fully off,
/// never a half-wired no-op" pattern `oidc: Option<OidcClient>` already
/// establishes (`docs/federation-binary-split-concept.md` section 4).
#[derive(Debug, Clone, Deserialize)]
pub struct FederationSection {
    /// Loopback address the `/_internal/*` API binds to — a
    /// `gitquarry-federation` process calls in on this, never a public
    /// listener of its own.
    pub internal_bind: String,
    /// Shared secret gating every `/_internal/*` request, manually kept
    /// identical to `gitquarry-federation.toml`'s own `internal_token` — no
    /// auto-generation, no filesystem coupling between the two configs.
    pub internal_token: Secret,
    /// During a rotation, the token `internal_token` replaces: still accepted
    /// on the loopback listener, never sent (`docs/secret-rotation.md`).
    #[serde(default)]
    pub internal_token_previous: Option<Secret>,
    /// `gitquarry-federation`'s own loopback address (its `listen`) —
    /// where core forwards the outbound proxy routes (`/_peers`,
    /// `/_profile/*/tokens`, `/_api/*`, ...) it registers on its public
    /// router. Same shared secret (`internal_token`) authenticates this
    /// direction too — federation's whole router requires it, not just its
    /// own `/_internal-out/*` subset (see `gitquarry-federation`'s
    /// `web` module doc comment for why).
    pub federation_url: String,
    /// Lets core's own calls to a peer (the layer-2 `git fetch`, the PR tab)
    /// use `http://` and reach internal addresses, like the key of the same
    /// name in `gitquarry-federation.toml` does for federation's: for a lab
    /// whose peers live on loopback or a private network. Off by default.
    #[serde(default)]
    pub allow_insecure_peers: bool,
}

/// `[tracker]` in `gitquarry.toml` — optional, same "`None` = feature fully
/// off, never a half-wired no-op" pattern `oidc: Option<OidcClient>`
/// already establishes. Absent means core has no way to reach `gitquarry-tracker`'s
/// loopback API and the issues/board/milestones tabs disappear entirely
/// from the web UI. See `docs/tracker-binary-split-concept.md`.
#[derive(Debug, Clone, Deserialize)]
pub struct TrackerSection {
    /// Loopback address the `/_internal/*` server binds to — see
    /// `docs/tracker-binary-split-concept.md`.
    pub internal_bind: String,
    /// Lets `internal_bind` be a non-loopback address. Off by default: the
    /// loopback API speaks plain HTTP with a bearer token, so exposing it is
    /// a deliberate choice that needs a private network or TLS in front, and
    /// is logged as a warning at startup.
    #[serde(default)]
    pub allow_non_loopback: bool,
    /// Shared secret gating that server, manually kept identical to
    /// `gitquarry-tracker.toml`'s own `internal_token`.
    pub internal_token: Secret,
    /// During a rotation, the token `internal_token` replaces: still accepted
    /// on the loopback listener, never sent (`docs/secret-rotation.md`).
    #[serde(default)]
    pub internal_token_previous: Option<Secret>,
    /// `gitquarry-tracker`'s own loopback address (its `listen`) — where
    /// `webui` forwards issue/board/milestone CRUD, and where core pushes a
    /// PR-merge notification for issue auto-close.
    pub tracker_url: String,
}

/// `[artifacts]` in `gitquarry.toml` — optional, same "`None` = feature
/// fully off" pattern as [`TrackerSection`]. Absent means core never mounts
/// `/_internal/artifacts/*`, so a `gitquarry-artifacts` process pointed at it
/// gets no permission answer and refuses every publish. See
/// `docs/artifacts-concept.md`.
#[derive(Debug, Clone, Deserialize)]
pub struct ArtifactsSection {
    /// Loopback address core's artifacts-only `/_internal/*` server binds
    /// to: what `gitquarry-artifacts.toml`'s `core_internal_url` points at.
    pub internal_bind: String,
    /// Shared secret gating that server, manually kept identical to
    /// `gitquarry-artifacts.toml`'s own `internal_token`.
    pub internal_token: Secret,
    /// During a rotation, the token `internal_token` replaces: still accepted
    /// on the loopback listener, never sent (`docs/secret-rotation.md`).
    #[serde(default)]
    pub internal_token_previous: Option<Secret>,
    /// `gitquarry-artifacts`'s own loopback address (its `listen`), as a full
    /// `http://host:port` base URL.
    pub artifacts_url: String,
}

impl FederationSection {
    /// What core's loopback listener for this module accepts.
    pub fn accepted_tokens(&self) -> AcceptedTokens {
        accepted_tokens(&self.internal_token, self.internal_token_previous.as_ref())
    }
}

impl TrackerSection {
    /// What core's loopback listener for this module accepts.
    pub fn accepted_tokens(&self) -> AcceptedTokens {
        accepted_tokens(&self.internal_token, self.internal_token_previous.as_ref())
    }
}

impl ArtifactsSection {
    /// What core's loopback listener for this module accepts.
    pub fn accepted_tokens(&self) -> AcceptedTokens {
        accepted_tokens(&self.internal_token, self.internal_token_previous.as_ref())
    }
}

/// An IP literal in the loopback range, not a hostname that could resolve elsewhere.
fn require_loopback(section: &str, bind: &str, allow_non_loopback: bool, path: &Path) -> Result<()> {
    let addr: std::net::SocketAddr = bind
        .parse()
        .with_context(|| format!("[{section}] `internal_bind` in {} is not an ip:port", path.display()))?;
    if !addr.ip().is_loopback() && !allow_non_loopback {
        bail!(
            "[{section}] `internal_bind` = {bind} in {} is not a loopback address (use 127.0.0.1 or [::1], \
             or set `allow_non_loopback = true` to expose it on purpose)",
            path.display()
        );
    }
    Ok(())
}

fn is_blank(current: &Secret, previous: Option<&Secret>) -> bool {
    std::iter::once(current)
        .chain(previous)
        .any(|token| token.expose().trim().is_empty())
}

fn accepted_tokens(current: &Secret, previous: Option<&Secret>) -> AcceptedTokens {
    AcceptedTokens::new(
        current.expose().to_owned(),
        previous.map(|previous| previous.expose().to_owned()),
    )
}

/// `[api]` in `gitquarry.toml`: how much one client may ask of `/_api/v1`
/// (see [`crate::api::limits`]). Optional, as is every key in it; a missing
/// one keeps its default. Each value can be lowered, never raised past the
/// ceiling the API module names for it: a value outside `1..=ceiling` stops
/// startup, so an operator learns of it instead of getting a silent clamp.
///
/// ```toml
/// [api]
/// requests_per_minute = 120
/// failed_auth_per_minute = 30
/// max_page_size = 100
/// max_response_bytes = 1048576
/// path_required_above_mib = 256
/// max_token_lifetime_days = 365
/// max_sensitive_token_lifetime_days = 90
/// max_admin_token_lifetime_days = 30
/// ```
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApiSection {
    /// Requests per minute one API token may make, counted per token.
    /// Default 120, ceiling [`crate::api::limits::REQUESTS_PER_MINUTE_CEILING`].
    pub requests_per_minute: u32,
    /// Requests per minute without a token, or with one the API refuses,
    /// counted per client address as [`Config::trust_forwarded_for`]
    /// resolves it. Past it the address gets `429` before any token is
    /// looked up, which is what bounds guessing secrets. Default 30, ceiling
    /// [`crate::api::limits::FAILED_AUTH_PER_MINUTE_CEILING`].
    pub failed_auth_per_minute: u32,
    /// Most items one page of a listing holds; a `limit=` above it is
    /// refused, and the default page is the smaller of 50 and this. Default
    /// and ceiling [`crate::api::cursor::MAX_LIMIT`].
    pub max_page_size: u32,
    /// Most bytes one response body holds; a larger one is answered with
    /// `response_too_large` instead. At least
    /// [`crate::api::limits::MIN_RESPONSE_BYTES`], so an error body always
    /// fits. Default 1 MiB, ceiling
    /// [`crate::api::limits::MAX_RESPONSE_BYTES_CEILING`].
    pub max_response_bytes: u32,
    /// Size of a repo's object store, in MiB, above which a log or a text
    /// search must name a `path`: unscoped, either walks the whole repo.
    /// `0` asks for a path on every repo. Default 256, ceiling
    /// [`crate::api::limits::PATH_REQUIRED_ABOVE_MIB_CEILING`].
    pub path_required_above_mib: u32,
    /// Most days a personal access token (git or API) may live when it is
    /// created or renewed; asking for more is refused. Absent (`None`) is
    /// [`crate::auth::domain::pat::DEFAULT_MAX_LIFETIME_DAYS`], applied by
    /// [`crate::api::limits::ApiLimits::new`]; an explicit `0` sets no
    /// maximum, and only then may a token be created without an expiry.
    /// Tokens created before it was set keep the expiry they have. Ceiling
    /// [`crate::auth::domain::pat::MAX_LIFETIME_DAYS`].
    pub max_token_lifetime_days: Option<u32>,
    /// The same for a token with a
    /// [`Risk::Sensitive`](crate::auth::token_permissions::Risk::Sensitive)
    /// permission, such as `repo:admin` or `repo:create`. Absent is
    /// [`crate::auth::domain::pat::DEFAULT_SENSITIVE_MAX_LIFETIME_DAYS`], or
    /// [`Self::max_token_lifetime_days`] when lower, which is its ceiling too.
    /// No value lifts it: an explicit `0` is refused.
    pub max_sensitive_token_lifetime_days: Option<u32>,
    /// The same for a token with a permission over the instance (`admin:read`,
    /// `admin:write`). Absent is
    /// [`crate::auth::domain::pat::DEFAULT_ADMIN_MAX_LIFETIME_DAYS`], or the
    /// maximum of a sensitive one when lower, which is its ceiling too, so that
    /// no permission added to a token ever gives it more time.
    pub max_admin_token_lifetime_days: Option<u32>,
}

impl Default for ApiSection {
    fn default() -> Self {
        ApiSection {
            requests_per_minute: 120,
            failed_auth_per_minute: 30,
            max_page_size: crate::api::cursor::MAX_LIMIT,
            max_response_bytes: 1024 * 1024,
            path_required_above_mib: 256,
            max_token_lifetime_days: None,
            max_sensitive_token_lifetime_days: None,
            max_admin_token_lifetime_days: None,
        }
    }
}

impl ApiSection {
    fn check(&self, path: &Path) -> Result<()> {
        use crate::api::limits;
        let maxima = limits::TokenMaxima::of(self);
        let keys = [
            (
                "requests_per_minute",
                self.requests_per_minute,
                1,
                limits::REQUESTS_PER_MINUTE_CEILING,
            ),
            (
                "failed_auth_per_minute",
                self.failed_auth_per_minute,
                1,
                limits::FAILED_AUTH_PER_MINUTE_CEILING,
            ),
            ("max_page_size", self.max_page_size, 1, crate::api::cursor::MAX_LIMIT),
            (
                "max_response_bytes",
                self.max_response_bytes,
                limits::MIN_RESPONSE_BYTES,
                limits::MAX_RESPONSE_BYTES_CEILING,
            ),
            (
                "path_required_above_mib",
                self.path_required_above_mib,
                0,
                limits::PATH_REQUIRED_ABOVE_MIB_CEILING,
            ),
            (
                "max_token_lifetime_days",
                self.max_token_lifetime_days.unwrap_or(0),
                0,
                crate::auth::domain::pat::MAX_LIFETIME_DAYS,
            ),
            (
                "max_sensitive_token_lifetime_days",
                self.max_sensitive_token_lifetime_days.unwrap_or(1),
                1,
                maxima.longest(),
            ),
            (
                "max_admin_token_lifetime_days",
                self.max_admin_token_lifetime_days.unwrap_or(1),
                1,
                maxima.sensitive,
            ),
        ];
        for (key, value, floor, ceiling) in keys {
            if !(floor..=ceiling).contains(&value) {
                bail!(
                    "[api] {key} = {value} in {} is out of range (use {floor} to {ceiling})",
                    path.display()
                );
            }
        }
        Ok(())
    }
}

/// `[lfs]`: bounds on Git LFS object transfers over HTTP. Optional; a
/// value outside its range stops startup.
///
/// ```toml
/// [lfs]
/// max_object_bytes = 2147483648
/// max_concurrent_downloads = 16
/// ```
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LfsSection {
    /// Largest object `PUT .../info/lfs/objects/<oid>` accepts, answered
    /// with 413 past it. The upload is spooled to `TMPDIR` while it is
    /// hashed, so this is also what one upload can put on that disk.
    /// Default 2 GiB, from 1 MiB to 64 GiB.
    pub max_object_bytes: u64,
    /// Object downloads served at once, anonymous ones on public repos
    /// included. Each decrypts the whole object into `TMPDIR` before the
    /// first byte goes out; one more is answered with 503 and
    /// `Retry-After` instead of queueing. Default 16, from 1 to 1024.
    pub max_concurrent_downloads: u32,
}

impl Default for LfsSection {
    fn default() -> Self {
        LfsSection {
            max_object_bytes: 2 << 30,
            max_concurrent_downloads: 16,
        }
    }
}

impl LfsSection {
    fn check(&self, path: &Path) -> Result<()> {
        let keys = [
            ("max_object_bytes", self.max_object_bytes, 1 << 20, 64 << 30),
            (
                "max_concurrent_downloads",
                u64::from(self.max_concurrent_downloads),
                1,
                1024,
            ),
        ];
        for (key, value, floor, ceiling) in keys {
            if !(floor..=ceiling).contains(&value) {
                bail!(
                    "[lfs] {key} = {value} in {} is out of range (use {floor} to {ceiling})",
                    path.display()
                );
            }
        }
        Ok(())
    }
}

/// `[maintenance]`: what the server does to a repo's storage by itself.
/// Optional, and off unless a key turns it on.
///
/// ```toml
/// [maintenance]
/// repack_at_packs = 50
/// ```
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MaintenanceSection {
    /// Packs at which a push gets its repo repacked, see
    /// [`crate::maintenance::auto`]. `0`, the default, never does; otherwise
    /// from 2 to 10000.
    pub repack_at_packs: usize,
}

impl MaintenanceSection {
    fn check(&self, path: &Path) -> Result<()> {
        // A repack leaves one pack, so at 1 every push would start another.
        if !matches!(self.repack_at_packs, 0 | 2..=10_000) {
            bail!(
                "[maintenance] repack_at_packs = {} in {} is out of range (use 2 to 10000, or 0 for no automatic repack)",
                self.repack_at_packs,
                path.display()
            );
        }
        Ok(())
    }
}

/// `[web]` in `gitquarry.toml`: the browsing UI. Optional.
///
/// ```toml
/// [web]
/// enabled = true
/// ```
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebSection {
    /// `false` serves no page, web login, settings nor their assets, and
    /// never opens the setup wizard. Everything a machine calls on the same
    /// port (git over HTTP, LFS, the APIs, packages, federation, health and
    /// metrics) stays. Default `true`.
    pub enabled: bool,
}

impl Default for WebSection {
    fn default() -> Self {
        WebSection { enabled: true }
    }
}

/// `[ssh]` in `gitquarry.toml`: the ssh server. Optional.
///
/// ```toml
/// [ssh]
/// hybrid_host_key = true
/// ```
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SshSection {
    /// `false` offers the Ed25519 host key alone, and neither creates nor reads
    /// the hybrid `ssh-mldsa44-ed25519` one. User keys of that type work
    /// either way. Default `true`.
    pub hybrid_host_key: bool,
}

impl Default for SshSection {
    fn default() -> Self {
        SshSection { hybrid_host_key: true }
    }
}

/// The keys on pushing to a repo that doesn't exist, as `--set` and the
/// environment give them when there is no file.
#[derive(Deserialize)]
struct PushCreateKeys {
    #[serde(default)]
    allow_push_create: bool,
    #[serde(default = "push_create_visibility")]
    push_create_visibility: Visibility,
}

/// Not `Visibility::default()`, which is `Public`: nobody chose to publish
/// what a push creates.
fn push_create_visibility() -> Visibility {
    Visibility::Private
}

/// `max_repos_per_account`, as `--set` and the environment give it when there is
/// no file.
#[derive(Deserialize)]
struct MaxReposKey {
    #[serde(default)]
    max_repos_per_account: u32,
}

#[derive(Debug, Deserialize)]
struct RawConfig {
    #[serde(default)]
    buckets: BTreeMap<String, BucketConfig>,
    #[serde(default)]
    federation: Option<FederationSection>,
    #[serde(default)]
    tracker: Option<TrackerSection>,
    #[serde(default)]
    artifacts: Option<ArtifactsSection>,
    #[serde(default)]
    api: ApiSection,
    #[serde(default)]
    lfs: LfsSection,
    #[serde(default)]
    web: WebSection,
    #[serde(default)]
    ssh: SshSection,
    #[serde(default)]
    webhooks: crate::webhooks::DestinationPolicy,
    #[serde(default)]
    mirrors: MirrorsSection,
    #[serde(default)]
    maintenance: MaintenanceSection,
    /// Which bucket this instance serves when no `--bucket` is passed. Only
    /// meaningful with several sections configured, which is the normal
    /// shape once a bucket exists purely as a backup destination
    /// (`backup::dest::Dest::Bucket`) or a mirror target: those are never
    /// served, so leaving the choice to "there is only one" stopped being
    /// enough. Must name a configured bucket — a typo here would otherwise
    /// only surface at startup as "bucket not configured".
    #[serde(default)]
    pub default_bucket: Option<String>,
    /// Whether an ssh push to a repo name that doesn't exist yet creates it,
    /// for a pusher who may write in its namespace. Off by default: a
    /// typo'd name in the push URL should fail, not become a repo.
    #[serde(default)]
    allow_push_create: bool,
    /// The visibility of a repo created that way, which has no form to choose
    /// it in. Private by default.
    #[serde(default = "push_create_visibility")]
    push_create_visibility: Visibility,
    /// The most repos a user, or a top-level group with its subgroups, may
    /// have ([`crate::repo_quota`]). `0`, the default, is no limit.
    #[serde(default)]
    max_repos_per_account: u32,
    /// Whether `X-Forwarded-For`'s last hop may be taken as the client
    /// address for rate limiting: anonymous git, failed logins and API
    /// credentials, and the client named to federation for its public
    /// routes (`webui::federation_proxy`). Off by default, and it has
    /// to stay off unless a reverse proxy in front of this server always
    /// sets or appends that header: a client that can set it freely rotates
    /// its own rate-limit bucket at will, which is strictly worse than the
    /// socket address. On, behind such a proxy, it's the only way the limit
    /// distinguishes clients at all — every request otherwise arrives from
    /// the proxy's single address and shares one bucket.
    #[serde(default)]
    trust_forwarded_for: bool,
    /// Seconds a SIGTERM drain waits for running clones, pushes and their
    /// bookkeeping before cutting them; `--shutdown-grace` overrides it.
    /// Absent means [`crate::shutdown::Grace::DEFAULT`].
    #[serde(default)]
    shutdown_grace_secs: Option<u64>,
    /// Seconds between the first SIGTERM and the start of the drain, during
    /// which `/_readyz` answers 503 while both ports keep serving;
    /// `--shutdown-unready` overrides it. Absent means
    /// [`crate::shutdown::Unready::DEFAULT`].
    #[serde(default)]
    shutdown_unready_secs: Option<u64>,
    /// `[hooks]` — the pre-receive hook's operator log. Absent means the
    /// defaults of [`HooksSection`] (rotation on at 16 MiB).
    #[serde(default)]
    hooks: HooksSection,
}

/// `[hooks]` in `gitquarry.toml` — optional.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct HooksSection {
    /// Size at which `gitquarry-hook.log` rotates: the current file moves to
    /// `gitquarry-hook.log.1` (replacing any previous rotation) and a fresh
    /// log starts. Two generations at most; the oldest is deleted, so the
    /// log can never grow without bound. Defaults to 16.
    #[serde(default)]
    pub log_max_mib: Option<u32>,
}

impl HooksSection {
    /// MiB at which the hook log rotates, defaulting to 16.
    pub fn log_max_mib(&self) -> u32 {
        self.log_max_mib.unwrap_or(16)
    }
}

/// Mirror of `RawConfig` for writing instead of reading — kept separate so
/// the `Deserialize` (tolerant, e.g. `#[serde(default)]`) and `Serialize`
/// (exact, always emits `buckets`) shapes don't have to compromise for each
/// other, and so the reading path never accidentally gains a `Serialize`
/// bound it doesn't need.
#[derive(Serialize)]
struct RawConfigOut<'a> {
    buckets: BTreeMap<&'a str, BucketConfigOut<'a>>,
}

/// [`BucketConfig`] as written. [`Secret`] has no `Serialize`, so the one
/// place that writes a passphrase to disk does it here, escaped so a value
/// such as `env:x` reads back as itself rather than as a source.
#[derive(Serialize)]
struct BucketConfigOut<'a> {
    #[serde(flatten)]
    backend: &'a BackendConfig,
    passphrase: Cow<'a, str>,
    resilience: &'a ResilienceConfig,
}

#[derive(Debug)]
pub struct Config {
    buckets: BTreeMap<String, BucketConfig>,
    federation: Option<FederationSection>,
    tracker: Option<TrackerSection>,
    artifacts: Option<ArtifactsSection>,
    api: ApiSection,
    lfs: LfsSection,
    web: WebSection,
    ssh: SshSection,
    webhooks: crate::webhooks::DestinationPolicy,
    mirrors: MirrorsSection,
    maintenance: MaintenanceSection,
    default_bucket: Option<String>,
    push_create: Option<Visibility>,
    max_repos_per_account: Option<NonZeroU32>,
    trust_forwarded_for: bool,
    shutdown_grace: Option<crate::shutdown::Grace>,
    shutdown_unready: Option<crate::shutdown::Unready>,
    hooks: HooksSection,
    /// Where it was loaded from. Goes into error messages so you can fix it
    /// without guessing which candidate won.
    path: PathBuf,
}

impl Config {
    /// Reads and validates the config in `path`. A key nothing reads doesn't
    /// stop it but is logged as a warning, whichever file of the resolution
    /// order or override it comes from, and also when the load then fails.
    ///
    /// # Errors
    ///
    /// Those of [`ConfigFile::load`], and any value out of its rules.
    pub fn load_from(path: &Path) -> Result<Self> {
        let raw = CONFIG_FILE.load_prepared(path, READ_HINT, |table| {
            for key in renamed::rename(table, path)? {
                tracing::warn!(path = %path.display(), key = key.old, new = key.new, "deprecated config key: rename it");
            }
            warn_unknown_keys(path, &unknown::take(table));
            Ok(())
        })?;
        let config = Self::from_raw(raw, path)?;
        config.warn_exposed_module_links();
        Ok(config)
    }

    fn warn_exposed_module_links(&self) {
        // Only the tracker may be bound off loopback (`allow_non_loopback`);
        // `from_raw` has refused any other such bind.
        if let Some(tracker) = &self.tracker
            && tracker
                .internal_bind
                .parse::<std::net::SocketAddr>()
                .is_ok_and(|addr| !addr.ip().is_loopback())
        {
            tracing::warn!(
                section = "tracker",
                bind = %tracker.internal_bind,
                "internal_bind is not loopback: it speaks plain HTTP and requests carry the internal secret, \
                 so only expose it on a private network or behind TLS"
            );
        }
        let urls = [
            (
                "[federation] federation_url",
                self.federation.as_ref().map(|s| &s.federation_url),
            ),
            ("[tracker] tracker_url", self.tracker.as_ref().map(|s| &s.tracker_url)),
            (
                "[artifacts] artifacts_url",
                self.artifacts.as_ref().map(|s| &s.artifacts_url),
            ),
        ];
        for (key, url) in urls {
            if let Some(url) = url {
                gitquarry_wire::ipc::warn_cleartext_url(key, url);
            }
        }
    }

    /// [`Config::load_from`] without the warnings about a config or `file:`
    /// secret group or others can read (see
    /// [`gitquarry_config::load_toml_quiet`]), about a key nothing reads or
    /// one with a new name, or about a module URL or a non-loopback `internal_bind` that sends the
    /// internal secret in clear; refusals and validation are the same. Meant
    /// for the pre-receive hook, which would otherwise log them once per push.
    ///
    /// # Errors
    ///
    /// Those of [`Config::load_from`].
    pub fn load_from_quiet(path: &Path) -> Result<Self> {
        let raw = CONFIG_FILE.load_quiet(path, READ_HINT, |table| {
            renamed::rename(table, path)?;
            unknown::take(table);
            Ok(())
        })?;
        Self::from_raw(raw, path)
    }

    fn from_raw(mut raw: RawConfig, path: &Path) -> Result<Self> {
        if raw.buckets.is_empty() {
            bail!(
                "config {} has no buckets: add a [buckets.<name>] section",
                path.display()
            );
        }
        for (name, bucket) in &mut raw.buckets {
            bucket.resilience.local_dir = resolve_local_dir(name, &bucket.resilience.local_dir, path);
            resolve_cache_dir(name, &mut bucket.resilience.cache.backing);
            if bucket.passphrase.expose().trim().is_empty() {
                bail!(
                    "[buckets.{name}] in {} has no `passphrase` (mandatory: encrypts everything \
                     uploaded to this bucket)",
                    path.display()
                );
            }
        }
        // An empty secret would compare equal to an empty `X-Internal-Token`
        // header, letting any loopback caller through.
        if let Some(federation) = &raw.federation
            && is_blank(&federation.internal_token, federation.internal_token_previous.as_ref())
        {
            bail!(
                "[federation] in {} has an empty `internal_token` or `internal_token_previous` (mandatory: must match gitquarry-federation.toml's)",
                path.display()
            );
        }
        if let Some(tracker) = &raw.tracker
            && is_blank(&tracker.internal_token, tracker.internal_token_previous.as_ref())
        {
            bail!(
                "[tracker] in {} has an empty `internal_token` or `internal_token_previous` (mandatory: must match gitquarry-tracker.toml's)",
                path.display()
            );
        }
        if let Some(artifacts) = &raw.artifacts
            && is_blank(&artifacts.internal_token, artifacts.internal_token_previous.as_ref())
        {
            bail!(
                "[artifacts] in {} has an empty `internal_token` or `internal_token_previous` (mandatory: must match gitquarry-artifacts.toml's)",
                path.display()
            );
        }
        // The loopback API speaks plain HTTP with a bearer token and trusts the
        // `username` in some bodies, so it must not be reachable from the network.
        for (section, bind, allow) in [
            ("federation", raw.federation.as_ref().map(|s| &s.internal_bind), false),
            (
                "tracker",
                raw.tracker.as_ref().map(|s| &s.internal_bind),
                raw.tracker.as_ref().is_some_and(|s| s.allow_non_loopback),
            ),
            ("artifacts", raw.artifacts.as_ref().map(|s| &s.internal_bind), false),
        ] {
            if let Some(bind) = bind {
                require_loopback(section, bind, allow, path)?;
            }
        }
        if let Some(name) = &raw.default_bucket
            && !raw.buckets.contains_key(name)
        {
            bail!(
                "default_bucket = \"{name}\" in {} names no configured bucket (add [buckets.{name}] \
                 or fix the name)",
                path.display()
            );
        }
        raw.api.check(path)?;
        raw.lfs.check(path)?;
        raw.maintenance.check(path)?;
        let shutdown_grace = raw
            .shutdown_grace_secs
            .map(crate::shutdown::Grace::try_from)
            .transpose()
            .with_context(|| format!("shutdown_grace_secs in {}", path.display()))?;
        let shutdown_unready = raw
            .shutdown_unready_secs
            .map(crate::shutdown::Unready::try_from)
            .transpose()
            .with_context(|| format!("shutdown_unready_secs in {}", path.display()))?;
        Ok(Config {
            buckets: raw.buckets,
            federation: raw.federation,
            tracker: raw.tracker,
            artifacts: raw.artifacts,
            api: raw.api,
            lfs: raw.lfs,
            web: raw.web,
            ssh: raw.ssh,
            webhooks: raw.webhooks,
            mirrors: raw.mirrors,
            maintenance: raw.maintenance,
            default_bucket: raw.default_bucket,
            push_create: raw.allow_push_create.then_some(raw.push_create_visibility),
            max_repos_per_account: NonZeroU32::new(raw.max_repos_per_account),
            trust_forwarded_for: raw.trust_forwarded_for,
            shutdown_grace,
            shutdown_unready,
            hooks: raw.hooks,
            path: path.to_path_buf(),
        })
    }

    /// `None` unless `[federation]` is present in `gitquarry.toml` — see
    /// [`FederationSection`]'s own doc comment.
    pub fn federation(&self) -> Option<&FederationSection> {
        self.federation.as_ref()
    }

    /// `None` unless `[tracker]` is present in `gitquarry.toml` — see
    /// [`TrackerSection`]'s own doc comment.
    pub fn tracker(&self) -> Option<&TrackerSection> {
        self.tracker.as_ref()
    }

    /// `None` unless `[artifacts]` is present in `gitquarry.toml` — see
    /// [`ArtifactsSection`]'s own doc comment.
    pub fn artifacts(&self) -> Option<&ArtifactsSection> {
        self.artifacts.as_ref()
    }

    /// `[api]`, or its defaults when the section is absent.
    pub fn api(&self) -> &ApiSection {
        &self.api
    }

    /// `[lfs]`, or its defaults when the section is absent.
    pub fn lfs(&self) -> &LfsSection {
        &self.lfs
    }

    /// `[web]`, or its defaults when the section is absent.
    pub fn web(&self) -> &WebSection {
        &self.web
    }

    /// `[web]` as `--set` and the environment alone give it: what a server
    /// with no config file yet goes by, since the setup wizard that would
    /// write one is itself part of the web UI.
    ///
    /// # Errors
    ///
    /// An override that can't be applied, or a value `[web]` doesn't take.
    pub fn web_without_file() -> Result<WebSection> {
        match CONFIG_FILE.overrides()?.remove("web") {
            Some(section) => section.try_into().context("invalid [web] override"),
            None => Ok(WebSection::default()),
        }
    }

    /// `[ssh]`, or its defaults when the section is absent.
    pub fn ssh(&self) -> &SshSection {
        &self.ssh
    }

    /// `[ssh]` as `--set` and the environment alone give it, for the run whose
    /// setup wizard is still to write the config file.
    ///
    /// # Errors
    ///
    /// An override that can't be applied, or a value `[ssh]` doesn't take.
    pub fn ssh_without_file() -> Result<SshSection> {
        match CONFIG_FILE.overrides()?.remove("ssh") {
            Some(section) => section.try_into().context("invalid [ssh] override"),
            None => Ok(SshSection::default()),
        }
    }

    /// `[webhooks]`, or the default policy (https only, no private
    /// destination) when the section is absent.
    pub fn webhooks(&self) -> &crate::webhooks::DestinationPolicy {
        &self.webhooks
    }

    /// `[mirrors]`, or its defaults when the section is absent.
    pub fn mirrors(&self) -> &MirrorsSection {
        &self.mirrors
    }

    /// `[maintenance]`, or its defaults when the section is absent.
    pub fn maintenance(&self) -> &MaintenanceSection {
        &self.maintenance
    }

    /// The visibility of a repo created by pushing to a name that doesn't
    /// exist (`push_create_visibility`), or `None` where such a push is
    /// refused (`allow_push_create = false`).
    pub fn push_create(&self) -> Option<Visibility> {
        self.push_create
    }

    /// [`Config::push_create`] as `--set` and the environment alone give it,
    /// for the run whose setup wizard is still to write the config file.
    ///
    /// # Errors
    ///
    /// An override that can't be applied, or a value the keys don't take.
    pub fn push_create_without_file() -> Result<Option<Visibility>> {
        let keys: PushCreateKeys = CONFIG_FILE
            .overrides()?
            .try_into()
            .context("invalid allow_push_create or push_create_visibility override")?;
        Ok(keys.allow_push_create.then_some(keys.push_create_visibility))
    }

    /// The most repos an account may have, `None` for no limit
    /// ([`crate::repo_quota`]).
    pub fn max_repos_per_account(&self) -> Option<NonZeroU32> {
        self.max_repos_per_account
    }

    /// [`Config::max_repos_per_account`] as `--set` and the environment alone
    /// give it, for the run whose setup wizard is still to write the config file.
    ///
    /// # Errors
    ///
    /// An override that can't be applied, or a value the key doesn't take.
    pub fn max_repos_per_account_without_file() -> Result<Option<NonZeroU32>> {
        let key: MaxReposKey = CONFIG_FILE
            .overrides()?
            .try_into()
            .context("invalid max_repos_per_account override")?;
        Ok(NonZeroU32::new(key.max_repos_per_account))
    }

    /// See `RawConfig::trust_forwarded_for`'s doc comment.
    pub fn trust_forwarded_for(&self) -> bool {
        self.trust_forwarded_for
    }

    /// See `RawConfig::shutdown_grace_secs`'s doc comment.
    pub fn shutdown_grace(&self) -> Option<crate::shutdown::Grace> {
        self.shutdown_grace
    }

    /// See `RawConfig::shutdown_unready_secs`'s doc comment.
    pub fn shutdown_unready(&self) -> Option<crate::shutdown::Unready> {
        self.shutdown_unready
    }

    /// `[hooks]`, or its defaults when the section is absent.
    pub fn hooks(&self) -> &HooksSection {
        &self.hooks
    }

    /// Config path that would be used per the usual resolution order
    /// (`GITQUARRY_CONFIG` > `gitquarry.toml` in cwd > at the git root >
    /// `<config dir>/gitquarry/config.toml`, see [`ConfigFile::resolve_path`]). Useful
    /// for propagating it explicitly via `GITQUARRY_CONFIG` to subprocesses
    /// (e.g. git hooks) that run with a different cwd and wouldn't resolve it
    /// the same way.
    pub fn resolve_path() -> Result<PathBuf> {
        CONFIG_FILE.resolve_path()
    }

    /// Which bucket to work on when no `--bucket` was given: whatever
    /// `default_bucket` names, or the single configured bucket when there's
    /// only one and so no ambiguity. `None` with several buckets and no
    /// `default_bucket` — the caller turns that into the error telling the
    /// operator to pick.
    pub fn default_bucket_name(&self) -> Option<&str> {
        if let Some(name) = &self.default_bucket {
            return Some(name.as_str());
        }
        match self.buckets.len() {
            1 => self.buckets.keys().next().map(String::as_str),
            _ => None,
        }
    }

    pub fn bucket(&self, name: &str) -> Result<&BucketConfig> {
        self.buckets.get(name).with_context(|| {
            format!(
                "bucket '{name}' not configured. Add the [buckets.{name}] section in {}",
                self.path.display()
            )
        })
    }

    /// Writes a brand-new `gitquarry.toml` with a single `[buckets.<name>]`
    /// section — what the first-run setup wizard (`gitquarry-server`'s `setup`) calls once
    /// it already has a bucket config it verified works against S3. Refuses
    /// to touch `path` if anything is there already: this only ever creates
    /// a config from nothing, never edits or replaces an existing one (that
    /// stays a manual edit, or a future `/_settings`-style flow, not this).
    pub fn write_new(path: &Path, bucket_name: &str, bucket_cfg: &BucketConfig) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("creating directory {}", parent.display()))?;
        }
        let bucket = BucketConfigOut {
            backend: &bucket_cfg.backend,
            passphrase: gitquarry_config::literal_source(bucket_cfg.passphrase.expose()),
            resilience: &bucket_cfg.resilience,
        };
        let buckets = BTreeMap::from([(bucket_name, bucket)]);
        let text = toml::to_string_pretty(&RawConfigOut { buckets }).context("serializing gitquarry.toml")?;
        write_new_private_file(path, &text)
    }
}

/// Creates `path` with permissions readable only by the owner from the
/// start, since this file holds S3 credentials and the bucket passphrase.
/// `create_new` doubles as a TOCTOU guard: fails instead of overwriting if
/// something raced us and created `path` first.
fn write_new_private_file(path: &Path, contents: &str) -> Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    file.write_all(contents.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Where bucket `name`'s `resilience.local_dir` (s3db's write spool) really
/// lives. Left at s3db's relative `./local` default it would resolve against
/// each process's cwd — a git hook runs inside the mirror — and every bucket
/// in the file would share one directory, which s3db forbids (recovery
/// replays every orphaned spool file under it onto its own backend). So the
/// default becomes a per-bucket directory under the user's data dir, and any
/// other relative path is taken relative to `config_path`, not the cwd.
pub fn resolve_local_dir(name: &str, local_dir: &Path, config_path: &Path) -> PathBuf {
    let config_dir = config_path.parent().unwrap_or(Path::new(""));
    if *local_dir != ResilienceConfig::default().local_dir {
        return config_dir.join(local_dir);
    }
    dirs::data_local_dir()
        .map(|dir| dir.join("gitquarry"))
        .unwrap_or_else(|| config_dir.join("local"))
        .join(bucket_dir_name(name))
}

/// Puts a relative `resilience.cache.backing` dir under the user's cache dir
/// (`$XDG_CACHE_HOME/gitquarry/s3db-cache/<bucket>/`) instead of the cwd. Each
/// process keeps a cache of its own in there, up to the whole `max_bytes`, so
/// it is meant for one server process: the cache dir is what a deployment already
/// gives each instance (each blue/green colour has its own), the cwd is not
/// (a git hook runs inside the mirror), and the server refuses to start on
/// one another instance holds. An absolute dir is kept as written.
fn resolve_cache_dir(name: &str, backing: &mut s3db::CacheBacking) {
    let dir = match backing {
        s3db::CacheBacking::Memory => return,
        s3db::CacheBacking::Disk { dir, .. } | s3db::CacheBacking::Redb { dir, .. } => dir,
        _ => return,
    };
    if dir.is_relative() {
        *dir = dirs::cache_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("gitquarry")
            .join("s3db-cache")
            .join(bucket_dir_name(name))
            .join(&*dir);
    }
}

fn bucket_dir_name(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_alphanumeric() || c == '-' { c } else { '_' })
        .collect()
}

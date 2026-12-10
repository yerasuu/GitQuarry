//! Local `gitquarry.toml` loading. The first-run wizard that creates one
//! when it's missing now lives in `gitquarry-server` (as `setup`), not
//! here — it needs `gitquarry-webui`'s `esc`/`layout`/`non_empty` to render
//! its form, and this crate can't depend on that without a cycle (see
//! `docs/webui-crate-split-concept.md`).

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tracing::warn;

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
/// namespace, backend keys, not local filesystem).
const LOCAL_CONFIG_NAME: &str = "gitquarry.toml";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BucketConfig {
    #[serde(flatten)]
    pub backend: BackendConfig,
    /// Passphrase that encrypts everything this bucket uploads (packs,
    /// refs, settings, SSH keys — everything except object names). Required
    /// regardless of driver: the storage provider is an intermediary, it
    /// must never be able to read anything in the clear. Never stored on
    /// the backend; only the salt derived from it (see
    /// [`crate::crypto::bootstrap`]).
    pub passphrase: String,
    /// Concurrency caps, retry/backoff, circuit breaker, and the
    /// cross-request raw-bytes LRU (`resilience.cache.*`) that
    /// [`crate::storage::build_backend`] wraps this bucket's driver in.
    /// Missing entirely from `gitquarry.toml` (or any field within it) falls
    /// back to `s3db`'s own defaults — a 10k-entry/30s-TTL cache and
    /// 64/32/16 concurrent get/put/list.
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
    pub internal_token: String,
    /// `gitquarry-federation`'s own loopback address (its `listen`) —
    /// where core forwards the outbound proxy routes (`/_peers`,
    /// `/_profile/*/tokens`, `/_api/*`, ...) it registers on its public
    /// router. Same shared secret (`internal_token`) authenticates this
    /// direction too — federation's whole router requires it, not just its
    /// own `/_internal-out/*` subset (see `gitquarry-federation`'s
    /// `web` module doc comment for why).
    pub federation_url: String,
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
    /// Shared secret gating that server, manually kept identical to
    /// `gitquarry-tracker.toml`'s own `internal_token`.
    pub internal_token: String,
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
    pub internal_token: String,
    /// `gitquarry-artifacts`'s own loopback address (its `listen`), as a full
    /// `http://host:port` base URL.
    pub artifacts_url: String,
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
}

impl Default for ApiSection {
    fn default() -> Self {
        ApiSection {
            requests_per_minute: 120,
            failed_auth_per_minute: 30,
            max_page_size: crate::api::cursor::MAX_LIMIT,
            max_response_bytes: 1024 * 1024,
        }
    }
}

impl ApiSection {
    fn check(&self, path: &Path) -> Result<()> {
        use crate::api::limits;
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
    /// Which bucket this instance serves when no `--bucket` is passed. Only
    /// meaningful with several sections configured, which is the normal
    /// shape once a bucket exists purely as a backup destination
    /// (`backup::dest::Dest::Bucket`) or a mirror target: those are never
    /// served, so leaving the choice to "there is only one" stopped being
    /// enough. Must name a configured bucket — a typo here would otherwise
    /// only surface at startup as "bucket not configured".
    #[serde(default)]
    pub default_bucket: Option<String>,
    /// Whether `git push` to a repo name that doesn't exist yet creates it
    /// (same as `webui::repo_new`, just reached via `git push` instead of
    /// `/_new`). Defaults to off: a typo'd repo name in the push URL should
    /// fail loudly, not silently create a new empty repo.
    #[serde(default)]
    allow_push_create: bool,
    /// Whether `X-Forwarded-For`'s last hop may be taken as the client
    /// address for anonymous git rate limiting. Off by default, and it has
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
}

/// Mirror of `RawConfig` for writing instead of reading — kept separate so
/// the `Deserialize` (tolerant, e.g. `#[serde(default)]`) and `Serialize`
/// (exact, always emits `buckets`) shapes don't have to compromise for each
/// other, and so the reading path never accidentally gains a `Serialize`
/// bound it doesn't need.
#[derive(Serialize)]
struct RawConfigOut<'a> {
    buckets: BTreeMap<&'a str, &'a BucketConfig>,
}

#[derive(Debug)]
pub struct Config {
    buckets: BTreeMap<String, BucketConfig>,
    federation: Option<FederationSection>,
    tracker: Option<TrackerSection>,
    artifacts: Option<ArtifactsSection>,
    api: ApiSection,
    default_bucket: Option<String>,
    allow_push_create: bool,
    trust_forwarded_for: bool,
    shutdown_grace: Option<crate::shutdown::Grace>,
    shutdown_unready: Option<crate::shutdown::Unready>,
    /// Where it was loaded from. Goes into error messages so you can fix it
    /// without guessing which candidate won.
    path: PathBuf,
}

impl Config {
    pub fn load_from(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| {
            format!(
                "couldn't read config {} (create the file with [buckets.<name>] sections)",
                path.display()
            )
        })?;
        let mut raw: RawConfig =
            toml::from_str(&text).with_context(|| format!("invalid config in {}", path.display()))?;
        if raw.buckets.is_empty() {
            bail!(
                "config {} has no buckets: add a [buckets.<name>] section",
                path.display()
            );
        }
        for (name, bucket) in &mut raw.buckets {
            bucket.resilience.local_dir = resolve_local_dir(name, &bucket.resilience.local_dir, path);
            resolve_cache_dir(name, &mut bucket.resilience.cache.backing);
            if bucket.passphrase.trim().is_empty() {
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
            && federation.internal_token.trim().is_empty()
        {
            bail!(
                "[federation] in {} has an empty `internal_token` (mandatory: must match gitquarry-federation.toml's)",
                path.display()
            );
        }
        if let Some(tracker) = &raw.tracker
            && tracker.internal_token.trim().is_empty()
        {
            bail!(
                "[tracker] in {} has an empty `internal_token` (mandatory: must match gitquarry-tracker.toml's)",
                path.display()
            );
        }
        if let Some(artifacts) = &raw.artifacts
            && artifacts.internal_token.trim().is_empty()
        {
            bail!(
                "[artifacts] in {} has an empty `internal_token` (mandatory: must match gitquarry-artifacts.toml's)",
                path.display()
            );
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
            default_bucket: raw.default_bucket,
            allow_push_create: raw.allow_push_create,
            trust_forwarded_for: raw.trust_forwarded_for,
            shutdown_grace,
            shutdown_unready,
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

    /// See `RawConfig::allow_push_create`'s doc comment.
    pub fn allow_push_create(&self) -> bool {
        self.allow_push_create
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

    /// Config path that would be used per the usual resolution order. Useful
    /// for propagating it explicitly via `GITQUARRY_CONFIG` to subprocesses
    /// (e.g. git hooks) that run with a different cwd and wouldn't resolve it
    /// the same way.
    pub fn resolve_path() -> Result<PathBuf> {
        resolve_path()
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
        let mut buckets = BTreeMap::new();
        buckets.insert(bucket_name, bucket_cfg);
        let text = toml::to_string_pretty(&RawConfigOut { buckets }).context("serializing gitquarry.toml")?;
        write_new_private_file(path, &text)
    }
}

/// Creates `path` with permissions readable only by the owner from the
/// start (unlike `warn_if_world_readable`, which just warns after the fact
/// for a config an operator wrote by hand) — this file holds S3 credentials
/// and the bucket passphrase. `create_new` doubles as a TOCTOU guard: fails
/// instead of overwriting if something raced us and created `path` first.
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
/// (`$XDG_CACHE_HOME/gitquarry/s3db-cache/<bucket>/`) instead of the cwd. s3db
/// wipes that directory whenever a backend is built over it, so it must
/// belong to one server process: the cache dir is what a deployment already
/// gives each instance (each blue/green colour has its own), the cwd is not
/// (a git hook runs inside the mirror), and the server refuses to start on
/// one another instance holds. An absolute dir is kept as written.
fn resolve_cache_dir(name: &str, backing: &mut s3db::CacheBacking) {
    let dir = match backing {
        s3db::CacheBacking::Memory => return,
        s3db::CacheBacking::Disk { dir } | s3db::CacheBacking::Redb { dir } => dir,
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

/// The config stores credentials in plain text. If anyone on the system can
/// read it, we warn: we don't abort because it might be intentional (a
/// single-user container), but total silence would be worse.
///
/// Only called by server startup, not `load_from`: the remote helper and the
/// hook run one process per git command and would repeat the warning on
/// every push.
pub fn warn_if_world_readable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(path) {
            let mode = meta.permissions().mode();
            if mode & 0o077 != 0 {
                warn!(
                    path = %path.display(),
                    mode = %format_args!("{:o}", mode & 0o777),
                    "config file holds credentials but is not private; consider `chmod 600`"
                );
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Resolution order: explicit env var > `gitquarry.toml` in cwd >
/// `gitquarry.toml` at the git repo root (`git rev-parse --show-toplevel`)
/// > user global config (`~/.config/gitquarry/config.toml`).
fn resolve_path() -> Result<PathBuf> {
    // Always absolute: whoever resolves it (e.g. the server) usually passes
    // it to subprocesses (git hooks) that run with a different cwd than the
    // current one.
    if let Some(from_env) = std::env::var_os("GITQUARRY_CONFIG") {
        return Ok(absolutize(PathBuf::from(from_env)));
    }
    if let Some(local) = find_local_config() {
        return Ok(local);
    }
    let base = dirs::config_dir().context("couldn't find the system config directory")?;
    Ok(base.join("gitquarry").join("config.toml"))
}

fn absolutize(path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        return path;
    }
    match std::env::current_dir() {
        Ok(cwd) => cwd.join(path),
        // Left relative since an unreadable cwd leaves nothing to anchor it
        // to; whatever opens the path next reports the real failure.
        Err(_) => path,
    }
}

fn find_local_config() -> Option<PathBuf> {
    let cwd_candidate = PathBuf::from(LOCAL_CONFIG_NAME);
    if cwd_candidate.is_file() {
        return Some(absolutize(cwd_candidate));
    }

    let out = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let root = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if root.is_empty() {
        return None;
    }
    let candidate = PathBuf::from(root).join(LOCAL_CONFIG_NAME);
    candidate.is_file().then_some(candidate)
}

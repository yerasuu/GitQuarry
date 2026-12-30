//! What the operator commands share: the instance they work on, and who one
//! says it acted as, for the audit trail.
//!
//! CLI commands run outside the server, so unlike a web or token request
//! there is no authenticated principal to name. The convention: an explicit
//! `GITQUARRY_ACTOR` (the same variable the pre-receive hook passes down —
//! a deploy wrapper or script can set it to the user driving it), else
//! `operator`, the generic name for someone at the shell.

use anyhow::{Context, Result, bail};
use gitquarry_core::api::limits::ApiLimits;
use gitquarry_core::app::{AppContext, ResolvedRepo, TrackerLink};
use gitquarry_core::{config, storage};
use std::sync::Arc;

/// As many characters as core allows bytes in a username, so any account's name
/// fits whole.
const MAX_ACTOR_CHARS: usize = 128;

/// The audit-trail actor for an operator command: `GITQUARRY_ACTOR` if set,
/// else `"operator"`. Whatever a script put in the variable comes out as one
/// short line: control characters become `?` and the rest is cut. Not refused,
/// since the command may have done its work by now and would lose the entry.
pub fn actor() -> String {
    let name = std::env::var("GITQUARRY_ACTOR").unwrap_or_default();
    let name = name.trim();
    if name.is_empty() {
        return "operator".to_string();
    }
    name.chars()
        .take(MAX_ACTOR_CHARS)
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// An instance over the configured bucket with every optional module off, for
/// a command that goes through the domain layer: nothing here serves, and no
/// mirror syncs behind the command.
///
/// # Errors
///
/// No readable config, no such bucket, or one that can't be opened with its
/// passphrase; a bucket never initialised is refused, not initialised.
pub async fn instance(bucket: Option<String>) -> Result<AppContext> {
    let config_path = config::Config::resolve_path()?;
    let conf =
        config::Config::load_from(&config_path).with_context(|| format!("couldn't read {}", config_path.display()))?;
    let bucket = match bucket {
        Some(b) => b,
        None => conf
            .default_bucket_name()
            .map(str::to_string)
            .context("--bucket NAME required (config has more than one bucket and no default_bucket)")?,
    };
    let bucket_cfg = conf.bucket(&bucket)?.clone();
    let backend = storage::build_backend(&bucket_cfg)?.backend;
    let cipher =
        gitquarry_core::crypto::bootstrap::open_cipher(backend.as_ref(), bucket_cfg.passphrase.expose()).await?;
    gitquarry_core::migrations::ensure_readable(backend.as_ref(), &cipher).await?;
    Ok(AppContext {
        bucket,
        ssh_bind: String::new(),
        mirrors_root: std::env::temp_dir().join("gitquarry-operator-command"),
        config_path,
        exe_path: std::env::current_exe().context("locating the gitquarry binary")?,
        backend,
        locks: Default::default(),
        names_in_creation: Default::default(),
        copy_slots: Default::default(),
        incoming_bytes: Default::default(),
        cipher: Arc::new(cipher),
        mirror_max_age: std::time::Duration::from_secs(60),
        mirror_max_size_bytes: 0,
        mirror_large_repo_threshold_bytes: u64::MAX,
        oidc: None,
        search_rate_limiter: Default::default(),
        tracker_write_rate_limiter: Default::default(),
        remote_merges_rate_limiter: Default::default(),
        login_attempts: Default::default(),
        gq_logins: Default::default(),
        username_lookups: Default::default(),
        git_rate_limiter: Default::default(),
        suggest_rate_limiter: Default::default(),
        api_limits: ApiLimits::new(conf.api()),
        lfs_limits: Default::default(),
        federation: None,
        tracker: None,
        artifacts: None,
        web_enabled: false,
        ssh_hybrid_host_key: false,
        push_create: None,
        max_repos_per_account: None,
        trust_forwarded_for: false,
        webhooks: Default::default(),
        mirror_asset_trust: Default::default(),
        mirror_pack_memory: conf.mirrors().pack_max_memory(),
        events: Default::default(),
        mirror_sync: None,
        visible_repo_uids_cache: Default::default(),
        home_page_cache: Default::default(),
        shutdown: Default::default(),
        readiness: Default::default(),
    })
}

/// The config `ctx` was opened from, for the parts [`instance`] leaves out.
///
/// # Errors
///
/// It can't be read any more.
pub fn config(ctx: &AppContext) -> Result<config::Config> {
    config::Config::load_from(&ctx.config_path).with_context(|| format!("couldn't read {}", ctx.config_path.display()))
}

/// The way to the running `gitquarry-tracker`, `None` without `[tracker]`.
///
/// # Errors
///
/// As [`config()`], or the HTTP client can't be built.
pub fn tracker(ctx: &AppContext) -> Result<Option<TrackerLink>> {
    config(ctx)?.tracker().map(TrackerLink::new).transpose()
}

/// The repo called `name`, which must be a sanitized path.
///
/// # Errors
///
/// None is, or it is deleted and may be purged at any time.
pub async fn live_repo(ctx: &AppContext, name: &str) -> Result<ResolvedRepo> {
    let resolved = ctx
        .resolve_repo(name)
        .await?
        .with_context(|| format!("there is no repo '{name}'"))?;
    let (config, _etag) = resolved.remote.get_repo_config().await?;
    if config.deleted_at.is_some() {
        bail!("'{name}' is deleted: bring it back first with 'gitquarry repos restore'");
    }
    Ok(resolved)
}

//! Bootstraps and runs the unified server (`gitquarry [--bucket ...] ...`):
//! CLI flags, config/bucket resolution (falling back to the setup wizard on
//! first run), `AppContext` assembly, and ssh:// + web running together
//! until shutdown. Split out of `main` so the entry-point dispatcher there
//! stays just that — routing argv to the right entry point — instead of
//! also carrying ~150 lines of startup wiring.

use crate::instance_lock::InstanceLock;
use crate::local_dirs::require_writable;
use crate::setup;
use crate::shutdown::{ExitOnSignal, exit_before_serving};
use anyhow::{Context, Result, bail};
use gitquarry_auth_crypto::oidc;
use gitquarry_core::app::{AppContext, Locks};
use gitquarry_core::auth::access;
use gitquarry_core::backup;
use gitquarry_core::events::RepoEvent;
use gitquarry_core::git::ssh;
use gitquarry_core::migrations::{
    CONTRACT_COMMAND, STREAM_READER_FLOOR, Step, awaiting_contract, raise_reader_floor, run_pending,
};
use gitquarry_core::mirror::{deleted_repo_sweep, gc};
use gitquarry_core::shutdown::{Grace, Unready};
use gitquarry_core::{config, storage};
use gitquarry_webui::webui;
use gitquarry_webui::webui::startup_link::{LinkOutput, PRINT_VAR};
use gitquarry_wire::shutdown::Signals;
use gitquarry_wire::without_contents;
use s3db::ErrorKind;
use s3db::backend::is_permanent;
use std::path::PathBuf;
use std::sync::Arc;
use tracing::{error, info, warn};

const DEFAULT_WEB_BIND: &str = "0.0.0.0:8080";
const DEFAULT_SSH_BIND: &str = "0.0.0.0:2222";
/// A local mirror not queried in this long gets evicted by
/// `gitquarry_core::mirror::gc`.
const DEFAULT_MIRRORS_MAX_AGE: &str = "3d";
/// Soft cap on the mirrors dir's total size; see `gitquarry_core::mirror::gc`.
const DEFAULT_MIRRORS_MAX_SIZE: &str = "5G";
/// A mirror at or above this size is exempt from age-based eviction; see
/// `gitquarry_core::mirror::gc`.
const DEFAULT_MIRRORS_LARGE_REPO_THRESHOLD: &str = "1G";

const USAGE: &str = "\
usage:
  gitquarry [--config PATH] [--set KEY=VALUE]... [--bucket NAME] [--web-bind 0.0.0.0:8080] [--ssh-bind 0.0.0.0:2222]
              [--mirrors-dir PATH] [--mirrors-max-age 3d] [--mirrors-max-size 5G]
              [--mirrors-large-repo-threshold 1G] [--shutdown-grace 120]
              [--shutdown-unready 5]

Starts, in the same process, the ssh:// server (push/clone/fetch with
pubkey auth and per-repo permissions), git smart-HTTP over the same web
port (push/clone/fetch with basic auth and per-repo permissions), and the
web UI -- the only two publicly supported transports are ssh:// and http.
`[web] enabled = false` turns the UI off and keeps git, the APIs, packages,
federation, health and metrics on that port. --bucket is optional when the config has only one bucket or
names a `default_bucket`.

Every flag above also reads a variable, used when the flag is absent:
GITQUARRY_BUCKET, GITQUARRY_WEB_BIND, GITQUARRY_SSH_BIND,
GITQUARRY_MIRRORS_DIR, GITQUARRY_MIRRORS_MAX_AGE, GITQUARRY_MIRRORS_MAX_SIZE,
GITQUARRY_MIRRORS_LARGE_REPO_THRESHOLD, GITQUARRY_SHUTDOWN_GRACE and
GITQUARRY_SHUTDOWN_UNREADY. Any key of gitquarry.toml can be overridden with
`--set section.key=value` or GITQUARRY__SECTION__KEY=value (the flag wins);
the modules do the same with GITQUARRY_TRACKER__, GITQUARRY_ARTIFACTS__ and
GITQUARRY_FEDERATION__.

Until the first admin exists, the log names a file, readable only by the
user the server runs as, that holds the one-time link to the setup page.
GITQUARRY_PRINT_SETUP_TOKEN=1 writes the link itself to the log instead, for
a container whose files are out of reach: whoever reads that log can then
take over the instance until the admin exists.

Local mirrors (`--mirrors-dir`) are a cache: a periodic sweep deletes the
ones not queried within `--mirrors-max-age` (default 3d) and, if the
directory is still above `--mirrors-max-size` (default 5G), the
least-used ones until back under the limit. They get recreated from S3
on the next query. A mirror at or above `--mirrors-large-repo-threshold`
(default 1G) is exempt from the age check -- it still counts toward
`--mirrors-max-size`, so it's reclaimed once that's actually needed.

One running server per mirrors dir: a second one started on the same
directory refuses to start while the first holds the lock on
`<mirrors-dir>/.instance.lock`, so two instances on one host (blue and
green) each need their own `--mirrors-dir`.

On SIGTERM or SIGINT /_readyz answers 503 at once while both ports keep
serving for `--shutdown-unready` seconds (default 5, 0 to 300;
`shutdown_unready_secs` in gitquarry.toml), so a load balancer takes the
instance out first. Then both ports stop accepting, clones, pushes and
their bookkeeping already running get `--shutdown-grace` seconds (default
120, 1 to 3600; `shutdown_grace_secs` in gitquarry.toml) to finish, and
whatever is left is then cut, ssh clients with a \"server restarting,
retry the operation\" message. A second signal exits at once.

'gitquarry healthcheck [--url URL] [--timeout SECS]' GETs /_readyz and
exits 0 when it answers 200, 1 otherwise -- for a container HEALTHCHECK.

Every command below that reads gitquarry.toml also takes `--config PATH`.

'gitquarry config check [--config PATH]' validates the config, its secret
sources and each bucket's passphrase without starting or writing anything
-- see that command with --help.

'gitquarry init', 'gitquarry admin create NAME' and 'gitquarry token
create|list|revoke' set up a bucket, its first admin and access tokens
without the web UI, and 'gitquarry federation peer|sister|token' does what
/_peers and /_account/tokens do -- see each command with --help.

'gitquarry fsck [--bucket NAME] [--apply]' looks for objects that gitquarry
doesn't write inside a repo's prefix -- see that command with --help.

'gitquarry repack <repo> [--bucket NAME] [--apply]' consolidates a repo's
accumulated packs into one -- see that command with --help.

'gitquarry backup [--bucket NAME] [--dest DEST]' runs one backup now, the
same one /_settings/backup schedules -- see that command with --help.

'gitquarry restore <snapshot-id> [--apply]' writes a snapshot back over the
live data, and 'gitquarry restore --repo <uid> [--apply]' brings back one
repo from the backup -- see that command with --help.

'gitquarry mirror deletions --repo OWNER/NAME' lists what external mirrors
queued or deleted, and 'gitquarry mirror restore --repo OWNER/NAME --mirror
ID --ref REF --side local|remote [--apply]' recreates a ref one deleted --
see 'gitquarry mirror --help'.

'gitquarry publish-gc [--grace-days N] [--apply]' deletes publish-mirror
epochs abandoned longer than the grace period, 'gitquarry
publish-inverse-backfill [--apply]' rebuilds the inverse index of epochs
published before it existed, and 'gitquarry publish-inbound-dry-run --repo
OWNER/NAME --mirror ID --pr N --base BRANCH' says whether a public pull
request translates into private commits -- see each command with --help.";

#[derive(Debug, Default)]
struct Args {
    web_bind: Option<String>,
    ssh_bind: Option<String>,
    mirrors_dir: Option<PathBuf>,
    mirrors_max_age: Option<String>,
    mirrors_max_size: Option<String>,
    mirrors_large_repo_threshold: Option<String>,
    shutdown_grace: Option<Grace>,
    shutdown_unready: Option<Unready>,
    bucket: Option<String>,
    /// Only [`PRINT_VAR`] sets it.
    print_startup_link: bool,
}

impl Args {
    /// Each flag also has a `GITQUARRY_<FLAG>` variable (`GITQUARRY_WEB_BIND`,
    /// `GITQUARRY_SHUTDOWN_GRACE`, ...), used when the flag is absent.
    fn fill_from_env(&mut self) -> Result<()> {
        fn var(name: &str) -> Option<String> {
            std::env::var(name).ok().filter(|v| !v.is_empty())
        }
        fn parsed<T: std::str::FromStr>(name: &str) -> Result<Option<T>> {
            var(name)
                .map(|v| v.parse().map_err(|_| anyhow::anyhow!("invalid {name}")))
                .transpose()
        }
        self.web_bind = self.web_bind.take().or_else(|| var("GITQUARRY_WEB_BIND"));
        self.ssh_bind = self.ssh_bind.take().or_else(|| var("GITQUARRY_SSH_BIND"));
        self.mirrors_dir = self
            .mirrors_dir
            .take()
            .or_else(|| var("GITQUARRY_MIRRORS_DIR").map(PathBuf::from));
        self.mirrors_max_age = self.mirrors_max_age.take().or_else(|| var("GITQUARRY_MIRRORS_MAX_AGE"));
        self.mirrors_max_size = self
            .mirrors_max_size
            .take()
            .or_else(|| var("GITQUARRY_MIRRORS_MAX_SIZE"));
        self.mirrors_large_repo_threshold = self
            .mirrors_large_repo_threshold
            .take()
            .or_else(|| var("GITQUARRY_MIRRORS_LARGE_REPO_THRESHOLD"));
        self.bucket = self.bucket.take().or_else(|| var("GITQUARRY_BUCKET"));
        if self.shutdown_grace.is_none() {
            self.shutdown_grace = parsed("GITQUARRY_SHUTDOWN_GRACE")?;
        }
        if self.shutdown_unready.is_none() {
            self.shutdown_unready = parsed("GITQUARRY_SHUTDOWN_UNREADY")?;
        }
        self.print_startup_link = match var(PRINT_VAR).as_deref() {
            None | Some("0" | "false") => false,
            Some("1" | "true") => true,
            Some(_) => bail!("invalid {PRINT_VAR}: use 1 or 0"),
        };
        Ok(())
    }
}

fn parse_args(rest: &[String]) -> Result<Option<Args>> {
    let mut args = Args::default();
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        let mut value =
            |flag: &str| -> Result<String> { it.next().cloned().with_context(|| format!("{flag} needs a value")) };
        match arg.as_str() {
            "--web-bind" => args.web_bind = Some(value("--web-bind")?),
            "--ssh-bind" => args.ssh_bind = Some(value("--ssh-bind")?),
            "--mirrors-dir" => args.mirrors_dir = Some(PathBuf::from(value("--mirrors-dir")?)),
            "--mirrors-max-age" => args.mirrors_max_age = Some(value("--mirrors-max-age")?),
            "--mirrors-max-size" => args.mirrors_max_size = Some(value("--mirrors-max-size")?),
            "--mirrors-large-repo-threshold" => {
                args.mirrors_large_repo_threshold = Some(value("--mirrors-large-repo-threshold")?)
            }
            "--shutdown-grace" => {
                args.shutdown_grace = Some(value("--shutdown-grace")?.parse().context("invalid --shutdown-grace")?)
            }
            "--shutdown-unready" => {
                args.shutdown_unready = Some(
                    value("--shutdown-unready")?
                        .parse()
                        .context("invalid --shutdown-unready")?,
                )
            }
            "--bucket" => args.bucket = Some(value("--bucket")?),
            "--help" | "-h" => {
                println!("{USAGE}"); // stdout, not tracing, because --help output is the CLI's answer
                return Ok(None);
            }
            "--version" | "-V" => {
                println!("gitquarry {}", env!("CARGO_PKG_VERSION")); // stdout because --version is the CLI's answer
                return Ok(None);
            }
            other => bail!("unexpected argument: {other}\n\n{USAGE}"),
        }
    }
    Ok(Some(args))
}

/// Starts the ssh:// server and the web UI (browsing + git smart-HTTP)
/// together, in the same process: a single command manages everything it
/// needs, no invoking two separate binaries/subcommands by hand.
pub async fn run(rest: &[String]) -> Result<()> {
    let shared = gitquarry_config::parse_args(rest, "gitquarry", env!("CARGO_PKG_VERSION"), USAGE)?;
    if let Some(text) = shared.print {
        println!("{text}"); // stdout, because --help and --version are the CLI's answer
        return Ok(());
    }
    gitquarry_config::set_cli("GITQUARRY_CONFIG", shared.config, shared.sets)?;
    let Some(mut args) = parse_args(&shared.rest)? else {
        return Ok(());
    };
    args.fill_from_env()?;
    let exit_on_signal = ExitOnSignal::watch(Signals::register()?);

    let config_path = config::Config::resolve_path()?;
    let _cache_lock;
    // No `gitquarry.toml` anywhere in the resolution order at all (as
    // opposed to one that exists but is broken/misconfigured, which still
    // hard-fails below exactly as before): first run, hand off to the setup
    // wizard instead of erroring out. It serves one form at `/_setup` on `--web-bind`,
    // verifies everything against S3 for real, writes the config, and
    // returns exactly what the branch below would've loaded from it — same
    // process, no restart needed to pick up what it just wrote.
    let (
        bucket,
        bucket_cfg,
        backend,
        spool,
        cipher,
        federation_cfg,
        tracker_cfg,
        artifacts_cfg,
        web_enabled,
        ssh_hybrid_host_key,
        push_create,
        max_repos_per_account,
        trust_forwarded_for,
        webhooks_cfg,
        mirrors_cfg,
        maintenance_cfg,
        api_cfg,
        lfs_cfg,
        config_shutdown,
        exit_on_signal,
    ) = if config_path.is_file() {
        let conf = config::Config::load_from(&config_path)?;
        let config_shutdown = (conf.shutdown_grace(), conf.shutdown_unready());
        let federation_cfg = conf.federation().cloned();
        let tracker_cfg = conf.tracker().cloned();
        let artifacts_cfg = conf.artifacts().cloned();
        let web_enabled = conf.web().enabled;
        let ssh_hybrid_host_key = conf.ssh().hybrid_host_key;
        let push_create = conf.push_create();
        let max_repos_per_account = conf.max_repos_per_account();
        let trust_forwarded_for = conf.trust_forwarded_for();
        let webhooks_cfg = conf.webhooks().clone();
        let mirrors_cfg = conf.mirrors().clone();
        let maintenance_cfg = conf.maintenance().clone();
        let api_cfg = conf.api().clone();
        let lfs_cfg = conf.lfs().clone();
        // Without --bucket: whatever `default_bucket` names, or the single
        // configured bucket. Buckets that exist only as a backup destination
        // or a mirror target are never served, so a config with several is
        // ordinary and the default has to be written down.
        let bucket = match args.bucket {
            Some(b) => b,
            None => conf
                .default_bucket_name()
                .map(str::to_string)
                .context("--bucket NAME required (config has more than one bucket and no default_bucket)")?,
        };
        // Validates early, with a good error message, before binding ports.
        let bucket_cfg = conf.bucket(&bucket)?.clone();
        // Before the backend, which starts a cache in there.
        _cache_lock = match &bucket_cfg.resilience.cache.backing {
            s3db::CacheBacking::Memory => None,
            s3db::CacheBacking::Disk { dir, .. } | s3db::CacheBacking::Redb { dir, .. } => {
                Some(InstanceLock::cache(dir)?)
            }
            other => bail!("cache backing {other:?} isn't supported"),
        };
        let storage::BucketBackend { backend, spool } = storage::build_server_backend(&bucket_cfg)?;
        // `local_dir/spool` is the root s3db's `build_resilient_backend` gives
        // the spool. Checked before the cipher bootstrap, whose first write
        // to a new bucket already goes through it.
        if spool.is_some() {
            require_writable(&bucket_cfg.resilience.local_dir.join("spool"), "spool")?;
        }
        // Before the cipher bootstrap: only `gitquarry init` creates the key
        // when no wizard will follow.
        if !web_enabled
            && backend
                .get(s3db::bootstrap::ENCRYPTION_META_KEY)
                .await
                .context("couldn't reach the storage backend to read the bucket's encryption config")?
                .1
                .is_none()
        {
            return Err(needs_setup_commands(
                &format!("bucket '{bucket}' is not initialised"),
                INIT_THEN_ADMIN,
            ));
        }
        // Derives (or creates, if the bucket is new) this bucket's cipher.
        // Fails hard if the passphrase doesn't match: starting with the
        // wrong key would leave every operation failing to decrypt, better
        // to cut it off here with a clear message than after binding any
        // port.
        let cipher =
            gitquarry_core::crypto::bootstrap::get_or_create_cipher(backend.as_ref(), bucket_cfg.passphrase.expose())
                .await
                .map_err(|e| {
                    let what = encryption_config_failure(&e);
                    e.context(what)
                })?;
        // Config exists and connects fine, but the bucket itself has never
        // had an admin user created (infra-as-code wrote `gitquarry.toml`
        // ahead of the first real deploy, or it points at a brand-new
        // bucket) — same first-run wizard as a missing config, just
        // pre-filled with what's already known instead of starting blank.
        if access::list_usernames(backend.as_ref()).await?.is_empty() {
            if !web_enabled {
                return Err(needs_setup_commands(
                    &format!("bucket '{bucket}' has no user yet"),
                    "run `gitquarry admin create NAME`",
                ));
            }
            // The wizard builds a server backend of its own, and two at once
            // would each fill an on-disk cache dir up to `max_bytes`.
            drop(backend);
            drop(spool);
            let web_bind = args.web_bind.clone().unwrap_or_else(|| DEFAULT_WEB_BIND.to_string());
            let mut signals = exit_on_signal.release().await?;
            let prefill = setup::Prefill {
                name: bucket,
                bucket_cfg,
            };
            let Some(outcome) = setup::run(
                &config_path,
                &web_bind,
                Some(prefill),
                gitquarry_auth_crypto::random_token(),
                link_output(args.print_startup_link, setup_link_path(&web_bind)),
                &mut signals,
                args.shutdown_grace.or(config_shutdown.0).unwrap_or(Grace::DEFAULT),
            )
            .await?
            else {
                exit_before_serving()
            };
            (
                outcome.bucket,
                outcome.bucket_cfg,
                outcome.backend,
                outcome.spool,
                outcome.cipher,
                federation_cfg,
                tracker_cfg,
                artifacts_cfg,
                web_enabled,
                ssh_hybrid_host_key,
                push_create,
                max_repos_per_account,
                trust_forwarded_for,
                webhooks_cfg,
                mirrors_cfg,
                maintenance_cfg,
                api_cfg,
                lfs_cfg,
                config_shutdown,
                ExitOnSignal::watch(signals),
            )
        } else {
            (
                bucket,
                bucket_cfg,
                backend,
                spool,
                cipher,
                federation_cfg,
                tracker_cfg,
                artifacts_cfg,
                web_enabled,
                ssh_hybrid_host_key,
                push_create,
                max_repos_per_account,
                trust_forwarded_for,
                webhooks_cfg,
                mirrors_cfg,
                maintenance_cfg,
                api_cfg,
                lfs_cfg,
                config_shutdown,
                exit_on_signal,
            )
        }
    } else {
        // First run, no `gitquarry.toml` at all yet — `[federation]`/`[tracker]`/`[artifacts]` can't
        // exist either, and the setup wizard writes a bucket-only config, so
        // `trust_forwarded_for` is off too until an operator opts in by hand,
        // and `[api]`, `[lfs]`, `[webhooks]`, `[maintenance]` and the shutdown
        // grace keep their defaults.
        if !config::Config::web_without_file()?.enabled {
            return Err(needs_setup_commands(
                &format!("there is no config at {}", config_path.display()),
                &format!("create it with a [buckets.<name>] section, then {INIT_THEN_ADMIN}"),
            ));
        }
        // Read before the wizard, so that a bad override stops the start.
        let push_create = config::Config::push_create_without_file()?;
        let max_repos_per_account = config::Config::max_repos_per_account_without_file()?;
        let ssh_hybrid_host_key = config::Config::ssh_without_file()?.hybrid_host_key;
        let web_bind = args.web_bind.clone().unwrap_or_else(|| DEFAULT_WEB_BIND.to_string());
        let mut signals = exit_on_signal.release().await?;
        let Some(outcome) = setup::run(
            &config_path,
            &web_bind,
            None,
            gitquarry_auth_crypto::random_token(),
            link_output(args.print_startup_link, setup_link_path(&web_bind)),
            &mut signals,
            args.shutdown_grace.unwrap_or(Grace::DEFAULT),
        )
        .await?
        else {
            exit_before_serving()
        };
        (
            outcome.bucket,
            outcome.bucket_cfg,
            outcome.backend,
            outcome.spool,
            outcome.cipher,
            None,
            None,
            None,
            true,
            ssh_hybrid_host_key,
            push_create,
            max_repos_per_account,
            false,
            Default::default(),
            config::MirrorsSection::default(),
            config::MaintenanceSection::default(),
            config::ApiSection::default(),
            config::LfsSection::default(),
            (None, None),
            ExitOnSignal::watch(signals),
        )
    };
    let cipher = Arc::new(cipher);
    let shutdown_grace = args.shutdown_grace.or(config_shutdown.0).unwrap_or(Grace::DEFAULT);
    let shutdown_unready = args.shutdown_unready.or(config_shutdown.1).unwrap_or(Unready::DEFAULT);

    // First read after the cipher: everything below (the settings object,
    // the transaction sweep, the spool replay, the migrations) may decode or
    // write shapes a binary under the bucket's reader floor doesn't know.
    gitquarry_core::migrations::ensure_readable(backend.as_ref(), &cipher).await?;

    // Remote config (.conf/global.json in the bucket itself, editable from
    // the UI). Order: explicit CLI flag > config in S3 > default.
    // An absent `.conf/global.json` already reads as the defaults; an `Err`
    // is an unreachable bucket or an object that won't decrypt, and
    // starting on defaults then would silently drop whatever the operator
    // configured (registration, quotas, OIDC) until the next restart.
    let (settings, _etag) = storage::settings::get_settings(backend.as_ref(), &cipher)
        .await
        .context("reading the bucket config (.conf/global.json)")?;

    // Before any of `settings`'s fields get partially moved out below: OIDC
    // discovery needs its own 4 fields read out. A misconfigured or
    // unreachable IdP isn't fatal — ssh:// and the web server shouldn't go
    // down because of it.
    let oidc_settings = oidc::OidcSettings {
        issuer_url: settings.oidc_issuer_url.clone(),
        client_id: settings.oidc_client_id.clone(),
        client_secret: settings.oidc_client_secret.clone(),
        redirect_base_url: settings.oidc_redirect_base_url.clone(),
    };
    let oidc = match oidc::discover(&oidc_settings).await {
        Ok(client) => client,
        Err(e) => {
            warn!("OIDC unavailable, continuing without login: {e:#}");
            None
        }
    };

    // Resolved once here, same "restart to apply" contract every other
    // `ServerSettings` field already has (`settings/web/mod.rs`'s own flash
    // message) — see `webui::init_source_link`'s own doc comment on why
    // this isn't re-read per page render.
    webui::init_source_link(webui::resolve_source_link_href(settings.source_link.as_deref()));

    let web_bind = args
        .web_bind
        .or(settings.web_bind)
        .unwrap_or_else(|| DEFAULT_WEB_BIND.to_string());
    let ssh_bind = args
        .ssh_bind
        .or(settings.ssh_bind)
        .unwrap_or_else(|| DEFAULT_SSH_BIND.to_string());
    let mirrors_root = args
        .mirrors_dir
        .or(settings.mirrors_dir.map(PathBuf::from))
        .unwrap_or_else(|| gitquarry_core::app::default_mirrors_root(&bucket));
    let mirror_max_age = gc::parse_age(
        &args
            .mirrors_max_age
            .or(settings.mirrors_max_age)
            .unwrap_or_else(|| DEFAULT_MIRRORS_MAX_AGE.to_string()),
    )
    .context("invalid --mirrors-max-age")?;
    let mirror_max_size_bytes = gc::parse_size(
        &args
            .mirrors_max_size
            .or(settings.mirrors_max_size)
            .unwrap_or_else(|| DEFAULT_MIRRORS_MAX_SIZE.to_string()),
    )
    .context("invalid --mirrors-max-size")?;
    let mirror_large_repo_threshold_bytes = gc::parse_size(
        &args
            .mirrors_large_repo_threshold
            .or(settings.mirrors_large_repo_threshold)
            .unwrap_or_else(|| DEFAULT_MIRRORS_LARGE_REPO_THRESHOLD.to_string()),
    )
    .context("invalid --mirrors-large-repo-threshold")?;
    let exe_path = std::env::current_exe()
        .context("couldn't resolve the current binary's path")?
        .canonicalize()
        .context("couldn't canonicalize the current binary's path")?;

    require_writable(&mirrors_root, "mirrors")?;
    // Before anything else reads or writes under it; held until `run` returns.
    let _instance_lock = InstanceLock::mirrors(&mirrors_root)?;
    // Absolute so it can be compared against mirror path prefixes and so
    // subprocesses with a different cwd resolve it the same way.
    let mirrors_root = mirrors_root
        .canonicalize()
        .with_context(|| format!("resolving {}", mirrors_root.display()))?;

    // Its packages are streams that `gitquarry-artifacts` writes on its own, so
    // the floor they need can't wait for a write of this process.
    if artifacts_cfg.is_some() {
        raise_reader_floor(backend.as_ref(), &cipher, STREAM_READER_FLOOR).await?;
    }

    // Rolls back any `s3db::txn::run` transaction left `Preparing` by a
    // previous instance that crashed mid-way (a create-only namespace/
    // pubkey/email/user-object batch, see `auth::domain::user::create`) — a
    // sweep failure here is never fatal to startup, same "log and move on"
    // treatment as the settings/OIDC fetches just above.
    match s3db::txn::recover_stale(backend.as_ref(), &cipher, std::time::Duration::from_secs(600)).await {
        Ok(0) => {}
        Ok(n) => info!("recovered {n} stale transaction(s) left by a previous crash"),
        Err(e) => warn!(
            "stale-transaction recovery sweep failed, continuing: {}",
            without_contents(&e)
        ),
    }

    // Replays writes a previous run of this server, a git hook or a CLI
    // command recorded in s3db's local spool but never saw land. Not fatal,
    // same treatment as the transaction sweep just above.
    if let Some(spool) = &spool {
        recover_spool(spool).await;
    }

    // Bucket data migrations, before either server accepts a connection:
    // this instance is about to serve pages that read the *migrated* shape
    // (a group's member map, the user-group index), so a bucket written by
    // an older release gets brought forward first rather than rendering as
    // though its groups had no members. See `gitquarry_core::migrations`.
    //
    // A real failure here is fatal, deliberately: same reasoning as the
    // wrong-passphrase check above — starting anyway would leave the
    // operator diagnosing wrong-looking pages instead of reading one clear
    // error. A pass that merely couldn't finish every item (a concurrent
    // edit won a CAS) is not fatal: the pre-migration data still grants
    // exactly what it did before, so the server starts and the next
    // startup, or `gitquarry migrate --apply`, picks up the rest.
    //
    // Only the rolling step: the previous release may still be serving this
    // bucket, and a contract migration applied under it would be undone
    // behind its stamp. Those wait for the operator and don't stop the start.
    for (migration, outcome) in run_pending(&backend, &cipher, Step::Rolling).await? {
        let summary = match outcome.summary.as_str() {
            "" => "nothing to change",
            summary => summary,
        };
        info!(
            "applied data migration {} ({}): {summary}",
            migration.version, migration.name
        );
        if outcome.incomplete > 0 {
            warn!(
                "data migration {} left {} item(s) alone (changed concurrently, unreadable or not writable) -- \
                 rerun with 'gitquarry migrate --apply' or restart",
                migration.version, outcome.incomplete
            );
        }
    }
    let waiting = awaiting_contract(backend.as_ref(), &cipher).await?;
    if !waiting.is_empty() {
        let names: Vec<_> = waiting.iter().map(|m| format!("{} ({})", m.version, m.name)).collect();
        warn!(
            migrations = names.join(", "),
            "{} contract migration(s) pending: run `{CONTRACT_COMMAND}` once no process of the previous release \
             remains, with this server and its modules stopped",
            waiting.len()
        );
    }

    if federation_cfg.as_ref().is_some_and(|f| f.allow_insecure_peers) {
        warn!(
            "[federation] allow_insecure_peers = true: core fetches from peers over http:// and at \
             internal addresses; meant for a lab or test setup only"
        );
    }
    // Built before `ctx` (its `federation` field isn't behind interior
    // mutability) but from the same
    // `federation_cfg` the internal API server
    // spawns below also consume — `.as_ref()` here so those moves stay
    // available.
    let federation_link = federation_cfg
        .as_ref()
        .map(gitquarry_core::app::FederationLink::new)
        .transpose()?;
    let tracker_link = tracker_cfg
        .as_ref()
        .map(gitquarry_core::app::TrackerLink::new)
        .transpose()?;
    let artifacts_link = artifacts_cfg
        .as_ref()
        .map(|a| -> Result<_> {
            Ok(gitquarry_core::app::ArtifactsLink {
                base_url: a.artifacts_url.clone(),
                internal_token: a.internal_token.expose().to_owned(),
                http: gitquarry_wire::ipc::streaming_loopback_client()
                    .context("building the HTTP client for artifacts")?,
                max_request_bytes: gitquarry_core::app::ARTIFACTS_MAX_REQUEST_BYTES,
            })
        })
        .transpose()?;

    let ctx = Arc::new(AppContext {
        bucket,
        ssh_bind: ssh_bind.clone(),
        mirrors_root,
        config_path,
        exe_path,
        backend,
        locks: Locks::default(),
        names_in_creation: Default::default(),
        copy_slots: Default::default(),
        incoming_bytes: Default::default(),
        cipher,
        mirror_max_age,
        mirror_max_size_bytes,
        mirror_large_repo_threshold_bytes,
        oidc,
        search_rate_limiter: Default::default(),
        tracker_write_rate_limiter: Default::default(),
        remote_merges_rate_limiter: Default::default(),
        login_attempts: Default::default(),
        gq_logins: Default::default(),
        username_lookups: Default::default(),
        git_rate_limiter: Default::default(),
        suggest_rate_limiter: Default::default(),
        api_limits: gitquarry_core::api::limits::ApiLimits::new(&api_cfg),
        lfs_limits: gitquarry_core::git::LfsLimits::new(&lfs_cfg),
        federation: federation_link,
        tracker: tracker_link,
        artifacts: artifacts_link,
        web_enabled,
        ssh_hybrid_host_key,
        push_create,
        max_repos_per_account,
        trust_forwarded_for,
        webhooks: webhooks_cfg,
        mirror_pack_memory: mirrors_cfg.pack_max_memory(),
        mirror_asset_trust: mirrors_cfg.asset_trust,
        events: Default::default(),
        mirror_sync: Some(Arc::new(crate::mirror_sync::MirrorExternalHook::default())),
        visible_repo_uids_cache: Default::default(),
        home_page_cache: Default::default(),
        shutdown: Default::default(),
        readiness: Default::default(),
    });

    // Turns a real push into a `repo.push` audit entry — the audit log
    // otherwise only ever sees webui-driven actions (settings, releases,
    // merges, ...), never the actual git activity the index page's own
    // "recent activity" rail is supposed to be showing. `git::http`/
    // `git::ssh` already emit `RepoEvent::Push` on every successful push;
    // nothing consumed it until now (`events::EventBus`'s own doc comment —
    // webhooks Phase 1 scaffolding). The closure itself must stay
    // synchronous (`events::Consumer`'s signature), so the actual write is
    // a detached task, same "must never make the pusher wait" reasoning
    // `git::http`/`git::ssh` already apply to the emit call itself. Tracked,
    // so a push that lands during a drain still gets its entry.
    ctx.events.register(Arc::new({
        let ctx = Arc::clone(&ctx);
        move |event| {
            let RepoEvent::Push { repo_uid, refs, pusher } = event else {
                return;
            };
            let task_ctx = Arc::clone(&ctx);
            ctx.shutdown.spawn(async move {
                let ctx = task_ctx;
                let Ok((config, _etag)) =
                    storage::settings::get_repo_config(ctx.backend().as_ref(), repo_uid.as_str(), &ctx.cipher).await
                else {
                    return;
                };
                let detail = refs.iter().map(|r| r.refname.as_str()).collect::<Vec<_>>().join(", ");
                storage::audit::record(
                    ctx.backend().as_ref(),
                    &ctx.cipher,
                    pusher.as_deref().unwrap_or("unknown"),
                    "repo.push",
                    &config.full_name,
                    Some(detail),
                )
                .await;
            });
        }
    }));

    let webhook_engine = gitquarry_core::webhooks::delivery::Engine::new(
        Arc::clone(&ctx),
        Arc::new(gitquarry_core::webhooks::SystemResolver),
        Arc::new(gitquarry_core::webhooks::delivery::SystemClock),
    );
    ctx.events.register(webhook_engine.consumer());
    ctx.events
        .register(gitquarry_core::domain::merge_request::source_push_consumer(Arc::clone(
            &ctx,
        )));
    if maintenance_cfg.repack_at_packs > 0 {
        ctx.events.register(gitquarry_core::maintenance::auto::consumer(
            Arc::clone(&ctx),
            maintenance_cfg.repack_at_packs,
            gitquarry_mirror_external::kept_objects,
        ));
    }

    // Warms `ctx.visible_repo_uids_cache` before either server accepts a
    // connection, so the very first hit on the home page (this deployment's
    // highest-traffic view) doesn't pay for a cold `list_prefix` — it reads
    // whatever's already there instead. Best-effort: a failure here just
    // means the first real request pays for it instead, same as today.
    if let Err(e) = ctx.visible_repo_uids().await {
        warn!(
            "couldn't warm the visible-repo cache at startup, continuing: {}",
            without_contents(&e)
        );
    }

    // Before either server accepts a connection: an instance with no login
    // method yet keeps its admin pages closed, and this is the only place
    // the link that opens them is ever handed out. In the mirrors dir, which
    // this instance has locked for itself.
    let bootstrap_link = if ctx.web_enabled {
        let output = link_output(args.print_startup_link, ctx.mirrors_root.join(".bootstrap-link"));
        webui::bootstrap::offer_link(&ctx, &web_bind, output).await
    } else {
        None
    };

    // From here on a signal drains instead of ending the process at once.
    let mut signals = exit_on_signal.release().await?;

    if let Some(link) = bootstrap_link {
        ctx.shutdown
            .spawn_periodic(webui::bootstrap::hold_link(Arc::clone(&ctx), link));
    }

    ctx.shutdown
        .spawn_periodic(crate::write_check::warn_if_refused(bucket_cfg.backend));

    // Detached too: it reads every mirror on disk, and a push that comes first
    // keeps those of its own repo.
    ctx.shutdown
        .spawn_periodic(crate::unsaved_refs::keep_at_startup(Arc::clone(&ctx)));

    // Detached, same reasoning as the periodic sweep just below: a repo
    // that was actively in use before a restart shouldn't make its next
    // request pay for a cold sync, but with many mirrors this can mean
    // real pack downloads, and startup accepting connections must never
    // wait on that.
    ctx.shutdown
        .spawn_periodic(gc::prewarm_recent_mirrors(Arc::clone(&ctx)));

    // Detached, not part of the `select!` below: a sweep failure logs and
    // retries next tick, it must never take ssh:///web down with it. Every
    // sweep is tracked and stops at its next tick once a drain starts.
    ctx.shutdown.spawn_periodic(gc::run_periodic_sweep(Arc::clone(&ctx)));
    // The one-shot sweep above only catches a transaction crashed before
    // *this* startup — one abandoned mid-run, hours into a long-lived
    // process, would otherwise sit there until the next restart. Same
    // detached, log-and-retry treatment as every sweep around it.
    ctx.shutdown
        .spawn_periodic(run_periodic_stale_transaction_sweep(Arc::clone(&ctx)));
    ctx.shutdown
        .spawn_periodic(deleted_repo_sweep::run_periodic_sweep(Arc::clone(&ctx)));
    ctx.shutdown
        .spawn_periodic(gitquarry_core::api::idempotency::run_periodic_sweep(Arc::clone(&ctx)));
    ctx.shutdown
        .spawn_periodic(gitquarry_core::auth::domain::pat::run_periodic_sweep(Arc::clone(&ctx)));
    ctx.shutdown.spawn_periodic(webhook_engine.run());
    if let Some(spool) = spool {
        ctx.shutdown
            .spawn_periodic(run_periodic_spool_recovery(Arc::clone(&ctx), spool));
    }
    // `[federation]` absent (the common case today) means no
    // `gitquarry-federation` process will ever call in — don't bind a
    // second port nobody's using. A bind failure here is fatal (unlike the
    // sweeps above): an operator who configured `[federation]` expecting it
    // to work should learn immediately, not have federation silently never
    // come up.
    if let Some(federation) = federation_cfg {
        let internal_ctx = Arc::clone(&ctx);
        let internal_bind = federation.internal_bind.clone();
        tokio::spawn(async move {
            if let Err(e) =
                gitquarry_core::internal_api::run_server(&internal_bind, internal_ctx, federation.accepted_tokens())
                    .await
            {
                error!(error = %without_contents(&e), "fatal: internal API server failed");
                std::process::exit(1);
            }
        });
    }
    // Same fatal-on-bind-failure treatment as federation's listener, on its
    // own `[tracker]` bind/token.
    if let Some(tracker) = tracker_cfg {
        let internal_ctx = Arc::clone(&ctx);
        let internal_bind = tracker.internal_bind.clone();
        tokio::spawn(async move {
            if let Err(e) =
                gitquarry_core::tracker_api::run_server(&internal_bind, internal_ctx, tracker.accepted_tokens()).await
            {
                tracing::error!(error = %without_contents(&e), "fatal: internal API server (tracker) failed");
                std::process::exit(1);
            }
        });
    }
    if let Some(artifacts) = artifacts_cfg {
        let internal_ctx = Arc::clone(&ctx);
        let internal_bind = artifacts.internal_bind.clone();
        tokio::spawn(async move {
            if let Err(e) =
                gitquarry_core::artifacts_api::run_server(&internal_bind, internal_ctx, artifacts.accepted_tokens())
                    .await
            {
                tracing::error!(error = %without_contents(&e), "fatal: internal API server (artifacts) failed");
                std::process::exit(1);
            }
        });
    }

    let modules = [
        ctx.tracker
            .as_ref()
            .map(|l| ("gitquarry-tracker", &l.base_url, &l.internal_token)),
        ctx.artifacts
            .as_ref()
            .map(|l| ("gitquarry-artifacts", &l.base_url, &l.internal_token)),
        ctx.federation
            .as_ref()
            .map(|l| ("gitquarry-federation", &l.base_url, &l.internal_token)),
    ];
    for (name, base_url, token) in modules.into_iter().flatten() {
        let url = format!("{}/_internal/health", base_url.trim_end_matches('/'));
        tokio::spawn(gitquarry_wire::ipc::report_wire_mismatch(name, url, token.clone()));
    }

    ctx.shutdown
        .spawn_periodic(gitquarry_mirror_external::engine::run_periodic_sync(Arc::clone(&ctx)));
    // Same detached treatment, and it stays a no-op on every tick until an
    // admin configures a destination and turns it on (`backup_enabled`).
    ctx.shutdown.spawn_periodic(backup::schedule::run_periodic(
        Arc::clone(&ctx),
        gitquarry_mirror_external::kept_objects,
    ));

    let mut ssh_server = tokio::spawn({
        let ctx = Arc::clone(&ctx);
        async move { ssh::run_server(&ssh_bind, ctx).await }
    });
    let mut web_server = tokio::spawn({
        let ctx = Arc::clone(&ctx);
        async move { webui::run_server(&web_bind, ctx).await }
    });
    // Until a signal both servers only return on failure, and there's no
    // point serving just the other. The signal is how `docker stop`/`podman
    // stop` (SIGTERM) and Ctrl-C (SIGINT) ask for a clean exit; the drain
    // must fit inside the runtime's stop timeout, or it SIGKILLs first.
    let served = async {
        tokio::select! {
            ended = &mut ssh_server => return server_ended("the ssh:// server", ended),
            ended = &mut web_server => return server_ended("the HTTP server", ended),
            () = signals.recv() => {}
        }
        crate::shutdown::withdraw(&ctx.shutdown, shutdown_unready, &mut signals).await?;
        crate::shutdown::drain(&ctx.shutdown, shutdown_grace, &mut signals).await
    }
    .await;
    ctx.events.close();
    served
}

/// Named after the port because the wizard runs before anything claims a
/// directory for this instance, and two on one host may share this one.
fn setup_link_path(web_bind: &str) -> PathBuf {
    let port = web_bind.rsplit(':').next().unwrap_or_default().replace('/', "_");
    gitquarry_core::app::local_cache_dir().join(format!("setup-link-{port}"))
}

fn link_output(print: bool, path: PathBuf) -> LinkOutput {
    if print { LinkOutput::Log } else { LinkOutput::File(path) }
}

/// Sends the operator to the network only for a store that didn't answer: a wrong
/// passphrase or a request that was turned down says what is wrong by itself.
fn encryption_config_failure(e: &anyhow::Error) -> &'static str {
    let is_answered = is_permanent(e) || !matches!(ErrorKind::of(e), ErrorKind::Unconfirmed | ErrorKind::Other);
    if is_answered {
        "couldn't open or create the bucket's encryption config"
    } else {
        "couldn't reach the storage backend to read/create the bucket's encryption config (retries already \
         exhausted -- check the endpoint is up and reachable, not just this process)"
    }
}

const INIT_THEN_ADMIN: &str = "run `gitquarry init` and `gitquarry admin create NAME`";

/// The end of a first start that would otherwise open the setup wizard, a page
/// of the web UI like the rest.
fn needs_setup_commands(missing: &str, todo: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "{missing}, and the setup wizard is part of the web UI, which is off ([web] enabled = false): {todo}, then \
         start the server again"
    )
}

/// A server that stopped before any shutdown signal: always an error, its
/// own when it has one.
fn server_ended(what: &str, ended: Result<Result<()>, tokio::task::JoinError>) -> Result<()> {
    match ended {
        Ok(Ok(())) => bail!("{what} stopped on its own"),
        Ok(Err(e)) => Err(e.context(format!("{what} failed"))),
        Err(e) => Err(anyhow::Error::new(e).context(format!("{what} crashed"))),
    }
}

/// How often [`run_periodic_stale_transaction_sweep`] runs, and how old a
/// transaction has to be before it's swept — same threshold the one-shot
/// startup sweep already uses.
const STALE_TRANSACTION_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(600);

/// Rolls back any `s3db::txn::run` transaction left `Preparing` for longer
/// than [`STALE_TRANSACTION_SWEEP_INTERVAL`] — the periodic half of the
/// same sweep `run` already does once, synchronously, before this instance
/// accepts a connection. That one-shot call only catches a transaction a
/// *previous* instance crashed mid-way; this one catches one crashed hours
/// into this instance's own run, which would otherwise sit `Preparing`
/// until the next restart. `tokio::time::interval`'s first tick fires
/// immediately, so this also re-covers the moment right after startup —
/// harmless, `recover_stale` is cheap when there's nothing to recover.
async fn run_periodic_stale_transaction_sweep(ctx: Arc<AppContext>) {
    let mut ticker = tokio::time::interval(STALE_TRANSACTION_SWEEP_INTERVAL);
    while ctx.shutdown.next_tick(&mut ticker).await {
        match s3db::txn::recover_stale(ctx.backend.as_ref(), &ctx.cipher, STALE_TRANSACTION_SWEEP_INTERVAL).await {
            Ok(0) => {}
            Ok(n) => info!("recovered {n} stale transaction(s)"),
            Err(e) => warn!(
                "stale-transaction recovery sweep failed, continuing: {}",
                without_contents(&e)
            ),
        }
    }
}

/// How often [`run_periodic_spool_recovery`] runs. Short, unlike the
/// transaction sweep: a pending write is a change somebody already made, and
/// each sweep is a directory listing plus a read of local files.
const SPOOL_RECOVERY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

async fn recover_spool(spool: &s3db::SpooledBackend) {
    match spool.recover_pending().await {
        // The spool files of a live process are its own to replay.
        Ok(report) if report.resolved + report.still_pending + report.set_aside == 0 => {}
        Ok(report) => info!(
            resolved = report.resolved,
            still_pending = report.still_pending,
            set_aside = report.set_aside,
            "replayed spooled writes"
        ),
        Err(e) => warn!("spool recovery sweep failed, continuing: {}", without_contents(&e)),
    }
}

/// The periodic half of the startup [`recover_spool`] call: retries this
/// process's own writes whose remote attempt failed, and adopts the spool
/// files git hooks and CLI commands leave behind when they exit or crash.
/// Stops with a drain: what is still pending stays in the spool for the
/// next process to replay at startup.
async fn run_periodic_spool_recovery(ctx: Arc<AppContext>, spool: Arc<s3db::SpooledBackend>) {
    let mut ticker = tokio::time::interval(SPOOL_RECOVERY_INTERVAL);
    while ctx.shutdown.next_tick(&mut ticker).await {
        recover_spool(&spool).await;
    }
}

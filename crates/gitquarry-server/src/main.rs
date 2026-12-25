//! One binary, one unified server, plus one entry point that only git
//! invokes (not run by a human), plus the operator maintenance commands
//! (see [`gitquarry_domain::commands`], and the `publish-*` ones below):
//! - `gitquarry --bucket NAME [--web-bind ...] [--ssh-bind ...]`: starts
//!   the ssh:// server and the web UI (browsing + git smart-HTTP) together,
//!   in the same process. [`serve`] builds that from [`gitquarry_core`]
//!   (ssh://, git-smart-HTTP, domain/storage) and [`gitquarry_webui`]
//!   (the browsing UI) — the one place in the workspace that depends on
//!   both, since neither of those two can depend on the other.
//! - `pre-receive-hook`: internal use, invoked by the hook installed on each
//!   mirror (not run by a human). It never syncs external mirrors itself —
//!   the hook process dies with the push, so the `ctx.mirror_sync` hook
//!   wired up in [`mirror_sync`] picks the repo up on the next read/write
//!   or on the periodic sweep instead — see
//!   `docs/external-mirror-concept.md`.
//! - `healthcheck`: run by the container runtime, one `GET /_readyz` that
//!   exits 0 or 1 — see [`gitquarry::healthcheck`].
//! - `release-compat`: run by the deploy script, prints what a release's
//!   notes declare (`rolling` or `stop-the-world`) — see
//!   [`gitquarry::release_compat`].
//! - `config check`: run by the deploy script before it starts a release,
//!   and by operators; validates the config and opens each bucket without
//!   writing anything — see [`gitquarry::config_check`].
//! - `rotate internal-token`: human-run, writes a new module token to a
//!   new 0600 file and prints how to roll it out — see [`gitquarry::rotate`].
//! - `init`, `admin create`, `token`: human-run, set up a bucket, its first
//!   admin and access tokens without the web UI (`[web] enabled = false`), see
//!   [`gitquarry_domain::commands::init`], [`gitquarry_domain::commands::admin`]
//!   and [`gitquarry_domain::commands::token`].
//! - `settings`, `user`: human-run, change what `/_settings`, `/_users` and an
//!   account's own pages do, see [`gitquarry_domain::commands::settings`] and
//!   [`gitquarry_domain::commands::user`].
//! - `federation`: human-run, links and manages peers and federation tokens
//!   without the web UI, see [`gitquarry::federation_command`].
//! - `fsck`: human-run, checks for stray objects, with `--archived-credentials`
//!   for archived copies of deleted credentials, or with `--unfinished-repos` for
//!   what killed forks left; `--inherited-data` reports what copies took from
//!   their source — see [`gitquarry_domain::commands::fsck`].
//! - `repack`: human-run, consolidates a repo's packs, keeping the objects of
//!   refs an external mirror deleted that can still be restored — see
//!   [`gitquarry_domain::commands::repack`].
//! - `repos`: human-run, lists repos by selector and plans (with `--apply`
//!   and the plan's digest, performs) one bulk action over them; `purge`
//!   wipes soft-deleted ones for good — see [`gitquarry_domain::commands::repos`].
//! - `repo`: human-run, creates a repo, moves it and changes its settings as its
//!   settings tab does, see [`gitquarry_domain::commands::repo`].
//! - `webhook`: human-run, manages a repo's webhooks, see
//!   [`gitquarry_domain::commands::webhook`].
//! - `backfill-repo-index`: human-run, one-time backfill for repos/grants
//!   that existed before the owner/visibility/permission indexes did — see
//!   [`gitquarry_domain::commands::backfill_repo_index`].
//! - `recreate-repo-config`: human-run, gives a repo that lost its
//!   `config.json` a new private one without touching its refs — see
//!   [`gitquarry_domain::commands::recreate_repo_config`].
//! - `migrate`: human-run, reports (and with `--apply` runs) the bucket data
//!   migrations the server otherwise applies itself at startup, and with
//!   `--contract` the ones it leaves for after the previous release — see
//!   [`gitquarry_domain::commands::migrate`] and
//!   [`gitquarry_core::migrations`].
//! - `record-deploy`: run by `scripts/deploy/deploy.sh`, puts a deploy's or a
//!   rollback's outcome in the audit trail — see
//!   [`gitquarry_domain::commands::record_deploy`].
//! - `backup`: human-run (or cron-run), one backup now — see
//!   [`gitquarry_domain::commands::backup`].
//! - `restore`: human-run, writes a snapshot back over the live data, or one
//!   repo back from the replica and a snapshot (`--repo`) — see
//!   [`gitquarry_domain::commands::restore`].
//! - `publish-gc`: human-run, deletes publish-mirror epochs abandoned past
//!   their grace period — see [`gitquarry_mirror_external::publish::gc`],
//!   which holds the command because only that crate reads publish mirrors.
//! - `publish-inverse-backfill`: human-run, rebuilds the inverse index of
//!   publish epochs from their mapping — see
//!   [`gitquarry_mirror_external::publish::inverse::backfill`].
//! - `mirror list|show|add|edit|sync|delete` and `publish-mirror`: human-run, manage
//!   a repo's mirrors as its settings tab does, see [`gitquarry::mirror_command`]
//!   and [`gitquarry::publish_mirror_command`].
//! - `mirror deletions` / `mirror restore`: human-run, lists an external
//!   mirror's deletion queue and records, and restores a ref it deleted —
//!   see [`gitquarry_mirror_external::deletion::command`]; `mirror
//!   releases-trash` lists, restores and purges the release trash the same way.
//! - `publish-inbound-dry-run`: human-run, says whether one public pull
//!   request of a publish mirror translates into private commits, writing
//!   nothing — see [`gitquarry_mirror_external::publish::inbound`].

use anyhow::Result;
use gitquarry::{serve, unsaved_refs};
use gitquarry_core::config;
use gitquarry_core::crypto::Cipher;
use gitquarry_core::maintenance::repack::KeptObject;
use gitquarry_core::mirror;
use gitquarry_core::storage::Backend;
use gitquarry_core::storage::uid::Uid;
use gitquarry_domain::commands;
use std::process::ExitCode;
use tracing::error;
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

#[tokio::main]
async fn main() -> ExitCode {
    // Before any subscriber: its one stderr line is the whole answer, and
    // the crypto provider (for an https --url) would log its own.
    if std::env::args().nth(1).as_deref() == Some("healthcheck") {
        gitquarry_wire::tls::install_crypto_provider();
        let args: Vec<String> = std::env::args().skip(2).collect();
        return gitquarry::healthcheck::run(&args).await;
    }
    if std::env::args().nth(1).as_deref() == Some("release-compat") {
        let args: Vec<String> = std::env::args().skip(2).collect();
        return gitquarry::release_compat::run(&args);
    }
    if std::env::args().nth(1).as_deref() == Some("rotate") {
        let args: Vec<String> = std::env::args().skip(2).collect();
        return gitquarry::rotate::run(&args);
    }
    // Before any subscriber: it installs its own, which prints the loader's
    // warnings as check lines on stdout.
    if std::env::args().nth(1).as_deref() == Some("config") {
        gitquarry_wire::tls::install_crypto_provider();
        let args: Vec<String> = std::env::args().skip(2).collect();
        return gitquarry::config_check::run(&args).await;
    }
    // The one place this initializes: every subcommand below (server, hooks,
    // fsck/repack/backfill/migrate/backup/restore/mirror/publish-*) shares this
    // process and this filter. `RUST_LOG` overrides; otherwise `info` — errors/warnings
    // plus the normal lifecycle events, not per-item debug noise.
    //
    if std::env::args().nth(1).as_deref() == Some("pre-receive-hook") {
        init_hook_tracing();
    } else {
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_env_filter(env_filter())
            .init();
    }
    gitquarry_wire::tls::install_crypto_provider();

    match dispatch().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!("{e:#}");
            if std::env::args().nth(1).as_deref() == Some("pre-receive-hook") {
                error!(
                    target: mirror::HOOK_CLIENT_TARGET,
                    "push rejected: internal server error, ask the operator to check the server log"
                );
            }
            ExitCode::FAILURE
        }
    }
}

fn env_filter() -> EnvFilter {
    EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"))
}

/// git forwards the hook's stderr to the pushing client as `remote:` lines,
/// so stderr carries only the plain, uncoloured lines meant for the client
/// ([`mirror::HOOK_CLIENT_TARGET`]). Everything else (bucket paths, internal
/// errors) is appended to `gitquarry-hook.log` in the mirror's `GIT_DIR`, and
/// dropped if that file can't be opened.
fn init_hook_tracing() {
    let client = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_level(false)
        .with_filter(filter_fn(|meta| meta.target() == mirror::HOOK_CLIENT_TARGET));
    let operator = std::env::var_os("GIT_DIR")
        .map(|dir| std::path::Path::new(&dir).join("gitquarry-hook.log"))
        .and_then(|path| {
            rotate_hook_log(&path);
            std::fs::OpenOptions::new().create(true).append(true).open(path).ok()
        })
        .map(|file| {
            tracing_subscriber::fmt::layer()
                .with_writer(std::sync::Mutex::new(file))
                .with_ansi(false)
                .with_filter(env_filter())
                .with_filter(filter_fn(|meta| meta.target() != mirror::HOOK_CLIENT_TARGET))
        });
    tracing_subscriber::registry().with(client).with(operator).init();
}

/// Moves `path` to `path.1` when it has grown past the configured cap,
/// replacing any previous rotation, so two generations at most exist and the
/// hook log can never grow without bound. Errors are ignored: a log that
/// can't rotate must never break a push; the file then just keeps growing
/// until the operator fixes whatever made the rename fail.
fn rotate_hook_log(log: &std::path::Path) {
    let max_mib = std::env::var("GITQUARRY_CONFIG")
        .ok()
        .and_then(|path| config::Config::load_from_quiet(std::path::Path::new(&path)).ok())
        .map(|cfg| cfg.hooks().log_max_mib())
        .unwrap_or(config::HooksSection::default().log_max_mib());
    let Ok(meta) = std::fs::metadata(log) else {
        return; // no log yet — nothing to rotate
    };
    if meta.len() < u64::from(max_mib) * 1024 * 1024 {
        return;
    }
    let rotated = log.with_extension("log.1");
    let _ = std::fs::remove_file(&rotated);
    let _ = std::fs::rename(log, &rotated);
}

async fn dispatch() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("pre-receive-hook") => run_hook().await,
        Some("init") => commands::init::run(&args[2..]).await,
        Some("admin") => commands::admin::run(&args[2..]).await,
        Some("user") => commands::user::run(&args[2..]).await,
        Some("settings") => commands::settings::run(&args[2..]).await,
        Some("token") => commands::token::run(&args[2..]).await,
        Some("federation") => gitquarry::federation_command::run(&args[2..]).await,
        Some("fsck") => commands::fsck::run(&args[2..]).await,
        Some("repo") => commands::repo::run(&args[2..], unsaved_refs::keep_before_command).await,
        Some("webhook") => commands::webhook::run(&args[2..]).await,
        Some("repos") => commands::repos::run(&args[2..]).await,
        Some("repack") => {
            commands::repack::run(&args[2..], unsaved_refs::keep_before_command, repack_kept_objects).await
        }
        Some("backfill-repo-index") => commands::backfill_repo_index::run(&args[2..]).await,
        Some("recreate-repo-config") => commands::recreate_repo_config::run(&args[2..]).await,
        Some("migrate") => commands::migrate::run(&args[2..]).await,
        Some("record-deploy") => commands::record_deploy::run(&args[2..]).await,
        Some("backup") => commands::backup::run(&args[2..]).await,
        Some("restore") => commands::restore::run(&args[2..]).await,
        Some("publish-gc") => gitquarry_mirror_external::publish::gc::command::run(&args[2..]).await,
        Some("publish-inverse-backfill") => gitquarry_mirror_external::publish::inverse::command::run(&args[2..]).await,
        Some("publish-mirror") => gitquarry::publish_mirror_command::run(&args[2..]).await,
        Some("mirror") => gitquarry::mirror_command::run(&args[2..]).await,
        Some("publish-inbound-dry-run") => gitquarry_mirror_external::publish::inbound::command::run(&args[2..]).await,
        _ => serve::run(&args[1..]).await,
    }
}

/// The objects `gitquarry repack` keeps although no ref reaches them: those
/// of every ref an external mirror deleted, and of every sha a forced sync
/// overwrote, that can still be restored.
async fn repack_kept_objects(backend: &dyn Backend, cipher: &Cipher, uid: &Uid) -> Result<Vec<KeptObject>> {
    let deleted = gitquarry_mirror_external::deletion::restore_points(backend, cipher, uid)
        .await?
        .into_iter()
        .map(|point| KeptObject {
            reason: format!(
                "mirror {}: {} {} deleted at {}",
                point.mirror_id,
                point.record.side.as_str(),
                point.record.ref_name,
                point.record.created_at
            ),
            sha: point.record.expected_sha,
        });
    let overwritten = gitquarry_mirror_external::force::restore_points(backend, cipher, uid)
        .await?
        .into_iter()
        .map(|point| KeptObject {
            reason: format!(
                "mirror {}: {} {} overwritten at {}",
                point.mirror_id,
                point.record.side.as_str(),
                point.record.ref_name,
                point.record.created_at
            ),
            sha: point.record.overwritten_sha,
        });
    Ok(deleted.chain(overwritten).collect())
}

async fn run_hook() -> Result<()> {
    if mirror::run_pre_receive_hook().await? {
        Ok(())
    } else {
        // The reason was already logged with detail; exit != 0 so git
        // rejects the push.
        std::process::exit(1);
    }
}

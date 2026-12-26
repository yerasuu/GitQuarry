//! `gitquarry migrate`: reports (and with `--apply`, runs) the bucket data
//! migrations this binary knows about — see
//! [`gitquarry_core::migrations`] for the mechanism and the list.
//!
//! The server already applies the rolling step itself at startup, so this
//! exists for the cases a startup doesn't cover: seeing what a version bump
//! *would* do before deploying it, re-running a pass that reported items it
//! couldn't finish, and the contract step (`--contract`), which nothing runs
//! on its own because only the operator knows the previous release is gone.
//! No process registry exists to check that, so `--contract --apply` takes
//! the operator's word as an explicit flag instead of guessing.

use anyhow::{Context, Result, bail};
use gitquarry_core::crypto::Cipher;
use gitquarry_core::migrations::{MIGRATIONS, Migration, Outcome, Step};
use gitquarry_core::{config, migrations, storage};
use std::sync::Arc;
use tracing::{info, warn};

const USAGE: &str = "\
usage:
  gitquarry migrate [--bucket NAME] [--apply]
  gitquarry migrate [--bucket NAME] --contract [--apply --previous-release-retired]

Reports which bucket data migrations are still pending and what each one
would change. Without --contract it covers the rolling step, the migrations
a server runs itself on startup while the previous release may still be
serving; this is for checking a bucket ahead of a deploy, or re-running a
pass that left items behind. Contract migrations it leaves are listed.

--contract covers every pending migration, contract ones included. With
--apply it also needs --previous-release-retired: your statement that no
process of the previous release is left on this bucket (server, hook,
operator command), since one would keep writing what the contract
migrations remove. Stop this release's server and modules too, and wait a
minute: a running one may hold writes the step can't account for, and the
step then stays incomplete.

Without --apply nothing is written. Exits 1 if a migration is left
incomplete: it stays pending, and running the same command again goes on
with it. Refuses a bucket whose reader floor is
above this binary's data revision, with or without --apply.";

pub async fn run(rest: &[String]) -> Result<()> {
    let mut bucket_arg: Option<String> = None;
    let mut apply = false;
    let mut contract = false;
    let mut retired = false;
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--bucket" => bucket_arg = Some(it.next().cloned().context("--bucket needs a value")?),
            "--apply" => apply = true,
            "--contract" => contract = true,
            "--previous-release-retired" => retired = true,
            "--help" | "-h" => {
                println!("{USAGE}"); // stdout, not tracing, because --help output is the CLI's answer
                return Ok(());
            }
            other => bail!("unexpected argument: {other}\n\n{USAGE}"),
        }
    }

    let step = match (contract, apply, retired) {
        (true, true, true) => Step::Contract,
        (true, true, false) => bail!(
            "--contract --apply needs --previous-release-retired: contract migrations remove what the previous \
             release still uses, so run them only once no process of it is left on this bucket"
        ),
        (true, false, false) => Step::Contract,
        (false, _, false) => Step::Rolling,
        (_, false, true) | (false, true, true) => {
            bail!("--previous-release-retired only goes with --contract --apply\n\n{USAGE}")
        }
    };

    let config_path = config::Config::resolve_path()?;
    let conf =
        config::Config::load_from(&config_path).with_context(|| format!("couldn't read {}", config_path.display()))?;
    let bucket = match bucket_arg {
        Some(b) => b,
        None => conf
            .default_bucket_name()
            .map(str::to_string)
            .context("--bucket NAME required (config has more than one bucket and no default_bucket)")?,
    };
    let bucket_cfg = conf.bucket(&bucket)?.clone();
    let backend = storage::build_backend(&bucket_cfg)?.backend;
    let cipher = Arc::new(
        gitquarry_core::crypto::bootstrap::open_cipher(backend.as_ref(), bucket_cfg.passphrase.expose()).await?,
    );

    let stored = migrations::ensure_readable(backend.as_ref(), &cipher).await?;
    info!(
        "gitquarry: bucket '{bucket}' is at data version {} of {}, reader floor {}.",
        stored.version,
        migrations::CURRENT_DATA_VERSION,
        stored.min_reader
    );
    let outcomes = if apply {
        migrations::run_pending(&backend, &cipher, step).await
    } else {
        migrations::plan(&backend, &cipher, step).await
    };
    // The contract step rewrites live config/metadata shapes; the rolling
    // step happens on every ordinary startup and would bury the trail.
    // Recorded even when nothing was pending or the run failed: the act of
    // running the contract step is what the trail is for, not the number of
    // objects it changed.
    if apply && step == Step::Contract {
        let detail = match &outcomes {
            Ok(outcomes) => contract_detail(outcomes),
            Err(_failed) => failed_contract_detail(backend.as_ref(), &cipher, stored.version).await,
        };
        gitquarry_core::storage::audit::record(
            backend.as_ref(),
            &cipher,
            &super::operator::actor(),
            "instance.migrate",
            &bucket,
            Some(detail),
        )
        .await;
    }
    let outcomes = outcomes?;
    report_waiting(
        migrations::awaiting_contract(backend.as_ref(), &cipher).await?.len(),
        step,
    );
    if outcomes.is_empty() {
        info!("gitquarry: nothing pending.");
        return Ok(());
    }
    for (migration, outcome) in &outcomes {
        let summary = match outcome.summary.as_str() {
            "" => "nothing to change",
            summary => summary,
        };
        info!("gitquarry: {} ({}): {summary}", migration.version, migration.name);
        if !apply && outcome.incomplete > 0 {
            warn!(
                "gitquarry: warning: {} item(s) would be left alone (unreadable).",
                outcome.incomplete
            );
        }
    }
    if apply && let Some((migration, outcome)) = unfinished(&outcomes) {
        let still_running = match step {
            Step::Contract => ", or held by a process still running: stop the server and its modules and wait a minute",
            Step::Rolling => "",
        };
        bail!(
            "migration {} ({}) is incomplete and stays pending: {} item(s) were left alone (changed concurrently, \
             unreadable or not writable{still_running}). What was rewritten stays so; run the same command again",
            migration.version,
            migration.name,
            outcome.incomplete
        );
    }

    match (apply, step) {
        (true, _) => {}
        (false, Step::Rolling) => {
            info!("(dry-run -- run again with --apply, or just restart the server, to write the changes)")
        }
        (false, Step::Contract) => info!(
            "(dry-run -- once no process of the previous release is left, stop the server and its modules, wait a \
             minute and run `{}` to write the changes)",
            migrations::CONTRACT_COMMAND
        ),
    }
    Ok(())
}

/// The migration a run that wrote stopped at, which is its last one.
fn unfinished<'a>(outcomes: &'a [(&'static Migration, Outcome)]) -> Option<&'a (&'static Migration, Outcome)> {
    outcomes.iter().find(|(_, outcome)| outcome.incomplete > 0)
}

/// What the audit trail says of a contract step that ran to its end or stopped at
/// a migration it left incomplete.
fn contract_detail(outcomes: &[(&'static Migration, Outcome)]) -> String {
    match unfinished(outcomes) {
        Some((migration, outcome)) => format!(
            "contract step incomplete: {} migration(s) applied; {} ({}) left {} item(s) and stays pending",
            outcomes.len() - 1,
            migration.version,
            migration.name,
            outcome.incomplete
        ),
        None => format!("contract step: {} migration(s) applied", outcomes.len()),
    }
}

/// [`contract_detail`] of a run that ended in an error, which doesn't say how far
/// it got: the revision of the bucket does, `before` being the one it started at.
async fn failed_contract_detail(backend: &dyn storage::Backend, cipher: &Cipher, before: u32) -> String {
    let Ok(now) = migrations::stored_version(backend, cipher).await else {
        return "contract step failed: the bucket couldn't be read to tell how many migrations were applied"
            .to_string();
    };
    let (reached, pending): (Vec<_>, Vec<_>) = MIGRATIONS.iter().partition(|m| m.version <= now.version);
    let applied = reached.iter().filter(|m| m.version > before).count();
    match pending.first() {
        Some(next) => format!(
            "contract step failed: {applied} migration(s) applied; {} ({}) stays pending",
            next.version, next.name
        ),
        // `stored-formats` is looked at again on a bucket past it.
        None => format!("contract step failed: {applied} migration(s) applied; none stays pending"),
    }
}

/// Read after the run, so it names what the rolling step stopped at.
/// `--contract` lists every pending migration itself, so it isn't repeated.
fn report_waiting(waiting: usize, step: Step) {
    if waiting > 0 && step == Step::Rolling {
        warn!(
            "gitquarry: {waiting} contract migration(s) pending: run `{}` once no process of the previous release \
             remains, with the server and its modules stopped",
            migrations::CONTRACT_COMMAND
        );
    }
}

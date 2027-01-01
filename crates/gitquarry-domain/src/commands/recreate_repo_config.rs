//! `gitquarry recreate-repo-config`: gives a repo that has no `config.json` a
//! new one, private and with no owner, and leaves its refs alone. The rules
//! are [`gitquarry_core::domain::repo_config_repair`]'s; this side parses
//! flags, opens the bucket and prints.

use super::operator;
use anyhow::{Context, Result, bail};
use gitquarry_core::domain::repo_config_repair;
use gitquarry_core::{config, storage, validate};
use std::sync::Arc;
use tracing::{info, warn};

const USAGE: &str = "\
usage:
  gitquarry recreate-repo-config <uid> [--name NAMESPACE/NAME] [--bucket NAME] [--apply]

Gives a repo whose .conf/config.json is missing ('gitquarry fsck' lists them)
a new one: private and with no owner. Its refs, packs and everything else stay
as they are. Prefer 'gitquarry restore --repo UID' if a backup has the lost
config and taking the refs back to that backup is fine.

Refuses a repo that has a config, or that doesn't exist (no refs.json). The
repo keeps the name the name index has for it; --name gives one to a repo the
index has none for, and it has to be free.

What the lost config said is gone: owner, protected branches and tags,
required reviewers, archived state, fork link, deletion. Set again what
applies before opening the repo to anyone. Grants are stored on users and
groups, not in the config, so accounts that hold one still reach the repo, the
owner of its namespace included: they are listed.

Without --apply it only says what it would write.";

/// # Errors
///
/// Bad arguments, a refusal of [`repo_config_repair::plan`] or
/// [`repo_config_repair::recreate`], or the bucket failed.
pub async fn run(rest: &[String]) -> Result<()> {
    let mut bucket_arg: Option<String> = None;
    let mut name = None;
    let mut uid = None;
    let mut apply = false;
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--bucket" => bucket_arg = Some(it.next().cloned().context("--bucket needs a value")?),
            "--name" => name = Some(validate::sanitize_path(it.next().context("--name needs a value")?)?),
            "--apply" => apply = true,
            "--help" | "-h" => {
                println!("{USAGE}"); // stdout, not tracing, because --help output is the CLI's answer
                return Ok(());
            }
            other if !other.starts_with('-') && uid.is_none() => uid = Some(validate::validate_repo_uid(other)?),
            other => bail!("unexpected argument: {other}\n\n{USAGE}"),
        }
    }
    let uid = uid.with_context(|| format!("missing repo uid\n\n{USAGE}"))?;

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
    gitquarry_core::migrations::ensure_readable(backend.as_ref(), &cipher).await?;

    let plan = repo_config_repair::plan(&backend, &cipher, &uid, name.as_deref()).await?;
    let full_name = plan.full_name();
    if plan.was_deleted {
        warn!("repo {uid} was listed as deleted: with a new config it is live again, delete it again if it should go");
    }
    if !plan.still_granted.is_empty() {
        warn!(
            "besides the admins, these accounts reach '{full_name}' through a grant of their own: {}",
            plan.still_granted.join(", ")
        );
    }
    if !apply {
        info!("gitquarry: would give repo {uid} a new config: '{full_name}', private, no owner.");
        info!("(dry-run -- run again with --apply to write it)");
        return Ok(());
    }

    repo_config_repair::recreate(backend.as_ref(), &cipher, &plan).await?;
    storage::audit::record(
        backend.as_ref(),
        &cipher,
        &operator::actor(),
        "repo.recreate_config",
        full_name,
        Some(format!("uid={uid} visibility=private")),
    )
    .await;
    info!("gitquarry: repo {uid} has a new config: '{full_name}', private, no owner.");
    info!("('gitquarry repo move {full_name} {full_name}' gives it to whoever has that namespace now)");
    Ok(())
}

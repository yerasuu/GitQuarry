//! `gitquarry record-deploy`: puts the outcome of a deploy, or of the
//! rollback inside one, in the audit trail (kb #311).
//!
//! `scripts/deploy/deploy.sh` runs it once it knows how the deploy ended,
//! which the started process never learns: a colour that fails its gates is
//! stopped, and one that restarts later would record the same deploy again.

use anyhow::{Context, Result, bail};
use gitquarry_core::storage::audit;
use gitquarry_core::{config, crypto, migrations, storage};
use std::fmt::Write;
use std::sync::Arc;
use tracing::info;

const USAGE: &str = "\
usage:
  gitquarry record-deploy --action deploy|rollback --result RESULT --tag vX.Y.Z --previous vX.Y.Z
                          [--digest sha256:HEX] [--approved-by NAME] [--bucket NAME]

Adds one server.deploy or server.rollback entry to the audit trail; it
deploys nothing. scripts/deploy/deploy.sh runs it at the end of each deploy.

--tag is the release that was deployed or, for a rollback, gone back to;
--previous the one it replaces. RESULT is ok, gate-failed, rolled-back or
needs-human. --approved-by is recorded as given: nothing here verifies it.
The entry's actor is GITQUARRY_ACTOR, or `operator`.";

const RESULTS: [&str; 4] = ["ok", "gate-failed", "rolled-back", "needs-human"];
const MAX_APPROVER_LEN: usize = 64;

struct Record {
    action: &'static str,
    tag: String,
    detail: String,
    bucket: Option<String>,
}

fn is_release_tag(value: &str) -> bool {
    value.strip_prefix('v').is_some_and(|version| {
        let mut parts = version.split('.');
        let numeric = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
        parts.by_ref().take(3).filter(|part| numeric(part)).count() == 3 && parts.next().is_none()
    })
}

fn is_digest(value: &str) -> bool {
    value
        .strip_prefix("sha256:")
        .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

fn is_approver(value: &str) -> bool {
    value.len() <= MAX_APPROVER_LEN
        && value.starts_with(|c: char| c.is_ascii_alphanumeric())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Every value has a closed grammar, so nothing free-form (a credential in a
/// miswired script) reaches the trail; the errors don't quote the value for
/// the same reason.
fn parse(rest: &[String]) -> Result<Record> {
    let (mut action, mut result, mut tag, mut previous) = (None, None, None, None);
    let (mut digest, mut approved_by, mut bucket) = (None, None, None);
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        let slot = match arg.as_str() {
            "--action" => &mut action,
            "--result" => &mut result,
            "--tag" => &mut tag,
            "--previous" => &mut previous,
            "--digest" => &mut digest,
            "--approved-by" => &mut approved_by,
            "--bucket" => &mut bucket,
            _ => bail!("unexpected argument\n\n{USAGE}"),
        };
        let value = it.next().with_context(|| format!("{arg} needs a value"))?;
        if slot.replace(value.as_str()).is_some() {
            bail!("{arg} given twice");
        }
    }

    let action = match action.context("--action is required")? {
        "deploy" => "server.deploy",
        "rollback" => "server.rollback",
        _ => bail!("--action must be deploy or rollback"),
    };
    let result = result.context("--result is required")?;
    if !RESULTS.contains(&result) {
        bail!("--result must be one of {}", RESULTS.join(", "));
    }
    let tag = tag.context("--tag is required")?;
    let previous = previous.context("--previous is required")?;
    if !is_release_tag(tag) || !is_release_tag(previous) {
        bail!("--tag and --previous must be vMAJOR.MINOR.PATCH");
    }
    let mut detail = format!("result={result} previous={previous}");
    if let Some(digest) = digest {
        if !is_digest(digest) {
            bail!("--digest must be sha256: and 64 lowercase hex digits");
        }
        write!(detail, " digest={digest}")?;
    }
    if let Some(name) = approved_by {
        if !is_approver(name) {
            bail!("--approved-by must be up to {MAX_APPROVER_LEN} of [A-Za-z0-9._-], starting with a letter or digit");
        }
        write!(detail, " approved_by={name}")?;
    }
    Ok(Record {
        action,
        tag: tag.to_string(),
        detail,
        bucket: bucket.map(str::to_string),
    })
}

/// # Errors
///
/// Bad arguments, a bucket this binary can't read, or an entry that could
/// not be written: recording is all this command does, so unlike the
/// best-effort writes elsewhere a lost entry is a failure.
pub async fn run(rest: &[String]) -> Result<()> {
    if rest.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{USAGE}"); // stdout, not tracing, because --help output is the CLI's answer
        return Ok(());
    }
    let record = parse(rest)?;

    let config_path = config::Config::resolve_path()?;
    let conf =
        config::Config::load_from(&config_path).with_context(|| format!("couldn't read {}", config_path.display()))?;
    let bucket = match &record.bucket {
        Some(name) => name.as_str(),
        None => conf
            .default_bucket_name()
            .context("--bucket NAME required (config has more than one bucket and no default_bucket)")?,
    };
    let bucket_cfg = conf.bucket(bucket)?;
    let backend = storage::build_backend(bucket_cfg)?.backend;
    let cipher =
        Arc::new(crypto::bootstrap::get_or_create_cipher(backend.as_ref(), bucket_cfg.passphrase.expose()).await?);
    migrations::ensure_readable(backend.as_ref(), &cipher).await?;

    audit::try_record(
        backend.as_ref(),
        &cipher,
        &super::operator::actor(),
        record.action,
        &record.tag,
        Some(record.detail),
    )
    .await?;
    info!("gitquarry: recorded {} of {}.", record.action, record.tag);
    Ok(())
}

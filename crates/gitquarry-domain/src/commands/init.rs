//! `gitquarry init`: creates a new bucket's data key, which the server's first
//! start otherwise does on its way to the setup wizard.

use anyhow::{Context, Result, bail};
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::{config, storage};

const USAGE: &str = "\
usage:
  gitquarry init [--bucket NAME] [--config PATH]

Initialises a bucket already in gitquarry.toml: creates the data key that
encrypts everything in it, protected by that bucket's `passphrase`. Lose
the passphrase and nothing in the bucket can be read again.

A bucket already initialised is left as it is, once its passphrase opens it.
One that holds other objects but no key is refused: it is damaged, or not
gitquarry's.

Next: 'gitquarry admin create NAME'.";

pub async fn run(rest: &[String]) -> Result<()> {
    let mut bucket = None;
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--bucket" => bucket = Some(it.next().cloned().context("--bucket needs a value")?),
            "--help" | "-h" => {
                println!("{USAGE}"); // stdout, not tracing, because --help output is the CLI's answer
                return Ok(());
            }
            other => bail!("unexpected argument: {other}\n\n{USAGE}"),
        }
    }
    let config_path = config::Config::resolve_path()?;
    let conf =
        config::Config::load_from(&config_path).with_context(|| format!("couldn't read {}", config_path.display()))?;
    let bucket = match bucket {
        Some(bucket) => bucket,
        None => conf
            .default_bucket_name()
            .map(str::to_string)
            .context("--bucket NAME required (config has more than one bucket and no default_bucket)")?,
    };
    let bucket_cfg = conf.bucket(&bucket)?;
    let backend = storage::build_backend(bucket_cfg)?.backend;
    let existed = backend.get(bootstrap::ENCRYPTION_META_KEY).await?.1.is_some();
    bootstrap::get_or_create_cipher(backend.as_ref(), bucket_cfg.passphrase.expose()).await?;
    let outcome = if existed {
        "was already initialised"
    } else {
        "initialised"
    };
    println!("bucket '{bucket}' {outcome}"); // stdout, not tracing, because the outcome is the CLI's answer
    Ok(())
}

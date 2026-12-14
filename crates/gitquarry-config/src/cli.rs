//! The command line every long-running binary shares: `--config`, `--set`,
//! `--help` and `--version`.

use anyhow::{Context, Result, bail};
use std::path::PathBuf;

/// What [`parse_args`] found.
#[derive(Debug, Default)]
pub struct Parsed {
    pub config: Option<PathBuf>,
    pub sets: Vec<String>,
    /// Arguments that aren't one of the shared flags, in order, for the
    /// binary's own parser.
    pub rest: Vec<String>,
    /// `--help` or `--version` was given: the text to print, then exit 0.
    pub print: Option<String>,
}

/// Splits the shared flags from `args` (without the program name).
///
/// `usage` is shown by `--help` under the shared flags' own text, `version`
/// by `--version` as `<name> <version>`.
///
/// # Errors
///
/// A shared flag without its value.
pub fn parse_args(args: &[String], name: &str, version: &str, usage: &str) -> Result<Parsed> {
    let mut parsed = Parsed::default();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--config" => {
                parsed.config = Some(PathBuf::from(it.next().context("--config needs a path")?));
            }
            "--set" => parsed.sets.push(it.next().context("--set needs key=value")?.clone()),
            "--help" | "-h" => {
                parsed.print = Some(format!("{usage}\n\n{SHARED}"));
                return Ok(parsed);
            }
            "--version" | "-V" => {
                parsed.print = Some(format!("{name} {version}"));
                return Ok(parsed);
            }
            other if other.starts_with("--config=") => {
                parsed.config = Some(PathBuf::from(&other["--config=".len()..]));
            }
            other if other.starts_with("--set=") => parsed.sets.push(other["--set=".len()..].to_owned()),
            other => parsed.rest.push(other.to_owned()),
        }
    }
    if parsed.config.as_ref().is_some_and(|p| p.as_os_str().is_empty()) {
        bail!("--config needs a path");
    }
    Ok(parsed)
}

const SHARED: &str = "\
options:
  --config PATH    config file, over the *_CONFIG variable and the usual lookup
  --set KEY=VALUE  override one config key by its dotted path, repeatable; wins
                   over the <PREFIX>__SECTION__KEY variables, which win over
                   the file. A value is read as TOML, else as a string:
                   --set 'webhooks.allow_hosts=[\"hooks.example\"]'";

/// The whole command line of a module binary, which has no flags of its own:
/// records `--config`/`--set` for `env_var`'s file ([`crate::set_cli`]) and
/// prints `--help`/`--version`. Returns `false` when it printed and the
/// process should exit 0.
///
/// # Errors
///
/// An unknown argument, or a shared flag that doesn't parse.
pub fn module_args(env_var: &'static str, name: &str, version: &str, usage: &str) -> Result<bool> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let parsed = parse_args(&args, name, version, usage)?;
    if let Some(text) = parsed.print {
        // stdout, not tracing: --help and --version are the CLI's answer
        println!("{text}");
        return Ok(false);
    }
    if let Some(other) = parsed.rest.first() {
        bail!("unexpected argument: {other}\n\n{usage}\n\n{SHARED}");
    }
    crate::set_cli(env_var, parsed.config, parsed.sets)?;
    Ok(true)
}

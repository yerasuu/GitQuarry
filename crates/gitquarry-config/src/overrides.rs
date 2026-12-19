//! Per-key overrides of a config file: `--set a.b=value` on the command line
//! and `<PREFIX>__A__B=value` in the environment, applied to the parsed TOML
//! before secret sources are resolved and the schema is checked.
//!
//! Precedence, highest first: `--set`, environment, the file. `PREFIX` is the
//! file's `env_var` without its `_CONFIG` suffix (`GITQUARRY`,
//! `GITQUARRY_TRACKER`, ...), and the double underscore separates path
//! segments, since keys themselves contain single underscores. Only table
//! paths are addressable: a key inside an array of tables (`[[buckets]]`)
//! can't be named.

use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use toml::{Table, Value};

/// What the command line of this process gave for one binary's config.
#[derive(Debug, Default, Clone)]
struct Cli {
    /// `GITQUARRY_*_CONFIG` the flags belong to, so a process that also reads
    /// another binary's config (`config check`) doesn't apply them there.
    env_var: &'static str,
    config: Option<PathBuf>,
    sets: Vec<String>,
}

static CLI: Mutex<Option<Cli>> = Mutex::new(None);

/// Variables the overrides applied by this process came from, with their
/// values: what a child that reloads the same config needs to see the same
/// result ([`crate::inherit_env_sources`]).
static APPLIED: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());

/// Records `--config` and `--set` for the config file named by `env_var`.
/// Call once, before the first load.
///
/// # Errors
///
/// A `--set` that isn't `key=value` with a key of dotted lowercase
/// `[a-z0-9_]` segments.
pub fn set_cli(env_var: &'static str, config: Option<PathBuf>, sets: Vec<String>) -> Result<()> {
    for set in &sets {
        split_set(set)?;
    }
    *CLI.lock().unwrap_or_else(PoisonError::into_inner) = Some(Cli { env_var, config, sets });
    Ok(())
}

pub(crate) fn cli_config(env_var: &str) -> Option<PathBuf> {
    let cli = CLI.lock().unwrap_or_else(PoisonError::into_inner);
    cli.as_ref().filter(|cli| cli.env_var == env_var)?.config.clone()
}

pub(crate) fn applied() -> BTreeMap<String, String> {
    APPLIED.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

fn split_set(set: &str) -> Result<(Vec<String>, &str)> {
    let (key, value) = set
        .split_once('=')
        .with_context(|| format!("--set {set:?} is not key=value"))?;
    Ok((segments(key.split('.'), key)?, value))
}

fn segments<'a>(parts: impl Iterator<Item = &'a str>, whole: &str) -> Result<Vec<String>> {
    let out: Vec<String> = parts.map(str::to_ascii_lowercase).collect();
    let valid = |s: &String| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    };
    if out.is_empty() || !out.iter().all(valid) {
        bail!("{whole:?} is not a config key (dotted segments of letters, digits and `_`)");
    }
    Ok(out)
}

/// Applies the overrides of `env_var`'s binary to `table`.
pub(crate) fn apply(table: &mut Table, env_var: &str) -> Result<()> {
    let prefix = env_var.strip_suffix("_CONFIG").unwrap_or(env_var);
    let mut applied_now = BTreeMap::new();

    let marker = format!("{prefix}__");
    let mut from_env: Vec<(String, String)> = std::env::vars()
        .filter(|(name, _)| name.starts_with(&marker) && name.len() > marker.len())
        .collect();
    from_env.sort();
    for (name, raw) in from_env {
        let path = segments(name[marker.len()..].split("__"), &name)?;
        set_path(table, &path, &raw).with_context(|| format!("applying {name}"))?;
        applied_now.insert(name, raw);
    }

    let cli = CLI.lock().unwrap_or_else(PoisonError::into_inner).clone();
    if let Some(cli) = cli.filter(|cli| cli.env_var == env_var) {
        for set in &cli.sets {
            let (path, raw) = split_set(set)?;
            set_path(table, &path, raw).with_context(|| format!("applying --set {}", path.join(".")))?;
            applied_now.insert(
                format!("{marker}{}", path.join("__").to_ascii_uppercase()),
                raw.to_owned(),
            );
        }
    }
    APPLIED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .extend(applied_now);
    Ok(())
}

fn set_path(table: &mut Table, path: &[String], raw: &str) -> Result<()> {
    let (last, parents) = path.split_last().expect("segments() never returns an empty path");
    let mut current = table;
    for segment in parents {
        let entry = current
            .entry(segment.clone())
            .or_insert_with(|| Value::Table(Table::new()));
        let Value::Table(next) = entry else {
            bail!("`{segment}` is not a table in the file, so nothing can be set below it");
        };
        current = next;
    }
    let value = coerce(raw, current.get(last));
    current.insert(last.clone(), value);
    Ok(())
}

/// A value is read as a TOML value (`true`, `120`, `["a", "b"]`, `"quoted"`)
/// and as a plain string when it isn't one (`0.0.0.0:8080`, `env:TOKEN`). A key
/// the file already holds as a string stays a string, so `passphrase=1234`
/// can't turn into an integer; a new key whose text looks like another TOML
/// type needs quotes to be a string.
fn coerce(raw: &str, existing: Option<&Value>) -> Value {
    if matches!(existing, Some(Value::String(_))) {
        return Value::String(raw.to_owned());
    }
    match format!("v = {raw}").parse::<Table>() {
        Ok(mut parsed) => parsed.remove("v").unwrap_or_else(|| Value::String(raw.to_owned())),
        // Any TOML parse failure means the same thing: the text is not a TOML value, so it is a plain string.
        Err(_) => Value::String(raw.to_owned()),
    }
}

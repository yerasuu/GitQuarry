//! Keys of `[buckets.<name>.resilience]` that s3db reads under a new name. It
//! refuses the old one, and a config written for an earlier version has to keep
//! starting the server.

use anyhow::{Result, bail};
use s3db::compat::config::{Section, upgrade_section};
use std::path::Path;
use toml::{Table, Value};

/// A renamed key as it was found, with both names in full:
/// `buckets.main.resilience.base_backoff`.
pub(super) struct Renamed {
    pub(super) old: String,
    pub(super) new: String,
}

/// Gives the keys in `table` their new names.
///
/// # Errors
///
/// A key is there under both names: nothing says which value is meant.
pub(super) fn rename(table: &mut Table, path: &Path) -> Result<Vec<Renamed>> {
    let mut renamed = Vec::new();
    let buckets = table.get_mut("buckets").and_then(Value::as_table_mut);
    for (name, bucket) in buckets.into_iter().flatten() {
        let Some(resilience) = bucket.get_mut("resilience").and_then(Value::as_table_mut) else {
            continue;
        };
        let prefix = format!("buckets.{name}.resilience.");
        rename_in(resilience, Section::Resilience, &prefix, path, &mut renamed)?;
        for (key, section) in [("circuit_breaker", Section::CircuitBreaker), ("cache", Section::Cache)] {
            if let Some(Value::Table(nested)) = resilience.get_mut(key) {
                rename_in(nested, section, &format!("{prefix}{key}."), path, &mut renamed)?;
            }
        }
    }
    Ok(renamed)
}

fn rename_in(table: &mut Table, section: Section, prefix: &str, path: &Path, renamed: &mut Vec<Renamed>) -> Result<()> {
    // Only the names go through s3db's JSON: nothing depends on how a value
    // would come back from it.
    let mut keys = serde_json::Value::Object(table.keys().map(|key| (key.clone(), serde_json::Value::Null)).collect());
    let upgrade = upgrade_section(section, &mut keys);
    if let Some(old) = upgrade.conflicts.first() {
        bail!(
            "{} has {prefix}{old} beside the key that replaces it, {prefix}{old}_ms: remove {old}",
            path.display()
        );
    }
    for change in upgrade.changes {
        if let Some(value) = table.remove(&change.from) {
            table.insert(change.to.clone(), value);
            renamed.push(Renamed {
                old: format!("{prefix}{}", change.from),
                new: format!("{prefix}{}", change.to),
            });
        }
    }
    Ok(())
}

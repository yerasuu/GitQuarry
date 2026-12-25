//! Keys of `gitquarry.toml` that nothing reads, which are nearly always
//! misspelt ones: the key they stood for keeps its default. They are only
//! warned about, so that a file written for a newer version, or with a section
//! this one dropped, still starts the server. `[api]`, `[lfs]`, `[web]`,
//! `[webhooks]`, `[mirrors]` and `[maintenance]` refuse theirs instead
//! (`deny_unknown_fields`), so they aren't looked into here.

use super::{ArtifactsSection, FederationSection, HooksSection, RawConfig, ResilienceConfig, TrackerSection};
use gitquarry_config::{driver_fields, fields, unclaimed, warn_unknown_keys};
use std::path::Path;
use toml::{Table, Value};

/// Logs one warning per key of `table` that the config loaded from it doesn't
/// have.
pub(super) fn warn(table: &Table, path: &Path) {
    warn_unknown_keys(path, &find(table));
}

/// The dotted paths of the unknown keys. A value of the wrong type is passed
/// over: that one stops the load.
fn find(table: &Table) -> Vec<String> {
    let mut unknown = Vec::new();
    unclaimed(table, "", fields::<RawConfig>(), &mut unknown);
    for (section, known) in [
        ("federation", fields::<FederationSection>()),
        ("tracker", fields::<TrackerSection>()),
        ("artifacts", fields::<ArtifactsSection>()),
        ("hooks", fields::<HooksSection>()),
    ] {
        if let Some(Value::Table(keys)) = table.get(section) {
            unclaimed(keys, &format!("{section}."), known, &mut unknown);
        }
    }
    let buckets = table.get("buckets").and_then(Value::as_table);
    for (name, bucket) in buckets.into_iter().flatten() {
        if let Value::Table(bucket) = bucket {
            in_bucket(bucket, &format!("buckets.{name}."), &mut unknown);
        }
    }
    unknown
}

/// [`super::BucketConfig`] flattens its driver's parameters, so serde has no
/// one list of its fields.
fn in_bucket(bucket: &Table, prefix: &str, unknown: &mut Vec<String>) {
    // Without a valid driver nothing says which keys are right, and the load
    // fails over it.
    let Some(of_driver) = driver_fields(bucket) else {
        return;
    };
    let known: Vec<&str> = ["driver", "passphrase", "resilience"]
        .into_iter()
        .chain(of_driver.iter().copied())
        .collect();
    unclaimed(bucket, prefix, &known, unknown);

    // `resilience` nests types of s3db, some of them not exported. What it
    // read of the section says which keys it knows: every one that is in the
    // file comes back when it is written again.
    let Some(Value::Table(section)) = bucket.get("resilience") else {
        return;
    };
    let read = section.clone().try_into::<ResilienceConfig>().ok();
    let read = read.and_then(|read| serde_json::to_value(read).ok());
    if let Some(serde_json::Value::Object(read)) = read {
        not_read_back(section, &read, &format!("{prefix}resilience."), unknown);
    }
}

fn not_read_back(
    table: &Table,
    read: &serde_json::Map<String, serde_json::Value>,
    prefix: &str,
    unknown: &mut Vec<String>,
) {
    for (key, value) in table {
        match (value, read.get(key)) {
            (_, None) => unknown.push(format!("{prefix}{key}")),
            (Value::Table(table), Some(serde_json::Value::Object(read))) => {
                not_read_back(table, read, &format!("{prefix}{key}."), unknown);
            }
            _ => {}
        }
    }
}

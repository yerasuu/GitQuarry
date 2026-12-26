//! Keys of `gitquarry.toml` that nothing reads, which are nearly always
//! misspelt ones: the key they stood for keeps its default. They are only
//! warned about, so that a file written for a newer version, or with a section
//! this one dropped, still starts the server. `[api]`, `[lfs]`, `[web]`,
//! `[ssh]`, `[webhooks]`, `[mirrors]` and `[maintenance]` refuse theirs instead
//! (`deny_unknown_fields`), so they aren't looked into here.

use super::{ArtifactsSection, FederationSection, HooksSection, RawConfig, ResilienceConfig, TrackerSection};
use gitquarry_config::{fields, take_unclaimed, take_unclaimed_beside_backend};
use s3db::{CacheConfig, CircuitBreakerConfig};
use toml::{Table, Value};

/// Moves the unknown keys out of `table`, which s3db's part of it would fail
/// to load with, and returns their dotted paths. A value of the wrong type is
/// passed over: that one stops the load.
pub(super) fn take(table: &mut Table) -> Vec<String> {
    let mut unknown = Vec::new();
    take_unclaimed(table, "", fields::<RawConfig>(), &mut unknown);
    for (section, known) in [
        ("federation", fields::<FederationSection>()),
        ("tracker", fields::<TrackerSection>()),
        ("artifacts", fields::<ArtifactsSection>()),
        ("hooks", fields::<HooksSection>()),
    ] {
        if let Some(Value::Table(keys)) = table.get_mut(section) {
            take_unclaimed(keys, &format!("{section}."), known, &mut unknown);
        }
    }
    let buckets = table.get_mut("buckets").and_then(Value::as_table_mut);
    for (name, bucket) in buckets.into_iter().flatten() {
        if let Value::Table(bucket) = bucket {
            in_bucket(bucket, &format!("buckets.{name}."), &mut unknown);
        }
    }
    unknown
}

fn in_bucket(bucket: &mut Table, prefix: &str, unknown: &mut Vec<String>) {
    take_unclaimed_beside_backend(bucket, prefix, &["passphrase", "resilience"], unknown);
    let Some(Value::Table(resilience)) = bucket.get_mut("resilience") else {
        return;
    };
    let prefix = format!("{prefix}resilience.");
    take_unclaimed(resilience, &prefix, fields::<ResilienceConfig>(), unknown);
    if let Some(Value::Table(breaker)) = resilience.get_mut("circuit_breaker") {
        let prefix = format!("{prefix}circuit_breaker.");
        take_unclaimed(breaker, &prefix, fields::<CircuitBreakerConfig>(), unknown);
    }
    let Some(Value::Table(cache)) = resilience.get_mut("cache") else {
        return;
    };
    let prefix = format!("{prefix}cache.");
    take_unclaimed(cache, &prefix, fields::<CacheConfig>(), unknown);
    if let Some(Value::Table(backing)) = cache.get_mut("backing") {
        // An enum, whose fields serde lists for no one variant.
        let known: &[&str] = match backing.get("kind").and_then(Value::as_str) {
            Some("memory") => &["kind"],
            Some("disk" | "redb") => &["kind", "dir"],
            _ => return,
        };
        take_unclaimed(backing, &format!("{prefix}backing."), known, unknown);
    }
}

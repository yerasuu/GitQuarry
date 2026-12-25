//! Keys of `gitquarry.toml` that nothing reads, which are nearly always
//! misspelt ones: the key they stood for keeps its default. They are only
//! warned about, so that a file written for a newer version, or with a section
//! this one dropped, still starts the server. `[api]`, `[lfs]`, `[web]`,
//! `[webhooks]` and `[mirrors]` refuse theirs instead
//! (`deny_unknown_fields`), so they aren't looked into here.

use super::{
    ArtifactsSection, FederationSection, HooksSection, LocalParams, R2Params, RawConfig, ResilienceConfig, S3Params,
    TrackerSection,
};
use serde::de::value::Error;
use serde::de::{DeserializeOwned, Error as _, Visitor};
use serde::{Deserializer, forward_to_deserialize_any};
use std::path::Path;
use toml::{Table, Value};

/// Logs one warning per key of `table` that the config loaded from it doesn't
/// have. Never a value, which may be a secret under a misspelt name.
pub(super) fn warn(table: &Table, path: &Path) {
    for key in find(table) {
        tracing::warn!(path = %path.display(), key, "unknown config key, ignored: check its spelling and its section");
    }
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
    let of_driver = match bucket.get("driver").and_then(Value::as_str) {
        Some("s3") => fields::<S3Params>(),
        Some("r2") => fields::<R2Params>(),
        Some("local") => fields::<LocalParams>(),
        // Without a valid driver nothing says which keys are right, and the
        // load fails over it.
        _ => return,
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

fn unclaimed(table: &Table, prefix: &str, known: &[&str], unknown: &mut Vec<String>) {
    unknown.extend(
        table
            .keys()
            .filter(|key| !known.contains(&key.as_str()))
            .map(|key| format!("{prefix}{key}")),
    );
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

/// The keys `T`, a struct with a derived `Deserialize`, reads. Asked of serde
/// rather than listed here, so a key added to the config can't be missed. A
/// struct with a flattened field has no such list and gives none.
fn fields<T: DeserializeOwned>() -> &'static [&'static str] {
    let mut names: &'static [&'static str] = &[];
    // Always the error `FieldNames` ends on, `names` being what is wanted.
    drop(T::deserialize(FieldNames(&mut names)));
    names
}

/// Holds no value: it notes the fields a struct asks for and stops there.
struct FieldNames<'a>(&'a mut &'static [&'static str]);

impl<'de> Deserializer<'de> for FieldNames<'_> {
    type Error = Error;

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        fields: &'static [&'static str],
        _visitor: V,
    ) -> Result<V::Value, Error> {
        *self.0 = fields;
        Err(Error::custom("only the field names are wanted"))
    }

    fn deserialize_any<V: Visitor<'de>>(self, _visitor: V) -> Result<V::Value, Error> {
        Err(Error::custom("not a struct"))
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf option unit
        unit_struct newtype_struct seq tuple tuple_struct map enum identifier ignored_any
    }
}

//! Finding the keys of a config file that nothing reads, which are nearly
//! always misspelt ones: the key they stood for keeps its default.

use s3db::{LocalParams, R2Params, S3Params};
use serde::de::value::Error;
use serde::de::{DeserializeOwned, Error as _, Visitor};
use serde::{Deserializer, forward_to_deserialize_any};
use std::path::Path;
use toml::{Table, Value};

/// Logs one warning per key. Takes names only: a value may be a secret under
/// a misspelt name.
pub fn warn_unknown_keys(path: &Path, keys: &[String]) {
    for key in keys {
        tracing::warn!(path = %path.display(), key, "unknown config key, ignored: check its spelling and its section");
    }
}

/// [`take_unclaimed`] for a table that writes its `s3db` backend beside the
/// keys in `own`. Takes nothing without a valid `driver`, which the load fails
/// over.
pub fn take_unclaimed_beside_backend(table: &mut Table, prefix: &str, own: &[&str], unknown: &mut Vec<String>) {
    let Some(of_driver) = driver_fields(table) else {
        return;
    };
    let known: Vec<&str> = ["driver"].iter().chain(of_driver).chain(own).copied().collect();
    take_unclaimed(table, prefix, &known, unknown);
}

/// The keys the `s3db` backend named by `table`'s `driver` reads, `driver`
/// aside. `None` if it names none.
pub fn driver_fields(table: &Table) -> Option<&'static [&'static str]> {
    match table.get("driver").and_then(Value::as_str) {
        Some("s3") => Some(fields::<S3Params>()),
        Some("r2") => Some(fields::<R2Params>()),
        Some("local") => Some(fields::<LocalParams>()),
        _ => None,
    }
}

/// Moves out of `table` the keys that aren't in `known`, adding each to
/// `unknown` with `prefix` before it. Out, because the config types of `s3db`
/// fail over a key they don't know.
pub fn take_unclaimed(table: &mut Table, prefix: &str, known: &[&str], unknown: &mut Vec<String>) {
    table.retain(|key, _| {
        let claimed = known.contains(&key);
        if !claimed {
            unknown.push(format!("{prefix}{key}"));
        }
        claimed
    });
}

/// Moves `allow_unconditional_delete` out of every table, at any depth, that has a
/// `driver` key, and returns where each was, in full: a config written while it was
/// needed on MinIO and R2 has to keep starting every binary, also the one that refuses
/// keys it doesn't know. `prefix` is the dotted path of `table` plus a trailing dot, or
/// empty at the root.
pub(crate) fn take_retired(table: &mut Table, prefix: &str) -> Vec<String> {
    const KEY: &str = "allow_unconditional_delete";
    let mut found = Vec::new();
    if table.contains_key("driver") && table.remove(KEY).is_some() {
        found.push(format!("{prefix}{KEY}"));
    }
    for (name, value) in table.iter_mut() {
        if let Value::Table(inner) = value {
            found.extend(take_retired(inner, &format!("{prefix}{name}.")));
        }
    }
    found
}

/// The keys `T`, a struct with a derived `Deserialize`, reads. Asked of serde
/// rather than listed here, so a key added to the config can't be missed. A
/// struct with a flattened field has no such list and gives none.
pub fn fields<T: DeserializeOwned>() -> &'static [&'static str] {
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

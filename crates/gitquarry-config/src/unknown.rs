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

/// [`warn_unknown_keys`] for a file that writes its `s3db` backend at the top
/// level, beside the keys in `own`. Says nothing without a valid `driver`,
/// which the load fails over.
pub fn warn_unknown_beside_backend(table: &Table, path: &Path, own: &[&str]) {
    let Some(of_driver) = driver_fields(table) else {
        return;
    };
    let known: Vec<&str> = ["driver"].iter().chain(of_driver).chain(own).copied().collect();
    let mut unknown = Vec::new();
    unclaimed(table, "", &known, &mut unknown);
    warn_unknown_keys(path, &unknown);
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

/// Adds to `unknown` the keys of `table` that aren't in `known`, each with
/// `prefix` before it.
pub fn unclaimed(table: &Table, prefix: &str, known: &[&str], unknown: &mut Vec<String>) {
    unknown.extend(
        table
            .keys()
            .filter(|key| !known.contains(&key.as_str()))
            .map(|key| format!("{prefix}{key}")),
    );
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

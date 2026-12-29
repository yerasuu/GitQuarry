//! Where the record of a package goes when a part of its name ends in `.json`.
//!
//! A store such as MinIO leaves an object below another one's key out of its
//! listings, so s3db refuses to create a record there under any directory
//! named like a record's key (`tsconfig.json/`), whether or not that record
//! exists. On such a store the directory gets a `+` at its end, which no
//! package name can hold: `artifacts/pkg/npm/tsconfig.json+/versions/`.
//! Everywhere else it keeps its plain name, the only one releases up to 0.8.0
//! know.
//!
//! One bucket can hold both: it was copied from MinIO to another store, or
//! MinIO took plain ones from a release before the refusal. So reads look in
//! both. No record is in both, since it is created only where neither has it
//! and a store always creates in the same one.

use anyhow::Result;
use s3db::{Backend, Cas, Cipher, Collection, get_json};
use serde::de::DeserializeOwned;
use std::borrow::Cow;

const NAMED_LIKE_A_KEY: &str = ".json/";
const LISTED: &str = ".json+/";

/// `path` as a store that hides nested keys lists it; `None` if that is no
/// different.
fn listed_form(path: &str) -> Option<String> {
    path.contains(NAMED_LIKE_A_KEY)
        .then(|| path.replace(NAMED_LIKE_A_KEY, LISTED))
}

/// The package or directory name that `stored`, a part of a key, stands for.
pub(super) fn plain_form(stored: &str) -> Cow<'_, str> {
    if stored.contains('+') {
        Cow::Owned(stored.replace(".json+", ".json"))
    } else {
        Cow::Borrowed(stored)
    }
}

fn collection(prefix: String) -> Collection {
    Collection::new_owned(prefix).without_history()
}

pub(super) struct Place {
    pub(super) collection: Collection,
    pub(super) name: String,
}

impl Place {
    pub(super) fn key(&self) -> Result<String> {
        self.collection.key(&self.name)
    }

    async fn is_taken(&self, backend: &dyn Backend) -> Result<bool> {
        Ok(backend.get(&self.key()?).await?.1.is_some())
    }
}

/// The places one record can be in.
pub(super) struct Places {
    plain: Place,
    /// `None` if the plain one is listed on every store.
    listed: Option<Place>,
}

impl Places {
    /// For the record `name` of the collection at `prefix`.
    pub(super) fn new(prefix: String, name: &str) -> Self {
        let listed = match (listed_form(&prefix), listed_form(name)) {
            (None, None) => None,
            (listed_prefix, listed_name) => Some(Place {
                collection: collection(listed_prefix.unwrap_or_else(|| prefix.clone())),
                name: listed_name.unwrap_or_else(|| name.to_string()),
            }),
        };
        Places {
            plain: Place {
                collection: collection(prefix),
                name: name.to_string(),
            },
            listed,
        }
    }

    fn iter(&self) -> impl Iterator<Item = &Place> {
        std::iter::once(&self.plain).chain(&self.listed)
    }

    pub(super) fn keys(&self) -> Result<Vec<String>> {
        self.iter().map(Place::key).collect()
    }

    pub(super) async fn get<T: DeserializeOwned + Default>(
        &self,
        backend: &dyn Backend,
        cipher: &Cipher,
    ) -> Result<(Option<T>, Option<String>)> {
        for place in self.iter() {
            let (value, etag) = get_json::<T>(backend, &place.key()?, cipher).await?;
            if etag.is_some() {
                return Ok((Some(value), etag));
            }
        }
        Ok((None, None))
    }

    /// The place that has the record. With only one it can be in, that one
    /// unread, whether the record exists or not.
    pub(super) async fn locate(&self, backend: &dyn Backend) -> Result<Option<&Place>> {
        if self.listed.is_none() {
            return Ok(Some(&self.plain));
        }
        for place in self.iter() {
            if place.is_taken(backend).await? {
                return Ok(Some(place));
            }
        }
        Ok(None)
    }

    /// Where to write the record: over it, or where `backend` lets it be created.
    pub(super) async fn for_write(&self, backend: &dyn Backend) -> Result<&Place> {
        if let Some(place) = self.locate(backend).await? {
            return Ok(place);
        }
        match &self.listed {
            Some(listed) if backend.hides_nested_keys().await? => Ok(listed),
            _ => Ok(&self.plain),
        }
    }

    pub(super) async fn delete_cas(&self, backend: &dyn Backend, etag: &str) -> Result<Cas> {
        match self.locate(backend).await? {
            Some(place) => backend.delete_cas(&place.key()?, etag).await,
            None => Ok(Cas::Conflict),
        }
    }
}

/// The collections the records under `prefix` are in.
pub(super) fn collections(prefix: String) -> impl Iterator<Item = Collection> {
    let listed = listed_form(&prefix);
    std::iter::once(prefix).chain(listed).map(collection)
}

/// `Collection::list_names_page` over all of [`collections`], in the same
/// order of keys and with the same cursor.
pub(super) async fn list_names_page(
    backend: &dyn Backend,
    prefix: String,
    after: Option<&str>,
    limit: usize,
) -> Result<(Vec<String>, Option<String>)> {
    let mut names = Vec::new();
    let mut has_more = false;
    for collection in collections(prefix) {
        // A page with a cursor is never short of `limit`, so nothing it left
        // out belongs before the cut below.
        let (page, next) = collection.list_names_page(backend, after, limit).await?;
        names.extend(page);
        has_more |= next.is_some();
    }
    names.sort_by_cached_key(|name| format!("{name}.json"));
    names.dedup();
    has_more |= names.len() > limit;
    names.truncate(limit);
    let next = names.last().filter(|_| has_more).cloned();
    Ok((names, next))
}

//! `packs.json`: the sealed catalog of a repo's packs (decision #588, option C1).
//!
//! This release only reads it (expand step, `docs/release-compat.md` rule 1); nothing writes it
//! until the next one. While older binaries may still push or repack, the catalog is advisory: the
//! live pack set stays the LIST of `objects/pack/`, and the catalog only adds facts about it (sizes,
//! kind, tier, which packs are retired). A retired pack keeps its key under `objects/pack/`, because
//! moving it would be a decrypt and re-seal (AAD is the key); retirement is the [`PackCatalog::retired`]
//! entry, never a key prefix.
//!
//! Unknown fields are ignored, so a later writer may add a field within one `format` only if a reader
//! that ignores it stays correct. Anything else bumps [`PACK_CATALOG_FORMAT`], and a reader that meets
//! a format it doesn't know stops with [`UnsupportedPackCatalog`] instead of guessing.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Key of the catalog under the repo prefix, next to [`super::MANIFEST_SUFFIX`].
pub const PACK_CATALOG_SUFFIX: &str = "packs.json";

/// The only catalog format this binary reads.
pub const PACK_CATALOG_FORMAT: u32 = 1;

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct PackCatalog {
    pub format: u32,
    /// Bumped by every catalog write, so a reader can tell two catalogs with the same packs apart.
    pub generation: u64,
    #[serde(default)]
    pub packs: Vec<CatalogPack>,
    /// Packs kept under `objects/pack/` for a grace period after a repack made them redundant. Every
    /// object they hold is also in a live pack, so a reader that downloads them anyway gets extra
    /// bytes, never wrong objects.
    #[serde(default)]
    pub retired: Vec<RetiredPack>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct CatalogPack {
    /// Base name, `pack-<sha>`, as [`super::Remote::list_pack_names`] returns it.
    pub name: String,
    pub pack_bytes: u64,
    pub idx_bytes: u64,
    pub kind: PackKind,
    pub tier: PackTier,
    /// Unix seconds.
    pub created_at: u64,
}

/// What wrote the pack.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum PackKind {
    Push,
    Geometric,
    Deep,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum PackTier {
    Hot,
    Base,
    Cold,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct RetiredPack {
    pub name: String,
    pub bytes: u64,
    /// Unix seconds; the grace period runs from here.
    pub retired_at: u64,
}

/// A catalog whose `format` this binary doesn't read, or that has none. Reached through
/// `anyhow::Error::downcast_ref` by a caller that wants to tell it from a decrypt or I/O failure.
#[derive(Debug)]
pub struct UnsupportedPackCatalog {
    pub key: String,
    /// `None` when the object has no `format` field at all.
    pub found: Option<u32>,
}

impl fmt::Display for UnsupportedPackCatalog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.found {
            Some(format) => write!(
                f,
                "{}: pack catalog format {format} is not one this binary reads (it reads {PACK_CATALOG_FORMAT}); \
                 upgrade gitquarry before touching this repo",
                self.key
            ),
            None => write!(f, "{}: pack catalog has no format field", self.key),
        }
    }
}

impl std::error::Error for UnsupportedPackCatalog {}

/// Only `format`, read before the rest so that a catalog of a newer shape fails as an unsupported
/// format rather than as whatever field of the new shape this binary can't decode.
#[derive(Deserialize)]
struct FormatProbe {
    format: Option<u32>,
}

impl PackCatalog {
    /// Decodes the opened (plaintext) body of the catalog stored at `key`.
    ///
    /// # Errors
    ///
    /// [`UnsupportedPackCatalog`] when `format` is missing or not [`PACK_CATALOG_FORMAT`]; a decode
    /// error when the body is not a catalog. Never falls back to an empty catalog.
    pub fn decode(key: &str, plain: &[u8]) -> Result<Self> {
        let probe: FormatProbe =
            rmp_serde::from_slice(plain).with_context(|| format!("{key}: pack catalog is not readable"))?;
        if probe.format != Some(PACK_CATALOG_FORMAT) {
            return Err(UnsupportedPackCatalog {
                key: key.to_string(),
                found: probe.format,
            }
            .into());
        }
        rmp_serde::from_slice(plain).with_context(|| format!("{key}: pack catalog is not readable"))
    }
}

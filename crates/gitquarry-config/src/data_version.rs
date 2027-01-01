//! What a binary has to know before it reads a bucket: whether the data in it
//! was written by a release it can read. The rules, and who raises the floor,
//! are in `gitquarry_core::migrations`; this half is here because the modules
//! open the same bucket and don't link core.

use anyhow::{Context, Result};
use s3db::{Backend, Cipher, Singleton, get_json_uncached};
use serde::Deserialize;

/// The data revision this release produces and the highest reader floor it
/// can open. Bump it in the same commit that adds a migration to
/// `gitquarry_core::migrations::MIGRATIONS`, never on its own, and add the
/// release to the table in that module's docs.
pub const CURRENT_DATA_VERSION: u32 = 5;

/// The floor a bucket needs before it holds a confidential issue: 0.8.0 would
/// show it to anyone and drop the mark when rewriting it. `gitquarry-tracker`
/// refuses to store one below it, and core then raises it
/// (`gitquarry_core::migrations::raise_reader_floor`) and asks again.
pub const CONFIDENTIAL_READER_FLOOR: u32 = 5;
const _: () = assert!(CONFIDENTIAL_READER_FLOOR <= CURRENT_DATA_VERSION);

/// As [`CONFIDENTIAL_READER_FLOOR`], for a question on an issue: 0.8.0 would
/// leave whoever was asked without knowing of it, and would leave it out of the
/// snapshots it takes.
pub const QUESTION_READER_FLOOR: u32 = 5;
const _: () = assert!(QUESTION_READER_FLOOR <= CURRENT_DATA_VERSION);

/// As [`CONFIDENTIAL_READER_FLOOR`], for time logged on an issue and for an issue
/// with a time estimate: 0.8.0 would leave the first out of the snapshots it takes
/// and drop the second when rewriting the issue.
pub const TIME_READER_FLOOR: u32 = 5;
const _: () = assert!(TIME_READER_FLOOR <= CURRENT_DATA_VERSION);

/// Deliberately not `.schema.json`, which is `s3db::migrate`'s own
/// per-collection bookkeeping key — this is the bucket-wide counter, and two
/// files with the same name meaning different things is exactly the
/// confusion worth spending a hyphen to avoid.
pub const DATA_VERSION: Singleton = Singleton::new(DATA_VERSION_KEY);

/// Where [`DATA_VERSION`] is, for whoever copies a bucket object by object.
pub const DATA_VERSION_KEY: &str = ".conf/data-version.json";

/// The bucket holds data this binary can't read. Downcast an `anyhow::Error`
/// to tell it from an unreachable bucket.
#[derive(Debug)]
pub struct ReaderFloorError {
    /// The lowest data revision that can read the bucket.
    pub min_reader: u32,
    /// This binary's [`CURRENT_DATA_VERSION`].
    pub supported: u32,
}

impl ReaderFloorError {
    /// # Errors
    ///
    /// `min_reader`, a bucket's floor, is above [`CURRENT_DATA_VERSION`].
    pub fn check(min_reader: u32) -> Result<(), Self> {
        if min_reader > CURRENT_DATA_VERSION {
            return Err(ReaderFloorError {
                min_reader,
                supported: CURRENT_DATA_VERSION,
            });
        }
        Ok(())
    }
}

impl std::fmt::Display for ReaderFloorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "this bucket needs a gitquarry binary at data revision {} or later, and this one (gitquarry {}) \
             reads up to data revision {}: refusing to open it, nothing was written. Run a release at data \
             revision {} or later. The reader floor in .conf/data-version.json is never lowered: going back \
             to an older release means opening with it a replica or copy of the bucket made before the floor \
             was raised (see \"Rollback blocked by the reader floor\" in docs/self-update-concept.md).",
            self.min_reader,
            env!("CARGO_PKG_VERSION"),
            self.supported,
            self.min_reader,
        )
    }
}

impl std::error::Error for ReaderFloorError {}

/// The part of `gitquarry_core::migrations::DataVersion` a reader needs.
#[derive(Debug, Default, Deserialize)]
struct Floor {
    #[serde(default)]
    min_reader: u32,
}

/// The cipher of `backend`, for a module: creates it on a bucket that has none,
/// and refuses one whose reader floor is above this binary before anything else
/// in it is read or written. `gitquarry` runs the same check itself, after
/// which it also migrates.
///
/// # Errors
///
/// [`ReaderFloorError`]; a wrong `passphrase`; or the bucket can't be read.
pub async fn open_module_cipher(backend: &dyn Backend, passphrase: &str) -> Result<Cipher> {
    let cipher = s3db::bootstrap::get_or_create_cipher(backend, passphrase).await?;
    let (floor, _etag) = DATA_VERSION
        .get::<Floor>(backend, &cipher)
        .await
        .context("reading the bucket's data version")?;
    ReaderFloorError::check(floor.min_reader)?;
    Ok(cipher)
}

/// The lowest data revision that can open `backend`, as the bucket has it now:
/// another process may have raised it since it was last read. It never goes
/// down, so one that is high enough stays so.
///
/// # Errors
///
/// The bucket failed, or its data version can't be decoded.
pub async fn reader_floor(backend: &dyn Backend, cipher: &Cipher) -> Result<u32> {
    let (floor, _etag) = get_json_uncached::<Floor>(backend, DATA_VERSION_KEY, cipher)
        .await
        .context("reading the bucket's data version")?;
    Ok(floor.min_reader)
}

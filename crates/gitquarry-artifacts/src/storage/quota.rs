//! Per-owner quota on the bytes an owner's publishes have stored, held
//! against `quota_bytes`: every version record, and every unique blob.
//!
//! Each version record is charged its sealed size when it is written, so a
//! new version costs something even when its files are all paid for already.
//! Without that, a manifest of up to `s3db::MAX_OBJECT_BYTES` per version
//! would be free, and an owner at its quota could still fill the bucket by
//! publishing new versions of one small tarball.
//!
//! An owner pays for a blob once, the first time one of its publishes
//! stores or reuses it: a charge record under
//! `artifacts/quota/charges/<sha256>/<owner>` marks it paid, so a second file
//! with the same content, or a republish of identical bytes, costs nothing.
//! The charge is per owner rather than per bucket, so a blob that another
//! owner already stored still costs this one its size. Otherwise an owner's
//! usage would depend on what others had published, and watching it would
//! tell whether some content is already in the registry (CWE-203).
//!
//! Usage is `artifacts/quota/usage/<owner>`, changed only through
//! compare-and-swap (`Collection::update`), so concurrent publishes never
//! lose an update. A publish reserves its bytes before it uploads anything,
//! which is what keeps two publishes from passing the quota together, and
//! releases whatever it didn't end up charging: a blob whose charge record a
//! concurrent publish of the same owner wrote first, one whose upload
//! failed, or the record of a version it didn't get to write. A publish that dies between reserving and releasing leaves its
//! reservation counted, so usage can err high, never low.
//!
//! Deleting a package refunds nothing. Blobs are never deleted (see
//! `storage::package::delete_package`), so the bytes are still in the bucket,
//! and the charge records stay too, which keeps a later republish of the
//! same content free. The version records are deleted, but what each cost is
//! not kept anywhere, so their bytes stay counted: usage errs high there too. Whatever comes to reclaim an unreferenced blob has to
//! remove the charge records under its sha256 and give each of those owners
//! the blob's size back.

use crate::error::Refused;
use crate::validate::{validate_owner_uid, validate_sha256};
use anyhow::Result;
use gitquarry_wire::artifacts::NamespaceOwner;
use s3db::{Backend, Cas, Cipher, Collection, Update};
use serde::{Deserialize, Serialize};

const USAGE: Collection = Collection::new("artifacts/quota/usage");

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Usage {
    #[serde(default)]
    used_bytes: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Charge {
    #[serde(default)]
    size: u64,
}

/// User and group uids come from the same generator, so the kind has to be
/// part of the name to keep a user and a group from sharing a counter.
fn owner_name(owner: &NamespaceOwner) -> Result<String> {
    let (kind, uid) = match owner {
        NamespaceOwner::User(uid) => ("user", uid),
        NamespaceOwner::Group(uid) => ("group", uid),
    };
    validate_owner_uid(uid.as_str())?;
    Ok(format!("{kind}-{uid}"))
}

fn charges_collection(sha256_hex: &str) -> Result<Collection> {
    validate_sha256(sha256_hex)?;
    Ok(Collection::new_owned(format!("artifacts/quota/charges/{sha256_hex}")))
}

/// Bytes charged to `owner`, reservations of publishes still running
/// included.
///
/// # Errors
///
/// An invalid owner uid, a failed read, or a record that doesn't decrypt.
pub async fn used_bytes(backend: &dyn Backend, cipher: &Cipher, owner: &NamespaceOwner) -> Result<u64> {
    let (usage, _etag) = USAGE
        .get_or_default::<Usage>(backend, cipher, &owner_name(owner)?)
        .await?;
    Ok(usage.used_bytes)
}

pub(crate) async fn is_charged(
    backend: &dyn Backend,
    cipher: &Cipher,
    owner: &NamespaceOwner,
    sha256_hex: &str,
) -> Result<bool> {
    let (charge, _etag) = charges_collection(sha256_hex)?
        .get::<Charge>(backend, cipher, &owner_name(owner)?)
        .await?;
    Ok(charge.is_some())
}

/// Adds `bytes` to `owner`'s usage unless that would pass `quota_bytes`.
///
/// # Errors
///
/// [`Refused::QuotaExceeded`], with nothing written; or a storage failure.
pub(crate) async fn reserve(
    backend: &dyn Backend,
    cipher: &Cipher,
    owner: &NamespaceOwner,
    bytes: u64,
    quota_bytes: u64,
) -> Result<()> {
    if bytes == 0 {
        return Ok(());
    }
    USAGE
        .update(backend, cipher, &owner_name(owner)?, |usage: &mut Usage| {
            match usage
                .used_bytes
                .checked_add(bytes)
                .filter(|after| *after <= quota_bytes)
            {
                Some(after) => usage.used_bytes = after,
                None => {
                    return Err(Refused::QuotaExceeded {
                        used_bytes: usage.used_bytes,
                        needed_bytes: bytes,
                        quota_bytes,
                    }
                    .into());
                }
            }
            Ok(Update::Write)
        })
        .await?;
    Ok(())
}

/// Gives back `bytes` that [`reserve`] counted and no charge took.
pub(crate) async fn release(backend: &dyn Backend, cipher: &Cipher, owner: &NamespaceOwner, bytes: u64) -> Result<()> {
    if bytes == 0 {
        return Ok(());
    }
    USAGE
        .update(backend, cipher, &owner_name(owner)?, |usage: &mut Usage| {
            usage.used_bytes = usage.used_bytes.saturating_sub(bytes);
            Ok(Update::Write)
        })
        .await?;
    Ok(())
}

/// Records that `owner` paid for this blob, create-only. `false` if a charge
/// was already there, in which case the bytes reserved for it are owed back.
pub(crate) async fn charge(
    backend: &dyn Backend,
    cipher: &Cipher,
    owner: &NamespaceOwner,
    sha256_hex: &str,
    size: u64,
) -> Result<bool> {
    let written = charges_collection(sha256_hex)?
        .put(backend, cipher, &owner_name(owner)?, &Charge { size }, None)
        .await?;
    Ok(written == Cas::Ok)
}

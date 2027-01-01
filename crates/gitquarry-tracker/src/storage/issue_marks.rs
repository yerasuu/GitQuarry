//! Which issues of a repo may have been made confidential after somebody read
//! them as public, for whoever keeps issues in memory: a mark made by another
//! process on the bucket drops nothing from this one's.
//!
//! One object per issue, whose name says it all, so that asking is one listing
//! of names. It goes in before the issue is written and never comes out: it
//! only says that the issue has to be read again, and taking it out could undo
//! the one of a mark being made at that moment.
//!
//! `gitquarry restore` writes issues without this crate and announces the
//! confidential ones itself (`gitquarry_core::backup::restore_issues`), under this same
//! name.

use crate::storage::REPOS_PREFIX;
use anyhow::Result;
use gitquarry_wire::Uid;
use s3db::{Backend, Collection};
use s3db_crypto::Cipher;
use serde::Serialize;
use std::collections::BTreeSet;

#[derive(Serialize)]
struct Announcement {}

/// Under the issue index's prefix, which core takes as derived: it goes with the
/// repo, and neither a backup nor a fork carries it.
fn collection(uid: &Uid) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/issue-index/marked")).without_history()
}

/// To be called before `number` is stored as confidential over a version that
/// may be public, and the issue not written if it fails.
///
/// # Errors
///
/// The bucket failed.
pub(super) async fn announce(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, number: u64) -> Result<()> {
    // A conflict means that an earlier mark announced it.
    let _ = collection(uid)
        .put(backend, cipher, &number.to_string(), &Announcement {}, None)
        .await?;
    Ok(())
}

/// Every issue that was public once and has been confidential since, and maybe
/// some that never got to be. One filed as confidential is only here once it is
/// edited or restored.
///
/// # Errors
///
/// The bucket can't be listed.
pub async fn announced(backend: &dyn Backend, uid: &Uid) -> Result<BTreeSet<u64>> {
    let names = collection(uid).list_names(backend).await?;
    Ok(names.iter().filter_map(|name| name.parse().ok()).collect())
}

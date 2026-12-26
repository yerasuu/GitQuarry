//! Data migration 3: records the reader floor on a bucket that already holds
//! a `Visibility::Unlisted` repo.
//!
//! Builds of the 0.7.0 cycle stored `Unlisted` without raising any floor,
//! since the floor didn't exist yet; every later `Unlisted` write raises it itself
//! (`storage::settings::put_repo_config`). This pass covers what they left.
//!
//! Raising the floor at startup is safe here although it is not in general
//! (see the module docs of [`super`]): no binary that enforces the floor is
//! below revision 3, so nothing that runs today is shut out, and 0.6.1
//! itself ignores the field and keeps serving during a rolling update.
//!
//! Idempotent: a bucket already at the floor is left alone, and
//! [`super::raise_reader_floor`] keeps the maximum.

use super::{Mode, Outcome, READER_FLOOR};
use crate::crypto::Cipher;
use crate::storage::entities::Visibility;
use crate::storage::{Backend, remote, settings};
use anyhow::Result;
use std::sync::Arc;

pub async fn run(backend: &Arc<dyn Backend>, cipher: &Arc<Cipher>, mode: Mode) -> Result<Outcome> {
    if super::stored_version(backend.as_ref(), cipher).await?.min_reader >= READER_FLOOR {
        return Ok(Outcome::clean());
    }
    let uids = remote::list_repo_paths(backend.as_ref()).await?;
    let names = uids.iter().map(ToString::to_string).collect();
    // One with no config has no visibility an older reader could fail to decode.
    let (visibilities, unreadable) = super::read_every(names, |uid| async move {
        let found = settings::find_repo_config(backend.as_ref(), &uid, cipher).await?;
        Ok(found.map_or((None, None), |(config, etag)| (Some(config.visibility), Some(etag))))
    })
    .await;
    let unlisted = visibilities
        .iter()
        .filter(|visibility| **visibility == Visibility::Unlisted)
        .count();
    if unlisted == 0 {
        // Any of those may be unlisted. With one that is, the floor below is all
        // there is to do for them too.
        let summary = match unreadable {
            0 => String::new(),
            _ => format!("{unreadable} repo config(s) can't be read, so whether they need the reader floor is unknown"),
        };
        return Ok(Outcome {
            summary,
            changed: 0,
            incomplete: unreadable,
        });
    }
    if mode == Mode::Apply {
        super::raise_reader_floor(backend.as_ref(), cipher, READER_FLOOR).await?;
    }
    Ok(Outcome {
        summary: format!("{unlisted} unlisted repo(s): reader floor set to data revision {READER_FLOOR}"),
        changed: 1,
        incomplete: 0,
    })
}

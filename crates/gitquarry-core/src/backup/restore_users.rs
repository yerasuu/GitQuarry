//! Restores a user's record without giving back what it had ended or spent by now.
//!
//! - [`User::session_epoch`]: a session cookie counts for seven days while it bears
//!   the epoch of its account. With the one of the backup, the sessions that a new
//!   password, or signing out everywhere, had ended since would be open again.
//! - [`User::totp_last_step`]: with the old one, a code that was just used would
//!   work again until it expires.

use crate::auth::entities::User;
use crate::backup::never_back::{self, Sealed, epoch_after};
use crate::backup::restore_avatars::{AvatarRestore, RestoredAvatar};
use crate::storage::{Cas, put_json};
use anyhow::{Context, Result, bail};
use gitquarry_auth_crypto::totp;

pub(super) fn is_user(live_key: &str) -> bool {
    never_back::is_record::<User>(live_key)
}

/// Moves `held` past what its account ended or spent since the backup, which only
/// the `live` record tells. If it is gone, can't be read or is of another account
/// that took the name, no session of the account counts, nor any code that may
/// have been used by now.
fn keep_ended(held: &mut User, live: Option<&User>) {
    let same = live.filter(|live| !held.uid.is_empty() && live.uid == held.uid);
    held.session_epoch = epoch_after(held.session_epoch, same.map(|live| live.session_epoch));
    let spent = same.map_or_else(totp::newest_usable_step, |live| live.totp_last_step);
    held.totp_last_step = held.totp_last_step.max(spent);
}

/// Restores the user record at `live_key` ([`is_user`]), with an avatar that is
/// there, or under a dry run only says what would become of it. Adds to `avatars`
/// and `failures` as [`AvatarRestore::bring_back`] does, and to `avatars` also one
/// that the record had to give up.
///
/// # Errors
///
/// The backup's record can't be read, the live bucket failed, or the live record
/// kept changing. The record wasn't restored then.
pub(super) async fn restore(
    images: &AvatarRestore<'_>,
    live_key: &str,
    avatars: &mut Vec<RestoredAvatar>,
    failures: &mut Vec<String>,
) -> Result<()> {
    let backup = Sealed {
        backend: images.backup,
        cipher: images.snapshot_cipher,
    };
    let live = Sealed {
        backend: images.live,
        cipher: images.live_cipher,
    };
    let held: User = never_back::read(backup, &format!("{}{live_key}", images.snapshot_prefix)).await?;
    let has_image = images.bring_back(&held, avatars, failures).await?;
    for _ in 0..3 {
        // Judged again at each etag: the sessions may be ended while this runs.
        let (now, etag) = never_back::live_copy::<User>(live, live_key).await?;
        let mut restored = held.clone();
        keep_ended(&mut restored, now.as_ref());
        let outcome = if has_image {
            None
        } else {
            Some(images.take_live(&mut restored, now.as_ref()).await?)
        };
        if !images.dry_run {
            let written = put_json(live.backend, live_key, &restored, etag.as_deref(), live.cipher)
                .await
                .context("writing the live user")?;
            if written == Cas::Conflict {
                continue;
            }
        }
        avatars.extend(outcome.map(|outcome| RestoredAvatar {
            username: held.username,
            outcome,
        }));
        return Ok(());
    }
    bail!("too many write conflicts restoring it (gave up after 3 attempts)")
}

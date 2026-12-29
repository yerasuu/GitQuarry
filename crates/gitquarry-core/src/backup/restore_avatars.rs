//! The avatar image a restored user record names.
//!
//! A snapshot captures the records (`Class::Entities`) and never the images
//! (`Class::Avatars`), and an upload deletes the image it replaces. The record of
//! a user who changed their avatar since the snapshot would come back naming an
//! image that is gone, and nothing would name the one they have now, which
//! `gitquarry fsck --apply` then deletes. So [`super::snapshot::restore`] runs
//! each user record through [`AvatarRestore`].

use crate::auth::entities::User;
use crate::backup::authenticate;
use crate::backup::restore_blobs::stored;
use crate::crypto::Cipher;
use crate::migrations;
use crate::storage::{Backend, Cas, get_json, put_json};
use anyhow::{Context, Result, bail};
use gitquarry_wire::without_contents;

const USERS: &str = ".conf/users/";
const AVATARS: &str = "avatars/";

/// A user whose avatar in the snapshot was no longer in the live bucket.
#[derive(Debug)]
pub struct RestoredAvatar {
    pub username: String,
    pub outcome: AvatarOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AvatarOutcome {
    /// The snapshot's image was copied back from the replica beside it.
    FromReplica,
    /// The replica doesn't have it either: the user keeps the avatar they have now.
    KeptLive,
    /// Nor do they have one now, so the record comes back without an avatar.
    Removed,
}

/// Whether `live_key` holds a user's record, and not the collection's own
/// bookkeeping (`.deleted/`).
pub(super) fn is_user(live_key: &str) -> bool {
    live_key
        .strip_prefix(USERS)
        .and_then(|name| name.strip_suffix(".json"))
        .is_some_and(|name| !name.contains('/'))
}

/// One restore's pass over the avatars its user records name.
pub(super) struct AvatarRestore<'a> {
    pub(super) backup: &'a dyn Backend,
    /// Where the snapshot's own copies hang, with the trailing `/`.
    pub(super) snapshot_prefix: &'a str,
    pub(super) snapshot_cipher: &'a Cipher,
    pub(super) live: &'a dyn Backend,
    /// Also what opens the replica's images, which are the live bucket's own
    /// ciphertext at the same keys.
    pub(super) live_cipher: &'a Cipher,
    pub(super) dry_run: bool,
}

impl AvatarRestore<'_> {
    /// Sees to it that the user record at `live_key` ([`is_user`]) comes back
    /// with an avatar that is there. `true` if that took restoring the record
    /// here, `false` if the caller has to restore it as any other object.
    ///
    /// Adds to `report` each avatar that was gone, and to `failures` a
    /// `key: error` line for an image the replica holds but that can't be used;
    /// the record is then restored as if the replica lacked it.
    ///
    /// # Errors
    ///
    /// The live bucket failed, or the live record kept changing. The record
    /// wasn't restored then.
    pub(super) async fn restore_user(
        &self,
        live_key: &str,
        report: &mut Vec<RestoredAvatar>,
        failures: &mut Vec<String>,
    ) -> Result<bool> {
        let record_key = format!("{}{live_key}", self.snapshot_prefix);
        // One that can't be read says nothing about an avatar. Restoring it as any
        // other object reports it if it is damaged.
        let Ok((held, Some(_etag))) = get_json::<User>(self.backup, &record_key, self.snapshot_cipher).await else {
            return Ok(false);
        };
        if held.avatar_content_type.is_none() {
            return Ok(false);
        }
        let image = image_key(&held);
        // A snapshot that does hold the images restores this one itself, later on.
        if stored(self.live, &image).await? || stored(self.backup, &format!("{}{image}", self.snapshot_prefix)).await? {
            return Ok(false);
        }
        match self.copy_from_replica(&image).await {
            Ok(true) => {
                report.push(RestoredAvatar {
                    username: held.username,
                    outcome: AvatarOutcome::FromReplica,
                });
                return Ok(false);
            }
            Ok(false) => {}
            Err(e) => failures.push(format!("{image}: {}", without_contents(&e))),
        }
        let username = held.username.clone();
        let outcome = self.restore_with_live_avatar(live_key, held).await?;
        report.push(RestoredAvatar { username, outcome });
        Ok(true)
    }

    /// `false` if the replica doesn't hold it. The live bucket gets the image
    /// before the record that names it, so a restore cut short breaks no avatar.
    async fn copy_from_replica(&self, image: &str) -> Result<bool> {
        let (sealed, etag) = self
            .backup
            .get(image)
            .await
            .context("reading the replica's avatar image")?;
        if etag.is_none() {
            return Ok(false);
        }
        authenticate::bytes(self.live_cipher, image, &sealed).await?;
        if self.dry_run {
            return Ok(true);
        }
        if Cipher::is_stream_sealed(&sealed) {
            migrations::raise_reader_floor(self.live, self.live_cipher, migrations::STREAM_READER_FLOOR).await?;
        }
        // A `Conflict` is another restore that brought the same image back.
        let _ = self
            .live
            .put_cas(image, sealed, None)
            .await
            .context("writing the live avatar image")?;
        Ok(true)
    }

    async fn restore_with_live_avatar(&self, live_key: &str, mut held: User) -> Result<AvatarOutcome> {
        for _ in 0..3 {
            let (current, etag) = get_json::<User>(self.live, live_key, self.live_cipher)
                .await
                .context("reading the live user, whose avatar the restored one would keep")?;
            let outcome = if current.avatar_content_type.is_some() && stored(self.live, &image_key(&current)).await? {
                held.avatar_content_type = current.avatar_content_type;
                held.avatar_object = current.avatar_object;
                AvatarOutcome::KeptLive
            } else {
                held.avatar_content_type = None;
                held.avatar_object = None;
                AvatarOutcome::Removed
            };
            if self.dry_run {
                return Ok(outcome);
            }
            // At the etag just judged: an avatar uploaded meanwhile is judged again.
            let written = put_json(self.live, live_key, &held, etag.as_deref(), self.live_cipher)
                .await
                .context("writing the live user")?;
            if written == Cas::Ok {
                return Ok(outcome);
            }
        }
        bail!("too many write conflicts restoring it (gave up after 3 attempts)")
    }
}

fn image_key(user: &User) -> String {
    format!("{AVATARS}{}", user.avatar_object_name())
}

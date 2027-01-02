//! The avatar image a restored user record names.
//!
//! A snapshot captures the records (`Class::Entities`) and never the images
//! (`Class::Avatars`), and an upload deletes the image it replaces. The record of
//! a user who changed their avatar since the snapshot would come back naming an
//! image that is gone, and nothing would name the one they have now, which
//! `gitquarry fsck --apply` then deletes. So [`super::restore_accounts`] runs
//! each record through [`AvatarRestore`].

use crate::auth::entities::User;
use crate::backup::authenticate;
use crate::backup::restore_blobs::stored;
use crate::crypto::Cipher;
use crate::migrations;
use crate::storage::Backend;
use anyhow::{Context, Result};
use gitquarry_wire::without_contents;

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
    /// Whether the avatar `held` names is there for it to come back with, once it
    /// has been copied from the replica if need be. `false` if the record has to
    /// take another ([`Self::take_live`]).
    ///
    /// Adds to `report` one that came from the replica, and to `failures` a
    /// `key: error` line for an image the replica holds but that can't be used,
    /// which is then as good as not there.
    ///
    /// # Errors
    ///
    /// A bucket couldn't be asked for the image.
    pub(super) async fn bring_back(
        &self,
        held: &User,
        report: &mut Vec<RestoredAvatar>,
        failures: &mut Vec<String>,
    ) -> Result<bool> {
        if held.avatar_content_type.is_none() {
            return Ok(true);
        }
        let image = image_key(held);
        // A snapshot that does hold the images restores this one itself, later on.
        if stored(self.live, &image).await? || stored(self.backup, &format!("{}{image}", self.snapshot_prefix)).await? {
            return Ok(true);
        }
        match self.copy_from_replica(&image).await {
            Ok(true) => {
                report.push(RestoredAvatar {
                    username: held.username.clone(),
                    outcome: AvatarOutcome::FromReplica,
                });
                return Ok(true);
            }
            Ok(false) => {}
            Err(e) => failures.push(format!("{image}: {}", without_contents(&e))),
        }
        Ok(false)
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

    /// Gives `held` the avatar of the `live` record it replaces, or none.
    ///
    /// # Errors
    ///
    /// The bucket couldn't be asked for the image.
    pub(super) async fn take_live(&self, held: &mut User, live: Option<&User>) -> Result<AvatarOutcome> {
        if let Some(live) = live.filter(|live| live.avatar_content_type.is_some())
            && stored(self.live, &image_key(live)).await?
        {
            held.avatar_content_type.clone_from(&live.avatar_content_type);
            held.avatar_object.clone_from(&live.avatar_object);
            return Ok(AvatarOutcome::KeptLive);
        }
        held.avatar_content_type = None;
        held.avatar_object = None;
        Ok(AvatarOutcome::Removed)
    }
}

fn image_key(user: &User) -> String {
    format!("{AVATARS}{}", user.avatar_object_name())
}

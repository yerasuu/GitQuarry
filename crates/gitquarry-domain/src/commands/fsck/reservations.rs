//! Users and groups that lost the reservation of their name, or of an email or
//! ssh key of theirs. Nothing else shows it until another account takes the
//! value, or the owner can't log in by it.

use anyhow::Result;
use gitquarry_core::auth::access::{self, ReservationCheck, Reserved, Restored};
use gitquarry_core::backup::replica_mark;
use gitquarry_core::config::BucketConfig;
use gitquarry_core::crypto::{Cipher, bootstrap};
use gitquarry_core::migrations;
use gitquarry_core::storage::Backend;
use gitquarry_wire::without_contents;
use tracing::{info, warn};

#[derive(Default)]
pub(super) struct LostReservations {
    check: ReservationCheck,
    /// `None` in a bucket with no users or groups, which may have no key yet.
    cipher: Option<Cipher>,
}

impl LostReservations {
    /// # Errors
    ///
    /// The bucket couldn't be opened or listed.
    pub(super) async fn find(backend: &dyn Backend, bucket: &BucketConfig) -> Result<Self> {
        if access::list_usernames(backend).await?.is_empty() && access::list_group_names(backend).await?.is_empty() {
            return Ok(LostReservations::default());
        }
        let cipher = bootstrap::open_cipher(backend, bucket.passphrase.expose()).await?;
        migrations::ensure_readable(backend, &cipher).await?;
        Ok(LostReservations {
            check: access::check_reservations(backend, &cipher).await?,
            cipher: Some(cipher),
        })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.none_lost() && self.check.contested.is_empty() && self.check.unreadable.is_empty()
    }

    pub(super) fn none_lost(&self) -> bool {
        self.check.lost.is_empty()
    }

    pub(super) fn report(&self) {
        let ReservationCheck {
            lost,
            contested,
            unreadable,
            ..
        } = &self.check;
        if !lost.is_empty() {
            warn!("no longer reserved for whom they belong to, so another account could take them:");
            for reservation in lost {
                warn!("  - {reservation}");
            }
        }
        if !contested.is_empty() {
            warn!("held by more than one, never changed here (take each off all but its owner by hand):");
            for shared in contested {
                warn!("  - {}: {}", shared.what, shared.holders.join(", "));
            }
        }
        if !unreadable.is_empty() {
            warn!("couldn't be read, so the check of names, emails and keys may lack some:");
            for record in unreadable {
                warn!("  - {record}");
            }
        }
    }

    /// Makes the lost ones again, and returns how many were left as they were.
    ///
    /// # Errors
    ///
    /// It couldn't be told whether the bucket is a replica; nothing is written.
    pub(super) async fn restore(&self, backend: &dyn Backend) -> Result<usize> {
        let Some(cipher) = self.cipher.as_ref().filter(|_| !self.none_lost()) else {
            return Ok(0);
        };
        if replica_mark::is_replica(backend).await? {
            warn!(
                "this bucket is a backup's replica ({} is there): no reservation is restored in it",
                replica_mark::KEY
            );
            return Ok(self.check.lost.len());
        }
        let mut restored = 0;
        let mut left = 0;
        for reservation in &self.check.lost {
            if self.check.unreadable_user && reservation.reserved != Reserved::Namespace {
                warn!("{reservation} wasn't reserved: a user's record can't be read, and it may be theirs");
                left += 1;
                continue;
            }
            match access::restore_reservation(backend, cipher, reservation).await {
                Ok(Restored::Done) => restored += 1,
                Ok(Restored::Changed) => info!("{reservation} changed just now, so nothing was reserved"),
                Ok(Restored::Taken) => {
                    warn!("{reservation} wasn't reserved: somebody else has it now; run fsck again to see who");
                    left += 1;
                }
                Err(e) => {
                    warn!("{reservation} couldn't be reserved: {}", without_contents(&e));
                    left += 1;
                }
            }
        }
        if restored > 0 {
            info!("gitquarry: {restored} reservation(s) restored.");
        }
        Ok(left)
    }
}

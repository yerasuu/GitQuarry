//! Restores the accounts and groups without giving any of them back what it has
//! lost by now (see #1601).
//!
//! - One that was deleted stays deleted. Only if the bucket has no account at all,
//!   which no deletion leaves behind, were they lost: they come back with their
//!   uid, which their repos name, but with no way in and no rights, since
//!   nothing tells which had been revoked.
//! - The ways in (password, two-factor setup, keys and emails) stay as they are
//!   now, so their indexes stay true too.
//! - Of the rights, it gets what both the backup and the live record give.
//! - [`User::session_epoch`]: a session cookie counts for seven days while it bears
//!   the epoch of its account. With the one of the backup, the sessions that a new
//!   password, or signing out everywhere, had ended since would be open again.
//! - [`User::totp_last_step`]: with the old one, a code that was just used would
//!   work again until it expires.

use crate::auth::access;
use crate::auth::entities::{GpgKeyEntry, Group, Permission, User};
use crate::backup::never_back::{self, Sealed, epoch_after};
use crate::backup::restore_avatars::{AvatarRestore, RestoredAvatar};
use crate::storage::uid::Uid;
use crate::storage::{Cas, put_json};
use anyhow::{Context, Result, bail};
use gitquarry_auth_crypto::totp;
use s3db::Entity;
use std::collections::{BTreeMap, HashMap};
use std::fmt;

/// An account or group that doesn't come back as the backup has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoredAccount {
    pub kind: AccountKind,
    pub name: String,
    pub outcome: AccountOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountKind {
    User,
    Group,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountOutcome {
    /// The live bucket doesn't have it, so it was deleted: not restored.
    StaysDeleted,
    /// Its name is another one's now, which stays as it is: not restored.
    NameTaken,
    /// Its live record is lost, and with it what had been revoked: restored without
    /// any way in, right or member.
    Disabled,
    /// Restored, but for these, which are stricter or newer now.
    Kept(Vec<Kept>),
}

/// What of an account or group stays as it is now, or gets the lower of both values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kept {
    Password,
    TwoFactor,
    SshKeys,
    GpgKeys,
    Emails,
    Administrator,
    Moderator,
    Permissions,
    Members,
    Parent,
    Quota,
    PrivateFavorites,
    Unvouched,
}

impl fmt::Display for Kept {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Kept::Password => "password",
            Kept::TwoFactor => "two-factor setup",
            Kept::SshKeys => "ssh keys",
            Kept::GpgKeys => "GPG keys",
            Kept::Emails => "emails",
            Kept::Administrator => "no longer an administrator",
            Kept::Moderator => "no longer a federation moderator",
            Kept::Permissions => "fewer repo permissions",
            Kept::Members => "fewer members or lower roles",
            Kept::Parent => "parent group",
            Kept::Quota => "storage quota",
            Kept::PrivateFavorites => "private favorites",
            Kept::Unvouched => "no longer vouched for",
        })
    }
}

/// What there is of an account or group now.
enum Now<T> {
    /// No record, in a bucket that has accounts.
    Deleted,
    /// No record that can be read, or none of any account.
    Lost,
    Other,
    Same(Box<T>),
}

fn now<T>(held: &Uid, live: Option<T>, is_there: bool, all_lost: bool, uid: impl Fn(&T) -> &Uid) -> Now<T> {
    match live {
        Some(live) if !held.is_empty() && uid(&live) == held => Now::Same(Box::new(live)),
        Some(_) => Now::Other,
        None if is_there || all_lost => Now::Lost,
        None => Now::Deleted,
    }
}

/// The lower of two limits, where `None` is no limit.
fn lowest(one: Option<u64>, other: Option<u64>) -> Option<u64> {
    one.into_iter().chain(other).min()
}

/// Without any way in, right or session.
fn disabled(held: &User) -> User {
    User {
        email: None,
        secondary_emails: Default::default(),
        pubkeys: Vec::new(),
        gpg_keys: Vec::new(),
        repos: BTreeMap::new(),
        default_permission: None,
        password_hash: None,
        is_admin: false,
        is_federation_moderator: false,
        favorites_public: false,
        totp_secret: None,
        totp_enabled: false,
        totp_recovery_codes: Vec::new(),
        vouched_since: None,
        session_epoch: epoch_after(held.session_epoch, None),
        totp_last_step: held.totp_last_step.max(totp::newest_usable_step()),
        ..held.clone()
    }
}

fn fingerprints(keys: &[GpgKeyEntry]) -> impl Iterator<Item = &str> {
    keys.iter().map(|key| key.fingerprint.as_str())
}

fn settle_user(held: &User, live: &User) -> (User, Vec<Kept>) {
    let mut repos = held.repos.clone();
    repos.retain(|repo, permission| match live.repos.get(repo) {
        Some(now) => {
            *permission = (*permission).min(*now);
            true
        }
        None => false,
    });
    let vouched_since = match (&held.vouched_since, &live.vouched_since) {
        // The later one vouches for less.
        (Some(held), Some(live)) => Some(held.max(live).clone()),
        _ => None,
    };
    let restored = User {
        email: live.email.clone(),
        secondary_emails: live.secondary_emails.clone(),
        pubkeys: live.pubkeys.clone(),
        gpg_keys: live.gpg_keys.clone(),
        password_hash: live.password_hash.clone(),
        totp_secret: live.totp_secret.clone(),
        totp_enabled: live.totp_enabled,
        totp_recovery_codes: live.totp_recovery_codes.clone(),
        repos,
        default_permission: held.default_permission.min(live.default_permission),
        is_admin: held.is_admin && live.is_admin,
        is_federation_moderator: held.is_federation_moderator && live.is_federation_moderator,
        favorites_public: held.favorites_public && live.favorites_public,
        storage_quota_bytes: lowest(held.storage_quota_bytes, live.storage_quota_bytes),
        vouched_since,
        session_epoch: epoch_after(held.session_epoch, Some(live.session_epoch)),
        totp_last_step: held.totp_last_step.max(live.totp_last_step),
        ..held.clone()
    };
    let two_factor = |user: &User| {
        let codes = user.totp_recovery_codes.clone();
        (user.totp_secret.clone(), user.totp_enabled, codes)
    };
    let kept = [
        (Kept::Password, restored.password_hash != held.password_hash),
        (Kept::TwoFactor, two_factor(&restored) != two_factor(held)),
        (Kept::SshKeys, restored.pubkeys != held.pubkeys),
        (
            Kept::GpgKeys,
            !fingerprints(&restored.gpg_keys).eq(fingerprints(&held.gpg_keys)),
        ),
        (
            Kept::Emails,
            restored.email != held.email || restored.secondary_emails != held.secondary_emails,
        ),
        (Kept::Administrator, restored.is_admin != held.is_admin),
        (
            Kept::Moderator,
            restored.is_federation_moderator != held.is_federation_moderator,
        ),
        (
            Kept::Permissions,
            restored.repos != held.repos || restored.default_permission != held.default_permission,
        ),
        (Kept::Quota, restored.storage_quota_bytes != held.storage_quota_bytes),
        (
            Kept::PrivateFavorites,
            restored.favorites_public != held.favorites_public,
        ),
        (Kept::Unvouched, restored.vouched_since != held.vouched_since),
    ];
    (restored, told(kept))
}

fn told(kept: impl IntoIterator<Item = (Kept, bool)>) -> Vec<Kept> {
    kept.into_iter().filter_map(|(kept, is)| is.then_some(kept)).collect()
}

fn settle_group(held: &Group, live: &Group) -> (Group, Vec<Kept>) {
    let before = held.effective_members();
    let members: BTreeMap<Uid, Permission> = before
        .iter()
        .filter_map(|(user, role)| Some((user.clone(), live.role_of(user)?.min(*role))))
        .collect();
    let legacy_teams: Vec<_> = held
        .legacy_teams
        .iter()
        .filter(|team| team.repos.is_some() && live.legacy_teams.contains(team))
        .cloned()
        .collect();
    let of_some_repos = held.legacy_teams.iter().filter(|team| team.repos.is_some()).count();
    let restored = Group {
        storage_quota_bytes: lowest(held.storage_quota_bytes, live.storage_quota_bytes),
        legacy_owners: Default::default(),
        // Whoever is in the parent is in this one too.
        parent: live.parent.clone(),
        ..held.clone()
    };
    let kept = told([
        (Kept::Members, members != before || legacy_teams.len() != of_some_repos),
        (Kept::Quota, restored.storage_quota_bytes != held.storage_quota_bytes),
        (Kept::Parent, restored.parent != held.parent),
    ]);
    let restored = Group {
        members,
        legacy_teams,
        ..restored
    };
    (restored, kept)
}

fn memberless(held: &Group) -> Group {
    Group {
        members: BTreeMap::new(),
        legacy_owners: Default::default(),
        legacy_teams: Vec::new(),
        ..held.clone()
    }
}

/// One restore's pass over the accounts and groups.
pub(super) struct AccountRestore<'a> {
    /// Which copy of the records to restore, and over what.
    images: &'a AvatarRestore<'a>,
    /// Those that the live bucket had when the restore began.
    live_names: Vec<String>,
    /// Whether each user restored administers the instance.
    settled: HashMap<String, bool>,
    /// Whether the backup holds any user.
    any_held: bool,
}

/// What became of the object at a key that [`AccountRestore`] takes.
pub(super) enum Settled {
    /// Restored, or it would be.
    Restored,
    /// The live bucket stays as it is.
    Kept,
}

impl<'a> AccountRestore<'a> {
    /// # Errors
    ///
    /// The live accounts can't be listed.
    pub(super) async fn new(images: &'a AvatarRestore<'a>) -> Result<Self> {
        Ok(AccountRestore {
            images,
            live_names: access::list_usernames(images.live)
                .await
                .context("listing the live accounts")?,
            settled: HashMap::new(),
            any_held: false,
        })
    }

    fn live(&self) -> Sealed<'a> {
        Sealed {
            backend: self.images.live,
            cipher: self.images.live_cipher,
        }
    }

    fn backup(&self) -> Sealed<'a> {
        Sealed {
            backend: self.images.backup,
            cipher: self.images.snapshot_cipher,
        }
    }

    /// Whether the live bucket has no account at all, which no deletion leaves behind.
    pub(super) fn all_lost(&self) -> bool {
        self.live_names.is_empty()
    }

    pub(super) fn is_user(live_key: &str) -> bool {
        never_back::is_record::<User>(live_key)
    }

    pub(super) fn is_group(live_key: &str) -> bool {
        never_back::is_record::<Group>(live_key)
    }

    /// Restores the user record at `live_key` ([`Self::is_user`]), with an avatar that
    /// is there, or under a dry run only says what would become of it. Adds to
    /// `avatars` and `failures` as [`AvatarRestore::bring_back`] does, and to `avatars`
    /// also one that the record had to give up; and to `accounts` unless it comes
    /// back as it was.
    ///
    /// # Errors
    ///
    /// The backup's record can't be read, the live bucket failed, or the live record
    /// kept changing. The record wasn't restored then.
    pub(super) async fn restore_user(
        &mut self,
        live_key: &str,
        accounts: &mut Vec<RestoredAccount>,
        avatars: &mut Vec<RestoredAvatar>,
        failures: &mut Vec<String>,
    ) -> Result<Settled> {
        self.any_held = true;
        let (images, live) = (self.images, self.live());
        let held: User = never_back::read(self.backup(), &format!("{}{live_key}", images.snapshot_prefix)).await?;
        let mut tell = |outcome| {
            accounts.push(RestoredAccount {
                kind: AccountKind::User,
                name: held.username.clone(),
                outcome,
            });
        };
        let mut has_image = None;
        for _ in 0..3 {
            // Judged again at each etag: something may be revoked while this runs.
            let (current, etag) = never_back::live_copy::<User>(live, live_key).await?;
            let found = now(&held.uid, current, etag.is_some(), self.all_lost(), |user| &user.uid);
            let (mut restored, same, outcome) = match found {
                Now::Deleted => {
                    tell(AccountOutcome::StaysDeleted);
                    return Ok(Settled::Kept);
                }
                Now::Other => {
                    tell(AccountOutcome::NameTaken);
                    return Ok(Settled::Kept);
                }
                Now::Lost => (disabled(&held), None, Some(AccountOutcome::Disabled)),
                Now::Same(now) => {
                    let (restored, kept) = settle_user(&held, &now);
                    let outcome = (!kept.is_empty()).then_some(AccountOutcome::Kept(kept));
                    (restored, Some(now), outcome)
                }
            };
            if has_image.is_none() {
                has_image = Some(images.bring_back(&held, avatars, failures).await?);
            }
            let avatar = if has_image == Some(true) {
                None
            } else {
                Some(images.take_live(&mut restored, same.as_deref()).await?)
            };
            if !images.dry_run {
                let written = put_json(live.backend, live_key, &restored, etag.as_deref(), live.cipher)
                    .await
                    .context("writing the live user")?;
                if written == Cas::Conflict {
                    continue;
                }
            }
            outcome.map(&mut tell);
            self.settled.insert(held.username.clone(), restored.is_admin);
            avatars.extend(avatar.map(|outcome| RestoredAvatar {
                username: held.username,
                outcome,
            }));
            return Ok(Settled::Restored);
        }
        bail!("too many write conflicts restoring it (gave up after 3 attempts)")
    }

    /// As [`Self::restore_user`], for the group record at `live_key`
    /// ([`Self::is_group`]).
    ///
    /// # Errors
    ///
    /// As [`Self::restore_user`].
    pub(super) async fn restore_group(&self, live_key: &str, accounts: &mut Vec<RestoredAccount>) -> Result<Settled> {
        let live = self.live();
        let key = format!("{}{live_key}", self.images.snapshot_prefix);
        let held: Group = never_back::read(self.backup(), &key).await?;
        let told = |outcome| RestoredAccount {
            kind: AccountKind::Group,
            name: held.name.clone(),
            outcome,
        };
        for _ in 0..3 {
            let (current, etag) = never_back::live_copy::<Group>(live, live_key).await?;
            let found = now(&held.uid, current, etag.is_some(), self.all_lost(), |group| &group.uid);
            let (restored, outcome) = match found {
                Now::Deleted => {
                    accounts.push(told(AccountOutcome::StaysDeleted));
                    return Ok(Settled::Kept);
                }
                Now::Other => {
                    accounts.push(told(AccountOutcome::NameTaken));
                    return Ok(Settled::Kept);
                }
                Now::Lost => (memberless(&held), Some(AccountOutcome::Disabled)),
                Now::Same(now) => {
                    let (restored, kept) = settle_group(&held, &now);
                    (restored, (!kept.is_empty()).then_some(AccountOutcome::Kept(kept)))
                }
            };
            if !self.images.dry_run {
                let written = put_json(live.backend, live_key, &restored, etag.as_deref(), live.cipher)
                    .await
                    .context("writing the live group")?;
                if written == Cas::Conflict {
                    continue;
                }
            }
            accounts.extend(outcome.map(told));
            return Ok(Settled::Restored);
        }
        bail!("too many write conflicts restoring it (gave up after 3 attempts)")
    }

    pub(super) fn restored_any_user(&self) -> bool {
        !self.settled.is_empty()
    }

    /// Whether the restore leaves the instance with nobody to administer it. Never
    /// said of a backup without users, which changes none.
    ///
    /// # Errors
    ///
    /// The live bucket failed. An account that can't be read administers nothing.
    pub(super) async fn leaves_no_administrator(&self) -> Result<bool> {
        if !self.any_held || self.settled.values().any(|is_admin| *is_admin) {
            return Ok(false);
        }
        for name in self.live_names.iter().filter(|name| !self.settled.contains_key(*name)) {
            let key = User::COLLECTION.key(name)?;
            let (user, _etag) = never_back::live_copy::<User>(self.live(), &key).await?;
            if user.is_some_and(|user| user.is_admin) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

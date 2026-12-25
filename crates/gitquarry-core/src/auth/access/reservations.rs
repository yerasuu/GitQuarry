//! Reservations that accounts and groups should hold and may have lost: up to
//! 0.7, adding a user or subgroup that already existed could delete the
//! existing one's. The name, address or key is then free for another account
//! to take, and until one does the owner can't log in by it.

use super::email::{EmailPointer, SECONDARY_EMAIL_INDEX, resolve_by_secondary_email};
use super::groups::list_group_names;
use super::namespace::{NamespaceReservation, namespace_index, namespace_reservation_key};
use super::pubkey::{PUBKEY_INDEX, UsernamePointer, resolve_by_email};
use super::username_claim;
use super::users::{get_user, list_usernames};
use crate::auth::entities::{Group, User, UserIndexes};
use crate::crypto::Cipher;
use crate::storage::{Backend, is_stored, settings};
use anyhow::Result;
use futures::stream::{self, StreamExt};
use gitquarry_wire::without_contents;
use s3db::Entity;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

const READS_AT_ONCE: usize = 16;

/// Whose a [`Reservation`] is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Holder {
    User(String),
    Group(String),
}

/// What is reserved. A key is given by its fingerprint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reserved {
    /// The holder's own name, in the namespace users and groups share.
    Namespace,
    Email(String),
    SecondaryEmail(String),
    Key(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reservation {
    pub holder: Holder,
    pub reserved: Reserved,
}

/// A name, address or key that more than one of them has in its record, so
/// whose it is can't be told from the bucket.
#[derive(Debug)]
pub struct Contested {
    pub what: String,
    pub holders: Vec<String>,
}

#[derive(Debug, Default)]
pub struct ReservationCheck {
    /// Missing, or in the hands of an account that doesn't have the value.
    pub lost: Vec<Reservation>,
    pub contested: Vec<Contested>,
    /// What couldn't be read, and why.
    pub unreadable: Vec<String>,
    /// Whether any of `unreadable` is a user's record: it may hold any of the
    /// lost addresses and keys, so those must not be restored.
    pub unreadable_user: bool,
}

/// What came of [`restore_reservation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restored {
    Done,
    /// The holder is gone, or no longer has the value. Nothing is reserved.
    Changed,
    /// Somebody else has it. Nothing is reserved.
    Taken,
}

impl fmt::Display for Holder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Holder::User(name) => write!(f, "user {name}"),
            Holder::Group(name) => write!(f, "group {name}"),
        }
    }
}

impl fmt::Display for Reservation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let holder = &self.holder;
        match &self.reserved {
            Reserved::Namespace => write!(f, "{holder}: its name"),
            Reserved::Email(email) => write!(f, "{holder}: email {email}"),
            Reserved::SecondaryEmail(email) => write!(f, "{holder}: additional email {email}"),
            Reserved::Key(fingerprint) => write!(f, "{holder}: key {fingerprint}"),
        }
    }
}

impl Holder {
    fn name(&self) -> &str {
        match self {
            Holder::User(name) | Holder::Group(name) => name,
        }
    }

    async fn exists(&self, backend: &dyn Backend) -> Result<bool> {
        let key = match self {
            Holder::User(name) => User::COLLECTION.key(name)?,
            Holder::Group(name) => Group::COLLECTION.key(name)?,
        };
        is_stored(backend, &key).await
    }

    /// Whether the other kind of holder exists under the same name.
    async fn has_namesake(&self, backend: &dyn Backend) -> Result<bool> {
        match self {
            Holder::User(name) => Holder::Group(name.clone()).exists(backend).await,
            // No username has a `/`, and one isn't a valid key for a user.
            Holder::Group(name) if name.contains('/') => Ok(false),
            Holder::Group(name) => Holder::User(name.clone()).exists(backend).await,
        }
    }
}

impl Reserved {
    fn is_in(&self, user: &User) -> bool {
        match self {
            Reserved::Namespace => true,
            Reserved::Email(email) => user.email.as_ref() == Some(email),
            Reserved::SecondaryEmail(email) => user.secondary_emails.contains(email),
            Reserved::Key(fingerprint) => user.fingerprints().any(|own| own == *fingerprint),
        }
    }
}

/// Whether every user and group holds the reservation of its name, and every
/// user those of their addresses and keys. Writes nothing.
///
/// # Errors
///
/// The users or groups couldn't be listed. A record or a reservation that
/// can't be read is reported instead.
pub async fn check_reservations(backend: &dyn Backend, cipher: &Cipher) -> Result<ReservationCheck> {
    let usernames = list_usernames(backend).await?;
    let groups = list_group_names(backend).await?;
    let mut check = ReservationCheck::default();
    let mut expected = Vec::with_capacity(usernames.len() + groups.len());
    let mut addresses: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
    let mut keys: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();

    let group_names: BTreeSet<&str> = groups.iter().map(String::as_str).collect();
    for name in &usernames {
        if group_names.contains(name.as_str()) {
            check.contested.push(Contested {
                what: format!("name {name}"),
                holders: vec![format!("user {name}"), format!("group {name}")],
            });
        }
    }
    let of_name = |holder| Reservation {
        holder,
        reserved: Reserved::Namespace,
    };
    let users: BTreeSet<&str> = usernames.iter().map(String::as_str).collect();
    expected.extend(
        usernames
            .iter()
            .filter(|name| !group_names.contains(name.as_str()))
            .map(|name| of_name(Holder::User(name.clone()))),
    );
    expected.extend(
        groups
            .iter()
            .filter(|name| !users.contains(name.as_str()))
            .map(|name| of_name(Holder::Group(name.clone()))),
    );

    let mut reads = stream::iter(&usernames)
        .map(|name| async move { (name, get_user(backend, cipher, name).await) })
        .buffered(READS_AT_ONCE);
    while let Some((name, read)) = reads.next().await {
        let user = match read {
            Ok((user, _etag)) => user,
            Err(e) => {
                check.unreadable.push(format!("user {name}: {}", without_contents(&e)));
                check.unreadable_user = true;
                continue;
            }
        };
        let Some(user) = user else { continue };
        let mut expect = |reserved| {
            expected.push(Reservation {
                holder: Holder::User(name.clone()),
                reserved,
            });
        };
        // A set, since one key may be there twice, under two comments.
        for fingerprint in user.fingerprints().collect::<BTreeSet<_>>() {
            keys.entry(fingerprint.clone()).or_default().insert(name);
            expect(Reserved::Key(fingerprint));
        }
        for email in user.secondary_emails {
            addresses.entry(email.clone()).or_default().insert(name);
            expect(Reserved::SecondaryEmail(email));
        }
        if let Some(email) = user.email {
            addresses.entry(email.clone()).or_default().insert(name);
            expect(Reserved::Email(email));
        }
    }

    for (kind, values) in [("email", &addresses), ("key", &keys)] {
        for (value, holders) in values.iter().filter(|(_, holders)| holders.len() > 1) {
            check.contested.push(Contested {
                what: format!("{kind} {value}"),
                holders: holders.iter().map(|name| format!("user {name}")).collect(),
            });
        }
    }
    expected.retain(|reservation| {
        let holders = match &reservation.reserved {
            Reserved::Namespace => None,
            Reserved::Email(email) | Reserved::SecondaryEmail(email) => addresses.get(email),
            Reserved::Key(fingerprint) => keys.get(fingerprint),
        };
        holders.is_none_or(|holders| holders.len() == 1)
    });

    let mut checks = stream::iter(expected)
        .map(|reservation| async move {
            let state = state_of(backend, cipher, &reservation).await;
            (reservation, state)
        })
        .buffered(READS_AT_ONCE);
    while let Some((reservation, state)) = checks.next().await {
        match state {
            Ok(State::Held) => {}
            Ok(State::Lost) => check.lost.push(reservation),
            Ok(State::HeldByRepo(uid)) => check.contested.push(Contested {
                what: format!("name {}", reservation.holder.name()),
                holders: vec![reservation.holder.to_string(), format!("repo {uid}")],
            }),
            Err(e) => check
                .unreadable
                .push(format!("{reservation}: {}", without_contents(&e))),
        }
    }
    Ok(check)
}

enum State {
    Held,
    Lost,
    HeldByRepo(String),
}

async fn state_of(backend: &dyn Backend, cipher: &Cipher, reservation: &Reservation) -> Result<State> {
    let Reservation { holder, reserved } = reservation;
    let name = holder.name();
    let held = match reserved {
        Reserved::Namespace => namespace_index(name)
            .resolve::<NamespaceReservation>(backend, cipher, name)
            .await?
            .0
            .is_some(),
        Reserved::Email(email) => {
            username_claim::is_claimed_by::<EmailPointer>(&User::EMAIL_INDEX, backend, cipher, email, name).await?
        }
        Reserved::SecondaryEmail(email) => {
            username_claim::is_claimed_by::<UsernamePointer>(&SECONDARY_EMAIL_INDEX, backend, cipher, email, name)
                .await?
        }
        Reserved::Key(fingerprint) => {
            username_claim::is_claimed_by::<UsernamePointer>(&PUBKEY_INDEX, backend, cipher, fingerprint, name).await?
        }
    };
    // Whoever deletes an account or takes a value off it changes the record
    // first, so one read before that shows as lost what was only released.
    if held || !still_has(backend, cipher, reservation).await? {
        return Ok(State::Held);
    }
    if *reserved == Reserved::Namespace
        && let Some(uid) = settings::repo_name_claim(backend, cipher, name).await?
    {
        return Ok(State::HeldByRepo(uid.to_string()));
    }
    Ok(State::Lost)
}

async fn still_has(backend: &dyn Backend, cipher: &Cipher, reservation: &Reservation) -> Result<bool> {
    match (&reservation.reserved, &reservation.holder) {
        // By listing, since a damaged record still takes its name.
        (Reserved::Namespace, holder) => holder.exists(backend).await,
        (reserved, Holder::User(name)) => {
            let (user, _etag) = get_user(backend, cipher, name).await?;
            Ok(user.is_some_and(|user| reserved.is_in(&user)))
        }
        (_, Holder::Group(_)) => Ok(false),
    }
}

/// Makes a reservation that [`check_reservations`] found lost again, unless
/// its holder no longer has the value or somebody else does. Safe while the
/// server runs. An address or a key must not be passed while
/// [`ReservationCheck::unreadable_user`] is set.
///
/// # Errors
///
/// A record or the reservation couldn't be read or written. One that can't be
/// read is left as it is.
pub async fn restore_reservation(
    backend: &dyn Backend,
    cipher: &Cipher,
    reservation: &Reservation,
) -> Result<Restored> {
    if !still_has(backend, cipher, reservation).await? {
        return Ok(Restored::Changed);
    }
    let name = reservation.holder.name();
    let holds = |user: &User| reservation.reserved.is_in(user);
    match &reservation.reserved {
        Reserved::Namespace => restore_namespace(backend, cipher, &reservation.holder).await,
        Reserved::Email(email) => {
            let index = &User::EMAIL_INDEX;
            if !username_claim::claim::<EmailPointer>(index, backend, cipher, email, name, holds).await? {
                return Ok(Restored::Taken);
            }
            // After the claim, as whoever adds the address on the other side
            // looks here after theirs: one of the two sees the other.
            let other = resolve_by_secondary_email(backend, cipher, email).await?;
            if other.is_some_and(|other| other.username != name) {
                username_claim::withdraw::<EmailPointer>(index, backend, cipher, email, name).await?;
                return Ok(Restored::Taken);
            }
            username_claim::release_unused::<EmailPointer>(index, backend, cipher, email, name, holds).await;
            Ok(Restored::Done)
        }
        Reserved::SecondaryEmail(email) => {
            let index = &SECONDARY_EMAIL_INDEX;
            if !username_claim::claim::<UsernamePointer>(index, backend, cipher, email, name, holds).await? {
                return Ok(Restored::Taken);
            }
            let other = resolve_by_email(backend, cipher, email).await?;
            if other.is_some_and(|other| other.username != name) {
                username_claim::withdraw::<UsernamePointer>(index, backend, cipher, email, name).await?;
                return Ok(Restored::Taken);
            }
            username_claim::release_unused::<UsernamePointer>(index, backend, cipher, email, name, holds).await;
            Ok(Restored::Done)
        }
        Reserved::Key(fingerprint) => {
            let index = &PUBKEY_INDEX;
            if !username_claim::claim::<UsernamePointer>(index, backend, cipher, fingerprint, name, holds).await? {
                return Ok(Restored::Taken);
            }
            username_claim::release_unused::<UsernamePointer>(index, backend, cipher, fingerprint, name, holds).await;
            Ok(Restored::Done)
        }
    }
}

async fn restore_namespace(backend: &dyn Backend, cipher: &Cipher, holder: &Holder) -> Result<Restored> {
    let name = holder.name();
    if holder.has_namesake(backend).await? || settings::repo_name_claim(backend, cipher, name).await?.is_some() {
        return Ok(Restored::Taken);
    }
    let kind = match holder {
        Holder::User(_) => "user",
        Holder::Group(_) => "group",
    };
    if !super::reserve_namespace(backend, cipher, name, kind).await? {
        return Ok(Restored::Taken);
    }
    // The same second look an account just created takes, since a namesake or a
    // repo that didn't find the reservation may have been made meanwhile.
    let undone = if !holder.exists(backend).await? {
        Restored::Changed
    } else if holder.has_namesake(backend).await? || settings::repo_name_kept_since(backend, name).await? {
        Restored::Taken
    } else {
        return Ok(Restored::Done);
    };
    let (_, etag) = namespace_index(name)
        .resolve::<NamespaceReservation>(backend, cipher, name)
        .await?;
    if let Some(etag) = etag {
        // `Conflict`: it already belongs to someone else.
        let _ = backend.delete_cas(&namespace_reservation_key(name)?, &etag).await?;
    }
    Ok(undone)
}

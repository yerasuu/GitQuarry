//! What a restore never takes from a backup, whatever it holds: what lets somebody in
//! (see #1601).
//!
//! A token or a passkey that the live bucket lacks was revoked, and one that it has
//! may have been narrowed or used since. So they stay as they are now, and so do
//! their indexes, and the copies that earlier releases kept of deleted ones. The
//! instance's own keys stay too, as the old one may have been replaced because
//! somebody else had it. One of those that is lost does come back: deleting it
//! revokes nothing, as the next start makes another.

use crate::auth::entities::{Group, Passkey, PersonalAccessToken, User};
use crate::backup::never_back::{self, Sealed, is_record, is_record_of};
use crate::backup::restore_blobs::stored;
use crate::backup::stricter::Record;
use crate::git::{signing, ssh};
use anyhow::Result;
use s3db::Collection;
use std::fmt;

/// `AccessToken`, of `gitquarry-federation`.
const FEDERATION_TOKENS: Collection = Collection::new(".conf/tokens").without_history();

/// How many credentials of a kind the backup holds and the live bucket doesn't, which
/// stay revoked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevokedCredentials {
    pub kind: CredentialKind,
    pub count: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialKind {
    AccessToken,
    /// Given to an account of another instance.
    FederationToken,
    Passkey,
    /// Given by another instance to this one or to one of its users.
    PeerToken,
}

impl fmt::Display for CredentialKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            CredentialKind::AccessToken => "access token",
            CredentialKind::FederationToken => "federation token",
            CredentialKind::Passkey => "passkey",
            CredentialKind::PeerToken => "token of a linked instance",
        })
    }
}

/// An object that the pass over the accounts and groups doesn't restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LeftAlone {
    Credential(CredentialKind),
    /// It leads to an account or group by its name, uid or parent, and only one that
    /// was lost needs the backup's.
    Identity,
    /// It leads to a credential, or is an old copy of a record that was deleted.
    Beside,
}

pub(super) fn left_alone(live_key: &str) -> Option<LeftAlone> {
    let (area, rest) = live_key.strip_prefix(".conf/")?.split_once('/')?;
    let credential = |kind, is_record: bool| {
        Some(if is_record {
            LeftAlone::Credential(kind)
        } else {
            LeftAlone::Beside
        })
    };
    match area {
        "pat" => credential(CredentialKind::AccessToken, is_record::<PersonalAccessToken>(live_key)),
        "tokens" => credential(
            CredentialKind::FederationToken,
            is_record_of(&FEDERATION_TOKENS, live_key),
        ),
        "passkeys" => credential(CredentialKind::Passkey, is_record::<Passkey>(live_key)),
        // `<uid>/<peer>.json`, with an empty uid for the instance's own.
        "peer-tokens" => credential(
            CredentialKind::PeerToken,
            rest.split_once('/').is_some_and(|(_uid, file)| !file.contains('/')),
        ),
        "pat.index" | "tokens.index" | "passkeys.index" => Some(LeftAlone::Beside),
        "users" => (!is_record::<User>(live_key)).then_some(LeftAlone::Beside),
        "groups" => (!is_record::<Group>(live_key)).then_some(LeftAlone::Beside),
        "users.index" | "groups.index" => Some(if rest.starts_with("uid/") {
            LeftAlone::Identity
        } else {
            LeftAlone::Beside
        }),
        "index" => match rest.split_once('/').map_or(rest, |(index, _entry)| index) {
            "namespace" | "group-path" | "group-child" => Some(LeftAlone::Identity),
            "pat-owner"
            | "pat-created"
            | "token-owner"
            | "passkey-owner"
            | "user-group"
            | "pubkey"
            | "secondary-email"
            | "sister-secret"
            | "password-login-count.json" => Some(LeftAlone::Beside),
            _ => None,
        },
        _ => None,
    }
}

/// Counts in `revoked` the credential at `live_key`, unless the live bucket has it.
///
/// # Errors
///
/// The live bucket failed.
pub(super) async fn count(
    live: Sealed<'_>,
    live_key: &str,
    kind: CredentialKind,
    revoked: &mut Vec<RevokedCredentials>,
) -> Result<()> {
    if stored(live.backend, live_key).await? {
        return Ok(());
    }
    match revoked.iter_mut().find(|counted| counted.kind == kind) {
        Some(counted) => counted.count += 1,
        None => revoked.push(RevokedCredentials { kind, count: 1 }),
    }
    Ok(())
}

pub(super) fn is_instance_key(live_key: &str) -> bool {
    [signing::SIGNING_KEY, ssh::HOST_KEY, ssh::HYBRID_HOST_KEY]
        .iter()
        .any(|own| own.key == live_key)
}

/// Whether the live bucket has a key of the instance at `live_key`
/// ([`is_instance_key`]) that can be read, and so stays. `replaced` gets it if the
/// backup's is another.
///
/// # Errors
///
/// A bucket failed, or the backup's key can't be read.
pub(super) async fn keeps_instance_key(
    backup: Sealed<'_>,
    backup_key: &str,
    live: Sealed<'_>,
    live_key: &str,
    replaced: &mut Vec<String>,
) -> Result<bool> {
    let held: Record = never_back::read(backup, backup_key).await?;
    let (now, _etag) = never_back::live_copy::<Record>(live, live_key).await?;
    let Some(now) = now else {
        return Ok(false);
    };
    if now != held {
        replaced.push(live_key.to_string());
    }
    Ok(true)
}

//! Named users and their per-repo SSH permissions, plus
//! [`crate::auth::entities::Group`]s. One object per user/group under
//! `.conf/users/`/`.conf/groups/`, plus hint-indexes (`.conf/index/...`)
//! for the lookups that have to stay fast regardless of user count:
//! resolving an SSH pubkey fingerprint or an OIDC email to a username, and
//! reserving a namespace across both users and groups at once (see
//! [`namespace::reserve_namespace`]'s doc comment for why that's a
//! separate CAS domain from either). The web UI manages this at `/_users`
//! (users) and `/_groups` (groups); the SSH server ([`crate::git::ssh`])
//! queries it to authenticate and authorize.
//!
//! Every index object here is a *hint, never a fact*: whatever it points at
//! is re-verified before being trusted, and a hint that fails verification
//! is stale and safely reclaimable, never fatal — see
//! [`pubkey::resolve_by_fingerprint`] and [`pubkey::claim_pubkey`] for what
//! that looks like in practice.
//!
//! Permissions attach to a [`crate::auth::entities::User`], not to any
//! single key: losing a laptop means removing that one pubkey from the
//! user, not re-granting every repo to a replacement key. A pubkey belongs
//! to at most one user.
//!
//! A repo's namespace (the segment before its first `/`) is either a
//! username or a [`crate::auth::entities::Group`] name, never both —
//! [`namespace::reserve_namespace`] enforces that at creation time, both
//! for new users and new groups, since
//! [`permissions::effective_permission_for`] needs the two to stay
//! unambiguous: it can't tell "the `acme` group" from "the `acme` user"
//! apart other than by which store actually has that name in it.
//!
//! One file per concern (mirrors the layout [`crate::git::browse`] uses for
//! its own per-concern split): [`users`]/[`groups`] (CRUD), [`permissions`]
//! (the actual grant-resolution logic), [`pubkey`] (SSH fingerprint index),
//! [`username_claim`] (settling a claim on a key or an address),
//! [`namespace`] (the shared user/group name reservation), [`repo_index`]
//! (per-repo permission-grant index), [`reservations`] (finding and restoring lost
//! ones), [`login_throttle`] (password-login
//! counter). Every `pub` item each one declares is re-exported here so
//! every existing `access::xxx` call site keeps working unchanged.
//!
//! Linked-peer CRUD, fine-grained personal access tokens, and peer
//! credentials (federation layers 1/4) live in the separate
//! `gitquarry-federation` process now, not this crate at all — see
//! `docs/federation-binary-split-concept.md`.

mod email;
mod groups;
mod login_throttle;
mod namespace;
mod passkey;
mod pat;
mod pat_places;
mod permissions;
mod pubkey;
mod quota;
mod repo_index;
mod reservations;
mod username_claim;
mod users;

pub use email::*;
pub use groups::*;
pub use login_throttle::*;
pub use namespace::*;
pub use passkey::*;
pub use pat::*;
pub use pat_places::*;
pub use permissions::*;
pub use pubkey::*;
pub use quota::*;
pub use repo_index::*;
pub use reservations::*;
pub use users::*;

use crate::storage::undecodable::{Undecodable, is_undecodable};
use anyhow::{Context, Result};
use futures::stream::{self, StreamExt};
use gitquarry_wire::PartialListing;
use gitquarry_wire::without_contents;

const READS_AT_ONCE: usize = 16;

/// Reads the record of each of `names`, in no order. `None`, for one deleted
/// since it was listed, is left out. `undecodable` says what a record that
/// decrypts but doesn't parse does: under [`Undecodable::Skip`] it is logged
/// and counted.
///
/// # Errors
///
/// A record can't be fetched or decrypted, or can't be parsed under
/// [`Undecodable::Fail`]; the error names it as a `kind`.
async fn read_records<T, R>(
    kind: &str,
    names: Vec<String>,
    undecodable: Undecodable,
    read: impl Fn(String) -> R,
) -> Result<PartialListing<T>>
where
    R: Future<Output = Result<Option<T>>>,
{
    let mut reads = stream::iter(names)
        .map(|name| {
            let record = read(name.clone());
            async move {
                record
                    .await
                    .with_context(|| format!("couldn't read the record of {kind} {name}"))
            }
        })
        .buffer_unordered(READS_AT_ONCE);
    let mut listed = PartialListing {
        items: Vec::new(),
        unreadable: 0,
    };
    while let Some(record) = reads.next().await {
        match record {
            Ok(record) => listed.items.extend(record),
            Err(e) if undecodable == Undecodable::Skip && is_undecodable(&e) => {
                tracing::warn!(error = %without_contents(&e), "a damaged record is left out of a listing");
                listed.unreadable += 1;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(listed)
}

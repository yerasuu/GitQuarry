//! [`User`] CRUD and listing.

use crate::auth::entities::{User, UserIndexes};
use crate::crypto::Cipher;
use crate::storage::Backend;
use crate::storage::Cas;
use crate::storage::uid::Uid;
use crate::storage::undecodable::Undecodable;
use crate::validate::MAX_EMAIL_LEN;
use anyhow::{Context, Result, bail};
use gitquarry_wire::PartialListing;
use s3db::Entity;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

const MAX_USERNAME_LEN: usize = 128;

/// Validates a username before it's stored. Used for display (web UI
/// labels, attribution) *and*, since the per-entity storage layout below,
/// as a literal S3 key segment (`.conf/users/<username>.json`) — so `/`
/// and `\` are rejected too, not just control characters. Safe to enforce
/// unconditionally: there is no rename action anywhere in this codebase,
/// only add/delete, so `username` is immutable once created.
pub fn validate_username(name: &str) -> Result<()> {
    if name.trim().is_empty() || name.len() > MAX_USERNAME_LEN {
        bail!("empty or too-long username (max {MAX_USERNAME_LEN})");
    }
    if name.contains(|c: char| c.is_control()) {
        bail!("invalid username (control characters)");
    }
    if name.contains('/') || name.contains('\\') {
        bail!("invalid username (can't contain '/' or '\\\\')");
    }
    Ok(())
}

/// Resolves a user uid to their current `User` — a hint, not a fact:
/// re-verified against the pointed-to user's own `.uid` before being
/// trusted, same doctrine every index in this module follows (see
/// [`super::pubkey::resolve_by_fingerprint`]).
pub async fn resolve_user_uid(backend: &dyn Backend, cipher: &Cipher, uid: &Uid) -> Result<Option<User>> {
    Ok(User::find_by_uid(backend, cipher, uid.as_str())
        .await?
        .filter(|u| &u.uid == uid))
}

/// Fetches one user by username. `None` means "no such user" — unlike
/// [`crate::storage::get_json`]'s own default-on-404 (fine for a container
/// whose empty default is meaningful; wrong here, where a missing object
/// must resolve to "doesn't exist", never a phantom default `User`). The
/// returned etag (`Some` iff the user exists) is what a follow-up
/// [`put_user`] CAS-writes against — `None` both means "doesn't exist" and
/// is exactly what a create-only write expects.
pub async fn get_user(
    backend: &dyn Backend,
    cipher: &Cipher,
    username: &str,
) -> Result<(Option<User>, Option<String>)> {
    User::get(backend, cipher, username).await
}

/// Batched avatar-mime lookup for a set of usernames — what a list view
/// (`IssueMeta::author`/`MergeRequestMeta::author`: denormalized `String`s,
/// no `User` fetched for them anywhere else today) needs to pick an
/// uploaded avatar over the identicon fallback per row. A username missing
/// from the returned map has no avatar uploaded, isn't an account (deleted, or
/// a name none can have), or has a record that decrypts but doesn't parse,
/// which is logged — cases a caller treats identically (fall back to the
/// identicon), so there's no reason to distinguish them here.
///
/// # Errors
///
/// A record can't be fetched or decrypted.
pub async fn avatar_content_types(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    usernames: impl IntoIterator<Item = String>,
) -> Result<HashMap<String, String>> {
    let distinct: BTreeSet<String> = usernames
        .into_iter()
        // Stored next to an issue or merge request, so not checked here before:
        // one that isn't a valid key would fail the whole page.
        .filter(|name| validate_username(name).is_ok() && User::COLLECTION.key(name).is_ok())
        .collect();
    let names = distinct.into_iter().collect();
    let found = super::read_records("user", names, Undecodable::Skip, |username| async move {
        let (user, _etag) = get_user(backend.as_ref(), cipher, &username).await?;
        Ok(user
            .and_then(|user| user.avatar_content_type)
            .map(|content_type| (username, content_type)))
    })
    .await?;
    Ok(found.items.into_iter().collect())
}

/// The accounts of `usernames`, by name. One that isn't an account, or whose
/// record decrypts but doesn't parse (which is logged), is absent.
///
/// # Errors
///
/// A record can't be fetched or decrypted.
pub async fn users_by_name(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    usernames: impl IntoIterator<Item = String>,
) -> Result<HashMap<String, User>> {
    let distinct: BTreeSet<String> = usernames.into_iter().collect();
    let names = distinct.into_iter().collect();
    let found = super::read_records("user", names, Undecodable::Skip, |username| async move {
        let (user, _etag) = get_user(backend.as_ref(), cipher, &username).await?;
        Ok(user.map(|user| (username, user)))
    })
    .await?;
    Ok(found.items.into_iter().collect())
}

/// Batched email → `User` lookup for a set of raw git commit-author emails
/// (`CommitInfo::author_email`, straight from `%ae`) — what `webui`'s commit
/// tables need to credit a commit to an actual account (and its avatar)
/// rather than the free-text `author_name`/`author_email` git carries,
/// without a per-row [`super::pubkey::resolve_by_email`] call. Unlike
/// [`avatar_content_types`], the full `User` comes back (not just the
/// avatar mime): a matched commit needs the account's real `username` too,
/// to link/key the avatar `<img>` by — a git commit's `author_name` is
/// free text, never safe to treat as a username. An email with no matching
/// account (most commits, for any repo with outside contributors), or whose
/// account decrypts but doesn't parse, is simply absent from the returned map
/// — callers fall back to the plain identicon keyed on `author_name`.
///
/// # Errors
///
/// A claim on an email or its account's record can't be fetched or decrypted.
/// Never because of the email itself, which is whatever a pusher wrote.
pub async fn avatar_by_commit_email(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    emails: impl IntoIterator<Item = String>,
) -> Result<HashMap<String, User>> {
    let distinct: BTreeSet<String> = emails
        .into_iter()
        .filter(|email| !email.is_empty() && email.len() <= MAX_EMAIL_LEN)
        .collect();
    let emails = distinct.into_iter().collect();
    let found = super::read_records("the user with email", emails, Undecodable::Skip, |email| async move {
        let user = match super::resolve_by_any_email(backend.as_ref(), cipher, &email).await {
            Err(e) if is_unstorable_name(&e) => None,
            resolved => resolved?,
        };
        Ok(user.map(|user| (email, user)))
    })
    .await?;
    Ok(found.items.into_iter().collect())
}

/// Whether a read failed because its key is longer than a file name can be in
/// a bucket on the `files` engine, where nothing can be stored under it then.
fn is_unstorable_name(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::InvalidFilename)
    })
}

/// CAS-writes one user's full record to their own key.
pub async fn put_user(backend: &dyn Backend, cipher: &Cipher, user: &User, expected_etag: Option<&str>) -> Result<Cas> {
    user.put(backend, cipher, expected_etag).await
}

/// Deletes a user's own object — the first, authoritative step of deleting
/// a user (every lookup path fails closed immediately, regardless of
/// index-cleanup lag on the entries below) — if it is still at `etag`.
/// [`Cas::Ok`] goes to one of several concurrent deletes only, the one that
/// owns the cleanup after it.
///
/// Leaves no archived copy, unlike `User::delete`, which also can't tell its
/// caller whether it was the one that deleted.
///
/// # Errors
///
/// The bucket refused or failed, which `delete_cas` reports where a plain
/// delete answers `Ok`: the user may still exist, so the caller must not go
/// on to release their index entries.
pub async fn delete_user_object(backend: &dyn Backend, username: &str, etag: &str) -> Result<Cas> {
    backend
        .delete_cas(&User::COLLECTION.key(username)?, etag)
        .await
        .with_context(|| format!("couldn't delete user {username}, the account may still exist"))
}

/// Every username with a `.conf/users/<name>.json` object — cheap, key-only
/// listing (paginated), no bodies fetched. For admin full-list views
/// (owner/namespace `<select>` dropdowns) that only need names, not whole
/// `User` records — mirrors `crate::storage::remote::list_repo_paths`'s own
/// pagination loop.
pub async fn list_usernames(backend: &dyn Backend) -> Result<Vec<String>> {
    User::list_keys(backend).await
}

/// Every `User`, by username. Not from one shared blob, which would grow with
/// the whole user base. A record that decrypts but doesn't parse is logged and
/// counted, not a failure: one damaged record would otherwise take down every
/// page that lists users.
///
/// For display only: whoever changes permissions or tells who has access by
/// the answer needs [`read_every_user`].
///
/// # Errors
///
/// The bucket can't be listed, or a record can't be fetched or decrypted.
pub async fn list_all_users(backend: &Arc<dyn Backend>, cipher: &Arc<Cipher>) -> Result<PartialListing<User>> {
    read_users(backend.as_ref(), cipher, Undecodable::Skip).await
}

/// Every `User`, by username, for a caller that would leave access standing, or
/// not mention it, if one were missing. A user deleted while this reads is left
/// out.
///
/// # Errors
///
/// The listing or any one record couldn't be read; the error names the user.
pub(crate) async fn read_every_user(backend: &dyn Backend, cipher: &Cipher) -> Result<Vec<User>> {
    Ok(read_users(backend, cipher, Undecodable::Fail).await?.items)
}

async fn read_users(backend: &dyn Backend, cipher: &Cipher, undecodable: Undecodable) -> Result<PartialListing<User>> {
    let names = list_usernames(backend).await?;
    let mut users = super::read_records("user", names, undecodable, |name| async move {
        Ok(get_user(backend, cipher, &name).await?.0)
    })
    .await?;
    users.items.sort_by(|a, b| a.username.cmp(&b.username));
    Ok(users)
}

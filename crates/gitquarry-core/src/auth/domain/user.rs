//! Every mutation of an [`crate::auth::entities::User`] goes through here —
//! `auth::web::users` calls this instead of orchestrating
//! `reserve_namespace`/`claim_pubkey`/`claim_email`/`put_user` (and their
//! rollback-on-failure ordering) inline. See [`crate::domain::repo`]'s doc
//! comment for the `domain`/`web` boundary this follows: transport-
//! agnostic, `anyhow::Result`, no CSRF/session/audit concerns.

use super::claims::mark_attempt;
use super::pat;
use crate::app::AppContext;
use crate::auth::access;
use crate::auth::entities::{Permission, SavedFilter, User, UserIndexes};
use crate::auth::federation_token::{self, ArchivedCopies};
use crate::auth::username_lookups::Lookup;
use crate::crypto::Cipher;
use crate::storage::history::{forget_deleted_history, forget_history_of};
use crate::storage::remote::unique_avatar_object;
use crate::storage::settings;
use crate::storage::uid::Uid;
use crate::storage::{Backend, Cas, is_stored};
use crate::unwritten::Unwritten;
use anyhow::{Context, Result, anyhow, bail};
use gitquarry_auth_crypto::{password, totp};
use gitquarry_wire::without_contents;
use s3db::Entity;
use s3db::txn::{self, TxnOp};
use std::collections::BTreeMap;
use tracing::warn;

/// In the chain of an error of [`delete`] or [`remove_avatar`] that did the
/// rest: only the avatar image is still in the bucket. Look for it with
/// `anyhow::Error::is`, to tell it from a change that wasn't made.
#[derive(Debug)]
pub struct AvatarImageKept;

impl std::fmt::Display for AvatarImageKept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the avatar image is still in the bucket")
    }
}

/// In the chain of an error of [`delete`] that did delete the user, and
/// couldn't purge the copies s3db archived of deleted accounts, which hold
/// their credentials, or of revoked federation tokens.
/// Look for it as for [`AvatarImageKept`]: whoever asked has to audit the
/// deletion all the same.
#[derive(Debug)]
pub struct ArchivedCredentialsKept;

impl std::fmt::Display for ArchivedCredentialsKept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("user deleted, but a sealed copy of deleted credentials is still in the bucket")
    }
}

/// In the chain of an error of [`delete`] that left the user in place, with the
/// uids of the federation tokens it did revoke, except those nobody confirmed
/// ([`federation_token::RevocationUnconfirmed`]). Whoever asked
/// has to audit either ([`super::token_revocations`]): no retry finds them again.
#[derive(Debug)]
pub struct FederationTokensRevoked(pub Vec<Uid>);

impl std::fmt::Display for FederationTokensRevoked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "user not deleted, but {} of their federation tokens revoked",
            self.0.len()
        )
    }
}

/// Whether an error of [`delete`] came once the user was deleted.
fn is_user_gone(e: &anyhow::Error) -> bool {
    e.is::<ArchivedCredentialsKept>() || e.is::<AvatarImageKept>()
}

/// Creates a new user: bundles the namespace reservation (shared with
/// [`crate::auth::entities::Group`] names), the pubkey/email claims if given,
/// and the user object write itself into one create-only [`txn::run`]
/// transaction — either all of them land, or none do, with no manual
/// rollback-on-failure dance needed in between. `None` if any of those keys
/// is already claimed by something else (a user, a group, or a pre-existing
/// index entry), if a repo with no namespace is called `username`, since its
/// name would make it the new account's, or if a deleted account or group left
/// repos under the name ([`settings::repos_left_under`]) — the transaction's `Cas::Conflict` doesn't distinguish
/// which one lost, so every such case collapses to the same "already taken"
/// outcome `username`-only conflicts used to have on their own.
/// Bundled so [`create`] doesn't cross clippy's `too_many_arguments` --
/// adding `locale` (needed for [`parse_repos_field`]'s error message) was
/// the 8th positional param, past the threshold.
pub struct NewUser<'a> {
    pub username: &'a str,
    pub email: Option<String>,
    pub pubkey: Option<&'a str>,
    pub password_plain: Option<&'a str>,
    pub is_admin: bool,
    pub repos_field: &'a str,
    pub locale: gitquarry_i18n::Locale,
}

/// Creates the account `new_user` describes; see [`NewUser`] for what `None`
/// means.
///
/// Before the account exists it revokes the federation tokens an earlier one
/// left under the name, which would pass to it: a deletion by an older version
/// leaves them, and so does one that runs while a token is being created. Adds
/// them to `revoked`, also when nothing is created: whoever asked has to audit
/// them ([`super::token_revocations`]), since no retry finds them again.
///
/// # Errors
///
/// Those tokens couldn't be revoked, by federation or, with it off, in the
/// bucket; nothing is created then. Or the bucket failed, and the account may
/// exist all the same: [`StoredUnsettled`] and [`CreationUnconfirmed`], which
/// [`super::token_revocations::to_audit`] has an entry for.
pub async fn create(ctx: &AppContext, new_user: NewUser<'_>, revoked: &mut Vec<Uid>) -> Result<Option<Cas>> {
    let NewUser {
        username,
        email,
        pubkey,
        password_plain,
        is_admin,
        repos_field,
        locale,
    } = new_user;
    access::validate_username(username).map_err(Unwritten::from_check)?;
    if settings::repo_name_claim(ctx.backend().as_ref(), &ctx.cipher, username)
        .await?
        .is_some()
        || settings::repos_left_under(ctx.backend().as_ref(), &ctx.cipher, username).await?
    {
        return Ok(None);
    }

    // Validated (and, for named repos, resolved) before any txn op is
    // built, same as before: a bad entry here must short-circuit with no
    // side effects at all, not even a namespace reservation to roll back.
    let (repos, default_permission) = if repos_field.trim().is_empty() {
        (BTreeMap::new(), None)
    } else {
        parse_repos_field(ctx, repos_field, locale).await?
    };

    let mut ops = vec![TxnOp::create(
        access::namespace_reservation_key(username)?,
        &access::NamespaceReservation {
            kind: "user".to_string(),
        },
    )?];

    let fingerprint = pubkey
        .map(access::key_fingerprint)
        .transpose()
        .map_err(Unwritten::from_check)?;
    let pubkeys = match (pubkey, &fingerprint) {
        (Some(pk), Some(fingerprint)) => {
            ops.push(TxnOp::create(
                access::PUBKEY_INDEX.key(fingerprint)?,
                &access::UsernamePointer {
                    username: username.to_string(),
                },
            )?);
            vec![pk.to_string()]
        }
        _ => Vec::new(),
    };

    let password_hash = password_plain.map(password::hash_password).transpose()?;
    let has_password = password_hash.is_some();
    let user = User {
        uid: Uid::new(),
        username: username.to_string(),
        email,
        pubkeys,
        gpg_keys: Default::default(),
        repos,
        default_permission,
        password_hash,
        session_epoch: 0,
        is_admin,
        is_federation_moderator: false,
        starred: Default::default(),
        watched: Default::default(),
        text_size_default: String::new(),
        theme_default: String::new(),
        density_default: String::new(),
        favorites_public: false,
        totp_secret: None,
        totp_enabled: false,
        totp_recovery_codes: Default::default(),
        totp_last_step: 0,
        locale_default: String::new(),
        storage_quota_bytes: None,
        avatar_content_type: None,
        avatar_object: None,
        secondary_emails: Default::default(),
        saved_filters: Default::default(),
        created_at: Some(gitquarry_wire::time::now_stamp()),
        vouched_since: None,
    };
    reject_if_claimed_as_secondary(ctx, username, user.email.as_deref(), locale).await?;
    if let Some(op) = user.email_claim_op()? {
        ops.push(op);
    }
    // The transaction only creates, so a claim left behind by a crash would
    // refuse the key or the address for good.
    if let Some(fingerprint) = &fingerprint {
        access::release_stale_pubkey(ctx.backend().as_ref(), &ctx.cipher, fingerprint).await;
    }
    if let Some(email) = &user.email {
        access::release_stale_email(ctx.backend().as_ref(), &ctx.cipher, email).await;
    }
    mark_attempt(&mut ops);
    ops.push(user.create_op()?);

    // The transaction would refuse the name too, but only once the tokens of
    // the account that has it were revoked.
    if is_stored(ctx.backend().as_ref(), &User::COLLECTION.key(username)?).await? {
        return Ok(None);
    }
    if let Err(e) = revoke_federation_tokens(ctx, username, revoked)
        .await
        .context("user not created: couldn't revoke the federation tokens left under the name")?
    {
        warn!(username, error = %without_contents(&e), "archived copies of revoked federation tokens not purged");
    }

    let cas = txn::run(ctx.backend().as_ref(), &ctx.cipher, ops)
        .await
        .context(CreationUnconfirmed)?;
    if cas == Cas::Conflict {
        return Ok(None);
    }
    // Of whoever had the name before. Best-effort: deleting this account retries it.
    if let Err(e) = forget_history_of(ctx.backend().as_ref(), &User::COLLECTION, username).await {
        warn!(username, error = %without_contents(&e), "archived copies of a deleted user of this name not purged");
    }
    let _ = user.claim_uid(ctx.backend().as_ref(), &ctx.cipher).await;
    for repo_uid in user.repos.keys() {
        access::add_repo_permission_index(ctx.backend().as_ref(), &ctx.cipher, repo_uid, &user.uid).await;
    }
    if has_password {
        access::bump_password_login_count(ctx.backend().as_ref(), &ctx.cipher, 1).await;
    }
    // Without native transactions the key and the address are claimed before
    // the user exists, and until then another account can take them over.
    if let Some(fingerprint) = &fingerprint
        && !access::confirm_pubkey(ctx.backend().as_ref(), &ctx.cipher, fingerprint, username)
            .await
            .context(StoredUnsettled(
                "user created, but the claim on their key couldn't be confirmed: add the key again",
            ))?
    {
        undo_create(ctx, username, revoked).await.context(StoredUnsettled(
            "another account took the key meanwhile, and the user just created couldn't be removed",
        ))?;
        return Ok(None);
    }
    if let Some(email) = &user.email
        && !access::confirm_email(ctx.backend().as_ref(), &ctx.cipher, email, username)
            .await
            .context(StoredUnsettled(
                "user created, but the claim on their email couldn't be confirmed: clear it and set it again",
            ))?
    {
        undo_create(ctx, username, revoked).await.context(StoredUnsettled(
            "another account took the email meanwhile, and the user just created couldn't be removed",
        ))?;
        return Ok(None);
    }
    // One created since the check above; `AppContext::create_repo` looks for
    // this account's reservation the same way, and of the two it is the repo
    // that gives up.
    if settings::repo_name_kept_since(ctx.backend().as_ref(), username)
        .await
        .context(StoredUnsettled(
            "user created, but a repo may have taken the name meanwhile",
        ))?
    {
        undo_create(ctx, username, revoked).await.context(StoredUnsettled(
            "a repo took the name meanwhile, and the user just created couldn't be removed",
        ))?;
        return Ok(None);
    }
    Ok(Some(cas))
}

/// [`delete`] of the user [`create`] has just made. What a delete can leave in
/// the bucket isn't theirs but of users deleted before, so it is no failure
/// here; it is in the log.
///
/// # Errors
///
/// The user is still there.
async fn undo_create(ctx: &AppContext, username: &str, revoked: &mut Vec<Uid>) -> Result<()> {
    match delete_and_revoke(ctx, username, revoked).await {
        Err(e) if is_user_gone(&e) => Ok(()),
        deleted => deleted,
    }
}

/// Revokes the user's federation tokens, deletes the user object (the one
/// authoritative, fail-closed step — every lookup path stops finding them
/// the instant it happens), then deletes their avatar image and, best-effort,
/// releases every index entry that pointed at them. Last, it forgets the
/// copies s3db archived of user records that earlier versions deleted. A no-op
/// if `username` doesn't exist, or if a concurrent call deletes it first: that
/// call does the rest.
///
/// # Errors
///
/// The federation tokens couldn't be revoked, by federation or, with it off,
/// in the bucket. The user is left in place so the delete can be retried. A
/// failed delete of the user object, or one that kept losing to concurrent
/// edits, with nothing else touched but the tokens. Any of these carries
/// [`FederationTokensRevoked`] if it revoked some.
///
/// [`ArchivedCredentialsKept`], logged here, with the user already deleted: a
/// copy holds the password hash, TOTP seed and recovery-code hashes, or a
/// token's hash, so the admin has to learn the deletion didn't finish.
/// [`AvatarImageKept`], for the same reason, with all the rest
/// done; if both stay, only the log tells of the image.
pub async fn delete(ctx: &AppContext, username: &str) -> Result<()> {
    let mut revoked = Vec::new();
    match delete_and_revoke(ctx, username, &mut revoked).await {
        Err(e) if !revoked.is_empty() && !is_user_gone(&e) => Err(e.context(FederationTokensRevoked(revoked))),
        deleted => deleted,
    }
}

/// [`delete`], adding to `revoked` the federation tokens it revokes, also when it
/// fails.
async fn delete_and_revoke(ctx: &AppContext, username: &str, revoked: &mut Vec<Uid>) -> Result<()> {
    const MAX_ATTEMPTS: u32 = 5;
    let (Some(mut user), Some(mut etag)) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username).await?
    else {
        return Ok(());
    };
    // Revoked first: once the user is gone a retry is a no-op and nothing would
    // revoke them until the name is taken again. A copy opens nothing, so one
    // that stays is no reason to keep the user.
    let tokens_purged = revoke_federation_tokens(ctx, username, revoked)
        .await
        .context("user not deleted: couldn't revoke their federation tokens")?;
    let mut attempt = 1;
    while access::delete_user_object(ctx.backend().as_ref(), username, &etag).await? == Cas::Conflict {
        if attempt == MAX_ATTEMPTS {
            bail!("user {username} not deleted: the account kept changing concurrently");
        }
        crate::storage::cas_retry_backoff(attempt).await;
        attempt += 1;
        match access::get_user(ctx.backend().as_ref(), &ctx.cipher, username).await? {
            // The cleanup below has to follow the record actually deleted: a
            // concurrent edit may have added a key or cleared the password.
            (Some(current), Some(current_etag)) if current.uid == user.uid => {
                user = current;
                etag = current_etag;
            }
            // Gone, or already another account under the same name, whose
            // reservation and counter entry aren't this call's to release.
            _ => return Ok(()),
        }
    }
    // Before the name is released: a server of an earlier version stores the
    // image of the next account to take it under the name alone. Asked for even
    // without an `avatar_content_type`, since there an upload that lost its write
    // of the record leaves the image behind.
    let image = ctx.avatar_remote().delete_avatar(user.avatar_object_name()).await;
    let _ = user.release_uid(ctx.backend().as_ref(), &ctx.cipher).await;
    for pubkey in &user.pubkeys {
        if let Ok(fp) = access::key_fingerprint(pubkey) {
            access::release_pubkey(ctx.backend().as_ref(), &ctx.cipher, &fp, username).await;
        }
    }
    if let Some(email) = &user.email {
        access::release_email(ctx.backend().as_ref(), &ctx.cipher, email, username).await;
    }
    access::release_namespace(ctx.backend().as_ref(), username).await;
    super::passkey::remove_all(ctx, &user.uid).await;
    crate::domain::inbox::remove(ctx, &user.uid).await;
    if user.password_hash.is_some() {
        access::bump_password_login_count(ctx.backend().as_ref(), &ctx.cipher, -1).await;
    }
    // Every verdict this account's keys ever produced now names a user
    // that no longer exists, and its emails are free for someone else to
    // claim — both change what a cached verdict should say.
    invalidate_cached_signatures(ctx).await;
    // Apart from the rest: the name is free, and may be another account's by now.
    let name_purged = forget_history_of(ctx.backend().as_ref(), &User::COLLECTION, username).await;
    let users_purged = forget_deleted_history(ctx.backend().as_ref(), &User::COLLECTION).await;
    let mut kept = None;
    for e in [tokens_purged, name_purged, users_purged]
        .into_iter()
        .filter_map(Result::err)
    {
        warn!(username, error = %without_contents(&e), "archived copies of deleted credentials not purged");
        kept = Some(e);
    }
    if let Some(e) = kept {
        return Err(e.context(ArchivedCredentialsKept));
    }
    image.context(AvatarImageKept)
}

/// Revokes every federation token under `username`, adding each to `revoked`,
/// also when it fails. One that stays opens nothing for the next account created
/// under the name, whose uid is another, but 0.8.0 on the same bucket goes by
/// the name alone. The inner error is of the archived
/// copies of revoked tokens, purged also with nothing revoked now, to retry a
/// purge that failed before.
///
/// # Errors
///
/// Some of the tokens may still be live.
async fn revoke_federation_tokens(ctx: &AppContext, username: &str, revoked: &mut Vec<Uid>) -> Result<Result<()>> {
    let Some(federation) = &ctx.federation else {
        let backend = ctx.backend();
        federation_token::revoke_stored_tokens_of(backend.as_ref(), &ctx.cipher, username, revoked).await?;
        return Ok(federation_token::forget_revoked_tokens(backend.as_ref(), &ctx.cipher).await);
    };
    let copies = federation_token::revoke_tokens_of(federation, username, revoked).await?;
    Ok(match copies {
        ArchivedCopies::Purged => Ok(()),
        ArchivedCopies::Kept => Err(anyhow!(
            "federation couldn't purge the archived copies of revoked tokens, its log says why"
        )),
    })
}

/// Marks every cached commit-signature verdict stale, so the next render
/// recomputes instead of trusting an answer derived from key/email state
/// that just changed — see `storage::commit_sig`'s own doc comment for why
/// this is one global stamp rather than a per-user one.
async fn invalidate_cached_signatures(ctx: &AppContext) {
    crate::storage::commit_sig::bump_signing_epoch(ctx.backend().as_ref(), &ctx.cipher).await;
}

/// Context of an error that came once the change was stored, which a caller
/// tells by downcasting to it: any other means that nothing was.
#[derive(Debug, Clone, Copy)]
pub struct StoredUnsettled(&'static str);

impl std::fmt::Display for StoredUnsettled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

/// Context of the error of a creation the bucket gave no good answer to: the
/// account may be there or not.
#[derive(Debug, Clone, Copy)]
pub struct CreationUnconfirmed;

impl std::fmt::Display for CreationUnconfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "the bucket failed while the user was being created: look whether they are there before trying again",
        )
    }
}

/// Whether a change of an account that ended in `result`, made with a function
/// of this module, is certain to have written nothing. A bucket that failed may
/// have stored it and lost the answer.
pub fn wrote_nothing(result: &Result<Cas>) -> bool {
    match result {
        Ok(cas) => *cas == Cas::Conflict,
        Err(e) => refused_unwritten(e),
    }
}

/// [`wrote_nothing`] of a change that ended in `error`.
pub fn refused_unwritten(error: &anyhow::Error) -> bool {
    error.is::<Unwritten>() || (error.is::<AlreadyClaimed>() && !error.is::<TakenBack>())
}

/// The refusal of an address or a key that is already claimed. It reads as
/// told to the account's own owner; a caller acting for someone else downcasts
/// to it and words its own.
#[derive(Debug, Clone, Copy)]
pub enum AlreadyClaimed {
    Email(gitquarry_i18n::Locale),
    Key(gitquarry_i18n::Locale),
}

impl std::fmt::Display for AlreadyClaimed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use gitquarry_i18n::shared::auth;
        f.write_str(&match *self {
            Self::Email(locale) => auth::email_already_associated(locale),
            Self::Key(locale) => auth::key_already_associated(locale),
        })
    }
}

impl std::error::Error for AlreadyClaimed {}

/// Context of an [`AlreadyClaimed`], which it reads as, found out once the
/// value was stored: it had to be taken off the account again.
#[derive(Debug, Clone, Copy)]
struct TakenBack(AlreadyClaimed);

impl TakenBack {
    fn error(claimed: AlreadyClaimed) -> anyhow::Error {
        anyhow::Error::new(claimed).context(TakenBack(claimed))
    }
}

impl std::fmt::Display for TakenBack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// `Err` if `email` is already claimed as somebody's *secondary* address.
///
/// The primary claim itself goes through `#[entity(index)]`'s generated
/// `email_claim_op`, which only knows `EMAIL_INDEX` — nothing in it looks
/// at `SECONDARY_EMAIL_INDEX`. Without this check the two indexes can each
/// hand the same address to a different account, and
/// [`access::resolve_by_any_email`] tries the primary one first, so the
/// account that claimed it *second* would silently take over
/// commit-author matching (avatars, GPG-verified-signer attribution) for
/// the account that had it all along.
///
/// Rejected even when it is `username`'s own secondary, the only case the
/// message says so, since whose address it is otherwise isn't theirs to know:
/// promoting one would have to release the secondary claim in the same
/// breath, and a half-done promotion leaves exactly the split-brain this
/// guards against. Removing it from the additional addresses first is one
/// extra step and leaves nothing to get wrong.
async fn reject_if_claimed_as_secondary(
    ctx: &AppContext,
    username: &str,
    email: Option<&str>,
    locale: gitquarry_i18n::Locale,
) -> Result<()> {
    let Some(email) = email else { return Ok(()) };
    match access::resolve_by_secondary_email(ctx.backend().as_ref(), &ctx.cipher, email).await? {
        None => Ok(()),
        Some(holder) if holder.username == username => {
            Err(Unwritten::new(gitquarry_i18n::shared::auth::email_claimed_as_secondary(locale)).into())
        }
        Some(_) => Err(AlreadyClaimed::Email(locale).into()),
    }
}

/// Sets (or, with `None`, clears) `username`'s primary `email`.
///
/// `User::email` was immutable in practice until this existed — only
/// [`create`] ever claimed `EMAIL_INDEX`, so an account created without one
/// could never acquire one, which `setup.rs`'s bootstrap admin always is.
/// That was never a deliberate rule, just a missing operation. This is the
/// admin-authority version, allowed unconditionally — it is the same
/// authority that picks the address at `add_user` time. The self-service
/// route ([`set_own_email`]) exists too, but only where the address isn't
/// also a login identity; see that function for why.
///
/// The new address is claimed *before* the old one is released, and only
/// released once the user record actually points somewhere else: the
/// reverse order would open a window where the account's own address is
/// unclaimed and another account could take it. A claim whose account doesn't
/// have the address is taken over.
///
/// # Errors
///
/// `username` doesn't exist, or `email` is another account's, also when that
/// one took it at the same time: `username` keeps the address they had then.
/// A claim that couldn't be confirmed is an error too, with the address stored.
pub async fn set_email(
    ctx: &AppContext,
    username: &str,
    email: Option<&str>,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let email = email
        .map(crate::validate::validate_secondary_email)
        .transpose()
        .map_err(Unwritten::from_check)?;
    let (user, etag) = require_user(ctx, username, locale).await?;
    if user.email == email {
        return Ok(Cas::Ok);
    }
    reject_if_claimed_as_secondary(ctx, username, email.as_deref(), locale).await?;

    let backend = ctx.backend();
    let (backend, cipher) = (backend.as_ref(), &ctx.cipher);
    if let Some(email) = &email
        && !access::claim_email(backend, cipher, email, username).await?
    {
        return Err(AlreadyClaimed::Email(locale).into());
    }

    let previous = user.email.clone();
    let mut user = user;
    user.email.clone_from(&email);
    let stored = access::put_user(backend, cipher, &user, etag.as_deref()).await;
    if !matches!(stored, Ok(Cas::Ok)) {
        // Unless the edit that won set this same address and stands on it.
        if let Some(email) = &email {
            access::release_email(backend, cipher, email, username).await;
        }
        return stored;
    }
    invalidate_cached_signatures(ctx).await;
    if let Some(email) = &email
        && !access::confirm_email(backend, cipher, email, username)
            .await
            .context(StoredUnsettled(
                "address stored, but its claim couldn't be confirmed: clear it and set it again",
            ))?
    {
        restore_email(ctx, username, email, previous.as_deref())
            .await
            .context(StoredUnsettled(
                "another account took the address meanwhile, and it couldn't be taken off this one: clear it",
            ))?;
        return Err(TakenBack::error(AlreadyClaimed::Email(locale)));
    }
    if let Some(previous) = &previous {
        access::release_email(backend, cipher, previous, username).await;
    }
    Ok(Cas::Ok)
}

/// Puts `previous` back as `username`'s primary address in place of `lost`,
/// which another request won, or leaves them without one if somebody
/// took that one as well while the record didn't have it.
///
/// # Errors
///
/// The record or the claim couldn't be read or written, or kept changing.
async fn restore_email(ctx: &AppContext, username: &str, lost: &str, previous: Option<&str>) -> Result<()> {
    let replace = async |from: &str, to: Option<&str>| {
        withdraw(ctx, username, |user| {
            if user.email.as_deref() == Some(from) {
                user.email = to.map(str::to_string);
            }
        })
        .await
    };
    replace(lost, previous).await?;
    if let Some(previous) = previous
        && !access::confirm_email(ctx.backend().as_ref(), &ctx.cipher, previous, username).await?
    {
        replace(previous, None).await?;
        access::release_email(ctx.backend().as_ref(), &ctx.cipher, previous, username).await;
    }
    // Still theirs when it was lost to a secondary address.
    access::release_email(ctx.backend().as_ref(), &ctx.cipher, lost, username).await;
    invalidate_cached_signatures(ctx).await;
    Ok(())
}

/// [`set_email`] for the account's own owner rather than an admin.
///
/// Refused outright while OIDC is configured, and deliberately checked here
/// rather than at the call site: OIDC resolves a login to a `User` by its
/// primary address, so a self-assignable one lets anybody claim an address
/// a colleague hasn't logged in with *yet* and receive their session when
/// they do. The email index only rejects addresses already claimed, which
/// is exactly the case that attack avoids. Nothing about re-authentication
/// helps — the attacker is the legitimate owner of their own account.
///
/// With no OIDC client wired, the address is not an identity key at all:
/// it feeds commit-author matching and nothing that grants access, so
/// there's no identity to steal and an account may set its own. If an
/// operator later turns OIDC on, addresses set this way become
/// login-relevant — which is the same trust decision they make for every
/// address an admin assigned by hand, and theirs to make knowingly.
///
/// Verifying ownership by mailing a confirmation link would lift the
/// restriction, and is the reason this is a hard refusal rather than a
/// warning: there is no mail transport in this codebase to send one with.
pub async fn set_own_email(
    ctx: &AppContext,
    username: &str,
    email: Option<&str>,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    if ctx.oidc.is_some() {
        return Err(Unwritten::new(gitquarry_i18n::shared::auth::primary_email_is_admin_managed(locale)).into());
    }
    set_email(ctx, username, email, locale).await
}

/// `password_plain: None` clears the password (SSH/OIDC-only afterward).
/// `Err` if `username` doesn't exist.
pub async fn set_password(
    ctx: &AppContext,
    username: &str,
    password_plain: Option<&str>,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let (mut user, etag) = require_user(ctx, username, locale).await?;
    let password_hash = password_plain.map(password::hash_password).transpose()?;
    let delta = match (user.password_hash.is_some(), password_hash.is_some()) {
        (false, true) => 1,
        (true, false) => -1,
        _ => 0,
    };
    user.password_hash = password_hash;
    // Any session issued under the old password stops being accepted — see
    // `User::session_epoch`. Changing a password is the standard response to
    // "someone else may be in my account", so it has to actually evict them
    // rather than leaving their sealed cookie good for the rest of its TTL.
    user.session_epoch = user.session_epoch.wrapping_add(1);
    let cas = access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await?;
    if cas == Cas::Ok && delta != 0 {
        access::bump_password_login_count(ctx.backend().as_ref(), &ctx.cipher, delta).await;
    }
    Ok(cas)
}

/// `quota_bytes: None` clears the limit (unlimited) — same "empty means
/// unset" shape [`set_password`]'s `None` already has.
pub async fn set_storage_quota(
    ctx: &AppContext,
    username: &str,
    quota_bytes: Option<u64>,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let (mut user, etag) = require_user(ctx, username, locale).await?;
    user.storage_quota_bytes = quota_bytes;
    access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await
}

/// Context of the error of [`set_admin`] that left tokens with permissions over the
/// instance, or that create repos in any namespace, to somebody who isn't an instance
/// admin, nor becomes one with them. Neither does anything meanwhile.
#[derive(Debug, Clone, Copy)]
pub struct AdminTokensKept;

impl std::fmt::Display for AdminTokensKept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "the account is no instance admin, but some of its tokens with admin permissions, or that create repos in \
             any namespace, couldn't be revoked or limited: neither works meanwhile, and making the change again \
             retries",
        )
    }
}

/// Makes `username` an instance admin or, with `on` unset, no longer one. Either
/// can be repeated.
///
/// Whoever stops being one loses their tokens with permissions over the instance or
/// that create repos in any namespace ([`pat::take_instance_reach`]), whole, once
/// the role is gone and no other can be made. Those left by a failure, or by a request that was making one meanwhile, go
/// before the account is an admin again, or it doesn't become one: otherwise they
/// would work again, forgotten. Those that only `repo:admin` lets create anywhere,
/// which somebody who never was an admin may have from an older release, stay
/// without that, or it would start to work, unseen; saying again that the account is
/// no admin revokes them. Adds them all to `changed`, also when it fails: whoever
/// asked has to audit them ([`pat::RoleTokens::record`]).
///
/// # Errors
///
/// `username` doesn't exist, the bucket failed, or the record keeps changing under
/// every attempt. [`AdminTokensKept`], with the account no admin whichever was asked.
pub async fn set_admin(
    ctx: &AppContext,
    username: &str,
    on: bool,
    changed: &mut pat::RoleTokens,
    locale: gitquarry_i18n::Locale,
) -> Result<()> {
    const MAX_ATTEMPTS: u32 = 5;
    for attempt in 1..=MAX_ATTEMPTS {
        // A cached record could say that the role is already as asked.
        let (user, etag) = access::get_user(ctx.latest_backend().as_ref(), &ctx.cipher, username).await?;
        let mut user = user.with_context(|| gitquarry_i18n::shared::auth::user_not_found(locale, username))?;
        if user.is_admin != on {
            if on {
                pat::take_instance_reach(ctx, &user.uid, true, changed)
                    .await
                    .context(AdminTokensKept)?;
            }
            user.is_admin = on;
            if access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await? == Cas::Conflict {
                crate::storage::cas_retry_backoff(attempt).await;
                continue;
            }
        }
        if !on {
            pat::take_instance_reach(ctx, &user.uid, false, changed)
                .await
                .context(AdminTokensKept)?;
        }
        return Ok(());
    }
    bail!("{}", gitquarry_i18n::shared::cas_conflict(locale))
}

/// One account-level display default, as `/_account/appearance` sets it.
/// Each value is one the web UI renders; an empty theme, density or locale
/// means no personal pick, while a text size is always one of the three.
#[derive(Debug, Clone, Copy)]
pub enum Preference<'a> {
    TextSize(&'a str),
    Theme(&'a str),
    Density(&'a str),
    Locale(&'a str),
}

/// Sets `preference` on `user`, in memory: the caller writes the record.
///
/// # Errors
///
/// A value the web UI doesn't render, with `user` left as it was.
pub fn set_preference(user: &mut User, preference: Preference<'_>, locale: gitquarry_i18n::Locale) -> Result<()> {
    use gitquarry_i18n::shared::auth as t;
    let (field, value) = match preference {
        Preference::TextSize(value) if matches!(value, "sm" | "md" | "lg") => (&mut user.text_size_default, value),
        Preference::TextSize(value) => bail!("{}", t::invalid_size(locale, value)),
        Preference::Theme(value) if matches!(value, "" | "dark" | "light") => (&mut user.theme_default, value),
        Preference::Theme(value) => bail!("{}", t::invalid_theme(locale, value)),
        Preference::Density(value) if matches!(value, "" | "dense" | "airy") => (&mut user.density_default, value),
        Preference::Density(value) => bail!("{}", t::invalid_density(locale, value)),
        Preference::Locale(value) if matches!(value, "" | "es" | "en") => (&mut user.locale_default, value),
        Preference::Locale(value) => bail!("{}", t::invalid_locale(locale, value)),
    };
    *field = value.to_string();
    Ok(())
}

/// Beside [`set_admin`], a separate, narrower delegation (peer
/// link/unlink/ban/access-level management, `/_peers`) rather than full
/// `is_admin` (`docs/federation-binary-split-concept.md` section 6).
pub async fn toggle_federation_moderator(
    ctx: &AppContext,
    username: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let (mut user, etag) = require_user(ctx, username, locale).await?;
    user.is_federation_moderator = !user.is_federation_moderator;
    access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await
}

/// Adds `pubkey` to `username`'s record. One the record already holds isn't
/// stored twice, and adding it again finishes an add that failed halfway.
///
/// # Errors
///
/// `pubkey` doesn't parse, `username` doesn't exist, or the key is another
/// account's, also when that one added it at the same time and took the claim
/// first: `username` is left without it then. A claim that couldn't be
/// confirmed is an error too, with the key stored.
pub async fn add_pubkey(ctx: &AppContext, username: &str, pubkey: &str, locale: gitquarry_i18n::Locale) -> Result<Cas> {
    let fingerprint = access::key_fingerprint(pubkey).map_err(Unwritten::from_check)?;
    if !access::claim_pubkey(ctx.backend().as_ref(), &ctx.cipher, &fingerprint, username).await? {
        return Err(AlreadyClaimed::Key(locale).into());
    }
    let backend = ctx.backend();
    let holds = |user: &User| user.fingerprints().any(|fp| fp == fingerprint);
    let stored = async {
        let (mut user, etag) = require_user(ctx, username, locale).await?;
        if holds(&user) {
            return Ok(Cas::Ok);
        }
        user.pubkeys.push(pubkey.to_string());
        access::put_user(backend.as_ref(), &ctx.cipher, &user, etag.as_deref()).await
    }
    .await;
    if !matches!(stored, Ok(Cas::Ok)) {
        access::release_pubkey(backend.as_ref(), &ctx.cipher, &fingerprint, username).await;
        return stored;
    }
    let confirmed = access::confirm_pubkey(backend.as_ref(), &ctx.cipher, &fingerprint, username)
        .await
        .context(StoredUnsettled(
            "key stored, but its claim couldn't be confirmed: add it again",
        ))?;
    if !confirmed {
        withdraw(ctx, username, |user| {
            user.pubkeys
                .retain(|k| access::key_fingerprint(k).map_or(true, |fp| fp != fingerprint));
        })
        .await
        .context(StoredUnsettled(
            "another account took the key meanwhile, and it couldn't be taken off this one: remove it",
        ))?;
        return Err(TakenBack::error(AlreadyClaimed::Key(locale)));
    }
    Ok(Cas::Ok)
}

/// Takes off `username`'s record, with `remove`, a value whose claim another
/// account won. An account that is gone holds nothing.
///
/// # Errors
///
/// The record couldn't be read or written, or kept changing: it still holds
/// the value.
async fn withdraw(ctx: &AppContext, username: &str, remove: impl Fn(&mut User)) -> Result<()> {
    const MAX_ATTEMPTS: u32 = 5;
    let backend = ctx.backend();
    for attempt in 1..=MAX_ATTEMPTS {
        let (Some(mut user), etag) = access::get_user(backend.as_ref(), &ctx.cipher, username).await? else {
            return Ok(());
        };
        remove(&mut user);
        match access::put_user(backend.as_ref(), &ctx.cipher, &user, etag.as_deref()).await? {
            Cas::Ok => return Ok(()),
            Cas::Conflict => crate::storage::cas_retry_backoff(attempt).await,
        }
    }
    bail!("the account {username} kept changing concurrently")
}

/// Takes the key with `fingerprint` off `username` and ends their web sessions.
///
/// # Errors
///
/// `username` doesn't exist or has no such key, with nothing changed: told as
/// done, a mistyped fingerprint would leave a leaked key working.
pub async fn remove_pubkey(
    ctx: &AppContext,
    username: &str,
    fingerprint: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let (mut user, etag) = require_user(ctx, username, locale).await?;
    let held = user.pubkeys.len();
    user.pubkeys
        .retain(|k| access::key_fingerprint(k).map(|fp| fp != fingerprint).unwrap_or(true));
    if user.pubkeys.len() == held {
        bail!("{}", gitquarry_i18n::shared::auth::no_such_ssh_key(locale));
    }
    // Removing a key is how an owner answers "this key leaked", so web
    // sessions issued while it was valid go too — see [`set_password`].
    user.session_epoch = user.session_epoch.wrapping_add(1);
    let cas = access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await?;
    if cas == Cas::Ok {
        access::release_pubkey(ctx.backend().as_ref(), &ctx.cipher, fingerprint, username).await;
    }
    Ok(cas)
}

/// Ends every web session of `username`, the caller's own included: the
/// "sign out everywhere" action, and what each credential removal does on
/// its way out. Bumps `User::session_epoch` and touches nothing else.
///
/// Retries a lost CAS instead of handing [`Cas::Conflict`] back, because a
/// caller that reports "signed out" over a conflict leaves the very session
/// it meant to kill alive; any concurrent edit only changes other fields,
/// so re-reading and bumping again is always right.
///
/// # Errors
///
/// `username` doesn't exist, storage fails, or the record keeps changing
/// under every attempt.
pub async fn revoke_sessions(ctx: &AppContext, username: &str, locale: gitquarry_i18n::Locale) -> Result<()> {
    const ATTEMPTS: usize = 5;
    for _ in 0..ATTEMPTS {
        let (mut user, etag) = require_user(ctx, username, locale).await?;
        user.session_epoch = user.session_epoch.wrapping_add(1);
        if access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await? == Cas::Ok {
            return Ok(());
        }
    }
    bail!("{}", gitquarry_i18n::shared::cas_conflict(locale))
}

/// Most saved issue filters one user keeps, across every repo.
pub const MAX_SAVED_FILTERS: usize = 20;

/// Longest saved-filter name, in characters.
pub const MAX_FILTER_NAME_CHARS: usize = 40;

/// A saved filter refused for what the user sent, with the localized reason;
/// any other `Err` from the filter functions is a fault, not for the user's eyes.
#[derive(Debug)]
pub struct FilterRefused(pub String);

impl std::fmt::Display for FilterRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FilterRefused {}

/// Saves `query` as the filter `name` on `repo` for `username`, replacing the
/// one of that name there. The query must parse with the issue query syntax,
/// so a stored filter can't later fail to open.
///
/// Retries a lost CAS: a concurrent edit of another field doesn't change what
/// this one means.
///
/// # Errors
///
/// [`FilterRefused`] for an empty, over-long or control-character `name`; a `query` that is empty,
/// over `gitquarry_wire::tracker::MAX_QUERY_BYTES` or doesn't parse; adding a
/// new name when the user already has [`MAX_SAVED_FILTERS`]; `username`
/// missing; storage failing or the record changing under every attempt.
pub async fn save_filter(
    ctx: &AppContext,
    username: &str,
    repo: &Uid,
    name: &str,
    query: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<()> {
    use gitquarry_i18n::shared::auth as t;
    let name = name.trim();
    let query = query.trim();
    if name.is_empty() || name.chars().count() > MAX_FILTER_NAME_CHARS || name.chars().any(char::is_control) {
        return Err(FilterRefused(t::invalid_filter_name(locale, MAX_FILTER_NAME_CHARS)).into());
    }
    if query.is_empty()
        || query.len() > gitquarry_wire::tracker::MAX_QUERY_BYTES
        || query.parse::<gitquarry_wire::tracker::IssueQuery>().is_err()
    {
        return Err(FilterRefused(t::invalid_filter_query(locale)).into());
    }
    const ATTEMPTS: usize = 5;
    for _ in 0..ATTEMPTS {
        let (mut user, etag) = require_user(ctx, username, locale).await?;
        if let Some(existing) = user
            .saved_filters
            .iter_mut()
            .find(|f| f.repo == *repo && f.name == name)
        {
            existing.query = query.to_string();
        } else if user.saved_filters.len() >= MAX_SAVED_FILTERS {
            return Err(FilterRefused(t::too_many_filters(locale, MAX_SAVED_FILTERS)).into());
        } else {
            user.saved_filters.push(SavedFilter {
                repo: repo.clone(),
                name: name.to_string(),
                query: query.to_string(),
            });
        }
        if access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await? == Cas::Ok {
            return Ok(());
        }
    }
    bail!("{}", gitquarry_i18n::shared::cas_conflict(locale))
}

/// Deletes the filter `name` of `repo` from `username`; a missing one is not
/// an error, so a double click or a stale page does nothing.
///
/// # Errors
///
/// `username` missing, storage failing or the record changing under every
/// attempt.
pub async fn delete_filter(
    ctx: &AppContext,
    username: &str,
    repo: &Uid,
    name: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<()> {
    const ATTEMPTS: usize = 5;
    for _ in 0..ATTEMPTS {
        let (mut user, etag) = require_user(ctx, username, locale).await?;
        let before = user.saved_filters.len();
        user.saved_filters.retain(|f| !(f.repo == *repo && f.name == name));
        if user.saved_filters.len() == before
            || access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await? == Cas::Ok
        {
            return Ok(());
        }
    }
    bail!("{}", gitquarry_i18n::shared::cas_conflict(locale))
}

/// No global uniqueness claim, unlike [`add_pubkey`] — see [`crate::auth::entities::User::gpg_keys`]'s
/// own doc comment for why. `Err` (via [`gitquarry_gpg::fingerprint`]) if
/// `armored_key` isn't a well-formed OpenPGP public key block or holds a
/// private key, without repeating it; the
/// fingerprint it returns is what gets stored alongside the key, once,
/// rather than re-derived by every future render/removal. `Err` too for a key
/// `username` already has, which is replaced by removing it first.
pub async fn add_gpg_key(
    ctx: &AppContext,
    username: &str,
    armored_key: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let fingerprint = gitquarry_gpg::fingerprint(armored_key).await.map_err(|e| {
        if e.is::<gitquarry_gpg::NotAPublicKey>() {
            Unwritten::new(gitquarry_i18n::shared::auth::not_a_public_gpg_key(locale)).into()
        } else {
            e
        }
    })?;
    let (mut user, etag) = require_user(ctx, username, locale).await?;
    if user.gpg_keys.iter().any(|held| held.fingerprint == fingerprint) {
        return Err(Unwritten::new(gitquarry_i18n::shared::auth::gpg_key_already_held(locale, &fingerprint)).into());
    }
    user.gpg_keys.push(crate::auth::entities::GpgKeyEntry {
        armored: armored_key.to_string(),
        fingerprint,
    });
    let cas = access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await?;
    if cas == Cas::Ok {
        invalidate_cached_signatures(ctx).await;
    }
    Ok(cas)
}

/// # Errors
///
/// `username` doesn't exist or has no key with `fingerprint`.
pub async fn remove_gpg_key(
    ctx: &AppContext,
    username: &str,
    fingerprint: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let (mut user, etag) = require_user(ctx, username, locale).await?;
    let held = user.gpg_keys.len();
    user.gpg_keys.retain(|k| k.fingerprint != fingerprint);
    if user.gpg_keys.len() == held {
        bail!("{}", gitquarry_i18n::shared::auth::no_such_gpg_key(locale));
    }
    let cas = access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await?;
    if cas == Cas::Ok {
        invalidate_cached_signatures(ctx).await;
    }
    Ok(cas)
}

/// Takes the private keys off `username`'s GPG keys and returns the fingerprint
/// of each one removed: none if the account is gone or holds no private key. A
/// public key stays, also one with the fingerprint of a removed key.
///
/// Retries a lost CAS on the record as it is by then, so a concurrent edit is
/// kept. Takes the bucket, not an [`AppContext`], because `gitquarry fsck` has
/// only that.
///
/// # Errors
///
/// The record couldn't be read or written, or kept changing: it still holds
/// what it held.
pub async fn remove_private_gpg_keys(backend: &dyn Backend, cipher: &Cipher, username: &str) -> Result<Vec<String>> {
    const MAX_ATTEMPTS: u32 = 5;
    for attempt in 1..=MAX_ATTEMPTS {
        let (Some(mut user), etag) = access::get_user(backend, cipher, username).await? else {
            return Ok(Vec::new());
        };
        let removed: Vec<String> = user
            .gpg_keys
            .extract_if(.., |key| gitquarry_gpg::holds_private_key(&key.armored))
            .map(|key| key.fingerprint)
            .collect();
        if removed.is_empty() {
            return Ok(removed);
        }
        match access::put_user(backend, cipher, &user, etag.as_deref()).await? {
            Cas::Ok => {
                crate::storage::commit_sig::bump_signing_epoch(backend, cipher).await;
                return Ok(removed);
            }
            Cas::Conflict => crate::storage::cas_retry_backoff(attempt).await,
        }
    }
    bail!("the account {username} kept changing concurrently")
}

/// Sets (or, `perm: None`, clears) `username`'s per-repo grant for `repo` —
/// `repo == "*"` targets `default_permission` instead of a specific repo,
/// same convention `parse_repos_field` uses for the bulk form. `Err` if
/// `repo` doesn't name an existing repo (and isn't `"*"`) or `username`
/// doesn't exist.
pub async fn set_repo_perm(
    ctx: &AppContext,
    username: &str,
    repo: &str,
    perm: Option<Permission>,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    if repo == "*" {
        let (mut user, etag) = require_user(ctx, username, locale).await?;
        user.default_permission = perm;
        return access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await;
    }
    let repo_uid = crate::storage::settings::resolve_repo_name(ctx.backend().as_ref(), &ctx.cipher, repo).await?;
    match (repo_uid, perm) {
        // Through the repo side so the repo permission index follows: the
        // repo's own grid lists grantees from it, and a grant missing there
        // is live but can't be seen or revoked from the repo.
        (Some(repo_uid), perm) => crate::domain::repo::set_permission(ctx, &repo_uid, username, perm, locale).await,
        (None, Some(_)) => Err(Unwritten::new(gitquarry_i18n::shared::repo::repo_not_found(locale, repo)).into()),
        // No existence check to clear: if the repo was since renamed/deleted
        // there's no uid left to look up by name, but that's harmless — an
        // orphaned uid in `repos` never matches anyone's request (uids are
        // never reused).
        (None, None) => {
            require_user(ctx, username, locale).await?;
            Ok(Cas::Ok)
        }
    }
}

/// Starts (or restarts) TOTP enrollment: generates a fresh secret, stores it
/// unconfirmed (`totp_enabled` stays/becomes `false`), and returns it for the
/// caller to render as a QR/otpauth-URI. `Err` if 2FA is already enabled —
/// `disable_totp` must run first, so a fresh pending secret can never
/// silently replace a live one the user hasn't proven they still control.
pub async fn enable_totp(ctx: &AppContext, username: &str, locale: gitquarry_i18n::Locale) -> Result<(Cas, String)> {
    let (mut user, etag) = require_user(ctx, username, locale).await?;
    if user.totp_enabled {
        bail!("{}", gitquarry_i18n::shared::auth::totp_already_enabled(locale));
    }
    let secret = totp::generate_secret();
    user.totp_secret = Some(secret.clone());
    let cas = access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await?;
    Ok((cas, secret))
}

/// How many single-use recovery codes a fresh generation produces — enough
/// to last a good while without a TOTP device, not so many the list becomes
/// unwieldy to store somewhere safe. Same "not worth a config knob" call as
/// `domain::repo::DELETE_GRACE_SECS`.
const RECOVERY_CODE_COUNT: usize = 10;

/// Fresh plaintext codes plus their Argon2id hashes (same treatment as
/// `password::hash_password` gives an account password — these are typed by
/// hand at login exactly like one). The plaintext half is only ever handed
/// back to the caller for a one-time reveal, never stored.
fn fresh_recovery_codes() -> Result<(Vec<String>, Vec<String>)> {
    let mut plaintext = Vec::with_capacity(RECOVERY_CODE_COUNT);
    let mut hashed = Vec::with_capacity(RECOVERY_CODE_COUNT);
    for _ in 0..RECOVERY_CODE_COUNT {
        let code = totp::generate_recovery_code();
        hashed.push(password::hash_password(&code).context("hashing a freshly generated recovery code")?);
        plaintext.push(code);
    }
    Ok((plaintext, hashed))
}

/// Confirms a pending enrollment: verifies `code` against the currently
/// stored (unconfirmed) secret and, only on success, flips `totp_enabled`
/// and mints a fresh batch of recovery codes. `Err` if there's no pending
/// secret or the code doesn't verify — either way nothing about the user is
/// changed. The returned `Vec<String>` is the *plaintext* codes, for the
/// caller to show exactly once — [`User::totp_recovery_codes`] only ever
/// holds their hashes from this point on.
pub async fn confirm_totp(
    ctx: &AppContext,
    username: &str,
    code: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<(Cas, Vec<String>)> {
    let (mut user, etag) = require_user(ctx, username, locale).await?;
    let secret = user
        .totp_secret
        .as_deref()
        .with_context(|| gitquarry_i18n::shared::auth::no_pending_totp_enrollment(locale))?;
    let Some(step) = totp::matching_step(secret, code) else {
        bail!("{}", gitquarry_i18n::shared::auth::incorrect_code(locale));
    };
    let (plaintext, hashed) = fresh_recovery_codes()?;
    user.totp_enabled = true;
    // This code is spent too: it must not sign in or confirm anything next.
    user.totp_last_step = step;
    user.totp_recovery_codes = hashed;
    // Turning 2FA on is a statement about who may hold this account, so
    // every session that predates it goes — same reasoning as
    // [`set_password`]'s own bump. A session issued before enrollment was
    // established with one factor and would otherwise outlive the decision
    // to require two.
    user.session_epoch = user.session_epoch.wrapping_add(1);
    let cas = access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await?;
    Ok((cas, plaintext))
}

/// Discards whatever recovery codes exist and mints a fresh batch — the
/// self-service response to "I've used most of them" or "I think someone
/// saw my list". `Err` if 2FA isn't even enabled (nothing to regenerate
/// codes for). No re-auth check here, same split [`disable_totp`]'s own doc
/// comment describes: the caller (`auth::web::security`'s self-service
/// action) checks the account password or a live code first.
pub async fn regenerate_recovery_codes(
    ctx: &AppContext,
    username: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<(Cas, Vec<String>)> {
    let (mut user, etag) = require_user(ctx, username, locale).await?;
    if !user.totp_enabled {
        bail!("{}", gitquarry_i18n::shared::auth::no_pending_totp_enrollment(locale));
    }
    let (plaintext, hashed) = fresh_recovery_codes()?;
    user.totp_recovery_codes = hashed;
    let cas = access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await?;
    Ok((cas, plaintext))
}

/// Checks `code` against `username`'s stored recovery-code hashes and, on a
/// match, removes it (one-time use) and saves — `Ok(true)` only once the
/// removal itself is persisted, so a match that then lost a concurrent CAS
/// race to another login attempt correctly reports failure rather than
/// letting the same code work twice. `Ok(false)` for no match, a user with
/// 2FA off, or a user that doesn't exist — `gitquarry_webui::auth::web::login` treats
/// every one of those identically to a wrong TOTP code, never leaking which.
pub async fn consume_recovery_code(ctx: &AppContext, username: &str, code: &str) -> Result<bool> {
    let (Some(mut user), etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username).await? else {
        return Ok(false);
    };
    if !user.totp_enabled {
        return Ok(false);
    }
    let mut matched = None;
    for (at, hash) in user.totp_recovery_codes.iter().enumerate() {
        if crate::auth::password::verify_password(code, hash).await {
            matched = Some(at);
            break;
        }
    }
    let Some(matched_at) = matched else {
        return Ok(false);
    };
    user.totp_recovery_codes.remove(matched_at);
    Ok(access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await? == Cas::Ok)
}

/// Records `step` as the newest TOTP step spent, by a sign-in or by whoever
/// confirmed who they are with its code, so the same code can't be presented
/// twice inside its validity window, to this process or to another on the same
/// bucket. `Ok(false)` if the stored record moved underneath us (another
/// attempt racing this one) or already sits at or past `step` — either way the
/// caller must treat this attempt as failed, which is what makes the check a
/// real one-shot rather than an advisory note.
pub async fn record_totp_step(ctx: &AppContext, username: &str, step: u64) -> Result<bool> {
    let (Some(mut user), etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username).await? else {
        return Ok(false);
    };
    if step <= user.totp_last_step {
        return Ok(false);
    }
    user.totp_last_step = step;
    Ok(access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await? == Cas::Ok)
}

/// Takes back a [`record_totp_step`] of `step`, for a caller whose change
/// wrote nothing after all. Only the code of `step` counts again: those before
/// it stay spent, and nothing happens if a later one has been spent since.
/// `Ok(false)` if the code is still spent.
pub async fn return_totp_step(ctx: &AppContext, username: &str, step: u64) -> Result<bool> {
    // Past the caches: what the change lost to may have been a write of this
    // very account.
    let (Some(mut user), etag) = access::get_user(ctx.latest_backend().as_ref(), &ctx.cipher, username).await? else {
        return Ok(false);
    };
    if user.totp_last_step != step {
        return Ok(false);
    }
    user.totp_last_step = step.saturating_sub(1);
    Ok(access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await? == Cas::Ok)
}

/// Disables 2FA and clears the secret plus every recovery code. No re-auth
/// check happens here — that's the caller's job: `auth::web::security`'s
/// self-service action checks the account password or a live code before
/// calling this; `auth::web::users`' admin action checks the admin's own, as
/// the break-glass path for a user who lost their device *and* every recovery
/// code (or never had 2FA confirmed at all).
pub async fn disable_totp(ctx: &AppContext, username: &str, locale: gitquarry_i18n::Locale) -> Result<Cas> {
    let (mut user, etag) = require_user(ctx, username, locale).await?;
    user.totp_secret = None;
    user.totp_enabled = false;
    user.totp_recovery_codes = Vec::new();
    // Also a credential change, so whatever sessions existed stop counting.
    user.session_epoch = user.session_epoch.wrapping_add(1);
    access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await
}

/// `Err` if `email` doesn't parse or is already claimed by a different
/// user (as either their primary `email` or one of their own
/// `secondary_emails`), also by one adding it at the same time — same shape
/// [`add_pubkey`] has for fingerprints.
pub async fn add_secondary_email(
    ctx: &AppContext,
    username: &str,
    email: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let email = crate::validate::validate_secondary_email(email)?;
    if !access::claim_secondary_email(ctx.backend().as_ref(), &ctx.cipher, &email, username).await? {
        return Err(AlreadyClaimed::Email(locale).into());
    }
    let backend = ctx.backend();
    let stored = async {
        let (mut user, etag) = require_user(ctx, username, locale).await?;
        user.secondary_emails.insert(email.clone());
        access::put_user(backend.as_ref(), &ctx.cipher, &user, etag.as_deref()).await
    }
    .await;
    if !matches!(stored, Ok(Cas::Ok)) {
        access::release_secondary_email(backend.as_ref(), &ctx.cipher, &email, username).await;
        return stored;
    }
    invalidate_cached_signatures(ctx).await;
    let confirmed = access::confirm_secondary_email(backend.as_ref(), &ctx.cipher, &email, username)
        .await
        .context(StoredUnsettled(
            "address stored, but its claim couldn't be confirmed: add it again",
        ))?;
    if !confirmed {
        withdraw(ctx, username, |user| {
            user.secondary_emails.remove(&email);
        })
        .await
        .context(StoredUnsettled(
            "another account took the address meanwhile, and it couldn't be taken off this one: remove it",
        ))?;
        access::release_secondary_email(backend.as_ref(), &ctx.cipher, &email, username).await;
        invalidate_cached_signatures(ctx).await;
        return Err(TakenBack::error(AlreadyClaimed::Email(locale)));
    }
    Ok(Cas::Ok)
}

/// # Errors
///
/// `username` doesn't exist or `email` is none of their additional addresses.
pub async fn remove_secondary_email(
    ctx: &AppContext,
    username: &str,
    email: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let (mut user, etag) = require_user(ctx, username, locale).await?;
    if !user.secondary_emails.remove(email) {
        bail!("{}", gitquarry_i18n::shared::auth::no_such_secondary_email(locale));
    }
    let cas = access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await?;
    if cas == Cas::Ok {
        access::release_secondary_email(ctx.backend().as_ref(), &ctx.cipher, email, username).await;
        invalidate_cached_signatures(ctx).await;
    }
    Ok(cas)
}

/// Stores `content_type` (already sniffed/validated by the caller via
/// `validate::sniff_avatar_content_type`) as `username`'s avatar mime and
/// uploads the already-written `source` file to the avatar blob store. The
/// blob upload happens before the metadata write, to an object of its own, as
/// `domain::release::add_asset` does for release assets: on `Cas::Conflict` the
/// image in use is untouched and the new one is deleted, and a `User` never
/// points at a blob that wasn't uploaded.
pub async fn set_avatar(
    ctx: &AppContext,
    username: &str,
    content_type: &str,
    source: &std::path::Path,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let (mut user, etag) = require_user(ctx, username, locale).await?;
    let avatars = ctx.avatar_remote();
    let replaced = user.avatar_object_name().to_string();
    let object = unique_avatar_object(username);
    avatars.upload_avatar(&object, source).await?;
    user.avatar_content_type = Some(content_type.to_string());
    user.avatar_object = Some(object.clone());
    // An `Err` may have landed anyway, so then neither image can be deleted.
    let cas = access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await?;
    let unused = match cas {
        Cas::Ok => &replaced,
        Cas::Conflict => &object,
    };
    // One that stays is in the log, and `gitquarry fsck` deletes it.
    let _ = avatars.delete_avatar(unused).await;
    Ok(cas)
}

/// Self-service revert to the generated identicon. The metadata flip
/// (`avatar_content_type = None`) is what actually stops the avatar from
/// being served/shown — the blob is deleted afterward, same "metadata first,
/// blob cleanup can't corrupt anything if lost" ordering
/// `Remote::delete_asset` uses.
///
/// # Errors
///
/// The account couldn't be read or written, with nothing changed; or
/// [`AvatarImageKept`], with the avatar already removed from it.
pub async fn remove_avatar(ctx: &AppContext, username: &str, locale: gitquarry_i18n::Locale) -> Result<Cas> {
    let (mut user, etag) = require_user(ctx, username, locale).await?;
    let object = user.avatar_object_name().to_string();
    user.avatar_content_type = None;
    user.avatar_object = None;
    let cas = access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref()).await?;
    if cas == Cas::Ok {
        ctx.avatar_remote()
            .delete_avatar(&object)
            .await
            .context(AvatarImageKept)?;
    }
    Ok(cas)
}

/// Checks that `username`, typed by `actor`, names an account, counting a miss
/// against `actor` ([`crate::auth::username_lookups`]). A route a non-admin
/// reaches calls this before a domain function that answers for an unknown
/// name (`domain::repo::set_permission`, [`super::group::set_member`]).
/// Admins are not limited: they can list every account.
///
/// # Errors
///
/// A user-facing message when the name matches nobody or `actor` is over the
/// limit; a storage failure otherwise.
pub async fn check_named_user(
    ctx: &AppContext,
    actor: &User,
    username: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<()> {
    if actor.is_admin {
        return Ok(());
    }
    let lookup = async { Ok(access::get_user(ctx.backend().as_ref(), &ctx.cipher, username).await?.0) };
    match ctx.username_lookups.find(&actor.username, lookup).await? {
        Lookup::Found(_) => Ok(()),
        Lookup::Unknown => bail!("{}", gitquarry_i18n::shared::auth::user_not_found(locale, username)),
        Lookup::Refused { .. } => bail!("{}", gitquarry_i18n::shared::auth::too_many_unknown_users(locale)),
    }
}

async fn require_user(
    ctx: &AppContext,
    username: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<(User, Option<String>)> {
    let (user, etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username).await?;
    let user = user.with_context(|| gitquarry_i18n::shared::auth::user_not_found(locale, username))?;
    Ok((user, etag))
}

/// Parses `"repo1:write,repo2:read,*:read"` into (explicit per-repo grants,
/// resolved to each repo's uid; the `"*"` default, split out into its own
/// return value since `User::repos` is uid-keyed and has no string value
/// left to safely reserve as a sentinel the way `"*"` was). Every named repo
/// must currently exist — a real tightening from the old scheme, which
/// never validated a repo name at all and just carried it as inert dead
/// text forever if it was wrong.
async fn parse_repos_field(
    ctx: &AppContext,
    s: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<(BTreeMap<Uid, Permission>, Option<Permission>)> {
    let mut repos = BTreeMap::new();
    let mut default_permission = None;
    for entry in s.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let (repo, perm) = entry
            .split_once(':')
            .ok_or_else(|| Unwritten::new(gitquarry_i18n::shared::auth::invalid_entry(locale, entry)))?;
        let repo = repo.trim();
        let perm = match perm.trim() {
            "guest" => Permission::Guest,
            "reporter" => Permission::Reporter,
            "developer" => Permission::Developer,
            "maintainer" => Permission::Maintainer,
            "owner" => Permission::Owner,
            other => {
                return Err(Unwritten::new(gitquarry_i18n::shared::auth::invalid_permission(locale, other)).into());
            }
        };
        if repo == "*" {
            default_permission = Some(perm);
            continue;
        }
        let uid = crate::storage::settings::resolve_repo_name(ctx.backend().as_ref(), &ctx.cipher, repo)
            .await?
            .ok_or_else(|| Unwritten::new(gitquarry_i18n::shared::repo::repo_not_found(locale, repo)))?;
        repos.insert(uid, perm);
    }
    Ok((repos, default_permission))
}

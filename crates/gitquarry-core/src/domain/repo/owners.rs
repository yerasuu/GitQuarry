//! Who a namespace belongs to and who may put a repo in it or take one out.

use crate::app::AppContext;
use crate::auth::access;
use crate::auth::entities::User;
use crate::auth::token_permissions::CreateIn;
use crate::crypto::Cipher;
use crate::storage::Backend;
use crate::storage::entities::OwnerRef;
use crate::storage::settings;
use crate::storage::uid::Uid;
use anyhow::Result;

/// Resolves a namespace string (a form field naming a username or group) to
/// the [`OwnerRef`] it names — user tried first, then group, matching
/// [`access::reserve_namespace`]'s "never both" invariant. `None` if
/// neither exists. Existence only: who may put a repo there is for
/// [`new_repo_owner`], [`token_repo_owner`], [`fork_owner`] and
/// [`transfer_target`] to say.
pub async fn resolve_owner_ref(ctx: &AppContext, namespace: &str) -> Result<Option<OwnerRef>> {
    owner_called(ctx.backend().as_ref(), &ctx.cipher, namespace).await
}

/// [`resolve_owner_ref`] for a caller with a bucket and no [`AppContext`].
pub(in crate::domain) async fn owner_called(
    backend: &dyn Backend,
    cipher: &Cipher,
    namespace: &str,
) -> Result<Option<OwnerRef>> {
    if let Some(user) = access::get_user(backend, cipher, namespace).await?.0 {
        return Ok(Some(OwnerRef::User(user.uid)));
    }
    if let Some(group) = access::get_group(backend, cipher, namespace).await?.0 {
        return Ok(Some(OwnerRef::Group(group.uid)));
    }
    Ok(None)
}

/// The owner a repo at `full_name` gets from its own namespace segment (the
/// whole name for a repo with none), as [`resolve_owner_ref`] resolves it.
/// Only for a repo being made or moved there: one that is already there keeps
/// the owner it has on record, as its namespace may have passed to somebody else
/// since.
///
/// # Errors
///
/// Storage failures reading the user or group.
pub async fn namespace_owner(ctx: &AppContext, full_name: &str) -> Result<Option<OwnerRef>> {
    let namespace = full_name.rsplit_once('/').map_or(full_name, |(ns, _)| ns);
    resolve_owner_ref(ctx, namespace).await
}

/// The owner a fork by `me` into `namespace` gets: `me` for their own
/// username, or a group `me` may manage. `None` for anything else, a
/// namespace that doesn't exist included, so a fork can't land in someone
/// else's namespace and the answer doesn't tell which groups exist.
///
/// # Errors
///
/// Storage failures reading the group or its ancestors.
pub async fn fork_owner(ctx: &AppContext, me: &User, namespace: &str) -> Result<Option<OwnerRef>> {
    if namespace == me.username {
        return Ok(Some(OwnerRef::User(me.uid.clone())));
    }
    let backend = ctx.backend();
    if !access::can_manage_group_for(backend.as_ref(), &ctx.cipher, &me.username, namespace).await? {
        return Ok(None);
    }
    let group = access::get_group(backend.as_ref(), &ctx.cipher, namespace).await?.0;
    Ok(group.map(|g| OwnerRef::Group(g.uid)))
}

/// The owner a repo moved by `me` into `namespace` gets: the same answer as
/// [`fork_owner`], plus any existing namespace for a global admin. A move
/// into another person's personal namespace is refused even when it exists,
/// because there is no acceptance step on their side; `None` covers that, a
/// group `me` doesn't manage and a namespace that doesn't exist alike, so a
/// refusal doesn't tell which of them it was.
///
/// Only the destination is decided here: the caller must already have
/// checked that `me` may manage the repo's members
/// (`access::can_manage_repo_members`). The operator CLI moves without an
/// actor and so never calls this.
///
/// # Errors
///
/// Storage failures reading the user, the group or its ancestors.
pub async fn transfer_target(ctx: &AppContext, me: &User, namespace: &str) -> Result<Option<OwnerRef>> {
    if me.is_admin {
        return resolve_owner_ref(ctx, namespace).await;
    }
    fork_owner(ctx, me, namespace).await
}

/// The owner a repo that `me` makes in `namespace` gets: [`fork_owner`]'s answer,
/// plus any existing namespace for a global admin.
///
/// # Errors
///
/// Storage failures reading the user, the group or its ancestors.
pub async fn new_repo_owner(ctx: &AppContext, me: &User, namespace: &str) -> Result<Option<OwnerRef>> {
    transfer_target(ctx, me, namespace).await
}

/// [`new_repo_owner`] for a token of `me` that makes repos in `places`, by the
/// backend in scope. `None` alike for a namespace the token isn't held to, one
/// `me` doesn't own and one that doesn't exist, but for an instance admin's
/// [`CreateIn::Instance`], who may see them all.
///
/// A group is told by its uid all the way up, never by its name: one made again
/// under a listed one's name, or put inside it by name alone, is another group.
///
/// # Errors
///
/// Storage failures reading the user, the group or its ancestors.
pub async fn token_repo_owner(
    ctx: &AppContext,
    me: &User,
    places: &CreateIn,
    namespace: &str,
) -> Result<Option<OwnerRef>> {
    let listed = match places {
        CreateIn::Instance if me.is_admin => return resolve_owner_ref(ctx, namespace).await,
        CreateIn::Instance => return Ok(None),
        CreateIn::Own => None,
        CreateIn::Listed(places) => Some(places),
    };
    let is_open = |uid: &Uid| listed.is_none_or(|places| places.contains(uid));
    if namespace == me.username {
        return Ok(is_open(&me.uid).then(|| OwnerRef::User(me.uid.clone())));
    }
    let backend = ctx.backend();
    let Some(group) = access::get_group(backend.as_ref(), &ctx.cipher, namespace).await?.0 else {
        return Ok(None);
    };
    let enclosing = access::enclosing_groups(backend.as_ref(), &ctx.cipher, namespace, &group.uid).await?;
    let allowed = access::owns_group(&me.uid, &enclosing) && enclosing.iter().any(|group| is_open(&group.uid));
    Ok(allowed.then_some(OwnerRef::Group(group.uid)))
}

/// The owner the repo `uid` has after `me` renames it inside `namespace`, where it
/// is: the one on record, whoever has the namespace now. A repo with none gets
/// whoever that is, which takes running the namespace of the repo, or an admin:
/// `None` for anyone else. No `me` is the operator.
///
/// # Errors
///
/// Storage failures reading the repo's config, the user or the group.
pub async fn owner_after_rename(
    ctx: &AppContext,
    me: Option<&User>,
    uid: &Uid,
    namespace: &str,
) -> Result<Option<OwnerRef>> {
    let backend = ctx.backend();
    let (config, _etag) = settings::get_repo_config(backend.as_ref(), uid.as_str(), &ctx.cipher).await?;
    let recorded = config
        .owner
        .filter(|(OwnerRef::User(uid) | OwnerRef::Group(uid))| !uid.is_empty());
    if recorded.is_some() {
        return Ok(recorded);
    }
    match me {
        Some(me) if !can_move_out_of(ctx, me, uid).await? => Ok(None),
        Some(_) | None => resolve_owner_ref(ctx, namespace).await,
    }
}

/// Whether `me` may take the repo `uid` out of its namespace, the source side of a
/// move to another one: a global admin, the account whose namespace it is in, or a
/// manager of the group it belongs to (an `Owner` of an ancestor group counts), as
/// [`access::runs_namespace_of`] tells them from whoever took the name of a deleted
/// one. A repo-level `Owner` grant alone is not enough, because
/// the move hands the repo to a new owner and the namespace's owner loses
/// it; a rename inside the same namespace keeps the owner and doesn't need
/// this. Meant to be checked before [`transfer_target`], so a refusal here
/// says nothing about the destination.
///
/// # Errors
///
/// Storage failures reading the repo's config, the group or its ancestors.
pub async fn can_move_out_of(ctx: &AppContext, me: &User, uid: &Uid) -> Result<bool> {
    Ok(me.is_admin || access::runs_namespace_of(ctx.backend().as_ref(), &ctx.cipher, me, uid).await?)
}

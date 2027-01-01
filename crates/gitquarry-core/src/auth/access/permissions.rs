//! The actual grant-resolution logic: what [`Permission`] a user effectively
//! has on a repo, and the coarser "can manage this at all" checks built on
//! top of it.

use super::groups::{ancestor_group_chain, resolve_group_uid};
use super::users::get_user;
use crate::auth::entities::{Group, Permission, User};
use crate::crypto::Cipher;
use crate::storage::Backend;
use crate::storage::entities::{OwnerRef, RepoConfig, Visibility};
use crate::storage::settings::{find_repo_config, resolve_repo_name};
use crate::storage::uid::Uid;
use anyhow::Result;
use gitquarry_wire::tracker::{RepoReader, Viewer};

/// `username`'s effective permission for `repo` (identified by both its
/// display path, for namespace/group matching, and its stable `repo_uid`,
/// for the explicit-grant/default lookups on `user.repos`), given their own
/// `User` record, the `owner` its config names and — only if `repo`'s namespace names a [`Group`] — that
/// group's own record plus every group it is nested under (`chain`,
/// outermost first, from `access::ancestor_group_chain`). Resolves
/// namespace/group inheritance: an explicit per-repo grant on the user wins
/// first; then — per this module's "namespace is a username or a group,
/// never both" invariant — implicit `Owner` if `repo`'s namespace *is*
/// `username` itself (their own personal repo, same as creating it through
/// `/_new` already assumes — they can delete/transfer it, not just push) and
/// `owner` isn't somebody else, as it is in a repo left by a deleted account
/// or group whose name this one took;
/// else the highest tier any group in the chain grants them, which is
/// [`Group::role_of`] (group-wide, GitLab-shaped, and inherited downward: a
/// member of `acme` holds that tier in `acme/team` too) raised by any legacy
/// team still scoped to this one repo ([`Group::legacy_repo_role`]); then
/// the user's own `default_permission`. Pure/sync so it stays unit-testable
/// without a live per-entity fetch — [`effective_permission_for`] is the
/// async wrapper that actually fetches `user`/`chain`/`repo_uid` and calls
/// this.
///
/// A repo's namespace is everything before its *last* `/`, not its first:
/// `acme/team/web` lives in the `acme/team` subgroup, not in a group called
/// `acme` with a repo whose name contains a slash (nothing can create that —
/// `RepoConfig::full_name` is always `<namespace>/<slug>` with a
/// single-segment slug).
fn effective_permission(
    user: &User,
    chain: &[Group],
    repo: &str,
    repo_uid: &Uid,
    owner: Option<&OwnerRef>,
) -> Option<Permission> {
    repo_grant(user, chain, repo, repo_uid, owner).or(user.default_permission)
}

/// What [`effective_permission`] resolves before `default_permission`: the
/// explicit per-repo grant, ownership of the personal namespace, or what the
/// group chain grants. `None` means the user holds no grant on the repo, even
/// when their default tier would let them read it.
fn repo_grant(
    user: &User,
    chain: &[Group],
    repo: &str,
    repo_uid: &Uid,
    owner: Option<&OwnerRef>,
) -> Option<Permission> {
    if let Some(perm) = user.repos.get(repo_uid) {
        return Some(*perm);
    }
    if let Some((namespace, _repo_local)) = repo.rsplit_once('/') {
        // A name can pass to another account or group; a uid never does.
        let account = match owner {
            Some(OwnerRef::User(uid)) => Some(uid),
            Some(OwnerRef::Group(_)) | None => None,
        };
        if namespace == user.username {
            let own = owner.is_none() || account == Some(&user.uid);
            return own.then_some(Permission::Owner);
        }
        if account.is_some() {
            return None;
        }
        let inherited = chain
            .iter()
            .flat_map(|g| [g.role_of(&user.uid), g.legacy_repo_role(&user.uid, repo_uid)])
            .flatten()
            .max();
        if inherited.is_some() {
            return inherited;
        }
    }
    None
}

/// Whether `user` holds a grant on `repo` itself (see [`repo_grant`]), as
/// opposed to merely being able to read it through `default_permission` or
/// being a global admin. What a caller uses to confine a name a requester
/// typed (an assignee) to people with a stake in the repo, so the answer
/// can't be used to tell whether an arbitrary account exists.
///
/// # Errors
///
/// When the repo's group chain can't be read.
pub async fn holds_repo_grant(
    backend: &dyn Backend,
    cipher: &Cipher,
    user: &User,
    repo: &str,
    repo_uid: &Uid,
) -> Result<bool> {
    Ok(stored_repo_grant(backend, cipher, user, repo, repo_uid)
        .await?
        .is_some())
}

/// Whether an approval by `user` counts for a merge into `repo`: they hold a
/// grant on it as [`holds_repo_grant`] tells, above [`Permission::Guest`],
/// which doesn't even let them read the code they would approve.
///
/// # Errors
///
/// When the repo's group chain can't be read.
pub async fn approval_counts(
    backend: &dyn Backend,
    cipher: &Cipher,
    user: &User,
    repo: &str,
    repo_uid: &Uid,
) -> Result<bool> {
    let grant = stored_repo_grant(backend, cipher, user, repo, repo_uid).await?;
    Ok(grant.is_some_and(|permission| permission > Permission::Guest))
}

/// The owner that `repo_uid`'s config names; `None` for a repo that has none,
/// or that doesn't exist.
async fn stored_owner(backend: &dyn Backend, cipher: &Cipher, repo_uid: &Uid) -> Result<Option<OwnerRef>> {
    if repo_uid.is_empty() {
        return Ok(None);
    }
    let found = find_repo_config(backend, repo_uid.as_str(), cipher).await?;
    Ok(found
        .and_then(|(config, _etag)| config.owner)
        .filter(|(OwnerRef::User(uid) | OwnerRef::Group(uid))| !uid.is_empty()))
}

/// [`repo_grant`], with the group chain and the owner read from the bucket.
async fn stored_repo_grant(
    backend: &dyn Backend,
    cipher: &Cipher,
    user: &User,
    repo: &str,
    repo_uid: &Uid,
) -> Result<Option<Permission>> {
    let chain = match repo.rsplit_once('/') {
        Some((ns, _)) => ancestor_group_chain(backend, cipher, ns).await?,
        None => Vec::new(),
    };
    let owner = stored_owner(backend, cipher, repo_uid).await?;
    Ok(repo_grant(user, &chain, repo, repo_uid, owner.as_ref()))
}

/// `true` if `user` can manage the innermost group of `chain` — add/remove
/// members, change a member's tier, edit the group's own settings. That is
/// exactly "[`Permission::Owner`] anywhere in the chain", not a separate
/// owner list: group-wide `Owner` already implies delete/transfer on every
/// repo in the group (see [`can_manage_repo_members`]), so a second, weaker
/// notion of "runs the group" would have nothing left to withhold, and an
/// `Owner` of `acme` runs `acme/team` too — otherwise a subgroup could lock
/// its own parent out of it. Global admins always can, without being a
/// member at all. Distinct from repo *access* inside the group, which goes
/// through [`effective_permission`] instead. Pure/sync, same reasoning as
/// [`effective_permission`] — [`can_manage_group_for`] is the async wrapper.
///
/// Unconditionally `pub`, unlike [`effective_permission`]'s test-only
/// export: `webui::auth::web::group` already holds the chain it rendered the
/// page from, so going through the async wrapper there would re-fetch every
/// group in it just to answer a question the caller can already answer.
pub fn can_manage_group(user: Option<&User>, chain: &[Group]) -> bool {
    user.is_some_and(|u| u.is_admin || owns_group(&u.uid, chain))
}

/// The half of [`can_manage_group`] that membership grants, without the
/// global-admin bypass: for `/_api/v1`, where an admin's token gets that
/// bypass only through the `admin:write` scope.
pub fn owns_group(user_uid: &Uid, chain: &[Group]) -> bool {
    chain.iter().any(|g| g.role_of(user_uid) >= Some(Permission::Owner))
}

/// Whether `user` may know that the innermost group of `chain` exists: a
/// member at any tier of it or of an ancestor, or a global admin. Anyone else,
/// an anonymous viewer (`None`) included, must get the answer for a name
/// nobody has, public repos in the group or not. `chain` must be the group's
/// whole [`ancestor_group_chain`], or inherited members are left out.
pub fn can_see_group(user: Option<&User>, chain: &[Group]) -> bool {
    user.is_some_and(|u| u.is_admin || is_group_member(&u.uid, chain))
}

/// The half of [`can_see_group`] that membership grants, apart for the same
/// reason as [`owns_group`].
pub fn is_group_member(user_uid: &Uid, chain: &[Group]) -> bool {
    chain.iter().any(|g| g.role_of(user_uid).is_some())
}

/// `true` if `perm` (the caller's [`effective_permission`] on some repo)
/// authorizes managing that repo's settings — rename, description,
/// visibility, default branch, topics, protected branches/tags. Global
/// admins always can, regardless of `perm`.
pub fn can_manage_repo_settings(perm: Option<Permission>, is_admin: bool) -> bool {
    is_admin || perm >= Some(Permission::Maintainer)
}

/// `true` if `perm` authorizes the repo's most destructive/ownership-level
/// actions — delete, transfer, and granting/revoking any tier (including
/// `Maintainer`/`Owner`) on it to others. Global admins always can.
pub fn can_manage_repo_members(perm: Option<Permission>, is_admin: bool) -> bool {
    is_admin || perm >= Some(Permission::Owner)
}

/// `user`'s effective permission for `repo` — for a caller that already has
/// the acting `User` in hand (most do: it came from `login::current_user`
/// or an earlier `get_user` a few lines up) and would otherwise re-fetch
/// the exact same record by `username` right back through
/// [`effective_permission_for`]. Fetches nothing but (only if the repo's
/// namespace names a group) that one group's record and the repo's own config,
/// never the rest of the bucket's users/groups. See [`effective_permission`] for the actual
/// decision logic.
pub async fn effective_permission_for_user(
    backend: &dyn Backend,
    cipher: &Cipher,
    user: &User,
    repo: &str,
) -> Result<Option<Permission>> {
    let namespace = repo.rsplit_once('/').map(|(ns, _)| ns);
    let chain = match namespace {
        Some(ns) => ancestor_group_chain(backend, cipher, ns).await?,
        None => Vec::new(),
    };
    // `Uid::default()` (never a real repo's uid) if `repo` doesn't exist
    // yet — the explicit-grant/`default_permission` lookups on `user.repos`
    // just miss, same as today; namespace/group/team implicit grants (the
    // actual "can I push to create this" answer for a not-yet-existing
    // personal repo) don't depend on the repo existing at all, so
    // resolution failing here must never gate the whole function.
    let repo_uid = resolve_repo_name(backend, cipher, repo).await?.unwrap_or_default();
    let owner = stored_owner(backend, cipher, &repo_uid).await?;
    Ok(effective_permission(user, &chain, repo, &repo_uid, owner.as_ref()))
}

/// [`effective_permission_for_user`] for a caller that has read the config of the
/// repo `repo_uid`, called `repo`, and gives the `owner` in it. Reads nothing but the
/// groups in the name.
///
/// # Errors
///
/// A group can't be read.
pub(crate) async fn permission_by_config(
    backend: &dyn Backend,
    cipher: &Cipher,
    user: &User,
    repo: &str,
    repo_uid: &Uid,
    owner: Option<&OwnerRef>,
) -> Result<Option<Permission>> {
    let grant = grant_by_config(backend, cipher, user, repo, repo_uid, owner).await?;
    Ok(grant.or(user.default_permission))
}

/// [`permission_by_config`] without the user's `default_permission`, as
/// [`repo_grant`] tells it.
async fn grant_by_config(
    backend: &dyn Backend,
    cipher: &Cipher,
    user: &User,
    repo: &str,
    repo_uid: &Uid,
    owner: Option<&OwnerRef>,
) -> Result<Option<Permission>> {
    let chain = match repo.rsplit_once('/') {
        Some((namespace, _slug)) => ancestor_group_chain(backend, cipher, namespace).await?,
        None => Vec::new(),
    };
    let owner = owner.filter(|(OwnerRef::User(uid) | OwnerRef::Group(uid))| !uid.is_empty());
    Ok(repo_grant(user, &chain, repo, repo_uid, owner))
}

/// Who `user` is to the tracker of the repo `repo_uid`, whose config is `config`,
/// when somebody else names them there. `None` if they can't read the repo.
///
/// # Errors
///
/// A group in the repo's name can't be read.
pub(crate) async fn repo_reader(
    backend: &dyn Backend,
    cipher: &Cipher,
    user: &User,
    repo_uid: &Uid,
    config: &RepoConfig,
) -> Result<Option<RepoReader>> {
    let owner = config.owner.as_ref();
    let grant = grant_by_config(backend, cipher, user, &config.full_name, repo_uid, owner).await?;
    let permission = grant.or(user.default_permission);
    let can_read = match config.visibility {
        Visibility::Public | Visibility::Unlisted | Visibility::Limited => true,
        Visibility::Private => user.is_admin || permission >= Some(Permission::Reporter),
    };
    Ok(can_read.then(|| RepoReader {
        viewer: Viewer::account(user.uid.clone(), permission >= Some(Permission::Developer)),
        holds_role: grant.is_some(),
    }))
}

/// What tracker may show of the repo `repo_uid` to `user`, signed in on the web:
/// every confidential issue only to `Developer` or above there, whether by a
/// grant, a group or their `default_permission`. An instance administrator gets
/// nothing for being one. Goes by the uid and not by the repo's name, which may
/// have passed to another repo since the page resolved it.
///
/// Never as it is for a token, which also needs a permission of its own and is
/// held to its ceiling on the repo.
///
/// # Errors
///
/// The repo's config or a group in its name can't be read.
pub async fn session_viewer(backend: &dyn Backend, cipher: &Cipher, user: &User, repo_uid: &Uid) -> Result<Viewer> {
    let Some((config, _etag)) = find_repo_config(backend, repo_uid.as_str(), cipher).await? else {
        return Ok(Viewer::public());
    };
    let permission = permission_by_config(
        backend,
        cipher,
        user,
        &config.full_name,
        repo_uid,
        config.owner.as_ref(),
    )
    .await?;
    Ok(Viewer::account(
        user.uid.clone(),
        permission >= Some(Permission::Developer),
    ))
}

/// [`effective_permission_for_user`], for a caller that only has `username`
/// in hand (e.g. `git::ssh`'s auth path, before any `User` has been
/// fetched at all) and needs the one extra lookup that implies.
pub async fn effective_permission_for(
    backend: &dyn Backend,
    cipher: &Cipher,
    username: &str,
    repo: &str,
) -> Result<Option<Permission>> {
    let Some(user) = get_user(backend, cipher, username).await?.0 else {
        return Ok(None);
    };
    effective_permission_for_user(backend, cipher, &user, repo).await
}

/// `user`'s tier over a whole namespace rather than one repo — what a package
/// publish is authorized against, since a package belongs to its owner, not
/// to any repo (`docs/artifacts-concept.md`). `Owner` over their own user
/// namespace; over a group, the highest [`Group::role_of`] anywhere in its
/// chain, so membership inherits downward exactly as it does for the group's
/// repos in [`effective_permission`]. A group uid that resolves to nothing
/// holds no tier.
///
/// Deliberately no `user.default_permission` fallback, unlike
/// [`effective_permission`]: that default is a per-repo grant, and applying
/// it here would let every user publish under every namespace. Neither does
/// `is_admin` raise anything, matching the repo resolution.
///
/// # Errors
///
/// When the group or one of its ancestors can't be read (decrypt failure,
/// corruption, the backend): never folded into `None`, which is a denial.
pub async fn effective_namespace_permission_for_user(
    backend: &dyn Backend,
    cipher: &Cipher,
    user: &User,
    owner: &OwnerRef,
) -> Result<Option<Permission>> {
    match owner {
        OwnerRef::User(uid) => Ok((*uid == user.uid).then_some(Permission::Owner)),
        OwnerRef::Group(uid) => {
            let Some(group) = resolve_group_uid(backend, cipher, uid).await? else {
                return Ok(None);
            };
            let chain = ancestor_group_chain(backend, cipher, &group.name).await?;
            Ok(chain.iter().filter_map(|g| g.role_of(&user.uid)).max())
        }
    }
}

/// Whether `username` can manage `group_name` itself — fetches just the
/// acting user's own record plus the named group's and its ancestors'. See
/// [`can_manage_group`] for the actual decision logic.
pub async fn can_manage_group_for(
    backend: &dyn Backend,
    cipher: &Cipher,
    username: &str,
    group_name: &str,
) -> Result<bool> {
    let user = get_user(backend, cipher, username).await?.0;
    let chain = ancestor_group_chain(backend, cipher, group_name).await?;
    Ok(can_manage_group(user.as_ref(), &chain))
}

/// Whether `username` can manage `repo`'s settings. See
/// [`can_manage_repo_settings`] for the actual decision logic; reuses
/// [`effective_permission_for_user`] rather than re-deriving the
/// namespace/group resolution itself, and fetches `username`'s own record
/// once for both the `is_admin` check and the permission lookup.
pub async fn can_manage_repo_settings_for(
    backend: &dyn Backend,
    cipher: &Cipher,
    username: &str,
    repo: &str,
) -> Result<bool> {
    let Some(user) = get_user(backend, cipher, username).await?.0 else {
        return Ok(false);
    };
    let perm = effective_permission_for_user(backend, cipher, &user, repo).await?;
    Ok(can_manage_repo_settings(perm, user.is_admin))
}

/// Whether `username` can manage `repo`'s membership (delete/transfer/grant
/// any tier on it). See [`can_manage_repo_members`] for the actual decision
/// logic. Same single-fetch shape as [`can_manage_repo_settings_for`].
pub async fn can_manage_repo_members_for(
    backend: &dyn Backend,
    cipher: &Cipher,
    username: &str,
    repo: &str,
) -> Result<bool> {
    let Some(user) = get_user(backend, cipher, username).await?.0 else {
        return Ok(false);
    };
    let perm = effective_permission_for_user(backend, cipher, &user, repo).await?;
    Ok(can_manage_repo_members(perm, user.is_admin))
}

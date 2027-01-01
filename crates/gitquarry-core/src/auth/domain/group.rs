//! Every mutation of a [`crate::auth::entities::Group`] goes through here.
//! See [`crate::domain::repo`]'s doc comment for the `domain`/`web`
//! boundary this follows.
//!
//! `set_description`/`set_storage_quota`/`set_member`/`remove_member` all
//! take `&mut Group` rather than fetching and CAS-writing themselves —
//! `auth::web::groups` does one fetch, one mutation, one `put_group` per
//! form submit, so a single edit never costs more than one CAS write
//! regardless of which of these it calls. `create`/`delete` are the
//! exception: there's no existing record to mutate.

use super::claims::mark_attempt;
use crate::app::AppContext;
use crate::auth::access;
use crate::auth::entities::{Group, GroupIndexes, Permission, User};
use crate::storage::entities::OwnerRef;
use crate::storage::uid::Uid;
use crate::storage::{Cas, cas_retry_backoff, is_stored, settings};
use crate::unwritten::Unwritten;
use anyhow::{Context, Result, bail};
use gitquarry_wire::{PartialListing, without_contents};
use s3db::Entity;
use s3db::txn::{self, TxnOp};
use std::collections::{BTreeMap, BTreeSet};

/// Reserves the namespace (shared with [`crate::auth::entities::User`]
/// names) and writes the group object and the indexes that lead to it in one
/// create-only [`txn::run`] transaction — same reasoning as
/// [`crate::auth::domain::user::create`]: either all land or none does.
/// `None` if the resulting path is already taken (by a user, a group, a repo,
/// or a stray namespace entry), if a deleted account or group left repos under
/// it ([`settings::repos_left_under`]), or if `parent` was deleted meanwhile.
///
/// A repo's name and a deleted parent are other objects than the ones written
/// here, so both are checked again after the write, and [`delete`] and
/// `AppContext::create_repo` do the same on their side: whichever writes last
/// sees the other one. Of a repo and a group that see each other the repo gives
/// up, which this waits for.
///
/// `parent` nests this group inside an existing one: the stored `name`
/// becomes `<parent>/<segment>` — a group's name *is* its full path (see
/// [`Group`]'s doc comment) — and members of `parent` inherit their tier
/// here (`access::ancestor_group_chain`). `None` creates a top-level group.
///
/// `creator` starts as the group's sole [`Permission::Owner`] member —
/// without this, a group admin creates comes out with no members at all,
/// manageable only through the `is_admin` bypass
/// [`super::super::access::can_manage_group`] also grants; that's fine while
/// the creator stays a global admin, but silently strands the group the
/// moment they're demoted (nobody left who can add a member, since adding
/// one already needs to manage the group). Every other forge
/// (GitLab/GitHub/Codeberg groups and orgs, ...) makes the creator an owner
/// for the same reason.
///
/// # Errors
///
/// A write or a check failed, or the group had to be taken back and couldn't
/// be: it exists then.
pub async fn create(
    ctx: &AppContext,
    segment: &str,
    description: Option<String>,
    creator: Uid,
    parent: Option<&Group>,
    locale: gitquarry_i18n::Locale,
) -> Result<Option<Cas>> {
    let name = full_name(segment, parent, locale)?;
    // A group path and a repo path share one URL space (`/<namespace>/<name>`),
    // so a subgroup can't take a name a repo already holds — the namespace
    // reservation below only guards against other users/groups, which is the
    // other half of the same rule (`access::namespace_reserved`, checked by
    // `AppContext::create_repo`).
    if settings::repo_name_claim(ctx.backend().as_ref(), &ctx.cipher, &name)
        .await?
        .is_some()
        || settings::repos_left_under(ctx.backend().as_ref(), &ctx.cipher, &name).await?
    {
        return Ok(None);
    }
    let group = Group {
        uid: Uid::new(),
        name,
        description,
        members: BTreeMap::from([(creator, Permission::Owner)]),
        parent: parent.map(|p| p.uid.clone()),
        storage_quota_bytes: None,
        legacy_owners: BTreeSet::new(),
        legacy_teams: Vec::new(),
    };
    let mut ops = vec![TxnOp::create(
        access::namespace_reservation_key(&group.name)?,
        &access::NamespaceReservation {
            kind: "group".to_string(),
        },
    )?];
    ops.extend(group.uid_claim_op()?);
    mark_attempt(&mut ops);
    if let Some(parent_uid) = &group.parent {
        ops.push(access::child_group_index_op(parent_uid, &group.uid)?);
    }
    ops.push(group.create_op()?);
    let cas = txn::run(ctx.backend().as_ref(), &ctx.cipher, ops).await?;
    if cas == Cas::Conflict {
        return Ok(None);
    }
    if settings::repo_name_kept_since(ctx.backend().as_ref(), &group.name).await? || !hold_parent(ctx, parent).await? {
        delete(ctx, &group.name, locale)
            .await
            .context("the group's name or its parent went to another request, and the new group couldn't be removed")?;
        return Ok(None);
    }
    // Or the path would lead to the repo that moved away from it again once
    // this group is deleted.
    settings::try_drop_repo_redirect(ctx.backend().as_ref(), &group.name).await;
    for member_uid in group.members.keys() {
        access::add_user_group_index(ctx.backend().as_ref(), &ctx.cipher, member_uid, &group.uid).await;
    }
    Ok(Some(cas))
}

/// Whether `parent`, read before its new subgroup was written, still exists and
/// can no longer be deleted by a [`delete`] that hasn't seen that subgroup.
///
/// It writes `parent` again as it is, only for a new etag: `delete` reads the
/// etag before it looks for subgroups and deletes at that etag, so whatever it
/// read before this no longer deletes anything.
async fn hold_parent(ctx: &AppContext, parent: Option<&Group>) -> Result<bool> {
    let Some(parent) = parent else { return Ok(true) };
    // Not `ctx.backend()`: within a web request that one keeps answering what
    // the request read at its start.
    let backend = ctx.backend.as_ref();
    let mut conflicts = 0;
    loop {
        if !is_stored(backend, &Group::COLLECTION.key(&parent.name)?).await? {
            return Ok(false);
        }
        let (Some(current), Some(etag)) = access::get_group(backend, &ctx.cipher, &parent.name).await? else {
            return Ok(false);
        };
        if current.uid != parent.uid {
            return Ok(false);
        }
        // The first etag may come from a cache. The second one was read after
        // the subgroup was written, so whoever changed it did the same job.
        if conflicts == 2 || access::put_group(backend, &ctx.cipher, &current, Some(&etag)).await? == Cas::Ok {
            return Ok(true);
        }
        conflicts += 1;
    }
}

/// The path a group named `segment` under `parent` (top level when `None`)
/// gets, which is also its name.
///
/// # Errors
///
/// `segment` breaks the username rules, a part of `parent`'s path ends in
/// `.json`, or the path would nest deeper than `access::MAX_GROUP_DEPTH`.
pub fn full_name(segment: &str, parent: Option<&Group>, locale: gitquarry_i18n::Locale) -> Result<String> {
    access::validate_username(segment)?; // same charset rules as a username
    let Some(parent) = parent else {
        return Ok(segment.to_string());
    };
    // The subgroup's records would sit below the key of another group's, which
    // MinIO leaves out of listings and `s3db` therefore refuses to write. It is
    // refused on every store so a bucket can still be copied to one like that.
    if parent.name.split('/').any(|part| part.ends_with(".json")) {
        bail!(
            "{}",
            gitquarry_i18n::shared::auth::no_subgroups_under_json_name(locale, &parent.name)
        );
    }
    // `+ 1` for the segment about to be appended: the cap is on the resulting
    // path, and past it `ancestor_group_names` would stop short of the new
    // group, silently dropping its own members from every permission check
    // on its repos.
    if access::ancestor_group_names(&parent.name).len() + 1 > access::MAX_GROUP_DEPTH {
        bail!(
            "{}",
            gitquarry_i18n::shared::auth::group_nesting_too_deep(locale, access::MAX_GROUP_DEPTH)
        );
    }
    Ok(format!("{}/{segment}", parent.name))
}

/// Deletes the group object, then gives the repos of a subgroup to the group it was
/// in, whose members had them through it, and releases, best-effort, its
/// uid/namespace/member/child index entries. Those of a top-level group stay under
/// its name with an owner that is gone, for an admin to move. A no-op if `name` doesn't exist.
///
/// `Err` while the group still has subgroups: their own names are paths
/// under this one (`<name>/<child>`), so freeing this namespace would let a
/// *different* user or group claim `name` and inherit membership over
/// descendants nobody meant to hand them. The operator deletes the
/// subgroups first — nothing here deletes a tree recursively, same as
/// nothing deletes a group's repos for it. A subgroup created while this runs
/// counts too, or isn't created: see [`hold_parent`].
///
/// # Errors
///
/// Subgroups left, or the bucket kept the group: nothing is released then,
/// so nobody else can take the name of a group that still grants access. Or the
/// group kept changing.
pub async fn delete(ctx: &AppContext, name: &str, locale: gitquarry_i18n::Locale) -> Result<()> {
    const MAX_ATTEMPTS: u32 = 5;
    let backend = ctx.backend();
    let backend = backend.as_ref();
    // Releasing the namespace anyway would free the name of a user called `name`.
    let (Some(mut group), Some(mut etag)) = access::get_group(backend, &ctx.cipher, name).await? else {
        return Ok(());
    };
    let mut attempt = 1;
    // Between the read of the etag and the delete at it, on every attempt: a
    // subgroup created since then has changed it.
    refuse_with_subgroups(ctx, &group, locale).await?;
    while access::delete_group_object(backend, name, &etag).await? == Cas::Conflict {
        if attempt == MAX_ATTEMPTS {
            return Err(Unwritten::new(gitquarry_i18n::shared::cas_conflict(locale)).into());
        }
        cas_retry_backoff(attempt).await;
        attempt += 1;
        match access::get_group(backend, &ctx.cipher, name).await? {
            // What is released below has to be what was deleted.
            (Some(current), Some(current_etag)) if current.uid == group.uid => {
                group = current;
                etag = current_etag;
                refuse_with_subgroups(ctx, &group, locale).await?;
            }
            // Gone, or another group of the same name: not this call's to
            // clean up after.
            _ => return Ok(()),
        }
    }
    if let Some(parent_uid) = &group.parent {
        give_repos(ctx, &group.uid, parent_uid).await;
        access::remove_child_group_index(backend, &ctx.cipher, parent_uid, &group.uid).await;
    }
    // Every member's own "groups I belong to" pointer, including the
    // legacy ones: a leftover entry is harmless (`list_groups_for_user`
    // drops what no longer resolves) but keeps a deleted group showing
    // up in that listing's fetch cost forever.
    for member_uid in group.effective_members().keys() {
        access::remove_user_group_index(backend, &ctx.cipher, member_uid, &group.uid).await;
    }
    let _ = group.release_uid(backend, &ctx.cipher).await;
    // Before the path is free, for a redirect that `create` couldn't remove.
    settings::try_drop_repo_redirect(backend, name).await;
    access::release_namespace(backend, name).await;
    Ok(())
}

/// Gives every repo of the group `from`, just deleted, to the group `to`. Its name
/// stays as it is. One that can't be written is logged, and only admins and whoever
/// has a grant on it reach it then.
async fn give_repos(ctx: &AppContext, from: &Uid, to: &Uid) {
    let (old, new) = (OwnerRef::Group(from.clone()), OwnerRef::Group(to.clone()));
    let backend = ctx.backend();
    let repos = match settings::list_owned_repo_uids(backend.as_ref(), &old).await {
        Ok(repos) => repos,
        Err(error) => {
            tracing::warn!(target: "gitquarry::auth", group = %from, error = %without_contents(&error), "couldn't list the repos a deleted group leaves");
            return;
        }
    };
    for repo in repos {
        if let Err(error) = give_repo(ctx, &repo, &old, &new).await {
            tracing::warn!(target: "gitquarry::auth", group = %from, %repo, error = %without_contents(&error), "a deleted group's repo is left with no owner");
        }
    }
}

async fn give_repo(ctx: &AppContext, repo: &Uid, old: &OwnerRef, new: &OwnerRef) -> Result<()> {
    const MAX_ATTEMPTS: u32 = 5;
    let backend = ctx.backend.as_ref();
    for attempt in 1..=MAX_ATTEMPTS {
        let found = settings::find_repo_config(backend, repo.as_str(), &ctx.cipher).await?;
        // The index the repo comes from is only a hint.
        let Some((mut config, etag)) = found.filter(|(config, _etag)| config.owner.as_ref() == Some(old)) else {
            return Ok(());
        };
        config.owner = Some(new.clone());
        if settings::put_repo_config(backend, repo.as_str(), &config, Some(&etag), &ctx.cipher).await? == Cas::Ok {
            settings::add_owner_index(backend, &ctx.cipher, new, repo).await;
            settings::remove_owner_index(backend, &ctx.cipher, old, repo).await;
            return Ok(());
        }
        cas_retry_backoff(attempt).await;
    }
    bail!("the repo's config kept changing")
}

/// `Err`, saying how many, if `group` has subgroups.
async fn refuse_with_subgroups(ctx: &AppContext, group: &Group, locale: gitquarry_i18n::Locale) -> Result<()> {
    let children = access::list_child_groups(ctx.backend().as_ref(), &ctx.cipher, &group.uid).await?;
    if !children.is_empty() {
        let refusal = gitquarry_i18n::shared::auth::group_still_has_subgroups(locale, children.len());
        return Err(Unwritten::new(refusal).into());
    }
    Ok(())
}

/// The groups `me` may see, by name: every group in the bucket for a global
/// admin, and otherwise only the ones they belong to, read from
/// `access::list_groups_for_user` rather than by fetching every group and
/// testing its member map, which is the whole-bucket scan that index exists
/// to avoid. Subgroups of a group `me` belongs to are included: membership
/// is inherited downward (`access::ancestor_group_chain`), so a group whose
/// repos `me` can reach is one `me` can see too.
///
/// # Errors
///
/// Storage or decryption failures. A global admin gets a count of the group
/// records that don't parse instead of an error for them.
pub async fn visible_groups(ctx: &AppContext, me: &User) -> Result<PartialListing<Group>> {
    if me.is_admin {
        return access::list_all_groups(&ctx.backend(), &ctx.cipher).await;
    }
    Ok(PartialListing {
        items: member_groups(ctx, &me.uid).await?,
        unreadable: 0,
    })
}

/// [`visible_groups`] without the global-admin case: the groups `user_uid`
/// belongs to and their subgroups, by name.
///
/// # Errors
///
/// Storage or decryption failures.
pub async fn member_groups(ctx: &AppContext, user_uid: &Uid) -> Result<Vec<Group>> {
    let backend = ctx.backend();
    let joined = access::list_groups_for_user(backend.as_ref(), &ctx.cipher, user_uid).await?;
    with_subgroups(ctx, joined).await
}

/// `groups` and every group inside them, by name, each once.
///
/// # Errors
///
/// Storage or decryption failures.
pub(crate) async fn with_subgroups(ctx: &AppContext, groups: Vec<Group>) -> Result<Vec<Group>> {
    let backend = ctx.backend();
    let mut frontier = groups;
    let mut groups = Vec::new();
    // One of a group and its subgroups can be there from the start, and is
    // then reached through its parent again.
    let mut seen = std::collections::HashSet::new();
    // Breadth-first over the child index, bounded by `MAX_GROUP_DEPTH`
    // levels the same way `ancestor_group_names` bounds the other
    // direction: a subtree can be wide, but never deeper than a group path
    // is allowed to be.
    for _ in 0..access::MAX_GROUP_DEPTH {
        if frontier.is_empty() {
            break;
        }
        let mut next = Vec::new();
        for group in frontier {
            if !seen.insert(group.uid.clone()) {
                continue;
            }
            next.extend(access::list_child_groups(backend.as_ref(), &ctx.cipher, &group.uid).await?);
            groups.push(group);
        }
        frontier = next;
    }
    groups.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(groups)
}

pub fn set_description(group: &mut Group, description: Option<String>) {
    group.description = description;
}

/// `quota_bytes: None` clears the limit (unlimited) — same shape
/// `domain::user::set_storage_quota` has for a personal namespace.
pub fn set_storage_quota(group: &mut Group, quota_bytes: Option<u64>) {
    group.storage_quota_bytes = quota_bytes;
}

/// Grants `username` the `permission_str` tier across the whole group —
/// also the way an existing member's tier is *changed*, since the map entry
/// is simply overwritten. `Err` if `username` doesn't name an existing user
/// or `permission_str` isn't one of the five [`Permission`] tier names. A
/// caller passing on a name a non-admin typed must check it with
/// [`super::user::check_named_user`] first. Answers the user's uid, which
/// [`put_member_change`] takes to save `group`.
pub async fn set_member(
    ctx: &AppContext,
    group: &mut Group,
    username: &str,
    permission_str: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Uid> {
    let permission = match permission_str {
        "guest" => Permission::Guest,
        "reporter" => Permission::Reporter,
        "developer" => Permission::Developer,
        "maintainer" => Permission::Maintainer,
        "owner" => Permission::Owner,
        other => bail!("{}", gitquarry_i18n::shared::auth::invalid_permission(locale, other)),
    };
    let user = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username)
        .await?
        .0
        .with_context(|| gitquarry_i18n::shared::auth::user_not_found(locale, username))?;
    access::add_user_group_index(ctx.backend().as_ref(), &ctx.cipher, &user.uid, &group.uid).await;
    group.members.insert(user.uid.clone(), permission);
    Ok(user.uid)
}

/// Drops `username` from the group entirely. Also strips them out of the
/// legacy fields ([`Group::legacy_owners`]/[`Group::legacy_teams`]): those
/// still grant access until the `group-members` data migration runs, so removing only
/// the [`Group::members`] entry would leave a removed member with their old
/// tier intact — a silent no-op exactly where one is least acceptable.
///
/// No existence check, unlike [`set_member`]: if `username` was since
/// deleted there's no uid left to look up by name, but that's harmless — an
/// orphaned uid in `members` never matches anyone (`effective_permission_for`/
/// `can_manage_group` re-fetch the live `User` and compare `.uid`), nothing
/// needs cleaning up. The uid dropped is what [`put_member_change`] takes.
pub async fn remove_member(ctx: &AppContext, group: &mut Group, username: &str) -> Result<Option<Uid>> {
    let user = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username).await?.0;
    Ok(user.map(|user| {
        drop_member(group, &user.uid);
        user.uid
    }))
}

/// Saves `group`, where only `member` was given a tier or dropped, and leaves
/// the entry [`access::list_groups_for_user`] finds the group by as the stored
/// group says. The entry of a dropped member goes only once the group is
/// saved: a removal that loses to another change leaves them a member, who
/// would no longer be shown the group.
///
/// # Errors
///
/// The group may not have been saved. An entry that couldn't be settled is
/// logged instead, as the change is made by then.
pub async fn put_member_change(ctx: &AppContext, group: &Group, etag: Option<&str>, member: &Uid) -> Result<Cas> {
    let cas = access::put_group(ctx.backend().as_ref(), &ctx.cipher, group, etag).await?;
    if cas == Cas::Ok
        && let Err(error) = settle_member_index(ctx, group, member).await
    {
        tracing::warn!(target: "gitquarry::auth", group = %group.name, %member, %error, "couldn't settle the group index of a member");
    }
    Ok(cas)
}

/// Reads the group again on both sides of the deletion, past every cache:
/// another request may give the member a tier meanwhile, whose own entry this
/// would take away.
async fn settle_member_index(ctx: &AppContext, group: &Group, member: &Uid) -> Result<()> {
    let backend = ctx.backend();
    if !is_stored_member(ctx, group, member).await? {
        access::remove_user_group_index(backend.as_ref(), &ctx.cipher, member, &group.uid).await;
        if !is_stored_member(ctx, group, member).await? {
            return Ok(());
        }
    }
    access::index_user_group(backend.as_ref(), &ctx.cipher, member, &group.uid).await
}

async fn is_stored_member(ctx: &AppContext, group: &Group, member: &Uid) -> Result<bool> {
    let (stored, _etag) = access::get_group(ctx.latest_backend().as_ref(), &ctx.cipher, &group.name).await?;
    Ok(stored.is_some_and(|stored| stored.uid == group.uid && stored.role_of(member).is_some()))
}

/// Drops `user_uid` from `group` as [`remove_member`] does, which also reaches
/// the orphaned entry of a since-deleted user that no username names any more.
pub fn drop_member(group: &mut Group, user_uid: &Uid) {
    group.members.remove(user_uid);
    group.legacy_owners.remove(user_uid);
    for team in &mut group.legacy_teams {
        team.members.remove(user_uid);
    }
}

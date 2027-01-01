//! [`Group`] CRUD and listing — same shape as [`super::users`], for groups.

use crate::auth::entities::{Group, GroupIndexes};
use crate::crypto::Cipher;
use crate::storage::Backend;
use crate::storage::Cas;
use crate::storage::uid::Uid;
use crate::storage::undecodable::Undecodable;
use anyhow::{Context, Result};
use gitquarry_wire::PartialListing;
use s3db::Entity;
use s3db::txn::TxnOp;
use std::sync::Arc;

/// How many nested groups deep a repo namespace may be. Bounds the fan-out
/// of [`ancestor_group_names`]: every permission check on a repo inside a
/// group fetches one `Group` per level, so an unbounded path would let a
/// single crafted namespace turn one request into arbitrarily many GETs.
/// A path deeper than this simply resolves as if it stopped here — the
/// namespace can't exist anyway, since `domain::group::create` refuses to
/// nest past the same limit.
pub const MAX_GROUP_DEPTH: usize = 10;

/// Every group name in `namespace`'s own chain, outermost first and
/// `namespace` itself last: `"a/b/c"` yields `["a", "a/b", "a/b/c"]`. A
/// group's `name` *is* its full path (see [`Group`]'s doc comment), so the
/// chain is readable straight off the name — no `parent`-pointer walk, which
/// on a permission check would serialize one GET per level instead of
/// fanning them out at once.
///
/// Truncated to the outermost [`MAX_GROUP_DEPTH`] levels, never rejected:
/// this feeds a lookup, and a namespace too deep to exist just resolves to
/// nothing.
pub fn ancestor_group_names(namespace: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut path = String::new();
    for segment in namespace.split('/').take(MAX_GROUP_DEPTH) {
        if segment.is_empty() {
            break;
        }
        if !path.is_empty() {
            path.push('/');
        }
        path.push_str(segment);
        names.push(path.clone());
    }
    names
}

/// Every existing group in `namespace`'s chain, outermost first — what
/// `permissions::repo_grant` walks to resolve inherited
/// membership. A name in the chain with no group behind it is skipped
/// rather than failing the lookup: `"alice/proj"`'s namespace is a username,
/// not a group, and a mid-chain gap can't happen through
/// `domain::group::create` (which requires the parent to exist) but must not
/// be fatal if the bucket somehow holds one.
///
/// A group outside the innermost one is there only if that one was made in it, by
/// uid: one that took the name of a deleted group doesn't get its subgroups.
pub async fn ancestor_group_chain(backend: &dyn Backend, cipher: &Cipher, namespace: &str) -> Result<Vec<Group>> {
    let names = ancestor_group_names(namespace);
    let mut chain = Vec::with_capacity(names.len());
    // Sequential rather than a `JoinSet`: the chain is at most
    // `MAX_GROUP_DEPTH` long and is almost always a single name (a
    // top-level group), and both `CachedBackend` and the per-request cache
    // already collapse the repeat GETs a busy page makes for the same
    // group.
    for name in names {
        if let (Some(group), _etag) = get_group(backend, cipher, &name).await? {
            chain.push(group);
        }
    }
    let inside = chain.last().map_or(0, |last| linked_groups(&chain, &last.uid).len());
    Ok(chain.split_off(chain.len() - inside))
}

/// The group `uid`, which has to be the one called `name`, and those it is
/// inside, innermost first: [`ancestor_group_chain`] for whoever tells groups by
/// uid. It stops at a name that isn't of the very group the one before was made
/// in; empty if `name` isn't `uid`'s.
///
/// # Errors
///
/// A group can't be read.
pub async fn enclosing_groups(backend: &dyn Backend, cipher: &Cipher, name: &str, uid: &Uid) -> Result<Vec<Group>> {
    let chain = ancestor_group_chain(backend, cipher, name).await?;
    if chain.last().is_none_or(|group| group.name != name) {
        return Ok(Vec::new());
    }
    Ok(linked_groups(&chain, uid).into_iter().cloned().collect())
}

/// The groups of `chain`, an [`ancestor_group_chain`], that `uid` is really inside,
/// innermost first and itself included: see [`enclosing_groups`]. Empty if its last
/// one isn't `uid`.
pub(crate) fn linked_groups<'a>(chain: &'a [Group], uid: &'a Uid) -> Vec<&'a Group> {
    let mut expected = Some(uid);
    chain
        .iter()
        .rev()
        .take_while(|group| {
            let is_next = expected == Some(&group.uid);
            expected = group.parent.as_ref();
            is_next
        })
        .collect()
}

/// [`super::users::resolve_user_uid`], for [`Group`].
pub async fn resolve_group_uid(backend: &dyn Backend, cipher: &Cipher, uid: &Uid) -> Result<Option<Group>> {
    Ok(Group::find_by_uid(backend, cipher, uid.as_str())
        .await?
        .filter(|g| &g.uid == uid))
}

/// Same shape as [`super::users::get_user`]/[`super::users::put_user`], for [`Group`].
pub async fn get_group(backend: &dyn Backend, cipher: &Cipher, name: &str) -> Result<(Option<Group>, Option<String>)> {
    Group::get(backend, cipher, name).await
}

pub async fn put_group(
    backend: &dyn Backend,
    cipher: &Cipher,
    group: &Group,
    expected_etag: Option<&str>,
) -> Result<Cas> {
    group.put(backend, cipher, expected_etag).await
}

/// Deletes a group's own object if it is still at `etag` — same authoritative
/// step as [`super::users::delete_user_object`], and like it leaves no archived
/// copy.
///
/// # Errors
///
/// The group may still exist, so the caller must not go on to release its
/// index entries.
pub async fn delete_group_object(backend: &dyn Backend, name: &str, etag: &str) -> Result<Cas> {
    backend
        .delete_cas(&Group::COLLECTION.key(name)?, etag)
        .await
        .with_context(|| format!("couldn't delete group {name}, it still exists"))
}

fn user_group_index(user_uid: &Uid) -> s3db::Collection {
    s3db::Collection::new_owned(format!("{}/user-group/{user_uid}", crate::storage::INDEX_PREFIX)).without_history()
}

/// Marks `user_uid` as a member of `group_uid` — content unused, existence
/// is the fact, same shape as the repo-owner index. Without it, "the groups
/// I belong to" (the `/_groups` list, the group tab of the repos page, the
/// namespaces `/_new` offers) can only be answered by fetching *every* group
/// in the bucket and testing each one's member map, which is exactly the
/// whole-bucket scan these indexes exist to avoid.
///
/// Written by `domain::group::set_member` before the group's own CAS, and
/// taken away by `domain::group::put_member_change` only after it: an entry
/// too many does no harm, one too few hides a group from its member. A lost
/// CAS leaves an entry pointing at a membership that never
/// happened, which [`list_groups_for_user`] filters out by re-reading the
/// group's own member map — hint, never fact, same doctrine as every other
/// index here.
pub async fn add_user_group_index(backend: &dyn Backend, cipher: &Cipher, user_uid: &Uid, group_uid: &Uid) {
    let _ = index_user_group(backend, cipher, user_uid, group_uid).await;
}

/// [`add_user_group_index`] for a caller that must know that the entry is
/// there, such as a data migration, which nothing repeats once it is recorded.
///
/// # Errors
///
/// The entry couldn't be written; one already there is no error.
pub async fn index_user_group(backend: &dyn Backend, cipher: &Cipher, user_uid: &Uid, group_uid: &Uid) -> Result<()> {
    let _ = user_group_index(user_uid)
        .put(backend, cipher, group_uid.as_str(), &(), None)
        .await?;
    Ok(())
}

pub async fn remove_user_group_index(backend: &dyn Backend, cipher: &Cipher, user_uid: &Uid, group_uid: &Uid) {
    let _ = user_group_index(user_uid)
        .delete(backend, cipher, group_uid.as_str())
        .await;
}

/// The uids indexed for `user_uid` by [`add_user_group_index`], stale ones
/// included. Reads none of those groups, so a damaged one doesn't fail it as it
/// does [`list_groups_for_user`].
pub(crate) async fn list_user_group_uids(backend: &dyn Backend, user_uid: &Uid) -> Result<Vec<Uid>> {
    let names = user_group_index(user_uid).list_names(backend).await?;
    Ok(names.into_iter().map(Uid::from).collect())
}

/// The groups `user_uid` is actually a member of, resolved through
/// [`add_user_group_index`] rather than a bucket-wide group scan. A stale
/// entry (a lost CAS on the group write, a membership since removed on a
/// path that missed its index cleanup) resolves to a group whose own
/// `role_of` no longer answers for this user and is dropped here rather than
/// trusted.
///
/// Only *direct* membership: a member of `acme` inherits their tier in
/// `acme/team` (`permissions::repo_grant` walks the name chain for
/// that), but `acme/team` is not a group they belong to — it shows up under
/// its parent, the way GitLab lists a subgroup inside the group rather than
/// beside it.
pub async fn list_groups_for_user(backend: &dyn Backend, cipher: &Cipher, user_uid: &Uid) -> Result<Vec<Group>> {
    let mut groups = Vec::new();
    for name in user_group_index(user_uid).list_names(backend).await? {
        let Some(group) = resolve_group_uid(backend, cipher, &Uid::from(name)).await? else {
            continue;
        };
        if group.role_of(user_uid).is_some() {
            groups.push(group);
        }
    }
    groups.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(groups)
}

fn child_group_index(parent_uid: &Uid) -> s3db::Collection {
    s3db::Collection::new_owned(format!("{}/group-child/{parent_uid}", crate::storage::INDEX_PREFIX)).without_history()
}

/// Marks `child_uid` as nested directly under `parent_uid` — content
/// unused, existence is the fact, same shape as
/// `storage::settings`'s repo-owner index. The only way to enumerate a
/// group's subgroups without listing every group in the bucket, which at any
/// real group count is exactly the scan these indexes exist to avoid.
/// Part of the transaction that creates the subgroup, not best-effort like
/// the other indexes here: `domain::group::delete` tells from it that a group
/// still has subgroups. Permission resolution reads the chain off the group's
/// own `name` ([`ancestor_group_names`]), never this index.
pub(crate) fn child_group_index_op(parent_uid: &Uid, child_uid: &Uid) -> Result<TxnOp> {
    TxnOp::create(child_group_index(parent_uid).key(child_uid.as_str())?, &())
}

pub async fn remove_child_group_index(backend: &dyn Backend, cipher: &Cipher, parent_uid: &Uid, child_uid: &Uid) {
    let _ = child_group_index(parent_uid)
        .delete(backend, cipher, child_uid.as_str())
        .await;
}

/// The groups nested directly under `parent_uid` — one level, not the whole
/// subtree (a page renders one level at a time, and a recursive walk would
/// be unbounded fan-out). A stale index entry pointing at a deleted group
/// resolves to nothing and is skipped, same "hint, not a fact" doctrine
/// [`resolve_group_uid`] already follows for its own pointer.
pub async fn list_child_groups(backend: &dyn Backend, cipher: &Cipher, parent_uid: &Uid) -> Result<Vec<Group>> {
    let mut children = Vec::new();
    for name in child_group_index(parent_uid).list_names(backend).await? {
        if let Some(group) = resolve_group_uid(backend, cipher, &Uid::from(name)).await? {
            children.push(group);
        }
    }
    children.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(children)
}

/// [`super::users::list_usernames`], for [`Group`]s.
pub async fn list_group_names(backend: &dyn Backend) -> Result<Vec<String>> {
    Group::list_keys(backend).await
}

/// [`super::users::list_all_users`], for [`Group`]s.
///
/// # Errors
///
/// The bucket can't be listed, or a record can't be fetched or decrypted.
pub async fn list_all_groups(backend: &Arc<dyn Backend>, cipher: &Arc<Cipher>) -> Result<PartialListing<Group>> {
    let names = list_group_names(backend.as_ref()).await?;
    let mut groups = super::read_records("group", names, Undecodable::Skip, |name| async move {
        Ok(get_group(backend.as_ref(), cipher, &name).await?.0)
    })
    .await?;
    groups.items.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(groups)
}

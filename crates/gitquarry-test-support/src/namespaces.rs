//! Groups and the repos in them, as the server leaves them: each repo owned by
//! whoever has its namespace.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::group;
use gitquarry_core::auth::entities::Group;
use gitquarry_core::domain::repo as repos;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;

pub async fn stored_group(ctx: &AppContext, name: &str) -> Group {
    let (group, _etag) = access::get_group(ctx.backend().as_ref(), &ctx.cipher, name)
        .await
        .expect("reading the test group");
    group.expect("the test group exists")
}

/// The group `segment`, inside `parent` if there is one, that `owner` owns.
pub async fn group_of(ctx: &AppContext, owner: &Uid, segment: &str, parent: Option<&Group>) -> Group {
    let _ = group::create(ctx, segment, None, owner.clone(), parent, Locale::En)
        .await
        .expect("creating the test group")
        .expect("test group name already taken");
    let name = parent.map_or_else(|| segment.to_string(), |parent| format!("{}/{segment}", parent.name));
    stored_group(ctx, &name).await
}

/// Takes away the record of the group `name` and nothing else, so what is in it stays.
pub async fn lose_group(ctx: &AppContext, name: &str) {
    let backend = ctx.backend();
    let (_, etag) = access::get_group(backend.as_ref(), &ctx.cipher, name)
        .await
        .expect("reading the test group");
    let etag = etag.expect("the test group exists");
    let deleted = access::delete_group_object(backend.as_ref(), name, &etag).await;
    assert_eq!(deleted.expect("deleting the test group"), Cas::Ok);
}

/// Gives `username` the tier `role` in `group`, or takes them out of it.
pub async fn set_role(ctx: &AppContext, group: &Group, username: &str, role: Option<&str>) {
    let backend = ctx.backend();
    let (stored, etag) = access::get_group(backend.as_ref(), &ctx.cipher, &group.name)
        .await
        .expect("reading the test group");
    let mut stored = stored.expect("the test group exists");
    match role {
        Some(role) => group::set_member(ctx, &mut stored, username, role, Locale::En)
            .await
            .map(drop),
        None => group::remove_member(ctx, &mut stored, username).await.map(drop),
    }
    .expect("changing the test group's members");
    let _ = access::put_group(backend.as_ref(), &ctx.cipher, &stored, etag.as_deref())
        .await
        .expect("storing the test group");
}

/// A private repo of the account or group its namespace names.
pub async fn owned_repo(ctx: &AppContext, full_name: &str) -> ResolvedRepo {
    let owner = repos::namespace_owner(ctx, full_name)
        .await
        .expect("reading the namespace");
    repos::create(ctx, full_name, None, owner, None, Visibility::Private)
        .await
        .expect("creating the test repo")
        .expect("test repo name already taken")
}

/// Moves `repo` from `from` to `to`, whose namespace then owns it.
pub async fn move_repo(ctx: &AppContext, repo: &ResolvedRepo, from: &str, to: &str) {
    let owner = repos::namespace_owner(ctx, to).await.expect("reading the namespace");
    let owner = owner.expect("the namespace exists");
    let _ = repos::rename(ctx, repo, from, to, owner, None, Locale::En)
        .await
        .expect("moving the test repo")
        .expect("test repo name already taken");
}

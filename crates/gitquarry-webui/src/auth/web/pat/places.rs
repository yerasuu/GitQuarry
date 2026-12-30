//! The groups and the personal namespace the form offers, both to hold a token's
//! repos by and to hold its permissions on packages, groups and creation over.

use anyhow::Result;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::group;
use gitquarry_core::auth::entities::{Permission, User};
use gitquarry_core::storage::entities::OwnerRef;
use gitquarry_wire::without_contents;

pub(super) struct PlaceChoice {
    pub(super) name: String,
    /// What the viewer has on the repos there.
    pub(super) tier: Option<Permission>,
    /// Theirs to create repos in and to run.
    pub(super) owned: bool,
    pub(super) personal: bool,
}

/// `me`'s personal namespace, then the groups they are in and those inside
/// them. Fails to the first alone, logged, so that the page still lists and
/// revokes tokens while a group record can't be read.
pub(super) async fn choices(ctx: &AppContext, me: &User) -> Vec<PlaceChoice> {
    let mut places = vec![PlaceChoice {
        name: me.username.clone(),
        tier: Some(Permission::Owner),
        owned: true,
        personal: true,
    }];
    match groups(ctx, me).await {
        Ok(groups) => places.extend(groups),
        Err(error) => {
            tracing::error!(target: "gitquarry_webui::pat", error = %without_contents(&error), "couldn't list the groups a token can name");
        }
    }
    places
}

async fn groups(ctx: &AppContext, me: &User) -> Result<Vec<PlaceChoice>> {
    let backend = ctx.backend();
    let joined = group::member_groups(ctx, &me.uid).await?;
    let mut places = Vec::with_capacity(joined.len());
    for group in joined {
        let enclosing = access::enclosing_groups(backend.as_ref(), &ctx.cipher, &group.name, &group.uid).await?;
        let owner = OwnerRef::Group(group.uid);
        places.push(PlaceChoice {
            tier: access::effective_namespace_permission_for_user(backend.as_ref(), &ctx.cipher, me, &owner).await?,
            owned: access::owns_group(&me.uid, &enclosing),
            personal: false,
            name: group.name,
        });
    }
    Ok(places)
}

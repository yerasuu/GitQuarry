//! What the create and edit forms offer to pick: repos, and with them the
//! places of [`super::places`].

use super::catalogue::Viewer;
use super::places::{self, PlaceChoice};
use crate::auth::web::profile::list_owned_repos;
use anyhow::Result;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::group;
use gitquarry_core::auth::entities::{Permission, User};
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig};
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use gitquarry_wire::without_contents;
use std::collections::BTreeSet;

/// Keeps the page usable for an account that reaches thousands of repos; the
/// rest are written by hand.
const MAX_LISTED: usize = 300;

pub(super) struct RepoChoice {
    pub(super) name: String,
    /// As every listing shows it, see [`crate::webui::repo_label`].
    pub(super) label: String,
    /// What the viewer has on it.
    pub(super) tier: Permission,
}

pub(super) struct Choices {
    pub(super) repos: Vec<RepoChoice>,
    pub(super) truncated: bool,
    pub(super) places: Vec<PlaceChoice>,
    pub(super) viewer: Viewer,
}

/// Everything `me`'s form offers.
pub(super) async fn choices(ctx: &AppContext, me: &User) -> Choices {
    let places = places::choices(ctx, me).await;
    let viewer = Viewer {
        admin: me.is_admin,
        in_a_group: places.iter().any(|place| !place.personal),
        owns_a_group: places.iter().any(|place| !place.personal && place.owned),
    };
    let (repos, truncated) = repos(ctx, me).await;
    Choices {
        repos,
        truncated,
        places,
        viewer,
    }
}

/// The repos `me` holds a permission on that lets a token read them: their
/// own, their groups' and those granted to them, in that order. One that is
/// readable only because it is public is left out, since a token does nothing
/// there that its owner's permission doesn't back.
///
/// Fails to an empty list, logged: the page still has to list and revoke
/// tokens while a group record can't be read, and any repo can be written by
/// hand.
async fn repos(ctx: &AppContext, me: &User) -> (Vec<RepoChoice>, bool) {
    match reachable(ctx, me).await {
        Ok(mut listed) => {
            let truncated = listed.len() > MAX_LISTED;
            listed.truncate(MAX_LISTED);
            (listed, truncated)
        }
        Err(error) => {
            tracing::error!(target: "gitquarry_webui::pat", error = %without_contents(&error), "couldn't list the repos a token can name");
            (Vec::new(), false)
        }
    }
}

async fn reachable(ctx: &AppContext, me: &User) -> Result<Vec<RepoChoice>> {
    let backend = ctx.backend();
    let mut found = Found {
        me,
        seen: BTreeSet::new(),
        listed: Vec::new(),
    };
    for (_, config) in list_owned_repos(ctx, &OwnerRef::User(me.uid.clone()), true, true).await? {
        found.add(config, Some(Permission::Owner));
    }
    for group in group::member_groups(ctx, &me.uid).await? {
        let owner = OwnerRef::Group(group.uid);
        let tier = access::effective_namespace_permission_for_user(backend.as_ref(), &ctx.cipher, me, &owner).await?;
        for (_, config) in list_owned_repos(ctx, &owner, true, true).await? {
            found.add(config, tier);
        }
    }
    let shared = found.listed.len();
    for uid in me.repos.keys() {
        if found.seen.contains(uid) {
            continue;
        }
        // `User::repos` keeps the uids of deleted repos.
        if let Some((config, _etag)) = settings::find_repo_config(backend.as_ref(), uid.as_str(), &ctx.cipher).await? {
            found.add(config, None);
        }
    }
    found.listed[shared..].sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found.listed)
}

struct Found<'a> {
    me: &'a User,
    seen: BTreeSet<Uid>,
    listed: Vec<RepoChoice>,
}

impl Found<'_> {
    /// Lists the repo of `config` if its viewer may read it. An explicit
    /// grant counts instead of `inherited`, even a lower one, as in
    /// `access::effective_permission_for_user`.
    fn add(&mut self, config: RepoConfig, inherited: Option<Permission>) {
        let tier = self.me.repos.get(&config.uid).copied().or(inherited);
        let Some(tier) = tier.filter(|tier| *tier >= Permission::Reporter) else {
            return;
        };
        if config.deleted_at.is_some() || config.full_name.is_empty() {
            return;
        }
        if self.seen.insert(config.uid) {
            self.listed.push(RepoChoice {
                label: crate::webui::repo_label(&config.full_name, config.display_name.as_deref()),
                name: config.full_name,
                tier,
            });
        }
    }
}

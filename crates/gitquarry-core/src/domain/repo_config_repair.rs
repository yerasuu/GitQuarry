//! Recreates the `config.json` of a repo that lost it (or never got one), for
//! when there is no backup to restore it from: private and with no owner, so
//! only admins and the accounts whose own records already grant them the repo
//! can reach it. Nothing else says what the lost one held.
//!
//! Only the config and the repo's name claim are written. Refs, packs and
//! everything else under the repo stay as they are.

use crate::auth::access;
use crate::crypto::Cipher;
use crate::storage::entities::{RepoConfig, Visibility};
use crate::storage::remote::Remote;
use crate::storage::uid::Uid;
use crate::storage::{self, Backend, Cas, settings};
use anyhow::{Result, bail};
use s3db::Entity;
use std::sync::Arc;

/// What [`recreate`] would write, from [`plan`].
#[derive(Debug)]
pub struct Plan {
    uid: Uid,
    full_name: String,
    /// The name index had no name for the repo, so [`recreate`] claims this one.
    newly_named: bool,
    /// Non-admin accounts that will reach the repo all the same, sorted: a
    /// grant on it opens it, or their default permission does. Those live on the
    /// users, not in the config. The account or group of its namespace isn't among
    /// them: nothing tells it from a later one of that name.
    pub still_granted: Vec<String>,
    /// The repo was in the soft-deleted index, so its lost config probably
    /// said it was deleted; the new one doesn't.
    pub was_deleted: bool,
}

impl Plan {
    /// The name the repo will answer to.
    pub fn full_name(&self) -> &str {
        &self.full_name
    }
}

/// Checks that `uid` is a repo with no config and settles its name: the one
/// the name index still has for it, or `name` (already through
/// [`crate::validate::sanitize_path`]) if it has none. Writes nothing.
///
/// # Errors
///
/// The repo doesn't exist (no `refs.json`), it has a config, readable or not,
/// `name` is missing, taken or not the repo's, a user's record can't be read
/// (they may be one of [`Plan::still_granted`]), or the bucket failed.
pub async fn plan(backend: &Arc<dyn Backend>, cipher: &Arc<Cipher>, uid: &Uid, name: Option<&str>) -> Result<Plan> {
    if settings::find_repo_config(backend.as_ref(), uid.as_str(), cipher)
        .await?
        .is_some()
    {
        bail!("repo {uid} already has a config.json, nothing was changed");
    }
    let remote = Remote::new(
        Arc::clone(backend),
        format!("{}/{uid}", storage::REPOS_PREFIX),
        Arc::clone(cipher),
    );
    if !remote.exists().await? {
        bail!("repo {uid} doesn't exist: the bucket has no refs.json for it");
    }

    let claimed = settings::repo_names_claimed_by(backend.as_ref(), cipher, uid).await?;
    let full_name = match (name, claimed.as_slice()) {
        (None, [only]) => only.clone(),
        (None, []) => bail!("the name index has no name for repo {uid}: give it one with --name NAMESPACE/NAME"),
        (None, several) => bail!(
            "repo {uid} answers to several names ({}): choose one with --name",
            several.join(", ")
        ),
        (Some(name), []) => {
            check_free(backend.as_ref(), cipher, name).await?;
            name.to_string()
        }
        (Some(name), own) if own.iter().any(|claimed| claimed == name) => name.to_string(),
        (Some(name), own) => bail!("repo {uid} is {}, not {name}", own.join(", ")),
    };

    let mut still_granted = Vec::new();
    for user in access::read_every_user(backend.as_ref(), cipher).await? {
        if !user.is_admin
            && (user.default_permission.is_some()
                || access::holds_repo_grant(backend.as_ref(), cipher, &user, &full_name, uid).await?)
        {
            still_granted.push(user.username);
        }
    }
    Ok(Plan {
        uid: uid.clone(),
        full_name,
        newly_named: claimed.is_empty(),
        still_granted,
        was_deleted: settings::list_deleted_repo_uids(backend.as_ref()).await?.contains(uid),
    })
}

/// Whatever holds the name keeps it, even a repo that is gone itself: which of
/// the two should have it isn't this command's to decide.
async fn check_free(backend: &dyn Backend, cipher: &Cipher, name: &str) -> Result<()> {
    if !name.contains('/') {
        bail!("'{name}' has no namespace: a repo's name is NAMESPACE/NAME");
    }
    if let Some(holder) = settings::repo_name_claim(backend, cipher, name).await? {
        bail!("'{name}' belongs to repo {holder}");
    }
    if access::namespace_reserved(backend, cipher, name).await? {
        bail!("'{name}' is a user or a group");
    }
    Ok(())
}

/// Writes `plan`'s config, create-only.
///
/// # Errors
///
/// A config appeared since the plan, another repo or a group took the name (the
/// new config is taken back then), or the bucket failed.
pub async fn recreate(backend: &dyn Backend, cipher: &Cipher, plan: &Plan) -> Result<()> {
    let uid = &plan.uid;
    let config = RepoConfig {
        uid: uid.clone(),
        full_name: plan.full_name.clone(),
        visibility: Visibility::Private,
        ..Default::default()
    };
    if settings::put_repo_config(backend, uid.as_str(), &config, None, cipher).await? == Cas::Conflict {
        bail!("repo {uid} got a config.json meanwhile, nothing was changed");
    }
    // After the config, as when a repo is created: what holds the name is only
    // sure to keep it once it is a whole repo.
    let named = settings::confirm_repo_name(backend, cipher, &plan.full_name, uid).await;
    if !matches!(named, Ok(true)) {
        discard(backend, cipher, uid).await?;
        named?;
        bail!(
            "another repo took the name '{}' meanwhile, nothing was changed",
            plan.full_name
        );
    }
    // A group made since the plan. Not for a name the repo already had, which a
    // group can't have taken since.
    if plan.newly_named && access::namespace_reserved_since(backend, &plan.full_name).await? {
        discard(backend, cipher, uid).await?;
        settings::release_repo_name(backend, cipher, &plan.full_name, uid).await?;
        bail!("'{}' became a group meanwhile, nothing was changed", plan.full_name);
    }
    // The lost config may have been a listed one.
    settings::set_visible_index(backend, cipher, uid, false).await;
    settings::set_deleted_index(backend, cipher, uid, false).await;
    Ok(())
}

async fn discard(backend: &dyn Backend, cipher: &Cipher, uid: &Uid) -> Result<()> {
    if let Some((_config, etag)) = settings::find_repo_config(backend, uid.as_str(), cipher).await? {
        // `Conflict`: it changed since, so it is no longer the one written here.
        let _ = backend
            .delete_cas(&RepoConfig::COLLECTION.key(uid.as_str())?, &etag)
            .await?;
    }
    Ok(())
}

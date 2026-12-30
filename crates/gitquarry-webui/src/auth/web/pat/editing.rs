//! The edit form: the create form, filled in from a stored token.

use super::failed;
use super::form::PatForm;
use super::plan::{Grant, grant, refusal, requested_lifetime};
use super::repos::RepoChoices;
use crate::webui::repo::can_list_repo;
use axum::http::HeaderMap;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{Edit, EditError, RenewalError, place_name};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, PersonalAccessToken, User};
use gitquarry_core::auth::token_permissions::{CreateIn, Permissions, Subject, Within};
use gitquarry_core::domain;
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::auth::pat as t;
use std::collections::{BTreeMap, BTreeSet};

/// One of the viewer's own tokens, open in the edit form.
pub(super) struct Editing {
    pub(super) token: PersonalAccessToken,
    /// The names of the repos it names that this session may see listed.
    names: BTreeMap<Uid, String>,
    /// Those of the namespaces it creates repos in that its owner still owns, if
    /// it is held to some. Saving the form drops the others.
    creates_in: Option<Vec<String>>,
    /// Those of the namespaces its packages are held to that its owner is still
    /// in, if they are held to some. Saving the form drops the others.
    packages_in: Option<Vec<String>>,
    owner_is_admin: bool,
}

impl Editing {
    /// The token `uid` of `me`. Not even an admin opens somebody else's: what
    /// it may do is for its owner to widen, and an admin can revoke it here or
    /// narrow it through the API.
    ///
    /// # Errors
    ///
    /// The message to show, for a token that isn't theirs, is gone or has
    /// expired, and for a storage failure.
    pub(super) async fn open(
        ctx: &AppContext,
        headers: &HeaderMap,
        me: &User,
        uid: &str,
        locale: Locale,
    ) -> Result<Self, String> {
        // Not `get_pat` on what the form says: it need not even be a uid.
        let token = access::list_tokens_for_owner(ctx.backend().as_ref(), &ctx.cipher, &me.uid)
            .await
            .map_err(|e| failed(&e, locale))?
            .into_iter()
            .find(|token| token.uid.as_str() == uid && token.owner_uid == me.uid)
            .ok_or_else(|| t::edit_gone(locale))?;
        if access::has_expired(&token) {
            return Err(t::edit_expired(locale));
        }
        let mut names = BTreeMap::new();
        for repo in token.scopes.keys() {
            let config = settings::find_repo_config(ctx.backend().as_ref(), repo.as_str(), &ctx.cipher)
                .await
                .map_err(|e| failed(&e, locale))?;
            let Some((config, _etag)) = config.filter(|(config, _etag)| config.deleted_at.is_none()) else {
                continue;
            };
            let listed = can_list_repo(ctx, headers, &config.full_name, &config)
                .await
                .map_err(|e| failed(e.cause(), locale))?;
            if listed {
                names.insert(repo.clone(), config.full_name);
            }
        }
        let creates_in = creates_in(ctx, me, &token).await.map_err(|e| failed(&e, locale))?;
        let packages_in = packages_in(ctx, &token).await.map_err(|e| failed(&e, locale))?;
        Ok(Editing {
            owner_is_admin: me.is_admin,
            token,
            names,
            creates_in,
            packages_in,
        })
    }

    pub(super) fn is_api(&self) -> bool {
        self.token.api.is_some()
    }

    /// The repos the token names that the form can't show, since the viewer
    /// may not see them any more or they are deleted.
    pub(super) fn unseen(&self) -> impl Iterator<Item = (&Uid, Permission)> {
        self.token
            .scopes
            .iter()
            .filter(|(repo, _)| !self.names.contains_key(repo))
            .map(|(repo, ceiling)| (repo, *ceiling))
    }

    /// The form as the token is now.
    pub(super) fn form(&self, choices: &RepoChoices) -> PatForm {
        let mut form = PatForm::default();
        form.label.clone_from(&self.token.label);
        let mut paths = Vec::new();
        for (repo, name) in &self.names {
            if let Some(&ceiling) = self.token.scopes.get(repo) {
                form.give(name, ceiling, choices);
            }
            let confined = self.token.api.as_ref().and_then(|grant| grant.paths.get(repo));
            paths.extend(
                confined
                    .into_iter()
                    .flatten()
                    .map(|path| (name.as_str(), path.as_str())),
            );
        }
        form.confine(&paths);
        for scope in self.token.api.iter().flat_map(ApiGrant::names) {
            form.tick(scope);
        }
        // Shown by its name, or saving the form would take `settings:write`,
        // which no other name says. For this owner, saving adds no creation.
        if !self.owner_is_admin && self.token.api.as_ref().is_some_and(lost_creation) {
            form.tick(ApiScope::RepoAdmin);
        }
        if form.has_scope(ApiScope::RepoCreate) {
            let adds_created = self.token.api.as_ref().is_some_and(|grant| grant.adds_created);
            form.create_repos(self.creates_in.as_deref(), adds_created);
        }
        if form.holds_packages() {
            form.hold_packages(self.packages_in.as_deref());
        }
        form
    }

    /// What `form` changes, and the name of every repo it gives access to.
    ///
    /// # Errors
    ///
    /// The message to show, naming the field at fault.
    pub(super) async fn change(
        &self,
        ctx: &AppContext,
        headers: &HeaderMap,
        me: &User,
        form: &PatForm,
        locale: Locale,
    ) -> Result<(Edit, BTreeMap<Uid, String>), String> {
        let label = form.label.trim();
        access::validate_pat_label(label).map_err(|_| t::invalid_label(locale, access::MAX_PAT_LABEL_LEN))?;
        let Grant { mut repos, names, api } = grant(ctx, headers, me, form, self.is_api(), locale).await?;
        let held = self.token.api.clone().unwrap_or_default();
        let (permissions, paths) = match api {
            Some(mut api) => {
                // The form shows every path of these repos, so one it leaves
                // out was taken off.
                let mut paths: BTreeMap<_, _> = repos
                    .keys()
                    .map(|repo| (repo.clone(), api.paths.remove(repo).unwrap_or_default()))
                    .collect();
                // Of repos the form gives no access to; the edit is refused for them.
                paths.append(&mut api.paths);
                let permissions = Permissions {
                    levels: api.permissions,
                    create_in: api.create_in,
                    packages_in: api.packages_in,
                    groups: api.groups,
                    adds_created: api.adds_created,
                };
                // The form says itself where packages are held, unlike groups.
                let packages_in = permissions.packages_in.clone();
                let permissions = Permissions {
                    packages_in,
                    ..permissions.keeping_lists(&held)
                };
                (Some(permissions), paths)
            }
            None => (None, BTreeMap::new()),
        };
        if !form.drops_unseen() {
            for (repo, ceiling) in self.unseen() {
                repos.entry(repo.clone()).or_insert(ceiling);
            }
        }
        let lifetime = if form.leaves_lifetime() {
            None
        } else {
            Some(requested_lifetime(
                form,
                ctx.api_limits.max_token_lifetime_days(),
                locale,
            )?)
        };
        let change = Edit {
            label: Some(label.to_string()),
            repos: Some(repos),
            namespaces: None,
            permissions,
            paths,
            lifetime,
        };
        Ok((change, names))
    }
}

/// Whether `grant` has all that `repo:admin` gives but making repos, as one an
/// edit or a renewal took that from.
fn lost_creation(grant: &ApiGrant) -> bool {
    let repo_admin = ApiGrant {
        scopes: BTreeSet::from([ApiScope::RepoAdmin]),
        ..ApiGrant::default()
    };
    let held = grant.translated();
    !held.permissions.contains_key(&Subject::RepoCreate)
        && repo_admin
            .translated()
            .permissions
            .iter()
            .filter(|(subject, _)| **subject != Subject::RepoCreate)
            .all(|(subject, level)| held.permissions.get(subject) >= Some(level))
}

/// [`Editing::creates_in`] of `token`, whose owner is `me`.
async fn creates_in(ctx: &AppContext, me: &User, token: &PersonalAccessToken) -> anyhow::Result<Option<Vec<String>>> {
    let grant = token.api.as_ref().map(ApiGrant::translated);
    let Some(CreateIn::Listed(places)) = grant.and_then(|grant| grant.create_in.clone()) else {
        return Ok(None);
    };
    let mut names = Vec::with_capacity(places.len());
    for uid in &places {
        let name = if *uid == me.uid {
            Some(me.username.clone())
        } else {
            let group = access::resolve_group_uid(ctx.backend().as_ref(), &ctx.cipher, uid).await?;
            group.map(|group| group.name)
        };
        let Some(name) = name else {
            continue;
        };
        if domain::repo::token_repo_owner(ctx, me, &CreateIn::Own, &name)
            .await?
            .is_some()
        {
            names.push(name);
        }
    }
    names.sort();
    Ok(Some(names))
}

/// [`Editing::packages_in`] of `token`.
async fn packages_in(ctx: &AppContext, token: &PersonalAccessToken) -> anyhow::Result<Option<Vec<String>>> {
    let grant = token.api.as_ref().map(ApiGrant::translated);
    let Some(Within::Listed(places)) = grant.and_then(|grant| grant.packages_in.clone()) else {
        return Ok(None);
    };
    let mut names = Vec::with_capacity(places.len());
    for uid in &places {
        names.extend(place_name(ctx, token, uid).await?);
    }
    names.sort();
    Ok(Some(names))
}

pub(super) fn edit_refusal(refused: EditError, locale: Locale) -> String {
    match refused {
        EditError::Expired | EditError::Expiry(RenewalError::Expired) => t::edit_expired(locale),
        EditError::GitToken => t::paths_on_git_token(locale),
        EditError::Label(_) => t::invalid_label(locale, access::MAX_PAT_LABEL_LEN),
        EditError::Path(path) => t::invalid_path(locale, &path),
        EditError::Grant(refused) => refusal(&refused.into(), locale),
        EditError::Expiry(RenewalError::Lifetime(refused)) => refusal(&refused.into(), locale),
        EditError::Expiry(RenewalError::PastCap { cap, max }) => t::edit_past_cap(locale, &cap, max),
        EditError::Expiry(RenewalError::PastCut { until } | RenewalError::PastRenewer { until }) => {
            t::edit_past_cut(locale, &until)
        }
        EditError::Expiry(RenewalError::NoCreationTime) => t::edit_no_creation_time(locale),
        EditError::Expiry(RenewalError::OwnerNotAdmin) => t::owner_not_admin(locale),
    }
}

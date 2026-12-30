//! The edit form: the create form, filled in from a stored token.

use super::catalogue::resource;
use super::failed;
use super::form::{
    CREATE_AT, GROUPS_AT, INSTANCE, LISTED, OWN, PACKAGES_AT, PERMISSION, PLACE_ACCESS, PatForm, REPO_ACCESS,
    tier_value,
};
use super::plan::{Grant, grant, refusal, requested_lifetime};
use crate::webui::repo::can_list_repo;
use axum::http::HeaderMap;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{Edit, EditError, RenewalError, place_name};
use gitquarry_core::auth::entities::{Permission, PersonalAccessToken, User};
use gitquarry_core::auth::token_permissions::{CATALOGUE, CreateIn, Permissions, Within};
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
    /// The names of the places it names that its owner is still in.
    places: BTreeMap<Uid, String>,
    /// Those of the namespaces it creates repos in that its owner still owns, if
    /// it is held to some. Saving the form drops the others.
    creates_in: Vec<String>,
    /// Those of the namespaces its packages are held to that its owner is still
    /// in, if they are held to some. Saving the form drops the others.
    packages_in: Vec<String>,
    /// The same for its permission on groups.
    groups_in: Vec<String>,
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
        let mut places = BTreeMap::new();
        for place in token.namespaces.keys() {
            if let Some(name) = place_name(ctx, &token, place).await.map_err(|e| failed(&e, locale))? {
                places.insert(place.clone(), name);
            }
        }
        let held = token.api.as_ref().map(|grant| grant.translated().into_owned());
        let creates_in = match held.as_ref().and_then(|grant| grant.create_in.as_ref()) {
            Some(CreateIn::Listed(uids)) => owned_names(ctx, me, uids).await.map_err(|e| failed(&e, locale))?,
            _ => Vec::new(),
        };
        let listed = async |within: Option<&Within>| match within {
            Some(Within::Listed(uids)) => member_names(ctx, &token, uids).await,
            _ => Ok(Vec::new()),
        };
        let packages_in = listed(held.as_ref().and_then(|grant| grant.packages_in.as_ref()))
            .await
            .map_err(|e| failed(&e, locale))?;
        let groups_in = listed(held.as_ref().and_then(|grant| grant.groups.as_ref()))
            .await
            .map_err(|e| failed(&e, locale))?;
        Ok(Editing {
            token,
            names,
            places,
            creates_in,
            packages_in,
            groups_in,
        })
    }

    pub(super) fn is_api(&self) -> bool {
        self.token.api.is_some()
    }

    /// The repos the token names that the form can't show, since the viewer
    /// may not see them any more or they are deleted.
    fn unseen_repos(&self) -> impl Iterator<Item = (&Uid, Permission)> {
        self.token
            .scopes
            .iter()
            .filter(|(repo, _)| !self.names.contains_key(repo))
            .map(|(repo, ceiling)| (repo, *ceiling))
    }

    /// The places it names that are gone, or that its owner has left.
    fn unseen_places(&self) -> impl Iterator<Item = (&Uid, Permission)> {
        self.token
            .namespaces
            .iter()
            .filter(|(place, _)| !self.places.contains_key(place))
            .map(|(place, ceiling)| (place, *ceiling))
    }

    /// How many repos and places the token names that the form can't show.
    pub(super) fn unseen(&self) -> usize {
        self.unseen_repos().count() + self.unseen_places().count()
    }

    /// The form as the token is now, every permission it has included.
    pub(super) fn form(&self) -> PatForm {
        let mut form = PatForm::default();
        form.label.clone_from(&self.token.label);
        form.set_kind(self.is_api());
        let mut paths = Vec::new();
        for (repo, name) in &self.names {
            if let Some(&ceiling) = self.token.scopes.get(repo) {
                form.set(REPO_ACCESS, name, tier_value(ceiling));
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
        for (place, name) in &self.places {
            if let Some(&ceiling) = self.token.namespaces.get(place) {
                form.set(PLACE_ACCESS, name, tier_value(ceiling));
            }
        }
        let Some(grant) = self.token.api.as_ref().map(|grant| grant.translated()) else {
            return form;
        };
        for entry in CATALOGUE {
            if grant.permissions.get(&entry.subject) == Some(&entry.level) {
                form.set(PERMISSION, resource(entry), entry.name);
            }
        }
        if grant.adds_created {
            form.set_adds_created();
        }
        let choice = |within: Option<&Within>| match within {
            Some(Within::Own) => OWN,
            Some(Within::Listed(_)) => LISTED,
            None => "",
        };
        form.packages_in = choice(grant.packages_in.as_ref()).to_string();
        form.groups_in = choice(grant.groups.as_ref()).to_string();
        form.create_in = match grant.create_in {
            Some(CreateIn::Instance) => INSTANCE,
            Some(CreateIn::Own) => OWN,
            Some(CreateIn::Listed(_)) => LISTED,
            None => "",
        }
        .to_string();
        for (prefix, names) in [
            (CREATE_AT, &self.creates_in),
            (PACKAGES_AT, &self.packages_in),
            (GROUPS_AT, &self.groups_in),
        ] {
            for name in names {
                form.set(prefix, name, "1");
            }
        }
        form
    }

    /// What `form` changes, and the names of what it gives access to.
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
    ) -> Result<(Edit, Grant), String> {
        let label = form.label.trim();
        access::validate_pat_label(label).map_err(|_| t::invalid_label(locale, access::MAX_PAT_LABEL_LEN))?;
        // A token that already creates anywhere may go on saying so: saving it
        // takes that off again if its owner is no longer an admin.
        let anywhere = me.is_admin
            || self
                .token
                .api
                .as_ref()
                .is_some_and(|grant| grant.translated().create_in == Some(CreateIn::Instance));
        let asked = grant(ctx, headers, me, form, self.is_api(), anywhere, locale).await?;
        let mut repos = asked.repos.clone();
        let mut namespaces = asked.namespaces.clone();
        let (permissions, paths) = match asked.api.clone() {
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
                (Some(permissions), paths)
            }
            None => (None, BTreeMap::new()),
        };
        if !form.drops_unseen() {
            for (repo, ceiling) in self.unseen_repos() {
                repos.entry(repo.clone()).or_insert(ceiling);
            }
            for (place, ceiling) in self.unseen_places() {
                namespaces.entry(place.clone()).or_insert(ceiling);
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
            namespaces: Some(namespaces),
            permissions,
            paths,
            lifetime,
        };
        Ok((change, asked))
    }
}

/// The names of those of `uids` that `me` may still create repos in.
async fn owned_names(ctx: &AppContext, me: &User, uids: &BTreeSet<Uid>) -> anyhow::Result<Vec<String>> {
    let mut names = Vec::with_capacity(uids.len());
    for uid in uids {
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
    Ok(names)
}

async fn member_names(
    ctx: &AppContext,
    token: &PersonalAccessToken,
    uids: &BTreeSet<Uid>,
) -> anyhow::Result<Vec<String>> {
    let mut names = Vec::with_capacity(uids.len());
    for uid in uids {
        names.extend(place_name(ctx, token, uid).await?);
    }
    Ok(names)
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
        // Only one token renewing another is refused so.
        EditError::Expiry(refused @ RenewalError::Uncovered) => failed(&refused.into(), locale),
    }
}

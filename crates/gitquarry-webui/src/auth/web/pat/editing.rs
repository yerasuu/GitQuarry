//! The edit form: the create form, filled in from a stored token.

use super::failed;
use super::form::PatForm;
use super::plan::{Grant, grant, refusal, requested_lifetime};
use super::repos::RepoChoices;
use crate::webui::repo::can_list_repo;
use axum::http::HeaderMap;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{Edit, EditError, RenewalError};
use gitquarry_core::auth::entities::{ApiGrant, Permission, PersonalAccessToken, User};
use gitquarry_core::auth::token_permissions::Permissions;
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::auth::pat as t;
use std::collections::BTreeMap;

/// One of the viewer's own tokens, open in the edit form.
pub(super) struct Editing {
    pub(super) token: PersonalAccessToken,
    /// The names of the repos it names that this session may see listed.
    names: BTreeMap<Uid, String>,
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
        Ok(Editing { token, names })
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
        form: &PatForm,
        locale: Locale,
    ) -> Result<(Edit, BTreeMap<Uid, String>), String> {
        let label = form.label.trim();
        access::validate_pat_label(label).map_err(|_| t::invalid_label(locale, access::MAX_PAT_LABEL_LEN))?;
        let Grant { mut repos, names, api } = grant(ctx, headers, form, self.is_api(), locale).await?;
        let (permissions, paths) = match api {
            Some(mut api) => {
                // The form shows every path of these repos, so one it leaves
                // out was taken off.
                let mut paths: BTreeMap<_, _> = repos
                    .keys()
                    .map(|repo| (repo.clone(), api.paths.remove(repo).unwrap_or_default()))
                    .collect();
                // Of repos the form gives no access to; `plan_edit` refuses them.
                paths.append(&mut api.paths);
                (Some(Permissions::from(api.scopes)), paths)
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
            permissions,
            paths,
            lifetime,
        };
        Ok((change, names))
    }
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
        EditError::RiskLifetime { max } => t::edit_risk_lifetime(locale, max),
    }
}

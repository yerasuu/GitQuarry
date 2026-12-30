//! What a token will be able to do, in words, before it is made or edited.

use super::editing::{Editing, edit_refusal};
use super::form::{CREATE_AT, GROUPS_AT, PACKAGES_AT, PatForm};
use super::plan::{Grant, plan, refusal};
use super::{failed, view};
use crate::auth::web::reauth::Means;
use axum::http::HeaderMap;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{EditOutcome, Widening, preview_edit};
use gitquarry_core::auth::entities::{ApiGrant, Permission, User};
use gitquarry_core::auth::token_permissions::{CATALOGUE, CreateIn, Entry, Place, Risk, Within};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::auth::pat as t;
use maud::{Html, html};

pub(super) enum Summary {
    /// Nothing asked for yet.
    Empty,
    /// The form can't make a token as it is; holds the message a submit
    /// would get.
    Refused(String),
    Ready(Box<Reach>),
}

/// What one token reaches.
pub(super) struct Reach {
    /// `None` for a git token.
    api: Option<Api>,
    /// Name and ceiling of each group and namespace.
    places: Vec<(String, Permission)>,
    repos: Vec<RepoReach>,
    expires_at: Option<String>,
    /// How its owner will confirm who they are, when saving it takes that.
    confirm: Option<Means>,
    /// Saving it gives the token more than it has now.
    widens: bool,
}

struct Api {
    permissions: Vec<&'static Entry>,
    class: Risk,
    /// `None` without `repo:create`.
    creates: Option<Held>,
    /// `None` without a permission on packages.
    packages: Option<Held>,
    /// `None` without a permission on groups.
    groups: Option<Held>,
    /// Whether it may name what it creates or forks, `None` if it does neither.
    adds: Option<bool>,
}

/// Where one permission is held.
enum Held {
    Instance,
    Everywhere,
    OnlyIn(Vec<String>),
}

struct RepoReach {
    name: String,
    level: Level,
    /// A permission needs more than the token gets here.
    too_low: bool,
    paths: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    None,
    Read,
    Write,
    Maintain,
}

impl Summary {
    pub(super) async fn of(
        ctx: &AppContext,
        headers: &HeaderMap,
        me: &User,
        form: &PatForm,
        means: Means,
        locale: Locale,
    ) -> Self {
        Self::ready(Reach::of_new(ctx, headers, me, form, means, locale).await)
    }

    /// What the token `editing` would be once `form` is saved.
    pub(super) async fn of_edit(
        ctx: &AppContext,
        headers: &HeaderMap,
        me: &User,
        form: &PatForm,
        editing: &Editing,
        means: Means,
        locale: Locale,
    ) -> Self {
        Self::ready(Reach::of_edit(ctx, headers, me, form, editing, means, locale).await)
    }

    fn ready(reach: Result<Reach, String>) -> Self {
        match reach {
            Ok(reach) => Summary::Ready(Box::new(reach)),
            Err(message) => Summary::Refused(message),
        }
    }

    pub(super) fn refusal(&self) -> Option<&str> {
        match self {
            Summary::Refused(message) => Some(message),
            Summary::Empty | Summary::Ready(_) => None,
        }
    }

    /// `style/pat.js` puts this in the place of the `#pat-summary` before it.
    pub(super) fn render(&self, locale: Locale) -> Html {
        html! {
            div id="pat-summary" class="wide pat-summary" aria-live="polite" {
                strong { (t::summary_heading(locale)) }
                @match self {
                    Summary::Empty => p class="hint" { (t::summary_empty(locale)) },
                    Summary::Refused(message) => p { (t::summary_incomplete(locale, message)) },
                    Summary::Ready(reach) => (reach.render(locale)),
                }
            }
        }
    }
}

impl Reach {
    async fn of_new(
        ctx: &AppContext,
        headers: &HeaderMap,
        me: &User,
        form: &PatForm,
        means: Means,
        locale: Locale,
    ) -> Result<Self, String> {
        let plan = plan(ctx, headers, me, form, locale).await?;
        let expires_at = plan
            .lifetime
            .expires_at(ctx, plan.grant.api.as_ref())
            .map_err(|e| refusal(&e.into(), locale))?;
        let reach = Reach::of(ctx, me, form, plan.grant, expires_at, locale).await?;
        Ok(Reach {
            confirm: Some(means),
            ..reach
        })
    }

    async fn of_edit(
        ctx: &AppContext,
        headers: &HeaderMap,
        me: &User,
        form: &PatForm,
        editing: &Editing,
        means: Means,
        locale: Locale,
    ) -> Result<Self, String> {
        let (change, asked) = editing.change(ctx, headers, me, form, locale).await?;
        // As confirmed, so that whether it widens is left for this page to say.
        let previewed = preview_edit(ctx, editing.token.clone(), &change, Widening::Confirmed)
            .await
            .map_err(|e| failed(&e, locale))?;
        let edited = match previewed {
            EditOutcome::Edited(edited) | EditOutcome::Widens(edited) => edited,
            EditOutcome::Refused(refused) => return Err(edit_refusal(refused, locale)),
            EditOutcome::Denied(_) | EditOutcome::Gone | EditOutcome::Conflict => return Err(t::try_again(locale)),
        };
        let widens = edited.widens();
        let grant = Grant {
            repos: edited.after.scopes,
            namespaces: edited.after.namespaces,
            api: edited.after.api,
            ..asked
        };
        let reach = Reach::of(ctx, me, form, grant, edited.after.expires_at, locale).await?;
        Ok(Reach {
            confirm: widens.then_some(means),
            widens,
            ..reach
        })
    }

    /// Leaves out a repo or place of `grant` that has no name there.
    async fn of(
        ctx: &AppContext,
        me: &User,
        form: &PatForm,
        mut grant: Grant,
        expires_at: Option<String>,
        locale: Locale,
    ) -> Result<Self, String> {
        let mut repos = Vec::new();
        // Package, account and admin permissions never reach into a repo, even
        // one the token names.
        let reaches_repos = grant.api.as_ref().is_none_or(ApiGrant::is_repo_bound);
        if reaches_repos {
            for (uid, ceiling) in &grant.repos {
                let Some(name) = grant.names.remove(uid) else {
                    continue;
                };
                let held = access::effective_permission_for_user(ctx.backend().as_ref(), &ctx.cipher, me, &name)
                    .await
                    .map_err(|e| failed(&e, locale))?;
                let tier = held.map(|held| held.min(*ceiling));
                let paths = grant.api.as_ref().and_then(|grant| grant.paths.get(uid));
                repos.push(RepoReach {
                    level: level(tier, grant.api.as_ref()),
                    too_low: grant.api.as_ref().is_some_and(|grant| tier < needed(grant)),
                    paths: paths.into_iter().flatten().cloned().collect(),
                    name,
                });
            }
            repos.sort_by(|a, b| a.name.cmp(&b.name));
        }
        let mut places: Vec<_> = grant
            .namespaces
            .iter()
            .filter(|_| reaches_repos)
            .filter_map(|(uid, ceiling)| Some((grant.places.remove(uid)?, *ceiling)))
            .collect();
        places.sort();
        Ok(Reach {
            api: grant.api.map(|grant| Api::of(&grant, form)),
            places,
            repos,
            expires_at,
            confirm: None,
            widens: false,
        })
    }

    fn render(&self, locale: Locale) -> Html {
        html! {
            @match &self.api {
                None => p { (t::summary_git(locale)) },
                Some(api) => (api.render(locale)),
            }
            @if !self.places.is_empty() {
                p { (t::summary_places(locale)) }
                ul {
                    @for (name, ceiling) in &self.places {
                        li { code { (name) } ": " (view::tier_words(*ceiling, locale)) }
                    }
                }
            }
            @if self.repos.is_empty() && self.places.is_empty() {
                p { (t::summary_no_repos(locale)) }
            } @else if !self.repos.is_empty() {
                p { (t::summary_repos(locale)) }
                ul {
                    @for repo in &self.repos {
                        li {
                            code { (repo.name) } ": " (repo.level.words(locale))
                            @if !repo.paths.is_empty() {
                                ", " (t::summary_only_paths(locale))
                                @for path in &repo.paths { " " code { (path) } }
                            }
                            "."
                            @if repo.too_low && repo.level != Level::None { " " (t::summary_level_too_low(locale)) }
                        }
                    }
                }
            }
            @if let Some(api) = &self.api {
                p { (t::summary_class(locale)) " " (view::risk_words(api.class, locale)) }
            }
            p {
                @match &self.expires_at {
                    Some(at) => (t::summary_expires(locale, at)),
                    None => (t::summary_never_expires(locale)),
                }
            }
            @if self.widens { p class="alert alert-warn" { (t::summary_asks_identity(locale)) } }
            @if let Some(means) = self.confirm {
                p class="alert alert-warn" {
                    @if means.secret { (t::summary_confirm_secret(locale)) }
                    @else if means.passkey && means.oidc { (t::summary_confirm_passkey_or_oidc(locale)) }
                    @else if means.passkey { (t::summary_confirm_passkey(locale)) }
                    @else if means.oidc { (t::summary_confirm_oidc(locale)) }
                    @else { (t::cannot_confirm(locale)) }
                }
            }
        }
    }
}

impl Api {
    fn of(grant: &ApiGrant, form: &PatForm) -> Self {
        let held = grant.translated();
        let permissions: Vec<_> = CATALOGUE
            .iter()
            .filter(|entry| held.permissions.get(&entry.subject) == Some(&entry.level))
            .collect();
        let named = |prefix| {
            form.picked(prefix)
                .map(|(name, _)| name.to_string())
                .collect::<Vec<_>>()
        };
        let within = |places: &Option<Within>, prefix| {
            places.as_ref().map(|places| match places {
                Within::Own => Held::Everywhere,
                Within::Listed(_) => Held::OnlyIn(named(prefix)),
            })
        };
        let creates = held.create_in.as_ref().map(|places| match places {
            CreateIn::Instance => Held::Instance,
            CreateIn::Own => Held::Everywhere,
            CreateIn::Listed(_) => Held::OnlyIn(named(CREATE_AT)),
        });
        let makes_repos = creates.is_some() || permissions.iter().any(|entry| entry.name == "fork:write");
        Api {
            class: grant.risk(),
            packages: within(&held.packages_in, PACKAGES_AT),
            groups: within(&held.groups, GROUPS_AT),
            adds: makes_repos.then_some(held.adds_created),
            creates,
            permissions,
        }
    }

    fn render(&self, locale: Locale) -> Html {
        let held = |held: &Held, everywhere: String, only: String| {
            html! {
                p {
                    @match held {
                        Held::Instance => (t::summary_creates_anywhere(locale)),
                        Held::Everywhere => (everywhere),
                        Held::OnlyIn(names) => {
                            (only)
                            @for name in names { " " code { (name) } }
                            "."
                        }
                    }
                }
            }
        };
        html! {
            p { (t::summary_api(locale)) }
            ul {
                @for entry in &self.permissions {
                    li { code { (entry.name) } (view::risk_badge(entry.risk, locale)) " " (view::permission_sentence(entry, locale)) }
                }
            }
            @if let Some(creates) = &self.creates {
                (held(creates, t::summary_creates_own(locale), t::summary_creates_only_in(locale)))
            }
            @if let Some(packages) = &self.packages {
                (held(packages, t::summary_packages_own(locale), t::summary_packages_only_in(locale)))
            }
            @if let Some(groups) = &self.groups {
                (held(groups, t::summary_groups_own(locale), t::summary_groups_only_in(locale)))
            }
            @if let Some(adds) = self.adds {
                p { (if adds { t::summary_adds_created(locale) } else { t::summary_leaves_created(locale) }) }
            }
        }
    }
}

/// The highest permission one of `grant`'s asks for on a repo.
fn needed(grant: &ApiGrant) -> Option<Permission> {
    let held = grant.translated();
    CATALOGUE
        .iter()
        .filter(|entry| entry.subject.place() == Place::Repos)
        .filter(|entry| held.permissions.get(&entry.subject) == Some(&entry.level))
        .filter_map(|entry| entry.role)
        .max()
}

/// What `tier` on a repo comes to for a token with `api`: a permission that only
/// reads makes nothing of a higher tier, and git has no settings to change.
fn level(tier: Option<Permission>, api: Option<&ApiGrant>) -> Level {
    let most = match api.map(needed) {
        None => Some(Permission::Developer),
        Some(needed) => needed,
    };
    match tier.min(most) {
        None | Some(Permission::Guest) => Level::None,
        Some(Permission::Reporter) => Level::Read,
        Some(Permission::Developer) => Level::Write,
        Some(Permission::Maintainer | Permission::Owner) => Level::Maintain,
    }
}

impl Level {
    fn words(self, locale: Locale) -> String {
        match self {
            Level::None => t::summary_level_none(locale),
            Level::Read => t::summary_level_read(locale),
            Level::Write => t::summary_level_write(locale),
            Level::Maintain => t::summary_level_maintain(locale),
        }
    }
}

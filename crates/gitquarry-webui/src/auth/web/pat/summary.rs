//! What a token will be able to do, in words, before it is made or edited.

use super::editing::{Editing, edit_refusal};
use super::form::{PackagePlaces, PatForm};
use super::plan::{Grant, plan, refusal};
use super::{failed, view};
use axum::http::HeaderMap;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{EditOutcome, Widening, preview_edit};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, User};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::auth::pat as t;
use maud::{Html, html};

pub(super) enum Summary {
    /// Nothing asked for yet.
    Empty,
    /// The form can't make a token as it is; holds the message a submit
    /// would get.
    Refused(String),
    Ready(Reach),
}

/// What one token reaches.
pub(super) struct Reach {
    /// `None` for a git token.
    scopes: Option<Vec<ApiScope>>,
    /// `None` without `repo:create`.
    creates: Option<Creates>,
    /// `None` without a permission on packages.
    packages: Option<PackagesReach>,
    repos: Vec<RepoReach>,
    expires_at: Option<String>,
    /// Saving it takes confirming who its owner is.
    asks_identity: bool,
}

/// Where `repo:create` works and what comes of it.
struct Creates {
    /// `None` for every namespace of its owner's.
    only_in: Option<Vec<String>>,
    /// Whether the token may go on to use what it creates.
    adds: bool,
}

/// Whose packages it reaches.
enum PackagesReach {
    Everywhere,
    OnlyIn(Vec<String>),
}

struct RepoReach {
    name: String,
    level: Level,
    /// A ticked scope needs more than the token gets here.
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
    pub(super) async fn of(ctx: &AppContext, headers: &HeaderMap, me: &User, form: &PatForm, locale: Locale) -> Self {
        Self::ready(Reach::of_new(ctx, headers, me, form, locale).await)
    }

    /// What the token `editing` would be once `form` is saved.
    pub(super) async fn of_edit(
        ctx: &AppContext,
        headers: &HeaderMap,
        me: &User,
        form: &PatForm,
        editing: &Editing,
        locale: Locale,
    ) -> Self {
        Self::ready(Reach::of_edit(ctx, headers, me, form, editing, locale).await)
    }

    fn ready(reach: Result<Reach, String>) -> Self {
        match reach {
            Ok(reach) => Summary::Ready(reach),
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
        locale: Locale,
    ) -> Result<Self, String> {
        let plan = plan(ctx, headers, me, form, locale).await?;
        let expires_at = plan
            .lifetime
            .expires_at(ctx, plan.grant.api.as_ref())
            .map_err(|e| refusal(&e.into(), locale))?;
        Reach::of(ctx, me, form, plan.grant, expires_at, locale).await
    }

    async fn of_edit(
        ctx: &AppContext,
        headers: &HeaderMap,
        me: &User,
        form: &PatForm,
        editing: &Editing,
        locale: Locale,
    ) -> Result<Self, String> {
        let (change, names) = editing.change(ctx, headers, me, form, locale).await?;
        // As confirmed, so that whether it widens is left for this page to say.
        let previewed = preview_edit(ctx, editing.token.clone(), &change, Widening::Confirmed)
            .await
            .map_err(|e| failed(&e, locale))?;
        let edited = match previewed {
            EditOutcome::Edited(edited) | EditOutcome::Widens(edited) => edited,
            EditOutcome::Refused(refused) => return Err(edit_refusal(refused, locale)),
            EditOutcome::Denied(_) | EditOutcome::Gone | EditOutcome::Conflict => return Err(t::try_again(locale)),
        };
        let asks_identity = edited.widens();
        let grant = Grant {
            repos: edited.after.scopes,
            names,
            api: edited.after.api,
        };
        let reach = Reach::of(ctx, me, form, grant, edited.after.expires_at, locale).await?;
        Ok(Reach { asks_identity, ..reach })
    }

    /// Leaves out a repo of `grant` that has no name there.
    async fn of(
        ctx: &AppContext,
        me: &User,
        form: &PatForm,
        mut grant: Grant,
        expires_at: Option<String>,
        locale: Locale,
    ) -> Result<Self, String> {
        let mut repos = Vec::new();
        // Package, account and admin scopes never reach into a repo, even one
        // the token names.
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
        let packages = form
            .packages_in()
            .filter(|_| grant.api.is_some() && form.holds_packages());
        let creates = grant.api.as_ref().filter(|_| form.has_scope(ApiScope::RepoCreate));
        Ok(Reach {
            creates: creates.map(|grant| Creates {
                only_in: form
                    .creates_only_in()
                    .map(|names| names.into_iter().map(str::to_string).collect()),
                adds: grant.adds_created,
            }),
            packages: packages.map(|places| match places {
                PackagePlaces::Own => PackagesReach::Everywhere,
                PackagePlaces::Listed(names) => PackagesReach::OnlyIn(names.into_iter().map(str::to_string).collect()),
            }),
            scopes: grant.api.map(|grant| grant.names().into_iter().collect()),
            repos,
            expires_at,
            asks_identity: false,
        })
    }

    fn render(&self, locale: Locale) -> Html {
        html! {
            @match &self.scopes {
                None => p { (t::summary_git(locale)) },
                Some(scopes) => {
                    p { (t::summary_api(locale)) }
                    ul {
                        @for scope in scopes {
                            li { code { (scope.as_str()) } " " (view::scope_sentence(*scope, locale)) }
                        }
                    }
                }
            }
            @if let Some(creates) = &self.creates {
                p {
                    @match &creates.only_in {
                        None => (t::summary_creates_own(locale)),
                        Some(names) => {
                            (t::summary_creates_only_in(locale))
                            @for name in names { " " code { (name) } }
                            "."
                        }
                    }
                    " "
                    (if creates.adds { t::summary_adds_created(locale) } else { t::summary_leaves_created(locale) })
                }
            }
            @match &self.packages {
                None => {}
                Some(PackagesReach::Everywhere) => p { (t::summary_packages_own(locale)) },
                Some(PackagesReach::OnlyIn(names)) => p {
                    (t::summary_packages_only_in(locale))
                    @for name in names { " " code { (name) } }
                    "."
                },
            }
            @if self.repos.is_empty() {
                p { (t::summary_no_repos(locale)) }
            } @else {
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
            p {
                @match &self.expires_at {
                    Some(at) => (t::summary_expires(locale, at)),
                    None => (t::summary_never_expires(locale)),
                }
            }
            @if self.asks_identity { p class="alert alert-warn" { (t::summary_asks_identity(locale)) } }
        }
    }
}

/// The highest permission a scope of `grant` asks for on a repo.
fn needed(grant: &ApiGrant) -> Option<Permission> {
    grant
        .names()
        .into_iter()
        .filter_map(|scope| match scope {
            ApiScope::RepoAdmin => Some(Permission::Maintainer),
            ApiScope::RepoWrite | ApiScope::RepoMerge | ApiScope::TrackerWrite => Some(Permission::Developer),
            ApiScope::RepoRead | ApiScope::TrackerRead => Some(Permission::Reporter),
            ApiScope::PackagesRead
            | ApiScope::PackagesWrite
            | ApiScope::AccountRead
            | ApiScope::AccountWrite
            | ApiScope::AdminRead
            | ApiScope::AdminWrite
            | ApiScope::RepoCreate => None,
        })
        .max()
}

/// What `tier` on a repo comes to for a token with `api`: a scope that only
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

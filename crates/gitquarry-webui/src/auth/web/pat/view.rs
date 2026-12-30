//! The page's markup. Everything in it works without JavaScript; what
//! `style/pat.js` adds (the filter, more path rows, the summary as one types)
//! is marked with `data-pat-*`.

use super::Shown;
use super::editing::Editing;
use super::form::{
    Access, FILE, LISTED, OFFERED_SCOPES, OWN, PATH, PATH_KIND, PATH_REPO, PackagePlaces, PatForm, PathRow, Preset,
    REPO_ACCESS,
};
use super::repos::{RepoChoice, RepoChoices};
use crate::auth::web::passkey;
use crate::auth::web::reauth::Means;
use crate::webui::{PreEscaped, field, render_flash, secret_field, settings_section};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{DEFAULT_LIFETIME_DAYS, MAX_LIFETIME_DAYS, RISK_DEFAULT_LIFETIME_DAYS};
use gitquarry_core::auth::entities::{ApiScope, PersonalAccessToken};
use gitquarry_core::auth::token_permissions::{CreateIn, Risk, Within};
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::auth::{pat as t, security as reauth};
use maud::{Html, html};
use std::collections::HashMap;

const URL: &str = "/_account/pat";

/// The path rows of an untouched form; without JavaScript there are no more
/// than one past those filled in.
const PATH_ROWS: usize = 2;

/// The most days a token may be given, by what it can do.
#[derive(Clone, Copy)]
pub(super) struct Maxima {
    any: Option<u32>,
    sensitive: u32,
    admin: u32,
}

impl Maxima {
    pub(super) fn of(ctx: &AppContext) -> Self {
        let max = |risk| ctx.api_limits.max_token_lifetime_days_for(risk);
        Maxima {
            any: max(Risk::Normal),
            sensitive: max(Risk::Sensitive).unwrap_or(MAX_LIFETIME_DAYS),
            admin: max(Risk::Administration).unwrap_or(MAX_LIFETIME_DAYS),
        }
    }
}

pub(super) struct Page<'a> {
    pub(super) tokens: &'a [PersonalAccessToken],
    pub(super) repo_names: &'a HashMap<Uid, String>,
    pub(super) form: &'a PatForm,
    pub(super) choices: &'a RepoChoices,
    /// What the viewer can confirm who they are with.
    pub(super) means: Means,
    pub(super) csrf: &'a str,
    pub(super) maxima: Maxima,
    pub(super) shown: Shown<'a>,
    pub(super) locale: Locale,
}

/// What one scope lets a token do, in one sentence.
pub(super) fn scope_sentence(scope: ApiScope, locale: Locale) -> String {
    match scope {
        ApiScope::RepoRead => t::scope_repo_read(locale),
        ApiScope::RepoWrite => t::scope_repo_write(locale),
        ApiScope::RepoMerge => t::scope_repo_merge(locale),
        ApiScope::RepoAdmin => t::scope_repo_admin(locale),
        ApiScope::RepoCreate => t::scope_repo_create(locale),
        ApiScope::TrackerRead => t::scope_tracker_read(locale),
        ApiScope::TrackerWrite => t::scope_tracker_write(locale),
        ApiScope::PackagesRead => t::scope_packages_read(locale),
        ApiScope::PackagesWrite => t::scope_packages_write(locale),
        ApiScope::AccountRead => t::scope_account_read(locale),
        ApiScope::AccountWrite => t::scope_account_write(locale),
        ApiScope::AdminRead => t::scope_admin_read(locale),
        ApiScope::AdminWrite => t::scope_admin_write(locale),
    }
}

fn preset_name(preset: Preset, locale: Locale) -> String {
    match preset {
        Preset::Clone => t::preset_clone(locale),
        Preset::Ci => t::preset_ci(locale),
        Preset::Gq => t::preset_gq(locale),
        Preset::Create => t::preset_create(locale),
        Preset::Packages => t::preset_packages(locale),
    }
}

fn shown(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

/// The form's lifetime choice: `unset` first, which is sent empty, then 30 and
/// 90 days where the maximum allows them, then the maximum itself or, with
/// none, no expiry, then a custom number of days, which always wins over the
/// choice. `form`'s own choice is selected again.
fn lifetime_field(form: &PatForm, max: Option<u32>, unset: &str, hint: &str, locale: Locale) -> Html {
    let presets = [30, DEFAULT_LIFETIME_DAYS];
    html! {
        (field(Some("pat-lifetime"), &t::lifetime_label(locale), Some(hint), html! {
            select name="lifetime" id="pat-lifetime" {
                option value="" selected[form.lifetime.is_empty()] { (unset) }
                @for days in presets {
                    @if max.is_none_or(|max| days <= max) {
                        option value=(days) selected[form.lifetime == days.to_string()] { (t::lifetime_days(locale, days)) }
                    }
                }
                @match max {
                    Some(max) if !presets.contains(&max) => {
                        option value="max" selected[form.lifetime == "max"] { (t::lifetime_max(locale, max)) }
                    }
                    Some(_) => {}
                    None => { option value="never" selected[form.lifetime == "never"] { (t::lifetime_no_expiry(locale)) } }
                }
                option value="custom" selected[form.lifetime == "custom"] { (t::lifetime_custom(locale)) }
            }
            " "
            input name="expires_days" type="number" min="1" max=(max.unwrap_or(MAX_LIFETIME_DAYS)) size="6" value=[shown(&form.expires_days)] placeholder=(t::expires_days_placeholder(locale)) aria-label=(t::expires_days_label(locale));
        }))
    }
}

/// What leaving the lifetime of a new token alone gives it. Which default
/// applies depends on the scopes ticked.
fn default_lifetime(maxima: Maxima, locale: Locale) -> String {
    let default = maxima
        .any
        .map_or(DEFAULT_LIFETIME_DAYS, |max| max.min(DEFAULT_LIFETIME_DAYS));
    let admin = maxima.sensitive.min(RISK_DEFAULT_LIFETIME_DAYS);
    if admin < default {
        t::lifetime_default_admin(locale, default, admin)
    } else {
        t::lifetime_default(locale, default)
    }
}

impl Page<'_> {
    /// The forms below (revoke, create, edit) target this one `#pat-body` wrapper:
    /// revoking changes the table, creating adds a row *and* shows the
    /// one-time secret banner above it — either way the whole thing has to
    /// refresh, not just the form that submitted, same reasoning
    /// `render_appearance_page`'s own doc comment gives.
    pub(super) fn render(mut self) -> Html {
        let locale = self.locale;
        html! {
            div id="pat-body" {
                (PreEscaped(render_flash(self.shown.message.take(), locale)))

                @if let Some(new) = self.shown.created {
                    div class="alert alert-warn" { span class="alert-body" { (t::secret_reveal_warning(locale)) } }
                    (secret_field(&new.secret, locale))
                    @if new.administers_instance() {
                        div class="alert alert-warn" {
                            span class="alert-body" {
                                @match &new.token.expires_at {
                                    Some(expires) => { (t::admin_token_expires(locale, expires)) }
                                    None => { (t::admin_token_never_expires(locale)) }
                                }
                            }
                        }
                    }
                }

                (self.token_table())
                @match self.shown.editing {
                    Some(editing) => (settings_section(&t::edit_heading(locale, &editing.token.label), Some(&t::edit_intro(locale)), self.edit_form(editing))),
                    None => (settings_section(&t::create_heading(locale), None, self.create_form())),
                }
            }
        }
    }

    fn token_table(&self) -> Html {
        let locale = self.locale;
        html! {
            (settings_section(&t::tokens_heading(locale), Some(&t::page_intro(locale)), html! {
                table class="list pat-tokens" {
                    tr {
                        th { (t::label_column_header(locale)) }
                        th { (t::kind_column_header(locale)) }
                        th { (t::repos_label(locale)) }
                        th { (t::expires_column_header(locale)) }
                        th { (t::last_used_column_header(locale)) }
                        th {}
                    }
                    @if self.tokens.is_empty() {
                        tr { td colspan="6" { em { (t::no_tokens_yet_hint(locale)) } } }
                    }
                    @for token in self.tokens {
                        tr {
                            td data-label=(t::label_column_header(locale)) { (token.label) }
                            td data-label=(t::kind_column_header(locale)) {
                                @match &token.api {
                                    None => { (t::kind_git(locale)) }
                                    Some(grant) => {
                                        (t::kind_api(locale))
                                        @for label in grant.labels() { " " code { (label) } }
                                        @if let Some(CreateIn::Listed(places)) = &grant.create_in {
                                            " (" (t::creates_in_some(locale, places.len())) ")"
                                        }
                                        @if let Some(Within::Listed(places)) = &grant.packages_in {
                                            " (" (t::packages_in_some(locale, places.len())) ")"
                                        }
                                    }
                                }
                            }
                            td data-label=(t::repos_label(locale)) {
                                @for (i, (repo_uid, perm)) in token.scopes.iter().enumerate() {
                                    @if i > 0 { ", " }
                                    code { (self.repo_names.get(repo_uid).map(String::as_str).unwrap_or("?")) ":" (format!("{perm:?}").to_lowercase()) }
                                    @if let Some(paths) = token.api.as_ref().and_then(|grant| grant.paths.get(repo_uid)) {
                                        " ("
                                        @for (j, path) in paths.iter().enumerate() {
                                            @if j > 0 { ", " }
                                            code { (path) }
                                        }
                                        ")"
                                    }
                                }
                            }
                            td data-label=(t::expires_column_header(locale)) { (token.expires_at.as_deref().unwrap_or("—")) }
                            td data-label=(t::last_used_column_header(locale)) { (token.last_used_at.as_deref().unwrap_or("—")) }
                            td {
                                @if !access::has_expired(token) {
                                    a class="btn secondary" href={ (URL) "?edit=" (token.uid.as_str()) "#edit-token" } { (t::edit_button(locale)) }
                                    " "
                                }
                                form method="post" action=(URL) class="inline-form" data-async data-async-target="#pat-body" data-confirm=(t::revoke_confirm(locale, &token.label)) {
                                    (PreEscaped(self.csrf))
                                    input type="hidden" name="pat_action" value="revoke";
                                    input type="hidden" name="uid" value=(token.uid.as_str());
                                    button type="submit" { (t::revoke_button(locale)) }
                                }
                            }
                        }
                    }
                }
            }))
        }
    }

    fn create_form(&self) -> Html {
        let (locale, maxima) = (self.locale, self.maxima);
        let max = maxima.any;
        let hint = match max {
            Some(max) => t::lifetime_hint_max(locale, max, maxima.sensitive, maxima.admin),
            None => t::lifetime_hint_open(locale, maxima.sensitive, maxima.admin),
        };
        html! {
            (self.presets())
            form id="create-token" method="post" action=(URL) class="form-grid pat-form" data-async data-async-target="#pat-body" {
                (PreEscaped(self.csrf))
                input type="hidden" name="pat_action" value="create";
                (self.label())
                (lifetime_field(self.form, max, &default_lifetime(maxima, locale), &hint, locale))
                (self.kinds())
                (self.scopes())
                (self.creation())
                (self.package_places())
                (self.repos())
                (self.paths())
                (self.admin_warning())
                (self.shown.summary.render(locale))
                (self.identity(&t::create_identity_hint(locale)))
                div class="wide pat-actions" {
                    // First, because it is the button Enter presses.
                    button type="submit" { (t::create_button(locale)) }
                    (self.preview_button())
                }
            }
        }
    }

    /// The create form without the choice of a kind, which a token never
    /// changes; a git token has no scopes or paths to show either.
    fn edit_form(&self, editing: &Editing) -> Html {
        let (locale, maxima) = (self.locale, self.maxima);
        let max = maxima.any;
        let kept = match &editing.token.expires_at {
            Some(at) => t::lifetime_kept(locale, at),
            None => t::lifetime_kept_never(locale),
        };
        let hint = match max {
            Some(max) => t::edit_lifetime_hint_max(locale, max, maxima.sensitive, maxima.admin),
            None => t::edit_lifetime_hint_open(locale, maxima.sensitive, maxima.admin),
        };
        let unseen = editing.unseen().count();
        html! {
            form id="edit-token" method="post" action=(URL) class="form-grid pat-form" data-async data-async-target="#pat-body" {
                (PreEscaped(self.csrf))
                input type="hidden" name="pat_action" value="edit";
                input type="hidden" name="uid" value=(editing.token.uid.as_str());
                (self.label())
                (lifetime_field(self.form, max, &kept, &hint, locale))
                @if editing.is_api() {
                    (self.scopes())
                    (self.creation())
                    (self.package_places())
                }
                (self.repos())
                @if unseen > 0 {
                    label class="wide" {
                        input type="checkbox" name="drop_unseen" value="1" checked[self.form.drops_unseen()];
                        " " (t::edit_drop_unseen(locale, unseen))
                    }
                }
                @if editing.is_api() {
                    (self.paths())
                    (self.admin_warning())
                }
                (self.shown.summary.render(locale))
                (self.identity(&t::edit_identity_hint(locale)))
                div class="wide pat-actions" {
                    button type="submit" { (t::edit_save_button(locale)) }
                    (self.preview_button())
                    a class="btn secondary" href=(URL) { (t::edit_cancel(locale)) }
                }
            }
        }
    }

    /// Where the viewer confirms who they are; `hint` says what for.
    fn identity(&self, hint: &str) -> Html {
        let (locale, means) = (self.locale, self.means);
        if means.secret {
            return field(
                Some("pat-reauth"),
                &reauth::reauth_label(locale),
                Some(&format!("{hint} {}", reauth::reauth_hint(locale))),
                html! { input type="password" name="reauth" size="30" autocomplete="current-password" id="pat-reauth"; },
            );
        }
        field(
            None,
            &reauth::reauth_label(locale),
            Some(hint),
            html! {
                @if means.passkey { (passkey::confirm_control(&t::confirm_with_passkey_button(locale))) }
                @if means.oidc {
                    @match &self.shown.sign_in {
                        Some(url) => p { a class="btn" href=(url) { (t::sign_in_again_button(locale)) } " " (t::sign_in_after_changes_hint(locale)) },
                        None => p { (t::sign_in_again_hint(locale)) },
                    }
                }
                @if !means.any() { p { (t::cannot_confirm(locale)) } }
            },
        )
    }

    fn label(&self) -> Html {
        let locale = self.locale;
        field(
            Some("pat-label"),
            &t::label_column_header(locale),
            Some(&t::label_hint(locale, access::MAX_PAT_LABEL_LEN)),
            html! {
                input name="label" size="30" value=[shown(&self.form.label)] placeholder=(t::label_placeholder(locale)) id="pat-label";
            },
        )
    }

    fn admin_warning(&self) -> Html {
        html! { p class="alert alert-warn wide admin-scopes-warning api-only" { (t::admin_scopes_warning(self.locale)) } }
    }

    fn preview_button(&self) -> Html {
        html! {
            button type="submit" name="preview" value="page" class="secondary" data-pat-preview { (t::preview_button(self.locale)) }
        }
    }

    fn presets(&self) -> Html {
        let locale = self.locale;
        html! {
            nav class="pat-presets" aria-label=(t::presets_label(locale)) {
                strong { (t::presets_label(locale)) }
                @for preset in Preset::ALL {
                    a class="btn secondary" href={ (URL) "?use=" (preset.as_str()) "#create-token" }
                        aria-current=[(self.shown.preset == Some(preset)).then_some("true")] { (preset_name(preset, locale)) }
                }
                span class="hint" { (t::presets_hint(locale)) }
            }
        }
    }

    fn kinds(&self) -> Html {
        let locale = self.locale;
        let api = self.form.is_api();
        html! {
            fieldset class="wide pat-choices" {
                legend { (t::kind_column_header(locale)) }
                label {
                    input type="radio" name="kind" value="git" checked[!api];
                    span { strong { (t::kind_git(locale)) } " " span class="hint" { (t::kind_git_hint(locale)) } }
                }
                label {
                    input type="radio" name="kind" value="api" checked[api];
                    span { strong { (t::kind_api(locale)) } " " span class="hint" { (t::kind_api_hint(locale)) } }
                }
            }
        }
    }

    fn scopes(&self) -> Html {
        let locale = self.locale;
        html! {
            fieldset class="wide pat-choices api-only" {
                legend { (t::api_scopes_label(locale)) }
                span class="hint" { (t::api_scopes_hint(locale)) }
                @for &scope in OFFERED_SCOPES {
                    label {
                        input type="checkbox" name=(scope.as_str()) value="1" checked[self.form.has_scope(scope)];
                        span { code { (scope.as_str()) } " " span class="hint" { (scope_sentence(scope, locale)) } }
                    }
                }
            }
        }
    }

    /// Where `repo:create` is held, and whether the token names what it creates.
    fn creation(&self) -> Html {
        let (locale, form) = (self.locale, self.form);
        let listed = form.creates_only_in().is_some();
        html! {
            fieldset class="wide api-only pat-create" {
                legend { (t::create_in_label(locale)) }
                (field(Some("pat-create-in"), &t::create_in_where(locale), None, html! {
                    select name="create_in" id="pat-create-in" {
                        option value="own" { (t::create_in_own(locale)) }
                        option value=(LISTED) selected[listed] { (t::create_in_listed(locale)) }
                    }
                }))
                (field(Some("pat-create-namespaces"), &t::create_namespaces_label(locale), Some(&t::create_namespaces_hint(locale)), html! {
                    input name="create_namespaces" size="60" value=[shown(&form.create_namespaces)] placeholder=(t::create_namespaces_placeholder(locale)) id="pat-create-namespaces";
                }))
                label {
                    input type="checkbox" name="adds_created" value="1" checked[form.adds_created()];
                    " " (t::adds_created_label(locale))
                }
            }
        }
    }

    /// Where a permission on packages is held. Nothing is chosen to begin with.
    fn package_places(&self) -> Html {
        let (locale, form) = (self.locale, self.form);
        let chosen = form.packages_in();
        let own = matches!(chosen, Some(PackagePlaces::Own));
        let listed = matches!(chosen, Some(PackagePlaces::Listed(_)));
        html! {
            fieldset class="wide api-only pat-packages" {
                legend { (t::packages_in_label(locale)) }
                (field(Some("pat-packages-in"), &t::create_in_where(locale), None, html! {
                    select name="packages_in" id="pat-packages-in" {
                        option value="" { (t::packages_in_unsaid(locale)) }
                        option value=(LISTED) selected[listed] { (t::create_in_listed(locale)) }
                        option value=(OWN) selected[own] { (t::packages_in_own(locale)) }
                    }
                }))
                (field(Some("pat-package-namespaces"), &t::create_namespaces_label(locale), Some(&t::package_namespaces_hint(locale)), html! {
                    input name="package_namespaces" size="60" value=[shown(&form.package_namespaces)] placeholder=(t::create_namespaces_placeholder(locale)) id="pat-package-namespaces";
                }))
            }
        }
    }

    fn repos(&self) -> Html {
        let (locale, form) = (self.locale, self.form);
        let mut by_hand = self.choices.unlisted_picks(form);
        by_hand.extend(shown(&form.scopes).map(str::to_string));
        let by_hand = by_hand.join(", ");
        html! {
            fieldset class="wide" {
                legend { (t::repo_picker_label(locale)) }
                span class="hint" { (t::repo_picker_hint(locale)) }
                @if let Some(preset) = self.shown.preset {
                    p {
                        @match preset.access() {
                            Some(Access::Read) => (t::preset_wants_read(locale)),
                            Some(Access::Write) => (t::preset_wants_write(locale)),
                            None => (t::preset_wants_none(locale)),
                        }
                    }
                }
                @if self.choices.listed.is_empty() {
                    p { em { (t::repo_picker_empty(locale)) } }
                } @else {
                    input type="search" aria-label=(t::repo_filter(locale)) placeholder=(t::repo_filter(locale)) data-pat-filter hidden;
                    ul class="pat-repos" {
                        @for repo in &self.choices.listed { (repo_row(repo, form.access_to(&repo.name), locale)) }
                    }
                }
                @if self.choices.truncated {
                    span class="hint" { (t::repo_picker_truncated(locale, self.choices.listed.len())) }
                }
                details open[!by_hand.is_empty()] {
                    summary { (t::repos_by_hand(locale)) }
                    (field(Some("pat-repos-by-hand"), &t::repos_label(locale), Some(&t::repos_hint(locale)), html! {
                        input name="scopes" size="60" value=[shown(&by_hand)] placeholder=(t::repos_placeholder(locale)) id="pat-repos-by-hand";
                    }))
                }
            }
        }
    }

    fn paths(&self) -> Html {
        let (locale, form) = (self.locale, self.form);
        let mut rows: Vec<PathRow<'_>> = form.path_rows().collect();
        rows.resize(PATH_ROWS.max(rows.len() + 1), PathRow::default());
        // Paths left on a git token are refused, so they have to be in sight.
        let api_only = self.shown.editing.is_some() || form.is_api() || !form.names_paths();
        html! {
            fieldset class={ "wide" @if api_only { " api-only" } } {
                legend { (t::path_picker_label(locale)) }
                span class="hint" { (t::path_picker_hint(locale)) }
                @for (number, row) in rows.iter().enumerate() { (self.path_row(number, *row)) }
                button type="button" class="secondary" data-pat-add-path hidden { (t::path_add(locale)) }
                details open[!form.paths.trim().is_empty()] {
                    summary { (t::paths_by_hand(locale)) }
                    (field(Some("pat-paths"), &t::paths_label(locale), Some(&t::paths_hint(locale)), html! {
                        textarea name="paths" rows="3" cols="60" placeholder=(t::paths_placeholder(locale)) id="pat-paths" { (form.paths) }
                    }))
                }
            }
        }
    }

    fn path_row(&self, number: usize, row: PathRow<'_>) -> Html {
        let locale = self.locale;
        let listed = |name: &str| self.choices.listed.iter().any(|repo| repo.name == name);
        html! {
            div class="pat-path" {
                select name={ (PATH_KIND) (number) } aria-label=(t::path_kind_label(locale)) {
                    option value="directory" { (t::path_kind_directory(locale)) }
                    option value=(FILE) selected[row.kind == FILE] { (t::path_kind_file(locale)) }
                }
                select name={ (PATH_REPO) (number) } aria-label=(t::path_repo_label(locale)) {
                    option value="" { (t::path_repo_choose(locale)) }
                    @if !row.repo.is_empty() && !listed(row.repo) {
                        option value=(row.repo) selected { (row.repo) }
                    }
                    @for repo in &self.choices.listed {
                        option value=(repo.name) selected[row.repo == repo.name] { (repo.label) }
                    }
                }
                input name={ (PATH) (number) } value=[shown(row.path)] aria-label=(t::path_label(locale)) placeholder=(t::path_example(locale));
            }
        }
    }
}

fn repo_row(repo: &RepoChoice, access: &str, locale: Locale) -> Html {
    let option = |offered: Access, label: String| {
        html! { option value=(offered.as_str()) selected[access == offered.as_str()] { (label) } }
    };
    html! {
        li data-pat-repo=(format!("{} {}", repo.name, repo.label).to_lowercase()) {
            label {
                span { (repo.label) }
                select name={ (REPO_ACCESS) (repo.name) } {
                    option value="" { (t::access_none(locale)) }
                    (option(Access::Read, t::access_read(locale)))
                    @if repo.writable { (option(Access::Write, t::access_write(locale))) }
                }
            }
        }
    }
}

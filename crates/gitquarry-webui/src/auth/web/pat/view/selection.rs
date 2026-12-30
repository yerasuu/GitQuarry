//! Which groups, repos and paths a token is for.

use super::forms::shown;
use super::{Page, tier_words};
use crate::auth::web::pat::editing::Editing;
use crate::auth::web::pat::form::{AUTO, FILE, PATH, PATH_KIND, PATH_REPO, PLACE_ACCESS, PathRow, REPO_ACCESS, TIERS};
use crate::webui::field;
use gitquarry_core::auth::entities::Permission;
use gitquarry_i18n::web::auth::pat as t;
use gitquarry_i18n::web::auth::pat_permissions as p;
use maud::{Html, html};

/// The path rows of an untouched form; without JavaScript there are no more
/// than one past those filled in.
const PATH_ROWS: usize = 2;

impl Page<'_> {
    /// The ceilings for one repo or place, up to what the viewer has there.
    fn access(&self, prefix: &str, name: &str, tier: Option<Permission>) -> Html {
        let locale = self.locale;
        let chosen = self.form.value(prefix, name);
        // A git token has no permissions to tell a ceiling from. The create
        // form can't know its kind without scripts, so it hides it by style.
        let auto = self.shown.editing.is_none_or(Editing::is_api);
        html! {
            select name={ (prefix) (name) } {
                option value="" { (t::access_none(locale)) }
                @if auto { option value=(AUTO) class="pat-auto" selected[chosen == AUTO] { (p::access_auto(locale)) } }
                @for (value, offered) in TIERS {
                    @if (offered >= Permission::Reporter && Some(offered) <= tier) || chosen == value {
                        option value=(value) selected[chosen == value] { (tier_words(offered, locale)) }
                    }
                }
            }
        }
    }

    pub(super) fn places(&self) -> Html {
        let locale = self.locale;
        let others = self
            .form
            .picked(PLACE_ACCESS)
            .filter(|(name, _)| !self.choices.places.iter().any(|place| place.name == *name));
        html! {
            fieldset class="wide pat-places" {
                legend { (p::places_label(locale)) }
                span class="hint" { (p::places_hint(locale)) }
                ul class="pat-repos" {
                    @for place in &self.choices.places {
                        li {
                            label {
                                span {
                                    (place.name)
                                    @if place.personal { " " span class="hint" { (p::personal_space(locale)) } }
                                }
                                (self.access(PLACE_ACCESS, &place.name, place.tier))
                            }
                        }
                    }
                    @for (name, _) in others {
                        li { label { span { (name) } (self.access(PLACE_ACCESS, name, None)) } }
                    }
                }
                p class="alert alert-warn pat-future" { (p::future_repos(locale)) }
            }
        }
    }

    pub(super) fn repos(&self) -> Html {
        let (locale, form) = (self.locale, self.form);
        let listed = &self.choices.repos;
        let others: Vec<_> = form
            .picked(REPO_ACCESS)
            .filter(|(name, _)| !listed.iter().any(|choice| choice.name == *name))
            .collect();
        html! {
            fieldset class="wide" {
                legend { (t::repo_picker_label(locale)) }
                span class="hint" { (t::repo_picker_hint(locale)) }
                @if let Some(preset) = self.shown.preset {
                    p {
                        @match preset.access() {
                            Some(Permission::Reporter) => (t::preset_wants_read(locale)),
                            Some(_) => (t::preset_wants_write(locale)),
                            None => (t::preset_wants_none(locale)),
                        }
                    }
                }
                @if listed.is_empty() && others.is_empty() {
                    p { em { (t::repo_picker_empty(locale)) } }
                } @else {
                    input type="search" aria-label=(t::repo_filter(locale)) placeholder=(t::repo_filter(locale)) data-pat-filter hidden;
                    ul class="pat-repos" {
                        @for repo in listed {
                            li data-pat-repo=(format!("{} {}", repo.name, repo.label).to_lowercase()) {
                                label {
                                    span { (repo.label) }
                                    (self.access(REPO_ACCESS, &repo.name, Some(repo.tier)))
                                }
                            }
                        }
                        @for &(name, _) in &others {
                            li data-pat-repo=(name.to_lowercase()) {
                                label { span { (name) } (self.access(REPO_ACCESS, name, None)) }
                            }
                        }
                    }
                }
                @if self.choices.truncated {
                    span class="hint" { (t::repo_picker_truncated(locale, listed.len())) }
                }
                // The one place for a repo past the end of the list.
                @if self.choices.truncated || !form.scopes.is_empty() {
                    details open[!form.scopes.is_empty()] {
                        summary { (t::repos_by_hand(locale)) }
                        (field(Some("pat-repos-by-hand"), &t::repos_label(locale), Some(&t::repos_hint(locale)), html! {
                            input name="scopes" size="60" value=[shown(&form.scopes)] placeholder=(t::repos_placeholder(locale)) id="pat-repos-by-hand";
                        }))
                    }
                }
            }
        }
    }

    pub(super) fn paths(&self) -> Html {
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
        let repos = &self.choices.repos;
        let listed = |name: &str| repos.iter().any(|repo| repo.name == name);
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
                    @for repo in repos {
                        option value=(repo.name) selected[row.repo == repo.name] { (repo.label) }
                    }
                }
                input name={ (PATH) (number) } value=[shown(row.path)] aria-label=(t::path_label(locale)) placeholder=(t::path_example(locale));
            }
        }
    }
}

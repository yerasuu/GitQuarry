//! The table of the viewer's tokens.

use super::{Page, URL, risk_badge, tier_words};
use crate::webui::{PreEscaped, settings_section};
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::PersonalAccessToken;
use gitquarry_core::auth::token_permissions::{CATALOGUE, CreateIn, Within};
use gitquarry_i18n::web::auth::pat as t;
use maud::{Html, html};

impl Page<'_> {
    pub(super) fn token_table(&self) -> Html {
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
                            td data-label=(t::kind_column_header(locale)) { (self.holds(token)) }
                            td data-label=(t::repos_label(locale)) { (self.reaches(token)) }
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

    /// Its kind and, for an API token, every permission it has.
    fn holds(&self, token: &PersonalAccessToken) -> Html {
        let locale = self.locale;
        let Some(grant) = token.api.as_ref().map(|grant| grant.translated()) else {
            return html! { (t::kind_git(locale)) };
        };
        let held = CATALOGUE
            .iter()
            .filter(|entry| grant.permissions.get(&entry.subject) == Some(&entry.level));
        html! {
            (t::kind_api(locale))
            @for entry in held { " " code { (entry.name) } (risk_badge(entry.risk, locale)) }
            @if let Some(CreateIn::Listed(places)) = &grant.create_in {
                " (" (t::creates_in_some(locale, places.len())) ")"
            }
            @if let Some(Within::Listed(places)) = &grant.packages_in {
                " (" (t::packages_in_some(locale, places.len())) ")"
            }
            @if let Some(Within::Listed(places)) = &grant.groups {
                " (" (t::groups_in_some(locale, places.len())) ")"
            }
        }
    }

    /// The groups and namespaces it names, then the repos.
    fn reaches(&self, token: &PersonalAccessToken) -> Html {
        let locale = self.locale;
        let name =
            |names: &std::collections::HashMap<_, String>, uid| names.get(uid).map_or("?", String::as_str).to_string();
        html! {
            @for (i, (place, &ceiling)) in token.namespaces.iter().enumerate() {
                @if i > 0 { ", " }
                (t::place_column_entry(locale, &name(self.place_names, place))) " (" (tier_words(ceiling, locale)) ")"
            }
            @if !token.namespaces.is_empty() && !token.scopes.is_empty() { ", " }
            @for (i, (repo, ceiling)) in token.scopes.iter().enumerate() {
                @if i > 0 { ", " }
                code { (name(self.repo_names, repo)) ":" (format!("{ceiling:?}").to_lowercase()) }
                @if let Some(paths) = token.api.as_ref().and_then(|grant| grant.paths.get(repo)) {
                    " ("
                    @for (j, path) in paths.iter().enumerate() {
                        @if j > 0 { ", " }
                        code { (path) }
                    }
                    ")"
                }
            }
        }
    }
}

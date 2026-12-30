//! The create and edit forms around their permissions and selection.

use super::{Maxima, Page, URL};
use crate::auth::web::passkey;
use crate::auth::web::pat::editing::Editing;
use crate::auth::web::pat::form::PatForm;
use crate::auth::web::pat::presets::Preset;
use crate::webui::{PreEscaped, field};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{DEFAULT_LIFETIME_DAYS, MAX_LIFETIME_DAYS, RISK_DEFAULT_LIFETIME_DAYS};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::auth::{pat as t, security as reauth};
use maud::{Html, html};

fn preset_name(preset: Preset, locale: Locale) -> String {
    match preset {
        Preset::Clone => t::preset_clone(locale),
        Preset::Ci => t::preset_ci(locale),
        Preset::Gq => t::preset_gq(locale),
        Preset::Create => t::preset_create(locale),
        Preset::Agent => t::preset_agent(locale),
        Preset::Packages => t::preset_packages(locale),
        Preset::Review => t::preset_review(locale),
        Preset::Release => t::preset_release(locale),
    }
}

pub(super) fn shown(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

/// The form's lifetime choice: `unset` first, which is sent empty, then 30 and
/// 90 days where the maximum allows them, then the maximum itself or, with
/// none, no expiry, then a custom number of days, which always wins over the
/// choice. `form`'s own choice is selected again.
pub(super) fn lifetime_field(form: &PatForm, max: Option<u32>, unset: &str, hint: &str, locale: Locale) -> Html {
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
/// applies depends on the permissions chosen.
pub(super) fn default_lifetime(maxima: Maxima, locale: Locale) -> String {
    let default = maxima
        .any
        .map_or(DEFAULT_LIFETIME_DAYS, |max| max.min(DEFAULT_LIFETIME_DAYS));
    let risky = maxima.sensitive.min(RISK_DEFAULT_LIFETIME_DAYS);
    if risky < default {
        t::lifetime_default_risky(locale, default, risky)
    } else {
        t::lifetime_default(locale, default)
    }
}

impl Page<'_> {
    pub(super) fn create_form(&self) -> Html {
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
                (self.permissions())
                (self.places())
                (self.repos())
                (self.creation())
                (self.package_places())
                (self.group_places())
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
    /// changes; a git token has no permissions or paths to show either.
    pub(super) fn edit_form(&self, editing: &Editing) -> Html {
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
        let unseen = editing.unseen();
        html! {
            form id="edit-token" method="post" action=(URL) class="form-grid pat-form" data-async data-async-target="#pat-body" {
                (PreEscaped(self.csrf))
                input type="hidden" name="pat_action" value="edit";
                input type="hidden" name="uid" value=(editing.token.uid.as_str());
                (self.label())
                (lifetime_field(self.form, max, &kept, &hint, locale))
                @if editing.is_api() {
                    (self.permissions())
                }
                (self.places())
                (self.repos())
                @if unseen > 0 {
                    label class="wide" {
                        input type="checkbox" name="drop_unseen" value="1" checked[self.form.drops_unseen()];
                        " " (t::edit_drop_unseen(locale, unseen))
                    }
                }
                @if editing.is_api() {
                    (self.creation())
                    (self.package_places())
                    (self.group_places())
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
    pub(super) fn identity(&self, hint: &str) -> Html {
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

    pub(super) fn label(&self) -> Html {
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

    pub(super) fn admin_warning(&self) -> Html {
        html! { p class="alert alert-warn wide admin-scopes-warning api-only" { (t::admin_scopes_warning(self.locale)) } }
    }

    pub(super) fn preview_button(&self) -> Html {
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
}

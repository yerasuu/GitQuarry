//! The page that approves a login of `gq`: the create form, filled in with what
//! `gq` asked for, under who asks for it.

use super::forms::{default_lifetime, lifetime_field};
use super::{Page, URL};
use crate::auth::web::pat::authorize;
use crate::webui::{Flash, PreEscaped, field, render_flash, settings_section};
use gitquarry_core::auth::gq_login::Waiting;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::auth::{gq_login as g, pat as t};
use maud::{Html, html};

/// A login of `gq` as the page shows it.
pub(in crate::auth::web::pat) struct Asking<'a> {
    pub(in crate::auth::web::pat) waiting: &'a Waiting,
    /// Where the browser is, as the server sees it.
    pub(in crate::auth::web::pat) address: &'a str,
}

impl Asking<'_> {
    fn render(&self, csrf: &str, locale: Locale) -> Html {
        let Waiting { code, request, age } = self.waiting;
        let minutes = age.as_secs() / 60;
        html! {
            table class="list" {
                tr { th scope="row" { (g::code_label(locale)) } td { code { (code) } } }
                tr {
                    th scope="row" { (g::device_label(locale)) }
                    td {
                        @match &request.device {
                            Some(device) => code { (device) },
                            None => (g::device_unsaid(locale)),
                        }
                    }
                }
                tr { th scope="row" { (g::address_label(locale)) } td { code { (request.address) } } }
                tr {
                    th scope="row" { (g::age_label(locale)) }
                    td { @if minutes == 0 { (g::age_now(locale)) } @else { (g::age(locale, minutes)) } }
                }
            }
            // Never says that both are the same: behind a proxy they can be
            // without it meaning anything.
            @if request.address != self.address {
                p class="alert alert-warn" { (g::other_address(locale, self.address)) }
            }
            p class="alert alert-warn" { strong { (g::warning(locale)) } }
            form method="post" action=(authorize::URL) data-async data-async-target="#pat-body" {
                (PreEscaped(csrf))
                input type="hidden" name="code" value=(code);
                input type="hidden" name="pat_action" value=(authorize::DENY);
                button type="submit" class="danger" { (g::deny_button(locale)) }
            }
        }
    }
}

impl Page<'_> {
    pub(in crate::auth::web::pat) fn authorize(mut self, asking: &Asking<'_>) -> Html {
        let locale = self.locale;
        html! {
            div id="pat-body" {
                (PreEscaped(render_flash(self.shown.message.take(), locale)))
                (settings_section(&g::heading(locale), Some(&g::intro(locale)), asking.render(self.csrf, locale)))
                (settings_section(&t::create_heading(locale), None, self.authorize_form(&asking.waiting.code)))
            }
        }
    }

    /// The create form for an API token, the only kind `gq` takes.
    fn authorize_form(&self, code: &str) -> Html {
        let (locale, maxima) = (self.locale, self.maxima);
        let hint = match maxima.any {
            Some(max) => t::lifetime_hint_max(locale, max, maxima.sensitive, maxima.admin),
            None => t::lifetime_hint_open(locale, maxima.sensitive, maxima.admin),
        };
        html! {
            form id="authorize-gq" method="post" action=(authorize::URL) class="form-grid pat-form" data-async data-async-target="#pat-body" {
                (PreEscaped(self.csrf))
                input type="hidden" name="pat_action" value=(authorize::APPROVE);
                input type="hidden" name="code" value=(code);
                input type="hidden" name="kind" value="api";
                (self.label())
                (lifetime_field(self.form, maxima.any, &default_lifetime(maxima, locale), &hint, locale))
                (self.permissions())
                (self.places())
                (self.repos())
                (self.creation())
                (self.package_places())
                (self.group_places())
                (self.paths())
                (self.admin_warning())
                (self.shown.summary.render(locale))
                // Never filled in again after a refusal: it is to be read off
                // the terminal.
                (field(Some("gq-confirmation"), &g::confirmation_label(locale), Some(&g::confirmation_hint(locale)), html! {
                    input name="confirmation" id="gq-confirmation" size="6" maxlength="8" autocomplete="off" autocapitalize="characters" spellcheck="false";
                }))
                (self.identity(&g::identity_hint(locale)))
                div class="wide pat-actions" {
                    // First, because it is the button Enter presses.
                    button type="submit" { (g::approve_button(locale)) }
                    (self.preview_button())
                }
            }
        }
    }
}

/// What is left of the page once there is nothing to approve.
pub(in crate::auth::web::pat) fn ended(message: Flash<'_>, locale: Locale) -> Html {
    html! {
        div id="pat-body" {
            (PreEscaped(render_flash(Some(message), locale)))
            p { a href=(URL) { (g::all_tokens_link(locale)) } }
        }
    }
}

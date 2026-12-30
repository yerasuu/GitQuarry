//! The page's markup. Everything in it works without JavaScript; what
//! `style/pat.js` adds (the filter, more path rows, the summary as one types)
//! is marked with `data-pat-*`.

mod authorize;
mod forms;
mod permissions;
mod selection;
mod tokens;
mod words;

pub(super) use authorize::{Asking, ended};
pub(super) use words::{permission_sentence, risk_badge, risk_words, tier_words};

use super::Shown;
use super::form::PatForm;
use super::repos::Choices;
use crate::auth::web::reauth::Means;
use crate::webui::{PreEscaped, render_flash, secret_field, settings_section};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain::pat::MAX_LIFETIME_DAYS;
use gitquarry_core::auth::entities::PersonalAccessToken;
use gitquarry_core::auth::token_permissions::Risk;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::auth::pat as t;
use maud::{Html, html};
use std::collections::HashMap;

const URL: &str = "/_account/pat";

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
    /// The namespaces the tokens name, by uid.
    pub(super) place_names: &'a HashMap<Uid, String>,
    pub(super) form: &'a PatForm,
    pub(super) choices: &'a Choices,
    /// What the viewer can confirm who they are with.
    pub(super) means: Means,
    pub(super) csrf: &'a str,
    pub(super) maxima: Maxima,
    pub(super) shown: Shown<'a>,
    pub(super) locale: Locale,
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
}

//! What the page calls permissions, risk classes and ceilings.

use gitquarry_core::auth::entities::Permission;
use gitquarry_core::auth::token_permissions::{Entry, Risk};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::auth::pat_permissions as p;
use maud::{Html, html};

/// What one permission lets a token do, in one sentence.
pub(in super::super) fn permission_sentence(entry: &Entry, locale: Locale) -> String {
    p::sentence(locale, entry.name)
}

pub(in super::super) fn risk_words(risk: Risk, locale: Locale) -> String {
    match risk {
        Risk::Normal => p::risk_normal(locale),
        Risk::Sensitive => p::risk_sensitive(locale),
        Risk::Administration => p::risk_administration(locale),
    }
}

/// The mark next to a permission worth more than an ordinary one.
pub(in super::super) fn risk_badge(risk: Risk, locale: Locale) -> Html {
    html! {
        @match risk {
            Risk::Normal => {}
            Risk::Sensitive => { " " span class="pat-risk" { (risk_words(risk, locale)) } }
            Risk::Administration => { " " span class="pat-risk pat-risk-admin" { (risk_words(risk, locale)) } }
        }
    }
}

pub(in super::super) fn tier_words(tier: Permission, locale: Locale) -> String {
    match tier {
        Permission::Guest => p::tier_guest(locale),
        Permission::Reporter => p::tier_reporter(locale),
        Permission::Developer => p::tier_developer(locale),
        Permission::Maintainer => p::tier_maintainer(locale),
        Permission::Owner => p::tier_owner(locale),
    }
}

//! One control per resource of the catalogue, and where the permissions that
//! aren't about repos are held.

use super::{Page, permission_sentence, risk_badge};
use crate::auth::web::pat::catalogue::{self, resource};
use crate::auth::web::pat::form::{CREATE_AT, GROUPS_AT, INSTANCE, LISTED, OWN, PACKAGES_AT, PERMISSION, Where};
use crate::auth::web::pat::places::PlaceChoice;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::auth::token_permissions::{Entry, Level};
use gitquarry_i18n::web::auth::pat as t;
use gitquarry_i18n::web::auth::pat_permissions as p;
use maud::{Html, html};

impl Page<'_> {
    pub(super) fn permissions(&self) -> Html {
        let locale = self.locale;
        html! {
            fieldset class="wide pat-permissions api-only" {
                legend { (p::permissions_label(locale)) }
                span class="hint" { (p::permissions_hint(locale)) }
                @for entries in catalogue::resources() { (self.resource(entries)) }
            }
        }
    }

    /// Nothing for a resource none of whose permissions can be given and is in
    /// the viewer's reach, unless the form already asks for one: what a token holds is
    /// always in sight, or saving it would take it away unseen.
    fn resource(&self, entries: &[Entry]) -> Html {
        let locale = self.locale;
        let Some(first) = entries.first() else {
            return html! {};
        };
        let name = resource(first);
        let chosen = self.form.value(PERMISSION, name);
        let offered: Vec<_> = entries
            .iter()
            .filter(|entry| entry.available && self.choices.viewer.reaches(entry) || entry.name == chosen)
            .collect();
        if offered.is_empty() {
            return html! {};
        }
        html! {
            div class="pat-permission" {
                label {
                    code { (name) }
                    select name={ (PERMISSION) (name) } {
                        option value="" { (t::access_none(locale)) }
                        @for entry in &offered {
                            option value=(entry.name) selected[chosen == entry.name] {
                                @match (entry.level, entry.name.ends_with(":create")) {
                                    (_, true) => (p::level_create(locale)),
                                    (Level::Read, false) => (t::access_read(locale)),
                                    (Level::Write, false) => (p::level_write(locale)),
                                }
                            }
                        }
                    }
                }
                ul class="hint" {
                    @for entry in &offered {
                        li { code { (entry.name) } (risk_badge(entry.risk, locale)) " " (permission_sentence(entry, locale)) }
                    }
                    @if offered.iter().any(|entry| !entry.available) { li { (p::unused(locale)) } }
                }
            }
        }
    }

    /// Where `repo:create` is held, and whether the token names what it creates.
    pub(super) fn creation(&self) -> Html {
        let (locale, form) = (self.locale, self.form);
        let held = form.held_at(&form.create_in, CREATE_AT);
        let anywhere = self.choices.viewer.admin || form.create_in == INSTANCE;
        html! {
            fieldset class="wide api-only pat-create" {
                legend { (t::create_in_label(locale)) }
                label {
                    (t::create_in_where(locale)) " "
                    select name="create_in" {
                        option value="" { (t::packages_in_unsaid(locale)) }
                        option value=(LISTED) selected[matches!(held, Where::Listed(_))] { (t::create_in_listed(locale)) }
                        option value=(OWN) selected[matches!(held, Where::Own)] { (t::create_in_own(locale)) }
                        @if anywhere {
                            option value=(INSTANCE) selected[matches!(held, Where::Instance)] { (p::create_in_instance(locale)) }
                        }
                    }
                }
                (self.boxes(CREATE_AT, |place| place.owned, &held))
            }
            label class="wide api-only pat-adds" {
                input type="checkbox" name="adds_created" value="1" checked[form.adds_created()];
                " " (t::adds_created_label(locale))
            }
        }
    }

    /// Where a permission on packages is held. Nothing is chosen to begin with.
    pub(super) fn package_places(&self) -> Html {
        let (locale, form) = (self.locale, self.form);
        let held = form.held_at(&form.packages_in, PACKAGES_AT);
        html! {
            fieldset class="wide api-only pat-packages" {
                legend { (t::packages_in_label(locale)) }
                label {
                    (t::create_in_where(locale)) " "
                    select name="packages_in" {
                        option value="" { (t::packages_in_unsaid(locale)) }
                        option value=(LISTED) selected[matches!(held, Where::Listed(_))] { (t::create_in_listed(locale)) }
                        option value=(OWN) selected[matches!(held, Where::Own)] { (t::packages_in_own(locale)) }
                    }
                }
                (self.boxes(PACKAGES_AT, |place| place.tier >= Some(Permission::Reporter), &held))
            }
        }
    }

    pub(super) fn group_places(&self) -> Html {
        let (locale, form) = (self.locale, self.form);
        let held = form.held_at(&form.groups_in, GROUPS_AT);
        html! {
            fieldset class="wide api-only pat-groups" {
                legend { (p::groups_in_label(locale)) }
                label {
                    (t::create_in_where(locale)) " "
                    select name="groups_in" {
                        option value="" { (t::packages_in_unsaid(locale)) }
                        option value=(LISTED) selected[matches!(held, Where::Listed(_))] { (t::create_in_listed(locale)) }
                        option value=(OWN) selected[matches!(held, Where::Own)] { (p::groups_in_own(locale)) }
                    }
                }
                (self.boxes(GROUPS_AT, |place| !place.personal, &held))
            }
        }
    }

    /// A box per place `fits`, and per one already ticked.
    fn boxes(&self, prefix: &str, fits: impl Fn(&PlaceChoice) -> bool, held: &Where<'_>) -> Html {
        let ticked: &[&str] = match held {
            Where::Listed(names) => names,
            Where::Unsaid | Where::Own | Where::Instance => &[],
        };
        let offered: Vec<_> = self
            .choices
            .places
            .iter()
            .filter(|place| fits(place))
            .map(|place| place.name.as_str())
            .collect();
        let others = ticked.iter().filter(|name| !offered.contains(name));
        html! {
            ul class="pat-boxes" {
                @for name in offered.iter().chain(others) {
                    li {
                        label {
                            input type="checkbox" name={ (prefix) (name) } value="1" checked[ticked.contains(name)];
                            " " (name)
                        }
                    }
                }
            }
        }
    }
}

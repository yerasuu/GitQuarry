//! What the reader is told of the issue, in the side column, and the forms to
//! choose something else. It shows nobody else's choice.

use crate::webui::PreEscaped;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::notifications as t;
use gitquarry_wire::tracker::Subscription;
use maud::{Html, html};

pub(super) struct SubscriptionBlock<'a> {
    /// `None` when it couldn't be read.
    pub state: Option<Subscription>,
    pub number: u64,
    pub repo_name: &'a str,
    pub csrf_html: &'a str,
    pub locale: Locale,
}

impl SubscriptionBlock<'_> {
    pub(super) fn render(&self) -> Html {
        let locale = self.locale;
        html! {
            section class="sidebar-field" id="sidebar-subscription" {
                h3 class="sidebar-field-title" { (t::subscription_heading(locale)) }
                @match self.state {
                    Some(Subscription::Default) => {
                        p { (t::state_default(locale)) }
                        (self.choose(Subscription::Subscribed, &t::subscribe_button(locale)))
                        (self.choose(Subscription::Muted, &t::mute_button(locale)))
                    }
                    Some(Subscription::Subscribed) => {
                        p { (t::state_subscribed(locale)) }
                        (self.choose(Subscription::Default, &t::unsubscribe_button(locale)))
                        (self.choose(Subscription::Muted, &t::mute_button(locale)))
                    }
                    Some(Subscription::Muted) => {
                        p { (t::state_muted(locale)) }
                        (self.choose(Subscription::Default, &t::unmute_button(locale)))
                        (self.choose(Subscription::Subscribed, &t::subscribe_button(locale)))
                    }
                    None => p class="muted" { (t::state_unavailable(locale)) }
                }
            }
        }
    }

    fn choose(&self, state: Subscription, label: &str) -> Html {
        html! {
            form method="post" action="/_issues/subscription" class="inline-form" {
                (PreEscaped(self.csrf_html))
                input type="hidden" name="repo" value=(self.repo_name);
                input type="hidden" name="number" value=(self.number);
                input type="hidden" name="state" value=(state.as_str());
                button type="submit" class="secondary" { (label) }
            }
        }
    }
}

//! Small reusable widgets.

/// Stands for any secret while it is hidden; its length says nothing of the
/// value's.
const SECRET_MASK: &str = "••••••••••••";

/// A secret, hidden until asked for, with a copy button. `value` is written
/// once, as the text of a closed `<details>`, never into an attribute:
/// `style/app.js` copies it from there without opening it, and closes it again
/// by itself. Without scripts the `<details>` still opens and there is no copy.
pub(crate) fn secret_field(value: &str, locale: gitquarry_i18n::Locale) -> maud::Html {
    maud::html! {
        div class="secret" data-secret {
            details {
                (secret_toggle(&gitquarry_i18n::shared::show_secret(locale), locale))
                pre { (value) }
            }
            span class="secret-mask" aria-hidden="true" { (SECRET_MASK) }
            button type="button" class="btn secondary secret-copy" data-secret-copy
                data-copied-label=(gitquarry_i18n::shared::copied_label(locale)) {
                (gitquarry_i18n::shared::copy_button(locale))
            }
        }
    }
}

/// [`secret_field`]'s hiding for content that isn't a text to copy, such as a
/// QR code, under a button reading `show`.
pub(crate) fn secret_block(show: &str, content: maud::Html, locale: gitquarry_i18n::Locale) -> maud::Html {
    maud::html! {
        div class="secret" data-secret {
            details {
                (secret_toggle(show, locale))
                (content)
            }
        }
    }
}

fn secret_toggle(show: &str, locale: gitquarry_i18n::Locale) -> maud::Html {
    maud::html! {
        summary class="btn secondary" {
            span class="secret-show" { (show) }
            span class="secret-hide" { (gitquarry_i18n::shared::hide_secret(locale)) }
        }
    }
}

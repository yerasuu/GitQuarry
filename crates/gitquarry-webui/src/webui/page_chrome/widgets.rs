//! Small reusable widgets.

/// A `[data-copy]` button — `style/app.js`'s delegated click handler writes
/// `value` to the clipboard and briefly swaps the button's own text to
/// `data-copied-label`, no other glue needed. Only worth reaching for where
/// the value is otherwise awkward to select by hand in full (a PAT secret,
/// not a short SHA already sitting right there as visible text).
pub(crate) fn copy_button(value: &str, locale: gitquarry_i18n::Locale) -> maud::Markup {
    maud::html! {
        // `.secondary`, not styler's default solid-accent `.btn`: the copy
        // action is a minor utility, not the primary thing on the page —
        // same reasoning `actions.rs`'s star/watch buttons use.
        button type="button" class="btn secondary copy-btn" data-copy=(value)
            data-copied-label=(gitquarry_i18n::shared::copied_label(locale)) {
            (gitquarry_i18n::shared::copy_button(locale))
        }
    }
}

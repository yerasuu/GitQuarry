use gitquarry_i18n::Locale;
use gitquarry_i18n::shared::settings::*;

#[test]
fn oidc_fields_go_together_differs_by_locale() {
    assert_ne!(oidc_fields_go_together(Locale::Es), oidc_fields_go_together(Locale::En));
}

#[test]
fn mirror_host_change_messages_differ_by_locale() {
    assert_ne!(
        mirror_host_changed_token_required(Locale::Es),
        mirror_host_changed_token_required(Locale::En)
    );
    assert_ne!(
        mirror_token_host_change_hint(Locale::Es),
        mirror_token_host_change_hint(Locale::En)
    );
}

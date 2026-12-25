use gitquarry_i18n::Locale;
use gitquarry_i18n::shared::merge_request::*;

#[test]
fn merge_request_not_found_carries_the_number() {
    assert!(merge_request_not_found(Locale::Es, 42).contains("42"));
}

#[test]
fn every_message_naming_a_merge_request_writes_its_number_with_a_bang() {
    use gitquarry_i18n::web::repo::merges::{close_confirm, merge_confirm, merge_confirm_with_branch_delete};
    for locale in [Locale::Es, Locale::En] {
        for text in [
            merge_request_not_found(locale, 42),
            merge_confirm(locale, 42, "t"),
            merge_confirm_with_branch_delete(locale, 42, "t"),
            close_confirm(locale, 42, "t"),
        ] {
            assert!(text.contains("merge request !42"), "{text}");
        }
    }
}

#[test]
fn merge_request_wrong_status_differs_by_locale() {
    assert_ne!(
        merge_request_wrong_status(Locale::Es),
        merge_request_wrong_status(Locale::En)
    );
}

#[test]
fn source_repo_not_a_fork_differs_by_locale() {
    assert_ne!(source_repo_not_a_fork(Locale::Es), source_repo_not_a_fork(Locale::En));
}

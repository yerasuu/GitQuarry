//! Counted messages of the issue pages agree with a count of one.

use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;

#[test]
fn a_count_of_one_takes_the_singular() {
    assert_eq!(t::sidebar_children_count(Locale::En, 1), "1 child");
    assert_eq!(t::sidebar_children_count(Locale::Es, 1), "1 hijo");
    assert_eq!(t::sidebar_children_count(Locale::En, 2), "2 children");
    assert_eq!(t::bulk_applied(Locale::En, 1, 1), "applied to 1 of 1 task");
    assert_eq!(t::bulk_applied(Locale::Es, 1, 1), "aplicado a 1 de 1 tarea");
    assert!(t::unreadable_issues_warning(Locale::Es, 1).contains("1 no se puede leer"));
    assert!(t::unreadable_links_warning(Locale::Es, 1).contains("1 no se puede leer"));
    assert!(t::unreadable_thread_warning(Locale::En, 1).starts_with("a comment or change"));
}

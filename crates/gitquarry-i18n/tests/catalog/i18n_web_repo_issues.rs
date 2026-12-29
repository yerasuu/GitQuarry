//! Counted messages of the issue pages agree with a count of one.

use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;

#[test]
fn a_count_of_one_takes_the_singular() {
    assert_eq!(t::time_minutes_ago(Locale::En, 1), "1 minute ago");
    assert_eq!(t::time_minutes_ago(Locale::Es, 1), "hace 1 minuto");
    assert_eq!(t::time_minutes_ago(Locale::En, 2), "2 minutes ago");
    assert_eq!(t::time_days_ago(Locale::Es, 1), "ayer");
    assert_eq!(t::bulk_applied(Locale::En, 1, 1), "applied to 1 of 1 task");
    assert_eq!(t::bulk_applied(Locale::Es, 1, 1), "aplicado a 1 de 1 tarea");
    assert!(t::unreadable_issues_warning(Locale::Es, 1).contains("1 no se puede leer"));
    assert!(t::unreadable_links_warning(Locale::Es, 1).contains("1 no se puede leer"));
    assert!(t::unreadable_thread_warning(Locale::En, 1).starts_with("a comment or change"));
}

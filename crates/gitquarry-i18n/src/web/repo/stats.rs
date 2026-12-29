use super::super::super::{Locale, msg};

msg!(commits_by_author_heading() { Locale::Es => "commits por autor", Locale::En => "commits by author" });
pub fn commits_by_month_heading(locale: Locale, n: usize) -> String {
    match (locale, n) {
        (Locale::Es, 1) => "commits por mes (último 1)".to_string(),
        (Locale::En, 1) => "commits by month (last 1)".to_string(),
        (Locale::Es, _) => format!("commits por mes (últimos {n})"),
        (Locale::En, _) => format!("commits by month (last {n})"),
    }
}
msg!(no_data_hint() { Locale::Es => "(sin datos)", Locale::En => "(no data)" });

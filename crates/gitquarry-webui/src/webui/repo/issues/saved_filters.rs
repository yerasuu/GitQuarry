//! The issue list's saved filters: the logged-in user's own, for this repo,
//! and the form that adds the current query to them.

use crate::auth::web::login;
use crate::webui::PreEscaped;
use crate::webui::url_encode;
use axum::http::HeaderMap;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::entities::SavedFilter;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::Uid;
use maud::{Html, html};

/// Read from the session's own record, so another user's filters can never
/// reach this page.
pub(super) async fn of_repo(ctx: &AppContext, headers: &HeaderMap, repo: &Uid) -> Vec<SavedFilter> {
    let Some(user) = login::current_user(ctx, headers).await else {
        return Vec::new();
    };
    user.saved_filters.into_iter().filter(|f| f.repo == *repo).collect()
}

/// The "views" menu. Nothing for an anonymous caller: `saved` is empty then, and `can_save`
/// (a session, and a `q` that parsed) gates the form that adds the query.
pub(super) fn panel(
    repo_name: &str,
    q: &str,
    can_save: bool,
    saved: &[SavedFilter],
    csrf_html: &str,
    locale: Locale,
) -> Html {
    let can_add = can_save && !q.trim().is_empty();
    if saved.is_empty() && !can_add {
        return html! {};
    }
    html! {
        details class="dropdown issue-menu issue-views" {
            summary { (t::views_menu(locale)) }
            div class="dropdown-menu" {
                @if !saved.is_empty() {
                    ul id="saved-filters" class="saved-filters" aria-label=(t::saved_filters_label(locale)) {
                        @for (n, filter) in saved.iter().enumerate() {
                            li id=(format!("saved-filter-{n}")) {
                                a href=(format!("/{}?view=issues&q={}", url_encode(repo_name), url_encode(&filter.query))) { (filter.name) }
                                " "
                                form method="post" action="/_issues/filters/delete" class="inline-form" {
                                    (PreEscaped(csrf_html))
                                    input type="hidden" name="repo" value=(repo_name);
                                    input type="hidden" name="name" value=(filter.name);
                                    button type="submit" aria-label=(t::delete_filter_label(locale, &filter.name)) { (t::delete_filter_button(locale)) }
                                }
                            }
                        }
                    }
                }
                @if can_add {
                    form id="saved-filter-form" method="post" action="/_issues/filters" class="inline-form" {
                        (PreEscaped(csrf_html))
                        input type="hidden" name="repo" value=(repo_name);
                        input type="hidden" name="q" value=(q);
                        input name="name" size="16" maxlength="40" required aria-label=(t::save_filter_name_label(locale));
                        " "
                        button type="submit" { (t::save_filter_button(locale)) }
                    }
                }
            }
        }
    }
}

//! One column: its heading, its cards and the forms that act on it.

use super::card::{BoardPage, Place, render_card};
use super::filter::BoardFilter;
use super::state_name;
use crate::webui::{PreEscaped, url_encode};
use gitquarry_i18n::web::repo::board as t;
use gitquarry_wire::tracker::{BoardColumnDto, WorkflowState};
use maud::{Html, html};

pub(super) fn render_column(
    page: &BoardPage<'_>,
    column_index: usize,
    column: &BoardColumnDto,
    filter: &BoardFilter<'_>,
) -> Html {
    let BoardPage {
        config,
        states,
        can_manage,
        locale,
        ..
    } = *page;
    let bound = column
        .bound_state
        .as_deref()
        .and_then(|id| states.iter().find(|s| s.id == id));
    let place = Place {
        column: column_index,
        bound,
    };
    let count = column.cards.len();
    let over = column.wip_limit.is_some_and(|limit| count > limit as usize);
    html! {
        section class=(if over { "board-column wip-over" } else { "board-column" })
            data-column-index=(column_index) data-card-total=(count) data-wip-limit=[column.wip_limit]
            data-wip-over-title=[column.wip_limit.map(|_| t::wip_over_limit_title(locale))] {
            h3 class="board-column-name" {
                (column.name) " "
                @match column.wip_limit {
                    Some(limit) if count > limit as usize => {
                        span class="badge danger" title=(t::wip_over_limit_title(locale)) { (count) " / " (limit) }
                    }
                    Some(limit) => span class="badge" { (count) " / " (limit) },
                    None => span class="badge" { (count) },
                }
            }
            @if let Some(id) = &column.bound_state {
                p class="board-column-state" {
                    @match bound {
                        Some(state) => (t::bound_state_hint(locale, &state_name(config, state, locale))),
                        None => (t::bound_state_missing(locale, id)),
                    }
                }
            }
            // Above the cards, so that the panel opens next to its button.
            @if can_manage {
                (column_menu(page, column_index, column, bound))
            }
            div class="board-cards" {
                @for card in column.cards.iter().filter(|c| filter.shows(&c.card, &page.data)) {
                    (render_card(page, card, place))
                }
                p class="board-empty" {
                    @if page.can_drag { (t::drop_hint(locale)) } @else { (t::no_cards_hint(locale)) }
                }
            }
            @if can_manage {
                (add_task(page, column_index, column))
                (add_card(page, column_index))
            }
        }
    }
}

fn column_fields(page: &BoardPage<'_>, column_index: usize) -> Html {
    html! {
        (PreEscaped(&page.csrf_html))
        input type="hidden" name="repo" value=(page.repo_name);
        input type="hidden" name="column" value=(column_index);
    }
}

/// The menu opens in the column's own flow: the row of columns scrolls
/// sideways, which clips anything positioned over its edge.
fn column_menu(
    page: &BoardPage<'_>,
    column_index: usize,
    column: &BoardColumnDto,
    bound: Option<&WorkflowState>,
) -> Html {
    let BoardPage {
        config, states, locale, ..
    } = *page;
    let fields = column_fields(page, column_index);
    html! {
        details class="board-menu" name="board-menu" {
            summary aria-label=(t::column_menu_label(locale, &column.name)) { span aria-hidden="true" { "⋯" } }
            div class="board-menu-panel" {
                details class="board-menu-section" {
                    summary { (t::rename_column_summary(locale)) }
                    form method="post" action="/_board/rename_column" class="board-menu-form" {
                        (fields)
                        input name="name" value=(column.name) aria-label=(t::rename_column_label(locale));
                        button type="submit" { (t::rename_column_button(locale)) }
                    }
                }
                details class="board-menu-section" {
                    summary { (t::column_settings_summary(locale)) }
                    form method="post" action="/_board/column_settings" class="board-menu-form" {
                        (fields)
                        div class="field" {
                            label for=(format!("column-{column_index}-bound-state")) { (t::bound_state_label(locale)) }
                            select id=(format!("column-{column_index}-bound-state")) name="bound_state" {
                                option value="" { (t::bound_state_none(locale)) }
                                @for state in states.iter() {
                                    option value=(state.id) selected[bound.is_some_and(|b| b.id == state.id)] {
                                        (state_name(config, state, locale))
                                    }
                                }
                            }
                        }
                        div class="field" {
                            label for=(format!("column-{column_index}-wip-limit")) { (t::wip_limit_label(locale)) }
                            input id=(format!("column-{column_index}-wip-limit")) type="number" name="wip_limit" min="1" max="999" value=[column.wip_limit];
                        }
                        button type="submit" { (t::save_column_settings_button(locale)) }
                    }
                }
                @if page.column_names.len() > 1 {
                    form method="post" action="/_board/move_column_up" class="board-menu-action" {
                        (fields)
                        button type="submit" aria-label=(t::move_column_up_title(locale)) { (t::move_column_up_title(locale)) }
                    }
                    form method="post" action="/_board/move_column_down" class="board-menu-action" {
                        (fields)
                        button type="submit" aria-label=(t::move_column_down_title(locale)) { (t::move_column_down_title(locale)) }
                    }
                }
                @if column.cards.is_empty() {
                    details class="board-menu-section board-menu-danger" {
                        summary { (t::remove_column_button(locale)) }
                        form method="post" action="/_board/remove_column" class="board-menu-form" {
                            (fields)
                            button type="submit" { (t::confirm_remove_column_button(locale)) }
                        }
                    }
                }
            }
        }
    }
}

/// `task-dialog.js` opens the dialog over this link; alone it leads to the
/// new-issue page, which files into the column too.
fn add_task(page: &BoardPage<'_>, column_index: usize, column: &BoardColumnDto) -> Html {
    let locale = page.locale;
    html! {
        a class="board-add-task" data-task-new="" data-column=(column_index) data-column-name=(column.name)
            data-task-heading=(gitquarry_i18n::web::repo::issues::new_task_in(locale, &column.name))
            href=(format!("/{}?view=new_issue&column={column_index}", url_encode(page.repo_name))) {
            "+ " (t::add_task_link(locale))
        }
    }
}

fn add_card(page: &BoardPage<'_>, column_index: usize) -> Html {
    let locale = page.locale;
    html! {
        details class="board-add" data-column=(column_index) {
            summary { (t::add_card_summary(locale)) }
            form method="post" action="/_board/add_card" class="board-menu-form" {
                (column_fields(page, column_index))
                div class="field" {
                    label for=(format!("column-{column_index}-card-kind")) { (t::card_kind_label(locale)) }
                    select id=(format!("column-{column_index}-card-kind")) name="kind" {
                        option value="note" { (t::card_kind_note(locale)) }
                        option value="issue" { (t::card_kind_issue(locale)) }
                        option value="merge_request" { (t::card_kind_merge_request(locale)) }
                    }
                }
                div class="field" {
                    label for=(format!("column-{column_index}-card-value")) { (t::card_value_label(locale)) }
                    input id=(format!("column-{column_index}-card-value")) name="value" placeholder=(t::card_value_placeholder(locale));
                }
                button type="submit" { (t::add_card_button(locale)) }
            }
        }
    }
}

/// Sits at the end of the row, where the column it creates will appear.
pub(super) fn new_column(page: &BoardPage<'_>) -> Html {
    let locale = page.locale;
    html! {
        details class="board-newcol" {
            summary { "+ " (t::add_column_button(locale)) }
            form method="post" action="/_board/add_column" class="board-menu-form" {
                (PreEscaped(&page.csrf_html))
                input type="hidden" name="repo" value=(page.repo_name);
                input name="name" placeholder=(t::new_column_placeholder(locale)) aria-label=(t::new_column_placeholder(locale));
                button type="submit" { (t::add_column_button(locale)) }
            }
        }
    }
}

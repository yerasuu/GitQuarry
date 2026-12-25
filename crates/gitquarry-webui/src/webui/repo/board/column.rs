//! One column: its heading, its cards and the forms that act on it.

use super::card::{BoardPage, Place, render_card};
use super::filter::BoardFilter;
use super::state_name;
use gitquarry_i18n::web::repo::board as t;
use gitquarry_wire::tracker::{BoardColumnDto, WorkflowState};
use maud::{Markup, PreEscaped, html};

pub(super) fn render_column(
    page: &BoardPage<'_>,
    column_index: usize,
    column: &BoardColumnDto,
    filter: &BoardFilter<'_>,
) -> Markup {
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
            data-column-index=(column_index) data-card-total=(count) data-wip-limit=[column.wip_limit] {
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
            div class="board-cards" {
                @for card in column.cards.iter().filter(|c| filter.shows(&c.card, &page.data)) {
                    (render_card(page, card, place))
                }
                p class="board-empty" {
                    @if page.can_drag { (t::drop_hint(locale)) } @else { (t::no_cards_hint(locale)) }
                }
            }
            @if can_manage {
                (column_actions(page, column_index, column, bound))
            }
        }
    }
}

fn column_actions(
    page: &BoardPage<'_>,
    column_index: usize,
    column: &BoardColumnDto,
    bound: Option<&WorkflowState>,
) -> Markup {
    let BoardPage {
        repo_name,
        config,
        states,
        locale,
        ..
    } = *page;
    let csrf_html = &page.csrf_html;
    let column_count = page.column_names.len();
    html! {
                    @if column_count > 1 {
                        form method="post" action="/_board/move_column_up" class="inline-form" {
                            (PreEscaped(csrf_html))
                            input type="hidden" name="repo" value=(repo_name);
                            input type="hidden" name="column" value=(column_index);
                            button type="submit" title=(t::move_column_up_title(locale)) aria-label=(t::move_column_up_title(locale)) { "←" }
                        }
                        form method="post" action="/_board/move_column_down" class="inline-form" {
                            (PreEscaped(csrf_html))
                            input type="hidden" name="repo" value=(repo_name);
                            input type="hidden" name="column" value=(column_index);
                            button type="submit" title=(t::move_column_down_title(locale)) aria-label=(t::move_column_down_title(locale)) { "→" }
                        }
                    }
                    @if column.cards.is_empty() {
                        form method="post" action="/_board/remove_column" class="inline-form" {
                            (PreEscaped(csrf_html))
                            input type="hidden" name="repo" value=(repo_name);
                            input type="hidden" name="column" value=(column_index);
                            button type="submit" { (t::remove_column_button(locale)) }
                        }
                    }
                    details {
                        summary { (t::rename_column_summary(locale)) }
                        form method="post" action="/_board/rename_column" {
                            (PreEscaped(csrf_html))
                            input type="hidden" name="repo" value=(repo_name);
                            input type="hidden" name="column" value=(column_index);
                            input name="name" size="30" value=(column.name) aria-label=(t::rename_column_label(locale));
                            button type="submit" { (t::rename_column_button(locale)) }
                        }
                    }
                    details {
                        summary { (t::column_settings_summary(locale)) }
                        form method="post" action="/_board/column_settings" {
                            (PreEscaped(csrf_html))
                            input type="hidden" name="repo" value=(repo_name);
                            input type="hidden" name="column" value=(column_index);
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
                            p { button type="submit" { (t::save_column_settings_button(locale)) } }
                        }
                    }
                    details {
                        summary { (t::add_card_summary(locale)) }
                        form method="post" action="/_board/add_card" {
                            (PreEscaped(csrf_html))
                            input type="hidden" name="repo" value=(repo_name);
                            input type="hidden" name="column" value=(column_index);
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
                                input id=(format!("column-{column_index}-card-value")) name="value" size="40" placeholder=(t::card_value_placeholder(locale));
                            }
                            p { button type="submit" { (t::add_card_button(locale)) } }
                        }
                    }
    }
}

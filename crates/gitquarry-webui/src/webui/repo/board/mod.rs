//! The `board` view: one kanban board per repo, columns of cards pointing
//! at an issue, an MR, or a freeform note. Everything works as plain forms:
//! up/down buttons swap a card with its neighbor, and a `<select>` form
//! POSTing to `/_board/move_to_column` changes its column. `style/board.js`
//! adds drag and drop on top, reading the `data-*` attributes rendered below
//! and POSTing to `/_board/move_card`.
//! The `/_board*` mutation handlers these forms POST to live in [`handlers`],
//! same top-level-route shape `webui::repo::issues`/`milestones` use.
//!
//! Every read here except the `CardRef::MergeRequest` case goes through
//! `ctx.tracker` (`webui::tracker_client`) — `gitquarry-tracker` is its own
//! binary now (`docs/tracker-binary-split-concept.md`). `MergeRequest` cards
//! still resolve via core's own in-process `domain::merge_request`, since
//! MRs stay a kernel concept, not a tracker one.

use crate::auth::web::login;
use crate::webui::repo::components::unreadable_notice;
use crate::webui::{AppError, csrf_field, repo_link, tracker_client, url_encode};
use axum::http::HeaderMap;
use filter::BoardFilter;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain;
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::board as t;
use gitquarry_wire::MrStatus;
use gitquarry_wire::tracker::{BoardCardDto, CardRefDto, IssueStatus, IssueSummary, WorkflowState};
use gitquarry_wire::without_contents;
use maud::{Markup, PreEscaped, html};
use std::collections::{BTreeSet, HashMap};

fn tracker_unavailable(locale: Locale) -> AppError {
    AppError::service_unavailable(anyhow::anyhow!(
        "{}",
        gitquarry_i18n::shared::tracker::tracker_not_configured(locale)
    ))
}

/// `Developer`+ on the repo, no author exemption — a board is repo
/// management like a label/milestone, not something an individual card's
/// creator "owns" (there's no meaningful author to track for a card at
/// all: `Note` cards are freeform, `Issue`/`MergeRequest` cards already have
/// their own author elsewhere).
async fn can_manage(ctx: &AppContext, headers: &HeaderMap, repo_name: &str) -> Result<bool, AppError> {
    let Some(user) = login::current_user(ctx, headers).await else {
        return Ok(false);
    };
    let perm = gitquarry_core::auth::access::effective_permission_for_user(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &user,
        repo_name,
    )
    .await?;
    Ok(perm >= Some(Permission::Developer))
}

/// The default pair's stored names are English, so a repo that never edited
/// its workflow shows the localized open/closed its issue pages show.
fn state_name(config: &RepoConfig, state: &WorkflowState, locale: Locale) -> String {
    if !config.workflow_states.is_empty() {
        return state.name.clone();
    }
    if state.terminal {
        gitquarry_i18n::web::repo::issues::closed_status(locale)
    } else {
        gitquarry_i18n::web::repo::issues::open_status(locale)
    }
}

async fn render_card_body(
    ctx: &AppContext,
    target: &ResolvedRepo,
    card: &CardRefDto,
    render: &CardRenderCtx<'_>,
) -> Markup {
    let CardRenderCtx {
        repo_name,
        config,
        states,
        issues,
        unreadable_issues,
        bound,
        locale,
        ..
    } = *render;
    match card {
        CardRefDto::Issue(number) => match issues.get(number) {
            Some(issue) => {
                // The board never rewrites itself to follow an issue moved
                // elsewhere (issue page, `closes #N`), so a card in a bound
                // column can disagree with its issue; say so rather than
                // pretend the column is the truth.
                let differs = bound.filter(|b| b.id != issue.state).map(|_| {
                    states
                        .iter()
                        .find(|s| s.id == issue.state)
                        .map_or_else(|| issue.state.clone(), |s| state_name(config, s, locale))
                });
                html! {
                    a href=(repo_link(repo_name, "issue", "").number(*number).to_string()) { "#" (number) " " (issue.title) }
                    @if issue.status == IssueStatus::Closed {
                        " " span class="badge" { (t::closed_badge(locale)) }
                    }
                    @if let Some(state) = differs {
                        " " span class="badge warn" { (t::state_differs_badge(locale, &state)) }
                    }
                }
            }
            // Issues are never deleted, so with some of them damaged this is
            // one of those rather than a reference to nothing.
            None if unreadable_issues > 0 => html! { em { (t::unreadable_issue_hint(locale, *number)) } },
            None => html! { em { (t::broken_reference_hint(locale)) } },
        },
        CardRefDto::MergeRequest(number) => match domain::merge_request::get(ctx, target, *number).await {
            Ok(Some(mr)) => html! {
                a href=(repo_link(repo_name, "merge", "").number(*number).to_string()) { "#" (number) " " (mr.title) }
                @if mr.status != MrStatus::Open {
                    " " span class="badge" {
                        (if mr.status == MrStatus::Merged { t::merged_badge(locale) } else { t::closed_badge(locale) })
                    }
                }
            },
            Ok(None) => html! { em { (t::broken_reference_hint(locale)) } },
            // One card's failure must not take the board down, and it says
            // nothing about whether the merge request exists.
            Err(e) => {
                tracing::error!(
                    target: "gitquarry_webui::repo::board",
                    repo = %target.uid,
                    merge_request = number,
                    error = %without_contents(&e),
                    "a board card's merge request can't be read"
                );
                html! { em { (t::unreadable_merge_request_hint(locale, *number)) } }
            }
        },
        CardRefDto::Note(text) => html! { (text) },
    }
}

/// Bundles [`render_card`]'s less-central params — same reasoning as
/// [`crate::webui::page_chrome::HeaderExtras`] (adding `locale` as an 8th
/// positional arg would trip clippy's `too_many_arguments`).
#[derive(Clone, Copy)]
struct CardRenderCtx<'a> {
    repo_name: &'a str,
    config: &'a RepoConfig,
    states: &'a [WorkflowState],
    /// Every issue a card on the board points at, read in one call before
    /// any card renders; a card whose issue is missing here is a broken
    /// reference or one of the `unreadable_issues`.
    issues: &'a HashMap<u64, IssueSummary>,
    unreadable_issues: usize,
    /// The column's bound state, `None` when unbound or bound to a state the
    /// workflow no longer has.
    bound: Option<&'a WorkflowState>,
    column_count: usize,
    column_index: usize,
    can_manage: bool,
    draggable: bool,
    csrf_html: &'a str,
    locale: Locale,
}

async fn render_card(
    ctx: &AppContext,
    target: &ResolvedRepo,
    card: &BoardCardDto,
    render: &CardRenderCtx<'_>,
) -> Markup {
    let CardRenderCtx {
        repo_name,
        column_count,
        column_index,
        can_manage,
        draggable,
        csrf_html,
        locale,
        ..
    } = *render;
    let body = render_card_body(ctx, target, &card.card, render).await;
    html! {
        div class="commit-meta" draggable=[draggable.then_some("true")] data-card-id=(card.id) {
            p { (body) }
            @if can_manage {
                form method="post" action="/_board/move_up" class="inline-form" {
                    (PreEscaped(csrf_html))
                    input type="hidden" name="repo" value=(repo_name);
                    input type="hidden" name="card_id" value=(card.id);
                    button type="submit" aria-label=(t::move_card_up_label(locale)) { "↑" }
                }
                form method="post" action="/_board/move_down" class="inline-form" {
                    (PreEscaped(csrf_html))
                    input type="hidden" name="repo" value=(repo_name);
                    input type="hidden" name="card_id" value=(card.id);
                    button type="submit" aria-label=(t::move_card_down_label(locale)) { "↓" }
                }
                @if column_count > 1 {
                    form method="post" action="/_board/move_to_column" class="inline-form" {
                        (PreEscaped(csrf_html))
                        input type="hidden" name="repo" value=(repo_name);
                        input type="hidden" name="card_id" value=(card.id);
                        select name="to_column" aria-label=(t::move_to_column_label(locale)) {
                            @for i in 0..column_count {
                                @if i != column_index {
                                    option value=(i) { (t::move_to_column_option(locale, i + 1)) }
                                }
                            }
                        }
                        button type="submit" { (t::move_button(locale)) }
                    }
                }
                form method="post" action="/_board/remove_card" class="inline-form" {
                    (PreEscaped(csrf_html))
                    input type="hidden" name="repo" value=(repo_name);
                    input type="hidden" name="card_id" value=(card.id);
                    button type="submit" { (t::remove_card_button(locale)) }
                }
            }
        }
    }
}

pub async fn render_board(
    ctx: &AppContext,
    target: &ResolvedRepo,
    repo_name: &str,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
    locale: Locale,
) -> Result<String, AppError> {
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let board = tracker_client::get_board(tracker, &target.uid).await?;
    let (config, _etag) = target.remote.get_repo_config().await?;
    let states = config.effective_workflow_states();
    let can_manage = can_manage(ctx, headers, repo_name).await?;
    let filter = BoardFilter::from_params(params);
    let can_drag = can_manage && !filter.is_active();
    let csrf_html = csrf_field(headers);
    let column_count = board.columns.len();
    let numbers: Vec<u64> = board
        .columns
        .iter()
        .flat_map(|column| &column.cards)
        .filter_map(|card| match card.card {
            CardRefDto::Issue(number) => Some(number),
            _ => None,
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let (issues, unreadable_issues): (HashMap<u64, IssueSummary>, usize) = if numbers.is_empty() {
        (HashMap::new(), 0)
    } else {
        let listed = tracker_client::issues_by_number(tracker, &target.uid, &numbers).await?;
        let by_number = listed.items.into_iter().map(|issue| (issue.number, issue)).collect();
        (by_number, listed.unreadable)
    };

    let label_names: Vec<&str> = config.labels.iter().map(|label| label.name.as_str()).collect();
    let listed = tracker_client::list_milestones(tracker, &target.uid).await?;
    let (milestones, unreadable_milestones) = (listed.items, listed.unreadable);

    let mut columns_markup = Vec::with_capacity(column_count);
    for (column_index, column) in board.columns.iter().enumerate() {
        let mut cards_markup = Vec::with_capacity(column.cards.len());
        let bound = column
            .bound_state
            .as_deref()
            .and_then(|id| states.iter().find(|s| s.id == id));
        let render_ctx = CardRenderCtx {
            repo_name,
            config: &config,
            states: &states,
            issues: &issues,
            unreadable_issues,
            bound,
            column_count,
            column_index,
            can_manage,
            draggable: can_drag,
            csrf_html: &csrf_html,
            locale,
        };
        for card in column.cards.iter().filter(|c| filter.shows(&c.card, &issues)) {
            cards_markup.push(render_card(ctx, target, card, &render_ctx).await);
        }
        let count = column.cards.len();
        let over = column.wip_limit.is_some_and(|limit| count > limit as usize);
        columns_markup.push(html! {
            div class=(if over { "board-column wip-over" } else { "board-column" })
                data-column-index=(column_index) data-card-total=(count) data-wip-limit=[column.wip_limit] {
                h3 class="subhead" {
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
                    p class="muted" {
                        @match bound {
                            Some(state) => (t::bound_state_hint(locale, &state_name(&config, state, locale))),
                            None => (t::bound_state_missing(locale, id)),
                        }
                    }
                }
                div class="board-cards" {
                    @for card in &cards_markup {
                        (card)
                    }
                }
                @if can_manage {
                    @if column_count > 1 {
                        form method="post" action="/_board/move_column_up" class="inline-form" {
                            (PreEscaped(&csrf_html))
                            input type="hidden" name="repo" value=(repo_name);
                            input type="hidden" name="column" value=(column_index);
                            button type="submit" title=(t::move_column_up_title(locale)) aria-label=(t::move_column_up_title(locale)) { "←" }
                        }
                        form method="post" action="/_board/move_column_down" class="inline-form" {
                            (PreEscaped(&csrf_html))
                            input type="hidden" name="repo" value=(repo_name);
                            input type="hidden" name="column" value=(column_index);
                            button type="submit" title=(t::move_column_down_title(locale)) aria-label=(t::move_column_down_title(locale)) { "→" }
                        }
                    }
                    @if column.cards.is_empty() {
                        form method="post" action="/_board/remove_column" class="inline-form" {
                            (PreEscaped(&csrf_html))
                            input type="hidden" name="repo" value=(repo_name);
                            input type="hidden" name="column" value=(column_index);
                            button type="submit" { (t::remove_column_button(locale)) }
                        }
                    }
                    details {
                        summary { (t::rename_column_summary(locale)) }
                        form method="post" action="/_board/rename_column" {
                            (PreEscaped(&csrf_html))
                            input type="hidden" name="repo" value=(repo_name);
                            input type="hidden" name="column" value=(column_index);
                            input name="name" size="30" value=(column.name) aria-label=(t::rename_column_label(locale));
                            button type="submit" { (t::rename_column_button(locale)) }
                        }
                    }
                    details {
                        summary { (t::column_settings_summary(locale)) }
                        form method="post" action="/_board/column_settings" {
                            (PreEscaped(&csrf_html))
                            input type="hidden" name="repo" value=(repo_name);
                            input type="hidden" name="column" value=(column_index);
                            div class="field" {
                                label for=(format!("column-{column_index}-bound-state")) { (t::bound_state_label(locale)) }
                                select id=(format!("column-{column_index}-bound-state")) name="bound_state" {
                                    option value="" { (t::bound_state_none(locale)) }
                                    @for state in states.iter() {
                                        option value=(state.id) selected[bound.is_some_and(|b| b.id == state.id)] {
                                            (state_name(&config, state, locale))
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
                            (PreEscaped(&csrf_html))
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
        });
    }

    Ok(html! {
        h2 class="tracker-title" { (t::board_heading(locale)) }
        (unreadable_notice(
            unreadable_issues,
            gitquarry_i18n::web::repo::issues::unreadable_issues_warning,
            locale,
        ))
        (unreadable_notice(
            unreadable_milestones,
            gitquarry_i18n::web::repo::milestones::unreadable_milestones_warning,
            locale,
        ))
        @if board.columns.is_empty() {
            div class="empty-state" { div class="empty-state-title" { (t::no_columns_hint(locale)) } }
        }
        (filter.bar(&format!("/{}", url_encode(repo_name)), &label_names, &milestones, locale))
        div class="board-columns" data-move-url=[can_drag.then_some("/_board/move_card")]
            data-repo=[can_drag.then_some(repo_name)] {
            @for column in &columns_markup {
                (column)
            }
        }
        @if can_drag {
            script src=(crate::webui::board_js_url()) defer {}
        }
        @if can_manage {
            h3 class="subhead" { (t::new_column_heading(locale)) }
            form method="post" action="/_board/add_column" {
                (PreEscaped(&csrf_html))
                input type="hidden" name="repo" value=(repo_name);
                input name="name" size="30" placeholder=(t::new_column_placeholder(locale)) aria-label=(t::new_column_placeholder(locale));
                button type="submit" { (t::add_column_button(locale)) }
            }
        }
    }
    .into_string())
}

mod filter;
mod handlers;

pub(crate) use handlers::{
    handler_add_card_post, handler_add_column_post, handler_column_settings_post, handler_move_card_down_post,
    handler_move_card_post, handler_move_card_to_column_post, handler_move_card_up_post, handler_move_column_down_post,
    handler_move_column_up_post, handler_remove_card_post, handler_remove_column_post, handler_rename_column_post,
};

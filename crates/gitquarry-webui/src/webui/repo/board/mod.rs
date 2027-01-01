//! The `board` view: one kanban board per repo, columns of cards pointing
//! at an issue, an MR, or a freeform note. Everything works as plain forms
//! inside `<details>` menus: up/down swap a card with its neighbor, and a
//! `<select>` form POSTing to `/_board/move_to_column` changes its column. `style/board.js`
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
use crate::webui::repo::issues::{PendingQuestions, TaskDialog};
use crate::webui::{AppError, csrf_field, tracker_client, url_encode};
use axum::http::HeaderMap;
use card::{BoardPage, CardData, MrCard};
use column::{new_column, render_column};
use filter::BoardFilter;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain;
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::board as t;
use gitquarry_wire::tracker::BoardStateDto;
use gitquarry_wire::tracker::{CardRefDto, IssueSummary, MilestoneStatus, WorkflowState};
use gitquarry_wire::without_contents;
use maud::html;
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

async fn read_merge_requests(ctx: &AppContext, target: &ResolvedRepo, board: &BoardStateDto) -> HashMap<u64, MrCard> {
    let mut found = HashMap::new();
    for card in board.columns.iter().flat_map(|column| &column.cards) {
        let CardRefDto::MergeRequest(number) = card.card else {
            continue;
        };
        let read = match domain::merge_request::get(ctx, target, number).await {
            Ok(Some(mr)) => MrCard::Found(Box::new(mr)),
            Ok(None) => MrCard::Missing,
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
                MrCard::Unreadable
            }
        };
        found.insert(number, read);
    }
    found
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
    let viewer = tracker_client::viewer(ctx, headers, target).await?;
    let board = tracker_client::get_board(tracker, &target.uid, &viewer).await?;
    let (config, _etag) = target.remote.get_repo_config().await?;
    let states = config.effective_workflow_states();
    let can_manage = !config.archived && can_manage(ctx, headers, repo_name).await?;
    let reader = login::current_user(ctx, headers).await;
    let me = reader.as_ref().map(|user| user.username.as_str());
    let filter = BoardFilter::from_params(params, me, locale)?;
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
        let listed = tracker_client::issues_by_number(tracker, &target.uid, &viewer, &numbers).await?;
        let by_number = listed.items.into_iter().map(|issue| (issue.number, issue)).collect();
        (by_number, listed.unreadable)
    };

    let pending = if numbers.is_empty() {
        PendingQuestions::default()
    } else {
        PendingQuestions::read(tracker, &target.uid, &viewer, reader.as_ref()).await?
    };

    let merge_requests = read_merge_requests(ctx, target, &board).await;
    let data = CardData {
        issues,
        unreadable_issues,
        merge_requests,
        pending,
    };
    let avatars = gitquarry_core::auth::access::avatar_content_types(
        &ctx.backend(),
        &ctx.cipher,
        board
            .columns
            .iter()
            .flat_map(|column| &column.cards)
            .flat_map(|card| data.facts(&card.card).assignees.unwrap_or_default().to_vec()),
    )
    .await?;

    let label_names: Vec<&str> = config.labels.iter().map(|label| label.name.as_str()).collect();
    let listed = tracker_client::list_milestones(tracker, &target.uid, &viewer).await?;
    let (milestones, unreadable_milestones) = (listed.items, listed.unreadable);

    let page = BoardPage {
        repo_name,
        config: &config,
        states: &states,
        data,
        avatars,
        column_names: board.columns.iter().map(|column| column.name.as_str()).collect(),
        can_manage,
        can_drag: can_manage && !filter.is_active(),
        csrf_html: csrf_field(headers),
        locale,
    };
    let can_drag = page.can_drag;
    let open_milestones: Vec<_> = milestones
        .iter()
        .filter(|m| m.status == MilestoneStatus::Open)
        .cloned()
        .collect();
    let dialog = can_manage.then_some(TaskDialog {
        repo_name,
        config: &config,
        milestones: &open_milestones,
        unreadable_milestones,
        csrf_html: &page.csrf_html,
    });
    let assignees: BTreeSet<&str> = board
        .columns
        .iter()
        .flat_map(|column| &column.cards)
        .flat_map(|card| page.data.facts(&card.card).assignees.unwrap_or_default())
        .map(String::as_str)
        .collect();

    Ok(html! {
        div class="board-head" {
            h2 class="tracker-title" { (t::board_heading(locale)) }
            @if can_manage {
                (new_column(&page))
            }
        }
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
        (page.data.pending.notice(locale))
        @if board.columns.is_empty() {
            div class="empty-state" { div class="empty-state-title" { (t::no_columns_hint(locale)) } }
        }
        (filter.bar(&format!("/{}", url_encode(repo_name)), &label_names, &milestones, &assignees, locale))
        div class="board-columns full-bleed" data-task-refresh="" data-move-url=[can_drag.then_some("/_board/move_card")]
            data-repo=[can_drag.then_some(repo_name)] {
            @for (index, column) in board.columns.iter().enumerate() {
                (render_column(&page, index, column, &filter))
            }
        }
        @if let Some(dialog) = &dialog {
            (dialog.render(true, locale))
        }
        @if can_drag {
            script src=(crate::webui::board_js_url()) defer {}
        }
    }
    .into_string())
}

mod card;
mod column;
mod filter;
mod handlers;
mod place;

pub(in crate::webui::repo) use place::{place_card, require_column};

pub(crate) use handlers::{
    handler_add_card_post, handler_add_column_post, handler_column_settings_post, handler_move_card_down_post,
    handler_move_card_post, handler_move_card_to_column_post, handler_move_card_up_post, handler_move_column_down_post,
    handler_move_column_up_post, handler_remove_card_post, handler_remove_column_post, handler_rename_column_post,
};

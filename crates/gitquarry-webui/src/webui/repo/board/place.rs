//! Putting a card in a column, for the add-card form and for a task filed
//! straight into one.

use super::tracker_unavailable;
use crate::webui::{AppError, tracker_client};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::entities::{Permission, User};
use gitquarry_i18n::Locale;
use gitquarry_wire::tracker::CardRefDto;

/// Same bar `milestones::handlers::require_developer_permission` gates
/// with — a board is repo management, not owned by whoever created a card
/// (see `super::can_manage`'s own doc comment).
pub(super) async fn require_developer_permission(
    ctx: &AppContext,
    me: &User,
    repo_name: &str,
    locale: Locale,
) -> Result<(), AppError> {
    let perm =
        gitquarry_core::auth::access::effective_permission_for_user(ctx.backend().as_ref(), &ctx.cipher, me, repo_name)
            .await?;
    if perm < Some(Permission::Developer) {
        return Err(AppError::forbidden(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::repo::write_permission_required(locale)
        )));
    }
    Ok(())
}

pub(super) fn check_ok(ok: bool, locale: Locale) -> Result<(), AppError> {
    if !ok {
        return Err(AppError::bad_request(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::cas_conflict(locale)
        )));
    }
    Ok(())
}

/// The name of column `index`, for a task about to be filed into it. Called
/// before anything is created, so that whoever may not place cards, or holds a
/// page older than the board, creates nothing.
///
/// # Errors
///
/// 403 below `Developer`, 404 for a column the board lacks, 400 when `expected`
/// is given and the column at `index` is now called something else.
pub(in crate::webui::repo) async fn require_column(
    ctx: &AppContext,
    target: &ResolvedRepo,
    repo_name: &str,
    me: &User,
    index: usize,
    expected: Option<&str>,
    locale: Locale,
) -> Result<String, AppError> {
    require_developer_permission(ctx, me, repo_name, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let viewer = tracker_client::viewer_for(ctx, me, target).await?;
    let mut board = tracker_client::get_board(tracker, &target.uid, &viewer)
        .await
        .map_err(tracker_client::app_error)?;
    if index >= board.columns.len() {
        return Err(AppError::not_found(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::web::repo::board::column_changed(locale)
        )));
    }
    let name = board.columns.swap_remove(index).name;
    if expected.is_some_and(|expected| expected != name) {
        return Err(AppError::bad_request(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::web::repo::board::column_changed(locale)
        )));
    }
    Ok(name)
}

/// Adds `card` to column `column`, which moves an issue to the column's state,
/// and records both. The caller has checked that `me` may edit the board.
///
/// # Errors
///
/// What tracker refuses the card for, or a lost write race.
pub(in crate::webui::repo) async fn place_card(
    ctx: &AppContext,
    target: &ResolvedRepo,
    repo_name: &str,
    me: &User,
    column: usize,
    card: CardRefDto,
    locale: Locale,
) -> Result<(), AppError> {
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let actor = me.username.as_str();
    let viewer = tracker_client::viewer_for(ctx, me, target).await?;
    let added = tracker_client::add_board_card(tracker, &target.uid, &viewer, column, actor, card)
        .await
        .map_err(tracker_client::app_error)?;
    if let Some(transitioned) = added.transitioned {
        gitquarry_core::storage::audit::record(
            ctx.backend().as_ref(),
            &ctx.cipher,
            actor,
            "issue.transition",
            &format!("{repo_name}#{}", transitioned.number),
            Some(transitioned.state),
        )
        .await;
    }
    check_ok(added.ok, locale)?;

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        actor,
        "board.add_card",
        repo_name,
        None,
    )
    .await;
    Ok(())
}

//! The `/_board*` mutation handlers [`super`]'s view POSTs to. Top-level
//! routes, not nested under the repo's own `/{*repo}` path — same shape as
//! `/_issues`/`/_milestones` (`milestones::handlers`'s own doc comment
//! explains why).

use crate::auth::web::login;
use crate::webui::repo::require_writable_repo;
use crate::webui::{
    AppError, State_, effective_locale, repo_link, require_csrf, require_login, tracker_client, url_encode,
};
use axum::extract::{Form, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::entities::{Permission, User};
use gitquarry_core::validate;
use gitquarry_i18n::Locale;
use gitquarry_wire::tracker::{CardRefDto, ReorderDirection};
use std::sync::Arc;

fn tracker_unavailable(locale: Locale) -> AppError {
    AppError::service_unavailable(anyhow::anyhow!(
        "{}",
        gitquarry_i18n::shared::tracker::tracker_not_configured(locale)
    ))
}

/// Resolves `repo` and checks the caller can see it, the same gate
/// `issues::handlers::resolve_target` applies: these top-level routes never
/// pass through `handler_repo`'s own [`can_view_repo`](crate::webui::repo::can_view_repo). A rejection is 404,
/// not 403, so a refused write doesn't confirm that a private repo exists.
async fn resolve_target(
    ctx: &AppContext,
    headers: &HeaderMap,
    repo: &str,
    locale: Locale,
) -> Result<(gitquarry_core::app::ResolvedRepo, String), AppError> {
    let name = validate::sanitize_path(repo).map_err(AppError::bad_request)?;
    let not_found = || {
        AppError::not_found(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::repo::repo_not_found(locale, &name)
        ))
    };
    let Some(resolved) = ctx.resolve_repo(&name).await? else {
        return Err(not_found());
    };
    let (config, _etag) = resolved.remote.get_repo_config().await?;
    require_writable_repo(ctx, headers, &name, &config, locale).await?;
    Ok((resolved, name))
}

/// Same bar `milestones::handlers::require_developer_permission` gates
/// with — a board is repo management, not owned by whoever created a card
/// (see `super::can_manage`'s own doc comment).
async fn require_developer_permission(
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

fn check_ok(ok: bool, locale: Locale) -> Result<(), AppError> {
    if !ok {
        return Err(AppError::bad_request(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::cas_conflict(locale)
        )));
    }
    Ok(())
}

#[derive(serde::Deserialize)]
pub(crate) struct AddColumnForm {
    repo: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    csrf: String,
}

pub(crate) async fn handler_add_column_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<AddColumnForm>,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (resolved, name) = resolve_target(&ctx, &headers, &form.repo, locale).await?;
    require_developer_permission(&ctx, &me, &name, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };

    let ok = tracker_client::add_board_column(tracker, &resolved.uid, &form.name)
        .await
        .map_err(tracker_client::app_error)?;
    check_ok(ok, locale)?;

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &me.username,
        "board.add_column",
        &name,
        None,
    )
    .await;
    Ok(Redirect::to(&repo_link(&name, "board", "").to_string()).into_response())
}

#[derive(serde::Deserialize)]
pub(crate) struct RenameColumnForm {
    repo: String,
    column: usize,
    #[serde(default)]
    name: String,
    #[serde(default)]
    csrf: String,
}

pub(crate) async fn handler_rename_column_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<RenameColumnForm>,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (resolved, name) = resolve_target(&ctx, &headers, &form.repo, locale).await?;
    require_developer_permission(&ctx, &me, &name, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };

    let ok = tracker_client::rename_board_column(tracker, &resolved.uid, form.column, &form.name)
        .await
        .map_err(tracker_client::app_error)?;
    check_ok(ok, locale)?;

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &me.username,
        "board.rename_column",
        &name,
        Some(form.name.trim().to_string()),
    )
    .await;
    Ok(Redirect::to(&repo_link(&name, "board", "").to_string()).into_response())
}

#[derive(serde::Deserialize)]
pub(crate) struct ColumnSettingsForm {
    repo: String,
    column: usize,
    /// A workflow state id, or empty to unbind; tracker refuses an id the
    /// repo's workflow doesn't have.
    #[serde(default)]
    bound_state: String,
    /// Empty for no limit; tracker checks the range.
    #[serde(default)]
    wip_limit: String,
    #[serde(default)]
    csrf: String,
}

pub(crate) async fn handler_column_settings_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<ColumnSettingsForm>,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (resolved, name) = resolve_target(&ctx, &headers, &form.repo, locale).await?;
    require_developer_permission(&ctx, &me, &name, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };

    let bound_state = Some(form.bound_state.trim()).filter(|s| !s.is_empty());
    let wip_limit = match form.wip_limit.trim() {
        "" => None,
        raw => Some(raw.parse::<u32>().map_err(|_| {
            AppError::bad_request(anyhow::anyhow!(
                "{}",
                gitquarry_i18n::web::repo::board::wip_limit_invalid(locale)
            ))
        })?),
    };
    let ok = tracker_client::set_board_column_settings(tracker, &resolved.uid, form.column, bound_state, wip_limit)
        .await
        .map_err(tracker_client::app_error)?;
    check_ok(ok, locale)?;

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &me.username,
        "board.column_settings",
        &name,
        bound_state.map(str::to_string),
    )
    .await;
    Ok(Redirect::to(&repo_link(&name, "board", "").to_string()).into_response())
}

#[derive(serde::Deserialize)]
pub(crate) struct ColumnActionForm {
    repo: String,
    column: usize,
    #[serde(default)]
    csrf: String,
}

async fn reorder_column(
    ctx: Arc<AppContext>,
    headers: HeaderMap,
    form: ColumnActionForm,
    direction: ReorderDirection,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (resolved, name) = resolve_target(&ctx, &headers, &form.repo, locale).await?;
    require_developer_permission(&ctx, &me, &name, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };

    let ok = tracker_client::reorder_board_column(tracker, &resolved.uid, form.column, direction)
        .await
        .map_err(tracker_client::app_error)?;
    check_ok(ok, locale)?;

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &me.username,
        "board.move_column",
        &name,
        Some(format!("column {} {direction:?}", form.column)),
    )
    .await;
    Ok(Redirect::to(&repo_link(&name, "board", "").to_string()).into_response())
}

pub(crate) async fn handler_move_column_up_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<ColumnActionForm>,
) -> Result<Response, AppError> {
    reorder_column(ctx, headers, form, ReorderDirection::Up).await
}

pub(crate) async fn handler_move_column_down_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<ColumnActionForm>,
) -> Result<Response, AppError> {
    reorder_column(ctx, headers, form, ReorderDirection::Down).await
}

pub(crate) async fn handler_remove_column_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<ColumnActionForm>,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (resolved, name) = resolve_target(&ctx, &headers, &form.repo, locale).await?;
    require_developer_permission(&ctx, &me, &name, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };

    let ok = tracker_client::remove_board_column(tracker, &resolved.uid, form.column)
        .await
        .map_err(tracker_client::app_error)?;
    check_ok(ok, locale)?;

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &me.username,
        "board.remove_column",
        &name,
        None,
    )
    .await;
    Ok(Redirect::to(&repo_link(&name, "board", "").to_string()).into_response())
}

#[derive(serde::Deserialize)]
pub(crate) struct AddCardForm {
    repo: String,
    column: usize,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    value: String,
    #[serde(default)]
    csrf: String,
}

pub(crate) async fn handler_add_card_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<AddCardForm>,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (resolved, name) = resolve_target(&ctx, &headers, &form.repo, locale).await?;
    require_developer_permission(&ctx, &me, &name, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };

    let card = match form.kind.as_str() {
        "issue" => {
            let number = form.value.trim().parse::<u64>().map_err(|_| {
                AppError::bad_request(anyhow::anyhow!(
                    "{}",
                    gitquarry_i18n::shared::tracker::board_card_target_not_found(locale)
                ))
            })?;
            CardRefDto::Issue(number)
        }
        "merge_request" => {
            let number = form.value.trim().parse::<u64>().map_err(|_| {
                AppError::bad_request(anyhow::anyhow!(
                    "{}",
                    gitquarry_i18n::shared::tracker::board_card_target_not_found(locale)
                ))
            })?;
            CardRefDto::MergeRequest(number)
        }
        _ => CardRefDto::Note(form.value.clone()),
    };

    let added = tracker_client::add_board_card(tracker, &resolved.uid, form.column, &me.username, card)
        .await
        .map_err(tracker_client::app_error)?;
    if let Some(transitioned) = added.transitioned {
        gitquarry_core::storage::audit::record(
            ctx.backend().as_ref(),
            &ctx.cipher,
            &me.username,
            "issue.transition",
            &format!("{name}#{}", transitioned.number),
            Some(transitioned.state),
        )
        .await;
    }
    check_ok(added.ok, locale)?;

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &me.username,
        "board.add_card",
        &name,
        None,
    )
    .await;
    Ok(Redirect::to(&repo_link(&name, "board", "").to_string()).into_response())
}

#[derive(serde::Deserialize)]
pub(crate) struct CardActionForm {
    repo: String,
    card_id: u64,
    #[serde(default)]
    csrf: String,
}

pub(crate) async fn handler_remove_card_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<CardActionForm>,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (resolved, name) = resolve_target(&ctx, &headers, &form.repo, locale).await?;
    require_developer_permission(&ctx, &me, &name, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };

    let ok = tracker_client::remove_board_card(tracker, &resolved.uid, form.card_id)
        .await
        .map_err(tracker_client::app_error)?;
    check_ok(ok, locale)?;

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &me.username,
        "board.remove_card",
        &name,
        None,
    )
    .await;
    Ok(Redirect::to(&repo_link(&name, "board", "").to_string()).into_response())
}

pub(crate) async fn handler_move_card_up_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<CardActionForm>,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (resolved, name) = resolve_target(&ctx, &headers, &form.repo, locale).await?;
    require_developer_permission(&ctx, &me, &name, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };

    let ok = tracker_client::reorder_board_card(tracker, &resolved.uid, form.card_id, ReorderDirection::Up)
        .await
        .map_err(tracker_client::app_error)?;
    check_ok(ok, locale)?;
    Ok(Redirect::to(&repo_link(&name, "board", "").to_string()).into_response())
}

pub(crate) async fn handler_move_card_down_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<CardActionForm>,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (resolved, name) = resolve_target(&ctx, &headers, &form.repo, locale).await?;
    require_developer_permission(&ctx, &me, &name, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };

    let ok = tracker_client::reorder_board_card(tracker, &resolved.uid, form.card_id, ReorderDirection::Down)
        .await
        .map_err(tracker_client::app_error)?;
    check_ok(ok, locale)?;
    Ok(Redirect::to(&repo_link(&name, "board", "").to_string()).into_response())
}

#[derive(serde::Deserialize)]
pub(crate) struct MoveToColumnForm {
    repo: String,
    card_id: u64,
    to_column: usize,
    /// Exact place in the destination column; empty or absent appends.
    #[serde(default)]
    position: String,
    #[serde(default)]
    csrf: String,
}

/// The select-and-button form: moves the card to the end of a column and
/// redirects back to the board.
pub(crate) async fn handler_move_card_to_column_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<MoveToColumnForm>,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    let name = move_card(&ctx, &headers, &me, &form).await?;
    Ok(Redirect::to(&repo_link(&name, "board", "").to_string()).into_response())
}

/// What `style/board.js` POSTs on a drop: same move as the form above plus an
/// exact position, answered with `204` instead of a redirect because the
/// script already updated the page. A session that expired answers `401`
/// here rather than a login redirect the script could not show.
pub(crate) async fn handler_move_card_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<MoveToColumnForm>,
) -> Result<Response, AppError> {
    let Some(me) = login::current_user(&ctx, &headers).await else {
        return Ok(StatusCode::UNAUTHORIZED.into_response());
    };
    move_card(&ctx, &headers, &me, &form).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn move_card(
    ctx: &AppContext,
    headers: &HeaderMap,
    me: &User,
    form: &MoveToColumnForm,
) -> Result<String, AppError> {
    require_csrf(headers, &form.csrf)?;
    let locale = effective_locale(ctx, headers).await;
    let (resolved, name) = resolve_target(ctx, headers, &form.repo, locale).await?;
    require_developer_permission(ctx, me, &name, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let position = match form.position.trim() {
        "" => None,
        p => Some(p.parse::<usize>().map_err(|e| AppError::bad_request(e.into()))?),
    };

    let moved = tracker_client::move_board_card(
        tracker,
        &resolved.uid,
        form.card_id,
        &me.username,
        form.to_column,
        position,
    )
    .await
    .map_err(tracker_client::app_error)?;
    if let Some(transitioned) = moved.transitioned {
        gitquarry_core::storage::audit::record(
            ctx.backend().as_ref(),
            &ctx.cipher,
            &me.username,
            "issue.transition",
            &format!("{name}#{}", transitioned.number),
            Some(transitioned.state),
        )
        .await;
    }
    check_ok(moved.ok, locale)?;

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &me.username,
        "board.move_card",
        &name,
        None,
    )
    .await;
    Ok(name)
}

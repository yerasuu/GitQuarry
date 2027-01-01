//! `/_api/v1/repos/{uid}/board/columns[/{column}]` (kb #1370): the columns of the
//! repo's board, as the web UI's board page manages them. Their cards are
//! [`super::board`]'s, under another permission.
//!
//! A column has no id: `{column}` is its position. The tracker is sent the columns
//! a change was decided on with the ones it makes of them, and refuses it if the
//! board has others by then, so a write never lands on another column than the one
//! that was checked. `If-Match` holds it to the one the client saw.

use super::board::{ColumnIndex, no_such_column};
use super::issues::{NoFields, edit_conflict, present};
use super::settings::Gate;
use super::{token_viewer, tracker_error, unavailable};
use crate::api::auth::ApiPrincipal;
use crate::api::error::{ApiError, ErrorCode};
use crate::api::repos::{self, RepoUid};
use crate::api::resource::{IfMatch, Operation, Resource};
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::{AppContext, TrackerLink};
use crate::tracker_client;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use gitquarry_wire::tracker::{BoardColumnFields, PlacedBoardColumn, Viewer};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::sync::Arc;

// The tracker's own bounds, which it holds a write to as well: a dry run never
// gets that far.
const MAX_COLUMNS: usize = 16;
const MAX_NAME_LEN: usize = 64;
const MAX_WIP_LIMIT: u32 = 999;

const SEGMENT: &str = "/board/columns";

#[derive(Serialize)]
struct ColumnBody {
    /// Its position, which the card endpoints take as `column` too.
    index: usize,
    name: String,
    /// May name a state the repo has since deleted.
    bound_state: Option<String>,
    wip_limit: Option<u32>,
}

#[derive(Serialize)]
struct ColumnsBody {
    columns: Vec<ColumnBody>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    name: String,
    bound_state: Option<String>,
    wip_limit: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    name: Option<String>,
    /// `null` unbinds the column.
    #[serde(default, deserialize_with = "present")]
    bound_state: Option<Option<String>>,
    /// `null` takes the limit off.
    #[serde(default, deserialize_with = "present")]
    wip_limit: Option<Option<u32>>,
    /// Where it goes, once out of its place; past the end is the last one.
    position: Option<usize>,
}

/// A column as the tracker has it.
struct Stored {
    fields: BoardColumnFields,
    has_cards: bool,
}

/// The columns a write makes of the stored ones, and its audit entries.
struct Change {
    columns: Vec<PlacedBoardColumn>,
    entries: Vec<(&'static str, Option<String>)>,
}

impl Gate {
    fn link(&self) -> Result<&TrackerLink, ApiError> {
        self.ctx.tracker.as_ref().ok_or_else(unavailable)
    }

    async fn viewer(&self) -> Result<Viewer, ApiError> {
        token_viewer(&self.ctx, &self.principal, &self.target.resolved.uid, Operation::Write).await
    }

    async fn stored_columns(&self) -> Result<Vec<Stored>, ApiError> {
        let board = tracker_client::get_board(self.link()?, &self.target.resolved.uid, &self.viewer().await?)
            .await
            .map_err(|e| tracker_error(&e))?;
        Ok(board
            .columns
            .into_iter()
            .map(|column| Stored {
                has_cards: !column.cards.is_empty(),
                fields: BoardColumnFields {
                    name: column.name,
                    bound_state: column.bound_state,
                    wip_limit: column.wip_limit,
                },
            })
            .collect())
    }

    fn columns<'a>(
        &self,
        headers: &HeaderMap,
        columns: impl Iterator<Item = &'a BoardColumnFields>,
    ) -> Resource<ColumnsBody> {
        let columns = columns
            .cloned()
            .enumerate()
            .map(|(index, column)| ColumnBody {
                index,
                name: column.name,
                bound_state: column.bound_state,
                wip_limit: column.wip_limit,
            })
            .collect();
        self.resource(headers, SEGMENT, ColumnsBody { columns })
    }

    fn check_bound_state(&self, id: &str) -> Result<(), ApiError> {
        let states = self.target.config.effective_workflow_states();
        if states.iter().any(|state| state.id == id) {
            return Ok(());
        }
        Err(refused("`bound_state`: no such state in this repo's workflow")
            .with_hint("`GET /_api/v1/repos/{uid}/tracker/settings` lists the states"))
    }

    fn added(&self, stored: &[Stored], input: CreateInput) -> Result<Change, ApiError> {
        if stored.len() >= MAX_COLUMNS {
            return Err(refused(format!("a board has at most {MAX_COLUMNS} columns")));
        }
        let name = checked_name(&input.name)?;
        if let Some(id) = &input.bound_state {
            self.check_bound_state(id)?;
        }
        check_wip_limit(input.wip_limit)?;
        let mut columns = kept(stored);
        columns.push(PlacedBoardColumn {
            from: None,
            fields: BoardColumnFields {
                name: name.clone(),
                bound_state: input.bound_state,
                wip_limit: input.wip_limit,
            },
        });
        Ok(Change {
            columns,
            entries: vec![("board.add_column", Some(name))],
        })
    }

    fn edited(&self, stored: &[Stored], at: usize, input: UpdateInput) -> Result<Change, ApiError> {
        let mut columns = kept(stored);
        if at >= columns.len() {
            return Err(no_such_column());
        }
        let mut column = columns.remove(at);
        let was = column.fields.clone();
        let mut entries = Vec::new();
        if let Some(name) = input.name.filter(|name| *name != was.name) {
            column.fields.name = checked_name(&name)?;
            if column.fields.name != was.name {
                entries.push(("board.rename_column", Some(column.fields.name.clone())));
            }
        }
        if let Some(bound_state) = input.bound_state.filter(|state| *state != was.bound_state) {
            if let Some(id) = &bound_state {
                self.check_bound_state(id)?;
            }
            column.fields.bound_state = bound_state;
        }
        if let Some(wip_limit) = input.wip_limit.filter(|limit| *limit != was.wip_limit) {
            check_wip_limit(wip_limit)?;
            column.fields.wip_limit = wip_limit;
        }
        if (&column.fields.bound_state, column.fields.wip_limit) != (&was.bound_state, was.wip_limit) {
            entries.push(("board.column_settings", column.fields.bound_state.clone()));
        }
        let position = input.position.map_or(at, |position| position.min(columns.len()));
        if position != at {
            entries.push(("board.move_column", Some(format!("column {at} to {position}"))));
        }
        columns.insert(position, column);
        Ok(Change { columns, entries })
    }

    /// Runs a write that `plan` makes of the columns stored now and answers the
    /// board's columns after it, with `status`.
    async fn change(
        &self,
        headers: &HeaderMap,
        mode: Mode,
        if_match: &IfMatch,
        status: StatusCode,
        plan: impl FnOnce(&[Stored]) -> Result<Change, ApiError>,
    ) -> Result<Response, ApiError> {
        self.target.require_unarchived()?;
        let stored = self.stored_columns().await?;
        if if_match.is_given() {
            let current = self.columns(headers, stored.iter().map(|column| &column.fields));
            if_match.check(&current.etag()?)?;
        }
        let Change { columns, entries } = plan(&stored)?;
        let after = self.columns(headers, columns.iter().map(|column| &column.fields));
        if mode == Mode::DryRun {
            return Ok(Json(after).into_response());
        }
        if !entries.is_empty() {
            if self.still_open().await?.1.archived {
                return Err(repos::archived());
            }
            let expected = stored.into_iter().map(|column| column.fields).collect();
            let uid = &self.target.resolved.uid;
            let landed =
                tracker_client::replace_board_columns(self.link()?, uid, &self.viewer().await?, expected, columns)
                    .await
                    .map_err(|e| tracker_error(&e))?;
            if !landed {
                return Err(edit_conflict());
            }
            for (action, detail) in entries {
                self.record(action, detail).await;
            }
        }
        after.tagged(status)
    }
}

/// The columns as they are, for a change to be made to.
fn kept(stored: &[Stored]) -> Vec<PlacedBoardColumn> {
    stored
        .iter()
        .enumerate()
        .map(|(at, column)| PlacedBoardColumn {
            from: Some(at),
            fields: column.fields.clone(),
        })
        .collect()
}

fn removed(stored: &[Stored], at: usize) -> Result<Change, ApiError> {
    let column = stored.get(at).ok_or_else(no_such_column)?;
    if column.has_cards {
        return Err(refused("the column has cards").with_hint("move them to another column or take them off first"));
    }
    let mut columns = kept(stored);
    columns.remove(at);
    Ok(Change {
        columns,
        entries: vec![("board.remove_column", Some(column.fields.name.clone()))],
    })
}

fn refused(message: impl Into<Cow<'static, str>>) -> ApiError {
    ApiError::new(ErrorCode::InvalidParameter, message)
}

fn checked_name(raw: &str) -> Result<String, ApiError> {
    let name = raw.trim();
    if name.is_empty() || name.len() > MAX_NAME_LEN || name.contains(char::is_control) {
        return Err(refused(format!(
            "`name` must be 1 to {MAX_NAME_LEN} bytes on one line, with no control character"
        )));
    }
    Ok(name.to_string())
}

fn check_wip_limit(limit: Option<u32>) -> Result<(), ApiError> {
    if limit.is_some_and(|limit| !(1..=MAX_WIP_LIMIT).contains(&limit)) {
        return Err(refused(format!(
            "`wip_limit` must be 1 to {MAX_WIP_LIMIT}, or `null` for none"
        )));
    }
    Ok(())
}

/// `GET /_api/v1/repos/{uid}/board/columns`, with the `ETag` a write to one takes
/// back. A board never changed has the tracker's four starting ones.
pub(in crate::api) async fn list_columns(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let gate = Gate::open(ctx, principal, uid, Operation::Write).await?;
    let stored = gate.stored_columns().await?;
    gate.columns(&headers, stored.iter().map(|column| &column.fields))
        .tagged(StatusCode::OK)
}

/// `POST /_api/v1/repos/{uid}/board/columns`: puts a column after the last one.
/// Never on an archived repo, nor do the other writes.
pub(in crate::api) async fn add_column(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    if_match: IfMatch,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(ctx, principal, uid, Operation::Write).await?;
    let shutdown = gate.ctx.shutdown.clone();
    // To its end even if the client leaves: cut after the write, it would skip
    // the audit entries.
    shutdown
        .run_to_end(async move {
            let (gate, headers, if_match) = (&gate, &headers, &if_match);
            write
                .run(&gate.ctx, &gate.principal, |mode, body| async move {
                    let input = parse::<CreateInput>(&body)?;
                    let plan = |stored: &[Stored]| gate.added(stored, input);
                    let mut response = gate.change(headers, mode, if_match, StatusCode::CREATED, plan).await?;
                    if mode == Mode::Apply {
                        let uid = &gate.target.resolved.uid;
                        let location = format!("{}/repos/{uid}{SEGMENT}", crate::api::PREFIX);
                        let location = HeaderValue::from_str(&location).map_err(|e| ApiError::internal(&e.into()))?;
                        response.headers_mut().insert(header::LOCATION, location);
                    }
                    Ok(response)
                })
                .await
        })
        .await
        .map_err(|e| ApiError::internal(&e))
}

/// `PATCH /_api/v1/repos/{uid}/board/columns/{column}`: renames it, binds it to a
/// state, sets its limit and moves it, with its cards, in one write.
pub(in crate::api) async fn edit_column(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    column: ColumnIndex,
    if_match: IfMatch,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(ctx, principal, uid, Operation::Write).await?;
    let at = column.get()?;
    let shutdown = gate.ctx.shutdown.clone();
    // As in `add_column`.
    shutdown
        .run_to_end(async move {
            let (gate, headers, if_match) = (&gate, &headers, &if_match);
            write
                .run(&gate.ctx, &gate.principal, |mode, body| async move {
                    let input = parse::<UpdateInput>(&body)?;
                    let plan = |stored: &[Stored]| gate.edited(stored, at, input);
                    gate.change(headers, mode, if_match, StatusCode::OK, plan).await
                })
                .await
        })
        .await
        .map_err(|e| ApiError::internal(&e))
}

/// `DELETE /_api/v1/repos/{uid}/board/columns/{column}`, only without cards.
/// Answers the columns left.
pub(in crate::api) async fn remove_column(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    column: ColumnIndex,
    if_match: IfMatch,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(ctx, principal, uid, Operation::Write).await?;
    let at = column.get()?;
    let shutdown = gate.ctx.shutdown.clone();
    // As in `add_column`.
    shutdown
        .run_to_end(async move {
            let (gate, headers, if_match) = (&gate, &headers, &if_match);
            write
                .run(&gate.ctx, &gate.principal, |mode, body| async move {
                    parse::<NoFields>(&body)?;
                    let plan = |stored: &[Stored]| removed(stored, at);
                    gate.change(headers, mode, if_match, StatusCode::OK, plan).await
                })
                .await
        })
        .await
        .map_err(|e| ApiError::internal(&e))
}

//! `/_api/v1/repos/{uid}/board[/cards[/{card_id}[/move]]]` (tracker plan
//! #531, G3): the repo's board and its cards through `gitquarry-tracker`.
//!
//! Every write answers the board as it is after it, since the tracker
//! mints a card's id and doesn't say it. The board has no version of its
//! own to take as `If-Match`: the tracker writes it whole and refuses a
//! write that lost a race, which is `edit_conflict`. Columns are addressed
//! by their position and managed in [`super::columns`].

use super::issues::{NoFields, answer, edit_conflict, invalid, segment};
use super::{Gate, tracker_error};
use crate::api::auth::ApiPrincipal;
use crate::api::error::{ApiError, ErrorCode};
use crate::api::repos::RepoUid;
use crate::api::resource::{Id, Operation, Resource, Stamps};
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::AppContext;
use crate::tracker_client;
use crate::validate;
use axum::Json;
use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use gitquarry_wire::tracker::{BoardCardDto, BoardColumnDto, BoardStateDto, CardRefDto, MoveBoardCardResponse};
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::sync::Arc;

/// The tracker's own cap on a note.
const MAX_NOTE_LEN: usize = 2 * 1024;

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Card {
    Issue {
        number: u64,
    },
    MergeRequest {
        /// `None` for a token that can't read the repo's merge requests.
        #[serde(skip_serializing_if = "Option::is_none")]
        number: Option<u64>,
    },
    Note {
        text: String,
    },
}

impl From<CardRefDto> for Card {
    fn from(card: CardRefDto) -> Self {
        match card {
            CardRefDto::Issue(number) => Card::Issue { number },
            CardRefDto::MergeRequest(number) => Card::MergeRequest { number: Some(number) },
            CardRefDto::Note(text) => Card::Note { text },
        }
    }
}

/// `id` is `null` only on a card a dry run adds.
#[derive(Debug, Serialize)]
struct CardBody {
    id: Option<u64>,
    #[serde(flatten)]
    card: Card,
}

#[derive(Debug, Serialize)]
struct ColumnBody {
    /// Its position, which the card endpoints take as `column`.
    index: usize,
    name: String,
    /// The workflow state an issue takes on entering the column; may name
    /// one the repo has since deleted, which leaves the column unbound.
    bound_state: Option<String>,
    wip_limit: Option<u32>,
    cards: Vec<CardBody>,
}

/// The board's own fields, after the [`Resource`] envelope.
#[derive(Debug, Serialize)]
pub(in crate::api) struct BoardBody {
    columns: Vec<ColumnBody>,
}

impl BoardBody {
    /// Takes the numbers out of the merge request cards. The cards stay,
    /// since a move's `position` counts them.
    fn withhold_merge_requests(&mut self) {
        for card in self.columns.iter_mut().flat_map(|column| &mut column.cards) {
            if let Card::MergeRequest { number } = &mut card.card {
                *number = None;
            }
        }
    }
}

impl From<BoardStateDto> for BoardBody {
    fn from(board: BoardStateDto) -> Self {
        let columns = board
            .columns
            .into_iter()
            .enumerate()
            .map(|(index, column)| ColumnBody {
                index,
                name: column.name,
                bound_state: column.bound_state,
                wip_limit: column.wip_limit,
                cards: column
                    .cards
                    .into_iter()
                    .map(|card| CardBody {
                        id: Some(card.id),
                        card: card.card.into(),
                    })
                    .collect(),
            })
            .collect();
        BoardBody { columns }
    }
}

impl Gate<'_> {
    fn board(&self, headers: &HeaderMap, mut board: BoardBody) -> Resource<BoardBody> {
        if !self.reads_merge_requests {
            board.withhold_merge_requests();
        }
        let path = format!("/repos/{}/board", self.target.resolved.uid);
        let id = Some((Id::Tag("board".to_string()), path));
        Resource::new(headers, id, Stamps::default(), Some(self.permission), board)
    }

    /// Refuses a card for a merge request to a token that can't read them.
    /// Runs before the number is looked at or the tracker asked: the tracker
    /// refuses a number that names none, or one already on the board, so its
    /// answer would say which exist.
    fn require_merge_requests(&self) -> Result<(), ApiError> {
        if self.reads_merge_requests {
            return Ok(());
        }
        Err(ApiError::new(
            ErrorCode::Forbidden,
            "this token can't read this repo's merge requests, so it can't put one on the board",
        )
        .with_hint("use a token that also has `merge_requests:read` on this repo, without a path list for it"))
    }

    async fn stored_board(&self) -> Result<BoardStateDto, ApiError> {
        tracker_client::get_board(self.link, &self.target.resolved.uid, &self.viewer)
            .await
            .map_err(|e| tracker_error(&e))
    }

    /// The board as stored now, answered with `status`.
    async fn answer_board(&self, headers: &HeaderMap, status: StatusCode) -> Result<Response, ApiError> {
        answer(status, &self.board(headers, self.stored_board().await?.into()), None)
    }

    /// Audits what a card write moved: the issue whose state the card's
    /// column set, as the web UI audits it.
    async fn record_transition(&self, ctx: &AppContext, principal: &ApiPrincipal, moved: &MoveBoardCardResponse) {
        if let Some(issue) = &moved.transitioned {
            self.record(
                ctx,
                principal,
                "issue.transition",
                &format!("#{}", issue.number),
                Some(issue.state.clone()),
            )
            .await;
        }
    }
}

/// A numeric segment of the path, written as it displays; `None` answers
/// as a missing column or card.
struct Index(Option<u64>);

async fn index<S: Send + Sync>(parts: &mut Parts, state: &S, name: &str) -> Index {
    let canonical = |raw: &str| raw.parse::<u64>().is_ok_and(|n| n.to_string() == raw);
    let raw = segment(parts, state, name, canonical).await;
    Index(raw.and_then(|raw| raw.parse().ok()))
}

/// The `{column}` segment: a column's position, from 0.
pub(in crate::api) struct ColumnIndex(Index);

impl ColumnIndex {
    pub(super) fn get(self) -> Result<usize, ApiError> {
        self.0
            .0
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(no_such_column)
    }
}

impl<S: Send + Sync> FromRequestParts<S> for ColumnIndex {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        Ok(ColumnIndex(index(parts, state, "column").await))
    }
}

/// The `{card_id}` segment: the `id` the board answers a card with.
pub(in crate::api) struct CardId(Index);

impl CardId {
    fn get(self) -> Result<u64, ApiError> {
        self.0.0.ok_or_else(no_such_card)
    }
}

impl<S: Send + Sync> FromRequestParts<S> for CardId {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        Ok(CardId(index(parts, state, "card_id").await))
    }
}

pub(super) fn no_such_column() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such column on this board")
        .with_hint("`GET /_api/v1/repos/{uid}/board` lists the columns by `index`")
}

fn no_such_card() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such card on this board")
        .with_hint("`GET /_api/v1/repos/{uid}/board` lists the cards by `id`")
}

/// `GET /_api/v1/repos/{uid}/board`: the columns in order, each with its
/// cards in order. A repo whose board was never changed has the tracker's
/// four starting columns. The board is bounded (16 columns, 200 cards), so it
/// is one answer, not pages.
pub(in crate::api) async fn view_board(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Read).await?;
    gate.answer_board(&headers, StatusCode::OK).await
}

/// What a card shows: an issue or merge request by number, or free text.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum CardInput {
    Issue { number: u64 },
    MergeRequest { number: u64 },
    Note { text: String },
}

impl CardInput {
    fn into_ref(self) -> Result<CardRefDto, ApiError> {
        let number = |number: u64| {
            if number == 0 {
                return Err(ApiError::new(
                    ErrorCode::InvalidParameter,
                    "`number` must be a number from 1",
                ));
            }
            Ok(number)
        };
        Ok(match self {
            CardInput::Issue { number: n } => CardRefDto::Issue(number(n)?),
            CardInput::MergeRequest { number: n } => CardRefDto::MergeRequest(number(n)?),
            CardInput::Note { text } => {
                let text = text.trim();
                if text.is_empty() || text.len() > MAX_NOTE_LEN {
                    return Err(ApiError::new(
                        ErrorCode::InvalidParameter,
                        format!("`text` must be 1 to {MAX_NOTE_LEN} bytes"),
                    ));
                }
                validate::validate_text_body(text).map_err(|e| invalid("text", &e))?;
                CardRefDto::Note(text.to_string())
            }
        })
    }
}

/// `POST /_api/v1/repos/{uid}/board/columns/{column}/cards`: puts a card at
/// the end of the column, acting as the token's owner, who the tracker
/// records on an issue the column's bound state moves. Answers `201` with
/// the board. A merge request's card is `forbidden` to a token that can't
/// read the repo's merge requests, whether or not the number names one.
pub(in crate::api) async fn add_card(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    column: ColumnIndex,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Write).await?;
    let column = column.get()?;
    let (ctx, principal, gate, headers) = (&ctx, &principal, &gate, &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let card = parse::<CardInput>(&body)?;
            gate.target.require_unarchived()?;
            if matches!(card, CardInput::MergeRequest { .. }) {
                gate.require_merge_requests()?;
            }
            let card = card.into_ref()?;
            if mode == Mode::DryRun {
                let mut board = gate.stored_board().await?;
                let target = board.columns.get_mut(column).ok_or_else(no_such_column)?;
                target.cards.push(BoardCardDto { id: 0, card });
                let mut preview = BoardBody::from(board);
                if let Some(added) = preview.columns[column].cards.last_mut() {
                    added.id = None;
                }
                return Ok(Json(gate.board(headers, preview)).into_response());
            }
            let repo_uid = &gate.target.resolved.uid;
            let added =
                tracker_client::add_board_card(gate.link, repo_uid, &gate.viewer, column, gate.actor(principal), card)
                    .await
                    .map_err(|e| tracker_error(&e))?;
            gate.record_transition(ctx, principal, &added).await;
            if !added.ok {
                return Err(edit_conflict());
            }
            gate.record(
                ctx,
                principal,
                "board.card.add",
                "/board",
                Some(format!("column {column}")),
            )
            .await;
            let mut response = gate.answer_board(headers, StatusCode::CREATED).await?;
            let location = format!("{}/repos/{repo_uid}/board", crate::api::PREFIX);
            if let Ok(location) = header::HeaderValue::from_str(&location) {
                response.headers_mut().insert(header::LOCATION, location);
            }
            Ok(response)
        })
        .await;
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveInput {
    /// The destination column's position.
    column: usize,
    /// Index in the destination once the card has left its place; past the
    /// end or absent appends.
    position: Option<usize>,
}

/// `POST /_api/v1/repos/{uid}/board/cards/{card_id}/move`: moves the card to
/// a column and position, acting as the token's owner, who the tracker
/// records on an issue the destination's bound state moves. Answers the
/// board.
pub(in crate::api) async fn move_card(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    card: CardId,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Write).await?;
    let card_id = card.get()?;
    let (ctx, principal, gate, headers) = (&ctx, &principal, &gate, &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let input: MoveInput = parse(&body)?;
            gate.target.require_unarchived()?;
            if mode == Mode::DryRun {
                let mut board = gate.stored_board().await?;
                let (from, at) = locate(&board, card_id).ok_or_else(no_such_card)?;
                if input.column >= board.columns.len() {
                    return Err(no_such_column());
                }
                let moved = board.columns[from].cards.remove(at);
                let cards = &mut board.columns[input.column].cards;
                cards.insert(input.position.map_or(cards.len(), |p| p.min(cards.len())), moved);
                return Ok(Json(gate.board(headers, board.into())).into_response());
            }
            let repo_uid = &gate.target.resolved.uid;
            let actor = gate.actor(principal);
            let moved = tracker_client::move_board_card(
                gate.link,
                repo_uid,
                &gate.viewer,
                card_id,
                actor,
                input.column,
                input.position,
            )
            .await
            .map_err(|e| tracker_error(&e))?;
            gate.record_transition(ctx, principal, &moved).await;
            if !moved.ok {
                return Err(edit_conflict());
            }
            let detail = format!("card {card_id} to column {}", input.column);
            gate.record(ctx, principal, "board.card.move", "/board", Some(detail))
                .await;
            gate.answer_board(headers, StatusCode::OK).await
        })
        .await;
    Ok(response)
}

/// `DELETE /_api/v1/repos/{uid}/board/cards/{card_id}`: takes the card off
/// the board, leaving the issue or merge request it showed as it is.
/// Answers the board.
pub(in crate::api) async fn remove_card(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    card: CardId,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Write).await?;
    let card_id = card.get()?;
    let (ctx, principal, gate, headers) = (&ctx, &principal, &gate, &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            parse::<NoFields>(&body)?;
            gate.target.require_unarchived()?;
            if mode == Mode::DryRun {
                let mut board = gate.stored_board().await?;
                let (from, at) = locate(&board, card_id).ok_or_else(no_such_card)?;
                board.columns[from].cards.remove(at);
                return Ok(Json(gate.board(headers, board.into())).into_response());
            }
            let removed =
                tracker_client::remove_board_card(gate.link, &gate.target.resolved.uid, &gate.viewer, card_id)
                    .await
                    .map_err(|e| tracker_error(&e))?;
            if !removed {
                return Err(edit_conflict());
            }
            gate.record(
                ctx,
                principal,
                "board.card.remove",
                "/board",
                Some(format!("card {card_id}")),
            )
            .await;
            gate.answer_board(headers, StatusCode::OK).await
        })
        .await;
    Ok(response)
}

/// The column and position of card `id`.
fn locate(board: &BoardStateDto, id: u64) -> Option<(usize, usize)> {
    board
        .columns
        .iter()
        .enumerate()
        .find_map(|(column, BoardColumnDto { cards, .. })| {
            cards.iter().position(|card| card.id == id).map(|at| (column, at))
        })
}

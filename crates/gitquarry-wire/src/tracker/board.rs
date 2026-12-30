#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CardRefDto {
    Issue(u64),
    MergeRequest(u64),
    Note(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardCardDto {
    pub id: u64,
    pub card: CardRefDto,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BoardColumnDto {
    pub name: String,
    pub cards: Vec<BoardCardDto>,
    /// May name a state the repo has since deleted; the column then acts
    /// unbound.
    #[serde(default)]
    pub bound_state: Option<String>,
    #[serde(default)]
    pub wip_limit: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BoardStateDto {
    pub columns: Vec<BoardColumnDto>,
    #[serde(default)]
    pub next_card_id: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddBoardColumnRequest {
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenameBoardColumnRequest {
    pub name: String,
}

/// Replaces a column's settings whole: `None` clears each one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardColumnSettingsRequest {
    pub bound_state: Option<String>,
    #[serde(default)]
    pub wip_limit: Option<u32>,
}

/// What a [`BoardColumnDto`] is but for its cards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardColumnFields {
    pub name: String,
    pub bound_state: Option<String>,
    pub wip_limit: Option<u32>,
}

/// Replaces the board's columns in one write, however many of them change, are
/// new, move or go.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplaceBoardColumnsRequest {
    /// The columns the change was decided on. A board that has others by now
    /// refuses it: a column is known by its position alone.
    pub expected: Vec<BoardColumnFields>,
    pub columns: Vec<PlacedBoardColumn>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlacedBoardColumn {
    /// The position in `expected` of the column this one was, whose cards it
    /// keeps; `None` for a new one.
    pub from: Option<usize>,
    pub fields: BoardColumnFields,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddBoardCardRequest {
    /// Recorded on the issue when the card moves it into a bound state.
    pub actor: String,
    pub card: CardRefDto,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveBoardCardRequest {
    /// As [`AddBoardCardRequest::actor`].
    pub actor: String,
    pub to_column_index: usize,
    /// Index in the destination column once the card has left its old
    /// place; past the end (or absent) appends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_position: Option<usize>,
}

/// Answer to a card move or add. `transitioned` is the issue whose state it
/// changed (its card entered a bound column), so the caller can audit that
/// change; it is set even when `ok` is false, because the transition is
/// already stored when the board write loses its race.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveBoardCardResponse {
    pub ok: bool,
    #[serde(default)]
    pub transitioned: Option<TransitionedIssueDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransitionedIssueDto {
    pub number: u64,
    pub state: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum ReorderDirection {
    Up,
    Down,
}

use serde::{Deserialize, Serialize};

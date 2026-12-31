//! Every mutation of a repo's [`crate::storage::board::Board`] goes through
//! here — same `domain`/`web` boundary [`crate::domain::issue`]'s doc
//! comment describes: transport-agnostic, `anyhow::Result`, no CSRF/
//! session/audit concerns, those stay in `webui::repo::board`.
//!
//! One board per repo, one JSON blob (see `storage::board`'s own doc
//! comment for why), so every mutation here is a plain get-etag/mutate/
//! CAS-put against the whole thing — no retry loop, `Cas::Conflict` just
//! surfaces to the caller to show "someone else changed this, try again"
//! and re-render, same as `domain::milestone::edit`.
//!
//! A card moves to another column, to an exact position, or swaps with its
//! neighbor within its column.
//!
//! `CardRef::MergeRequest` cards are validated against `state.core.mr_summary`
//! — this is the one place tracker code depends on core's merge-request
//! domain, now over the loopback instead of a direct in-process call.

use crate::domain::issue;
use crate::domain::{DomainError, validate_line, validate_text};
use crate::i18n;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::board::{self, Board, BoardCard, BoardColumn, CardRef};
use anyhow::{Result, bail};
use gitquarry_wire::tracker::{BoardColumnFields, PlacedBoardColumn};
use s3db::Cas;

/// A column header is one short line across a narrow board column.
const MAX_COLUMN_NAME_BYTES: usize = 64;

/// A note is a sticky, not a document: every card renders in full on the
/// board page, and the whole board is one object read and rewritten on
/// every change (`storage::board`).
const MAX_NOTE_BYTES: usize = 2 * 1024;

/// The board is one sealed object, read, decrypted and rewritten whole on
/// every change and rendered whole on every view (`storage::board`), so its
/// size is capped by count. Columns are the stages of a workflow; a few
/// more than anyone uses.
const MAX_COLUMNS: usize = 16;

/// Boards past this belong in issues and milestones.
const MAX_CARDS: usize = 200;

/// Most text all the notes of a board hold together. `s3db` refuses an object
/// over 256 KiB, which [`MAX_CARDS`] notes of [`MAX_NOTE_BYTES`] would be; the
/// rest is room for the columns and every card's own fields.
const MAX_ALL_NOTES_BYTES: usize = 240 * 1024;

/// A WIP limit is advisory, so this only rules out values that can't be
/// one: a column can never hold more than [`MAX_CARDS`] anyway.
const MAX_WIP_LIMIT: u32 = 999;

pub async fn get(state: &TrackerState, target: &TrackerTarget) -> Result<(Board, Option<String>)> {
    board::get_board(state.backend.as_ref(), &state.cipher, &target.uid).await
}

pub async fn add_column(state: &TrackerState, target: &TrackerTarget, name: &str) -> Result<Cas> {
    let name = validate_line("column name", name, MAX_COLUMN_NAME_BYTES)?;
    let (mut board, etag) = board::get_board(state.backend.as_ref(), &state.cipher, &target.uid).await?;
    if board.columns.len() >= MAX_COLUMNS {
        bail!(DomainError::Invalid(format!("too many columns (max {MAX_COLUMNS})")));
    }
    board.columns.push(BoardColumn {
        name,
        ..BoardColumn::default()
    });
    board::put_board(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &board,
        etag.as_deref(),
    )
    .await
}

pub async fn rename_column(
    state: &TrackerState,
    target: &TrackerTarget,
    column_index: usize,
    name: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let name = validate_line("column name", name, MAX_COLUMN_NAME_BYTES)?;
    let (mut board, etag) = board::get_board(state.backend.as_ref(), &state.cipher, &target.uid).await?;
    let Some(column) = board.columns.get_mut(column_index) else {
        bail!(DomainError::NotFound(i18n::board_column_not_found(locale)));
    };
    column.name = name;
    board::put_board(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &board,
        etag.as_deref(),
    )
    .await
}

/// Replaces `column_index`'s settings. `bound_state` must be a state of the
/// repo's workflow now; cards already in the column are left as they are,
/// the board view marks any whose issue is in another state. `wip_limit`
/// is `1..=999`; a column already over it is accepted, the limit only
/// changes how the column is shown.
pub async fn set_column_settings(
    state: &TrackerState,
    target: &TrackerTarget,
    column_index: usize,
    bound_state: Option<&str>,
    wip_limit: Option<u32>,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    check_wip_limit(wip_limit, locale)?;
    if let Some(id) = bound_state {
        check_bound_state(state, target, id, locale).await?;
    }
    let (mut board, etag) = board::get_board(state.backend.as_ref(), &state.cipher, &target.uid).await?;
    let Some(column) = board.columns.get_mut(column_index) else {
        bail!(DomainError::NotFound(i18n::board_column_not_found(locale)));
    };
    column.bound_state = bound_state.map(str::to_string);
    column.wip_limit = wip_limit;
    board::put_board(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &board,
        etag.as_deref(),
    )
    .await
}

/// Swaps `column_index` with the column one position earlier (`up`) or later
/// (`down`), cards and settings included — a no-op (not an error) at either
/// end, like [`move_card_up`]. Column indexes are positions, so a form
/// submitted before this ran addresses whatever column sits there now.
async fn swap_columns(
    state: &TrackerState,
    target: &TrackerTarget,
    column_index: usize,
    delta: isize,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let (mut board, etag) = board::get_board(state.backend.as_ref(), &state.cipher, &target.uid).await?;
    if column_index >= board.columns.len() {
        bail!(DomainError::NotFound(i18n::board_column_not_found(locale)));
    }
    let Some(new_index) = column_index
        .checked_add_signed(delta)
        .filter(|&i| i < board.columns.len())
    else {
        return Ok(Cas::Ok);
    };
    board.columns.swap(column_index, new_index);
    board::put_board(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &board,
        etag.as_deref(),
    )
    .await
}

pub async fn move_column_up(
    state: &TrackerState,
    target: &TrackerTarget,
    column_index: usize,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    swap_columns(state, target, column_index, -1, locale).await
}

pub async fn move_column_down(
    state: &TrackerState,
    target: &TrackerTarget,
    column_index: usize,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    swap_columns(state, target, column_index, 1, locale).await
}

fn check_wip_limit(limit: Option<u32>, locale: gitquarry_i18n::Locale) -> Result<()> {
    if limit.is_some_and(|limit| !(1..=MAX_WIP_LIMIT).contains(&limit)) {
        bail!(DomainError::Invalid(i18n::board_wip_limit_out_of_range(
            locale,
            MAX_WIP_LIMIT
        )));
    }
    Ok(())
}

async fn check_bound_state(
    state: &TrackerState,
    target: &TrackerTarget,
    id: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<()> {
    let states = issue::workflow_states(state, target).await?;
    if !states.iter().any(|s| s.id == id) {
        bail!(DomainError::Invalid(i18n::unknown_workflow_state(locale, id)));
    }
    Ok(())
}

fn fields_of(column: &BoardColumn) -> BoardColumnFields {
    BoardColumnFields {
        name: column.name.clone(),
        bound_state: column.bound_state.clone(),
        wip_limit: column.wip_limit,
    }
}

/// Makes `columns` the board's columns in one write, each with the cards of the
/// one it was. What a column already was is not checked again, so one bound to a
/// state since deleted doesn't keep the others from changing.
///
/// # Errors
///
/// [`DomainError::Conflict`] if the board's columns are not `expected`;
/// [`DomainError::Invalid`] for a column left out that has cards, one named
/// twice, too many, or a name, state or limit that can't be; a failed read or
/// write.
pub async fn replace_columns(
    state: &TrackerState,
    target: &TrackerTarget,
    expected: &[BoardColumnFields],
    columns: Vec<PlacedBoardColumn>,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let (mut board, etag) = board::get_board(state.backend.as_ref(), &state.cipher, &target.uid).await?;
    if !board.columns.iter().map(fields_of).eq(expected.iter().cloned()) {
        bail!(DomainError::Conflict(i18n::edit_conflict(locale)));
    }
    if columns.len() > MAX_COLUMNS.max(board.columns.len()) {
        bail!(DomainError::Invalid(format!("too many columns (max {MAX_COLUMNS})")));
    }
    let mut left: Vec<Option<BoardColumn>> = board.columns.drain(..).map(Some).collect();
    for PlacedBoardColumn { from, fields } in columns {
        let was = match from {
            Some(at) => {
                let Some(was) = left.get_mut(at).and_then(Option::take) else {
                    bail!(DomainError::Invalid("a column is missing or named twice".to_string()));
                };
                was
            }
            None => BoardColumn::default(),
        };
        let name = if from.is_some() && fields.name == was.name {
            fields.name
        } else {
            validate_line("column name", &fields.name, MAX_COLUMN_NAME_BYTES)?
        };
        if fields.wip_limit != was.wip_limit {
            check_wip_limit(fields.wip_limit, locale)?;
        }
        if let Some(id) = fields
            .bound_state
            .as_deref()
            .filter(|_| fields.bound_state != was.bound_state)
        {
            check_bound_state(state, target, id, locale).await?;
        }
        board.columns.push(BoardColumn {
            name,
            cards: was.cards,
            bound_state: fields.bound_state,
            wip_limit: fields.wip_limit,
        });
    }
    if left.iter().flatten().any(|column| !column.cards.is_empty()) {
        bail!(DomainError::Invalid(i18n::board_column_not_empty(locale)));
    }
    board::put_board(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &board,
        etag.as_deref(),
    )
    .await
}

/// Refuses a non-empty column — see [`crate::storage::board::CardRef`]'s own
/// doc comment on why a `Note` card can't just be discarded silently.
pub async fn remove_column(
    state: &TrackerState,
    target: &TrackerTarget,
    column_index: usize,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let (mut board, etag) = board::get_board(state.backend.as_ref(), &state.cipher, &target.uid).await?;
    let Some(column) = board.columns.get(column_index) else {
        bail!(DomainError::NotFound(i18n::board_column_not_found(locale)));
    };
    if !column.cards.is_empty() {
        bail!(DomainError::Invalid(i18n::board_column_not_empty(locale)));
    }
    board.columns.remove(column_index);
    board::put_board(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &board,
        etag.as_deref(),
    )
    .await
}

/// `Issue`/`MergeRequest` cards must point at a real, existing issue/MR in
/// this same repo (checked here, not left to the caller) — a dangling
/// number would otherwise render as a permanently broken link. An `Issue`
/// or `MergeRequest` already on the board, in any column, is refused:
/// that card is moved, not added again. `Note` cards are freeform text and
/// never compared. A board that already holds duplicates still loads and
/// every other operation keeps working on it. An `Issue` card added to a
/// bound column moves its issue first, as [`move_card_to_column`] does.
pub async fn add_card(
    state: &TrackerState,
    target: &TrackerTarget,
    column_index: usize,
    card: CardRef,
    actor: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<CardMove> {
    match &card {
        CardRef::Issue(number) => {
            if issue::get_unfiltered(state, target, *number).await?.is_none() {
                bail!(DomainError::Invalid(i18n::board_card_target_not_found(locale)));
            }
        }
        CardRef::MergeRequest(number) => {
            if state.core.mr_summary(target.uid.as_str(), *number).await?.is_none() {
                bail!(DomainError::Invalid(i18n::board_card_target_not_found(locale)));
            }
        }
        CardRef::Note(text) if text.trim().is_empty() => {
            bail!(DomainError::Invalid("note text can't be empty".to_string()));
        }
        CardRef::Note(text) => validate_text("note", text, MAX_NOTE_BYTES)?,
    }
    let (mut board, etag) = board::get_board(state.backend.as_ref(), &state.cipher, &target.uid).await?;
    if board.columns.iter().map(|c| c.cards.len()).sum::<usize>() >= MAX_CARDS {
        bail!(DomainError::Invalid(format!(
            "too many cards on the board (max {MAX_CARDS})"
        )));
    }
    if let CardRef::Note(text) = &card {
        let notes = board.columns.iter().flat_map(|c| &c.cards);
        let stored: usize = notes
            .map(|c| match &c.card {
                CardRef::Note(text) => text.len(),
                CardRef::Issue(_) | CardRef::MergeRequest(_) => 0,
            })
            .sum();
        if stored + text.len() > MAX_ALL_NOTES_BYTES {
            bail!(DomainError::Invalid(format!(
                "too much text in the board's notes (max {MAX_ALL_NOTES_BYTES} bytes in all)"
            )));
        }
    }
    if !matches!(card, CardRef::Note(_)) && board.columns.iter().flat_map(|c| &c.cards).any(|c| c.card == card) {
        bail!(DomainError::Invalid(i18n::board_card_already_on_board(locale)));
    }
    let Some(column) = board.columns.get_mut(column_index) else {
        bail!(DomainError::NotFound(i18n::board_column_not_found(locale)));
    };
    let (cas, transition) = follow_bound_state(state, target, column, &card, actor, locale).await?;
    if cas != Cas::Ok {
        return Ok(CardMove { cas, transition });
    }
    let id = board.next_card_id;
    column.cards.push(BoardCard { id, card });
    board.next_card_id += 1;
    let cas = board::put_board(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &board,
        etag.as_deref(),
    )
    .await?;
    Ok(CardMove { cas, transition })
}

fn locate_card(board: &Board, card_id: u64) -> Option<(usize, usize)> {
    for (ci, column) in board.columns.iter().enumerate() {
        if let Some(pi) = column.cards.iter().position(|c| c.id == card_id) {
            return Some((ci, pi));
        }
    }
    None
}

/// An issue's state changed because its card entered a bound column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueTransition {
    pub number: u64,
    pub state: String,
}

/// Outcome of [`move_card_to_column`] and [`add_card`]. `transition` is set whenever the
/// issue changed state, even if `cas` says the board write then lost its
/// race: the transition is already stored, so the caller still has to
/// account for it.
#[derive(Debug)]
pub struct CardMove {
    pub cas: Cas,
    pub transition: Option<IssueTransition>,
}

/// Transitions the issue behind an `Issue` card to `column`'s bound state,
/// the step that keeps a bound column a view over issue state rather than a
/// second copy of it. Nothing to do (`Cas::Ok`, no transition) for any other
/// card, an unbound column, a bound state the workflow no longer has, or an
/// issue already in that state (which `issue::transition` would refuse).
///
/// Runs before the board write, so a refused transition leaves the card
/// where it was. The reverse can't be made atomic across two objects: if
/// the board write then loses its CAS, the issue has moved and the card
/// hasn't, which the board view shows as a state mismatch on the card.
async fn follow_bound_state(
    state: &TrackerState,
    target: &TrackerTarget,
    column: &BoardColumn,
    card: &CardRef,
    actor: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<(Cas, Option<IssueTransition>)> {
    let (CardRef::Issue(number), Some(bound)) = (card, column.bound_state.as_deref()) else {
        return Ok((Cas::Ok, None));
    };
    let states = issue::workflow_states(state, target).await?;
    if !states.iter().any(|s| s.id == bound) {
        return Ok((Cas::Ok, None));
    }
    let Some(current) = issue::get_unfiltered(state, target, *number).await? else {
        bail!(DomainError::NotFound(i18n::issue_not_found(locale, *number)));
    };
    if current.state_id() == bound {
        return Ok((Cas::Ok, None));
    }
    let cas = issue::transition_unfiltered(state, target, *number, bound, actor, locale).await?;
    let transition = (cas == Cas::Ok).then(|| IssueTransition {
        number: *number,
        state: bound.to_string(),
    });
    Ok((cas, transition))
}

/// Moves `card_id` to the end of `to_column_index`'s list. See
/// [`move_card_to_position`] for dropping it at an exact place.
pub async fn move_card_to_column(
    state: &TrackerState,
    target: &TrackerTarget,
    card_id: u64,
    to_column_index: usize,
    actor: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<CardMove> {
    move_card_to_position(state, target, card_id, to_column_index, None, actor, locale).await
}

/// Moves `card_id` to `position` in `to_column_index`'s list, counted after
/// the card has been taken out of its old place (so the same column works as
/// a reorder); `None` or a position past the end appends. An `Issue` card
/// moved into a bound column transitions its issue first, even when it only
/// moves within that column (a no-op then, the issue is already there); if
/// that fails the card stays put and the error is returned.
pub async fn move_card_to_position(
    state: &TrackerState,
    target: &TrackerTarget,
    card_id: u64,
    to_column_index: usize,
    position: Option<usize>,
    actor: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<CardMove> {
    let (mut board, etag) = board::get_board(state.backend.as_ref(), &state.cipher, &target.uid).await?;
    let Some((from_column, from_pos)) = locate_card(&board, card_id) else {
        bail!(DomainError::NotFound(i18n::board_card_not_found(locale)));
    };
    let Some(to_column) = board.columns.get(to_column_index) else {
        bail!(DomainError::NotFound(i18n::board_column_not_found(locale)));
    };
    let (cas, transition) = follow_bound_state(
        state,
        target,
        to_column,
        &board.columns[from_column].cards[from_pos].card,
        actor,
        locale,
    )
    .await?;
    if cas != Cas::Ok {
        return Ok(CardMove { cas, transition });
    }
    let card = board.columns[from_column].cards.remove(from_pos);
    let cards = &mut board.columns[to_column_index].cards;
    let at = position.map_or(cards.len(), |p| p.min(cards.len()));
    cards.insert(at, card);
    let cas = board::put_board(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &board,
        etag.as_deref(),
    )
    .await?;
    Ok(CardMove { cas, transition })
}

/// Swaps `card_id` with its neighbor one position earlier (`up`) or later
/// (`down`) within its own column — a no-op (not an error) at either end.
async fn swap_within_column(
    state: &TrackerState,
    target: &TrackerTarget,
    card_id: u64,
    delta: isize,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let (mut board, etag) = board::get_board(state.backend.as_ref(), &state.cipher, &target.uid).await?;
    let Some((column_index, pos)) = locate_card(&board, card_id) else {
        bail!(DomainError::NotFound(i18n::board_card_not_found(locale)));
    };
    let cards = &mut board.columns[column_index].cards;
    let Some(new_pos) = pos.checked_add_signed(delta).filter(|&p| p < cards.len()) else {
        return Ok(Cas::Ok);
    };
    cards.swap(pos, new_pos);
    board::put_board(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &board,
        etag.as_deref(),
    )
    .await
}

pub async fn move_card_up(
    state: &TrackerState,
    target: &TrackerTarget,
    card_id: u64,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    swap_within_column(state, target, card_id, -1, locale).await
}

pub async fn move_card_down(
    state: &TrackerState,
    target: &TrackerTarget,
    card_id: u64,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    swap_within_column(state, target, card_id, 1, locale).await
}

pub async fn remove_card(
    state: &TrackerState,
    target: &TrackerTarget,
    card_id: u64,
    locale: gitquarry_i18n::Locale,
) -> Result<Cas> {
    let (mut board, etag) = board::get_board(state.backend.as_ref(), &state.cipher, &target.uid).await?;
    let Some((column_index, pos)) = locate_card(&board, card_id) else {
        bail!(DomainError::NotFound(i18n::board_card_not_found(locale)));
    };
    board.columns[column_index].cards.remove(pos);
    board::put_board(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &board,
        etag.as_deref(),
    )
    .await
}

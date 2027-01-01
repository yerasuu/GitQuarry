//! A single kanban board per repo — one JSON blob (`domain::board` caps it
//! at 16 columns and 200 cards) rather than a per-card collection like
//! [`super::issues`]/[`super::milestones`]: the whole board is always read
//! and rendered together, so one CAS-guarded read/write of the lot is
//! simpler than coordinating many independent card keys for no real
//! benefit — a board just isn't expected to grow past what a single JSON
//! object comfortably holds.

use crate::storage::REPOS_PREFIX;
use anyhow::Result;
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::{CLOSED_STATE_ID, OPEN_STATE_ID};
use s3db::Collection;
use s3db::{Backend, Cas};
use s3db_crypto::Cipher;
use serde::{Deserialize, Serialize};

/// What a card points at. `Note` carries its own text since it has no
/// backing issue/MR to point at — unlike the other two variants, deleting a
/// `Note` card is the only copy of that text gone for good, which is why
/// [`crate::domain::board::remove_column`] refuses to drop a column with cards
/// instead of silently discarding whatever notes were still on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CardRef {
    Issue(u64),
    MergeRequest(u64),
    Note(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardCard {
    /// Stable per-board id (see [`Board::next_card_id`]) — what
    /// [`crate::domain::board::move_card_up`]/`move_card_down`/`remove_card`
    /// address a card by, so a card keeps its identity across reorders/
    /// column moves instead of being addressed by a position that shifts
    /// under it.
    pub id: u64,
    pub card: CardRef,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BoardColumn {
    pub name: String,
    pub cards: Vec<BoardCard>,
    /// A [`gitquarry_wire::tracker::WorkflowState::id`]: an issue card moved
    /// or added here is transitioned to it. Checked against the workflow
    /// only when set; a state deleted from the workflow afterwards leaves
    /// the id here and the column behaves as unbound. Omitted from the JSON
    /// when `None`, so an unbound column stores exactly what it did before
    /// the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_state: Option<String>,
    /// Advisory only: the board view flags a column holding more cards, and
    /// nothing refuses a card because of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wip_limit: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Board {
    pub columns: Vec<BoardColumn>,
    /// Next id [`crate::domain::board::add_card`] mints — monotonic for the
    /// life of the board, never reused even after a card is removed, same
    /// "never reused" guarantee repo/issue/PR uids already give.
    #[serde(default)]
    pub next_card_id: u64,
}

/// Reserved key holding the whole board — never a valid card id's own key
/// (cards aren't individually keyed at all in this collection), just how
/// `Collection` addresses a single blob the same way `milestones::COUNTER_KEY`
/// addresses its own single counter object.
const BOARD_KEY: &str = "board";

/// The columns are bound so that a card moved to "Done" closes its issue and
/// one moved back reopens it. A workflow without these state ids leaves the
/// column unbound in effect.
fn starting_board() -> Board {
    let column = |name: &str, state: &str| BoardColumn {
        name: name.to_string(),
        bound_state: Some(state.to_string()),
        ..BoardColumn::default()
    };
    Board {
        columns: vec![
            column("To do", OPEN_STATE_ID),
            column("In progress", OPEN_STATE_ID),
            column("To review", OPEN_STATE_ID),
            column("Done", CLOSED_STATE_ID),
        ],
        next_card_id: 0,
    }
}

fn board_collection(uid: &Uid) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/board")).without_history()
}

/// A repo whose board was never stored has four starting columns, "To do",
/// "In progress", "To review" and "Done", and no etag: nothing is written
/// until the first change. A stored board is returned as it is, even with no
/// columns.
///
/// # Errors
///
/// The stored object can't be read or decrypted.
pub async fn get_board(backend: &dyn Backend, cipher: &Cipher, uid: &Uid) -> Result<(Board, Option<String>)> {
    let collection = board_collection(uid);
    let (board, etag) = collection.get::<Board>(backend, cipher, BOARD_KEY).await?;
    Ok((board.unwrap_or_else(starting_board), etag))
}

pub async fn put_board(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    board: &Board,
    expected_etag: Option<&str>,
) -> Result<Cas> {
    let collection = board_collection(uid);
    collection.put(backend, cipher, BOARD_KEY, board, expected_etag).await
}

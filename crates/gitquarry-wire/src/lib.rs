//! Plain serde DTOs shared across 2+ of the boundaries a gitquarry
//! deployment can have (core-internal IPC with federation, tracker or
//! artifacts, federation's public API, peer-to-peer gossip) — deliberately minimal, no business logic. Anything that
//! stays single-sourced in one binary (`Permission`, `User`, `OwnerRef`,
//! `Peer`, `AccessToken`, `PeerOrigin`, ...) does not belong here; the other
//! side reaches it only through an explicit IPC call, whose request shape
//! may live here ([`artifacts`]). [`address`] is shared policy rather than
//! a DTO: the one list of internal address ranges both core and federation
//! refuse to dial, which federation can't reach in core. So is [`authorship`], for
//! core and tracker.

pub mod address;
pub mod artifacts;
mod audit;
pub mod authorship;
pub mod hex;
mod instance;
pub mod ipc;
mod listing;
pub mod mentions;
mod merge_request;
mod record_error;
mod repo;
pub mod shutdown;
pub mod time;
pub mod tls;
pub mod token_limits;
pub mod tracker;
mod uid;

/// Where a form of federation's pages wants core's control to confirm who is
/// asking, which only core can check. At most one a page. Everything typed by a
/// user is escaped in those pages, so nobody else can put one there.
pub const IDENTITY_SLOT: &str = "<!--gitquarry:identity-->";

/// [`IDENTITY_SLOT`] in the forms of a table's rows, any number of them.
pub const IDENTITY_SLOT_INLINE: &str = "<!--gitquarry:identity-inline-->";

pub use audit::{AUDIT_HEADER, AuditNote, take_audit, with_audit};
pub use instance::InstanceInfo;
pub use listing::{
    NEXT_BEFORE_HEADER, OMITTED_HEADER, PartialListing, UNREADABLE_HEADER, next_before_in, omitted_in, unreadable_in,
    with_next_before, with_omitted, with_unreadable,
};
pub use merge_request::{
    CommentAnchor, DiffSide, MergeRequestMeta, MergeStrategy, MrComment, MrDetail, MrList, MrReview, MrStatus,
    ReviewVerdict,
};
pub use record_error::without_contents;
pub use repo::RepoSummary;
pub use uid::Uid;

/// Bumped whenever a DTO in this crate changes shape in a way that isn't
/// backward-compatible (a field removed/renamed/re-typed — adding a new
/// `#[serde(default)]` field doesn't count), or one side starts to call a
/// loopback route the other's last release lacks, or to need something of its
/// pages that it lacks ([`IDENTITY_SLOT`]: core refuses a form without it). Sent as [`WIRE_VERSION_HEADER`]
/// on every loopback call between core and a module, in both directions
/// ([`ipc::SignedRequestBuilderExt`]), and checked by both
/// sides' [`ipc::require_internal_token`] middleware — a mismatch means one binary
/// got upgraded without the other, which would otherwise show up as a
/// confusing serde failure deep inside some specific route instead of one
/// clear "these two don't speak the same wire version" error at the door.
pub const WIRE_PROTOCOL_VERSION: u32 = 3;

/// Header carrying [`WIRE_PROTOCOL_VERSION`] — same casing convention
/// `x-internal-token` already uses for this same loopback traffic.
pub const WIRE_VERSION_HEADER: &str = "x-gitquarry-wire-version";

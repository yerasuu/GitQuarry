//! Plain serde DTOs shared across 2+ of the boundaries a gitquarry
//! deployment can have (core-internal IPC with federation, tracker or
//! artifacts, federation's public API, peer-to-peer gossip) — deliberately minimal, no business logic. Anything that
//! stays single-sourced in one binary (`Permission`, `User`, `OwnerRef`,
//! `Peer`, `AccessToken`, `PeerOrigin`, ...) does not belong here; the other
//! side reaches it only through an explicit IPC call, whose request shape
//! may live here ([`artifacts`]). [`address`] is shared policy rather than
//! a DTO: the one list of internal address ranges both core and federation
//! refuse to dial, which federation can't reach in core.

pub mod address;
pub mod artifacts;
mod audit;
mod instance;
pub mod ipc;
mod listing;
mod merge_request;
mod repo;
pub mod shutdown;
pub mod time;
pub mod tls;
pub mod tracker;
mod uid;

pub use audit::{AUDIT_HEADER, AuditNote, take_audit, with_audit};
pub use instance::InstanceInfo;
pub use listing::{PartialListing, UNREADABLE_HEADER, unreadable_in, with_unreadable};
pub use merge_request::{
    CommentAnchor, DiffSide, MergeRequestMeta, MergeStrategy, MrComment, MrDetail, MrReview, MrStatus, ReviewVerdict,
};
pub use repo::RepoSummary;
pub use uid::Uid;

/// Bumped whenever a DTO in this crate changes shape in a way that isn't
/// backward-compatible (a field removed/renamed/re-typed — adding a new
/// `#[serde(default)]` field doesn't count), or one side starts to call a
/// loopback route the other's last release lacks. Sent as [`WIRE_VERSION_HEADER`]
/// on every core↔federation and core↔tracker loopback call in both
/// directions (`gitquarry-federation::core_client::CoreClient`,
/// `gitquarry-webui::webui::federation_proxy::send`,
/// `gitquarry-tracker::core_client::CoreClient` and
/// `gitquarry-webui::webui::tracker_client`) and checked by both
/// sides' `require_internal_token` middleware — a mismatch means one binary
/// got upgraded without the other, which would otherwise show up as a
/// confusing serde failure deep inside some specific route instead of one
/// clear "these two don't speak the same wire version" error at the door.
pub const WIRE_PROTOCOL_VERSION: u32 = 2;

/// Header carrying [`WIRE_PROTOCOL_VERSION`] — same casing convention
/// `x-internal-token` already uses for this same loopback traffic.
pub const WIRE_VERSION_HEADER: &str = "x-gitquarry-wire-version";

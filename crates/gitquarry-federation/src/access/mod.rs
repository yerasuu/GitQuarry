//! Linked-instance CRUD ([`peers`], federation layer 1), fine-grained
//! personal access tokens this instance mints for others ([`tokens`],
//! federation layer 4), and the reverse — a local user's own credential
//! toward a linked peer ([`peer_tokens`], federation layer 4). Every `pub`
//! item each file declares is re-exported here so call sites use
//! `access::xxx` uniformly.

pub(crate) mod history;
mod instance_bans;
pub mod peer_tokens;
mod peers;
pub(crate) mod removal;
pub(crate) mod sister_index;
mod tokens;

pub use instance_bans::align_instance_bans;
pub(crate) use instance_bans::before_losing_protection;
pub use peer_tokens::*;
pub use peers::*;
pub use tokens::*;

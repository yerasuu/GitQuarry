//! Work that rewrites how a repo is stored without changing what it serves,
//! shared by the operator commands (`gitquarry-domain`) and anything the
//! server runs itself.

pub mod auto;
pub mod lfs;
pub mod repack;

//! Whole-instance backup.
//!
//! Two mechanisms, split by what the data actually is, because the
//! encryption envelope makes them cost wildly different amounts.
//! Everything in a bucket is sealed with the object's own key as AAD, and
//! the data key itself is *wrapped* in `.conf/encryption.json` rather than
//! derived per bucket (`s3db::bootstrap`). So:
//!
//! - **Replica** ([`replica`]): destination key == source key, in a bucket
//!   carrying a verbatim copy of `.conf/encryption.json`. AAD matches, so
//!   every object is a raw ciphertext passthrough — no decrypt, no plaintext
//!   on disk, no CPU per byte — and the destination is itself a bootable
//!   instance (`gitquarry --bucket replica`), which is what disaster
//!   recovery actually needs.
//! - **Snapshot** ([`snapshot`]): destination key differs
//!   (`.conf/backups/<id>/…`), so every object must be decrypted and
//!   re-sealed. Correct for the small mutable config set, where versioned
//!   history is the point and the volume is negligible; wasteful for packs
//!   and LFS objects, which are immutable and get their history for free
//!   under the replica.
//!
//! [`inventory`] is what decides which data goes through which, and is the
//! only place that knows the bucket's full layout.

mod authenticate;
pub mod deletion;
pub mod dest;
mod floored;
mod heads;
pub mod inventory;
mod never_back;
pub(crate) mod pager;
pub mod prune;
pub mod replica;
pub mod replica_floor;
pub mod replica_mark;
mod replica_remains;
pub mod report;
pub mod restore_accounts;
pub mod restore_avatars;
pub mod restore_blobs;
pub mod restore_config;
pub mod restore_credentials;
pub mod restore_guards;
pub mod restore_issues;
pub mod restore_mirrors;
mod restore_missing;
pub mod restore_outbound;
mod restore_packs;
pub mod restore_peers;
mod restore_publish;
mod restore_redirects;
pub mod restore_refs;
pub mod restore_repo;
mod restore_settings;
pub mod schedule;
pub mod snapshot;
mod source_gaps;
mod still_needed;
mod stricter;

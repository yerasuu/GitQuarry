//! Backup, prune and restore.

mod backup_concurrent_writes;
mod backup_confidential_issues;
mod backup_confidential_kept;
mod backup_dest;
mod backup_instance_credentials;
mod backup_inventory;
mod backup_never_back;
mod backup_prune;
mod backup_questions;
mod backup_replica;
mod backup_replica_floor;
mod backup_report;
mod backup_restore_avatars;
mod backup_restore_blobs;
mod backup_restore_deletion;
mod backup_restore_issue_index;
mod backup_restore_outbound;
mod backup_restore_packs;
mod backup_restore_peers;
mod backup_restore_refs;
mod backup_restore_repo;
mod backup_restore_revoked;
mod backup_restore_settings;
mod backup_restore_users;
mod backup_restore_visibility;
mod backup_schedule;
mod backup_schedule_lease;
mod backup_snapshot;
mod backup_still_needed;
mod backup_time;
mod backup_tokens;

use gitquarry_core::crypto::Cipher;
use gitquarry_core::storage::{Backend, list_all_keys};

/// The plaintext of every file under the packs of repo `r1`, whatever their
/// names: a restore gives them new ones. In the envelope packs are read in.
async fn restored_pack_files(b: &dyn Backend, c: &Cipher) -> Vec<Vec<u8>> {
    let dir = tempfile::tempdir().unwrap();
    let [sealed, plain] = ["sealed", "plain"].map(|name| dir.path().join(name));
    let mut files = Vec::new();
    for key in list_all_keys(b, "repos/r1/objects/pack/").await.unwrap() {
        b.get_stream(&key, &sealed).await.unwrap();
        c.open_stream(&key, &sealed, &plain).await.unwrap();
        files.push(std::fs::read(&plain).unwrap());
    }
    files
}

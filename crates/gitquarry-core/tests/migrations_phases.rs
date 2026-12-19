//! Expand and contract migrations: which ones a server applies at startup
//! while the previous release may still be serving, and which wait for
//! `gitquarry migrate --contract`.

use gitquarry_core::migrations::{self, CURRENT_DATA_VERSION, Migration, PREVIOUS_RELEASE_REVISION, Phase, Step};
use gitquarry_test_support::{backend, cipher};

/// The classification is part of each migration's definition; this pins the
/// reasons given in `MIGRATIONS`' doc so that reclassifying one is a
/// deliberate change to this test, not a side effect.
#[test]
fn every_registered_migration_is_classified_as_documented() {
    let phases: Vec<_> = migrations::MIGRATIONS.iter().map(|m| (m.name, m.phase)).collect();
    assert_eq!(
        phases,
        [
            ("group-members", Phase::Contract),
            ("repo-permission-index", Phase::Expand),
            ("reader-floor", Phase::Expand),
        ]
    );
}

const AFTER_PREVIOUS: u32 = PREVIOUS_RELEASE_REVISION + 1;

fn migration(version: u32, phase: Phase) -> Migration {
    Migration {
        version,
        name: "synthetic",
        phase,
    }
}

/// A contract migration newer than the previous release stops the rolling
/// step, and the expand one after it waits with it: migrations are ordered.
#[test]
fn the_rolling_step_stops_at_the_first_contract_migration_the_previous_release_lacks() {
    let expand = migration(AFTER_PREVIOUS, Phase::Expand);
    let contract = migration(AFTER_PREVIOUS + 1, Phase::Contract);
    let later = migration(AFTER_PREVIOUS + 2, Phase::Expand);

    assert!(expand.runs_at_startup());
    assert!(!contract.runs_at_startup());
    assert_eq!(migrations::rolling_len(&[&expand, &contract, &later]), 1);
    assert_eq!(migrations::rolling_len(&[&contract, &later]), 0);
    assert_eq!(migrations::rolling_len(&[&expand, &later]), 2);
    assert_eq!(migrations::rolling_len(&[]), 0);
}

/// The previous release applied such a migration at its own startup and
/// never writes the shape it removed, so nothing left running can undo it.
#[test]
fn a_contract_migration_the_previous_release_already_runs_is_applied_at_startup() {
    let old_contract = migration(PREVIOUS_RELEASE_REVISION, Phase::Contract);
    let expand = migration(AFTER_PREVIOUS, Phase::Expand);

    assert!(old_contract.runs_at_startup());
    assert_eq!(migrations::rolling_len(&[&old_contract, &expand]), 2);
}

/// What this release ships: no registered migration waits for the contract
/// step, so a server on a fresh (or 0.7.0) bucket reaches the current
/// revision by itself and reports nothing pending.
#[tokio::test]
async fn the_startup_step_brings_a_fresh_bucket_to_the_current_revision() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();

    assert!(migrations::MIGRATIONS.iter().all(Migration::runs_at_startup));
    assert!(
        migrations::awaiting_contract(backend.as_ref(), &cipher)
            .await
            .unwrap()
            .is_empty()
    );
    let applied = migrations::run_pending(&backend, &cipher, Step::Rolling).await.unwrap();
    assert_eq!(applied.len(), migrations::MIGRATIONS.len());
    let stored = migrations::stored_version(backend.as_ref(), &cipher).await.unwrap();
    assert_eq!(stored.version, CURRENT_DATA_VERSION);
}

/// `migrate --contract --apply` run twice: the second finds everything
/// stamped and writes nothing.
#[tokio::test]
async fn the_contract_step_applies_every_pending_migration_once() {
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(dir.path());
    let cipher = cipher();

    let planned = migrations::plan(&backend, &cipher, Step::Contract).await.unwrap();
    assert_eq!(planned.len(), migrations::MIGRATIONS.len());
    let applied = migrations::run_pending(&backend, &cipher, Step::Contract)
        .await
        .unwrap();
    assert_eq!(applied.len(), migrations::MIGRATIONS.len());
    let stored = migrations::stored_version(backend.as_ref(), &cipher).await.unwrap();
    assert_eq!(stored.version, CURRENT_DATA_VERSION);
    assert_eq!(stored.applied.len(), migrations::MIGRATIONS.len());

    assert!(
        migrations::run_pending(&backend, &cipher, Step::Contract)
            .await
            .unwrap()
            .is_empty()
    );
    let again = migrations::stored_version(backend.as_ref(), &cipher).await.unwrap();
    assert_eq!(again.applied.len(), migrations::MIGRATIONS.len());
}

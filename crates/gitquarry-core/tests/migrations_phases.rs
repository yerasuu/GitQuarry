//! Expand and contract migrations: which ones a server applies at startup
//! while the previous release may still be serving, and which wait for
//! `gitquarry migrate --contract`.

use gitquarry_core::migrations::{self, Phase};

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

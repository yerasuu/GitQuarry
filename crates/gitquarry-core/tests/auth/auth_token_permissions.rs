//! The catalogue of token permissions, and the ones each stored scope name is
//! read as.

use gitquarry_core::auth::entities::{ApiGrant, ApiScope};
use gitquarry_core::auth::token_permissions::{CATALOGUE, CreateIn, Level, Place, Reach, Risk};
use std::collections::{BTreeMap, BTreeSet};

fn reach(scopes: &[ApiScope]) -> Reach {
    Reach::from(&ApiGrant {
        scopes: scopes.iter().copied().collect(),
        paths: BTreeMap::new(),
    })
}

/// Every permission `reach` holds, the ones another implies included.
fn held(reach: &Reach) -> BTreeSet<&'static str> {
    CATALOGUE
        .iter()
        .filter(|entry| reach.holds(entry.subject, entry.level))
        .map(|entry| entry.name)
        .collect()
}

#[test]
fn each_permission_has_one_name_that_says_its_level() {
    let names: BTreeSet<_> = CATALOGUE.iter().map(|entry| entry.name).collect();
    let permissions: BTreeSet<_> = CATALOGUE.iter().map(|entry| (entry.subject, entry.level)).collect();
    assert_eq!(names.len(), CATALOGUE.len());
    assert_eq!(permissions.len(), CATALOGUE.len());
    for entry in CATALOGUE {
        assert_eq!(entry.name.ends_with(":read"), entry.level == Level::Read, "{entry:?}");
        let administers = entry.subject.place() == Place::Instance;
        assert_eq!(entry.risk == Risk::Administration, administers, "{entry:?}");
    }
}

/// Whatever is missing here, the permissions of endpoints still to come among
/// them, is out of reach of a token made before permissions existed.
#[test]
fn each_stored_scope_is_read_as_these_permissions_and_no_other() {
    let read = ["contents:read", "merge_requests:read", "releases:read"];
    let write = ["contents:write", "merge_requests:write", "releases:write", "fork:write"];
    let account_read = ["profile:read", "tokens:read", "groups:read"];
    let account_write = ["profile:write", "tokens:write", "groups:write"];
    let admin_read = ["admin_users:read", "admin_groups:read", "admin_tokens:read"];
    let admin_write = ["admin_users:write", "admin_groups:write", "admin_tokens:write"];
    for (scope, permissions) in [
        (ApiScope::RepoRead, read.to_vec()),
        (ApiScope::RepoWrite, [&read[..], &write].concat()),
        (ApiScope::RepoMerge, [&read[..], &["merge:write"]].concat()),
        (
            ApiScope::RepoAdmin,
            [&read[..], &write, &["merge:write", "settings:write", "repo:create"]].concat(),
        ),
        (ApiScope::TrackerRead, vec!["issues:read"]),
        (ApiScope::TrackerWrite, vec!["issues:read", "issues:write"]),
        (ApiScope::PackagesRead, vec!["packages:read"]),
        (ApiScope::PackagesWrite, vec!["packages:read", "packages:write"]),
        (ApiScope::AccountRead, account_read.to_vec()),
        (ApiScope::AccountWrite, [account_read, account_write].concat()),
        (ApiScope::AdminRead, admin_read.to_vec()),
        (ApiScope::AdminWrite, [admin_read, admin_write].concat()),
    ] {
        let reach = reach(&[scope]);
        assert_eq!(held(&reach), permissions.into_iter().collect(), "{scope:?}");
        let made_repos = scope == ApiScope::RepoAdmin;
        assert_eq!(reach.create_in(), made_repos.then_some(CreateIn::Instance), "{scope:?}");
        assert_eq!(reach.adds_created(), made_repos, "{scope:?}");
    }
}

#[test]
fn several_scopes_are_read_as_all_of_their_permissions() {
    for first in ApiScope::ALL {
        for second in ApiScope::ALL {
            let both: BTreeSet<_> = &held(&reach(&[first])) | &held(&reach(&[second]));
            assert_eq!(held(&reach(&[first, second])), both, "{first:?} {second:?}");
        }
    }
    assert!(held(&reach(&[])).is_empty());
}

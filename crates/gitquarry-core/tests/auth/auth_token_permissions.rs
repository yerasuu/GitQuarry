//! The catalogue of token permissions, and the ones each stored scope name is
//! read as.

use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Group};
use gitquarry_core::auth::token_permissions::{
    CATALOGUE, CreateIn, Level, Permissions, Place, Reach, Risk, Subject, Within,
};
use gitquarry_core::storage::uid::Uid;
use std::collections::BTreeSet;

fn reach(scopes: &[ApiScope]) -> Reach {
    Reach::from(&ApiGrant {
        scopes: scopes.iter().copied().collect(),
        ..ApiGrant::default()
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
    let account_write = ["profile:write", "tokens:write"];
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
        (ApiScope::RepoCreate, vec!["repo:create"]),
        (ApiScope::TrackerRead, vec!["issues:read"]),
        (ApiScope::TrackerWrite, vec!["issues:read", "issues:write"]),
        (ApiScope::PackagesRead, vec!["packages:read"]),
        (ApiScope::PackagesWrite, vec!["packages:read", "packages:write"]),
        (ApiScope::AccountRead, account_read.to_vec()),
        (ApiScope::AccountWrite, [&account_read[..], &account_write].concat()),
        (ApiScope::AdminRead, admin_read.to_vec()),
        (ApiScope::AdminWrite, [admin_read, admin_write].concat()),
    ] {
        let reach = reach(&[scope]);
        assert_eq!(held(&reach), permissions.into_iter().collect(), "{scope:?}");
        let create_in = match scope {
            ApiScope::RepoAdmin => Some(&CreateIn::Instance),
            ApiScope::RepoCreate => Some(&CreateIn::Own),
            _ => None,
        };
        assert_eq!(reach.create_in(), create_in, "{scope:?}");
        assert_eq!(reach.adds_created(), scope == ApiScope::RepoAdmin, "{scope:?}");
    }
    let both = reach(&[ApiScope::RepoAdmin, ApiScope::RepoCreate]);
    assert_eq!((both.create_in(), both.adds_created()), (Some(&CreateIn::Own), true));
}

#[test]
fn an_edit_by_names_leaves_a_token_creating_repos_where_it_did() {
    let listed = CreateIn::Listed([Uid::new()].into());
    let held = |create_in: &CreateIn, adds_created| ApiGrant {
        permissions: [(Subject::RepoCreate, Level::Write)].into(),
        create_in: Some(create_in.clone()),
        adds_created,
        ..ApiGrant::default()
    };
    let named = |scopes: &[ApiScope]| Permissions::from(scopes.iter().copied().collect::<BTreeSet<_>>());
    let before = held(&listed, true);
    assert_eq!(before.names(), [ApiScope::RepoCreate].into());

    let kept = named(&[ApiScope::RepoCreate, ApiScope::RepoRead]).keeping_creation(&before);
    assert_eq!((kept.create_in, kept.adds_created), (Some(listed.clone()), true));
    let dropped = named(&[ApiScope::RepoRead]).keeping_creation(&before);
    assert_eq!((dropped.create_in, dropped.adds_created), (None, false));
    let anywhere = named(&[ApiScope::RepoAdmin]).keeping_creation(&before);
    assert_eq!(anywhere.create_in, Some(CreateIn::Instance));
    let given = named(&[ApiScope::RepoCreate]).keeping_creation(&held(&CreateIn::Instance, true));
    assert_eq!((given.create_in, given.adds_created), (Some(CreateIn::Own), false));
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

/// The names of `scopes` that say the same with none left over.
fn fewest(scopes: &BTreeSet<ApiScope>) -> BTreeSet<ApiScope> {
    let implied = |scope: ApiScope| scopes.iter().any(|&other| other != scope && other.implies(scope));
    scopes.iter().copied().filter(|&scope| !implied(scope)).collect()
}

/// Over every set of names there is: what a surface that speaks them shows of a
/// token translates back to that token, and to nothing it doesn't hold.
#[test]
fn a_translated_grant_is_named_by_what_it_came_from() {
    for bits in 1..1u32 << ApiScope::ALL.len() {
        let scopes: BTreeSet<_> = ApiScope::ALL
            .into_iter()
            .enumerate()
            .filter(|(at, _)| bits & (1 << at) != 0)
            .map(|(_, scope)| scope)
            .collect();
        let older = ApiGrant {
            scopes: scopes.clone(),
            ..ApiGrant::default()
        };
        let translated = older.translated().into_owned();
        assert!(!translated.is_older_form());
        assert_eq!(translated.names(), fewest(&scopes));
        assert_eq!(older.names(), fewest(&scopes));
        let named = ApiGrant {
            scopes: translated.names(),
            ..ApiGrant::default()
        };
        assert_eq!(*named.translated(), translated, "{scopes:?}");
        assert_eq!(
            held(&Reach::from(&translated)),
            held(&Reach::from(&older)),
            "{scopes:?}"
        );
    }
}

#[test]
fn a_permission_held_over_a_list_of_places_says_which_and_one_held_nowhere_is_none() {
    let everything = ApiGrant {
        permissions: CATALOGUE.iter().map(|entry| (entry.subject, Level::Write)).collect(),
        create_in: Some(CreateIn::Instance),
        packages_in: Some(Within::Own),
        groups: Some(Within::Own),
        ..ApiGrant::default()
    };
    let confined = [Subject::RepoCreate, Subject::Packages];
    let whole = Reach::from(&everything);
    assert!(confined.iter().all(|&subject| whole.holds(subject, Level::Write)));

    let some = Within::Listed(BTreeSet::from([Uid::new()]));
    let create_in = CreateIn::Listed(BTreeSet::from([Uid::new()]));
    let listed = ApiGrant {
        create_in: Some(create_in.clone()),
        packages_in: Some(some.clone()),
        groups: Some(some.clone()),
        ..everything.clone()
    };
    let nowhere = ApiGrant {
        create_in: None,
        packages_in: None,
        groups: None,
        ..everything
    };
    assert!(listed.names().contains(&ApiScope::PackagesWrite));
    for (reach, create_in, packages_in) in [
        (whole, Some(&CreateIn::Instance), Some(&Within::Own)),
        (Reach::from(&listed), Some(&create_in), Some(&some)),
        (Reach::from(&nowhere), None, None),
    ] {
        assert_eq!(reach.holds(Subject::Packages, Level::Write), packages_in.is_some());
        assert_eq!(reach.packages_in(), packages_in);
        assert_eq!(reach.holds(Subject::RepoCreate, Level::Write), create_in.is_some());
        assert_eq!(reach.create_in(), create_in);
        assert!(reach.holds(Subject::Contents, Level::Write));
    }
}

#[test]
fn a_permission_on_groups_is_over_those_listed_and_the_ones_inside_them() {
    let group = |name: &str| Group {
        uid: Uid::new(),
        name: name.to_string(),
        ..Group::default()
    };
    let (team, web, other) = (group("team"), group("team/web"), group("other"));
    let over = |groups: Option<Within>| {
        Reach::from(&ApiGrant {
            permissions: [(Subject::Groups, Level::Write)].into(),
            groups,
            ..ApiGrant::default()
        })
    };
    let listed = |group: &Group| over(Some(Within::Listed([group.uid.clone()].into())));
    let chains = [vec![team.clone()], vec![team.clone(), web.clone()], vec![other]];
    for (reach, expected) in [
        (over(Some(Within::Own)), [true, true, true]),
        (listed(&team), [true, true, false]),
        (listed(&web), [false, true, false]),
        (over(Some(Within::Listed(BTreeSet::new()))), [false, false, false]),
        (over(None), [false, false, false]),
    ] {
        assert_eq!(chains.each_ref().map(|chain| reach.is_over_group(chain)), expected);
    }
    assert!(!over(None).holds(Subject::Groups, Level::Read));
}

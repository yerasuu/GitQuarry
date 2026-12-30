//! Which groups and personal namespaces a token may be given, and what editing
//! it makes of them.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain::pat::{
    self, Edit, EditError, EditOutcome, GrantError, Lifetime, MAX_PLACES_PER_TOKEN, Selection, TokenRefusal, Widening,
};
use gitquarry_core::auth::entities::Permission::{Developer, Guest, Maintainer, Owner, Reporter};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, PersonalAccessToken};
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::account;
use gitquarry_test_support::namespaces::{group_of, move_repo, owned_repo, set_role};
use std::collections::{BTreeMap, BTreeSet};

type Ceilings<'a> = &'a [(&'a Uid, Permission)];

fn ceilings(of: Ceilings) -> BTreeMap<Uid, Permission> {
    of.iter().map(|(uid, ceiling)| ((*uid).clone(), *ceiling)).collect()
}

async fn made(
    ctx: &AppContext,
    owner: &Uid,
    repos: Ceilings<'_>,
    places: Ceilings<'_>,
    api: Option<ApiGrant>,
) -> anyhow::Result<PersonalAccessToken> {
    let selection = Selection {
        repos: ceilings(repos),
        namespaces: ceilings(places),
    };
    let made = pat::create_over(ctx, owner, "agent", selection, api, Lifetime::Default).await?;
    Ok(made.unwrap().0)
}

/// Writes repos and tokens, confined to `paths` of `repo`.
fn confined(repo: &Uid, paths: &[&str]) -> ApiGrant {
    let paths: BTreeSet<_> = paths.iter().map(|path| (*path).to_string()).collect();
    ApiGrant {
        scopes: BTreeSet::from([ApiScope::RepoWrite, ApiScope::AccountWrite]),
        paths: BTreeMap::from([(repo.clone(), paths)]),
        ..ApiGrant::default()
    }
}

fn to_places(places: Ceilings) -> Edit {
    Edit {
        namespaces: Some(ceilings(places)),
        ..Edit::default()
    }
}

async fn edit(ctx: &AppContext, token: &PersonalAccessToken, change: &Edit, widening: Widening<'_>) -> EditOutcome {
    pat::edit(ctx, &token.owner_uid, token.uid.as_str(), change, widening)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_token_is_only_given_places_of_its_owner() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = account(&ctx, "alice", None).await.uid;
    let bob = account(&ctx, "bob", None).await.uid;
    let team = group_of(&ctx, &alice, "team", None).await;
    let web = group_of(&ctx, &alice, "web", Some(&team)).await;
    set_role(&ctx, &web, "bob", Some("developer")).await;
    let gone = Uid::new();

    for places in [
        &[(&bob, Owner)][..],
        &[(&web.uid, Reporter)],
        &[(&bob, Reporter), (&web.uid, Reporter)],
    ] {
        let token = made(&ctx, &bob, &[], places, None).await.unwrap();
        assert_eq!(token.namespaces, ceilings(places));
        assert!(token.scopes.is_empty());
    }
    let many: Vec<Uid> = (0..=MAX_PLACES_PER_TOKEN).map(|_| Uid::new()).collect();
    let many: Vec<_> = many.iter().map(|uid| (uid, Reporter)).collect();
    let max = MAX_PLACES_PER_TOKEN;
    for (places, refused) in [
        (&[][..], GrantError::NoRepoScope),
        // Being in a group inside it is not being in it.
        (&[(&team.uid, Reporter)], GrantError::UnknownPlace),
        (&[(&alice, Reporter)], GrantError::UnknownPlace),
        (&[(&gone, Reporter)], GrantError::UnknownPlace),
        (&[(&bob, Guest)], GrantError::PlaceCeiling),
        (&many, GrantError::PlaceCount { max }),
    ] {
        let error = made(&ctx, &bob, &[], places, None).await.unwrap_err();
        assert_eq!(error.downcast_ref::<GrantError>(), Some(&refused), "{places:?}");
    }

    let raised = [(&team.uid, Reporter), (&web.uid, Developer)];
    made(&ctx, &alice, &[], &raised, None).await.unwrap();
    let lowered = [(&team.uid, Developer), (&web.uid, Reporter)];
    let error = made(&ctx, &alice, &[], &lowered, None).await.unwrap_err();
    assert_eq!(error.downcast_ref::<GrantError>(), Some(&GrantError::LowerInside));
}

#[tokio::test]
async fn a_path_list_does_not_go_with_the_place_its_repo_is_in() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = account(&ctx, "alice", None).await.uid;
    let team = group_of(&ctx, &alice, "team", None).await;
    let web = group_of(&ctx, &alice, "web", Some(&team)).await;
    let inside = owned_repo(&ctx, "team/web/app").await;
    let outside = owned_repo(&ctx, "alice/proj").await;
    let in_app = || Some(confined(&inside.uid, &["src"]));
    let app = &[(&inside.uid, Developer)][..];

    for place in [&team.uid, &web.uid] {
        let error = made(&ctx, &alice, app, &[(place, Reporter)], in_app())
            .await
            .unwrap_err();
        assert_eq!(error.downcast_ref::<GrantError>(), Some(&GrantError::PathRepoInPlace));
    }
    made(&ctx, &alice, app, &[(&alice, Reporter)], in_app()).await.unwrap();

    let elsewhere = Some(confined(&outside.uid, &["src"]));
    let repos = [(&outside.uid, Developer), (&inside.uid, Developer)];
    let token = made(&ctx, &alice, &repos, &[(&team.uid, Reporter)], elsewhere)
        .await
        .unwrap();
    let confine = Edit {
        paths: confined(&inside.uid, &["src"]).paths,
        ..Edit::default()
    };
    let refused = EditError::Grant(GrantError::PathRepoInPlace);
    let outcome = edit(&ctx, &token, &confine, Widening::Confirmed).await;
    assert!(
        matches!(&outcome, EditOutcome::Refused(e) if *e == refused),
        "{outcome:?}"
    );
    let own = to_places(&[(&team.uid, Reporter), (&alice, Reporter)]);
    let outcome = edit(&ctx, &token, &own, Widening::Confirmed).await;
    assert!(
        matches!(&outcome, EditOutcome::Refused(e) if *e == refused),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn giving_a_place_takes_confirming_and_taking_one_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = account(&ctx, "alice", None).await.uid;
    let bob = account(&ctx, "bob", None).await.uid;
    let team = group_of(&ctx, &alice, "team", None).await;
    let other = group_of(&ctx, &alice, "other", None).await;
    for group in [&team, &other] {
        set_role(&ctx, group, "bob", Some("developer")).await;
    }
    let token = made(&ctx, &bob, &[], &[(&bob, Owner)], None).await.unwrap();

    let both = to_places(&[(&bob, Owner), (&team.uid, Developer)]);
    let outcome = edit(&ctx, &token, &both, Widening::Refused).await;
    assert!(matches!(outcome, EditOutcome::Widens(_)), "{outcome:?}");
    let outcome = edit(&ctx, &token, &both, Widening::Confirmed).await;
    let EditOutcome::Edited(edited) = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(edited.changes(), [format!("namespace {}: none -> developer", team.uid)]);

    // A group its owner has left keeps no other from being taken.
    set_role(&ctx, &team, "bob", None).await;
    for less in [
        to_places(&[(&bob, Reporter), (&team.uid, Developer)]),
        to_places(&[(&bob, Reporter), (&team.uid, Reporter)]),
    ] {
        let outcome = edit(&ctx, &token, &less, Widening::Refused).await;
        assert!(matches!(outcome, EditOutcome::Edited(_)), "{outcome:?}");
    }
    let back = to_places(&[(&bob, Reporter), (&team.uid, Developer)]);
    let outcome = edit(&ctx, &token, &back, Widening::Confirmed).await;
    let unknown = EditError::Grant(GrantError::UnknownPlace);
    assert!(
        matches!(&outcome, EditOutcome::Refused(e) if *e == unknown),
        "{outcome:?}"
    );
    let none = edit(&ctx, &token, &to_places(&[]), Widening::Confirmed).await;
    let nowhere = EditError::Grant(GrantError::NoRepoScope);
    assert!(matches!(&none, EditOutcome::Refused(e) if *e == nowhere), "{none:?}");
}

#[tokio::test]
async fn a_token_gives_another_only_places_inside_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = account(&ctx, "alice", None).await.uid;
    let team = group_of(&ctx, &alice, "team", None).await;
    let web = group_of(&ctx, &alice, "web", Some(&team)).await;
    let other = group_of(&ctx, &alice, "other", None).await;
    let writes = || ApiGrant {
        scopes: BTreeSet::from([ApiScope::RepoWrite, ApiScope::AccountWrite]),
        ..ApiGrant::default()
    };
    let held = [(&web.uid, Reporter)];
    let target = made(&ctx, &alice, &[], &held, Some(writes())).await.unwrap();
    // Last, so that it lasts as long.
    let giver = made(&ctx, &alice, &[], &[(&team.uid, Developer)], Some(writes()))
        .await
        .unwrap();

    for (wider, refused) in [
        (&[(&web.uid, Maintainer)][..], TokenRefusal::Reach),
        (&[(&web.uid, Reporter), (&other.uid, Reporter)], TokenRefusal::Reach),
        (&[(&alice, Reporter)], TokenRefusal::Reach),
        (&[(&Uid::new(), Reporter)], TokenRefusal::Reach),
    ] {
        let outcome = edit(&ctx, &target, &to_places(wider), Widening::ByToken(&giver)).await;
        assert!(
            matches!(&outcome, EditOutcome::Denied(e) if *e == refused),
            "{wider:?}: {outcome:?}"
        );
    }
    for (by, places) in [
        (&target, &[(&web.uid, Developer)][..]),
        (&target, &[(&team.uid, Reporter)]),
    ] {
        let outcome = edit(&ctx, &target, &to_places(places), Widening::ByToken(by)).await;
        assert!(
            matches!(outcome, EditOutcome::Denied(TokenRefusal::Itself)),
            "{places:?}: {outcome:?}"
        );
    }
    let given = to_places(&[(&team.uid, Developer)]);
    let outcome = edit(&ctx, &target, &given, Widening::ByToken(&giver)).await;
    assert!(
        matches!(&outcome, EditOutcome::Edited(edited) if edited.widens()),
        "{outcome:?}"
    );
}

/// Without the entry that confines it, the place would open the whole repo, now or
/// once it is moved there.
#[tokio::test]
async fn a_token_confined_to_paths_gives_no_place_that_would_open_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = account(&ctx, "alice", None).await.uid;
    let team = group_of(&ctx, &alice, "team", None).await;
    let app = owned_repo(&ctx, "alice/app").await;
    let other = owned_repo(&ctx, "alice/other").await;
    let place = [(&team.uid, Reporter)];
    let grant = |paths: &[&str]| Some(confined(&app.uid, paths));
    let plain = ApiGrant {
        paths: BTreeMap::new(),
        ..confined(&app.uid, &[])
    };
    let repos = [(&app.uid, Developer), (&other.uid, Reporter)];
    let unconfined = made(&ctx, &alice, &[(&other.uid, Reporter)], &place, Some(plain))
        .await
        .unwrap();
    let narrower = made(&ctx, &alice, &repos[..1], &place, grant(&["src/api"]))
        .await
        .unwrap();
    // Last, so that it lasts as long.
    let giver = made(&ctx, &alice, &repos, &place, grant(&["src"])).await.unwrap();
    let without_app = Edit {
        repos: Some(ceilings(&[(&other.uid, Reporter)])),
        ..Edit::default()
    };
    let rename = Edit {
        label: Some("renamed".to_string()),
        ..Edit::default()
    };

    for moved in [false, true] {
        if moved {
            move_repo(&ctx, &app, "alice/app", "team/app").await;
        }
        let outcome = edit(&ctx, &giver, &without_app, Widening::ByToken(&giver)).await;
        assert!(
            matches!(outcome, EditOutcome::Denied(TokenRefusal::Itself)),
            "{moved}: {outcome:?}"
        );
        let outcome = edit(&ctx, &giver, &without_app, Widening::Refused).await;
        assert!(matches!(outcome, EditOutcome::Widens(_)), "{moved}: {outcome:?}");
        assert!(!pat::covers_with_groups(&ctx, &giver, &unconfined).await.unwrap());
        assert!(pat::covers_with_groups(&ctx, &giver, &narrower).await.unwrap());
        let outcome = edit(&ctx, &unconfined, &rename, Widening::ByToken(&giver)).await;
        assert!(
            matches!(outcome, EditOutcome::Denied(TokenRefusal::Uncovered)),
            "{moved}: {outcome:?}"
        );
    }

    // With no place left, nothing opens the rest.
    let nowhere = Edit {
        namespaces: Some(BTreeMap::new()),
        ..without_app
    };
    let outcome = edit(&ctx, &giver, &nowhere, Widening::ByToken(&giver)).await;
    assert!(matches!(outcome, EditOutcome::Edited(_)), "{outcome:?}");
}

#[tokio::test]
async fn the_paths_of_a_repo_moved_into_a_place_can_still_be_narrowed() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = account(&ctx, "alice", None).await.uid;
    let team = group_of(&ctx, &alice, "team", None).await;
    let app = owned_repo(&ctx, "alice/app").await;
    let place = [(&team.uid, Reporter)];
    let grant = Some(confined(&app.uid, &["src"]));
    let token = made(&ctx, &alice, &[(&app.uid, Developer)], &place, grant)
        .await
        .unwrap();
    move_repo(&ctx, &app, "alice/app", "team/app").await;
    let to_paths = |paths: &[&str]| Edit {
        paths: confined(&app.uid, paths).paths,
        ..Edit::default()
    };

    let outcome = edit(&ctx, &token, &to_paths(&["src/api"]), Widening::ByToken(&token)).await;
    assert!(matches!(outcome, EditOutcome::Edited(_)), "{outcome:?}");
    let outcome = edit(&ctx, &token, &to_paths(&["src"]), Widening::ByToken(&token)).await;
    assert!(
        matches!(outcome, EditOutcome::Denied(TokenRefusal::Itself)),
        "{outcome:?}"
    );
}

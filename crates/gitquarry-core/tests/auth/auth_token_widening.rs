//! What one token may give another or take from it through `domain::pat::edit`:
//! each condition once met and once not.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::group;
use gitquarry_core::auth::domain::pat::{
    self, Edit, EditError, EditOutcome, Edited, Lifetime, LifetimeError, Renewal, RenewalError, TokenRefusal, Widening,
};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Group, Permission, PersonalAccessToken};
use gitquarry_core::auth::token_permissions::{Level, Permissions, Subject, Within};
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::account;
use gitquarry_test_support::namespaces::group_of;
use s3db::Entity;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// What the token that gives holds in most of these tests.
const GIVER: &[ApiScope] = &[ApiScope::AccountWrite, ApiScope::RepoWrite];

struct Env {
    ctx: AppContext,
    alice: Uid,
    one: Uid,
    two: Uid,
}

impl Env {
    async fn new(root: &Path) -> Env {
        let ctx = gitquarry_test_support::ctx(root);
        let alice = account(&ctx, "alice", None).await.uid;
        Env {
            ctx,
            alice,
            one: Uid::new(),
            two: Uid::new(),
        }
    }

    /// alice's, as `change` leaves it, for 40 days if it gives and 30 if not.
    async fn token(
        &self,
        scopes: &[ApiScope],
        repos: &[(&Uid, Permission)],
        change: impl FnOnce(&mut PersonalAccessToken),
    ) -> PersonalAccessToken {
        let grant = ApiGrant {
            scopes: scopes.iter().copied().collect(),
            ..ApiGrant::default()
        };
        let days = if scopes.contains(&ApiScope::AccountWrite) {
            40
        } else {
            30
        };
        let lifetime = Lifetime::Days(days);
        let made = pat::create_api(&self.ctx, &self.alice, "agent", named(repos), grant, lifetime).await;
        self.rewrite(&made.unwrap().unwrap().0, change).await
    }

    /// The token as `change` leaves it, stored like that.
    async fn rewrite(
        &self,
        token: &PersonalAccessToken,
        change: impl FnOnce(&mut PersonalAccessToken),
    ) -> PersonalAccessToken {
        let backend = self.ctx.backend();
        let (stored, etag) = PersonalAccessToken::get(backend.as_ref(), &self.ctx.cipher, token.uid.as_str())
            .await
            .unwrap();
        let mut stored = stored.unwrap();
        change(&mut stored);
        let _ = stored
            .put(backend.as_ref(), &self.ctx.cipher, etag.as_deref())
            .await
            .unwrap();
        stored
    }

    async fn stored(&self, token: &PersonalAccessToken) -> PersonalAccessToken {
        access::get_pat(self.ctx.backend().as_ref(), &self.ctx.cipher, token.uid.as_str())
            .await
            .unwrap()
            .unwrap()
    }

    async fn edit(&self, by: &PersonalAccessToken, token: &PersonalAccessToken, change: &Edit) -> EditOutcome {
        let owner = &token.owner_uid;
        pat::edit(&self.ctx, owner, token.uid.as_str(), change, Widening::ByToken(by))
            .await
            .unwrap()
    }

    /// `by` gives `token` more: it lands, and was announced so.
    #[track_caller]
    fn given(&self, outcome: EditOutcome) -> Edited {
        match outcome {
            EditOutcome::Edited(edited) => {
                assert!(edited.widens(), "{edited:?}");
                *edited
            }
            other => panic!("not given: {other:?}"),
        }
    }

    /// `by` may not, and nothing is written.
    async fn denied(&self, by: &PersonalAccessToken, token: &PersonalAccessToken, change: &Edit) -> TokenRefusal {
        let before = self.stored(token).await;
        let outcome = self.edit(by, token, change).await;
        let EditOutcome::Denied(refusal) = outcome else {
            panic!("not denied: {outcome:?}")
        };
        let after = self.stored(token).await;
        assert_eq!(
            (&after.scopes, &after.api, &after.expires_at, &after.updated_at),
            (&before.scopes, &before.api, &before.expires_at, &before.updated_at)
        );
        refusal
    }

    async fn group(&self, segment: &str, parent: Option<&Group>) -> Group {
        let _ = group::create(&self.ctx, segment, None, self.alice.clone(), parent, Locale::DEFAULT)
            .await
            .unwrap()
            .unwrap();
        let name = parent.map_or_else(|| segment.to_string(), |parent| format!("{}/{segment}", parent.name));
        let (group, _) = access::get_group(self.ctx.backend().as_ref(), &self.ctx.cipher, &name)
            .await
            .unwrap();
        group.unwrap()
    }
}

fn named(repos: &[(&Uid, Permission)]) -> BTreeMap<Uid, Permission> {
    repos.iter().map(|(uid, ceiling)| ((*uid).clone(), *ceiling)).collect()
}

fn to_repos(repos: &[(&Uid, Permission)]) -> Edit {
    Edit {
        repos: Some(named(repos)),
        ..Edit::default()
    }
}

fn to_scopes(scopes: &[ApiScope]) -> Edit {
    Edit {
        permissions: Some(Permissions::from(scopes.iter().copied().collect::<BTreeSet<_>>())),
        ..Edit::default()
    }
}

fn for_days(days: u32) -> Edit {
    Edit {
        lifetime: Some(Lifetime::Days(days)),
        ..Edit::default()
    }
}

fn as_is(_: &mut PersonalAccessToken) {}

/// Condition 1.
#[tokio::test]
async fn only_a_token_that_edits_tokens_gives_more_and_only_to_its_owners() {
    use Permission::{Developer, Reporter};
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let bob = account(&env.ctx, "bob", None).await.uid;
    let raise = to_repos(&[(&env.one, Developer)]);
    let reads_repo = async || env.token(&[ApiScope::RepoRead], &[(&env.one, Reporter)], as_is).await;

    let giver = env.token(GIVER, &[(&env.one, Developer)], as_is).await;
    let given = env.given(env.edit(&giver, &reads_repo().await, &raise).await);
    assert_eq!(given.after.scopes[&env.one], Developer);

    let reads_tokens = [ApiScope::AccountRead, ApiScope::RepoWrite];
    for scopes in [&[ApiScope::RepoWrite][..], &reads_tokens] {
        let other = env.token(scopes, &[(&env.one, Developer)], as_is).await;
        let refusal = env.denied(&other, &reads_repo().await, &raise).await;
        assert_eq!(refusal, TokenRefusal::NoPermission, "{scopes:?}");
    }
    let bobs = env
        .rewrite(&reads_repo().await, |token| token.owner_uid = bob.clone())
        .await;
    assert_eq!(env.denied(&giver, &bobs, &raise).await, TokenRefusal::OtherOwner);
}

/// Condition 2: covering what the edit adds isn't enough.
#[tokio::test]
async fn a_token_gives_more_only_where_it_covers_all_the_other_is_left_with() {
    use Permission::{Developer, Reporter};
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let (one, two) = (&env.one, &env.two);
    let giver = env.token(GIVER, &[(two, Developer)], as_is).await;
    let target = env.token(&[ApiScope::RepoRead], &[(one, Reporter)], as_is).await;

    let both = to_repos(&[(one, Reporter), (two, Reporter)]);
    assert_eq!(env.denied(&giver, &target, &both).await, TokenRefusal::Reach);
    // Nor is covering what is left, where the edit takes what it doesn't have.
    let instead = to_repos(&[(two, Reporter)]);
    assert_eq!(env.denied(&giver, &target, &instead).await, TokenRefusal::Uncovered);
    let target = env.token(&[ApiScope::RepoRead], &[(two, Reporter)], as_is).await;

    let higher = to_repos(&[(two, Permission::Maintainer)]);
    assert_eq!(env.denied(&giver, &target, &higher).await, TokenRefusal::Reach);
    // `repo:merge` reads what `repo:write` writes, and merges besides.
    let merges = to_scopes(&[ApiScope::RepoMerge]);
    assert_eq!(env.denied(&giver, &target, &merges).await, TokenRefusal::Reach);
    let writes = to_scopes(&[ApiScope::RepoWrite]);
    env.given(env.edit(&giver, &target, &writes).await);
}

/// Condition 2, for a token confined to paths.
#[tokio::test]
async fn a_token_confined_to_paths_opens_no_others() {
    use Permission::Developer;
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let one = env.one.clone();
    let confine = |paths: &[&str]| {
        let paths: BTreeSet<_> = paths.iter().map(|path| (*path).to_string()).collect();
        BTreeMap::from([(one.clone(), paths)])
    };
    let giver = env
        .token(GIVER, &[(&one, Developer)], |token| {
            token.api.as_mut().unwrap().paths = confine(&["src"]);
        })
        .await;
    let target = env
        .token(&[ApiScope::RepoRead], &[(&one, Developer)], |token| {
            token.api.as_mut().unwrap().paths = confine(&["src/api"]);
        })
        .await;
    let open = |paths: &[&str]| Edit {
        paths: confine(paths),
        ..Edit::default()
    };

    env.given(env.edit(&giver, &target, &open(&["src/api", "src/web"])).await);
    for outside in [&["srcs"][..], &["src/api", "docs"], &[]] {
        assert_eq!(
            env.denied(&giver, &target, &open(outside)).await,
            TokenRefusal::Reach,
            "{outside:?}"
        );
    }
    let outcome = env.edit(&giver, &target, &open(&["src/../docs"])).await;
    assert!(
        matches!(outcome, EditOutcome::Refused(EditError::Path(_))),
        "{outcome:?}"
    );
}

/// Condition 3, over groups: the same one, or one it is inside.
#[tokio::test]
async fn a_group_covers_itself_and_those_inside_it_and_nothing_else() {
    use Permission::{Developer, Maintainer, Reporter};
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let team = env.group("team", None).await;
    let web = env.group("web", Some(&team)).await;
    let api = env.group("api", Some(&web)).await;
    let other = env.group("other", None).await;
    let over = async |scopes: &[ApiScope], group: &Uid, ceiling| {
        let namespaces = BTreeMap::from([(group.clone(), ceiling)]);
        env.token(scopes, &[(&env.one, Developer)], |token| token.namespaces = namespaces)
            .await
    };
    let raise = to_scopes(&[ApiScope::RepoWrite]);
    let gone = Uid::new();

    for (outer, most, inner, needs, covered) in [
        (&team.uid, Developer, &team.uid, Developer, true),
        (&team.uid, Developer, &web.uid, Developer, true),
        (&team.uid, Developer, &api.uid, Reporter, true),
        (&web.uid, Developer, &team.uid, Developer, false),
        (&other.uid, Developer, &web.uid, Reporter, false),
        (&team.uid, Reporter, &web.uid, Developer, false),
        (&team.uid, Developer, &team.uid, Maintainer, false),
        (&team.uid, Developer, &gone, Reporter, false),
        // Their personal namespaces are only ever the same one.
        (&env.alice, Developer, &env.alice, Developer, true),
        (&team.uid, Developer, &env.alice, Reporter, false),
    ] {
        let giver = over(GIVER, outer, most).await;
        let target = over(&[ApiScope::RepoRead], inner, needs).await;
        if covered {
            env.given(env.edit(&giver, &target, &raise).await);
        } else {
            assert_eq!(
                env.denied(&giver, &target, &raise).await,
                TokenRefusal::Reach,
                "{outer} {most:?} over {inner} {needs:?}"
            );
        }
        let covers = pat::covers_with_groups(&env.ctx, &giver, &env.stored(&target).await).await;
        assert_eq!(covers.unwrap(), covered);
    }

    // The closest one it names decides.
    let giver = over(GIVER, &team.uid, Developer).await;
    let giver = env
        .rewrite(&giver, |token| {
            token.namespaces.insert(web.uid.clone(), Reporter);
        })
        .await;
    let target = over(&[ApiScope::RepoRead], &api.uid, Developer).await;
    assert_eq!(env.denied(&giver, &target, &raise).await, TokenRefusal::Reach);
}

/// Condition 3, for the groups a token runs: the same, one inside it, or all.
#[tokio::test]
async fn a_token_gives_no_groups_to_run_but_its_own_and_those_inside_them() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let team = env.group("team", None).await;
    let web = env.group("web", Some(&team)).await;
    let api = env.group("api", Some(&web)).await;
    let other = env.group("other", None).await;
    let listed = |groups: &[&Group]| Within::Listed(groups.iter().map(|group| group.uid.clone()).collect());
    let running = |groups: Within| {
        let mut permissions = Permissions::from(BTreeSet::from([ApiScope::AccountWrite]));
        permissions.levels.insert(Subject::Groups, Level::Write);
        permissions.groups = Some(groups);
        permissions
    };
    let run = |groups| Edit {
        permissions: Some(running(groups)),
        ..Edit::default()
    };

    // `account:write` alone gives none, whatever groups its owner runs.
    let plain = env.token(&[ApiScope::AccountWrite], &[], as_is).await;
    let target = env.token(&[ApiScope::AccountRead], &[], as_is).await;
    assert_eq!(
        env.denied(&plain, &target, &run(listed(&[&team]))).await,
        TokenRefusal::Reach
    );

    for (outer, inner, covered) in [
        (Within::Own, Within::Own, true),
        (Within::Own, listed(&[&team]), true),
        (listed(&[&team]), listed(&[&team]), true),
        (listed(&[&team]), listed(&[&web, &api]), true),
        (listed(&[&web]), listed(&[&team]), false),
        (listed(&[&web]), listed(&[&api, &other]), false),
        (listed(&[&team]), Within::Own, false),
    ] {
        let held = running(outer.clone());
        let giver = env
            .token(&[ApiScope::AccountWrite], &[], |token| {
                let grant = token.api.as_mut().unwrap();
                grant.permissions = held.levels;
                grant.groups = held.groups;
            })
            .await;
        // Editing takes a giver that covers the target, and `account:read`
        // alone would read every group, which a listed giver does not.
        let target = env
            .token(&[ApiScope::AccountRead], &[], |token| {
                let held = Permissions::from(BTreeSet::from([ApiScope::AccountRead]));
                let grant = token.api.as_mut().unwrap();
                grant.permissions = held.levels;
                grant.permissions.remove(&Subject::Groups);
                grant.groups = None;
            })
            .await;
        if covered {
            env.given(env.edit(&giver, &target, &run(inner)).await);
        } else {
            let refusal = env.denied(&giver, &target, &run(inner.clone())).await;
            assert_eq!(refusal, TokenRefusal::Reach, "{outer:?} over {inner:?}");
        }
    }
}

/// Condition 3: the repo could leave the group, and only the other token would
/// keep it. It could join the group as well, which is no better the other way.
#[tokio::test]
async fn a_group_does_not_cover_a_repo_named_by_itself_nor_a_repo_its_group() {
    use Permission::{Developer, Owner};
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let team = env.group("team", None).await;
    let repo = gitquarry_core::domain::repo::create(
        &env.ctx,
        "team/app",
        None,
        None,
        None,
        gitquarry_core::storage::entities::Visibility::Private,
    )
    .await
    .unwrap()
    .unwrap()
    .uid;
    let over_team = BTreeMap::from([(team.uid.clone(), Owner)]);
    let by_group = env
        .token(GIVER, &[(&env.one, Developer)], |token| {
            token.namespaces.clone_from(&over_team)
        })
        .await;
    let target = env.token(&[ApiScope::RepoRead], &[(&env.one, Developer)], as_is).await;

    let with_app = to_repos(&[(&env.one, Developer), (&repo, Permission::Reporter)]);
    assert_eq!(env.denied(&by_group, &target, &with_app).await, TokenRefusal::Reach);

    let by_name = env
        .token(GIVER, &[(&env.one, Developer), (&repo, Developer)], as_is)
        .await;
    env.given(env.edit(&by_name, &target, &with_app).await);

    let over_group = env
        .token(&[ApiScope::RepoRead], &[(&env.one, Developer)], |token| {
            token.namespaces = over_team
        })
        .await;
    let raise = to_scopes(&[ApiScope::RepoWrite]);
    assert_eq!(env.denied(&by_name, &over_group, &raise).await, TokenRefusal::Reach);
}

/// Condition 3, for what is held over a list of places of its own.
#[tokio::test]
async fn a_permission_over_some_places_gives_it_over_no_others() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let here = group_of(&env.ctx, &env.alice, "here", None).await;
    let inside = group_of(&env.ctx, &env.alice, "inside", Some(&here)).await.uid;
    let there = group_of(&env.ctx, &env.alice, "there", None).await.uid;
    let here = here.uid;
    let packages = |within: Within| {
        let mut permissions = Permissions::from(BTreeSet::from([ApiScope::AccountWrite]));
        permissions.levels.insert(Subject::Packages, Level::Write);
        permissions.packages_in = Some(within);
        permissions
    };
    let listed = |uids: &[&Uid]| Within::Listed(uids.iter().map(|uid| (*uid).clone()).collect());
    let giver = env
        .token(&[ApiScope::AccountWrite], &[], |token| {
            let held = packages(listed(&[&here]));
            let grant = token.api.as_mut().unwrap();
            grant.permissions = held.levels;
            grant.packages_in = held.packages_in;
        })
        .await;
    let target = env.token(&[ApiScope::AccountRead], &[], as_is).await;
    let to = |within| Edit {
        permissions: Some(packages(within)),
        ..Edit::default()
    };

    for wider in [Within::Own, listed(&[&there]), listed(&[&here, &there])] {
        assert_eq!(env.denied(&giver, &target, &to(wider)).await, TokenRefusal::Reach);
    }
    // One inside another is part of it.
    env.given(env.edit(&giver, &target, &to(listed(&[&inside]))).await);
    env.given(env.edit(&giver, &target, &to(listed(&[&here]))).await);

    // Nor does it give what only a token told to has.
    let mut adds_created = packages(listed(&[&here]));
    adds_created.adds_created = true;
    let adds_created = Edit {
        permissions: Some(adds_created),
        ..Edit::default()
    };
    assert_eq!(env.denied(&giver, &target, &adds_created).await, TokenRefusal::Reach);
}

/// Condition 4. What the other then renews by itself counts too, or it would
/// carry on with all the first could do.
#[tokio::test]
async fn a_token_given_more_never_outlives_the_one_that_gave_it() {
    use Permission::{Developer, Reporter};
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let one = &env.one;
    let giver = env.token(GIVER, &[(one, Developer)], as_is).await;
    let until = giver.expires_at.clone().unwrap();
    let outlives = TokenRefusal::Outlives { until: until.clone() };
    let raise = |lifetime| Edit {
        lifetime,
        ..to_repos(&[(one, Developer)])
    };
    let target =
        async |change: fn(&mut PersonalAccessToken)| env.token(&[ApiScope::RepoRead], &[(one, Reporter)], change).await;

    // More time alone.
    let short = target(as_is).await;
    assert_eq!(env.denied(&giver, &short, &for_days(41)).await, outlives);
    let longer = env.given(env.edit(&giver, &short, &for_days(39)).await);
    assert_eq!(longer.after.renewable_until.as_ref(), Some(&until));
    let renewed = pat::renew(&env.ctx, &short.uid, Some(41)).await.unwrap();
    assert!(
        matches!(&renewed, Renewal::Refused(RenewalError::PastCut { .. })),
        "{renewed:?}"
    );

    // More reach for one that already lasts longer, or for ever.
    for expires_at in [None, Some("2999-01-01T00:00:00Z".to_string())] {
        let long = target(as_is).await;
        let long = env.rewrite(&long, |token| token.expires_at = expires_at).await;
        let refusal = env.edit(&giver, &long, &raise(None)).await;
        let past_max = matches!(
            &refusal,
            EditOutcome::Refused(EditError::Expiry(RenewalError::Lifetime(_)))
        );
        assert!(past_max, "{refusal:?}");
        assert_eq!(
            env.denied(&giver, &long, &raise(Some(Lifetime::Days(41)))).await,
            outlives
        );
        env.given(env.edit(&giver, &long, &raise(Some(Lifetime::Days(39)))).await);
    }

    let raised = target(as_is).await;
    let given = env.given(env.edit(&giver, &raised, &raise(None)).await);
    assert_eq!(given.after.renewable_until.as_ref(), Some(&until));
    let renewed = pat::renew(&env.ctx, &raised.uid, Some(41)).await.unwrap();
    assert!(
        matches!(&renewed, Renewal::Refused(RenewalError::PastCut { until: at }) if *at == until),
        "{renewed:?}"
    );
    pat::renew(&env.ctx, &raised.uid, None).await.unwrap();
    assert_eq!(env.stored(&raised).await.expires_at.as_ref(), Some(&until));

    // One that never expires bounds nobody.
    let forever = env.rewrite(&giver, |token| token.expires_at = None).await;
    let given = env.given(env.edit(&forever, &target(as_is).await, &for_days(60)).await);
    assert_eq!(given.after.renewable_until, None);
}

/// Condition 4, by what the permissions of the result are worth.
#[tokio::test]
async fn a_token_gives_another_no_longer_than_its_risk_allows() {
    use Permission::Owner;
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let one = &env.one;
    let giver = env
        .token(
            &[ApiScope::AccountWrite, ApiScope::RepoAdmin],
            &[(one, Owner)],
            |token| {
                token.expires_at = Some("2999-01-01T00:00:00Z".to_string());
            },
        )
        .await;
    let target = env.token(&[ApiScope::RepoRead], &[(one, Owner)], as_is).await;
    let run_it = |days| Edit {
        lifetime: Some(Lifetime::Days(days)),
        ..to_scopes(&[ApiScope::RepoAdmin])
    };

    let outcome = env.edit(&giver, &target, &run_it(91)).await;
    let risk = EditError::Expiry(RenewalError::Lifetime(LifetimeError::AboveRiskMax { max: 90 }));
    assert!(
        matches!(&outcome, EditOutcome::Refused(refused) if *refused == risk),
        "{outcome:?}"
    );
    // Not 90, which ends after the token's creation plus 90 once a second passes.
    env.given(env.edit(&giver, &target, &run_it(89)).await);
}

/// Its owner cut the other short: only they undo it.
#[tokio::test]
async fn no_token_takes_another_past_its_cut() {
    use Permission::Developer;
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let giver = env.token(GIVER, &[(&env.one, Developer)], as_is).await;
    let target = env.token(&[ApiScope::RepoRead], &[(&env.one, Developer)], as_is).await;
    let outcome = env.edit(&giver, &target, &for_days(10)).await;
    assert!(matches!(outcome, EditOutcome::Edited(_)), "{outcome:?}");
    let until = env.stored(&target).await.expires_at.unwrap();
    pat::renew(&env.ctx, &target.uid, Some(2)).await.unwrap();

    let refusal = env.denied(&giver, &target, &for_days(20)).await;
    assert_eq!(refusal, TokenRefusal::PastCut { until: until.clone() });
    // Up to it, and still held to it.
    let within = env.given(env.edit(&giver, &target, &for_days(9)).await);
    assert_eq!(within.after.renewable_until, Some(until));
}

/// Condition 5.
#[tokio::test]
async fn no_token_gives_more_to_one_of_the_other_kind_or_brings_one_back() {
    use Permission::{Developer, Reporter};
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let one = &env.one;
    let giver = env.token(GIVER, &[(one, Permission::Owner)], as_is).await;
    let git = pat::create(
        &env.ctx,
        &env.alice,
        "laptop",
        named(&[(one, Reporter)]),
        Lifetime::Days(5),
    )
    .await;
    let (git, _) = git.unwrap().unwrap();

    let raise = to_repos(&[(one, Developer)]);
    assert_eq!(env.denied(&giver, &git, &raise).await, TokenRefusal::GitToken);
    let outcome = env.edit(&giver, &git, &to_scopes(&[ApiScope::RepoRead])).await;
    assert!(
        matches!(outcome, EditOutcome::Refused(EditError::GitToken)),
        "{outcome:?}"
    );
    assert!(env.stored(&git).await.api.is_none());

    let expired = env
        .token(&[ApiScope::RepoRead], &[(one, Reporter)], |token| {
            token.expires_at = Some("2020-01-01T00:00:00Z".to_string());
        })
        .await;
    for change in [&raise, &for_days(5)] {
        let outcome = env.edit(&giver, &expired, change).await;
        assert!(
            matches!(outcome, EditOutcome::Refused(EditError::Expired)),
            "{outcome:?}"
        );
    }
}

/// Condition 6, also for a request that read the token before it was narrowed:
/// by what it read, it would only be given back what it has.
#[tokio::test]
async fn a_token_never_gives_itself_more() {
    use Permission::{Developer, Reporter};
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let one = &env.one;
    let read_before = env.token(GIVER, &[(one, Developer)], as_is).await;
    let itself = env
        .rewrite(&read_before, |token| {
            token.scopes = named(&[(one, Reporter)]);
        })
        .await;

    let back = to_repos(&[(one, Developer)]);
    for caller in [&itself, &read_before] {
        assert_eq!(env.denied(caller, &itself, &back).await, TokenRefusal::Itself);
        assert_eq!(env.denied(caller, &itself, &for_days(60)).await, TokenRefusal::Itself);
    }
    let less = Edit {
        label: Some("less".to_string()),
        ..for_days(3)
    };
    let outcome = env.edit(&itself, &itself, &less).await;
    assert!(
        matches!(&outcome, EditOutcome::Edited(edited) if !edited.widens()),
        "{outcome:?}"
    );
}

/// Taking from a token and renaming it need the permission and covering all it
/// has, but no expiry as late as its own.
#[tokio::test]
async fn a_token_takes_only_from_one_it_covers() {
    use Permission::{Developer, Owner, Reporter};
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let (one, two) = (&env.one, &env.two);
    let target = env
        .token(&[ApiScope::RepoWrite], &[(one, Developer), (two, Reporter)], |token| {
            token.expires_at = Some("2999-01-01T00:00:00Z".to_string());
        })
        .await;
    let rename = Edit {
        label: Some("mine".to_string()),
        ..Edit::default()
    };
    let less = [
        rename,
        for_days(3),
        to_repos(&[(one, Developer)]),
        to_scopes(&[ApiScope::RepoRead]),
    ];

    let reads = &[ApiScope::AccountWrite, ApiScope::RepoRead][..];
    let whole = &[(one, Developer), (two, Reporter)][..];
    for (scopes, repos) in [
        (&[ApiScope::AccountWrite][..], &[][..]),
        (GIVER, &[(one, Owner)]),
        (GIVER, &[(one, Reporter), (two, Reporter)]),
        (reads, whole),
    ] {
        let editor = env.token(scopes, repos, as_is).await;
        for change in &less {
            assert_eq!(
                env.denied(&editor, &target, change).await,
                TokenRefusal::Uncovered,
                "{scopes:?} {repos:?} {change:?}"
            );
        }
    }
    let no_permission = env.token(&[ApiScope::RepoWrite], whole, as_is).await;
    for change in &less {
        let refusal = env.denied(&no_permission, &target, change).await;
        assert_eq!(refusal, TokenRefusal::NoPermission, "{change:?}");
    }

    let editor = env.token(GIVER, whole, as_is).await;
    for change in &less {
        let outcome = env.edit(&editor, &target, change).await;
        assert!(
            matches!(&outcome, EditOutcome::Edited(edited) if edited.is_change() && !edited.widens()),
            "{change:?}: {outcome:?}"
        );
    }
}

/// A group covers the ones inside it to take from them as well.
#[tokio::test]
async fn a_token_takes_from_one_over_a_group_its_own_contains() {
    use Permission::{Developer, Reporter};
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let team = env.group("team", None).await;
    let web = env.group("web", Some(&team)).await;
    // Both name a repo as well: `check_grant` wants one for a repo scope.
    let over = async |scopes: &[ApiScope], group: &Uid, ceiling| {
        let namespaces = BTreeMap::from([(group.clone(), ceiling)]);
        env.token(scopes, &[(&env.one, Developer)], |token| token.namespaces = namespaces)
            .await
    };
    let less = to_scopes(&[ApiScope::RepoRead]);
    let target = over(&[ApiScope::RepoWrite], &web.uid, Developer).await;

    let lower = over(GIVER, &team.uid, Reporter).await;
    assert_eq!(env.denied(&lower, &target, &less).await, TokenRefusal::Uncovered);
    let editor = over(GIVER, &team.uid, Developer).await;
    let outcome = env.edit(&editor, &target, &less).await;
    assert!(matches!(outcome, EditOutcome::Edited(_)), "{outcome:?}");

    let above = over(&[ApiScope::RepoWrite], &team.uid, Developer).await;
    let inside = over(GIVER, &web.uid, Developer).await;
    assert_eq!(env.denied(&inside, &above, &less).await, TokenRefusal::Uncovered);
}

/// Whoever calls it: the token's own record decides, not what the caller checked.
#[tokio::test]
async fn a_token_renews_none_it_does_not_cover_nor_somebody_elses() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let bob = account(&env.ctx, "bob", None).await.uid;
    let (write, read) = (Permission::Developer, Permission::Reporter);
    let giver = env.token(GIVER, &[(&env.one, write)], |_| ()).await;
    let covered = env.token(&[ApiScope::RepoRead], &[(&env.one, read)], |_| ()).await;
    let wider = env.token(&[ApiScope::RepoRead], &[(&env.two, read)], |_| ()).await;
    let of_bob = env
        .token(&[ApiScope::RepoRead], &[(&env.one, read)], |token| {
            token.owner_uid = bob
        })
        .await;

    for token in [&wider, &of_bob] {
        let renewed = pat::renew_by_token(&env.ctx, &giver, &token.uid, Some(5))
            .await
            .unwrap();
        assert!(
            matches!(renewed, Renewal::Refused(RenewalError::Uncovered)),
            "{renewed:?}"
        );
        let preview = pat::preview_renewal(&env.ctx, Some(&giver), token.clone(), Some(5)).await;
        assert_eq!(preview.unwrap().unwrap_err(), RenewalError::Uncovered);
        assert_eq!(env.stored(token).await.expires_at, token.expires_at);
    }
    let renewed = pat::renew_by_token(&env.ctx, &giver, &covered.uid, Some(5))
        .await
        .unwrap();
    assert!(matches!(renewed, Renewal::Renewed { .. }), "{renewed:?}");
}

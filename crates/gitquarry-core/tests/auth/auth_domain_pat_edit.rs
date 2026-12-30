//! `domain::pat::edit`: what an edit changes of a stored token, which edits
//! count as giving it more, and the limits they are held to. The secret never
//! changes.

use gitquarry_core::api::limits::ApiLimits;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{
    self, DEFAULT_ADMIN_MAX_LIFETIME_DAYS, DEFAULT_SENSITIVE_MAX_LIFETIME_DAYS, Edit, EditError, EditOutcome, Edited,
    EditedBy, GrantError, Lifetime, LifetimeError, Renewal, RenewalError, Widening,
};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, PersonalAccessToken};
use gitquarry_core::auth::token_permissions::Permissions;
use gitquarry_core::config::ApiSection;
use gitquarry_core::storage::audit::{self, format_unix_secs};
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::account;
use s3db::Entity;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const DAY: u64 = 86400;

struct Env {
    ctx: AppContext,
    owner: Uid,
    /// Two repos; whether they exist is not for the domain to check.
    one: Uid,
    two: Uid,
}

impl Env {
    /// alice, under `[api] max_token_lifetime_days = max`.
    async fn new(root: &Path, max: u32) -> Env {
        let ctx = AppContext {
            api_limits: ApiLimits::new(&ApiSection {
                max_token_lifetime_days: Some(max),
                ..ApiSection::default()
            }),
            ..gitquarry_test_support::ctx(root)
        };
        let owner = account(&ctx, "alice", None).await.uid;
        Env {
            ctx,
            owner,
            one: Uid::new(),
            two: Uid::new(),
        }
    }

    /// `repo:write` over `one` as a developer, confined to `src`.
    async fn api(&self, lifetime: Lifetime) -> (PersonalAccessToken, String) {
        let grant = ApiGrant {
            scopes: BTreeSet::from([ApiScope::RepoWrite]),
            paths: BTreeMap::from([(self.one.clone(), paths(&["src"]))]),
            ..ApiGrant::default()
        };
        let repos = BTreeMap::from([(self.one.clone(), Permission::Developer)]);
        gitquarry_test_support::token_made_as_admin(&self.ctx, &self.owner, "agent", repos, grant, lifetime)
            .await
            .unwrap()
            .unwrap()
    }

    async fn git(&self, lifetime: Lifetime) -> (PersonalAccessToken, String) {
        let repos = BTreeMap::from([(self.one.clone(), Permission::Developer)]);
        pat::create(&self.ctx, &self.owner, "laptop", repos, lifetime)
            .await
            .unwrap()
            .unwrap()
    }

    async fn edit(&self, token: &PersonalAccessToken, change: &Edit, widening: Widening<'_>) -> EditOutcome {
        pat::edit(&self.ctx, &self.owner, token.uid.as_str(), change, widening)
            .await
            .unwrap()
    }

    async fn stored(&self, token: &PersonalAccessToken) -> PersonalAccessToken {
        access::get_pat(self.ctx.backend().as_ref(), &self.ctx.cipher, token.uid.as_str())
            .await
            .unwrap()
            .unwrap()
    }

    /// Writes the token back as `change` leaves it, as time or an older
    /// release would have.
    async fn rewrite(&self, token: &PersonalAccessToken, change: impl FnOnce(&mut PersonalAccessToken)) {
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
    }
}

fn paths(paths: &[&str]) -> BTreeSet<String> {
    paths.iter().map(|path| (*path).to_string()).collect()
}

fn in_days(days: u64) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    format_unix_secs(now + days * DAY)
}

fn above_risk_max(max: u32) -> EditError {
    EditError::Expiry(RenewalError::Lifetime(LifetimeError::AboveRiskMax { max }))
}

/// To the day: enough to tell 30 from 90.
#[track_caller]
fn expires_in(token: &PersonalAccessToken, days: u64) {
    let at = token.expires_at.as_deref().expect("the token expires");
    assert!(
        in_days(days - 1).as_str() < at && at <= in_days(days).as_str(),
        "{at} isn't {days} days out"
    );
}

#[track_caller]
fn edited(outcome: EditOutcome) -> Edited {
    match outcome {
        EditOutcome::Edited(edited) => *edited,
        other => panic!("not edited: {other:?}"),
    }
}

#[track_caller]
fn refused(outcome: EditOutcome) -> EditError {
    match outcome {
        EditOutcome::Refused(refused) => refused,
        other => panic!("not refused: {other:?}"),
    }
}

/// Each field alone, given less: it lands at once, the rest stays, and the
/// same secret opens the token as it is then.
#[tokio::test]
async fn each_field_is_narrowed_without_confirmation_and_the_secret_stays() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 365).await;
    let (token, secret) = env.api(Lifetime::Default).await;
    let one = &env.one;

    let changes = [
        Edit {
            label: Some("ci".to_string()),
            ..Edit::default()
        },
        Edit {
            permissions: Some(Permissions::from(BTreeSet::from([ApiScope::RepoRead]))),
            ..Edit::default()
        },
        Edit {
            repos: Some(BTreeMap::from([(one.clone(), Permission::Reporter)])),
            ..Edit::default()
        },
        Edit {
            paths: BTreeMap::from([(one.clone(), paths(&["src/api", "src/web"]))]),
            ..Edit::default()
        },
        Edit {
            lifetime: Some(Lifetime::Days(7)),
            ..Edit::default()
        },
    ];
    for change in &changes {
        let edited = edited(env.edit(&token, change, Widening::Refused).await);
        assert!(edited.is_change() && !edited.widens(), "{edited:?}");
        // Less time is also the most it can be renewed for.
        let expected = if change.lifetime.is_some() { 2 } else { 1 };
        assert_eq!(edited.changes().len(), expected, "{:?}", edited.changes());
    }

    let stored = access::resolve_by_secret(env.ctx.backend().as_ref(), &env.ctx.cipher, &secret)
        .await
        .unwrap()
        .expect("the same secret");
    assert_eq!(stored.uid, token.uid);
    assert_eq!(stored.token_hash, token.token_hash);
    assert_eq!(stored.created_at, token.created_at);
    assert_eq!(stored.label, "ci");
    assert_eq!(stored.scopes[one], Permission::Reporter);
    let grant = stored.api.as_ref().unwrap();
    assert_eq!(grant.names(), BTreeSet::from([ApiScope::RepoRead]));
    assert_eq!(grant.paths[one], paths(&["src/api", "src/web"]));
    expires_in(&stored, 7);
}

/// Each way of giving a token more is held back until it is confirmed.
#[tokio::test]
async fn giving_a_token_more_of_anything_needs_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 365).await;
    let (one, two) = (&env.one, &env.two);
    let repos = |repos: &[(&Uid, Permission)]| {
        let repos = repos.iter().map(|(uid, ceiling)| ((*uid).clone(), *ceiling));
        Some(repos.collect::<BTreeMap<_, _>>())
    };
    let changes = [
        Edit {
            permissions: Some(Permissions::from(BTreeSet::from([
                ApiScope::RepoWrite,
                ApiScope::TrackerRead,
            ]))),
            ..Edit::default()
        },
        // Wider in one way and narrower in another is still wider.
        Edit {
            permissions: Some(Permissions::from(BTreeSet::from([ApiScope::RepoMerge]))),
            ..Edit::default()
        },
        Edit {
            repos: repos(&[(one, Permission::Developer), (two, Permission::Reporter)]),
            ..Edit::default()
        },
        Edit {
            repos: repos(&[(one, Permission::Maintainer)]),
            ..Edit::default()
        },
        // Not under `src`, though it starts the same.
        Edit {
            paths: BTreeMap::from([(one.clone(), paths(&["src/api", "srcs"]))]),
            ..Edit::default()
        },
        // The whole repo.
        Edit {
            paths: BTreeMap::from([(one.clone(), BTreeSet::new())]),
            ..Edit::default()
        },
        Edit {
            lifetime: Some(Lifetime::Days(200)),
            ..Edit::default()
        },
    ];
    for change in &changes {
        let (token, _) = env.api(Lifetime::Default).await;
        let outcome = env.edit(&token, change, Widening::Refused).await;
        assert!(matches!(outcome, EditOutcome::Widens(_)), "{change:?}: {outcome:?}");
        let stored = env.stored(&token).await;
        assert_eq!(
            (&stored.scopes, &stored.api, &stored.expires_at),
            (&token.scopes, &token.api, &token.expires_at),
            "{change:?}"
        );

        let edited = edited(env.edit(&token, change, Widening::Confirmed).await);
        assert!(edited.widens(), "{change:?}");
        let stored = env.stored(&token).await;
        assert_eq!(
            (&stored.scopes, &stored.api, &stored.expires_at),
            (&edited.after.scopes, &edited.after.api, &edited.after.expires_at)
        );
    }
}

/// A repo listed again keeps the paths it is confined to, so changing the
/// list can't open one in full by leaving something out.
#[tokio::test]
async fn a_repo_kept_in_a_new_list_keeps_its_paths_and_one_left_out_loses_them() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 365).await;
    let (token, _) = env.api(Lifetime::Default).await;
    let list = |uid: &Uid, ceiling| Edit {
        repos: Some(BTreeMap::from([(uid.clone(), ceiling)])),
        ..Edit::default()
    };

    let kept = edited(
        env.edit(&token, &list(&env.one, Permission::Reporter), Widening::Refused)
            .await,
    );
    assert_eq!(kept.after.api.unwrap().paths[&env.one], paths(&["src"]));

    let swapped = edited(
        env.edit(&token, &list(&env.two, Permission::Reporter), Widening::Confirmed)
            .await,
    );
    assert!(swapped.after.api.unwrap().paths.is_empty());
}

#[tokio::test]
async fn an_edit_is_held_to_what_a_new_token_may_cover() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 365).await;
    let (api, _) = env.api(Lifetime::Default).await;
    let (git, _) = env.git(Lifetime::Default).await;
    let none = || Some(BTreeMap::new());

    let label = Edit {
        label: Some("  ".to_string()),
        ..Edit::default()
    };
    let refusal = refused(env.edit(&api, &label, Widening::Confirmed).await);
    assert!(matches!(refusal, EditError::Label(_)), "{refusal:?}");
    let no_scope = Edit {
        permissions: Some(Permissions::default()),
        ..Edit::default()
    };
    let refusal = refused(env.edit(&api, &no_scope, Widening::Confirmed).await);
    assert_eq!(refusal, EditError::Grant(GrantError::NoApiScope));
    let no_repo = Edit {
        repos: none(),
        ..Edit::default()
    };
    let refusal = refused(env.edit(&api, &no_repo, Widening::Confirmed).await);
    assert_eq!(refusal, EditError::Grant(GrantError::NoRepoForScope));
    let refusal = refused(env.edit(&git, &no_repo, Widening::Confirmed).await);
    assert_eq!(refusal, EditError::Grant(GrantError::NoRepoScope));
    let stray_path = Edit {
        paths: BTreeMap::from([(env.two.clone(), paths(&["docs"]))]),
        ..Edit::default()
    };
    let refusal = refused(env.edit(&api, &stray_path, Widening::Confirmed).await);
    assert_eq!(refusal, EditError::Grant(GrantError::PathRepoNotNamed));
    let climbing = Edit {
        paths: BTreeMap::from([(env.one.clone(), paths(&["src/../.."]))]),
        ..Edit::default()
    };
    let refusal = refused(env.edit(&api, &climbing, Widening::Confirmed).await);
    assert!(matches!(refusal, EditError::Path(_)), "{refusal:?}");

    // A git token stays one.
    let scopes = Edit {
        permissions: Some(Permissions::from(BTreeSet::from([ApiScope::RepoRead]))),
        ..Edit::default()
    };
    let confined = Edit {
        paths: BTreeMap::from([(env.one.clone(), paths(&["src"]))]),
        ..Edit::default()
    };
    for change in [&scopes, &confined] {
        let refusal = refused(env.edit(&git, change, Widening::Confirmed).await);
        assert_eq!(refusal, EditError::GitToken);
    }
    assert!(env.stored(&git).await.api.is_none());
}

/// Whoever confirms: no edit writes a token that opens nothing any more.
#[tokio::test]
async fn an_expired_a_revoked_and_somebody_elses_token_are_never_written() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 365).await;
    let bob = account(&env.ctx, "bob", None).await.uid;
    let change = Edit {
        label: Some("back".to_string()),
        lifetime: Some(Lifetime::Days(30)),
        ..Edit::default()
    };

    let (expired, secret) = env.api(Lifetime::Default).await;
    env.rewrite(&expired, |token| {
        token.expires_at = Some("2020-01-01T00:00:00Z".to_string());
    })
    .await;
    let refusal = refused(env.edit(&expired, &change, Widening::Confirmed).await);
    assert_eq!(refusal, EditError::Expired);
    let backend = env.ctx.backend();
    let resolved = access::resolve_by_secret(backend.as_ref(), &env.ctx.cipher, &secret).await;
    assert!(resolved.unwrap().is_none());

    let (revoked, _) = env.api(Lifetime::Default).await;
    pat::revoke(&env.ctx, &env.owner, revoked.uid.as_str(), false)
        .await
        .unwrap();
    let outcome = env.edit(&revoked, &change, Widening::Confirmed).await;
    assert!(matches!(outcome, EditOutcome::Gone), "{outcome:?}");
    let left = access::get_pat(backend.as_ref(), &env.ctx.cipher, revoked.uid.as_str()).await;
    assert!(left.unwrap().is_none());

    let (alices, _) = env.api(Lifetime::Default).await;
    let outcome = pat::edit(&env.ctx, &bob, alices.uid.as_str(), &change, Widening::Confirmed)
        .await
        .unwrap();
    assert!(matches!(outcome, EditOutcome::Gone), "{outcome:?}");
    assert_eq!(env.stored(&alices).await.label, "agent");
}

#[tokio::test]
async fn a_later_expiry_stops_at_the_creation_plus_the_maximum() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 60).await;
    let (token, _) = env.git(Lifetime::Days(10)).await;
    env.rewrite(&token, |token| token.created_at = in_days(0)).await;
    let lasting = |lifetime| Edit {
        lifetime: Some(lifetime),
        ..Edit::default()
    };

    let above = refused(
        env.edit(&token, &lasting(Lifetime::Days(61)), Widening::Confirmed)
            .await,
    );
    let above_max = LifetimeError::AboveMax { requested: 61, max: 60 };
    assert_eq!(above, EditError::Expiry(RenewalError::Lifetime(above_max)));
    let never = refused(
        env.edit(&token, &lasting(Lifetime::NoExpiry), Widening::Confirmed)
            .await,
    );
    let must_expire = LifetimeError::ExpiryRequired { max: 60 };
    assert_eq!(never, EditError::Expiry(RenewalError::Lifetime(must_expire)));

    let created = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() - 50 * DAY;
    env.rewrite(&token, |token| token.created_at = format_unix_secs(created))
        .await;
    let past_cap = refused(
        env.edit(&token, &lasting(Lifetime::Days(20)), Widening::Confirmed)
            .await,
    );
    let cap = format_unix_secs(created + 60 * DAY);
    assert_eq!(past_cap, EditError::Expiry(RenewalError::PastCap { cap, max: 60 }));

    // Sooner is never past anything, even for a token with no cap to measure.
    env.rewrite(&token, |token| {
        token.created_at = String::new();
        token.expires_at = None;
    })
    .await;
    let sooner = edited(env.edit(&token, &lasting(Lifetime::Days(20)), Widening::Refused).await);
    expires_in(&sooner.after, 20);
}

/// A token stored before there was a maximum never expires; one made now with
/// the same access would.
#[tokio::test]
async fn a_token_without_an_expiry_needs_one_to_get_more_access() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 60).await;
    let (token, _) = env.git(Lifetime::Default).await;
    env.rewrite(&token, |token| token.expires_at = None).await;
    let raise = |lifetime| Edit {
        repos: Some(BTreeMap::from([(env.one.clone(), Permission::Owner)])),
        lifetime,
        ..Edit::default()
    };

    let refusal = refused(env.edit(&token, &raise(None), Widening::Confirmed).await);
    let must_expire = LifetimeError::ExpiryRequired { max: 60 };
    assert_eq!(refusal, EditError::Expiry(RenewalError::Lifetime(must_expire)));
    let raised = edited(
        env.edit(&token, &raise(Some(Lifetime::Days(30))), Widening::Confirmed)
            .await,
    );
    expires_in(&raised.after, 30);

    // Its label and less access need nothing.
    env.rewrite(&token, |token| token.expires_at = None).await;
    let narrower = Edit {
        label: Some("old".to_string()),
        repos: Some(BTreeMap::from([(env.one.clone(), Permission::Reporter)])),
        ..Edit::default()
    };
    let narrowed = edited(env.edit(&token, &narrower, Widening::Refused).await);
    assert_eq!(narrowed.after.expires_at, None);
}

#[tokio::test]
async fn a_token_that_becomes_an_admin_one_gets_the_lifetime_of_a_new_one() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 365).await;
    gitquarry_test_support::set_admin(&env.ctx, "alice", true).await;
    let administer = |lifetime| Edit {
        permissions: Some(Permissions::from(BTreeSet::from([
            ApiScope::RepoWrite,
            ApiScope::AdminRead,
        ]))),
        lifetime,
        ..Edit::default()
    };
    let default = u64::from(DEFAULT_ADMIN_MAX_LIFETIME_DAYS);

    for (had, asked, gets) in [(90, None, default), (7, None, 7), (90, Some(Lifetime::Days(12)), 12)] {
        let (token, _) = env.api(Lifetime::Days(had)).await;
        let edited = edited(env.edit(&token, &administer(asked), Widening::Confirmed).await);
        expires_in(&edited.after, gets);
        assert_eq!(env.stored(&token).await.expires_at, edited.after.expires_at);
    }

    let too_long = above_risk_max(DEFAULT_ADMIN_MAX_LIFETIME_DAYS);
    let (token, _) = env.api(Lifetime::Days(90)).await;
    let refusal = refused(
        env.edit(&token, &administer(Some(Lifetime::Days(60))), Widening::Confirmed)
            .await,
    );
    assert_eq!(refusal, too_long);

    // One that already administers is not extended past them either, and one
    // made to last longer is only cut short to within them.
    let lasts = |days| Edit {
        lifetime: Some(Lifetime::Days(days)),
        ..Edit::default()
    };
    edited(env.edit(&token, &administer(None), Widening::Confirmed).await);
    let refusal = refused(env.edit(&token, &lasts(31), Widening::Confirmed).await);
    assert_eq!(refusal, too_long);
    env.rewrite(&token, |token| token.expires_at = Some(in_days(300))).await;
    let refusal = refused(env.edit(&token, &lasts(100), Widening::Refused).await);
    assert_eq!(refusal, too_long);
    expires_in(&env.stored(&token).await, 300);
    let shorter = edited(env.edit(&token, &lasts(30), Widening::Refused).await);
    expires_in(&shorter.after, 30);
}

/// By itself it only goes back up to where the edit left it. Whoever confirms
/// who they are takes it further, and then it renews as any other.
#[tokio::test]
async fn a_cut_holds_until_someone_who_confirmed_goes_past_it() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 365).await;
    let lasting = |days| Edit {
        lifetime: Some(Lifetime::Days(days)),
        ..Edit::default()
    };
    for (token, _) in [env.api(Lifetime::Default).await, env.git(Lifetime::Default).await] {
        let cut = edited(env.edit(&token, &lasting(20), Widening::Refused).await).after;
        assert_eq!(cut.renewable_until, cut.expires_at);

        let past = pat::renew(&env.ctx, &token.uid, Some(21)).await.unwrap();
        let until = cut.expires_at.clone().unwrap();
        assert!(
            matches!(&past, Renewal::Refused(RenewalError::PastCut { until: at }) if *at == until),
            "{past:?}"
        );
        let renewed = pat::renew(&env.ctx, &token.uid, Some(5)).await.unwrap();
        assert!(matches!(renewed, Renewal::Renewed { .. }), "{renewed:?}");
        expires_in(&env.stored(&token).await, 5);
        // The default stops at the cut.
        let renewed = pat::renew(&env.ctx, &token.uid, None).await.unwrap();
        assert!(matches!(renewed, Renewal::Renewed { .. }), "{renewed:?}");
        assert_eq!(env.stored(&token).await.expires_at, cut.expires_at);

        // Neither another field nor time short of the cut lifts it.
        let _ = pat::renew(&env.ctx, &token.uid, Some(5)).await.unwrap();
        let within = Edit {
            label: Some("still cut".to_string()),
            ..lasting(10)
        };
        let within = edited(env.edit(&token, &within, Widening::Confirmed).await);
        assert!(within.widens());
        assert_eq!(within.after.renewable_until, cut.expires_at);

        let lifted = edited(env.edit(&token, &lasting(40), Widening::Confirmed).await);
        assert_eq!(lifted.after.renewable_until, None);
        let renewed = pat::renew(&env.ctx, &token.uid, Some(60)).await.unwrap();
        assert!(matches!(renewed, Renewal::Renewed { .. }), "{renewed:?}");
    }
}

/// The time taken off a token for what it is given isn't its owner's cut.
#[tokio::test]
async fn only_a_lifetime_somebody_chose_is_a_cut() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 365).await;
    gitquarry_test_support::set_admin(&env.ctx, "alice", true).await;
    let (token, _) = env.api(Lifetime::Default).await;
    let administer = Edit {
        permissions: Some(Permissions::from(BTreeSet::from([
            ApiScope::RepoWrite,
            ApiScope::AdminRead,
        ]))),
        ..Edit::default()
    };

    let edited = edited(env.edit(&token, &administer, Widening::Confirmed).await);

    assert!(edited.after.expires_at < token.expires_at);
    assert_eq!(edited.after.renewable_until, None);
}

/// `settings:write` is worth more than `contents:write` to whoever takes the
/// secret, so the edit that gives it leaves less time, and none gives more.
#[tokio::test]
async fn a_token_that_gains_a_sensitive_permission_is_held_to_its_maximum() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 365).await;
    let max = DEFAULT_SENSITIVE_MAX_LIFETIME_DAYS;
    let change = |scope, lifetime| Edit {
        permissions: Some(Permissions::from(BTreeSet::from([scope]))),
        lifetime,
        ..Edit::default()
    };
    let run_it = |lifetime| change(ApiScope::RepoAdmin, lifetime);

    for (had, asked, gets) in [
        (200, None, u64::from(max)),
        (12, None, 12),
        (200, Some(max), u64::from(max)),
    ] {
        let (token, _) = env.api(Lifetime::Days(had)).await;
        let change = run_it(asked.map(Lifetime::Days));
        expires_in(
            &edited(env.edit(&token, &change, Widening::Confirmed).await).after,
            gets,
        );
    }
    let (token, _) = env.api(Lifetime::Days(200)).await;
    let too_long = run_it(Some(Lifetime::Days(max + 1)));
    let refusal = refused(env.edit(&token, &too_long, Widening::Confirmed).await);
    assert_eq!(refusal, above_risk_max(max));

    // One that had it for longer already keeps its time until it gets more.
    env.rewrite(&token, |token| {
        token.api = Some(Permissions::from(BTreeSet::from([ApiScope::RepoAdmin])).into());
    })
    .await;
    let renamed = Edit {
        label: Some("still 200 days".to_string()),
        ..Edit::default()
    };
    expires_in(&edited(env.edit(&token, &renamed, Widening::Refused).await).after, 200);
    let another_repo = Edit {
        repos: Some(BTreeMap::from([
            (env.one.clone(), Permission::Developer),
            (env.two.clone(), Permission::Reporter),
        ])),
        ..Edit::default()
    };
    let given = edited(env.edit(&token, &another_repo, Widening::Confirmed).await);
    expires_in(&given.after, u64::from(max));

    // Nothing of the kind for the rest.
    let (token, _) = env.api(Lifetime::Days(200)).await;
    let merges = change(ApiScope::RepoMerge, Some(Lifetime::Days(300)));
    expires_in(&edited(env.edit(&token, &merges, Widening::Confirmed).await).after, 300);
}

#[tokio::test]
async fn an_edit_stamps_the_token_only_when_it_changes_something() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 365).await;
    let (token, _) = env.api(Lifetime::Default).await;
    let rename = |label: &str| Edit {
        label: Some(label.to_string()),
        ..Edit::default()
    };

    edited(env.edit(&token, &rename(&token.label), Widening::Refused).await);
    assert_eq!(env.stored(&token).await.updated_at, None);
    edited(env.edit(&token, &rename("another"), Widening::Refused).await);
    assert!(env.stored(&token).await.updated_at.is_some());
}

#[tokio::test]
async fn the_audit_holds_every_field_before_and_after_and_no_hash() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path(), 365).await;
    let (token, secret) = env.api(Lifetime::Default).await;
    let change = Edit {
        label: Some("ci".to_string()),
        repos: Some(BTreeMap::from([(env.two.clone(), Permission::Reporter)])),
        namespaces: None,
        permissions: Some(Permissions::from(BTreeSet::from([ApiScope::RepoRead]))),
        paths: BTreeMap::new(),
        lifetime: Some(Lifetime::Days(7)),
    };
    let edited = edited(env.edit(&token, &change, Widening::Confirmed).await);

    pat::record_edited(&env.ctx, "alice", &edited, EditedBy::Password).await;
    let trail = audit::list_recent(&env.ctx.backend(), &env.ctx.cipher).await.unwrap();
    let detail = trail[0].detail.as_deref().unwrap();
    let expiry = |token: &PersonalAccessToken| token.expires_at.clone().unwrap();
    for part in [
        format!("token={} owner={} widened=true by=password", token.uid, env.owner),
        r#"label: "agent" -> "ci""#.to_string(),
        "scopes: repo:write -> repo:read".to_string(),
        format!(r#"repo {}: developer in {{"src"}} -> none"#, env.one),
        format!("repo {}: none -> reporter", env.two),
        format!("expires_at: {} -> {}", expiry(&token), expiry(&edited.after)),
    ] {
        assert!(detail.contains(&part), "no {part:?} in {detail}");
    }
    assert!(!detail.contains(&token.token_hash) && !detail.contains(&secret));

    let again = env.edit(&token, &Edit::default(), Widening::Refused).await;
    let EditOutcome::Edited(again) = again else {
        panic!("{again:?}")
    };
    assert!(!again.is_change());
}

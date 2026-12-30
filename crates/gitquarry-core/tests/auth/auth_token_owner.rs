//! What a token isn't given whoever makes or edits it, by what its owner is or for
//! doing nothing, and what one that has it already may still do.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Edit, EditError, EditOutcome, GrantError, Lifetime, Widening};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, PersonalAccessToken};
use gitquarry_core::auth::token_permissions::{CATALOGUE, Level, Permissions, Place, Subject};
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::{account, namespaces::owned_repo, set_admin};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

struct Env {
    ctx: AppContext,
    alice: Uid,
    app: Uid,
}

type Made = anyhow::Result<Option<(PersonalAccessToken, String)>>;

impl Env {
    async fn new(dir: &Path) -> Env {
        let ctx = gitquarry_test_support::ctx(dir);
        let alice = account(&ctx, "alice", None).await.uid;
        let app = owned_repo(&ctx, "alice/app").await.uid;
        Env { ctx, alice, app }
    }

    fn named(&self, ceiling: Permission) -> BTreeMap<Uid, Permission> {
        BTreeMap::from([(self.app.clone(), ceiling)])
    }

    async fn make(&self, grant: impl Into<ApiGrant>, ceiling: Permission) -> Made {
        let repos = self.named(ceiling);
        pat::create_api(&self.ctx, &self.alice, "agent", repos, grant.into(), Lifetime::Default).await
    }

    /// Edits it as its owner does on the web, having confirmed who they are.
    async fn edit(&self, token: &Uid, edit: Edit) -> Result<(), EditError> {
        let edited = pat::edit(&self.ctx, &self.alice, token.as_str(), &edit, Widening::Confirmed).await;
        match edited.unwrap() {
            EditOutcome::Edited(_) => Ok(()),
            EditOutcome::Refused(refused) => Err(refused),
            _ => panic!("neither edited nor refused"),
        }
    }

    async fn stored(&self, token: &Uid) -> PersonalAccessToken {
        access::get_pat(self.ctx.backend().as_ref(), &self.ctx.cipher, token.as_str())
            .await
            .unwrap()
            .unwrap()
    }
}

fn why(made: Made) -> GrantError {
    made.expect_err("it is made").downcast().unwrap()
}

fn older(scope: ApiScope) -> ApiGrant {
    ApiGrant {
        scopes: BTreeSet::from([scope]),
        ..ApiGrant::default()
    }
}

fn also(subject: Subject, level: Level) -> Permissions {
    Permissions {
        levels: BTreeMap::from([(Subject::Contents, Level::Read), (subject, level)]),
        ..Permissions::default()
    }
}

/// Such a token would start to work, unseen, the day its owner was made an admin.
#[tokio::test]
async fn only_the_token_of_an_instance_admin_gets_permissions_over_the_instance() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let owner = Permission::Owner;
    for entry in CATALOGUE
        .iter()
        .filter(|entry| entry.subject.place() == Place::Instance)
    {
        let refused = why(env.make(also(entry.subject, entry.level), owner).await);
        assert!(
            matches!(refused, GrantError::OwnerNotAdmin),
            "{}: {refused}",
            entry.name
        );
    }
    for scope in [ApiScope::AdminRead, ApiScope::AdminWrite] {
        let refused = why(env.make(older(scope), owner).await);
        assert!(matches!(refused, GrantError::OwnerNotAdmin), "{scope:?}: {refused}");
    }
    let to = |subject, level| Edit {
        permissions: Some(also(subject, level)),
        ..Edit::default()
    };
    let (plain, _) = env.make(older(ApiScope::RepoRead), owner).await.unwrap().unwrap();
    let refused = env.edit(&plain.uid, to(Subject::AdminTokens, Level::Read)).await;
    assert!(matches!(refused, Err(EditError::Grant(GrantError::OwnerNotAdmin))));

    set_admin(&env.ctx, "alice", true).await;
    let made = env.make(also(Subject::AdminUsers, Level::Read), owner).await;
    let (held, _) = made.unwrap().unwrap();
    set_admin(&env.ctx, "alice", false).await;
    // One made while they were an admin gets no more, and keeps or loses what it has.
    for (subject, level) in [(Subject::AdminUsers, Level::Write), (Subject::AdminGroups, Level::Read)] {
        let refused = env.edit(&held.uid, to(subject, level)).await;
        assert!(matches!(refused, Err(EditError::Grant(GrantError::OwnerNotAdmin))));
    }
    let label = Edit {
        label: Some("renamed".to_string()),
        ..to(Subject::AdminUsers, Level::Read)
    };
    env.edit(&held.uid, label).await.unwrap();
    assert!(env.stored(&held.uid).await.api.unwrap().administers_instance());
    env.edit(&held.uid, to(Subject::Issues, Level::Read)).await.unwrap();
    assert!(!env.stored(&held.uid).await.api.unwrap().administers_instance());
}

/// Naming a repo as `guest` opened nothing there, and read as if it did.
#[tokio::test]
async fn no_token_gets_a_repo_as_guest_and_one_that_has_it_keeps_it() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let guest = Permission::Guest;
    let refused = why(env.make(older(ApiScope::RepoRead), guest).await);
    assert!(matches!(refused, GrantError::RepoCeiling), "{refused}");
    let git = pat::create(&env.ctx, &env.alice, "git", env.named(guest), Lifetime::Default).await;
    let refused = why(git);
    assert!(matches!(refused, GrantError::RepoCeiling), "{refused}");

    let made = env.make(older(ApiScope::RepoRead), Permission::Reporter).await;
    let (token, _) = made.unwrap().unwrap();
    let to_guest = || Edit {
        label: Some("renamed".to_string()),
        repos: Some(env.named(guest)),
        ..Edit::default()
    };
    let refused = env.edit(&token.uid, to_guest()).await;
    assert!(matches!(refused, Err(EditError::Grant(GrantError::RepoCeiling))));

    let backend = env.ctx.backend();
    gitquarry_test_support::stored_as_guest(backend.as_ref(), &env.ctx.cipher, &token.uid, &env.app).await;
    env.edit(&token.uid, to_guest()).await.unwrap();
    let kept = env.stored(&token.uid).await;
    assert_eq!((kept.label.as_str(), kept.scopes), ("renamed", env.named(guest)));
}

//! What a token isn't given whoever makes or edits it, by what its owner is or for
//! doing nothing, and what one that has it already may still do.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Edit, EditError, EditOutcome, GrantError, Lifetime, Renewal, Widening};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, PersonalAccessToken};
use gitquarry_core::auth::token_permissions::{CATALOGUE, CreateIn, Level, Permissions, Place, Subject};
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::{account, namespaces::owned_repo, set_admin, stored_by_names};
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

/// Permissions over the instance get no more time, and `instance` creation that
/// was asked for by itself stays on the token only until it is taken off.
#[tokio::test]
async fn an_edit_for_a_demoted_admin_gives_admin_permissions_no_time_and_keeps_no_instance_creation() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let owner = Permission::Owner;
    let anywhere = |create_in| Permissions {
        create_in: Some(create_in),
        ..also(Subject::RepoCreate, Level::Write)
    };
    set_admin(&env.ctx, "alice", true).await;
    let made = env.make(also(Subject::AdminUsers, Level::Read), owner).await;
    let (administers, _) = made.unwrap().unwrap();
    let made = env.make(anywhere(CreateIn::Instance), owner).await;
    let (creates, _) = made.unwrap().unwrap();
    set_admin(&env.ctx, "alice", false).await;

    let lasting = |days| Edit {
        lifetime: Some(Lifetime::Days(days)),
        ..Edit::default()
    };
    env.edit(&administers.uid, lasting(1)).await.unwrap();
    let refused = env.edit(&administers.uid, lasting(20)).await;
    assert!(matches!(refused, Err(EditError::Grant(GrantError::OwnerNotAdmin))));

    let rename = || Edit {
        label: Some("renamed".to_string()),
        ..Edit::default()
    };
    let refused = env.edit(&creates.uid, rename()).await;
    assert!(matches!(refused, Err(EditError::Grant(GrantError::OwnerNotAdmin))));
    assert_eq!(env.stored(&creates.uid).await.label, "agent");
    let to_own = Edit {
        permissions: Some(anywhere(CreateIn::Own)),
        ..rename()
    };
    env.edit(&creates.uid, to_own).await.unwrap();
    let renewed = pat::renew(&env.ctx, &creates.uid, None).await.unwrap();
    assert!(matches!(renewed, Renewal::Renewed { .. }), "{renewed:?}");
}

/// Asked for by itself it is refused, and `repo:admin`, which says it for anybody,
/// comes without it.
#[tokio::test]
async fn only_the_token_of_an_instance_admin_is_made_to_create_repos_anywhere() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let anywhere = || Permissions {
        create_in: Some(CreateIn::Instance),
        ..also(Subject::RepoCreate, Level::Write)
    };
    let refused = why(env.make(anywhere(), Permission::Owner).await);
    assert!(matches!(refused, GrantError::OwnerNotAdmin), "{refused}");
    let held = async || {
        let made = env.make(older(ApiScope::RepoAdmin), Permission::Owner).await;
        env.stored(&made.unwrap().unwrap().0.uid).await.api.unwrap()
    };
    let mut expected = older(ApiScope::RepoAdmin).translated().into_owned();
    expected.create_in = None;
    expected.permissions.remove(&Subject::RepoCreate);
    assert_eq!(held().await, expected);

    set_admin(&env.ctx, "alice", true).await;
    env.make(anywhere(), Permission::Owner).await.unwrap().unwrap();
    assert_eq!(held().await, older(ApiScope::RepoAdmin).translated().into_owned());
}

/// Releases up to 0.8.0 let `repo:admin` say `instance` for anybody, so an edit
/// takes it off.
#[tokio::test]
async fn an_edit_of_an_ordinary_repo_admin_token_takes_only_its_creation_off() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let made = env.make(older(ApiScope::RepoAdmin), Permission::Owner).await;
    let (token, _) = made.unwrap().unwrap();
    let backend = env.ctx.backend();
    stored_by_names(backend.as_ref(), &env.ctx.cipher, &token.uid, &[ApiScope::RepoAdmin]).await;
    let mut expected = env.stored(&token.uid).await.api.unwrap().translated().into_owned();
    expected.create_in = None;
    expected.permissions.remove(&Subject::RepoCreate);

    let rename = Edit {
        label: Some("renamed".to_string()),
        ..Edit::default()
    };
    env.edit(&token.uid, rename).await.unwrap();
    assert_eq!(env.stored(&token.uid).await.api.unwrap(), expected);
}

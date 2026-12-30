//! The form an API token is stored in: by permissions once this release makes
//! or edits it, and as 0.8.0 left it for as long as nothing does, so that the
//! bucket still opens there.

use axum::extract::FromRequestParts;
use axum::http::{Request, header};
use gitquarry_core::api::auth::ApiPrincipal;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Edit, EditOutcome, Lifetime, Renewal, Widening};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, PersonalAccessToken};
use gitquarry_core::auth::token_permissions::{Level, Permissions, Subject, Within};
use gitquarry_core::migrations::{self, TOKEN_READER_FLOOR};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, get_json};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::namespaces::group_of;
use gitquarry_test_support::{account, stored_by_names, stored_running_groups};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, OnceLock};

struct Env {
    ctx: Arc<AppContext>,
    owner: Uid,
    repo: Uid,
}

impl Env {
    async fn new(root: &Path) -> Env {
        let ctx = Arc::new(gitquarry_test_support::ctx(root));
        let owner = account(&ctx, "alice", None).await.uid;
        Env {
            ctx,
            owner,
            repo: Uid::new(),
        }
    }

    fn repos(&self) -> BTreeMap<Uid, Permission> {
        BTreeMap::from([(self.repo.clone(), Permission::Owner)])
    }

    async fn api(&self, ctx: &AppContext, scopes: &[ApiScope]) -> (Uid, String) {
        let grant = ApiGrant {
            scopes: scopes.iter().copied().collect(),
            paths: BTreeMap::from([(self.repo.clone(), BTreeSet::from(["src".to_string()]))]),
            ..ApiGrant::default()
        };
        let made = gitquarry_test_support::token_made_as_admin(
            ctx,
            &self.owner,
            "agent",
            self.repos(),
            grant,
            Lifetime::Default,
        )
        .await;
        let (token, secret) = made.unwrap().unwrap();
        (token.uid, secret)
    }

    /// A token in a bucket only 0.8.0 has written to.
    async fn older(&self, scopes: &[ApiScope]) -> (Uid, String) {
        let (uid, secret) = self.api(&self.ctx, scopes).await;
        let backend = self.ctx.backend();
        stored_by_names(backend.as_ref(), &self.ctx.cipher, &uid, scopes).await;
        let _ = backend.delete(".conf/data-version.json").await.unwrap();
        (uid, secret)
    }

    async fn stored(&self, uid: &Uid) -> PersonalAccessToken {
        access::get_pat(self.ctx.backend().as_ref(), &self.ctx.cipher, uid.as_str())
            .await
            .unwrap()
            .unwrap()
    }

    /// The record as it is in the bucket, whatever this release reads in it.
    async fn record(&self, uid: &Uid) -> Value {
        let key = format!(".conf/pat/{uid}.json");
        let (record, etag) = get_json(self.ctx.backend().as_ref(), &key, &self.ctx.cipher)
            .await
            .unwrap();
        assert!(etag.is_some(), "{key}");
        record
    }

    async fn floor(&self) -> u32 {
        floor(self.ctx.backend().as_ref(), &self.ctx).await
    }

    async fn edit(&self, ctx: &AppContext, uid: &Uid, change: &Edit) {
        let ended = pat::edit(ctx, &self.owner, uid.as_str(), change, Widening::Refused).await;
        assert!(matches!(ended.unwrap(), EditOutcome::Edited(_)));
    }

    /// This instance over a bucket where the floor is noted right before the
    /// first write `call` finds under `key`.
    fn watched(&self, root: &Path, call: Before, key: String) -> (AppContext, Arc<OnceLock<u32>>) {
        let seen = Arc::new(OnceLock::new());
        let note = {
            let (ctx, seen) = (Arc::clone(&self.ctx), Arc::clone(&seen));
            async move { seen.set(floor(ctx.backend().as_ref(), &ctx).await).unwrap() }
        };
        let ctx = AppContext {
            backend: Arc::new(Interrupted::new(self.ctx.backend(), call, key, note)),
            cipher: Arc::clone(&self.ctx.cipher),
            ..gitquarry_test_support::ctx(&root.join("watched"))
        };
        (ctx, seen)
    }
}

async fn floor(backend: &dyn Backend, ctx: &AppContext) -> u32 {
    migrations::stored_version(backend, &ctx.cipher)
        .await
        .unwrap()
        .min_reader
}

fn rename(label: &str) -> Edit {
    Edit {
        label: Some(label.to_string()),
        ..Edit::default()
    }
}

/// Pins what is stored: every name in it is what later releases read.
#[tokio::test]
async fn a_new_token_is_stored_by_permissions_with_the_names_left_empty() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;

    let (uid, _) = env.api(&env.ctx, &[ApiScope::RepoAdmin, ApiScope::PackagesRead]).await;

    let expected = json!({
        "scopes": [],
        "permissions": {
            "contents": "write",
            "merge_requests": "write",
            "merge": "write",
            "releases": "write",
            "fork": "write",
            "settings": "write",
            "repo_create": "write",
            "packages": "read",
        },
        "paths": { env.repo.as_str(): ["src"] },
        "create_in": "instance",
        "packages_in": "own",
        "adds_created": true,
    });
    assert_eq!(env.record(&uid).await["api"], expected);
}

#[tokio::test]
async fn groups_are_stored_under_a_name_of_their_own() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let team = group_of(&env.ctx, &env.owner, "team", None).await.uid;
    let grant = ApiGrant {
        permissions: BTreeMap::from([(Subject::Groups, Level::Write)]),
        groups: Some(Within::Listed([team.clone()].into())),
        ..ApiGrant::default()
    };
    let made = pat::create_api(
        &env.ctx,
        &env.owner,
        "agent",
        BTreeMap::new(),
        grant.clone(),
        Lifetime::Default,
    );
    let (token, _) = made.await.unwrap().unwrap();

    let expected = json!({
        "scopes": [],
        "permissions": { "groups": "write" },
        "groups_in": { "listed": [team.as_str()] },
    });
    assert_eq!(env.record(&token.uid).await["api"], expected);
    assert_eq!(env.stored(&token.uid).await.api, Some(grant));
}

/// Builds between 0.8.0 and 0.9.0 gave `groups:write` to whoever asked for
/// `account:write`, and to nobody else (#1342).
#[tokio::test]
async fn a_token_stored_running_groups_only_reads_them() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let (uid, _) = env.api(&env.ctx, &[ApiScope::AccountWrite]).await;
    stored_running_groups(env.ctx.backend().as_ref(), &env.ctx.cipher, &uid).await;
    let account_write = ApiGrant {
        scopes: [ApiScope::AccountWrite].into(),
        ..ApiGrant::default()
    };
    let account_write = account_write.translated().into_owned();
    assert_eq!(account_write.permissions[&Subject::Groups], Level::Read);
    assert_eq!(account_write.permissions[&Subject::Tokens], Level::Write);

    assert_eq!(env.stored(&uid).await.api, Some(account_write.clone()));

    env.edit(&env.ctx, &uid, &rename("renamed")).await;

    let record = &env.record(&uid).await["api"];
    assert_eq!(record["permissions"]["groups"], "read");
    assert_eq!(record["groups_in"], "own");
    assert_eq!(record.get("groups"), None);
    assert_eq!(env.stored(&uid).await.api, Some(account_write));
}

#[tokio::test]
async fn the_floor_is_raised_before_a_token_is_made() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let (watched, seen) = env.watched(dir.path(), Before::PutUnder, ".conf/pat/".to_string());
    assert_eq!(env.floor().await, 0);

    env.api(&watched, &[ApiScope::RepoRead]).await;

    assert_eq!(seen.get(), Some(&TOKEN_READER_FLOOR));
}

#[tokio::test]
async fn the_floor_is_raised_before_an_older_token_is_edited() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let (uid, _) = env.older(&[ApiScope::RepoWrite]).await;
    let reach = env.stored(&uid).await.api.unwrap().translated().into_owned();
    let (watched, seen) = env.watched(dir.path(), Before::Put, format!(".conf/pat/{uid}.json"));
    assert_eq!(env.floor().await, 0);

    env.edit(&watched, &uid, &rename("renamed")).await;

    assert_eq!(seen.get(), Some(&TOKEN_READER_FLOOR));
    let stored = env.stored(&uid).await;
    assert_eq!(stored.label, "renamed");
    assert_eq!(stored.api.unwrap(), reach);
}

/// The bucket refuses the floor, so nothing 0.8.0 would spoil is stored.
#[tokio::test]
async fn no_token_is_made_or_edited_where_the_floor_cant_be_raised() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let (uid, _) = env.older(&[ApiScope::RepoWrite]).await;
    let before = env.record(&uid).await;
    let backend = env.ctx.backend();
    let garbage = b"not sealed".to_vec();
    let _ = backend.put_cas(".conf/data-version.json", garbage, None).await.unwrap();

    let grant = ApiGrant {
        scopes: BTreeSet::from([ApiScope::RepoRead]),
        ..ApiGrant::default()
    };
    let made = pat::create_api(&env.ctx, &env.owner, "x", env.repos(), grant, Lifetime::Default).await;
    let edited = pat::edit(&env.ctx, &env.owner, uid.as_str(), &rename("x"), Widening::Refused).await;

    assert!(made.is_err() && edited.is_err());
    assert_eq!(env.record(&uid).await, before);
    let owned = access::list_tokens_for_owner(backend.as_ref(), &env.ctx.cipher, &env.owner).await;
    assert_eq!(owned.unwrap().len(), 1);
}

#[tokio::test]
async fn using_an_older_token_keeps_its_form_and_the_way_back() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let (uid, secret) = env.older(&[ApiScope::RepoWrite, ApiScope::TrackerRead]).await;
    let mut before = env.record(&uid).await;
    assert_eq!(
        before["api"],
        json!({ "scopes": ["repo:write", "tracker:read"], "paths": { env.repo.as_str(): ["src"] } })
    );
    assert_eq!(before.get("namespaces"), None);

    let (mut parts, ()) = Request::get("/_api/v1/whoami")
        .header(header::AUTHORIZATION, format!("Bearer {secret}"))
        .body(())
        .unwrap()
        .into_parts();
    ApiPrincipal::from_request_parts(&mut parts, &env.ctx).await.unwrap();

    let after = env.record(&uid).await;
    assert!(after["last_used_at"].is_string());
    before["last_used_at"] = after["last_used_at"].clone();
    assert_eq!(after, before);
    assert_eq!(env.floor().await, 0);
}

#[tokio::test]
async fn renewing_an_older_token_keeps_its_form() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let (uid, _) = env.older(&[ApiScope::RepoWrite]).await;
    let before = env.record(&uid).await;

    let renewed = pat::renew(&env.ctx, &uid, Some(7)).await.unwrap();

    assert!(matches!(renewed, Renewal::Renewed { .. }), "{renewed:?}");
    let after = env.record(&uid).await;
    assert_ne!(after["expires_at"], before["expires_at"]);
    assert_eq!(after["api"], before["api"]);
    assert_eq!(env.floor().await, 0);
}

/// Another token's renewal leaves a cut that 0.8.0 would drop.
#[tokio::test]
async fn the_floor_is_raised_before_another_token_renews_an_older_one() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let (uid, _) = env.older(&[ApiScope::RepoWrite]).await;
    let (caller, _) = env.older(&[ApiScope::RepoWrite]).await;
    let caller = env.stored(&caller).await;
    let (watched, seen) = env.watched(dir.path(), Before::Put, format!(".conf/pat/{uid}.json"));
    assert_eq!(env.floor().await, 0);

    let renewed = pat::renew_by_token(&watched, &caller, &uid, Some(7)).await.unwrap();

    assert!(matches!(renewed, Renewal::Renewed { .. }), "{renewed:?}");
    assert_eq!(seen.get(), Some(&TOKEN_READER_FLOOR));
    let record = env.record(&uid).await;
    assert_eq!(record["renewable_until"].as_str(), caller.expires_at.as_deref());
}

#[tokio::test]
async fn an_edit_that_changes_nothing_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let scopes = [ApiScope::RepoRead, ApiScope::RepoWrite];
    let (uid, _) = env.older(&scopes).await;
    let before = env.record(&uid).await;

    let same = Edit {
        permissions: Some(Permissions::from(BTreeSet::from([ApiScope::RepoWrite]))),
        ..rename("agent")
    };
    env.edit(&env.ctx, &uid, &same).await;

    assert_eq!(env.record(&uid).await, before);
    assert_eq!(env.floor().await, 0);
}

/// Its record is the one 0.8.0 writes, so it costs nobody the way back.
#[tokio::test]
async fn a_git_token_leaves_the_floor_alone() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let made = pat::create(&env.ctx, &env.owner, "laptop", env.repos(), Lifetime::Default).await;
    let uid = made.unwrap().unwrap().0.uid;
    env.edit(&env.ctx, &uid, &rename("desktop")).await;

    let record = env.record(&uid).await;
    assert_eq!(record["label"], "desktop");
    assert!(
        record.get("api").is_none() && record.get("namespaces").is_none(),
        "{record}"
    );
    assert_eq!(env.floor().await, 0);
}

/// 0.8.0 would drop the cut the first time the token is used there.
#[tokio::test]
async fn the_floor_is_raised_before_a_git_token_is_cut_short() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let made = pat::create(&env.ctx, &env.owner, "laptop", env.repos(), Lifetime::Default).await;
    let uid = made.unwrap().unwrap().0.uid;
    let (watched, seen) = env.watched(dir.path(), Before::Put, format!(".conf/pat/{uid}.json"));
    assert_eq!(env.floor().await, 0);

    let sooner = Edit {
        lifetime: Some(Lifetime::Days(7)),
        ..Edit::default()
    };
    env.edit(&watched, &uid, &sooner).await;

    assert_eq!(seen.get(), Some(&TOKEN_READER_FLOOR));
    let record = env.record(&uid).await;
    assert!(record["renewable_until"].is_string(), "{record}");
    assert_eq!(record["renewable_until"], record["expires_at"]);
}

/// Whichever of the two is in the older form, and whichever way it is compared.
#[tokio::test]
async fn an_older_token_covers_what_the_same_one_made_now_does() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let mut pairs = Vec::new();
    for scope in ApiScope::ALL {
        let (now, _) = env.api(&env.ctx, &[scope]).await;
        let (older, _) = env.older(&[scope]).await;
        pairs.push((scope, env.stored(&now).await, env.stored(&older).await));
    }
    for (outer, outer_now, outer_older) in &pairs {
        for (inner, inner_now, inner_older) in &pairs {
            for outer_token in [outer_now, outer_older] {
                for inner_token in [inner_now, inner_older] {
                    let covers = pat::covers(outer_token, inner_token);
                    assert_eq!(covers, outer.implies(*inner), "{outer:?} {inner:?}");
                }
            }
        }
    }
}

/// A place the token reaches counts as much as what it does there.
#[tokio::test]
async fn a_token_over_fewer_places_covers_none_over_more() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let (uid, _) = env.api(&env.ctx, &[ApiScope::RepoWrite]).await;
    let narrow = env.stored(&uid).await;
    let mut wide = narrow.clone();
    wide.namespaces = BTreeMap::from([(Uid::new(), Permission::Reporter)]);

    assert!(pat::covers(&wide, &narrow));
    assert!(!pat::covers(&narrow, &wide));
}

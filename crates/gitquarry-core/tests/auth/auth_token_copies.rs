//! What earlier versions left archived of a revoked token's index entries (#1514):
//! only the copies of tokens that are known to have been revoked are purged.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain::pat::{self, ArchivedTraces, Edit, EditOutcome, TokenKind};
use gitquarry_core::auth::entities::{Permission, PersonalAccessToken};
use gitquarry_core::auth::federation_token::revoke_stored_tokens_of;
use gitquarry_core::backup::replica_mark;
use gitquarry_core::storage::token_audit::{self, TokenEvent};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, audit, list_all_keys, put_json};
use gitquarry_test_support::undeletable::{Undeletable, refusing_deletes};
use gitquarry_test_support::{account, git_tokens, namespaces::owned_repo};
use s3db::{Cas, Collection, Entity};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

struct Env {
    ctx: AppContext,
    alice: Uid,
    app: Uid,
}

fn index(kind: &str, scope: &Uid) -> Collection {
    Collection::new_owned(format!(".conf/index/{kind}/{scope}")).without_history()
}

/// The `Idempotency-Key` of each event archived of the trail of `token`.
pub(crate) async fn archived_requests(ctx: &AppContext, token: &Uid) -> Vec<String> {
    let (backend, trail) = (ctx.latest_backend(), index("pat-audit", token));
    let mut requests = Vec::new();
    for name in trail.list_deleted_names(backend.as_ref()).await.unwrap() {
        for version in trail.list_versions(backend.as_ref(), &name).await.unwrap() {
            let event = trail.get_version::<TokenEvent>(backend.as_ref(), &ctx.cipher, &name, &version);
            requests.extend(event.await.unwrap().unwrap().request_id);
        }
    }
    requests
}

impl Env {
    async fn new(dir: &Path) -> Env {
        let ctx = gitquarry_test_support::ctx(dir);
        let alice = account(&ctx, "alice", None).await.uid;
        let app = owned_repo(&ctx, "alice/app").await.uid;
        Env { ctx, alice, app }
    }

    fn backend(&self) -> &dyn Backend {
        self.ctx.backend.as_ref()
    }

    /// Stores the entry `name` of `index` if it isn't there, and deletes it as
    /// earlier versions did.
    async fn archive(&self, index: &Collection, name: &str) {
        let _ = index
            .put(self.backend(), &self.ctx.cipher, name, &(), None)
            .await
            .unwrap();
        index.delete(self.backend(), &self.ctx.cipher, name).await.unwrap();
    }

    /// A token with a copy in each index and one of an event of its trail.
    async fn token(&self) -> PersonalAccessToken {
        let token = git_tokens(&self.ctx, &self.alice, &self.app, 1).await.remove(0);
        self.archive(&index("pat-owner", &self.alice), token.uid.as_str()).await;
        self.archive(&index("pat-created", &token.uid), self.app.as_str()).await;
        let event = TokenEvent {
            action: "repo.create".to_string(),
            request_id: Some("only-here".to_string()),
            ..TokenEvent::default()
        };
        token_audit::record(self.backend(), &self.ctx.cipher, &token.uid, event).await;
        let trail = index("pat-audit", &token.uid);
        for name in trail.list_names(self.backend()).await.unwrap() {
            trail.delete(self.backend(), &self.ctx.cipher, &name).await.unwrap();
        }
        token
    }

    async fn revoked(&self) -> Uid {
        let token = self.token().await;
        pat::revoke(&self.ctx, &self.alice, token.uid.as_str(), false)
            .await
            .unwrap();
        token.uid
    }

    /// A federation token of `alice` with a copy of its entry in her index.
    async fn federation_token(&self) -> Uid {
        let repos = BTreeSet::from([self.app.clone()]);
        let owner = gitquarry_test_support::token_owner("alice");
        let made = gitquarry_federation::domain::token::create(
            self.backend(),
            &self.ctx.cipher,
            &owner,
            "t",
            repos,
            false,
            None,
        );
        let (token, _secret) = made.await.unwrap().unwrap();
        self.archive(&federation_index("alice"), token.uid.as_str()).await;
        token.uid
    }

    async fn revoked_federation_token(&self) -> Uid {
        let uid = self.federation_token().await;
        let revoked = gitquarry_federation::domain::token::revoke(
            self.backend(),
            &self.ctx.cipher,
            &gitquarry_test_support::token_owner("alice"),
            uid.as_str(),
        )
        .await;
        assert!(revoked.unwrap());
        uid
    }

    async fn find(&self) -> ArchivedTraces {
        ArchivedTraces::find(self.backend(), &self.ctx.cipher).await.unwrap()
    }

    /// Every key but those of the instance-wide audit trail.
    async fn keys(&self) -> Vec<String> {
        let mut keys = list_all_keys(self.backend(), "").await.unwrap();
        keys.retain(|key| !key.starts_with(".conf/audit/"));
        keys
    }

    async fn purges_audited(&self) -> Vec<(String, String)> {
        let entries = audit::list_recent(&self.ctx.latest_backend(), &self.ctx.cipher)
            .await
            .unwrap();
        let purges = entries.into_iter().filter(|e| e.action.starts_with("pat.purge_copies"));
        purges.map(|e| (e.action, e.detail.unwrap())).collect()
    }
}

fn federation_index(owner: &str) -> Collection {
    Collection::new_owned(format!(".conf/index/token-owner/{owner}")).without_history()
}

fn is_index_copy_of(key: &str, token: &Uid) -> bool {
    let is_index = key.starts_with(".conf/index/pat-owner/") || key.starts_with(".conf/index/pat-created/");
    is_index && key.contains("/.history/") && key.contains(token.as_str())
}

#[tokio::test]
async fn only_the_index_copies_of_a_revoked_token_go() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let gone = env.revoked().await;
    let live = env.token().await;
    let before = env.keys().await;
    assert_eq!(before.iter().filter(|key| is_index_copy_of(key, &gone)).count(), 4);

    let found = env.find().await;

    assert_eq!((found.revoked.len(), found.copies()), (1, 2));
    assert_eq!(found.revoked[0].uid, gone);
    assert_eq!((found.of_live_tokens, found.trail_events), (2, 1));
    assert!(found.skipped.is_empty(), "{:?}", found.skipped);
    assert_eq!(env.keys().await, before, "looking changed the bucket");

    let purged = found.purge(env.backend(), &env.ctx.cipher, "root").await.unwrap();

    assert_eq!((purged.tokens, purged.copies), (1, 2));
    assert!(purged.failed.is_empty() && purged.back.is_empty(), "{purged:?}");
    let mut kept = before;
    kept.retain(|key| !is_index_copy_of(key, &gone));
    assert_eq!(env.keys().await, kept);
    for kind in ["pat-owner", "pat-created", "pat-audit"] {
        let root = format!(".conf/index/{kind}/");
        let is_there = |key: &String| key.starts_with(&root) && key.contains(live.uid.as_str());
        assert!(kept.iter().any(is_there), "{kind}: {kept:?}");
    }
    let done = ("pat.purge_copies".to_string(), "tokens=1 copies=2 failed=0".to_string());
    let start = ("pat.purge_copies.start".to_string(), "tokens=1 copies=2".to_string());
    assert_eq!(env.purges_audited().await, [done, start]);

    // Neither a second look nor the plan of before finds anything else to do.
    assert_eq!(env.find().await.copies(), 0);
    let again = found.purge(env.backend(), &env.ctx.cipher, "root").await.unwrap();
    assert!(again.failed.is_empty(), "{again:?}");
    assert_eq!(env.keys().await, kept);
}

/// Up to s3db 0.7 the record of a deletion was elsewhere, which is where nearly
/// all of those that left copies have theirs.
#[tokio::test]
async fn a_token_revoked_by_an_older_storage_engine_counts_as_revoked() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let gone = Uid::new();
    env.archive(&index("pat-owner", &env.alice), gone.as_str()).await;
    assert_eq!(env.find().await.copies(), 0);
    let tombstone = json!({"deleted_at_ms": 1_700_000_000_000_u64, "purge_state": "Purged", "restore_etag": null});
    let key = format!(".conf/pat/.deleted/{gone}.json");
    let _ = put_json(env.backend(), &key, &tombstone, None, &env.ctx.cipher)
        .await
        .unwrap();

    let found = env.find().await;

    assert_eq!(found.copies(), 1);
    assert_eq!(found.revoked[0].uid, gone);
}

#[tokio::test]
async fn what_can_t_be_told_whose_it_is_stays() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let gone = env.revoked().await;
    let keys = env.keys().await;
    let copy = keys
        .iter()
        .find(|key| key.starts_with(".conf/index/pat-owner/") && is_index_copy_of(key, &gone))
        .unwrap();
    let (sealed, etag) = env.backend().get(copy).await.unwrap();
    // Damaged, and one whose record of when it was archived is.
    let overwritten = env.backend().put_cas(copy, b"junk".to_vec(), etag.as_deref()).await;
    assert_eq!(overwritten.unwrap(), Cas::Ok);
    let made = format!(".conf/index/pat-created/{gone}/.history/{}", env.app);
    let time = keys
        .iter()
        .find(|key| key.starts_with(&made) && key.ends_with(".meta.json"))
        .unwrap();
    let (_, etag) = env.backend().get(time).await.unwrap();
    let overwritten = env.backend().put_cas(time, b"junk".to_vec(), etag.as_deref()).await;
    assert_eq!(overwritten.unwrap(), Cas::Ok);
    // Copied from another key, not named as s3db or gitquarry do, and of a token
    // that nothing says was ever revoked.
    let alice = &env.alice;
    let owner = ".conf/index/pat-owner";
    for key in [
        format!(".conf/index/pat-created/{gone}/.history/{alice}/copied.json"),
        format!("{owner}/{alice}/.history/{gone}/notes.txt"),
        format!("{owner}/{alice}/.history/{gone}/more/x.json"),
        format!("{owner}/{alice}/.history/a-name/x.json"),
        format!("{owner}/alice/.history/{gone}/x.json"),
        format!("{owner}/.history/{gone}/x.json"),
    ] {
        assert_eq!(
            env.backend().put_cas(&key, sealed.clone(), None).await.unwrap(),
            Cas::Ok
        );
    }
    let lost = Uid::new();
    env.archive(&index("pat-owner", alice), lost.as_str()).await;
    // Archives that are of no token.
    env.archive(&index("pat-ownership", alice), gone.as_str()).await;
    env.archive(&index("passkey-owner", alice), gone.as_str()).await;
    let before = env.keys().await;

    let found = env.find().await;

    assert_eq!(found.copies(), 0);
    let mut folders: Vec<&str> = found.skipped.iter().map(|skipped| skipped.folder.as_str()).collect();
    folders.dedup();
    let mut expected = vec![
        made,
        format!(".conf/index/pat-created/{gone}/.history/{alice}"),
        format!("{owner}/{alice}/.history/{gone}"),
        format!("{owner}/{alice}/.history/{gone}/more"),
        format!("{owner}/{alice}/.history/a-name"),
        format!("{owner}/{alice}/.history/{lost}"),
        format!("{owner}/alice/.history/{gone}"),
        format!("{owner}/.history/{gone}"),
    ];
    expected.sort();
    assert_eq!(folders, expected);
    let _ = found.purge(env.backend(), &env.ctx.cipher, "root").await.unwrap();
    assert_eq!(env.keys().await, before);
    assert!(env.purges_audited().await.is_empty());
}

#[tokio::test]
async fn a_damaged_record_of_a_deletion_stops_it() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    env.revoked().await;
    let key = format!(".conf/pat/.deleted/{}.json", Uid::new());
    let _ = env.backend().put_cas(&key, b"junk".to_vec(), None).await.unwrap();
    assert!(ArchivedTraces::find(env.backend(), &env.ctx.cipher).await.is_err());
}

/// A restore can bring it back between the listing and the purge. Even a damaged
/// record counts as the token being there.
#[tokio::test]
async fn a_token_that_is_back_keeps_its_copies() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let gone = env.revoked().await;
    let found = env.find().await;
    assert_eq!(found.copies(), 2);
    let key = PersonalAccessToken::COLLECTION.key(gone.as_str()).unwrap();
    let _ = env.backend().put_cas(&key, b"junk".to_vec(), None).await.unwrap();
    let before = env.keys().await;

    let purged = found.purge(env.backend(), &env.ctx.cipher, "root").await.unwrap();

    assert_eq!((purged.back, purged.copies), (vec![gone], 0));
    assert_eq!(env.keys().await, before);
    let found = env.find().await;
    assert_eq!((found.copies(), found.of_live_tokens), (0, 2));
}

#[tokio::test]
async fn a_replica_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    env.revoked().await;
    let _ = env
        .backend()
        .put_cas(replica_mark::KEY, b"a mark".to_vec(), None)
        .await
        .unwrap();
    let before = env.keys().await;

    let refused = env.find().await.purge(env.backend(), &env.ctx.cipher, "root").await;

    assert!(refused.unwrap_err().to_string().contains("replica"));
    assert_eq!(env.keys().await, before);
    assert!(env.purges_audited().await.is_empty());
}

#[tokio::test]
async fn nothing_goes_if_it_can_t_be_audited() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    env.revoked().await;
    let before = env.keys().await;
    let mute = Undeletable::failing(env.ctx.backend.clone(), ".conf/audit/");

    let refused = env.find().await.purge(mute.as_ref(), &env.ctx.cipher, "root").await;

    assert!(refused.is_err());
    assert_eq!(env.keys().await, before);
}

#[tokio::test]
async fn a_refused_delete_is_told_and_the_next_purge_ends_it() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let gone = env.revoked().await;
    let stubborn = refusing_deletes(
        AppContext {
            backend: env.ctx.backend.clone(),
            ..gitquarry_test_support::ctx(&dir.path().join("other"))
        },
        &format!(".conf/index/pat-owner/{}/.history/", env.alice),
    );

    let found = env.find().await;
    let purged = found
        .purge(stubborn.backend.as_ref(), &env.ctx.cipher, "root")
        .await
        .unwrap();

    assert_eq!(purged.failed.len(), 1);
    assert_eq!(purged.failed[0].0, gone);
    assert_eq!(env.purges_audited().await[0].0, "pat.purge_copies.failed");
    let found = env.find().await;
    assert!(found.copies() > 0);
    let purged = found.purge(env.backend(), &env.ctx.cipher, "root").await.unwrap();
    assert!(purged.failed.is_empty());
    assert_eq!(env.find().await.copies(), 0);
}

/// What a purge killed between the two leaves.
#[tokio::test]
async fn a_time_left_without_its_copy_goes_too() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let gone = env.revoked().await;
    for key in env.keys().await {
        if is_index_copy_of(&key, &gone) && !key.ends_with(".meta.json") {
            assert_eq!(env.backend().delete(&key).await.unwrap().confirmed, 1);
        }
    }
    let found = env.find().await;
    assert_eq!(found.copies(), 2);
    let _ = found.purge(env.backend(), &env.ctx.cipher, "root").await.unwrap();
    assert!(!env.keys().await.iter().any(|key| is_index_copy_of(key, &gone)));
}

/// What is in it is nowhere else (#1515).
#[tokio::test]
async fn revoking_a_token_archives_its_trail_and_none_of_its_index_entries() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let token = git_tokens(&env.ctx, &env.alice, &env.app, 1).await.remove(0);
    let created = index("pat-created", &token.uid);
    let put = created.put(env.backend(), &env.ctx.cipher, env.app.as_str(), &(), None);
    assert_eq!(put.await.unwrap(), Cas::Ok);
    for request in ["first", "second"] {
        let event = TokenEvent {
            action: "contents.commit".to_string(),
            request_id: Some(request.to_string()),
            ..TokenEvent::default()
        };
        token_audit::record(env.backend(), &env.ctx.cipher, &token.uid, event).await;
    }

    pat::revoke(&env.ctx, &env.alice, token.uid.as_str(), false)
        .await
        .unwrap();

    let (live, _) = token_audit::page_names(env.backend(), &token.uid, None, 10)
        .await
        .unwrap();
    assert!(live.is_empty(), "{live:?}");
    let mut requests = archived_requests(&env.ctx, &token.uid).await;
    requests.sort();
    assert_eq!(requests, ["first", "second"]);
    let keys = env.keys().await;
    assert!(!keys.iter().any(|key| is_index_copy_of(key, &token.uid)), "{keys:?}");
    let found = env.find().await;
    assert_eq!((found.copies(), found.trail_events), (0, 2));
}

#[tokio::test]
async fn taking_a_repo_off_a_token_archives_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let other = owned_repo(&env.ctx, "alice/other").await.uid;
    let token = git_tokens(&env.ctx, &env.alice, &env.app, 1).await.remove(0);
    let created = index("pat-created", &token.uid);
    let put = created.put(env.backend(), &env.ctx.cipher, env.app.as_str(), &(), None);
    assert_eq!(put.await.unwrap(), Cas::Ok);
    let change = Edit {
        repos: Some(BTreeMap::from([(other, Permission::Reporter)])),
        ..Edit::default()
    };

    let (outcome, _) = pat::edit_confirmed(&env.ctx, &env.alice, token.uid.as_str(), &change)
        .await
        .unwrap();

    assert!(matches!(outcome, EditOutcome::Edited(_)), "{outcome:?}");
    let left = created.list_names(env.backend()).await.unwrap();
    assert!(left.is_empty(), "{left:?}");
    let keys = env.keys().await;
    assert!(!keys.iter().any(|key| is_index_copy_of(key, &token.uid)), "{keys:?}");
}

/// Core does it by itself on a server without federation.
#[tokio::test]
async fn core_archives_nothing_of_the_owner_index_of_a_federation_token() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let repos = BTreeSet::from([env.app.clone()]);
    let owner = gitquarry_test_support::token_owner("alice");
    let made =
        gitquarry_federation::domain::token::create(env.backend(), &env.ctx.cipher, &owner, "t", repos, false, None);
    let (token, _secret) = made.await.unwrap().unwrap();
    let mut revoked = Vec::new();

    revoke_stored_tokens_of(env.backend(), &env.ctx.cipher, "alice", &mut revoked)
        .await
        .unwrap();

    assert_eq!(revoked, [token.uid]);
    let mut left = env.keys().await;
    left.retain(|key| key.starts_with(".conf/index/token-owner/") && !key.contains("/.deleted/"));
    assert!(left.is_empty(), "{left:?}");
}

/// Under the same rules as those of personal ones (#1516).
#[tokio::test]
async fn only_the_index_copies_of_a_revoked_federation_token_go() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let gone = env.revoked_federation_token().await;
    let live = env.federation_token().await;
    let lost = Uid::new();
    let owner = ".conf/index/token-owner";
    env.archive(&federation_index("alice"), lost.as_str()).await;
    // Of a personal token that was revoked: it says nothing of a federation one.
    let personal = env.revoked().await;
    env.archive(&federation_index("alice"), personal.as_str()).await;
    let copies = format!("{owner}/alice/.history/{gone}/");
    let before = env.keys().await;
    let copy = before.iter().find(|key| key.starts_with(&copies)).unwrap();
    let (sealed, _) = env.backend().get(copy).await.unwrap();
    for key in [
        format!("{owner}/bob/.history/{gone}/copied.json"),
        format!("{owner}/alice/.history/a-name/x.json"),
        format!("{owner}/a/b/.history/{gone}/x.json"),
        format!("{owner}/.history/{gone}/x.json"),
    ] {
        let put = env.backend().put_cas(&key, sealed.clone(), None).await;
        assert_eq!(put.unwrap(), Cas::Ok);
    }
    let before = env.keys().await;

    let found = env.find().await;

    let of_federation = found.revoked.iter().filter(|token| token.kind == TokenKind::Federation);
    let of_federation: Vec<_> = of_federation.map(|token| (&token.uid, token.copies())).collect();
    assert_eq!(of_federation, [(&gone, 1)]);
    assert_eq!((found.copies(), found.of_live_tokens), (3, 1));
    let folders: BTreeSet<String> = found.skipped.iter().map(|skipped| skipped.folder.clone()).collect();
    let expected = [
        format!("{owner}/bob/.history/{gone}"),
        format!("{owner}/alice/.history/a-name"),
        format!("{owner}/a/b/.history/{gone}"),
        format!("{owner}/.history/{gone}"),
        format!("{owner}/alice/.history/{lost}"),
        format!("{owner}/alice/.history/{personal}"),
    ];
    assert_eq!(folders, BTreeSet::from(expected));
    assert_eq!(env.keys().await, before, "looking changed the bucket");

    let purged = found.purge(env.backend(), &env.ctx.cipher, "root").await.unwrap();

    assert_eq!((purged.tokens, purged.copies), (2, 3));
    let mut kept = before;
    kept.retain(|key| !key.starts_with(&copies) && !is_index_copy_of(key, &personal));
    assert_eq!(env.keys().await, kept);
    let of_live = format!("{owner}/alice/.history/{live}/");
    assert!(kept.iter().any(|key| key.starts_with(&of_live)));
    assert_eq!(env.find().await.copies(), 0);
}

#[tokio::test]
async fn a_federation_token_that_is_back_keeps_its_copies() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let gone = env.revoked_federation_token().await;
    let found = env.find().await;
    assert_eq!(found.copies(), 1);
    let key = format!(".conf/tokens/{gone}.json");
    let _ = env.backend().put_cas(&key, b"junk".to_vec(), None).await.unwrap();
    let before = env.keys().await;

    let purged = found.purge(env.backend(), &env.ctx.cipher, "root").await.unwrap();

    assert_eq!((purged.back, purged.copies), (vec![gone], 0));
    assert_eq!(env.keys().await, before);
}

//! What a merge, from the web UI and through `/_api/v1`, reads from the bucket
//! behind the server's cache: all that decides it, as stored now, and no object
//! more often than that takes.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::group;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::domain::{merge_request, repo};
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_i18n::Locale;
use gitquarry_test_support::bucket_reads::{BucketCalls, Call};
use gitquarry_test_support::{Page, Session, Work, account, ctx, git, send, user};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

const HEAD: &str = "refs/heads/main";

#[derive(Debug, Clone, Copy)]
enum Client {
    Browser,
    Api,
}

struct World {
    _dir: tempfile::TempDir,
    /// Another process on the same bucket.
    elsewhere: AppContext,
    proj: ResolvedRepo,
    bucket: Arc<BucketCalls>,
    app: axum::Router,
    session: Session,
    bearer: String,
}

/// `alice`, a developer of `team/proj` through its group, about to merge
/// `feature` into `main` as merge request 1.
async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = ctx(&dir.path().join("elsewhere"));
    let owner = account(&elsewhere, "olga", None).await;
    user(&elsewhere, "alice", false).await;
    let (alice, _) = access::get_user(elsewhere.backend().as_ref(), &elsewhere.cipher, "alice")
        .await
        .unwrap();
    let _ = group::create(&elsewhere, "team", None, owner.uid, None, Locale::En)
        .await
        .unwrap();
    let proj = repo::create(&elsewhere, "team/proj", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    let work = Work::new().await;
    work.commit(&[("f.txt", "one\n")], "first").await;
    git(work.path(), &["switch", "-q", "-c", "feature"]).await;
    work.commit(&[("f.txt", "two\n")], "second").await;
    work.push(&proj, HEAD).await;
    let new = merge_request::NewMergeRequest {
        source_repo: &proj.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "Add widget",
        description: "",
        author: "alice",
    };
    merge_request::create(&elsewhere, &proj, new, Locale::En).await.unwrap();
    let grant = ApiGrant {
        scopes: [ApiScope::RepoWrite, ApiScope::RepoMerge].into(),
        ..ApiGrant::default()
    };
    let repos = BTreeMap::from([(proj.uid.clone(), Permission::Owner)]);
    let (_, secret) = pat::create_api(
        &elsewhere,
        &alice.unwrap().uid,
        "agent",
        repos,
        grant,
        Lifetime::Default,
    )
    .await
    .unwrap()
    .unwrap();

    let bucket = BucketCalls::over(elsewhere.backend());
    let server = AppContext {
        backend: Arc::new(s3db::CachedBackend::new(bucket.clone(), s3db::CacheConfig::default())),
        cipher: Arc::clone(&elsewhere.cipher),
        ..ctx(&dir.path().join("server"))
    };
    let app = gitquarry_webui::webui::router(Arc::new(server));
    let session = Session::login(&app, "alice").await;
    World {
        _dir: dir,
        elsewhere,
        proj,
        bucket,
        app,
        session,
        bearer: format!("Bearer {secret}"),
    }
}

impl World {
    async fn grant_through_the_group(&self, permission: Option<&str>) {
        let backend = self.elsewhere.backend();
        let (team, etag) = access::get_group(backend.as_ref(), &self.elsewhere.cipher, "team")
            .await
            .unwrap();
        let mut team = team.unwrap();
        match permission {
            Some(permission) => {
                group::set_member(&self.elsewhere, &mut team, "alice", permission, Locale::En)
                    .await
                    .unwrap();
            }
            None => {
                group::remove_member(&self.elsewhere, &mut team, "alice").await.unwrap();
            }
        }
        let cas = access::put_group(backend.as_ref(), &self.elsewhere.cipher, &team, etag.as_deref()).await;
        assert_eq!(cas.unwrap(), Cas::Ok);
    }

    async fn merge(&self, client: Client) -> Page {
        let uid = self.proj.uid.as_str();
        match client {
            Client::Browser => {
                let fields = [("repo_uid", uid), ("number", "1")];
                self.session.post(&self.app, "/_merges/merge/team/proj", &fields).await
            }
            Client::Api => {
                let request = Request::post(format!("/_api/v1/repos/{uid}/merges/1/merge"))
                    .header(header::AUTHORIZATION, &self.bearer)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap();
                send(&self.app, request).await
            }
        }
    }

    async fn main(&self) -> String {
        let (manifest, _) = self.proj.remote.get_manifest().await.unwrap();
        manifest.refs[HEAD].clone()
    }
}

#[tokio::test]
async fn a_member_another_process_has_just_removed_from_the_group_does_not_merge() {
    for client in [Client::Browser, Client::Api] {
        let w = world().await;
        w.grant_through_the_group(Some("developer")).await;
        let page = w.session.get(&w.app, "/team/proj?view=merge&number=1").await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        let before = w.main().await;
        w.grant_through_the_group(None).await;

        let page = w.merge(client).await;

        assert!(page.status.is_client_error(), "{client:?}: {}", page.status);
        assert_eq!(w.main().await, before, "{client:?}");
    }
}

#[tokio::test]
async fn a_merge_reads_no_object_twice_for_the_same_decision() {
    for client in [Client::Browser, Client::Api] {
        let w = world().await;
        w.grant_through_the_group(Some("developer")).await;
        let page = w.session.get(&w.app, "/team/proj?view=merge&number=1").await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        let before = w.main().await;
        w.bucket.take();

        let page = w.merge(client).await;

        assert!(!page.status.is_client_error(), "{client:?}: {}", page.body);
        assert_ne!(w.main().await, before, "{client:?}");
        let calls = w.bucket.take();
        let repo = format!("repos/{}", w.proj.uid);
        let refs = format!("{repo}/refs.json");
        let landed = calls.iter().position(|call| *call == Call::Put(refs.clone())).unwrap();
        // Whether they still may is another decision, made once the pack is stored.
        let stored = calls
            .iter()
            .position(|call| matches!(call, Call::Put(key) if key.ends_with(".idx")))
            .unwrap();
        for call in &calls[stored..landed] {
            let again = calls[stored..landed].iter().filter(|other| *other == call).count();
            assert_eq!(again, 1, "{client:?} asked twice whether they still may: {calls:#?}");
        }
        let mut reads: HashMap<&str, usize> = HashMap::new();
        for call in &calls[..stored] {
            match call {
                Call::Get(key) => *reads.entry(key).or_default() += 1,
                // The cache reads an object back once it is written.
                Call::Put(key) => {
                    reads.remove(key.as_str());
                }
            }
        }
        for (key, times) in reads {
            let allowed = match key {
                // Who may, then under the repo's lock what is required.
                _ if key == format!("{repo}/.conf/config.json") => 2,
                // The token and its owner again once the request's body is in.
                ".conf/users/alice.json" if matches!(client, Client::Api) => 2,
                _ if key.starts_with(".conf/pat/") && matches!(client, Client::Api) => 2,
                _ => 1,
            };
            assert!(times <= allowed, "{client:?} read {key} {times} times: {calls:#?}");
        }
        // Before it lands, and the cache's own after marking it merged.
        let mr = Call::Get(format!("{repo}/merges/1.json"));
        let of_the_mr = calls.iter().filter(|call| **call == mr).count();
        assert_eq!(of_the_mr, 2, "{client:?}: {calls:#?}");
    }
}

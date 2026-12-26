//! A write whose upload takes long, with what lets it through taken away by
//! another process after every check of it: nothing of it is published.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::domain::user as accounts;
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::domain::{merge_request, release, repo};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::{Backend, settings};
use gitquarry_i18n::Locale;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::leaving_client::HeldWrite;
use gitquarry_test_support::{Page, Work, account, ctx, git, send};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Loss {
    Nothing,
    Token,
    Account,
    Grant,
    Archived,
    Repo,
}

const LOSSES: [Loss; 6] = [
    Loss::Nothing,
    Loss::Token,
    Loss::Account,
    Loss::Grant,
    Loss::Archived,
    Loss::Repo,
];

struct World {
    dir: tempfile::TempDir,
    /// Another process on the same bucket.
    elsewhere: Arc<AppContext>,
    proj: Arc<ResolvedRepo>,
    main: String,
    topic: String,
    token: String,
    bearer: String,
}

/// Private `alice/proj` that `bob` develops, with `main` and `topic` open as
/// merge request 1, and the release `v1`.
async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = ctx(&dir.path().join("elsewhere"));
    account(&elsewhere, "alice", None).await;
    let bob = account(&elsewhere, "bob", None).await;
    let proj = repo::create(&elsewhere, "alice/proj", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    let _ = repo::set_permission(&elsewhere, &proj.uid, "bob", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let work = Work::new().await;
    work.commit(&[("a.txt", "one\n")], "first").await;
    git(work.path(), &["tag", "v1"]).await;
    git(work.path(), &["switch", "-q", "-c", "topic"]).await;
    let topic = work.commit(&[("b.txt", "two\n")], "second").await;
    git(work.path(), &["switch", "-q", "main"]).await;
    let main = work.commit(&[("c.txt", "three\n")], "third").await;
    work.push(&proj, "refs/heads/main").await;
    let _ = release::create(&elsewhere, &proj, "v1", "One", "", false, false, "bob", Locale::En)
        .await
        .unwrap();
    let new = merge_request::NewMergeRequest {
        source_repo: &proj.uid,
        source_branch: "topic",
        target_branch: "main",
        title: "Land it",
        description: "",
        author: "bob",
    };
    merge_request::create(&elsewhere, &proj, new, Locale::En).await.unwrap();
    let grant = ApiGrant {
        scopes: [ApiScope::RepoWrite, ApiScope::RepoMerge].into(),
        paths: BTreeMap::new(),
    };
    let repos = BTreeMap::from([(proj.uid.clone(), Permission::Owner)]);
    let (token, secret) = pat::create_api(&elsewhere, &bob.uid, "agent", repos, grant, Lifetime::Default)
        .await
        .unwrap()
        .unwrap();
    World {
        dir,
        elsewhere: Arc::new(elsewhere),
        proj: Arc::new(proj),
        main,
        topic,
        token: token.uid.to_string(),
        bearer: format!("Bearer {secret}"),
    }
}

async fn lose(ctx: &AppContext, proj: &ResolvedRepo, token: &str, loss: Loss) {
    match loss {
        Loss::Nothing => {}
        Loss::Token => pat::revoke(ctx, &proj.uid, token, true).await.unwrap(),
        Loss::Account => accounts::delete(ctx, "bob").await.unwrap(),
        Loss::Grant => {
            let _ = repo::set_permission(ctx, &proj.uid, "bob", None, Locale::En)
                .await
                .unwrap();
        }
        Loss::Archived => {
            let (mut config, etag) = proj.remote.get_repo_config().await.unwrap();
            config.archived = true;
            let backend = ctx.backend();
            let _ = settings::put_repo_config(
                backend.as_ref(),
                proj.uid.as_str(),
                &config,
                etag.as_deref(),
                &ctx.cipher,
            )
            .await
            .unwrap();
        }
        Loss::Repo => repo::delete(ctx, proj, "alice/proj").await.unwrap(),
    }
}

impl World {
    /// `body` posted as bob to a server with its caches over `backend`.
    async fn post_over(&self, backend: Arc<dyn Backend>, path: &str, body: impl Into<Body>) -> Page {
        let server = Arc::new(AppContext {
            backend: Arc::new(s3db::CachedBackend::new(backend, s3db::CacheConfig::default())),
            cipher: Arc::clone(&self.elsewhere.cipher),
            ..ctx(&self.dir.path().join("server"))
        });
        let app = axum::Router::new().merge(api::router(&server)).with_state(server);
        let request = Request::post(format!("/_api/v1/repos/{}/{path}", self.proj.uid))
            .header(header::HOST, "gq.example:8080")
            .header(header::AUTHORIZATION, &self.bearer)
            .body(body.into())
            .unwrap();
        send(&app, request).await
    }

    /// The same, which loses `loss` while the key that ends in `suffix` is written.
    async fn post_losing(&self, path: &str, body: impl Into<Body>, suffix: &'static str, loss: Loss) -> Page {
        let held = HeldWrite::over(self.elsewhere.backend());
        held.arm(suffix);
        let mut post = std::pin::pin!(self.post_over(held.clone(), path, body));
        tokio::select! {
            page = &mut post => panic!("answered before {suffix} was written: {}: {}", page.status, page.body),
            () = held.reached() => {}
        }
        lose(&self.elsewhere, &self.proj, &self.token, loss).await;
        held.let_go();
        post.await
    }

    async fn reference(&self, name: &str) -> Option<String> {
        let (manifest, _) = self.proj.remote.get_manifest().await.unwrap();
        manifest.refs.get(name).cloned()
    }
}

fn assert_judged(page: &Page, loss: Loss, published: bool) {
    let expected = match loss {
        Loss::Nothing => return assert!(page.status.is_success() && published, "{}: {}", page.status, page.body),
        Loss::Token | Loss::Account => StatusCode::UNAUTHORIZED,
        Loss::Archived => StatusCode::FORBIDDEN,
        Loss::Grant | Loss::Repo => StatusCode::NOT_FOUND,
    };
    assert!(!published, "{loss:?}: published all the same, {}", page.status);
    assert_eq!(page.status, expected, "{loss:?}: {}", page.body);
}

#[tokio::test]
async fn a_commit_lands_only_if_it_still_may_once_its_pack_is_stored() {
    for loss in LOSSES {
        let w = world().await;
        let commit = json!({
            "branch": "topic",
            "base_sha": w.topic,
            "message": "Change it",
            "changes": [{"op": "put", "path": "d.txt", "content": "four\n"}],
        });

        let page = w.post_losing("commits", commit.to_string(), ".idx", loss).await;

        assert_judged(&page, loss, w.reference("refs/heads/topic").await.unwrap() != w.topic);
    }
}

#[tokio::test]
async fn a_merge_lands_only_if_it_still_may_once_its_pack_is_stored() {
    for loss in LOSSES {
        let w = world().await;

        let page = w.post_losing("merges/1/merge", "{}", ".idx", loss).await;

        assert_judged(&page, loss, w.reference("refs/heads/main").await.unwrap() != w.main);
    }
}

#[tokio::test]
async fn a_release_asset_is_listed_only_if_it_still_may_once_it_is_stored() {
    for loss in LOSSES {
        let w = world().await;

        let page = w
            .post_losing("releases/v1/assets?name=tool.bin", "bytes", "-tool.bin", loss)
            .await;

        let listed = release::get(&w.proj, "v1", true, Locale::En).await.unwrap().assets;
        assert_judged(&page, loss, listed.iter().any(|asset| asset.filename == "tool.bin"));
        if loss != Loss::Nothing {
            let keys = s3db::list_all_keys(w.elsewhere.backend().as_ref(), "").await.unwrap();
            assert!(
                !keys.iter().any(|key| key.ends_with("-tool.bin")),
                "{loss:?}: left behind"
            );
        }
    }
}

/// The first look at the refs comes after everything the request is checked for.
#[tokio::test]
async fn a_release_makes_its_tag_only_if_it_still_may() {
    for loss in LOSSES {
        let w = world().await;
        let (elsewhere, proj, token) = (Arc::clone(&w.elsewhere), Arc::clone(&w.proj), w.token.clone());
        let racing = Arc::new(Interrupted::new(
            w.elsewhere.backend(),
            Before::Get,
            format!("repos/{}/refs.json", w.proj.uid),
            async move { lose(&elsewhere, &proj, &token, loss).await },
        ));

        let release = json!({"tag": "v2", "target": "main"}).to_string();
        let page = w.post_over(racing.clone(), "releases", release).await;

        assert!(racing.happened().await);
        assert_judged(&page, loss, w.reference("refs/tags/v2").await.is_some());
    }
}

#[tokio::test]
async fn a_fork_appears_only_if_it_still_may_once_it_is_copied() {
    for loss in [Loss::Nothing, Loss::Token, Loss::Account, Loss::Grant, Loss::Repo] {
        let w = world().await;

        let page = w.post_losing("forks", r#"{"name":"copy"}"#, ".idx", loss).await;

        let made = w.elsewhere.resolve_repo("bob/copy").await.unwrap();
        assert_judged(&page, loss, made.is_some());
    }
}

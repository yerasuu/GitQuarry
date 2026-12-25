//! Versions that moved the served mirror before the manifest left refs in it
//! that the bucket never got. The writes that go straight to the manifest, on
//! the web and through the API, keep them first, as a push does.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry::mirror_sync::MirrorExternalHook;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_mirror_external::access::ExternalMirror;
use gitquarry_mirror_external::deletion::{PendingStatus, list_pending};
use gitquarry_mirror_external::domain;
use gitquarry_test_support::{Session, Work, account, git, send, user};
use std::collections::BTreeMap;
use std::sync::Arc;

const LOST: &str = "refs/heads/lost";

struct Lab {
    _dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    web: axum::Router,
    repo: ResolvedRepo,
    mirror_id: String,
    /// What the served mirror has at [`LOST`] and the bucket doesn't.
    unsaved: String,
}

impl Lab {
    /// `alice/proj` with the branches `main` and `old` and the tag `v0`.
    async fn new() -> Lab {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext {
            mirror_sync: Some(Arc::new(MirrorExternalHook::default())),
            ..gitquarry_test_support::ctx(dir.path())
        });
        user(&ctx, "root", true).await;
        account(&ctx, "alice", None).await;
        let owner = gitquarry_core::domain::repo::resolve_owner_ref(&ctx, "alice")
            .await
            .unwrap();
        let repo = gitquarry_core::domain::repo::create(&ctx, "alice/proj", None, owner, None, Visibility::Private)
            .await
            .unwrap()
            .unwrap();
        let _ = gitquarry_core::domain::repo::set_permission(
            &ctx,
            &repo.uid,
            "root",
            Some(Permission::Owner),
            gitquarry_i18n::Locale::En,
        )
        .await
        .unwrap();
        let work = Work::new().await;
        work.commit(&[("f.txt", "one\n")], "one").await;
        git(work.path(), &["branch", "old"]).await;
        git(work.path(), &["tag", "v0"]).await;
        work.push(&repo, "refs/heads/main").await;

        let served = ctx.open_mirror(&repo).await.unwrap();
        let unsaved = work.commit(&[("f.txt", "pulled\n")], "pulled").await;
        git(
            &served.path,
            &[
                "fetch",
                "-q",
                "--no-tags",
                &work.path().to_string_lossy(),
                &format!("HEAD:{LOST}"),
            ],
        )
        .await;
        drop(served);
        let mirror = domain::create(
            &ctx,
            &repo.uid,
            ExternalMirror {
                remote_url: "https://github.com/acme/demo.git".to_string(),
                token: gitquarry_mirror_external::publish::MirrorToken::new("t".to_string()),
                enabled: true,
                label: "forge".to_string(),
                last_synced: BTreeMap::from([(LOST.to_string(), unsaved.clone())]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        Lab {
            web: gitquarry_webui::webui::router(Arc::clone(&ctx)),
            _dir: dir,
            ctx,
            repo,
            mirror_id: mirror.id,
            unsaved,
        }
    }

    async fn on_the_web(&self, path: &str, fields: &[(&str, &str)]) {
        let root = Session::login(&self.web, "root").await;
        let page = root.post(&self.web, path, fields).await;
        // The settings form answers with the page itself.
        let done = page.status.is_redirection() || page.body.contains("flash-ok");
        assert!(done, "{path}: {}", page.status);
    }

    async fn release_through_the_api(&self, body: &str) {
        let (alice, _) = gitquarry_core::auth::access::get_user(self.ctx.backend().as_ref(), &self.ctx.cipher, "alice")
            .await
            .unwrap();
        let grant = ApiGrant {
            scopes: [ApiScope::RepoWrite].into_iter().collect(),
            paths: BTreeMap::new(),
        };
        let repos = BTreeMap::from([(self.repo.uid.clone(), Permission::Owner)]);
        let (_, secret) = pat::create_api(&self.ctx, &alice.unwrap().uid, "agent", repos, grant, Lifetime::Default)
            .await
            .unwrap()
            .unwrap();
        let api = axum::Router::new()
            .merge(gitquarry_core::api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let request = Request::post(format!("/_api/v1/repos/{}/releases", self.repo.uid))
            .header(header::AUTHORIZATION, format!("Bearer {secret}"))
            .body(Body::from(body.to_string()))
            .unwrap();
        let page = send(&api, request).await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    }

    async fn assert_kept(&self, write: &str) {
        let (mirror, _) = domain::get(&self.ctx, &self.repo.uid, &self.mirror_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            mirror.last_synced.get(LOST),
            None,
            "{write}: the next sync would take it for deleted here"
        );
        let kept: Vec<_> = list_pending(&self.ctx, &self.repo.uid, &self.mirror_id)
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.status == PendingStatus::Applied)
            .map(|r| (r.ref_name, r.expected_sha))
            .collect();
        assert_eq!(kept, [(LOST.to_string(), self.unsaved.clone())], "{write}");
    }
}

async fn is_kept_by_the_web(path: &str, fields: &[(&str, &str)]) {
    let lab = Lab::new().await;
    lab.on_the_web(path, fields).await;
    lab.assert_kept(path).await;
}

#[tokio::test]
async fn deleting_a_branch_on_the_web_keeps_refs_never_stored() {
    is_kept_by_the_web("/_branches/delete/alice/proj", &[("branch", "old")]).await;
}

#[tokio::test]
async fn deleting_a_tag_on_the_web_keeps_refs_never_stored() {
    is_kept_by_the_web("/_tags/delete/alice/proj", &[("tag", "v0")]).await;
}

#[tokio::test]
async fn creating_a_tag_on_the_web_keeps_refs_never_stored() {
    is_kept_by_the_web("/_tags/create/alice/proj", &[("tag", "v1"), ("source", "main")]).await;
}

#[tokio::test]
async fn changing_the_default_branch_on_the_web_keeps_refs_never_stored() {
    let fields = [("conf_action", "set_default_branch"), ("branch", "old")];
    is_kept_by_the_web("/alice/proj", &fields).await;
}

#[tokio::test]
async fn a_release_on_the_web_keeps_refs_never_stored() {
    is_kept_by_the_web("/_releases/create/alice/proj", &[("tag", "v0"), ("title", "Zero")]).await;
}

#[tokio::test]
async fn a_release_through_the_api_keeps_refs_never_stored() {
    for body in [r#"{"tag":"v0"}"#, r#"{"tag":"v1","target":"main"}"#] {
        let lab = Lab::new().await;
        lab.release_through_the_api(body).await;
        lab.assert_kept(body).await;
    }
}

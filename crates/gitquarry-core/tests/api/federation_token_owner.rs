//! Whose a federation token is, from the page that makes it to each thing it
//! opens: the real router of `gitquarry-federation` and core's real
//! `/_internal/*` listener and git endpoints, on one bucket. A username may
//! pass to another account, and a token must not go with it (#1591).

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::{merge_request, repo};
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_federation::entities::AccessToken;
use gitquarry_federation::state::FederationState;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Work, account, federation_served_by, federation_state, git, in_process, send};
use gitquarry_wire::Uid;
use gitquarry_wire::ipc::AcceptedTokens;
use s3db::{Cas, Entity};
use std::net::SocketAddr;
use std::sync::Arc;

const REPO: &str = "bob/secret";
const LABEL: &str = "laptop";

/// All that a token with every permission opens in [`REPO`].
const EVERYTHING: [&str; 7] = ["listing", "repo", "pulls", "detail", "comment", "git", "merge"];

struct Lab {
    _dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    repo: ResolvedRepo,
    state: Arc<FederationState>,
    federation: Router,
    /// Serves git alone.
    git_url: String,
}

impl Lab {
    /// Bob's private [`REPO`], with merge request 1 open.
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(gitquarry_test_support::ctx(&dir.path().join("core")));
        let bob = account(&ctx, "bob", None).await.uid;
        let made = repo::create(&ctx, REPO, None, Some(OwnerRef::User(bob)), None, Visibility::Private);
        let repo = made.await.unwrap().unwrap();
        let work = Work::new().await;
        work.commit(&[("README.md", "one\n")], "first").await;
        git(work.path(), &["switch", "-q", "-c", "feature"]).await;
        work.commit(&[("README.md", "two\n")], "second").await;
        work.push(&repo, "refs/heads/main").await;
        let new = merge_request::NewMergeRequest {
            source_repo: &repo.uid,
            source_branch: "feature",
            target_branch: "main",
            title: "t",
            description: "",
            author: "bob",
        };
        merge_request::create(&ctx, &repo, new, Locale::En).await.unwrap();

        let served = Arc::clone(&ctx);
        let bind = in_process::serve(move |address| {
            let served = Arc::clone(&served);
            let accepted = AcceptedTokens::new("unused".to_string(), None);
            async move { gitquarry_core::internal_api::run_server(&address, served, accepted).await }
        })
        .await;
        let state = federation_state(&dir.path().join("federation"), &format!("http://{bind}/_internal"));
        let state = Arc::new(FederationState {
            backend: ctx.backend(),
            cipher: Arc::clone(&ctx.cipher),
            ..Arc::unwrap_or_clone(state)
        });
        let federation = gitquarry_federation::web::router(Arc::clone(&state));
        let beside = AppContext {
            backend: ctx.backend(),
            cipher: Arc::clone(&ctx.cipher),
            ..gitquarry_test_support::ctx(&dir.path().join("git"))
        };
        let git_url = serve_git(federation_served_by(beside, federation.clone()).await).await;
        Lab {
            _dir: dir,
            ctx,
            repo,
            state,
            federation,
            git_url,
        }
    }

    /// An account called alice that may merge in [`REPO`].
    async fn new_alice(&self) -> Uid {
        let alice = account(&self.ctx, "alice", None).await.uid;
        let granted = Some(Permission::Developer);
        let _ = repo::set_permission(&self.ctx, &self.repo.uid, "alice", granted, Locale::En)
            .await
            .unwrap();
        alice
    }

    /// `/_account/tokens` as core proxies it for the account `alice`.
    async fn page(&self, alice: &Uid, form: Option<&str>) -> String {
        let request = match form {
            Some(_) => Request::post("/_account/tokens"),
            None => Request::get("/_account/tokens"),
        };
        let request = request
            .header("x-gitquarry-user", "alice")
            .header("x-gitquarry-user-uid", alice.as_str())
            .header("x-gitquarry-locale", "en")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form.unwrap_or_default().to_string()))
            .unwrap();
        send(&self.federation, request).await.body
    }

    /// The secret of a new token of `alice`'s for [`REPO`], with every permission.
    async fn mint(&self, alice: &Uid) -> String {
        let form = format!("action=create&label={LABEL}&repos=bob%2Fsecret&write=on&merge=on");
        let html = self.page(alice, Some(&form)).await;
        let secret = html.split("<pre>").nth(1).and_then(|rest| rest.split("</pre>").next());
        secret
            .unwrap_or_else(|| panic!("no token was made: {html}"))
            .to_string()
    }

    async fn ask(&self, secret: &str, path: &str, body: Option<serde_json::Value>) -> (StatusCode, String) {
        let request = match body {
            Some(_) => Request::post(path),
            None => Request::get(path),
        };
        let request = request
            .header(header::AUTHORIZATION, format!("Bearer {secret}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.map(|body| body.to_string()).unwrap_or_default()))
            .unwrap();
        let page = send(&self.federation, request).await;
        (page.status, page.body)
    }

    /// Which of [`EVERYTHING`] `secret` opens.
    async fn opened_by(&self, secret: &str) -> Vec<&'static str> {
        let on_mr = || serde_json::json!({ "repo": REPO, "number": 1, "body": "hi" });
        let refs = format!("{}/{REPO}/info/refs?service=git-upload-pack", self.git_url);
        let fetch = reqwest::Client::new().get(refs).basic_auth(secret, None::<&str>);
        let is_ok = async |path: &str, body| self.ask(secret, path, body).await.0 == StatusCode::OK;
        let answers = [
            self.ask(secret, "/_api/repos", None).await.1.contains(REPO),
            is_ok("/_api/repos/bob/secret", None).await,
            is_ok("/_api/pulls?repo=bob/secret", None).await,
            is_ok("/_api/pulls/detail?repo=bob/secret&number=1", None).await,
            is_ok("/_api/pulls/comment", Some(on_mr())).await,
            fetch.send().await.unwrap().status().is_success(),
            is_ok("/_api/pulls/merge", Some(on_mr())).await,
        ];
        let opened = EVERYTHING.into_iter().zip(answers);
        opened.filter_map(|(what, is_open)| is_open.then_some(what)).collect()
    }

    /// Every object that makes a token work or be listed, sealed as it is.
    async fn stored_tokens(&self) -> Vec<(String, Vec<u8>)> {
        let backend = self.ctx.backend();
        let mut stored = Vec::new();
        for prefix in [".conf/tokens", ".conf/index/token-owner/"] {
            for key in s3db::list_all_keys(backend.as_ref(), prefix).await.unwrap() {
                let (object, _etag) = backend.get(&key).await.unwrap();
                stored.push((key, object));
            }
        }
        stored
    }

    /// Undoes what was revoked since [`Self::stored_tokens`].
    async fn put_back(&self, stored: Vec<(String, Vec<u8>)>) {
        for (key, object) in stored {
            let put = self.ctx.backend().put_cas(&key, object, None).await;
            assert_eq!(put.unwrap(), Cas::Ok, "{key} was not revoked");
        }
    }

    /// Leaves every token as the releases that recorded only its owner's name did.
    async fn forget_the_accounts_of_tokens(&self) {
        let (backend, cipher) = (self.state.backend.as_ref(), &self.state.cipher);
        for uid in AccessToken::list_keys(backend).await.unwrap() {
            let (token, etag) = AccessToken::get(backend, cipher, &uid).await.unwrap();
            let mut token = serde_json::to_value(token.unwrap()).unwrap();
            token.as_object_mut().unwrap().remove("owner_uid");
            let _ = AccessToken::COLLECTION
                .put(backend, cipher, &uid, &token, etag.as_deref())
                .await
                .unwrap();
        }
    }
}

async fn serve_git(ctx: AppContext) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .fallback(|| async { StatusCode::IM_A_TEAPOT })
        .layer(axum::middleware::from_fn_with_state(
            Arc::new(ctx),
            gitquarry_core::git::http::middleware,
        ));
    let app = app.into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

#[tokio::test]
async fn a_token_opens_what_the_account_that_made_it_may() {
    let lab = Lab::new().await;
    let alice = lab.new_alice().await;
    let secret = lab.mint(&alice).await;
    assert_eq!(lab.opened_by(&secret).await, EVERYTHING);
}

#[tokio::test]
async fn a_token_whose_revocation_failed_does_not_serve_the_next_account_of_the_name() {
    let lab = Lab::new().await;
    let first = lab.new_alice().await;
    let secret = lab.mint(&first).await;
    let stored = lab.stored_tokens().await;

    gitquarry_core::auth::domain::user::delete(&lab.ctx, "alice")
        .await
        .unwrap();
    let second = lab.new_alice().await;
    assert_ne!(first, second);
    lab.put_back(stored).await;

    assert_eq!(lab.opened_by(&secret).await, Vec::<&str>::new());
    let page = lab.page(&second, None).await;
    assert!(!page.contains(LABEL), "{page}");
    let of_hers = lab.mint(&second).await;
    assert_eq!(lab.opened_by(&of_hers).await, EVERYTHING);
}

/// Nothing tells whether the account that has the name now is the one that made it.
#[tokio::test]
async fn a_token_stored_without_its_account_opens_nothing_and_its_owner_is_told() {
    let lab = Lab::new().await;
    let alice = lab.new_alice().await;
    let secret = lab.mint(&alice).await;
    let page = lab.page(&alice, None).await;
    assert!(!page.contains("no longer works"), "{page}");

    lab.forget_the_accounts_of_tokens().await;

    assert_eq!(lab.opened_by(&secret).await, Vec::<&str>::new());
    let page = lab.page(&alice, None).await;
    assert!(page.contains(LABEL) && page.contains("no longer works"), "{page}");
    let uid = AccessToken::list_keys(lab.state.backend.as_ref())
        .await
        .unwrap()
        .remove(0);
    let page = lab.page(&alice, Some(&format!("action=revoke&uid={uid}"))).await;
    assert!(!page.contains(LABEL), "{page}");
}

//! A write through `/_api/v1` whose body is slow to arrive, with what lets it
//! through taken away by another process meanwhile: it is judged by what is
//! stored once the body is in.

use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode, header};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::domain::user as accounts;
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::domain::{release, repo};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Work, account, ctx, git, send, set_admin, user};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Loss {
    Nothing,
    Token,
    Account,
    Grant,
}

const LOSSES: [Loss; 4] = [Loss::Nothing, Loss::Token, Loss::Account, Loss::Grant];

pub(super) struct World {
    _dir: tempfile::TempDir,
    /// Another process on the same bucket.
    pub(super) elsewhere: Arc<AppContext>,
    pub(super) proj: Arc<ResolvedRepo>,
    pub(super) app: axum::Router,
}

/// `alice/proj`, with the branch `topic` ahead of `main` and a release of `v1`, that `bob` maintains.
pub(super) async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = ctx(&dir.path().join("elsewhere"));
    account(&elsewhere, "alice", None).await;
    account(&elsewhere, "bob", None).await;
    user(&elsewhere, "root", true).await;
    let proj = repo::create(&elsewhere, "alice/proj", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    let maintainer = Some(Permission::Maintainer);
    let _ = repo::set_permission(&elsewhere, &proj.uid, "bob", maintainer, Locale::En)
        .await
        .unwrap();
    let work = Work::new().await;
    work.commit(&[("f.txt", "one\n")], "first").await;
    git(work.path(), &["tag", "v1"]).await;
    git(work.path(), &["switch", "-q", "-c", "topic"]).await;
    work.commit(&[("g.txt", "two\n")], "second").await;
    git(work.path(), &["switch", "-q", "main"]).await;
    work.push(&proj, "refs/heads/main").await;
    let _ = release::create(&elsewhere, &proj, "v1", "One", "", false, false, "bob", Locale::En)
        .await
        .unwrap();
    let server = AppContext {
        backend: Arc::new(s3db::CachedBackend::new(
            elsewhere.backend(),
            s3db::CacheConfig::default(),
        )),
        cipher: Arc::clone(&elsewhere.cipher),
        ..ctx(&dir.path().join("server"))
    };
    World {
        _dir: dir,
        elsewhere: Arc::new(elsewhere),
        proj: Arc::new(proj),
        app: gitquarry_webui::webui::router(Arc::new(server)),
    }
}

impl World {
    /// The uid and the bearer secret of a new token of `owner`'s.
    async fn token(&self, owner: &str, scope: ApiScope) -> (String, String) {
        let (owner, _) = access::get_user(self.elsewhere.backend().as_ref(), &self.elsewhere.cipher, owner)
            .await
            .unwrap();
        let grant = ApiGrant {
            scopes: [scope].into(),
            ..ApiGrant::default()
        };
        let repos = BTreeMap::from([(self.proj.uid.clone(), Permission::Owner)]);
        let owner = owner.unwrap().uid;
        let (token, secret) = gitquarry_test_support::token_made_as_admin(
            &self.elsewhere,
            &owner,
            "agent",
            repos,
            grant,
            Lifetime::Default,
        )
        .await
        .unwrap()
        .unwrap();
        (token.uid.to_string(), secret)
    }

    /// `body` as bob's request, which loses `loss` before the first byte of it
    /// gets here.
    async fn send_as_bob(&self, request: axum::http::request::Builder, body: &'static str, loss: Loss) -> Page {
        let (token, secret) = self.token("bob", ApiScope::RepoAdmin).await;
        let (elsewhere, proj) = (Arc::clone(&self.elsewhere), Arc::clone(&self.proj));
        let lose = async move {
            match loss {
                Loss::Nothing => {}
                Loss::Token => pat::revoke(&elsewhere, &proj.uid, &token, true).await.unwrap(),
                Loss::Account => accounts::delete(&elsewhere, "bob").await.unwrap(),
                Loss::Grant => {
                    let _ = repo::set_permission(&elsewhere, &proj.uid, "bob", None, Locale::En)
                        .await
                        .unwrap();
                }
            }
        };
        let request = request.header(header::AUTHORIZATION, format!("Bearer {secret}"));
        send(&self.app, request.body(late(body, lose)).unwrap()).await
    }
}

/// `body`, sent once `first` is over. In a task of its own, or the other process
/// would write through the request's caches.
pub(super) fn late(body: impl Into<Bytes> + Send + 'static, first: impl Future<Output = ()> + Send + 'static) -> Body {
    Body::from_stream(futures::stream::once(async move {
        tokio::spawn(first).await.unwrap();
        Ok::<_, Infallible>(body.into())
    }))
}

fn assert_judged(page: &Page, loss: Loss, landed: bool) {
    let expected = match loss {
        Loss::Nothing => return assert!(page.status.is_success() && landed, "{}: {}", page.status, page.body),
        Loss::Token | Loss::Account => StatusCode::UNAUTHORIZED,
        Loss::Grant => StatusCode::NOT_FOUND,
    };
    assert_eq!(page.status, expected, "{loss:?}: {}", page.body);
    assert!(!landed, "{loss:?}: refused and done all the same");
}

#[tokio::test]
async fn a_settings_change_is_judged_when_its_body_is_in() {
    for loss in LOSSES {
        let w = world().await;
        let request = Request::patch(format!("/_api/v1/repos/{}", w.proj.uid));

        let page = w.send_as_bob(request, r#"{"description":"late"}"#, loss).await;

        let (config, _) = w.proj.remote.get_repo_config().await.unwrap();
        assert_judged(&page, loss, config.description.as_deref() == Some("late"));
        if loss == Loss::Nothing {
            let quota = |field| page.headers[field].to_str().unwrap().parse::<u32>().unwrap();
            let used = quota("ratelimit-limit") - quota("ratelimit-remaining");
            assert_eq!(used, 1, "one request counts once");
        }
    }
}

#[tokio::test]
async fn an_asset_is_judged_when_all_of_it_is_in() {
    for loss in LOSSES {
        let w = world().await;
        let request = Request::post(format!(
            "/_api/v1/repos/{}/releases/v1/assets?name=tool.bin",
            w.proj.uid
        ));

        let page = w.send_as_bob(request, "bytes", loss).await;

        let stored = release::get(&w.proj, "v1", true, Locale::En).await.unwrap();
        assert_judged(&page, loss, !stored.assets.is_empty());
    }
}

#[tokio::test]
async fn an_admin_demoted_before_the_body_is_in_creates_no_account() {
    let w = world().await;
    let (_, secret) = w.token("root", ApiScope::AdminWrite).await;
    let elsewhere = Arc::clone(&w.elsewhere);
    let demote = async move {
        // The token too is revoked when the role is taken off, but maybe not yet.
        set_admin(&elsewhere, "root", false).await;
    };
    let request = Request::post("/_api/v1/users")
        .header(header::AUTHORIZATION, format!("Bearer {secret}"))
        .body(late(r#"{"username":"dave"}"#, demote))
        .unwrap();

    let page = send(&w.app, request).await;

    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    let (dave, _) = access::get_user(w.elsewhere.backend().as_ref(), &w.elsewhere.cipher, "dave")
        .await
        .unwrap();
    assert!(dave.is_none());
}

/// Nobody reads megabytes for whoever has no token.
#[tokio::test]
async fn a_body_without_a_valid_token_is_not_read() {
    let w = world().await;
    let request = Request::patch(format!("/_api/v1/repos/{}", w.proj.uid))
        .body(late("{}", async { panic!("the body was read") }))
        .unwrap();

    assert_eq!(send(&w.app, request).await.status, StatusCode::UNAUTHORIZED);
}

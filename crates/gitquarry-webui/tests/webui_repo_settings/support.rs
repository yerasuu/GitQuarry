//! The instance every repo-settings test drives: a local bucket, real
//! password logins, and requests sent through `webui::router`.

use axum::body::Body;
use axum::http::{Request, header};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::storage::Backend;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::webhooks::DestinationPolicy;
use gitquarry_i18n::Locale;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::undeletable::{Undeletable, refusing_deletes};
pub use gitquarry_test_support::{Page, Session};
use std::sync::Arc;

pub const REPO: &str = "alice/proj";

pub struct Instance {
    _dir: tempfile::TempDir,
    pub ctx: Arc<AppContext>,
    pub app: axum::Router,
}

impl Instance {
    /// A password user (which switches login enforcement on) named `root`
    /// who is a global admin, `alice` who owns `alice/proj` through its
    /// namespace, and the repo itself.
    pub async fn new() -> Self {
        Self::with_webhooks(DestinationPolicy::default()).await
    }

    /// [`Self::new`] with `policy` as its `[webhooks]` section.
    pub async fn with_webhooks(policy: DestinationPolicy) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext {
            webhooks: policy,
            ..gitquarry_test_support::ctx(dir.path())
        });
        let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
        let instance = Self { _dir: dir, ctx, app };
        instance.user("root", true).await;
        instance.user("alice", false).await;
        let owner = gitquarry_core::domain::repo::resolve_owner_ref(&instance.ctx, "alice")
            .await
            .unwrap();
        gitquarry_core::domain::repo::create(&instance.ctx, REPO, None, owner, None, Visibility::Public)
            .await
            .unwrap()
            .unwrap();
        instance
    }

    /// From here on the bucket refuses to delete the keys under `prefix`.
    pub fn refuse_deletes(&mut self, prefix: &str) {
        let same_bucket = AppContext {
            backend: Arc::clone(&self.ctx.backend),
            cipher: Arc::clone(&self.ctx.cipher),
            ..gitquarry_test_support::ctx(&self._dir.path().join("refusing"))
        };
        self.ctx = Arc::new(refusing_deletes(same_bucket, prefix));
        self.app = gitquarry_webui::webui::router(Arc::clone(&self.ctx));
    }

    /// From here on an account may have `limit` repos.
    pub fn limit_repos(&mut self, limit: u32) {
        let same_bucket = AppContext {
            backend: Arc::clone(&self.ctx.backend),
            cipher: Arc::clone(&self.ctx.cipher),
            max_repos_per_account: std::num::NonZeroU32::new(limit),
            ..gitquarry_test_support::ctx(&self._dir.path().join("limited"))
        };
        self.ctx = Arc::new(same_bucket);
        self.app = gitquarry_webui::webui::router(Arc::clone(&self.ctx));
    }

    /// From here on every write under `prefix` loses to another writer.
    pub fn contest_writes(&mut self, prefix: &str) {
        let same_bucket = AppContext {
            backend: Undeletable::contested(Arc::clone(&self.ctx.backend), prefix),
            cipher: Arc::clone(&self.ctx.cipher),
            ..gitquarry_test_support::ctx(&self._dir.path().join("contested"))
        };
        self.ctx = Arc::new(same_bucket);
        self.app = gitquarry_webui::webui::router(Arc::clone(&self.ctx));
    }

    /// From here on the server reads the bucket through a cache, and answers with what is in
    /// it whatever the returned context, another process on the same bucket, writes.
    pub fn behind_a_cache(&mut self) -> AppContext {
        let same_bucket = |backend, dir: &str| AppContext {
            backend,
            cipher: Arc::clone(&self.ctx.cipher),
            ..gitquarry_test_support::ctx(&self._dir.path().join(dir))
        };
        let bucket = Arc::clone(&self.ctx.backend);
        let cached = s3db::CachedBackend::new(Arc::clone(&bucket), s3db::CacheConfig::default());
        let elsewhere = same_bucket(bucket, "elsewhere");
        self.ctx = Arc::new(same_bucket(Arc::new(cached), "server"));
        self.app = gitquarry_webui::webui::router(Arc::clone(&self.ctx));
        elsewhere
    }

    /// Another process does `action` to the repo right before the next write of its config.
    pub async fn before_the_next_save<F>(
        &mut self,
        action: impl FnOnce(AppContext, ResolvedRepo) -> F,
    ) -> Arc<Interrupted>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let same_bucket = |backend, dir: &str| AppContext {
            backend,
            cipher: Arc::clone(&self.ctx.cipher),
            ..gitquarry_test_support::ctx(&self._dir.path().join(dir))
        };
        let bucket = Arc::clone(&self.ctx.backend);
        let elsewhere = same_bucket(Arc::clone(&bucket), "elsewhere");
        let repo = elsewhere.resolve_repo(REPO).await.unwrap().unwrap();
        let config = format!("repos/{}/.conf/config.json", repo.uid);
        let action = action(elsewhere, repo);
        let interrupted = Arc::new(Interrupted::new(bucket, Before::Put, config, action));
        self.ctx = Arc::new(same_bucket(Arc::clone(&interrupted) as Arc<dyn Backend>, "server"));
        self.app = gitquarry_webui::webui::router(Arc::clone(&self.ctx));
        interrupted
    }

    pub async fn user(&self, username: &str, is_admin: bool) {
        gitquarry_test_support::user(&self.ctx, username, is_admin).await;
    }

    /// Through `domain::repo::set_permission`, the path the permission grid
    /// itself saves through, so the repo's permission index sees the grant.
    pub async fn grant(&self, username: &str, perm: Permission) {
        let uid = self.resolved().await.uid;
        let _ = gitquarry_core::domain::repo::set_permission(&self.ctx, &uid, username, Some(perm), Locale::En)
            .await
            .unwrap();
    }

    pub async fn user_with_perm(&self, username: &str, perm: Permission) {
        self.user(username, false).await;
        self.grant(username, perm).await;
    }

    pub async fn get(&self, path: &str, session: Option<&Session>) -> Page {
        Session::get_as(&self.app, path, session.map(|s| s.cookie.as_str())).await
    }

    /// Submits `fields` plus the session's own CSRF token.
    pub async fn post(&self, path: &str, session: &Session, fields: &[(&str, &str)]) -> Page {
        session.post(&self.app, path, fields).await
    }

    /// `POST /{repo}`, the one route every settings sub-form submits to.
    pub async fn save(&self, session: &Session, fields: &[(&str, &str)]) -> Page {
        self.post(&format!("/{REPO}"), session, fields).await
    }

    /// [`Self::save`] as `style/app.js` sends a `data-async` form.
    pub async fn save_async(&self, session: &Session, fields: &[(&str, &str)]) -> Page {
        let form = form_urlencoded::Serializer::new(String::new())
            .append_pair("csrf", &session.csrf)
            .extend_pairs(fields)
            .finish();
        let request = Request::post(format!("/{REPO}"))
            .header(header::COOKIE, &session.cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header("x-gq-async", "1")
            .body(Body::from(form))
            .unwrap();
        gitquarry_test_support::send(&self.app, request).await
    }

    /// A real password login. The CSRF token comes from an account page
    /// every logged-in user can open, since only admins can open the repo
    /// settings GET but maintainers may still POST to it.
    pub async fn login(&self, username: &str) -> Session {
        Session::login(&self.app, username).await
    }

    pub async fn resolved(&self) -> gitquarry_core::app::ResolvedRepo {
        self.ctx.resolve_repo(REPO).await.unwrap().unwrap()
    }

    pub async fn config(&self) -> gitquarry_core::storage::entities::RepoConfig {
        self.resolved().await.remote.get_repo_config().await.unwrap().0
    }

    /// Branch-picking forms only read ref names out of the manifest, so
    /// placeholder shas stand in for pushed commits.
    /// [`REPO`] with another owner on record, or none, and no date it was made.
    pub async fn set_owner(&self, owner: Option<gitquarry_core::storage::entities::OwnerRef>) {
        let repo = self.resolved().await;
        let (mut config, etag) = repo.remote.get_repo_config().await.unwrap();
        config.owner = owner;
        config.created_at = None;
        let _ = gitquarry_core::storage::settings::put_repo_config(
            self.ctx.backend().as_ref(),
            repo.uid.as_str(),
            &config,
            etag.as_deref(),
            &self.ctx.cipher,
        )
        .await
        .unwrap();
    }

    pub async fn set_refs(&self, refs: &[&str], head: Option<&str>) {
        let remote = self.resolved().await.remote;
        let (_, etag) = remote.get_manifest().await.unwrap();
        let manifest = gitquarry_core::storage::remote::Manifest {
            refs: refs.iter().map(|r| (r.to_string(), "0".repeat(40))).collect(),
            head: head.map(str::to_string),
        };
        let cas = remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
        assert!(matches!(cas, gitquarry_core::storage::Cas::Ok));
    }
}

pub fn settings_url(view: &str) -> String {
    format!("/{REPO}?view={view}")
}

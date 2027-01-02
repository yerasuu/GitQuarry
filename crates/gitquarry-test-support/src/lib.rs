//! Fixtures every crate's `tests/` shares: a local redb bucket and the
//! `AppContext` over it, real git history, HTTP helpers for routers, a real
//! tracker process, and a software WebAuthn authenticator.
//! Built only on the crates' public APIs, so a test using this still tests
//! exactly the shipped surface. Never a dependency of anything but tests.

pub mod authenticator;
pub mod bucket_reads;
pub mod counted;
pub mod crossed;
pub mod fake_gitea;
pub mod fake_github;
pub mod fake_gitlab;
pub mod fake_idp;
mod fake_peer;
mod fake_proxy;
pub mod fake_s3;
mod git;
mod git_flood;
mod gpg;
pub mod in_process;
pub mod interrupted;
pub mod leaving_client;
mod logs;
pub mod module_process;
pub mod namespaces;
pub mod private_file;
mod routes;
mod ssh_server;
mod tracker;
pub mod undeletable;
mod web;
pub mod webhooks;

pub use fake_peer::serve_fake_peer;
pub use fake_proxy::FakeProxy;
pub use git::{Work, git};
pub use git_flood::{FLOOD_ERROR, Flood, ManyRefs, flooding_remote, many_refs_remote, work_remote};
pub use gpg::GpgHome;
pub use logs::{debug_lines, warnings, warnings_and_errors};
pub use routes::registered_routes;
pub use ssh_server::ssh_server;
pub use tracker::{
    CoreApiPort, TrackerFixture, background_done, blank_board, serve_core_tracker_api, spawn_counted_tracker,
    spawn_tracker, tracker_fixture,
};
pub use web::{Page, Session, post_form, send};

use futures::future::BoxFuture;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::domain::user::{self, NewUser};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, PersonalAccessToken};
use gitquarry_core::auth::token_permissions::{Level, Subject};
use gitquarry_core::config::{LocalEngine, LocalParams};
use gitquarry_core::crypto::Cipher;
use gitquarry_core::maintenance::repack::KeptObject;
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig};
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas, REPOS_PREFIX};
use s3db::Entity;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Every password user [`user`] creates logs in with this.
pub const PASSWORD: &str = "correct horse battery staple";

pub fn backend(root: &Path) -> Arc<dyn Backend> {
    Arc::new(s3db::LocalBackend::new(&LocalParams::new(
        root.to_string_lossy(),
        LocalEngine::Redb,
    )))
}

/// The public half of an `ssh-mldsa44-ed25519` key made by OpenSSH 10.6's
/// `ssh-keygen`, whose private half was thrown away.
pub const HYBRID_PUBKEY: &str = include_str!("mldsa44_ed25519.pub");

/// The deprecated `files` engine, for a bucket whose config names it:
/// [`backend`] refuses a directory that holds `files` data.
pub fn files_backend(root: &Path) -> Arc<dyn Backend> {
    #[allow(deprecated)]
    let params = LocalParams::new(root.to_string_lossy(), LocalEngine::Files);
    gitquarry_config::open_bucket(&s3db::BackendConfig::Local(params)).expect("opening the files engine")
}

/// Argon2id is deliberately slow, so this is derived once per process.
pub fn cipher() -> Arc<Cipher> {
    static CIPHER: std::sync::LazyLock<Arc<Cipher>> = std::sync::LazyLock::new(|| {
        Arc::new(Cipher::derive("test passphrase", &[7u8; s3db_crypto::SALT_LEN]).expect("deriving the test cipher"))
    });
    Arc::clone(&CIPHER)
}

/// An instance over a fresh bucket under `root`, with every optional feature
/// off. A test that needs one on overrides just that field:
/// `AppContext { federation: Some(..), ..ctx(root) }`.
pub fn ctx(root: &Path) -> AppContext {
    AppContext {
        bucket: "test".to_string(),
        ssh_bind: "127.0.0.1:2222".to_string(),
        mirrors_root: root.join("mirrors"),
        config_path: root.join("gitquarry.toml"),
        exe_path: root.join("gitquarry"),
        backend: backend(&root.join("bucket")),
        locks: Default::default(),
        names_in_creation: Default::default(),
        copy_slots: Default::default(),
        incoming_bytes: Default::default(),
        cipher: cipher(),
        mirror_max_age: Duration::from_secs(60),
        mirror_max_size_bytes: 0,
        mirror_large_repo_threshold_bytes: u64::MAX,
        oidc: None,
        search_rate_limiter: Default::default(),
        tracker_write_rate_limiter: Default::default(),
        remote_merges_rate_limiter: Default::default(),
        login_attempts: Default::default(),
        gq_logins: Default::default(),
        username_lookups: Default::default(),
        git_rate_limiter: Default::default(),
        suggest_rate_limiter: Default::default(),
        api_limits: Default::default(),
        lfs_limits: Default::default(),
        federation: None,
        tracker: None,
        artifacts: None,
        web_enabled: true,
        ssh_hybrid_host_key: true,
        push_create: None,
        max_repos_per_account: None,
        trust_forwarded_for: false,
        webhooks: Default::default(),
        mirror_asset_trust: Default::default(),
        mirror_pack_memory: None,
        events: Default::default(),
        mirror_sync: None,
        visible_repo_uids_cache: Default::default(),
        home_page_cache: Default::default(),
        shutdown: Default::default(),
        readiness: Default::default(),
    }
}

/// What a backup is given to read a repo's restorable refs with when the test has
/// no external mirror: there are none.
pub fn no_kept_objects<'a>(
    _backend: &'a dyn Backend,
    _cipher: &'a Cipher,
    _uid: &'a Uid,
) -> BoxFuture<'a, anyhow::Result<Vec<KeptObject>>> {
    Box::pin(async { Ok(Vec::new()) })
}

/// [`ctx`] with `[federation] allow_insecure_peers = true`, for a test whose
/// fake peer is plain http on loopback. Federation itself sits on an
/// unreachable port: nothing here calls it.
pub fn lab_peers(root: &Path) -> AppContext {
    AppContext {
        federation: Some(gitquarry_core::app::FederationLink {
            base_url: "http://127.0.0.1:9".to_string(),
            internal_token: "unused".to_string(),
            http: reqwest::Client::new(),
            peer_transport: gitquarry_core::peer_guard::PeerTransport::AllowInsecure,
        }),
        ..ctx(root)
    }
}

/// `ctx` with `app` as its federation, which core stops waiting for after a
/// second. With `Router::new().fallback(std::future::pending::<()>)` it gets
/// every request and answers none.
pub async fn federation_served_by(ctx: AppContext, app: axum::Router) -> AppContext {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binding a loopback port");
    let addr = listener.local_addr().expect("the port just bound");
    tokio::spawn(async move { axum::serve(listener, app).await });
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(1))
        .build()
        .expect("building an http client");
    AppContext {
        federation: Some(gitquarry_core::app::FederationLink {
            base_url: format!("http://{addr}"),
            internal_token: "unused".to_string(),
            http,
            peer_transport: gitquarry_core::peer_guard::PeerTransport::SecureOnly,
        }),
        ..ctx
    }
}

/// The live, public repo `full_name`, of whoever has its namespace when this is
/// called, with its config but no manifest, as one nothing was pushed to: a test
/// puts its own refs with a create-only write. `AppContext::create_repo` alone leaves
/// no config, and nothing serves that.
pub async fn repo(ctx: &AppContext, full_name: &str) -> ResolvedRepo {
    let resolved = ctx
        .create_repo(full_name)
        .await
        .expect("claiming the repo's name")
        .expect("the repo's name is free");
    let owner = gitquarry_core::domain::repo::namespace_owner(ctx, full_name)
        .await
        .expect("reading the repo's namespace");
    store_config(ctx.backend().as_ref(), &ctx.cipher, &resolved.uid, full_name, owner).await;
    resolved
}

/// Stores the default config, a live and public repo's with no owner, for one a
/// test built from a bare `Remote`.
pub async fn repo_config(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, full_name: &str) {
    store_config(backend, cipher, uid, full_name, None).await;
}

async fn store_config(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, full_name: &str, owner: Option<OwnerRef>) {
    let config = RepoConfig {
        uid: uid.clone(),
        full_name: full_name.to_string(),
        owner,
        ..Default::default()
    };
    let stored = settings::put_repo_config(backend, uid.as_str(), &config, None, cipher)
        .await
        .expect("writing the repo's config");
    assert_eq!(stored, Cas::Ok, "{full_name} already has a config");
}

/// Archives the repo, or unarchives it, as saving its settings does.
pub async fn set_archived(ctx: &AppContext, resolved: &ResolvedRepo, archived: bool) {
    let (config, etag) = resolved.remote.get_repo_config().await.expect("reading the config");
    let config = RepoConfig { archived, ..config };
    let stored = settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .expect("writing the repo's config");
    assert_eq!(stored, Cas::Ok, "the config changed meanwhile");
}

/// Creates the account in `ctx`'s bucket as with federation off: the fake one of
/// most tests can't revoke tokens, and a creation refuses to go on without that.
async fn create_account(ctx: &AppContext, new_user: NewUser<'_>) -> anyhow::Result<Option<Cas>> {
    let username = new_user.username;
    let created = if ctx.federation.is_none() {
        user::create(ctx, new_user, &mut Vec::new()).await?
    } else {
        let root = tempfile::tempdir()?;
        let without_federation = AppContext {
            backend: Arc::clone(&ctx.backend),
            cipher: Arc::clone(&ctx.cipher),
            ..self::ctx(root.path())
        };
        user::create(&without_federation, new_user, &mut Vec::new()).await?
    };
    if created == Some(Cas::Ok) {
        created_on(ctx, username, Some(LONG_AGO)).await;
    }
    Ok(created)
}

/// When the accounts of the tests were created: a record that only has a name is
/// theirs if it is newer, and one of the same second as the account is nobody's.
const LONG_AGO: &str = "2020-01-01T00:00:00Z";

/// Leaves `username` as if created at `date`, or, with `None`, by a release that
/// didn't record it.
pub async fn created_on(ctx: &AppContext, username: &str, date: Option<&str>) {
    use gitquarry_core::auth::access;
    let backend = ctx.backend();
    let (stored, etag) = access::get_user(backend.as_ref(), &ctx.cipher, username)
        .await
        .expect("reading the test account");
    let mut account = stored.expect("the test account exists");
    account.created_at = date.map(str::to_string);
    let put = access::put_user(backend.as_ref(), &ctx.cipher, &account, etag.as_deref()).await;
    assert_eq!(put.expect("storing the test account"), Cas::Ok);
}

/// Writes a mirror's record as given, past the validation that only lets the URL
/// of a real forge in: a run goes by what is stored, so that is where a local
/// target has to be.
pub async fn store_mirror(ctx: &AppContext, uid: &Uid, id: &str, record: &(impl serde::Serialize + Sync)) {
    store_record(ctx, format!("{REPOS_PREFIX}/{uid}/mirrors"), id, record).await;
}

/// [`store_mirror`], for a publish mirror.
pub async fn store_publish_mirror(ctx: &AppContext, uid: &Uid, id: &str, record: &(impl serde::Serialize + Sync)) {
    store_record(ctx, format!("{REPOS_PREFIX}/{uid}/publish-mirrors"), id, record).await;
}

async fn store_record(ctx: &AppContext, collection: String, id: &str, record: &(impl serde::Serialize + Sync)) {
    let records = s3db::Collection::new_owned(collection).without_history();
    let backend = ctx.backend();
    let (_, etag) = records
        .get::<serde::de::IgnoredAny>(backend.as_ref(), &ctx.cipher, id)
        .await
        .expect("reading the mirror's record");
    let cas = records
        .put(backend.as_ref(), &ctx.cipher, id, record, etag.as_deref())
        .await
        .expect("writing the mirror's record");
    assert_eq!(cas, Cas::Ok);
}

/// A user who logs in with [`PASSWORD`]. The first one switches login
/// enforcement on for the whole instance.
pub async fn user(ctx: &AppContext, username: &str, is_admin: bool) {
    let new_user = NewUser {
        username,
        email: None,
        pubkey: None,
        password_plain: Some(PASSWORD),
        is_admin,
        repos_field: "",
        locale: gitquarry_i18n::Locale::En,
    };
    let _ = create_account(ctx, new_user)
        .await
        .expect("creating the test user")
        .expect("test username already taken");
}

/// A user with no password, so login enforcement stays off and no Argon2
/// hash is paid for — for tests about the account itself rather than about
/// logging in. `email` is claimed as the primary address.
pub async fn account(ctx: &AppContext, username: &str, email: Option<&str>) -> gitquarry_core::auth::entities::User {
    let new_user = NewUser {
        username,
        email: email.map(str::to_string),
        pubkey: None,
        password_plain: None,
        is_admin: false,
        repos_field: "",
        locale: gitquarry_i18n::Locale::En,
    };
    let _ = create_account(ctx, new_user)
        .await
        .expect("creating the test account")
        .expect("test username already taken");
    gitquarry_core::auth::access::get_user(ctx.backend().as_ref(), &ctx.cipher, username)
        .await
        .expect("reading the test account back")
        .0
        .expect("the test account was just created")
}

/// `calm`'s bucket, where a repo with no namespace takes `username` while the
/// account is being created, too late for the check that comes first, so the
/// creation is undone. `root` is for what isn't in the bucket.
pub fn name_taken_meanwhile(calm: Arc<AppContext>, username: &str, root: &Path) -> AppContext {
    let reservation = gitquarry_core::auth::access::namespace_reservation_key(username).expect("a valid username");
    let (bucket, name) = (Arc::clone(&calm.backend), username.to_string());
    let taken = async move {
        let private = gitquarry_core::storage::entities::Visibility::Private;
        gitquarry_core::domain::repo::create(&calm, &name, None, None, None, private)
            .await
            .expect("creating the repo")
            .expect("the name is free until then");
    };
    let before = interrupted::Before::Put;
    AppContext {
        backend: Arc::new(interrupted::Interrupted::new(bucket, before, reservation, taken)),
        ..ctx(root)
    }
}

/// Stores an avatar for `username`, who must exist.
pub async fn avatar(ctx: &AppContext, username: &str) {
    let picture = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(picture.path(), b"\x89PNG\r\n\x1a\n").unwrap();
    let stored = user::set_avatar(
        ctx,
        username,
        "image/png",
        picture.path(),
        gitquarry_i18n::Locale::DEFAULT,
    );
    assert_eq!(stored.await.unwrap(), Cas::Ok);
}

/// Who the avatar images in the bucket belong to, one name per image.
pub async fn avatar_owners(backend: &dyn Backend) -> Vec<String> {
    let keys = gitquarry_core::storage::list_all_keys(backend, "avatars/")
        .await
        .unwrap();
    keys.iter()
        .filter_map(|key| key.rsplit('/').next())
        .map(str::to_string)
        .collect()
}

/// A federation process over a fresh bucket under `root`, whose `core`
/// client points at `core_url` (an unreachable port when the test never
/// calls core), with `allow_insecure_peers` on.
pub fn federation_state(root: &Path, core_url: &str) -> Arc<gitquarry_federation::state::FederationState> {
    let bucket = root.join("bucket");
    Arc::new(gitquarry_federation::state::FederationState {
        backend: backend(&bucket),
        cipher: cipher(),
        core: gitquarry_federation::core_client::CoreClient::new(core_url.to_string(), "unused".to_string())
            .expect("building the federation core client"),
        gossip: Default::default(),
        self_announce: None,
        rate_limiter: Default::default(),
        rate_limit_public_max: 60,
        rate_limit_public_window: Duration::from_secs(60),
        rate_limit_token_max: 120,
        rate_limit_token_window: Duration::from_secs(60),
        rate_limit_peer_override_by_ip: true,
        peer_overrides: Default::default(),
        // Every fake peer the tests stand up is plain http on loopback; a
        // test about the https-only default sets `SecureOnly` itself.
        peer_transport: gitquarry_federation::validate::PeerTransport::AllowInsecure,
        peer_repos: Default::default(),
    })
}

/// The account `username` as the owner of a federation token, for a test where no
/// core looks that account up. Its uid is the name and `-uid`.
pub fn token_owner(username: &str) -> gitquarry_federation::entities::TokenOwner {
    gitquarry_federation::entities::TokenOwner {
        username: username.to_string(),
        uid: format!("{username}-uid").into(),
    }
}

/// Stores the API token `uid` as releases up to 0.8.0 did: `scopes` by name, and
/// none of the fields they don't know.
pub async fn stored_by_names(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, scopes: &[ApiScope]) {
    let (token, etag) = PersonalAccessToken::get(backend, cipher, uid.as_str()).await.unwrap();
    let mut token = token.unwrap();
    token.api = Some(ApiGrant {
        scopes: scopes.iter().copied().collect(),
        paths: token.api.unwrap().paths,
        ..ApiGrant::default()
    });
    let stored = token.put(backend, cipher, etag.as_deref()).await.unwrap();
    assert_eq!(stored, Cas::Ok);
}

/// Adds `levels` to what the API token `uid` holds, past what making or editing
/// one refuses: how a record written before that refusal looks.
pub async fn stored_holding(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, levels: &[(Subject, Level)]) {
    let (token, etag) = PersonalAccessToken::get(backend, cipher, uid.as_str()).await.unwrap();
    let mut token = token.unwrap();
    let mut grant = token.api.unwrap().translated().into_owned();
    grant.permissions.extend(levels.iter().copied());
    token.api = Some(grant);
    let stored = token.put(backend, cipher, etag.as_deref()).await.unwrap();
    assert_eq!(stored, Cas::Ok);
}

/// Leaves the API token `uid` as builds between 0.8.0 and 0.9.0 stored one with
/// `account:write`, which ran its owner's groups then.
pub async fn stored_running_groups(backend: &dyn Backend, cipher: &Cipher, uid: &Uid) {
    let tokens = PersonalAccessToken::COLLECTION;
    let (token, etag) = tokens
        .get::<serde_json::Value>(backend, cipher, uid.as_str())
        .await
        .unwrap();
    let mut token = token.unwrap();
    token["api"] = serde_json::json!({
        "scopes": [],
        "permissions": { "profile": "write", "tokens": "write", "groups": "write" },
        "groups": "own",
    });
    let stored = tokens
        .put(backend, cipher, uid.as_str(), &token, etag.as_deref())
        .await
        .unwrap();
    assert_eq!(stored, Cas::Ok);
}

/// Makes `username` an instance admin, or no longer one, as `/_users` does.
pub async fn set_admin(ctx: &AppContext, username: &str, is_admin: bool) {
    use gitquarry_core::auth::access;
    let backend = ctx.backend();
    let (stored, etag) = access::get_user(backend.as_ref(), &ctx.cipher, username)
        .await
        .expect("reading the test account");
    let mut account = stored.expect("the test account exists");
    account.is_admin = is_admin;
    let put = access::put_user(backend.as_ref(), &ctx.cipher, &account, etag.as_deref()).await;
    assert_eq!(put.expect("storing the test account"), Cas::Ok);
}

/// `pat::create_api` for an owner who is an instance admin while the token is made,
/// and afterwards whatever they were: the only way for anybody else to have a token
/// with permissions over the instance.
pub async fn token_made_as_admin(
    ctx: &AppContext,
    owner: &Uid,
    label: &str,
    repos: std::collections::BTreeMap<Uid, gitquarry_core::auth::entities::Permission>,
    grant: ApiGrant,
    lifetime: gitquarry_core::auth::domain::pat::Lifetime,
) -> anyhow::Result<Option<(PersonalAccessToken, String)>> {
    use gitquarry_core::auth::{access, domain::pat};
    let demoted = access::resolve_user_uid(ctx.latest_backend().as_ref(), &ctx.cipher, owner)
        .await?
        .filter(|user| !user.is_admin);
    if let Some(user) = &demoted {
        set_admin(ctx, &user.username, true).await;
    }
    let made = pat::create_api(ctx, owner, label, repos, grant, lifetime).await;
    if let Some(user) = &demoted {
        set_admin(ctx, &user.username, false).await;
    }
    made
}

/// Stores the token `uid` with the ceiling on `repo` that no token is given now:
/// `guest`, as tokens up to 0.8.0 could have.
pub async fn stored_as_guest(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, repo: &Uid) {
    let (token, etag) = PersonalAccessToken::get(backend, cipher, uid.as_str()).await.unwrap();
    let mut token = token.unwrap();
    let guest = gitquarry_core::auth::entities::Permission::Guest;
    token.scopes.insert(repo.clone(), guest);
    let stored = token.put(backend, cipher, etag.as_deref()).await.unwrap();
    assert_eq!(stored, Cas::Ok);
}

/// `count` git tokens of `owner` that read `repo`.
pub async fn git_tokens(ctx: &AppContext, owner: &Uid, repo: &Uid, count: usize) -> Vec<PersonalAccessToken> {
    use gitquarry_core::auth::domain::pat::{self, Lifetime};
    let reporter = gitquarry_core::auth::entities::Permission::Reporter;
    let mut tokens = Vec::with_capacity(count);
    for n in 0..count {
        let scopes = std::collections::BTreeMap::from([(repo.clone(), reporter)]);
        let made = pat::create(ctx, owner, &format!("t{n}"), scopes, Lifetime::Default).await;
        let (token, _secret) = made.expect("making a token").expect("a fresh uid");
        tokens.push(token);
    }
    tokens
}

/// Leaves the token `uid` as if it had expired `days` ago.
pub async fn expired_days_ago(ctx: &AppContext, uid: &Uid, days: u32) {
    use gitquarry_wire::time::{format_unix_secs, unix_secs};
    let backend = ctx.backend();
    let (token, etag) = PersonalAccessToken::get(backend.as_ref(), &ctx.cipher, uid.as_str())
        .await
        .unwrap();
    let mut token = token.unwrap();
    token.expires_at = Some(format_unix_secs(unix_secs() - u64::from(days) * 86400));
    let stored = token.put(backend.as_ref(), &ctx.cipher, etag.as_deref()).await.unwrap();
    assert_eq!(stored, Cas::Ok);
}

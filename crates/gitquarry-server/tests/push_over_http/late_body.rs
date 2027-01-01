//! Pushes and Git LFS writes whose body is slow to arrive, with what lets them
//! through taken away by another process meanwhile: they are judged by what is
//! stored once the body is in.

use super::abandoned_ssh_push::{SshLog, receive_pack_command, serve_ssh, tools_available};
use super::refused_refs::push_body;
use super::{app, new_repo_in, push_trunk_and_side, server_ctx};
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use gitquarry_core::app::{AppContext, FederationLink, REQUEST_BACKEND, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::domain::user as accounts;
use gitquarry_core::auth::entities::{Permission, PersonalAccessToken};
use gitquarry_core::domain::{release, repo};
use gitquarry_core::storage::lfs_locks::{CreatedLock, create_lock, list_locks};
use gitquarry_core::storage::settings;
use gitquarry_i18n::Locale;
use gitquarry_test_support::leaving_client::HeldWrite;
use gitquarry_test_support::{PASSWORD, Page, Work, git, send};
use gitquarry_wire::Uid;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Loss {
    Nothing,
    Token,
    Password,
    Key,
    Account,
    /// The account deleted, and another one made under its name with the same
    /// password and grant.
    Successor,
    Grant,
    /// The repo renamed, which takes nothing away.
    Name,
    /// The repo archived, which the hook of a push looks at by itself.
    Archived,
    Repo,
}

const LFS_LOSSES: [Loss; 9] = [
    Loss::Nothing,
    Loss::Name,
    Loss::Token,
    Loss::Password,
    Loss::Account,
    Loss::Successor,
    Loss::Grant,
    Loss::Archived,
    Loss::Repo,
];

/// The oid of `hello`.
const OID: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

pub(super) struct World {
    pub(super) dir: tempfile::TempDir,
    pub(super) server: Arc<AppContext>,
    /// Another process on the same bucket.
    pub(super) elsewhere: Arc<AppContext>,
    /// `alice/proj`, as `elsewhere` has it.
    pub(super) proj: Arc<ResolvedRepo>,
    pub(super) work: Work,
    /// Where alice pushes to.
    pub(super) url: String,
}

/// `alice/proj`, with the branches `trunk` and `side`, that `bob` develops.
pub(super) async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let server = server_ctx(dir.path()).await;
    world_on(dir, server).await
}

/// [`world`], served by `server`, which keeps its bucket in `dir`.
pub(super) async fn world_on(dir: tempfile::TempDir, server: AppContext) -> World {
    let (server, url) = new_repo_in(server).await;
    let work = push_trunk_and_side(&url).await;
    let elsewhere = AppContext {
        backend: gitquarry_test_support::files_backend(&dir.path().join("bucket")),
        cipher: Arc::clone(&server.cipher),
        ..gitquarry_test_support::ctx(&dir.path().join("elsewhere"))
    };
    let proj = elsewhere.resolve_repo("alice/proj").await.unwrap().unwrap();
    new_bob(&elsewhere, &proj).await;
    World {
        dir,
        server,
        elsewhere: Arc::new(elsewhere),
        proj: Arc::new(proj),
        work,
        url,
    }
}

async fn new_bob(ctx: &AppContext, proj: &ResolvedRepo) {
    gitquarry_test_support::user(ctx, "bob", false).await;
    let _ = repo::set_permission(ctx, &proj.uid, "bob", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
}

pub(super) async fn lose(ctx: &AppContext, proj: &ResolvedRepo, loss: Loss) {
    let (bob, _) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "bob")
        .await
        .unwrap();
    let bob = bob.unwrap();
    match loss {
        Loss::Nothing => {}
        Loss::Token => {
            let tokens = access::list_tokens_for_owner(ctx.backend().as_ref(), &ctx.cipher, &bob.uid)
                .await
                .unwrap();
            assert_eq!(tokens.len(), 1);
            pat::revoke(ctx, &bob.uid, tokens[0].uid.as_str(), false).await.unwrap();
        }
        Loss::Password => {
            let _ = accounts::set_password(ctx, "bob", Some("another long password"), Locale::En)
                .await
                .unwrap();
        }
        Loss::Key => {
            let fingerprint = access::key_fingerprint(&bob.pubkeys[0]).unwrap();
            let _ = accounts::remove_pubkey(ctx, "bob", &fingerprint, Locale::En)
                .await
                .unwrap();
        }
        Loss::Account => accounts::delete(ctx, "bob").await.unwrap(),
        Loss::Successor => {
            accounts::delete(ctx, "bob").await.unwrap();
            new_bob(ctx, proj).await;
        }
        Loss::Grant => {
            let _ = repo::set_permission(ctx, &proj.uid, "bob", None, Locale::En)
                .await
                .unwrap();
        }
        Loss::Name => {
            let owner = repo::resolve_owner_ref(ctx, "alice").await.unwrap().unwrap();
            let renamed = repo::rename(ctx, proj, "alice/proj", "alice/renamed", owner, None, Locale::En).await;
            assert_eq!(renamed.unwrap().as_deref(), Some("alice/renamed"));
        }
        Loss::Archived => {
            let (mut config, etag) = proj.remote.get_repo_config().await.unwrap();
            config.archived = true;
            let _ = settings::put_repo_config(
                ctx.backend().as_ref(),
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
    /// The `Authorization` of bob's request: his password if `loss` is about
    /// it or his account, a new token otherwise.
    async fn authorization(&self, loss: Loss) -> String {
        format!("Basic {}", BASE64.encode(self.credentials(loss).await))
    }

    /// `bob:` and the secret of [`Self::authorization`].
    pub(super) async fn credentials(&self, loss: Loss) -> String {
        match loss {
            Loss::Password | Loss::Account | Loss::Successor => format!("bob:{PASSWORD}"),
            _ => {
                let (_, secret) = self.token("bob", Permission::Owner).await;
                format!("bob:{secret}")
            }
        }
    }

    pub(super) async fn uid_of(&self, username: &str) -> Uid {
        let (user, _) = access::get_user(self.elsewhere.backend().as_ref(), &self.elsewhere.cipher, username)
            .await
            .unwrap();
        user.unwrap().uid
    }

    /// A new git token of `username`'s for the repo, and its secret.
    pub(super) async fn token(&self, username: &str, ceiling: Permission) -> (PersonalAccessToken, String) {
        let owner = self.uid_of(username).await;
        let repos = BTreeMap::from([(self.proj.uid.clone(), ceiling)]);
        pat::create(&self.elsewhere, &owner, "git", repos, Lifetime::Default)
            .await
            .unwrap()
            .unwrap()
    }

    /// `body` as bob's request for `endpoint`, which loses `loss` before the
    /// first byte of it gets to the server.
    async fn send_as_bob(&self, method: &str, endpoint: &str, body: impl Into<Vec<u8>>, loss: Loss) -> Page {
        let (elsewhere, proj) = (Arc::clone(&self.elsewhere), Arc::clone(&self.proj));
        let request = Request::builder()
            .method(method)
            .uri(format!("/alice/proj/{endpoint}"))
            .header(header::AUTHORIZATION, self.authorization(loss).await)
            .body(late(body, async move { lose(&elsewhere, &proj, loss).await }))
            .unwrap();
        send(&app(Arc::clone(&self.server)), request).await
    }

    /// What `git push` sends to move `side` to a new commit, whose objects are
    /// on the server already, and that commit.
    pub(super) async fn push_to_side(&self) -> (Vec<u8>, String) {
        let old = git(self.work.path(), &["rev-parse", "side"]).await;
        git(self.work.path(), &["switch", "-q", "side"]).await;
        let new = self.work.commit(&[("a.txt", "two\n")], "second").await;
        git(self.work.path(), &["push", "-q", &self.url, "side:refs/heads/next"]).await;
        let body = push_body(&self.work, &[format!("{old} {new} refs/heads/side")]);
        (body, new)
    }

    pub(super) async fn side(&self) -> String {
        self.proj.remote.get_manifest().await.unwrap().0.refs["refs/heads/side"].clone()
    }

    async fn locks(&self) -> usize {
        let elsewhere = &self.elsewhere;
        let locks = list_locks(&elsewhere.backend(), &elsewhere.cipher, &self.proj.uid).await;
        locks.unwrap().len()
    }
}

/// `body`, sent once `first` is over. In a task of its own, as another process
/// has none of the request's caches.
fn late(body: impl Into<Vec<u8>>, first: impl Future<Output = ()> + Send + 'static) -> Body {
    let body = body.into();
    Body::from_stream(futures::stream::once(async move {
        tokio::spawn(first).await.unwrap();
        Ok::<_, Infallible>(body)
    }))
}

fn assert_judged(page: &Page, loss: Loss, landed: bool) {
    let expected = match loss {
        Loss::Nothing | Loss::Name => {
            return assert!(
                page.status.is_success() && landed,
                "{loss:?}: {}: {}",
                page.status,
                page.body
            );
        }
        Loss::Token | Loss::Password | Loss::Key | Loss::Account | Loss::Successor => StatusCode::UNAUTHORIZED,
        Loss::Archived => StatusCode::FORBIDDEN,
        Loss::Grant | Loss::Repo => StatusCode::NOT_FOUND,
    };
    assert!(!landed, "{loss:?}: done all the same, {}", page.status);
    assert_eq!(page.status, expected, "{loss:?}: {}", page.body);
}

#[tokio::test]
async fn a_push_is_judged_when_its_pack_is_in() {
    for loss in [
        Loss::Nothing,
        Loss::Name,
        Loss::Token,
        Loss::Password,
        Loss::Account,
        Loss::Successor,
        Loss::Grant,
        Loss::Repo,
    ] {
        let w = world().await;
        let (body, new) = w.push_to_side().await;

        let page = w.send_as_bob("POST", "git-receive-pack", body, loss).await;

        assert_judged(&page, loss, w.side().await == new);
    }
}

/// Another push may keep the repo's mirror for as long as its client likes.
#[tokio::test]
async fn a_push_is_judged_when_its_turn_comes() {
    let w = world().await;
    let (body, new) = w.push_to_side().await;
    let served = w.server.resolve_repo("alice/proj").await.unwrap().unwrap();
    let other_push = w.server.open_mirror(&served).await.unwrap();

    // The body is only asked for once the credential has been accepted.
    let (accepted, is_accepted) = tokio::sync::oneshot::channel();
    let request = Request::post("/alice/proj/git-receive-pack")
        .header(header::AUTHORIZATION, w.authorization(Loss::Grant).await)
        .body(late(body, async move { accepted.send(()).unwrap() }))
        .unwrap();
    let server = app(Arc::clone(&w.server));
    let first = send(&server, request);
    let then = async {
        is_accepted.await.unwrap();
        // The time to receive the pack and wait for the mirror, which nothing
        // here can see.
        tokio::time::sleep(Duration::from_millis(500)).await;
        lose(&w.elsewhere, &w.proj, Loss::Grant).await;
        drop(other_push);
    };
    let (page, ()) = tokio::join!(first, then);

    assert_judged(&page, Loss::Grant, w.side().await == new);
}

#[tokio::test]
async fn an_lfs_object_is_judged_when_all_of_it_is_in() {
    for loss in LFS_LOSSES {
        let w = world().await;

        let page = w
            .send_as_bob("PUT", &format!("info/lfs/objects/{OID}"), "hello", loss)
            .await;

        let stored = w.proj.remote.lfs_object_exists(OID).await.unwrap();
        assert_judged(&page, loss, stored);
    }
}

/// Leaves alice's quota with room for `bytes` more than she uses.
async fn leave_room(ctx: &AppContext, bytes: u64) {
    let alice = repo::resolve_owner_ref(ctx, "alice").await.unwrap().unwrap();
    let used = settings::sum_owner_repo_bytes(ctx.backend().as_ref(), &ctx.cipher, &alice).await;
    let limit = Some(used.unwrap() + bytes);
    let _ = accounts::set_storage_quota(ctx, "alice", limit, Locale::En)
        .await
        .unwrap();
}

impl World {
    async fn upload(&self, content: &'static str) -> Page {
        let endpoint = format!("info/lfs/objects/{}", oid(content));
        self.send_as_bob("PUT", &endpoint, content, Loss::Nothing).await
    }

    async fn holds(&self, content: &str) -> bool {
        self.proj.remote.lfs_object_exists(&oid(content)).await.unwrap()
    }
}

/// `page` is what git-lfs shows its user as "over the quota": the status its
/// spec has for that, and the reason in the body.
fn assert_over_quota(page: &Page) {
    assert_eq!(page.status, StatusCode::INSUFFICIENT_STORAGE, "{}", page.body);
    assert_eq!(page.headers[header::CONTENT_TYPE], "application/vnd.git-lfs+json");
    let error: serde_json::Value = serde_json::from_str(&page.body).unwrap();
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("storage quota"), "{message}");
}

fn oid(content: &str) -> String {
    gitquarry_wire::hex::encode(&Sha256::digest(content))
}

#[tokio::test]
async fn an_lfs_object_is_stored_only_if_all_of_it_fits_in_the_quota() {
    let w = world().await;
    leave_room(&w.elsewhere, 4).await;
    assert_over_quota(&w.upload("hello").await);
    assert!(!w.holds("hello").await);

    leave_room(&w.elsewhere, 6).await;
    let other = release::hold_asset_room(&w.server, &w.proj, 2, Locale::En)
        .await
        .unwrap();
    assert_over_quota(&w.upload("hello").await);
    drop(other);
    assert_eq!(w.upload("hello").await.status, StatusCode::OK);
    assert!(w.holds("hello").await);

    // Stored already, it takes none of the byte that is left.
    assert_eq!(w.upload("hello").await.status, StatusCode::OK);

    leave_room(&w.elsewhere, 0).await;
    assert_over_quota(&w.upload("world").await);
}

/// The limit can end up below what is stored: it was lowered, or a push that
/// began under it landed whole.
#[tokio::test]
async fn an_owner_over_the_quota_can_send_again_an_lfs_object_the_repo_has() {
    let w = world().await;
    assert_eq!(w.upload("hello").await.status, StatusCode::OK);
    let _ = accounts::set_storage_quota(&w.elsewhere, "alice", Some(1), Locale::En)
        .await
        .unwrap();

    let (declared, _) = w.upload_declaring("hello", 5).await;
    assert_eq!(declared.status, StatusCode::OK, "{}", declared.body);
    let chunked = Request::put(format!("/alice/proj/info/lfs/objects/{OID}"))
        .header(header::AUTHORIZATION, w.authorization(Loss::Nothing).await)
        .body(late("hello", async {}))
        .unwrap();
    let chunked = w.send_past_caches(chunked).await;
    assert_eq!(chunked.status, StatusCode::OK, "{}", chunked.body);
    let (config, _) = w.proj.remote.get_repo_config().await.unwrap();
    assert_eq!(config.lfs_bytes, 5);

    let (new, read) = w.upload_declaring("world", 5).await;
    assert_over_quota(&new);
    assert!(!read, "received before it was refused");
}

#[tokio::test]
async fn an_owner_over_the_quota_can_still_send_an_empty_lfs_object() {
    for declared in [Some(0), None] {
        let w = world().await;
        assert_eq!(w.upload("hello").await.status, StatusCode::OK);
        let _ = accounts::set_storage_quota(&w.elsewhere, "alice", Some(1), Locale::En)
            .await
            .unwrap();

        let batch = w.ask_uploads(&[("", 0), ("world", 5)]).await;
        let mut upload = Request::put(format!("/alice/proj/info/lfs/objects/{}", oid("")))
            .header(header::AUTHORIZATION, w.authorization(Loss::Nothing).await);
        if let Some(declared) = declared {
            upload = upload.header(header::CONTENT_LENGTH, declared);
        }
        let page = w.send_past_caches(upload.body(late("", async {})).unwrap()).await;

        assert!(batch["objects"][0]["error"].is_null(), "{batch}");
        assert!(batch["objects"][0]["actions"]["upload"].is_object(), "{batch}");
        assert_eq!(batch["objects"][1]["error"]["code"], 507);
        assert_eq!(page.status, StatusCode::OK, "{declared:?}: {}", page.body);
        assert!(w.holds("").await, "{declared:?}");
    }
}

#[tokio::test]
async fn lfs_objects_sent_at_once_do_not_share_the_same_room() {
    let w = world().await;
    leave_room(&w.elsewhere, 12).await;

    let sent = ["one..", "two..", "three", "four.", "five."];
    let answers = futures::future::join_all(sent.map(|content| w.upload(content))).await;

    let mut stored = 0;
    for (content, answer) in sent.iter().zip(&answers) {
        let held = w.holds(content).await;
        assert_eq!(held, answer.status == StatusCode::OK, "{content}: {}", answer.body);
        stored += usize::from(held);
    }
    assert!((1..=2).contains(&stored), "{stored} objects of 5 bytes in 12");
}

#[tokio::test]
async fn an_lfs_object_goes_by_the_quota_of_when_it_is_in() {
    let w = world().await;
    let elsewhere = Arc::clone(&w.elsewhere);
    let request = Request::put(format!("/alice/proj/info/lfs/objects/{OID}"))
        .header(header::AUTHORIZATION, w.authorization(Loss::Nothing).await)
        .body(late("hello", async move { leave_room(&elsewhere, 4).await }))
        .unwrap();

    let page = send(&app(Arc::clone(&w.server)), request).await;

    assert_over_quota(&page);
    assert!(!w.holds("hello").await);
}

impl World {
    /// `request`, with the scope `webui::router` gives one that may change
    /// something.
    async fn send_past_caches(&self, request: Request<Body>) -> Page {
        let app = app(Arc::clone(&self.server));
        REQUEST_BACKEND
            .scope(self.server.latest_backend(), send(&app, request))
            .await
    }

    /// The answer to bob's batch request to upload `asked`, each a content and
    /// the size he says it has.
    async fn ask_uploads(&self, asked: &[(&str, u64)]) -> serde_json::Value {
        let objects: Vec<_> = asked
            .iter()
            .map(|(content, size)| serde_json::json!({"oid": oid(content), "size": size}))
            .collect();
        let request = Request::post("/alice/proj/info/lfs/objects/batch")
            .header(header::HOST, "gitquarry.example")
            .header(header::AUTHORIZATION, self.authorization(Loss::Nothing).await)
            .body(Body::from(
                serde_json::json!({"operation": "upload", "objects": objects}).to_string(),
            ))
            .unwrap();
        let page = self.send_past_caches(request).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        serde_json::from_str(&page.body).unwrap()
    }

    /// bob's upload of `content`, whose headers say it is `declared` bytes
    /// long, and whether any of its body was read.
    async fn upload_declaring(&self, content: &'static str, declared: usize) -> (Page, bool) {
        let read = Arc::new(AtomicBool::new(false));
        let reading = Arc::clone(&read);
        let request = Request::put(format!("/alice/proj/info/lfs/objects/{}", oid(content)))
            .header(header::AUTHORIZATION, self.authorization(Loss::Nothing).await)
            .header(header::CONTENT_LENGTH, declared)
            .body(late(content, async move { reading.store(true, Ordering::SeqCst) }))
            .unwrap();
        let page = self.send_past_caches(request).await;
        (page, read.load(Ordering::SeqCst))
    }
}

#[tokio::test]
async fn an_lfs_object_that_says_it_does_not_fit_is_refused_unread() {
    let w = world().await;
    leave_room(&w.elsewhere, 4).await;
    let (refused, read) = w.upload_declaring("hello", 5).await;
    assert_over_quota(&refused);
    assert!(!read, "received before it was refused");
    assert!(!w.holds("hello").await);

    leave_room(&w.elsewhere, 5).await;
    let (fits, _) = w.upload_declaring("hello", 5).await;
    assert_eq!(fits.status, StatusCode::OK, "{}", fits.body);
    let (stored_already, _) = w.upload_declaring("hello", 5).await;
    assert_eq!(stored_already.status, StatusCode::OK, "{}", stored_already.body);
}

#[tokio::test]
async fn an_lfs_object_longer_than_it_says_is_still_weighed_whole() {
    let w = world().await;
    leave_room(&w.elsewhere, 4).await;

    let (page, read) = w.upload_declaring("hello", 1).await;

    assert_over_quota(&page);
    assert!(read);
    assert!(!w.holds("hello").await);
}

#[tokio::test]
async fn the_same_lfs_object_sent_several_times_at_once_is_counted_once() {
    const UPLOADS: usize = 6;
    for limited in [false, true] {
        let w = world().await;
        if limited {
            leave_room(&w.elsewhere, 5).await;
        }
        let authorization = w.authorization(Loss::Nothing).await;
        // No body comes in until every upload has been let through to send it.
        let all_started = Arc::new(tokio::sync::Barrier::new(UPLOADS));
        let uploads = (0..UPLOADS).map(|_| {
            let all_started = Arc::clone(&all_started);
            let started = async move {
                let _ = all_started.wait().await;
            };
            Request::put(format!("/alice/proj/info/lfs/objects/{OID}"))
                .header(header::AUTHORIZATION, &authorization)
                .body(late("hello", started))
                .unwrap()
        });

        let answers = futures::future::join_all(uploads.map(|upload| w.send_past_caches(upload))).await;

        for answer in answers {
            assert_eq!(answer.status, StatusCode::OK, "limited: {limited}: {}", answer.body);
        }
        let (config, _) = w.proj.remote.get_repo_config().await.unwrap();
        assert_eq!(config.lfs_bytes, 5, "limited: {limited}");
    }
}

/// The room that an object holds while it is stored isn't taken from another
/// upload of it, nor from what a batch asks for next to it.
#[tokio::test]
async fn an_lfs_object_sent_again_while_it_is_stored_has_its_room_already() {
    let w = world().await;
    let held = HeldWrite::over(gitquarry_test_support::files_backend(&w.dir.path().join("bucket")));
    let ctx = AppContext {
        backend: held.clone(),
        config_path: w.server.config_path.clone(),
        cipher: Arc::clone(&w.server.cipher),
        ..gitquarry_test_support::ctx(&w.dir.path().join("held"))
    };
    let w = World {
        server: Arc::new(ctx),
        ..w
    };
    leave_room(&w.elsewhere, 12).await;
    held.arm(OID);
    let ask = async {
        held.reached().await;
        let objects = [("hello", 5), ("seven..", 7), ("one..", 5)]
            .map(|(content, size)| serde_json::json!({"oid": oid(content), "size": size}));
        let batch = Request::post("/alice/proj/info/lfs/objects/batch")
            .header(header::HOST, "gitquarry.example")
            .header(header::AUTHORIZATION, w.authorization(Loss::Nothing).await)
            .body(Body::from(
                serde_json::json!({"operation": "upload", "objects": objects}).to_string(),
            ))
            .unwrap();
        let batch = w.send_past_caches(batch).await;
        leave_room(&w.elsewhere, 5).await;
        let other = w.upload_declaring("one..", 5).await;
        // Let go only once the second upload is being read or is refused.
        let read = Arc::new(tokio::sync::Notify::new());
        let reading = Arc::clone(&read);
        let again = Request::put(format!("/alice/proj/info/lfs/objects/{OID}"))
            .header(header::AUTHORIZATION, w.authorization(Loss::Nothing).await)
            .header(header::CONTENT_LENGTH, 5)
            .body(late("hello", async move { reading.notify_one() }))
            .unwrap();
        let mut again = std::pin::pin!(w.send_past_caches(again));
        let refused = tokio::select! {
            page = &mut again => Some(page),
            () = read.notified() => None,
        };
        held.let_go();
        let again = match refused {
            Some(page) => page,
            None => again.await,
        };
        (batch, other, again)
    };

    let (first, (batch, (other, _), again)) = tokio::join!(w.upload("hello"), ask);

    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    let answer: serde_json::Value = serde_json::from_str(&batch.body).unwrap();
    let offered = [0, 1, 2].map(|i: usize| answer["objects"][i]["actions"]["upload"].is_object());
    assert_eq!(offered, [true, true, false], "{}", batch.body);
    assert_over_quota(&other);
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    let (config, _) = w.proj.remote.get_repo_config().await.unwrap();
    assert_eq!(config.lfs_bytes, 5);
}

/// git-lfs shows an object's error and goes on with the others, while it sends
/// an upload that is refused again, eight times.
#[tokio::test]
async fn an_lfs_batch_offers_no_upload_for_what_does_not_fit() {
    let w = world().await;
    assert_eq!(w.upload("hello").await.status, StatusCode::OK);
    leave_room(&w.elsewhere, 12).await;

    let answer = w
        .ask_uploads(&[("hello", 5), ("one..", 5), ("large", 8), ("two..", 5), ("three", 5)])
        .await;

    let offered = |i: usize| answer["objects"][i]["actions"]["upload"].is_object();
    assert_eq!([0, 1, 2, 3, 4].map(offered), [false, true, false, true, false]);
    assert!(answer["objects"][0]["error"].is_null(), "stored already");
    for refused in [2, 4] {
        let error = &answer["objects"][refused]["error"];
        assert_eq!(error["code"], 507);
        let message = error["message"].as_str().unwrap();
        assert!(message.contains("storage quota"), "{message}");
    }
}

#[tokio::test]
async fn an_lfs_lock_is_judged_when_its_body_is_in() {
    for loss in LFS_LOSSES {
        let w = world().await;

        let page = w
            .send_as_bob("POST", "info/lfs/locks", r#"{"path":"a.psd"}"#, loss)
            .await;

        assert_judged(&page, loss, w.locks().await == 1);
    }
}

#[tokio::test]
async fn an_lfs_unlock_is_judged_when_its_body_is_in() {
    for loss in LFS_LOSSES {
        let w = world().await;
        let (alice, _etag) = access::get_user(w.elsewhere.backend().as_ref(), &w.elsewhere.cipher, "alice")
            .await
            .unwrap();
        let made = create_lock(
            w.elsewhere.backend().as_ref(),
            &w.elsewhere.cipher,
            &w.proj.uid,
            "a.psd".to_string(),
            "alice".to_string(),
            alice.unwrap().uid,
            "2026-01-01T00:00:00Z".to_string(),
        )
        .await
        .unwrap();
        let CreatedLock::Created(lock) = made else {
            panic!("the lock was there");
        };

        let endpoint = format!("info/lfs/locks/{}/unlock", lock.id);
        let page = w.send_as_bob("POST", &endpoint, r#"{"force":true}"#, loss).await;

        assert_judged(&page, loss, w.locks().await == 0);
    }
}

/// Federation keeps its own tokens, so it is asked about them again.
#[tokio::test]
async fn a_federation_token_revoked_before_the_body_is_in_writes_nothing() {
    for revoked in [false, true] {
        let w = world().await;
        let live = Arc::new(AtomicBool::new(true));
        let answers = Arc::clone(&live);
        let bob = w.uid_of("bob").await;
        let federation = axum::Router::new().fallback(move || {
            let ok = answers.load(Ordering::SeqCst);
            let answer = serde_json::json!({"ok": ok, "username": "bob", "owner_uid": bob, "write": true});
            async move { axum::Json(answer) }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, federation).await.unwrap() });
        let server = AppContext {
            backend: Arc::clone(&w.server.backend),
            cipher: Arc::clone(&w.server.cipher),
            federation: Some(FederationLink {
                base_url,
                internal_token: "unused".to_string(),
                http: gitquarry_wire::ipc::loopback_client().unwrap(),
                peer_transport: gitquarry_core::peer_guard::PeerTransport::SecureOnly,
            }),
            ..gitquarry_test_support::ctx(&w.dir.path().join("federated"))
        };
        let token = BASE64.encode(format!("token_{}:", "ab".repeat(20)));
        let request = Request::post("/alice/proj/info/lfs/locks")
            .header(header::AUTHORIZATION, format!("Basic {token}"))
            .body(late(r#"{"path":"a.psd"}"#, async move {
                live.store(!revoked, Ordering::SeqCst)
            }))
            .unwrap();

        let page = send(&app(Arc::new(server)), request).await;

        let loss = if revoked { Loss::Token } else { Loss::Nothing };
        assert_judged(&page, loss, w.locks().await == 1);
    }
}

/// Skipped (not failed) without `ssh`/`ssh-keygen` on `PATH`.
#[tokio::test]
async fn a_push_over_ssh_is_judged_when_its_pack_is_in() {
    if !tools_available() {
        return;
    }
    for loss in [
        Loss::Nothing,
        Loss::Name,
        Loss::Key,
        Loss::Account,
        Loss::Successor,
        Loss::Grant,
        Loss::Repo,
    ] {
        let w = world().await;
        let (body, new) = w.push_to_side().await;
        let (key, port) = serve_ssh(w.dir.path(), &w.server, "bob").await;
        let _log = SshLog::of(&key);
        let mut client = receive_pack_command(&key, port, "alice/proj")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = client.stdout.take().unwrap();
        // The refs, which only somebody who may push is told.
        stdout.read_exact(&mut [0; 4]).await.unwrap();

        lose(&w.elsewhere, &w.proj, loss).await;
        let mut stdin = client.stdin.take().unwrap();
        stdin.write_all(&body).await.unwrap();
        stdin.flush().await.unwrap();
        let mut report = Vec::new();
        stdout.read_to_end(&mut report).await.unwrap();
        let told = client.wait_with_output().await.unwrap();

        let landed = w.side().await == new;
        let stderr = String::from_utf8_lossy(&told.stderr);
        let report = String::from_utf8_lossy(&report);
        let accepted = matches!(loss, Loss::Nothing | Loss::Name);
        assert_eq!(landed, accepted, "{loss:?}: {report}\n{stderr}");
        assert_eq!(report.contains("ok refs/heads/side"), accepted, "{loss:?}: {report}");
        if !accepted {
            assert!(!stderr.trim().is_empty(), "{loss:?}: refused without saying why");
        }
    }
}

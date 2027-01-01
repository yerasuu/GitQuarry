//! A fetch from a peer that stops half-way, or that is still going after
//! whoever asked for it left, must never be read or forked as the peer's repo, and a
//! fork that fails must leave nothing behind.

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::group;
use gitquarry_core::auth::domain::user::set_storage_quota;
use gitquarry_core::copy_slots::TooManyCopies;
use gitquarry_core::domain::remote_fork::{SeedFromRemote, seed_from_remote};
use gitquarry_core::internal_api::handler_fork_from_remote;
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig, Visibility};
use gitquarry_core::storage::remote::Manifest;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas, settings};
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Work, account, ctx, git, lab_peers};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::sync::{Notify, watch};

const PEER: &str = "instance-b";
const REPO: &str = "acme/demo";

/// What the peer does with a request for objects. Its refs are always served.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Verdict {
    Hold,
    FailOnce,
    Serve,
}

struct Peer {
    url: String,
    repo: ResolvedRepo,
    work: Work,
    verdict: watch::Sender<Verdict>,
    asked: Arc<Notify>,
}

type Gate = (watch::Sender<Verdict>, Arc<Notify>);

async fn gate(State((verdict, asked)): State<Gate>, request: Request, next: Next) -> Response {
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    let lists_refs = body.windows(15).any(|w| w == b"command=ls-refs");
    if parts.method == Method::POST && !lists_refs {
        asked.notify_one();
        let now = *verdict.subscribe().wait_for(|v| *v != Verdict::Hold).await.unwrap();
        if now == Verdict::FailOnce {
            verdict.send_replace(Verdict::Serve);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }
    next.run(Request::from_parts(parts, Body::from(body))).await
}

impl Peer {
    /// Another instance serving a public, still empty [`REPO`].
    async fn start(root: &Path) -> Peer {
        let peer = Arc::new(ctx(root));
        let repo = peer.create_repo(REPO).await.unwrap().unwrap();
        let config = RepoConfig {
            uid: repo.uid.clone(),
            full_name: REPO.to_string(),
            visibility: Visibility::Public,
            ..Default::default()
        };
        let _ = settings::put_repo_config(peer.backend().as_ref(), repo.uid.as_str(), &config, None, &peer.cipher)
            .await
            .unwrap();
        settings::set_visible_index(peer.backend().as_ref(), &peer.cipher, &repo.uid, true).await;
        let _ = repo.remote.put_manifest(&Manifest::default(), None).await.unwrap();

        let verdict = watch::Sender::new(Verdict::Serve);
        let asked = Arc::new(Notify::new());
        let app = axum::Router::new()
            .fallback(|| async { StatusCode::NOT_FOUND })
            .layer(axum::middleware::from_fn_with_state(
                peer,
                gitquarry_core::git::http::middleware,
            ))
            .layer(axum::middleware::from_fn_with_state(
                (verdict.clone(), Arc::clone(&asked)),
                gate,
            ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
                .await
                .unwrap()
        });
        Peer {
            url,
            repo,
            work: Work::new().await,
            verdict,
            asked,
        }
    }

    async fn commit(&self, content: &str) -> String {
        let sha = self.work.commit(&[("README.md", content)], "c").await;
        self.work.push(&self.repo, "refs/heads/main").await;
        sha
    }

    /// Opens the mirror in a task of its own and returns the commit its
    /// `main` is at, empty when it has none.
    fn open(&self, ctx: &Arc<AppContext>) -> tokio::task::JoinHandle<anyhow::Result<String>> {
        let (ctx, url) = (Arc::clone(ctx), self.url.clone());
        tokio::spawn(async move {
            let mirror = ctx.open_remote_mirror_at(PEER, &url, REPO).await?;
            Ok(main_of(&mirror.path).await)
        })
    }

    async fn fork(&self, ctx: &AppContext) -> anyhow::Result<Option<ResolvedRepo>> {
        let seed = SeedFromRemote {
            source_git_base_url: &self.url,
            source_repo_name: REPO,
            dest_full_name: "alice/demo",
            dest_owner: OwnerRef::User("alice-uid".to_string().into()),
            description: None,
            peer_label: PEER,
            acting_username: "alice",
            guard: None,
        };
        seed_from_remote(ctx, seed, Locale::En).await
    }
}

/// Alice's request for `alice/demo`, as federation sends it to core.
fn fork_request(peer_url: &str, alice: &Uid) -> Bytes {
    fork_request_to(peer_url, ("alice", alice), "alice/demo", ("user", alice))
}

/// The request of `who`, a name and its account, for `dest`, to be owned by the
/// account or group `owner`.
fn fork_request_to(peer_url: &str, who: (&str, &Uid), dest: &str, owner: (&str, &Uid)) -> Bytes {
    let body = serde_json::json!({
        "source_git_base_url": peer_url,
        "source_repo_name": REPO,
        "dest_full_name": dest,
        "dest_owner_kind": owner.0,
        "dest_owner_uid": owner.1,
        "description": null,
        "peer_label": PEER,
        "acting_username": who.0,
        "acting_uid": who.1,
    });
    Bytes::from(serde_json::to_vec(&body).unwrap())
}

/// What core answers to [`fork_request`].
async fn ask_core(ctx: &Arc<AppContext>, peer_url: &str, alice: &Uid) -> serde_json::Value {
    ask_core_with(ctx, fork_request(peer_url, alice)).await
}

async fn ask_core_with(ctx: &Arc<AppContext>, request: Bytes) -> serde_json::Value {
    let response = handler_fork_from_remote(State(Arc::clone(ctx)), request).await;
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&body).unwrap()
}

/// Through a context with no federation process to revoke her tokens by.
async fn delete_alice(ctx: &AppContext, root: &Path) {
    let elsewhere = AppContext {
        backend: ctx.backend(),
        cipher: Arc::clone(&ctx.cipher),
        ..gitquarry_test_support::ctx(root)
    };
    gitquarry_core::auth::domain::user::delete(&elsewhere, "alice")
        .await
        .unwrap();
}

async fn uid_of(ctx: &AppContext, username: &str) -> Uid {
    let (user, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username)
        .await
        .unwrap();
    user.unwrap().uid
}

/// Makes whoever is called alice now an owner of `acme`, and answers its uid.
async fn let_alice_run_acme(ctx: &AppContext) -> Uid {
    let backend = ctx.backend();
    let (acme, etag) = access::get_group(backend.as_ref(), &ctx.cipher, "acme").await.unwrap();
    let mut acme = acme.unwrap();
    let alice = group::set_member(ctx, &mut acme, "alice", "owner", Locale::En)
        .await
        .unwrap();
    let saved = group::put_member_change(ctx, &acme, etag.as_deref(), &alice).await;
    assert_eq!(saved.unwrap(), Cas::Ok);
    acme.uid
}

async fn main_of(bare: &Path) -> String {
    let refs = git(bare, &["for-each-ref", "--format=%(objectname)", "refs/heads/main"]).await;
    refs.trim().to_string()
}

/// As if the mirror had last been fetched two minutes ago.
fn age_last_fetch(ctx: &AppContext) {
    let marker = ctx
        .mirrors_root
        .join(format!("_remote/{PEER}/{REPO}/gitquarry-peer-fetched"));
    let long_ago = SystemTime::now() - Duration::from_secs(120);
    std::fs::File::options()
        .write(true)
        .open(marker)
        .unwrap()
        .set_modified(long_ago)
        .unwrap();
}

#[tokio::test]
async fn a_first_fetch_whose_caller_left_is_not_an_empty_repo() {
    let dir = tempfile::tempdir().unwrap();
    let peer = Peer::start(&dir.path().join("b")).await;
    let sha = peer.commit("hello\n").await;
    let ctx = Arc::new(lab_peers(&dir.path().join("a")));

    peer.verdict.send_replace(Verdict::Hold);
    let left = peer.open(&ctx);
    peer.asked.notified().await;
    left.abort();
    assert!(left.await.unwrap_err().is_cancelled());

    // Well before the held fetch is given up on, after a minute.
    let visitor = tokio::time::timeout(Duration::from_secs(30), ctx.open_existing_remote_mirror(PEER, REPO)).await;
    let visitor = visitor.expect("a visitor waited for the whole fetch").unwrap();
    assert!(visitor.is_none(), "an unfinished fetch was shown to a visitor");
    drop(visitor);
    peer.verdict.send_replace(Verdict::Serve);
    let dest = peer.fork(&ctx).await.unwrap().unwrap();
    let (manifest, _etag) = dest.remote.get_manifest().await.unwrap();
    assert_eq!(manifest.refs.get("refs/heads/main"), Some(&sha));
    assert_eq!(peer.open(&ctx).await.unwrap().unwrap(), sha);
}

#[tokio::test]
async fn a_request_waiting_on_a_fetch_that_fails_fetches_for_itself() {
    let dir = tempfile::tempdir().unwrap();
    let peer = Peer::start(&dir.path().join("b")).await;
    let sha = peer.commit("hello\n").await;
    let ctx = Arc::new(lab_peers(&dir.path().join("a")));

    peer.verdict.send_replace(Verdict::Hold);
    let first = peer.open(&ctx);
    peer.asked.notified().await;
    let second = peer.open(&ctx);
    // Long enough to be queued on the mirror's lock, which nothing exposes.
    tokio::time::sleep(Duration::from_millis(300)).await;
    peer.verdict.send_replace(Verdict::FailOnce);

    assert!(first.await.unwrap().is_err());
    assert_eq!(second.await.unwrap().unwrap(), sha);
    assert_eq!(peer.open(&ctx).await.unwrap().unwrap(), sha);
}

#[tokio::test]
async fn a_refresh_whose_caller_left_is_served_to_the_next_one() {
    let dir = tempfile::tempdir().unwrap();
    let peer = Peer::start(&dir.path().join("b")).await;
    peer.commit("one\n").await;
    let ctx = Arc::new(lab_peers(&dir.path().join("a")));
    peer.open(&ctx).await.unwrap().unwrap();
    let newer = peer.commit("two\n").await;
    age_last_fetch(&ctx);

    peer.verdict.send_replace(Verdict::Hold);
    let left = peer.open(&ctx);
    // The first fetch asked for objects too, and `Notify` keeps that permit.
    peer.asked.notified().await;
    peer.asked.notified().await;
    left.abort();
    assert!(left.await.unwrap_err().is_cancelled());
    peer.verdict.send_replace(Verdict::Serve);

    assert_eq!(peer.open(&ctx).await.unwrap().unwrap(), newer);
}

/// A peer that is down must not cost a fetch per view of a repo already
/// mirrored: the copy it left is whole, only old.
#[tokio::test]
async fn a_refresh_that_changed_nothing_keeps_the_mirror_and_the_pace() {
    let dir = tempfile::tempdir().unwrap();
    let peer = Peer::start(&dir.path().join("b")).await;
    let sha = peer.commit("hello\n").await;
    let ctx = Arc::new(lab_peers(&dir.path().join("a")));
    peer.open(&ctx).await.unwrap().unwrap();
    age_last_fetch(&ctx);

    let down = "http://127.0.0.1:1";
    assert!(ctx.open_remote_mirror_at(PEER, down, REPO).await.is_err());
    let mirror = ctx.open_remote_mirror_at(PEER, down, REPO).await.unwrap();
    assert_eq!(main_of(&mirror.path).await, sha);
}

/// A fetch killed at its timeout leaves its ref locked, and the mirror as it
/// was: complete, and then refused by every refresh.
#[tokio::test]
async fn a_lock_left_by_a_killed_fetch_does_not_stop_the_next_one() {
    let dir = tempfile::tempdir().unwrap();
    let peer = Peer::start(&dir.path().join("b")).await;
    peer.commit("one\n").await;
    let ctx = Arc::new(lab_peers(&dir.path().join("a")));
    peer.open(&ctx).await.unwrap().unwrap();
    let lock = ctx
        .mirrors_root
        .join(format!("_remote/{PEER}/{REPO}/refs/heads/main.lock"));
    std::fs::File::create(lock)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(60))
        .unwrap();
    let sha = peer.commit("two\n").await;
    age_last_fetch(&ctx);

    assert_eq!(peer.open(&ctx).await.unwrap().unwrap(), sha);
}

#[tokio::test]
async fn an_empty_repo_is_not_forked() {
    let dir = tempfile::tempdir().unwrap();
    let peer = Peer::start(&dir.path().join("b")).await;
    let ctx = lab_peers(&dir.path().join("a"));

    let Err(err) = peer.fork(&ctx).await else {
        panic!("an empty repo was forked");
    };

    assert!(err.to_string().contains("empty"), "{err:#}");
    assert!(ctx.resolve_repo("alice/demo").await.unwrap().is_none());
}

#[tokio::test]
async fn a_fork_whose_account_is_deleted_during_the_fetch_does_not_appear() {
    let dir = tempfile::tempdir().unwrap();
    let peer = Peer::start(&dir.path().join("b")).await;
    peer.commit("hello\n").await;
    let ctx = Arc::new(lab_peers(&dir.path().join("a")));
    let alice = account(&ctx, "alice", None).await;
    let body = fork_request(&peer.url, &alice.uid);

    peer.verdict.send_replace(Verdict::Hold);
    let call = tokio::spawn(handler_fork_from_remote(State(Arc::clone(&ctx)), body));
    peer.asked.notified().await;
    delete_alice(&ctx, &dir.path().join("elsewhere")).await;
    peer.verdict.send_replace(Verdict::Serve);

    let answer = call.await.unwrap();
    let answer = axum::body::to_bytes(answer.into_body(), usize::MAX).await.unwrap();
    let answer = String::from_utf8_lossy(&answer);
    assert!(answer.contains("nothing was written"), "{answer}");
    assert!(ctx.resolve_repo("alice/demo").await.unwrap().is_none());
}

#[tokio::test]
async fn a_fork_finishes_after_whoever_asked_for_it_left() {
    let dir = tempfile::tempdir().unwrap();
    let peer = Peer::start(&dir.path().join("b")).await;
    let sha = peer.commit("hello\n").await;
    let ctx = Arc::new(lab_peers(&dir.path().join("a")));
    let alice = account(&ctx, "alice", None).await;
    let body = fork_request(&peer.url, &alice.uid);

    peer.verdict.send_replace(Verdict::Hold);
    let call = tokio::spawn(handler_fork_from_remote(State(Arc::clone(&ctx)), body));
    peer.asked.notified().await;
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    peer.verdict.send_replace(Verdict::Serve);

    let manifest = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(repo) = ctx.resolve_repo("alice/demo").await.unwrap()
                && repo.remote.exists().await.unwrap()
            {
                return repo.remote.get_manifest().await.unwrap().0;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the fork died with the request");
    assert_eq!(manifest.refs.get("refs/heads/main"), Some(&sha));
    // The manifest is there a moment before the fork ends.
    let slots = (ctx.copy_slots.take("alice").await, ctx.copy_slots.take("alice").await);
    assert!(slots.0.is_ok() && slots.1.is_ok(), "the fork kept its slot");
}

/// Asked for again while the peer is still sending, a fork is refused at once
/// rather than fetched and packed a second time.
#[tokio::test]
async fn a_retry_does_not_repeat_a_fork_still_being_fetched() {
    let dir = tempfile::tempdir().unwrap();
    let peer = Peer::start(&dir.path().join("b")).await;
    let sha = peer.commit("hello\n").await;
    let ctx = lab_peers(&dir.path().join("a"));

    peer.verdict.send_replace(Verdict::Hold);
    let (first, retry) = tokio::join!(peer.fork(&ctx), async {
        peer.asked.notified().await;
        let retry = tokio::time::timeout(Duration::from_secs(10), peer.fork(&ctx)).await;
        peer.verdict.send_replace(Verdict::Serve);
        retry
    });

    let retry = retry.expect("the retry waited for the fork under way");
    assert!(retry.unwrap().is_none());
    let first = first.unwrap().expect("the retry took the name of the fork under way");
    let named = ctx.resolve_repo("alice/demo").await.unwrap().unwrap();
    assert_eq!(named.uid, first.uid);
    let (manifest, _etag) = first.remote.get_manifest().await.unwrap();
    assert_eq!(manifest.refs.get("refs/heads/main"), Some(&sha));
}

#[tokio::test]
async fn a_fork_larger_than_what_is_left_of_the_quota_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let peer = Peer::start(&dir.path().join("b")).await;
    peer.commit("hello\n").await;
    let ctx = Arc::new(lab_peers(&dir.path().join("a")));
    let alice = account(&ctx, "alice", None).await;
    let _ = set_storage_quota(&ctx, "alice", Some(1), Locale::En).await.unwrap();

    let refused = ask_core(&ctx, &peer.url, &alice.uid).await;

    assert_eq!(refused["ok"], false, "{refused}");
    assert!(refused["reason"].as_str().unwrap().contains("quota"), "{refused}");
    assert!(ctx.resolve_repo("alice/demo").await.unwrap().is_none());
    assert_eq!(ctx.backend.list_prefix("repos/").await.unwrap(), Vec::new());

    let _ = set_storage_quota(&ctx, "alice", Some(1 << 20), Locale::En)
        .await
        .unwrap();
    let made = ask_core(&ctx, &peer.url, &alice.uid).await;
    assert_eq!(made["ok"], true, "{made}");
}

/// The peer here can't be reached, so only a check made before the fetch can
/// answer with the quota.
#[tokio::test]
async fn an_owner_with_no_quota_left_is_refused_before_the_peer_is_asked() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(lab_peers(dir.path()));
    let alice = account(&ctx, "alice", None).await;
    let _ = set_storage_quota(&ctx, "alice", Some(0), Locale::En).await.unwrap();

    let refused = ask_core(&ctx, "http://127.0.0.1:1", &alice.uid).await;

    assert_eq!(refused["ok"], false, "{refused}");
    assert!(refused["reason"].as_str().unwrap().contains("quota"), "{refused}");
}

/// The peer here can't be reached, so only a wait before the fetch can answer
/// with the limit. A failed fetch gives its slot back.
#[tokio::test]
async fn a_fork_without_a_copy_slot_is_refused_before_the_peer_is_asked() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(lab_peers(dir.path()));
    let alice = account(&ctx, "alice", None).await;
    let down = "http://127.0.0.1:1";
    let slots = (
        ctx.copy_slots.take("alice").await.unwrap(),
        ctx.copy_slots.take("alice").await.unwrap(),
    );

    tokio::time::pause();
    let refused = ask_core(&ctx, down, &alice.uid).await;
    tokio::time::resume();
    assert_eq!(refused["ok"], false, "{refused}");
    let expected = TooManyCopies.to_string();
    assert_eq!(refused["reason"], expected.as_str(), "{refused}");

    drop(slots);
    let failed = ask_core(&ctx, down, &alice.uid).await;
    assert_ne!(failed["reason"], expected.as_str(), "{failed}");
    let slots = (ctx.copy_slots.take("alice").await, ctx.copy_slots.take("alice").await);
    assert!(slots.0.is_ok() && slots.1.is_ok(), "a failed fork kept its slot");
}

#[derive(Debug)]
enum Quirk {
    NoConfigWrites,
    /// Notifies `reached` for each pack, then waits for `resume`.
    HeldPacks {
        reached: Arc<Notify>,
        resume: Arc<Notify>,
    },
}

/// The real backend, except for its quirk.
#[derive(Debug)]
struct Quirky(Arc<dyn Backend>, Quirk);

#[async_trait::async_trait]
impl Backend for Quirky {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.0.get(key).await
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        let refused = matches!(self.1, Quirk::NoConfigWrites) && key.ends_with("/config.json");
        anyhow::ensure!(!refused, "write of {key} refused");
        self.0.put_cas(key, body, expected_etag).await
    }

    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.0.delete(key).await
    }

    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        self.0.delete_cas(key, expected_etag).await
    }

    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.0.delete_many(keys).await
    }

    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.0.list_prefix(prefix).await
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.0.get_range(key, offset, len).await
    }

    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        if let Quirk::HeldPacks { reached, resume } = &self.1
            && key.ends_with(".pack")
        {
            reached.notify_one();
            resume.notified().await;
        }
        self.0.put_stream(key, source).await
    }

    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.0.get_stream(key, dest).await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// A manifest without its config reads as a live repo nobody owns.
#[tokio::test]
async fn a_fork_whose_config_cannot_be_written_leaves_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    let peer = Peer::start(&dir.path().join("b")).await;
    peer.commit("hello\n").await;
    let ctx = lab_peers(&dir.path().join("a"));
    let bucket = Arc::clone(&ctx.backend);
    let ctx = AppContext {
        backend: Arc::new(Quirky(Arc::clone(&bucket), Quirk::NoConfigWrites)),
        ..ctx
    };

    assert!(peer.fork(&ctx).await.is_err());

    assert!(ctx.resolve_repo("alice/demo").await.unwrap().is_none());
    assert_eq!(bucket.list_prefix("repos/").await.unwrap(), Vec::new());
    let healthy = AppContext { backend: bucket, ..ctx };
    assert!(peer.fork(&healthy).await.unwrap().is_some());
}

/// An upload takes as long as the bucket makes it, and a refresh that waited
/// for it would keep every other visitor waiting behind.
#[tokio::test]
async fn a_fork_still_uploading_does_not_hold_up_the_mirror() {
    let dir = tempfile::tempdir().unwrap();
    let peer = Peer::start(&dir.path().join("b")).await;
    let forked = peer.commit("one\n").await;
    let (reached, resume) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let ctx = lab_peers(&dir.path().join("a"));
    let quirk = Quirk::HeldPacks {
        reached: Arc::clone(&reached),
        resume: Arc::clone(&resume),
    };
    let ctx = Arc::new(AppContext {
        backend: Arc::new(Quirky(Arc::clone(&ctx.backend), quirk)),
        ..ctx
    });

    let (fork, refreshed) = tokio::join!(peer.fork(&ctx), async {
        reached.notified().await;
        let newer = peer.commit("two\n").await;
        age_last_fetch(&ctx);
        let opened = tokio::time::timeout(Duration::from_secs(20), peer.open(&ctx)).await;
        resume.notify_one();
        (newer, opened)
    });

    let (newer, opened) = refreshed;
    let opened = opened.expect("the refresh waited for the upload");
    assert_eq!(opened.unwrap().unwrap(), newer);
    let (manifest, _etag) = fork.unwrap().unwrap().remote.get_manifest().await.unwrap();
    assert_eq!(manifest.refs.get("refs/heads/main"), Some(&forked));
}

/// The owner and the name of a fork arrive apart: a repo of alice's called
/// `bob/demo` would pass for one of bob's (#1590).
#[tokio::test]
async fn a_fork_lands_only_in_the_namespace_of_its_owner() {
    let dir = tempfile::tempdir().unwrap();
    let peer = Peer::start(&dir.path().join("b")).await;
    peer.commit("hello\n").await;
    let ctx = Arc::new(lab_peers(&dir.path().join("a")));
    let alice = account(&ctx, "alice", None).await.uid;
    let bob = account(&ctx, "bob", None).await.uid;
    gitquarry_test_support::user(&ctx, "root", true).await;
    let root = uid_of(&ctx, "root").await;
    for (name, creator) in [("acme", &alice), ("umbrella", &bob)] {
        let made = group::create(&ctx, name, None, creator.clone(), None, Locale::En);
        assert_eq!(made.await.unwrap(), Some(Cas::Ok));
    }
    let (acme, _etag) = access::get_group(ctx.backend().as_ref(), &ctx.cipher, "acme")
        .await
        .unwrap();
    let acme = acme.unwrap().uid;

    let account_of = |who| (who, if who == "root" { &root } else { &alice });
    let (of_alice, of_bob, of_acme) = (("user", &alice), ("user", &bob), ("group", &acme));
    for (who, dest, owner) in [
        ("alice", "bob/demo", of_alice),
        ("alice", "umbrella/demo", of_alice),
        ("alice", "acme/demo", of_alice),
        ("alice", "bob/demo", of_acme),
        ("alice", "umbrella/demo", of_acme),
        ("alice", "acme/sub/demo", of_acme),
        ("alice", "alice/demo", of_acme),
        ("alice", "nobody/demo", of_alice),
        ("alice", "demo", of_alice),
        ("alice", "alice/../bob/demo", of_alice),
        ("alice", "/alice/demo", of_alice),
        ("root", "bob/demo", of_alice),
    ] {
        let refused = ask_core_with(&ctx, fork_request_to(&peer.url, account_of(who), dest, owner)).await;
        assert_eq!(refused["ok"], false, "{who} to {dest} of {owner:?}: {refused}");
        assert_eq!(ctx.backend.list_prefix("repos/").await.unwrap(), Vec::new(), "{dest}");
    }

    for (who, dest, owner) in [
        ("alice", "alice/demo", of_alice),
        ("alice", "acme/demo", of_acme),
        ("root", "bob/demo", of_bob),
    ] {
        let made = ask_core_with(&ctx, fork_request_to(&peer.url, account_of(who), dest, owner)).await;
        assert_eq!(made["ok"], true, "{who} to {dest} of {owner:?}: {made}");
    }
}

/// The fork goes on for minutes, and the name of whoever asked for it may be
/// somebody else's by its end: what they may do isn't what the first one may (#1605).
#[tokio::test]
async fn a_fork_into_a_group_does_not_go_on_as_another_account_of_the_same_name() {
    for is_admin in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let peer = Peer::start(&dir.path().join("b")).await;
        peer.commit("hello\n").await;
        let ctx = Arc::new(lab_peers(&dir.path().join("a")));
        let bob = account(&ctx, "bob", None).await.uid;
        let made = group::create(&ctx, "acme", None, bob, None, Locale::En).await;
        assert_eq!(made.unwrap(), Some(Cas::Ok));
        let first = account(&ctx, "alice", None).await.uid;
        let acme = let_alice_run_acme(&ctx).await;
        let body = fork_request_to(&peer.url, ("alice", &first), "acme/demo", ("group", &acme));

        peer.verdict.send_replace(Verdict::Hold);
        let call = tokio::spawn({
            let ctx = Arc::clone(&ctx);
            async move { ask_core_with(&ctx, body).await }
        });
        peer.asked.notified().await;
        delete_alice(&ctx, &dir.path().join("elsewhere")).await;
        gitquarry_test_support::user(&ctx, "alice", is_admin).await;
        if !is_admin {
            let_alice_run_acme(&ctx).await;
        }
        peer.verdict.send_replace(Verdict::Serve);

        let answer = call.await.unwrap();
        assert_eq!(answer["ok"], false, "admin: {is_admin}, {answer}");
        let reason = answer["reason"].as_str().unwrap();
        assert!(reason.contains("nothing was written"), "{answer}");
        assert!(ctx.resolve_repo("acme/demo").await.unwrap().is_none());

        let second = uid_of(&ctx, "alice").await;
        let own = fork_request_to(&peer.url, ("alice", &second), "acme/demo", ("group", &acme));
        let made = ask_core_with(&ctx, own).await;
        assert_eq!(made["ok"], true, "admin: {is_admin}, {made}");
    }
}

/// The name may have changed hands before core is asked too, on the way through
/// federation, which may also be one that doesn't say whose the name is (#1605).
#[tokio::test]
async fn a_fork_is_refused_without_the_account_its_name_stands_for() {
    let dir = tempfile::tempdir().unwrap();
    let peer = Peer::start(&dir.path().join("b")).await;
    peer.commit("hello\n").await;
    let ctx = Arc::new(lab_peers(&dir.path().join("a")));
    let first = account(&ctx, "alice", None).await.uid;
    delete_alice(&ctx, &dir.path().join("elsewhere")).await;
    let alice = account(&ctx, "alice", None).await.uid;

    for uid in [&first, &Uid::default()] {
        let request = fork_request_to(&peer.url, ("alice", uid), "alice/demo", ("user", &alice));
        let refused = ask_core_with(&ctx, request).await;
        assert_eq!(refused["ok"], false, "{uid:?}: {refused}");
        assert!(refused["reason"].as_str().unwrap().contains("doesn't control"));
    }
    let mut unsaid: serde_json::Value = serde_json::from_slice(&fork_request(&peer.url, &alice)).unwrap();
    unsaid.as_object_mut().unwrap().remove("acting_uid");
    let refused = handler_fork_from_remote(State(Arc::clone(&ctx)), Bytes::from(unsaid.to_string())).await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    assert_eq!(ctx.backend.list_prefix("repos/").await.unwrap(), Vec::new());
}

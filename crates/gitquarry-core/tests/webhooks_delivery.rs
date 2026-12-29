//! `webhooks::delivery` over a real local bucket, delivering to HTTP
//! receivers this file starts on 127.0.0.1 (destinations are named
//! `receiver.invalid`, pinned to 127.0.0.1 by a test resolver, so nothing
//! ever resolves or reaches a real host). Time is a manual [`Clock`], so a
//! retry is made due by moving it, never by waiting.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::repo;
use gitquarry_core::domain::webhook::{self, NewWebhook, SecretChoice, WebhookChanges};
use gitquarry_core::events::{self, IssueAction, MergeRequestAction, RefUpdate, RepoEvent};
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::merge_requests::ReviewVerdict;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Cas, audit, get_json, list_all_keys};
use gitquarry_core::webhooks::delivery::{
    self, Clock, DISABLED_REASON, DeliveryFailure, DeliveryId, DeliveryStatus, DeliverySummary, Engine, MAX_ATTEMPTS,
    MAX_PAYLOAD_BYTES, RedeliverError, retry_delay,
};
use gitquarry_core::webhooks::{DestinationPolicy, Resolver, WebhookEvent, WebhookId};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const SECRET: &str = "delivery-secret-marker-367-abcdef";
const ROTATED: &str = "rotated-secret-marker-367-0123456";

struct ManualClock(AtomicU64);

impl ManualClock {
    fn new() -> Arc<Self> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
        Arc::new(ManualClock(AtomicU64::new(now)))
    }

    fn advance(&self, by: Duration) {
        self.0.fetch_add(by.as_millis() as u64, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// Resolves every name to whatever it was last set to.
struct Switchable(RwLock<Vec<IpAddr>>);

impl Switchable {
    fn set(&self, ip: &str) {
        *self.0.write().unwrap() = vec![ip.parse().unwrap()];
    }
}

#[async_trait::async_trait]
impl Resolver for Switchable {
    async fn lookup(&self, _host: &str) -> std::io::Result<Vec<IpAddr>> {
        Ok(self.0.read().unwrap().clone())
    }
}

fn loopback() -> Arc<Switchable> {
    Arc::new(Switchable(RwLock::new(vec!["127.0.0.1".parse().unwrap()])))
}

fn policy() -> DestinationPolicy {
    toml::from_str("allow_http = true\nallow_cidrs = [\"127.0.0.1/32\"]").unwrap()
}

fn context(dir: &Path) -> Arc<AppContext> {
    Arc::new(AppContext {
        webhooks: policy(),
        ..gitquarry_test_support::ctx(dir)
    })
}

/// Another process over the same bucket: its own engine state, the same
/// storage.
fn sibling(ctx: &AppContext, dir: &Path) -> Arc<AppContext> {
    Arc::new(AppContext {
        webhooks: policy(),
        backend: Arc::clone(&ctx.backend),
        ..gitquarry_test_support::ctx(dir)
    })
}

async fn repo(ctx: &AppContext) -> ResolvedRepo {
    repo::create(ctx, "alice/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap()
}

async fn hook(ctx: &AppContext, uid: &Uid, port: u16, events: &[WebhookEvent], resolver: &Switchable) -> WebhookId {
    let url = format!("http://receiver.invalid:{port}/hook");
    webhook::create(
        ctx,
        uid,
        NewWebhook {
            url: &url,
            events: events.iter().copied().collect(),
            secret: SecretChoice::Own(SECRET),
            created_by: "alice",
        },
        resolver,
    )
    .await
    .unwrap()
    .webhook
    .id
}

fn push(uid: &Uid) -> RepoEvent {
    RepoEvent::Push {
        repo_uid: uid.clone(),
        refs: vec![RefUpdate {
            refname: "refs/heads/main".to_string(),
            old: None,
            new: Some("1111111111111111111111111111111111111111".to_string()),
        }],
        pusher: Some("alice".to_string()),
    }
}

/// The signature a receiver computes, independently of the engine.
fn expected_signature(secret: &str, timestamp: &str, body: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(format!("{timestamp}.{body}").as_bytes());
    let hex: String = mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256={hex}")
}

async fn summaries(ctx: &AppContext, uid: &Uid, hook: &WebhookId) -> Vec<DeliverySummary> {
    delivery::list_deliveries(ctx, uid, hook, 50).await.unwrap()
}

/// Polls until nothing is left: whenever a pass finds nothing due, moves the
/// clock past any backoff. Returns the attempts made.
async fn drain(engine: &Engine, clock: &ManualClock) -> usize {
    let mut attempts = 0;
    let mut idle = 0;
    for _ in 0..1000 {
        let made = engine.poll().await.unwrap();
        attempts += made;
        if made > 0 {
            idle = 0;
            continue;
        }
        idle += 1;
        if idle == 3 {
            return attempts;
        }
        clock.advance(Duration::from_secs(7 * 3600));
    }
    panic!("the queue never drained");
}

#[derive(Clone, Copy)]
enum Reply {
    Status(u16),
    Redirect(SocketAddr),
    SlowOk(Duration),
}

struct Request {
    headers: HashMap<String, String>,
    body: String,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

/// A tiny HTTP/1.1 server: one request per connection, answered by
/// `script(n)` for the `n`th connection.
struct Receiver {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<Request>>>,
    connections: Arc<AtomicUsize>,
}

impl Receiver {
    async fn start(script: impl Fn(usize) -> Reply + Send + Sync + 'static) -> Receiver {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(AtomicUsize::new(0));
        let (seen, count) = (Arc::clone(&requests), Arc::clone(&connections));
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let reply = script(count.fetch_add(1, Ordering::SeqCst));
                tokio::spawn(serve(stream, reply, Arc::clone(&seen)));
            }
        });
        Receiver {
            addr,
            requests,
            connections,
        }
    }

    fn port(&self) -> u16 {
        self.addr.port()
    }

    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    fn take(&self) -> Vec<Request> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

async fn serve(mut stream: TcpStream, reply: Reply, seen: Arc<Mutex<Vec<Request>>>) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let n = stream.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let headers: HashMap<String, String> = head
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    let length: usize = headers.get("content-length").map_or(0, |v| v.parse().unwrap());
    while buf.len() < head_end + length {
        let n = stream.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8_lossy(&buf[head_end..]).to_string();
    seen.lock().unwrap().push(Request { headers, body });
    let answer = match reply {
        Reply::Status(code) => format!("HTTP/1.1 {code} X\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"),
        Reply::Redirect(to) => {
            format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{to}/hook\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
        }
        Reply::SlowOk(delay) => {
            tokio::time::sleep(delay).await;
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
        }
    };
    let _ = stream.write_all(answer.as_bytes()).await;
    let _ = stream.shutdown().await;
}

struct Setup {
    _dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    repo: ResolvedRepo,
    resolver: Arc<Switchable>,
    clock: Arc<ManualClock>,
    engine: Engine,
}

async fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let repo = repo(&ctx).await;
    let resolver = loopback();
    let clock = ManualClock::new();
    let engine = Engine::new(Arc::clone(&ctx), resolver.clone(), clock.clone());
    Setup {
        _dir: dir,
        ctx,
        repo,
        resolver,
        clock,
        engine,
    }
}

#[tokio::test]
async fn a_push_is_delivered_once_signed_with_every_header() {
    let s = setup().await;
    let rx = Receiver::start(|_| Reply::Status(200)).await;
    let uid = &s.repo.uid;
    assert_eq!(s.engine.enqueue(&push(uid)).await.unwrap(), 0, "no webhook yet");
    let id = hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;

    assert_eq!(
        s.engine.enqueue(&push(uid)).await.unwrap(),
        1,
        "a new webhook is seen at once"
    );
    let sent_at = s.clock.now_ms() / 1000;
    assert_eq!(s.engine.poll().await.unwrap(), 1);
    assert_eq!(drain(&s.engine, &s.clock).await, 0, "delivered once, never again");

    let requests = rx.take();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.header("content-type"), Some("application/json"));
    assert_eq!(request.header("user-agent"), Some("GitQuarry-Webhook"));
    assert_eq!(request.header("x-gitquarry-event"), Some("push"));
    assert_eq!(
        request.header("host"),
        Some(format!("receiver.invalid:{}", rx.port()).as_str())
    );
    assert_eq!(request.header("x-gitquarry-redelivery"), None);
    let delivery_id: DeliveryId = request.header("x-gitquarry-delivery").unwrap().parse().unwrap();
    let timestamp = request.header("x-gitquarry-timestamp").unwrap();
    assert_eq!(timestamp.parse::<u64>().unwrap(), sent_at);
    assert_eq!(
        request.header("x-gitquarry-signature"),
        Some(expected_signature(SECRET, timestamp, &request.body).as_str())
    );

    let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(
        body,
        serde_json::json!({
            "schema": 1,
            "event": "push",
            "action": null,
            "repository": { "uid": uid.as_str(), "path": "alice/proj" },
            "sender": { "name": "alice" },
            "number": null,
            "refs": [{
                "ref": "refs/heads/main",
                "before": null,
                "after": "1111111111111111111111111111111111111111",
            }],
            "refs_truncated": false,
        })
    );

    let listed = summaries(&s.ctx, uid, &id).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, delivery_id);
    assert_eq!(listed[0].status, DeliveryStatus::Succeeded);
    assert_eq!(listed[0].attempts, 1);
    assert_eq!(listed[0].last_status_code, Some(200));
    assert_eq!(listed[0].last_error, None);
    assert!(!listed[0].redelivery);
}

#[tokio::test]
async fn the_bus_consumer_queues_only_subscribed_events() {
    let s = setup().await;
    let rx = Receiver::start(|_| Reply::Status(204)).await;
    let uid = &s.repo.uid;
    let id = hook(
        &s.ctx,
        uid,
        rx.port(),
        &[WebhookEvent::Issue, WebhookEvent::MergeRequest],
        &s.resolver,
    )
    .await;
    // The consumer queues from a detached task that writes the record before
    // the pointer a poll reads, so seeing the record doesn't mean it is done.
    // Its engine gets a context of its own, whose tasks can be drained: a
    // draining context would no longer deliver.
    let queuing = sibling(&s.ctx, s._dir.path());
    let producer = Engine::new(Arc::clone(&queuing), s.resolver.clone(), s.clock.clone());
    s.ctx.events.register(producer.consumer());

    events::emit(&s.ctx, push(uid));
    events::emit(
        &s.ctx,
        RepoEvent::Release {
            repo_uid: uid.clone(),
            tag: "v1".to_string(),
        },
    );
    events::emit(
        &s.ctx,
        RepoEvent::Issue {
            repo_uid: uid.clone(),
            number: 3,
            action: IssueAction::Opened,
        },
    );
    events::emit(
        &s.ctx,
        RepoEvent::MergeRequest {
            repo_uid: uid.clone(),
            number: 4,
            action: MergeRequestAction::Merged,
            actor: Some("bob".to_string()),
            head_sha: Some("a".repeat(40)),
            merge_commit_sha: Some("b".repeat(40)),
        },
    );
    queuing.shutdown.begin_drain();
    queuing.shutdown.wait_idle().await;
    assert_eq!(summaries(&s.ctx, uid, &id).await.len(), 2);
    assert_eq!(s.engine.recover().await.unwrap(), 1);
    assert_eq!(drain(&s.engine, &s.clock).await, 2);

    let mut seen: Vec<(String, serde_json::Value)> = rx
        .take()
        .into_iter()
        .map(|r| {
            (
                r.header("x-gitquarry-event").unwrap().to_string(),
                serde_json::from_str(&r.body).unwrap(),
            )
        })
        .collect();
    seen.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(seen[0].0, "issue");
    assert_eq!(
        seen[0].1,
        serde_json::json!({
            "schema": 1, "event": "issue", "action": "opened",
            "repository": { "uid": uid.as_str(), "path": "alice/proj" },
            "sender": null, "number": 3,
            "refs": [], "refs_truncated": false,
        })
    );
    assert_eq!(seen[1].0, "merge_request");
    assert_eq!(seen[1].1["action"], "merged");
    assert_eq!(seen[1].1["number"], 4);
    assert_eq!(seen[1].1["sender"], serde_json::json!({ "name": "bob" }));
    assert_eq!(seen[1].1["head_sha"], "a".repeat(40));
    assert_eq!(seen[1].1["merge_commit_sha"], "b".repeat(40));
}

#[tokio::test]
async fn comment_and_review_events_reach_only_the_webhooks_subscribed_to_them() {
    let s = setup().await;
    let rx = Receiver::start(|_| Reply::Status(204)).await;
    let uid = &s.repo.uid;
    hook(&s.ctx, uid, rx.port(), &[WebhookEvent::MergeRequest], &s.resolver).await;
    hook(
        &s.ctx,
        uid,
        rx.port(),
        &[WebhookEvent::MergeRequestComment, WebhookEvent::MergeRequestReview],
        &s.resolver,
    )
    .await;
    let comment = RepoEvent::MergeRequestComment {
        repo_uid: uid.clone(),
        number: 5,
        author: "bob".to_string(),
    };
    let review = RepoEvent::MergeRequestReview {
        repo_uid: uid.clone(),
        number: 5,
        author: "carol".to_string(),
        verdict: ReviewVerdict::Approved,
    };
    assert_eq!(s.engine.enqueue(&comment).await.unwrap(), 1);
    assert_eq!(s.engine.enqueue(&review).await.unwrap(), 1);
    assert_eq!(drain(&s.engine, &s.clock).await, 2);

    let mut seen: Vec<(String, serde_json::Value)> = rx
        .take()
        .into_iter()
        .map(|r| {
            (
                r.header("x-gitquarry-event").unwrap().to_string(),
                serde_json::from_str(&r.body).unwrap(),
            )
        })
        .collect();
    seen.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(seen[0].0, "merge_request_comment");
    assert_eq!(
        seen[0].1,
        serde_json::json!({
            "schema": 1, "event": "merge_request_comment", "action": "created",
            "repository": { "uid": uid.as_str(), "path": "alice/proj" },
            "sender": { "name": "bob" }, "number": 5,
            "refs": [], "refs_truncated": false,
        })
    );
    assert_eq!(seen[1].0, "merge_request_review");
    assert_eq!(seen[1].1["action"], "approved");
    assert_eq!(seen[1].1["sender"], serde_json::json!({ "name": "carol" }));
}

#[tokio::test]
async fn new_commits_go_only_to_merge_request_updated_and_edits_only_to_merge_request() {
    let s = setup().await;
    let uid = &s.repo.uid;
    let edits = Receiver::start(|_| Reply::Status(204)).await;
    let commits = Receiver::start(|_| Reply::Status(204)).await;
    let both = Receiver::start(|_| Reply::Status(204)).await;
    hook(&s.ctx, uid, edits.port(), &[WebhookEvent::MergeRequest], &s.resolver).await;
    hook(
        &s.ctx,
        uid,
        commits.port(),
        &[WebhookEvent::MergeRequestUpdated],
        &s.resolver,
    )
    .await;
    hook(
        &s.ctx,
        uid,
        both.port(),
        &[WebhookEvent::MergeRequest, WebhookEvent::MergeRequestUpdated],
        &s.resolver,
    )
    .await;
    let event = |action, actor: &str| RepoEvent::MergeRequest {
        repo_uid: uid.clone(),
        number: 6,
        action,
        actor: Some(actor.to_string()),
        head_sha: Some("c".repeat(40)),
        merge_commit_sha: None,
    };
    let moved = event(MergeRequestAction::SourceMoved, "bob");
    let edited = event(MergeRequestAction::Updated, "carol");
    assert_eq!(s.engine.enqueue(&moved).await.unwrap(), 2);
    assert_eq!(s.engine.enqueue(&edited).await.unwrap(), 2);
    assert_eq!(drain(&s.engine, &s.clock).await, 4);

    let delivered = |rx: &Receiver| {
        let mut seen: Vec<(String, String, String)> = rx
            .take()
            .into_iter()
            .map(|r| {
                let body: serde_json::Value = serde_json::from_str(&r.body).unwrap();
                assert_eq!(body["action"], "updated");
                assert_eq!(body["head_sha"], "c".repeat(40));
                assert!(
                    body.get("merge_commit_sha").is_none(),
                    "unknown merge_commit_sha is omitted, not null"
                );
                (
                    r.header("x-gitquarry-event").unwrap().to_string(),
                    body["event"].as_str().unwrap().to_string(),
                    body["sender"]["name"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        seen.sort();
        seen
    };
    let pair = |event: &str, sender: &str| (event.to_string(), event.to_string(), sender.to_string());
    assert_eq!(delivered(&edits), [pair("merge_request", "carol")]);
    assert_eq!(delivered(&commits), [pair("merge_request_updated", "bob")]);
    assert_eq!(
        delivered(&both),
        [pair("merge_request", "carol"), pair("merge_request_updated", "bob")]
    );
}

#[tokio::test]
async fn a_push_too_big_keeps_the_refs_that_fit() {
    let s = setup().await;
    let rx = Receiver::start(|_| Reply::Status(200)).await;
    let uid = &s.repo.uid;
    hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    let refs: Vec<RefUpdate> = (0..3000)
        .map(|i| RefUpdate {
            refname: format!("refs/tags/{i:05}-{}", "x".repeat(40)),
            old: Some("2".repeat(40)),
            new: Some("3".repeat(40)),
        })
        .collect();
    let event = RepoEvent::Push {
        repo_uid: uid.clone(),
        refs: refs.clone(),
        pusher: None,
    };
    s.engine.enqueue(&event).await.unwrap();
    drain(&s.engine, &s.clock).await;

    let request = rx.take().pop().unwrap();
    assert!(request.body.len() <= MAX_PAYLOAD_BYTES);
    let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(body["refs_truncated"], true);
    assert_eq!(body["sender"], serde_json::Value::Null);
    let sent = body["refs"].as_array().unwrap();
    assert!(!sent.is_empty() && sent.len() < refs.len());
    for (sent, original) in sent.iter().zip(&refs) {
        assert_eq!(sent["ref"], original.refname.as_str());
    }
}

#[test]
fn the_backoff_schedule_is_fixed() {
    assert_eq!(retry_delay(0), None);
    assert_eq!(retry_delay(1), Some(Duration::from_secs(10)));
    assert_eq!(retry_delay(2), Some(Duration::from_secs(60)));
    assert_eq!(retry_delay(3), Some(Duration::from_secs(600)));
    assert_eq!(retry_delay(4), Some(Duration::from_secs(3600)));
    assert_eq!(retry_delay(5), Some(Duration::from_secs(6 * 3600)));
    assert_eq!(retry_delay(6), None, "six attempts in all");
    assert_eq!(MAX_ATTEMPTS, 6);
}

#[tokio::test]
async fn a_500_is_retried_after_its_backoff() {
    let s = setup().await;
    let rx = Receiver::start(|n| Reply::Status(if n == 0 { 500 } else { 200 })).await;
    let uid = &s.repo.uid;
    let id = hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    s.engine.enqueue(&push(uid)).await.unwrap();
    let start = s.clock.now_ms() / 1000;

    assert_eq!(s.engine.poll().await.unwrap(), 1);
    assert_eq!(s.engine.poll().await.unwrap(), 0, "not due before its backoff");
    let failed = summaries(&s.ctx, uid, &id).await.remove(0);
    assert_eq!(failed.status, DeliveryStatus::Pending);
    assert_eq!(failed.attempts, 1);
    assert_eq!(failed.last_status_code, Some(500));
    assert_eq!(failed.last_error, Some(DeliveryFailure::HttpStatus));
    assert!((start + 10..=start + 11).contains(&failed.next_attempt_at));

    s.clock.advance(Duration::from_secs(12));
    assert_eq!(s.engine.poll().await.unwrap(), 1);
    let done = summaries(&s.ctx, uid, &id).await.remove(0);
    assert_eq!(done.status, DeliveryStatus::Succeeded);
    assert_eq!(done.attempts, 2);
    let requests = rx.take();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].header("x-gitquarry-delivery"),
        requests[1].header("x-gitquarry-delivery")
    );
}

#[tokio::test]
async fn six_failed_attempts_fail_the_delivery_and_count_against_the_webhook() {
    let s = setup().await;
    let rx = Receiver::start(|n| Reply::Status(if n < 6 { 503 } else { 200 })).await;
    let uid = &s.repo.uid;
    let id = hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    s.engine.enqueue(&push(uid)).await.unwrap();

    assert_eq!(drain(&s.engine, &s.clock).await, 6);
    let failed = summaries(&s.ctx, uid, &id).await.remove(0);
    assert_eq!(failed.status, DeliveryStatus::Failed);
    assert_eq!(failed.attempts, 6);
    let hook_now = webhook::get(&s.ctx, uid, &id).await.unwrap();
    assert_eq!(hook_now.consecutive_failures, 1);
    assert!(hook_now.active);

    s.engine.enqueue(&push(uid)).await.unwrap();
    assert_eq!(drain(&s.engine, &s.clock).await, 1);
    assert_eq!(webhook::get(&s.ctx, uid, &id).await.unwrap().consecutive_failures, 0);
}

#[tokio::test]
async fn a_destination_that_now_resolves_somewhere_forbidden_is_never_contacted() {
    let s = setup().await;
    let rx = Receiver::start(|_| Reply::Status(200)).await;
    let uid = &s.repo.uid;
    let id = hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    s.resolver.set("10.0.0.7");
    s.engine.enqueue(&push(uid)).await.unwrap();

    assert_eq!(drain(&s.engine, &s.clock).await, 1, "refused for good, not retried");
    assert_eq!(rx.connections.load(Ordering::SeqCst), 0);
    let refused = summaries(&s.ctx, uid, &id).await.remove(0);
    assert_eq!(refused.status, DeliveryStatus::Failed);
    assert_eq!(refused.last_error, Some(DeliveryFailure::DestinationRefused));
    assert_eq!(refused.last_status_code, None);
    assert_eq!(webhook::get(&s.ctx, uid, &id).await.unwrap().consecutive_failures, 1);
}

#[tokio::test]
async fn twenty_failed_deliveries_disable_the_webhook_with_an_audit_entry() {
    let s = setup().await;
    let rx = Receiver::start(|_| Reply::Status(200)).await;
    let uid = &s.repo.uid;
    let id = hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    s.resolver.set("169.254.169.254");
    for _ in 0..20 {
        assert_eq!(s.engine.enqueue(&push(uid)).await.unwrap(), 1);
    }

    assert_eq!(drain(&s.engine, &s.clock).await, 20);
    let disabled = webhook::get(&s.ctx, uid, &id).await.unwrap();
    assert!(!disabled.active);
    assert_eq!(disabled.consecutive_failures, 20);
    assert_eq!(disabled.disabled_reason.as_deref(), Some(DISABLED_REASON));
    let entries = audit::list_recent(&s.ctx.backend, &s.ctx.cipher).await.unwrap();
    let entry = entries.iter().find(|e| e.action == "webhook.disabled").unwrap();
    assert_eq!(entry.actor, "system");
    assert_eq!(entry.target, "alice/proj");
    assert!(entry.detail.as_deref().unwrap().contains(id.as_str()));

    assert_eq!(
        s.engine.enqueue(&push(uid)).await.unwrap(),
        0,
        "a disabled webhook gets nothing new"
    );
    assert_eq!(rx.connections.load(Ordering::SeqCst), 0);
}

/// An engine whose read cache holds the webhook as it is now, while `s.ctx`
/// goes on writing to the bucket behind it.
async fn engine_with_the_webhook_cached(s: &Setup, dir: &Path) -> Engine {
    let uid = &s.repo.uid;
    let cached = AppContext {
        webhooks: policy(),
        backend: Arc::new(s3db::CachedBackend::new(s.ctx.backend(), s3db::CacheConfig::default())),
        ..gitquarry_test_support::ctx(dir)
    };
    let engine = Engine::new(Arc::new(cached), s.resolver.clone(), s.clock.clone());
    assert_eq!(engine.enqueue(&push(uid)).await.unwrap(), 1);
    assert_eq!(engine.poll().await.unwrap(), 1);
    assert_eq!(
        engine.enqueue(&push(uid)).await.unwrap(),
        1,
        "queued for the old webhook"
    );
    engine
}

#[tokio::test]
async fn a_webhook_another_process_repointed_is_sent_to_its_new_url_at_once() {
    let s = setup().await;
    let (old, new) = (
        Receiver::start(|_| Reply::Status(200)).await,
        Receiver::start(|_| Reply::Status(200)).await,
    );
    let uid = &s.repo.uid;
    let id = hook(&s.ctx, uid, old.port(), &[WebhookEvent::Push], &s.resolver).await;
    let dir = tempfile::tempdir().unwrap();
    let engine = engine_with_the_webhook_cached(&s, dir.path()).await;

    let changes = WebhookChanges {
        url: &format!("http://receiver.invalid:{}/hook", new.port()),
        events: BTreeSet::from([WebhookEvent::Push]),
        active: true,
    };
    webhook::update(&s.ctx, uid, &id, changes, s.resolver.as_ref())
        .await
        .unwrap();
    assert_eq!(engine.poll().await.unwrap(), 1);

    assert_eq!((old.count(), new.count()), (1, 1));
}

#[tokio::test]
async fn an_event_type_another_process_removed_is_not_sent_any_more() {
    let s = setup().await;
    let rx = Receiver::start(|_| Reply::Status(200)).await;
    let uid = &s.repo.uid;
    let id = hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    let dir = tempfile::tempdir().unwrap();
    let engine = engine_with_the_webhook_cached(&s, dir.path()).await;
    let url = format!("http://receiver.invalid:{}/hook", rx.port());
    let subscribe = async |events| {
        let changes = WebhookChanges {
            url: &url,
            events: BTreeSet::from(events),
            active: true,
        };
        webhook::update(&s.ctx, uid, &id, changes, s.resolver.as_ref())
            .await
            .unwrap();
    };

    subscribe([WebhookEvent::Issue]).await;
    assert_eq!(engine.poll().await.unwrap(), 0);

    assert_eq!(rx.count(), 1, "only the one from before");
    let listed = summaries(&s.ctx, uid, &id).await;
    let refused = |d: &&DeliverySummary| d.last_error == Some(DeliveryFailure::EventUnsubscribed);
    let dropped = listed.iter().find(refused).expect("it says why it wasn't sent");
    assert_eq!((dropped.status, dropped.attempts), (DeliveryStatus::Failed, 0));
    let stored = webhook::get(&s.ctx, uid, &id).await.unwrap();
    assert_eq!(stored.consecutive_failures, 0);

    // Somebody asks for this one by hand, whatever the webhook subscribes to.
    delivery::redeliver(&s.ctx, uid, &id, &dropped.id).await.unwrap();
    s.clock.advance(Duration::from_secs(5));
    assert_eq!(s.engine.poll().await.unwrap(), 1);
    assert_eq!(rx.count(), 2);
}

#[tokio::test]
async fn a_webhook_another_process_disabled_or_deleted_receives_nothing_more() {
    let s = setup().await;
    let rx = Receiver::start(|_| Reply::Status(200)).await;
    let uid = &s.repo.uid;
    let id = hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    let dir = tempfile::tempdir().unwrap();
    let engine = engine_with_the_webhook_cached(&s, dir.path()).await;

    let changes = WebhookChanges {
        url: &format!("http://receiver.invalid:{}/hook", rx.port()),
        events: BTreeSet::from([WebhookEvent::Push]),
        active: false,
    };
    webhook::update(&s.ctx, uid, &id, changes, s.resolver.as_ref())
        .await
        .unwrap();
    assert_eq!(engine.poll().await.unwrap(), 0, "disabled");
    let refused = summaries(&s.ctx, uid, &id).await;
    let inactive = Some(DeliveryFailure::WebhookInactive);
    assert_eq!(refused.iter().filter(|d| d.last_error == inactive).count(), 1);

    // Only the webhook: a deletion cut short leaves its queued deliveries.
    let id = hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    let engine = engine_with_the_webhook_cached(&s, dir.path()).await;
    let sent = rx.count();
    let stored = keys(&s.ctx, &format!("repos/{uid}/")).await;
    let hook_key = stored
        .iter()
        .find(|key| key.ends_with(&format!("/{id}.json")))
        .expect("the webhook's own object");
    let _ = s.ctx.backend().delete(hook_key).await.unwrap();
    assert_eq!(engine.poll().await.unwrap(), 0, "deleted");

    assert_eq!(rx.count(), sent);
}

/// The worker's cache still has the delivery as failed, and its queue entry is
/// the only thing that would ever send it.
#[tokio::test]
async fn a_redelivery_asked_for_in_another_process_is_sent_despite_the_cache() {
    let s = setup().await;
    let rx = Receiver::start(|_| Reply::Status(200)).await;
    let uid = &s.repo.uid;
    let id = hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    let dir = tempfile::tempdir().unwrap();
    let engine = engine_with_the_webhook_cached(&s, dir.path()).await;
    let url = format!("http://receiver.invalid:{}/hook", rx.port());
    let set_active = async |active| {
        let changes = WebhookChanges {
            url: &url,
            events: BTreeSet::from([WebhookEvent::Push]),
            active,
        };
        webhook::update(&s.ctx, uid, &id, changes, s.resolver.as_ref())
            .await
            .unwrap();
    };
    set_active(false).await;
    assert_eq!(engine.poll().await.unwrap(), 0);
    set_active(true).await;
    let listed = summaries(&s.ctx, uid, &id).await;
    let failed = listed.iter().find(|d| d.status == DeliveryStatus::Failed).unwrap();

    delivery::redeliver(&s.ctx, uid, &id, &failed.id).await.unwrap();
    s.clock.advance(Duration::from_secs(5));

    assert_eq!(engine.poll().await.unwrap(), 1);
    assert_eq!(rx.count(), 2);
}

/// The web page asking has just seen the delivery pending, and another process
/// has finished it since.
#[tokio::test]
async fn a_delivery_another_process_finished_can_be_redelivered_despite_the_cache() {
    let s = setup().await;
    let rx = Receiver::start(|_| Reply::Status(200)).await;
    let uid = &s.repo.uid;
    let id = hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    let dir = tempfile::tempdir().unwrap();
    let cached = AppContext {
        backend: Arc::new(s3db::CachedBackend::new(s.ctx.backend(), s3db::CacheConfig::default())),
        ..gitquarry_test_support::ctx(dir.path())
    };
    s.engine.enqueue(&push(uid)).await.unwrap();
    let queued = summaries(&cached, uid, &id).await.remove(0);
    assert!(matches!(
        delivery::redeliver(&cached, uid, &id, &queued.id).await,
        Err(RedeliverError::Pending)
    ));
    assert_eq!(s.engine.poll().await.unwrap(), 1);

    let again = delivery::redeliver(&cached, uid, &id, &queued.id).await.unwrap();

    assert_eq!((again.status, again.redelivery), (DeliveryStatus::Pending, true));
    s.clock.advance(Duration::from_secs(5));
    assert_eq!(s.engine.poll().await.unwrap(), 1);
    assert_eq!(rx.count(), 2);
}

/// Its entry is still queued then, so the redelivery adds none, and the worker
/// is about to delete that one.
#[tokio::test]
async fn a_redelivery_asked_for_as_the_delivery_leaves_the_queue_is_sent() {
    let s = setup().await;
    let rx = Receiver::start(|_| Reply::Status(200)).await;
    let uid = &s.repo.uid;
    let id = hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    s.engine.enqueue(&push(uid)).await.unwrap();
    let delivery_id = summaries(&s.ctx, uid, &id).await.remove(0).id;
    let queued = keys(&s.ctx, &format!("repos/{uid}/webhook-queue/")).await;
    assert_eq!(queued.len(), 1, "{queued:?}");
    let redelivery = {
        let (ctx, uid, id, delivery_id) = (Arc::clone(&s.ctx), uid.clone(), id.clone(), delivery_id.clone());
        async move {
            delivery::redeliver(&ctx, &uid, &id, &delivery_id).await.unwrap();
        }
    };
    let bucket = Arc::new(Interrupted::new(
        s.ctx.backend(),
        Before::Delete,
        queued[0].as_str(),
        redelivery,
    ));
    let dir = tempfile::tempdir().unwrap();
    let worker = AppContext {
        webhooks: policy(),
        backend: bucket.clone(),
        ..gitquarry_test_support::ctx(dir.path())
    };
    let engine = Engine::new(Arc::new(worker), s.resolver.clone(), s.clock.clone());
    engine.recover().await.unwrap();

    assert_eq!(engine.poll().await.unwrap(), 1);
    assert!(bucket.happened().await);
    s.clock.advance(Duration::from_secs(5));
    assert_eq!(drain(&engine, &s.clock).await, 1);

    assert_eq!(rx.count(), 2);
    let sent = summaries(&s.ctx, uid, &id).await.remove(0);
    assert_eq!((sent.status, sent.redelivery), (DeliveryStatus::Succeeded, true));
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    let s = setup().await;
    let elsewhere = Receiver::start(|_| Reply::Status(200)).await;
    let target = elsewhere.addr;
    let rx = Receiver::start(move |_| Reply::Redirect(target)).await;
    let uid = &s.repo.uid;
    let id = hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    s.engine.enqueue(&push(uid)).await.unwrap();

    assert_eq!(s.engine.poll().await.unwrap(), 1);
    assert_eq!(rx.count(), 1);
    assert_eq!(elsewhere.connections.load(Ordering::SeqCst), 0);
    let redirected = summaries(&s.ctx, uid, &id).await.remove(0);
    assert_eq!(redirected.status, DeliveryStatus::Pending);
    assert_eq!(redirected.last_status_code, Some(302));
    assert_eq!(redirected.last_error, Some(DeliveryFailure::Redirect));
}

/// Stamps the webhook's last redelivery `ahead` of now. The cooldown runs on
/// the wall clock, not the engine's, and a loaded machine can spend all of it
/// between two calls.
async fn hold_cooldown(ctx: &AppContext, uid: &Uid, id: &WebhookId, ahead: Duration) {
    let webhooks = s3db::Collection::new_owned(format!("{}/{uid}/webhooks", gitquarry_core::storage::REPOS_PREFIX))
        .without_history();
    let backend = ctx.backend();
    let (record, etag) = webhooks
        .get::<serde_json::Value>(backend.as_ref(), &ctx.cipher, id.as_str())
        .await
        .unwrap();
    let mut record = record.unwrap();
    assert_ne!(record["redelivered_at_ms"], 0, "no redelivery was stamped");
    let until = SystemTime::now().duration_since(UNIX_EPOCH).unwrap() + ahead;
    record["redelivered_at_ms"] = (until.as_millis() as u64).into();
    let written = webhooks
        .put(backend.as_ref(), &ctx.cipher, id.as_str(), &record, etag.as_deref())
        .await
        .unwrap();
    assert!(matches!(written, Cas::Ok));
}

#[tokio::test]
async fn a_redelivery_keeps_its_id_and_body_and_signs_with_the_current_secret() {
    let s = setup().await;
    let rx = Receiver::start(|_| Reply::Status(200)).await;
    let uid = &s.repo.uid;
    let id = hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    s.engine.enqueue(&push(uid)).await.unwrap();

    let queued = summaries(&s.ctx, uid, &id).await.remove(0);
    assert!(matches!(
        delivery::redeliver(&s.ctx, uid, &id, &queued.id).await,
        Err(RedeliverError::Pending)
    ));
    drain(&s.engine, &s.clock).await;

    let unknown: DeliveryId = "0190d6a0-0000-7000-8000-000000000000".parse().unwrap();
    assert!(matches!(
        delivery::redeliver(&s.ctx, uid, &id, &unknown).await,
        Err(RedeliverError::DeliveryNotFound)
    ));
    let other: WebhookId = "0123456789abcdef".parse().unwrap();
    assert!(matches!(
        delivery::redeliver(&s.ctx, uid, &other, &queued.id).await,
        Err(RedeliverError::WebhookNotFound)
    ));

    webhook::rotate_secret(&s.ctx, uid, &id, SecretChoice::Own(ROTATED))
        .await
        .unwrap();
    let requeued = delivery::redeliver(&s.ctx, uid, &id, &queued.id).await.unwrap();
    assert_eq!(requeued.id, queued.id);
    assert_eq!(requeued.status, DeliveryStatus::Pending);
    assert_eq!(requeued.attempts, 0);
    assert!(requeued.redelivery);
    assert!(matches!(
        delivery::redeliver(&s.ctx, uid, &id, &queued.id).await,
        Err(RedeliverError::Pending)
    ));
    assert_eq!(s.engine.poll().await.unwrap(), 1, "a redelivery is picked up at once");
    let ahead = Duration::from_secs(3600);
    hold_cooldown(&s.ctx, uid, &id, ahead).await;
    match delivery::redeliver(&s.ctx, uid, &id, &queued.id).await {
        Err(RedeliverError::RateLimited { retry_after }) => {
            let interval = delivery::REDELIVERY_INTERVAL;
            assert!(
                retry_after > interval && retry_after <= ahead + interval,
                "{retry_after:?}"
            );
        }
        other => panic!("expected the rate limit, got {other:?}"),
    }

    let requests = rx.take();
    assert_eq!(requests.len(), 2);
    let (first, again) = (&requests[0], &requests[1]);
    assert_eq!(
        again.header("x-gitquarry-delivery"),
        Some(queued.id.as_str()),
        "same delivery id"
    );
    assert_eq!(again.header("x-gitquarry-redelivery"), Some("true"));
    assert_eq!(again.body, first.body);
    let timestamp = again.header("x-gitquarry-timestamp").unwrap();
    assert_eq!(
        again.header("x-gitquarry-signature"),
        Some(expected_signature(ROTATED, timestamp, &again.body).as_str())
    );
    assert_ne!(
        again.header("x-gitquarry-signature"),
        Some(expected_signature(SECRET, timestamp, &again.body).as_str())
    );
    let done = summaries(&s.ctx, uid, &id).await.remove(0);
    assert_eq!(done.status, DeliveryStatus::Succeeded);
    assert!(done.redelivery);
}

#[tokio::test]
async fn pending_deliveries_survive_a_restart() {
    let s = setup().await;
    let rx = Receiver::start(|_| Reply::Status(200)).await;
    let uid = &s.repo.uid;
    hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    s.engine.enqueue(&push(uid)).await.unwrap();
    drop(s.engine);

    let other = tempfile::tempdir().unwrap();
    let restarted = sibling(&s.ctx, other.path());
    let engine = Engine::new(restarted, s.resolver.clone(), s.clock.clone());
    assert_eq!(engine.recover().await.unwrap(), 1);
    assert_eq!(drain(&engine, &s.clock).await, 1);
    assert_eq!(rx.count(), 1);
}

#[tokio::test]
async fn two_engines_over_one_bucket_never_send_the_same_attempt() {
    let s = setup().await;
    let rx = Receiver::start(|_| Reply::SlowOk(Duration::from_millis(50))).await;
    let uid = &s.repo.uid;
    for _ in 0..2 {
        hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    }
    for _ in 0..4 {
        s.engine.enqueue(&push(uid)).await.unwrap();
    }
    let other = tempfile::tempdir().unwrap();
    let second = Engine::new(sibling(&s.ctx, other.path()), s.resolver.clone(), s.clock.clone());
    second.recover().await.unwrap();

    let mut attempts = 0;
    for _ in 0..100 {
        let (a, b) = tokio::join!(s.engine.poll(), second.poll());
        attempts += a.unwrap() + b.unwrap();
        if rx.count() == 8 && attempts == 8 {
            break;
        }
    }
    let (a, b) = tokio::join!(s.engine.poll(), second.poll());
    attempts += a.unwrap() + b.unwrap();
    assert_eq!(attempts, 8);
    let ids: Vec<String> = rx
        .take()
        .iter()
        .map(|r| r.header("x-gitquarry-delivery").unwrap().to_string())
        .collect();
    let distinct: BTreeSet<&String> = ids.iter().collect();
    assert_eq!(ids.len(), 8);
    assert_eq!(distinct.len(), 8, "every delivery sent exactly once");
}

#[tokio::test]
async fn only_the_newest_fifty_deliveries_are_kept_and_listed_without_bodies() {
    let s = setup().await;
    let rx = Receiver::start(|_| Reply::Status(200)).await;
    let uid = &s.repo.uid;
    let id = hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    for _ in 0..55 {
        s.engine.enqueue(&push(uid)).await.unwrap();
    }
    assert_eq!(drain(&s.engine, &s.clock).await, 55);

    let mut sent: Vec<DeliveryId> = rx
        .take()
        .iter()
        .map(|r| r.header("x-gitquarry-delivery").unwrap().parse().unwrap())
        .collect();
    sent.sort_unstable_by(|a, b| b.cmp(a));
    sent.truncate(50);
    let stored = list_all_keys(s.ctx.backend().as_ref(), &format!("repos/{uid}/webhook-deliveries/"))
        .await
        .unwrap();
    assert_eq!(stored.len(), 50);
    let listed = delivery::list_deliveries(&s.ctx, uid, &id, 500).await.unwrap();
    assert_eq!(listed.iter().map(|d| d.id.clone()).collect::<Vec<_>>(), sent);
    let three = delivery::list_deliveries(&s.ctx, uid, &id, 3).await.unwrap();
    assert_eq!(three, listed[..3]);
    for queue in [
        format!("repos/{uid}/webhook-queue/"),
        ".conf/index/webhook-queues/".to_string(),
    ] {
        assert!(
            list_all_keys(s.ctx.backend().as_ref(), &queue)
                .await
                .unwrap()
                .is_empty(),
            "{queue} left behind"
        );
    }
}

async fn keys(ctx: &AppContext, prefix: &str) -> Vec<String> {
    list_all_keys(ctx.backend().as_ref(), prefix).await.unwrap()
}

#[tokio::test]
async fn deliveries_go_with_their_webhook_and_their_repo_and_never_to_a_fork() {
    let s = setup().await;
    let rx = Receiver::start(|_| Reply::Status(200)).await;
    let uid = &s.repo.uid;
    let gone = hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    let kept = hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    s.engine.enqueue(&push(uid)).await.unwrap();

    let fork = repo::fork(
        &s.ctx,
        &s.repo,
        "bob/proj",
        None,
        OwnerRef::User(Uid::from("u-bob".to_string())),
        "bob",
        gitquarry_i18n::Locale::DEFAULT,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        keys(&s.ctx, &format!("repos/{}/webhook-deliveries/", fork.uid))
            .await
            .is_empty()
    );
    assert!(
        keys(&s.ctx, &format!("repos/{}/webhook-queue/", fork.uid))
            .await
            .is_empty()
    );

    webhook::delete(&s.ctx, uid, &gone).await.unwrap();
    assert!(
        keys(&s.ctx, &format!("repos/{uid}/webhook-deliveries/{gone}/"))
            .await
            .is_empty()
    );
    assert!(
        keys(&s.ctx, &format!("repos/{uid}/webhook-queue/{gone}/"))
            .await
            .is_empty()
    );
    assert_eq!(
        keys(&s.ctx, &format!("repos/{uid}/webhook-queue/{kept}/")).await.len(),
        1
    );

    repo::delete(&s.ctx, &s.repo, "alice/proj").await.unwrap();
    repo::purge(&s.ctx, &s.repo, "alice/proj").await.unwrap();
    assert!(keys(&s.ctx, &format!("repos/{uid}/")).await.is_empty());
    assert!(keys(&s.ctx, ".conf/index/webhook-queues/").await.is_empty());
    assert_eq!(
        drain(&s.engine, &s.clock).await,
        0,
        "a purged repo's deliveries are never sent"
    );
    assert_eq!(rx.connections.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_deleted_repo_sends_nothing_until_it_is_restored() {
    let s = setup().await;
    let rx = Receiver::start(|n| Reply::Status(if n == 0 { 500 } else { 200 })).await;
    let uid = &s.repo.uid;
    let id = hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    s.engine.enqueue(&push(uid)).await.unwrap();
    assert_eq!(s.engine.poll().await.unwrap(), 1);
    let retried = summaries(&s.ctx, uid, &id).await.remove(0);
    s.engine.enqueue(&push(uid)).await.unwrap();

    repo::delete(&s.ctx, &s.repo, "alice/proj").await.unwrap();
    s.engine.enqueue(&push(uid)).await.unwrap();
    assert_eq!(
        drain(&s.engine, &s.clock).await,
        0,
        "neither a retry nor a first attempt"
    );
    assert_eq!(rx.count(), 1);
    let held = summaries(&s.ctx, uid, &id).await;
    assert_eq!(held.len(), 3);
    assert!(held.iter().all(|d| d.status == DeliveryStatus::Pending), "{held:?}");
    let still = held.iter().find(|d| d.id == retried.id).unwrap();
    assert_eq!(*still, retried, "being held costs no attempt");

    repo::restore(&s.ctx, &s.repo).await.unwrap();
    assert!(s.engine.poll().await.unwrap() > 0, "on the next pass");
    drain(&s.engine, &s.clock).await;

    assert_eq!(rx.count(), 4);
    let sent = summaries(&s.ctx, uid, &id).await;
    assert!(sent.iter().all(|d| d.status == DeliveryStatus::Succeeded), "{sent:?}");
    let sent_again = sent.iter().find(|d| d.id == retried.id).unwrap();
    assert_eq!(sent_again.attempts, 2);
}

#[tokio::test]
async fn a_repo_another_process_deleted_sends_nothing_until_that_one_restores_it() {
    let s = setup().await;
    let rx = Receiver::start(|_| Reply::Status(200)).await;
    let uid = &s.repo.uid;
    hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    let dir = tempfile::tempdir().unwrap();
    let engine = engine_with_the_webhook_cached(&s, dir.path()).await;

    repo::delete(&s.ctx, &s.repo, "alice/proj").await.unwrap();
    assert_eq!(drain(&engine, &s.clock).await, 0);
    assert_eq!(rx.count(), 1, "only the one from before");

    repo::restore(&s.ctx, &s.repo).await.unwrap();
    s.clock.advance(delivery::RECOVERY_INTERVAL);
    assert_eq!(engine.poll().await.unwrap(), 1);
    assert_eq!(rx.count(), 2);
}

#[tokio::test]
async fn a_repo_deleted_as_the_worker_reads_its_webhook_sends_nothing() {
    let s = setup().await;
    let rx = Receiver::start(|_| Reply::Status(200)).await;
    let uid = &s.repo.uid;
    let id = hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    s.engine.enqueue(&push(uid)).await.unwrap();
    let deleter = Arc::clone(&s.ctx);
    let repo = ResolvedRepo {
        remote: s.ctx.remote_for_uid(uid),
        uid: uid.clone(),
    };
    let bucket = Arc::new(Interrupted::new(
        s.ctx.backend(),
        Before::Get,
        format!("repos/{uid}/webhooks/{id}.json"),
        async move { repo::delete(&deleter, &repo, "alice/proj").await.unwrap() },
    ));
    let dir = tempfile::tempdir().unwrap();
    let worker = AppContext {
        webhooks: policy(),
        backend: bucket.clone(),
        ..gitquarry_test_support::ctx(dir.path())
    };
    let engine = Engine::new(Arc::new(worker), s.resolver.clone(), s.clock.clone());
    engine.recover().await.unwrap();

    let attempts = engine.poll().await.unwrap();
    assert!(bucket.happened().await);
    assert_eq!(attempts, 0);
    assert_eq!(rx.connections.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_redelivery_waits_while_its_repo_is_deleted() {
    let s = setup().await;
    let rx = Receiver::start(|_| Reply::Status(200)).await;
    let uid = &s.repo.uid;
    let id = hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    s.engine.enqueue(&push(uid)).await.unwrap();
    assert_eq!(drain(&s.engine, &s.clock).await, 1);
    let finished = summaries(&s.ctx, uid, &id).await.remove(0);

    delivery::redeliver(&s.ctx, uid, &id, &finished.id).await.unwrap();
    repo::delete(&s.ctx, &s.repo, "alice/proj").await.unwrap();
    assert_eq!(drain(&s.engine, &s.clock).await, 0);
    assert_eq!(rx.count(), 1);

    repo::restore(&s.ctx, &s.repo).await.unwrap();
    assert_eq!(s.engine.poll().await.unwrap(), 1);
    assert_eq!(rx.take()[1].header("x-gitquarry-redelivery"), Some("true"));
}

#[tokio::test]
async fn a_new_repo_under_a_purged_name_gets_none_of_its_deliveries() {
    let s = setup().await;
    let (old, new) = (
        Receiver::start(|_| Reply::Status(200)).await,
        Receiver::start(|_| Reply::Status(200)).await,
    );
    hook(&s.ctx, &s.repo.uid, old.port(), &[WebhookEvent::Push], &s.resolver).await;
    s.engine.enqueue(&push(&s.repo.uid)).await.unwrap();
    repo::delete(&s.ctx, &s.repo, "alice/proj").await.unwrap();
    assert_eq!(s.engine.poll().await.unwrap(), 0);
    repo::purge(&s.ctx, &s.repo, "alice/proj").await.unwrap();

    let successor = repo(&s.ctx).await;
    assert_ne!(successor.uid, s.repo.uid);
    hook(&s.ctx, &successor.uid, new.port(), &[WebhookEvent::Push], &s.resolver).await;
    assert_eq!(drain(&s.engine, &s.clock).await, 0, "nothing is inherited");
    s.engine.enqueue(&push(&successor.uid)).await.unwrap();
    assert_eq!(drain(&s.engine, &s.clock).await, 1);

    assert_eq!(old.connections.load(Ordering::SeqCst), 0);
    let received = new.take();
    assert_eq!(received.len(), 1);
    assert!(
        received[0].body.contains(successor.uid.as_str()),
        "{}",
        received[0].body
    );
}

#[tokio::test]
async fn an_attempt_under_way_as_its_repo_is_purged_writes_nothing_back() {
    let s = setup().await;
    let rx = Receiver::start(|_| Reply::SlowOk(Duration::from_secs(2))).await;
    let uid = &s.repo.uid;
    hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    s.engine.enqueue(&push(uid)).await.unwrap();
    let engine = s.engine.clone();
    let sending = tokio::spawn(async move { engine.poll().await.unwrap() });
    tokio::time::timeout(Duration::from_secs(10), async {
        while rx.count() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the attempt reaches the receiver");

    repo::delete(&s.ctx, &s.repo, "alice/proj").await.unwrap();
    repo::purge(&s.ctx, &s.repo, "alice/proj").await.unwrap();
    assert_eq!(sending.await.unwrap(), 1);

    assert_eq!(drain(&s.engine, &s.clock).await, 0);
    assert!(keys(&s.ctx, &format!("repos/{uid}/")).await.is_empty());
    assert!(keys(&s.ctx, ".conf/index/webhook-queues/").await.is_empty());
}

/// Collects every formatted log line.
#[derive(Clone)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The process-wide log capture. Global rather than thread-scoped: tracing
/// caches per call site whether anyone listens, and a test thread hitting a
/// call site first with no subscriber of its own makes a thread-scoped one
/// miss it. It also means every other test's log lines are checked too.
fn captured_logs() -> &'static Capture {
    static LOGS: std::sync::OnceLock<Capture> = std::sync::OnceLock::new();
    LOGS.get_or_init(|| {
        let logs = Capture(Arc::new(Mutex::new(Vec::new())));
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::set_global_default(subscriber).unwrap();
        logs
    })
}

#[tokio::test]
async fn no_secret_reaches_a_log_a_debug_print_or_a_stored_delivery() {
    let logs = captured_logs();

    let s = setup().await;
    let rx = Receiver::start(|_| Reply::Status(500)).await;
    let uid = &s.repo.uid;
    let failing = hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    s.engine.enqueue(&push(uid)).await.unwrap();
    drain(&s.engine, &s.clock).await;
    let refused = hook(&s.ctx, uid, rx.port(), &[WebhookEvent::Push], &s.resolver).await;
    s.resolver.set("10.0.0.7");
    s.engine.enqueue(&push(uid)).await.unwrap();
    drain(&s.engine, &s.clock).await;
    let redelivered = summaries(&s.ctx, uid, &failing).await.remove(0);
    delivery::redeliver(&s.ctx, uid, &failing, &redelivered.id)
        .await
        .unwrap();
    let refusal = delivery::redeliver(&s.ctx, uid, &failing, &redelivered.id).await;

    let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(
        logs.contains("refused at send time"),
        "the capture saw the engine's logs: {logs}"
    );
    let printed = format!(
        "{:?} {:?} {:?} {:?} {:?}",
        s.engine,
        summaries(&s.ctx, uid, &failing).await,
        summaries(&s.ctx, uid, &refused).await,
        webhook::get(&s.ctx, uid, &failing).await.unwrap(),
        refusal,
    );
    assert!(
        !logs.contains(SECRET) && !logs.contains(ROTATED),
        "a log line holds a secret"
    );
    assert!(!printed.contains(SECRET), "a Debug print holds the secret");
    for prefix in [
        format!("repos/{uid}/webhook-deliveries/"),
        format!("repos/{uid}/webhook-queue/"),
    ] {
        let keys = list_all_keys(s.ctx.backend().as_ref(), &prefix).await.unwrap();
        for key in keys {
            let (record, _) = get_json::<serde_json::Value>(s.ctx.backend().as_ref(), &key, &s.ctx.cipher)
                .await
                .unwrap();
            assert!(!record.to_string().contains(SECRET), "{key} holds the secret");
        }
    }
    assert!(!bucket_holds(s._dir.path(), SECRET), "the raw bucket holds the secret");
}

/// Every file under `root`, read raw.
fn bucket_holds(root: &Path, needle: &str) -> bool {
    fn walk(dir: &Path, needle: &[u8]) -> bool {
        std::fs::read_dir(dir).unwrap().any(|entry| {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, needle)
            } else {
                std::fs::read(&path)
                    .unwrap()
                    .windows(needle.len())
                    .any(|window| window == needle)
            }
        })
    }
    walk(root, needle.as_bytes())
}

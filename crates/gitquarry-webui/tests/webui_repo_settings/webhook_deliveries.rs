//! A webhook's deliveries page and its redelivery (#368), over deliveries the
//! real engine made. Receivers run on 127.0.0.1 behind names a test resolver
//! answers (`receiver.invalid`), and a refused destination is one the
//! resolver points at private space, so nothing ever leaves the machine.
//! Time is a manual clock: a retry is made due by moving it.

use crate::support::*;
use axum::http::StatusCode;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::webhook::{self, NewWebhook, SecretChoice};
use gitquarry_core::events::{IssueAction, RefUpdate, RepoEvent};
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::audit::AuditEntry;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::webhooks::delivery::{self, Clock, DeliveryStatus, DeliverySummary, Engine};
use gitquarry_core::webhooks::{DestinationPolicy, Resolver, WebhookEvent, WebhookId};
use gitquarry_test_support::PASSWORD;
use std::io::{Read, Write};
use std::net::{IpAddr, TcpListener};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SECRET: &str = "deliveries-secret-marker-368-abcd";
const PAYLOAD_MARKER: &str = "payload-marker-368";

struct ManualClock(AtomicU64);

impl ManualClock {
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
struct Switchable(RwLock<IpAddr>);

impl Switchable {
    fn set(&self, ip: &str) {
        *self.0.write().unwrap() = ip.parse().unwrap();
    }
}

#[async_trait::async_trait]
impl Resolver for Switchable {
    async fn lookup(&self, _host: &str) -> std::io::Result<Vec<IpAddr>> {
        Ok(vec![*self.0.read().unwrap()])
    }
}

/// An HTTP/1.1 receiver on 127.0.0.1 answering the `n`th request with
/// `status(n)`, on a thread of its own so it never waits on the runtime.
fn receiver(status: impl Fn(usize) -> u16 + Send + 'static) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for (n, stream) in listener.incoming().enumerate() {
            let Ok(mut stream) = stream else { return };
            let mut seen = Vec::new();
            let mut chunk = [0u8; 4096];
            while let Ok(read) = stream.read(&mut chunk) {
                if read == 0 {
                    break;
                }
                seen.extend_from_slice(&chunk[..read]);
                let text = String::from_utf8_lossy(&seen).to_ascii_lowercase();
                if let Some(head_end) = text.find("\r\n\r\n") {
                    let length = text[..head_end]
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .map_or(0, |v| v.trim().parse::<usize>().unwrap());
                    if seen.len() >= head_end + 4 + length {
                        break;
                    }
                }
            }
            let answer = format!(
                "HTTP/1.1 {} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                status(n)
            );
            let _ = stream.write_all(answer.as_bytes());
        }
    });
    port
}

struct Setup {
    gq: Instance,
    uid: Uid,
    resolver: Arc<Switchable>,
    clock: Arc<ManualClock>,
    engine: Engine,
    hook: WebhookId,
}

/// An instance whose `[webhooks]` admits plain http to 127.0.0.1, and one
/// webhook for push and issue events pointing at a receiver on `port`.
async fn setup(port: u16) -> Setup {
    let policy = serde_json::from_value::<DestinationPolicy>(
        serde_json::json!({ "allow_http": true, "allow_cidrs": ["127.0.0.1/32"] }),
    )
    .unwrap();
    let gq = Instance::with_webhooks(policy).await;
    let uid = gq.resolved().await.uid;
    let resolver = Arc::new(Switchable(RwLock::new("127.0.0.1".parse().unwrap())));
    let clock = Arc::new(ManualClock(AtomicU64::new(unix_ms())));
    let engine = Engine::new(Arc::clone(&gq.ctx), resolver.clone(), clock.clone());
    let url = format!("http://receiver.invalid:{port}/hook?token=query-marker-368");
    let hook = webhook::create(
        &gq.ctx,
        &uid,
        NewWebhook {
            url: &url,
            events: [WebhookEvent::Push, WebhookEvent::Issue].into_iter().collect(),
            secret: SecretChoice::Own(SECRET),
            created_by: "alice",
        },
        resolver.as_ref(),
    )
    .await
    .unwrap()
    .webhook
    .id;
    Setup {
        gq,
        uid,
        resolver,
        clock,
        engine,
        hook,
    }
}

impl Setup {
    async fn push(&self) {
        let event = RepoEvent::Push {
            repo_uid: self.uid.clone(),
            refs: vec![RefUpdate {
                refname: format!("refs/heads/{PAYLOAD_MARKER}"),
                old: None,
                new: Some("1111111111111111111111111111111111111111".to_string()),
            }],
            pusher: Some("alice".to_string()),
        };
        assert_eq!(self.engine.enqueue(&event).await.unwrap(), 1);
    }

    /// Polls until nothing is left, moving the clock past any backoff.
    async fn drain(&self) {
        let mut idle = 0;
        while idle < 3 {
            if self.engine.poll().await.unwrap() > 0 {
                idle = 0;
            } else {
                idle += 1;
                self.clock.advance(Duration::from_secs(7 * 3600));
            }
        }
    }

    async fn deliveries(&self) -> Vec<DeliverySummary> {
        delivery::list_deliveries(&self.gq.ctx, &self.uid, &self.hook, 50)
            .await
            .unwrap()
    }

    fn page_url(&self) -> String {
        format!("{}&deliveries={}", settings_url("settings_webhooks"), self.hook)
    }

    /// Moves the webhook's last redelivery an hour ahead and returns the stamp
    /// it had. The cooldown runs on the wall clock, not the engine's, and a
    /// loaded machine can spend all of it between two requests.
    async fn hold_cooldown(&self) -> u64 {
        let webhooks = s3db::Collection::new_owned(format!(
            "{}/{}/webhooks",
            gitquarry_core::storage::REPOS_PREFIX,
            self.uid
        ))
        .without_history();
        let backend = self.gq.ctx.backend();
        let (record, etag) = webhooks
            .get::<serde_json::Value>(backend.as_ref(), &self.gq.ctx.cipher, self.hook.as_str())
            .await
            .unwrap();
        let mut record = record.unwrap();
        let stamp = record["redelivered_at_ms"].as_u64().unwrap();
        record["redelivered_at_ms"] = (unix_ms() + 3_600_000).into();
        let written = webhooks
            .put(
                backend.as_ref(),
                &self.gq.ctx.cipher,
                self.hook.as_str(),
                &record,
                etag.as_deref(),
            )
            .await
            .unwrap();
        assert!(matches!(written, Cas::Ok));
        stamp
    }

    async fn redeliver(&self, session: &Session, delivery: &str) -> Page {
        self.gq
            .save(
                session,
                &[
                    ("conf_action", "redeliver_webhook"),
                    ("reauth", PASSWORD),
                    ("webhook_id", self.hook.as_str()),
                    ("delivery_id", delivery),
                ],
            )
            .await
    }
}

#[tokio::test]
async fn an_unconfirmed_redelivery_queues_nothing_and_stays_on_its_page() {
    let s = setup(receiver(|_| 200)).await;
    s.push().await;
    s.drain().await;
    let done = s.deliveries().await.remove(0);
    let alice = s.gq.login("alice").await;
    let fields = [
        ("conf_action", "redeliver_webhook"),
        ("webhook_id", s.hook.as_str()),
        ("delivery_id", done.id.as_str()),
    ];

    let page = s.gq.save(&alice, &fields).await;

    assert!(page.body.contains("flash-err"), "{}", page.body);
    assert_eq!(s.deliveries().await.len(), 1);
    assert_eq!(rows(&page.body).len(), 1, "{}", page.body);
    assert!(page.body.contains(r#"name="reauth""#), "{}", page.body);
}

/// Each delivery's row of the page, in page order.
fn rows(body: &str) -> Vec<&str> {
    body.split(r#"<tr class="webhook-delivery">"#)
        .skip(1)
        .map(|rest| rest.split("</tr>").next().unwrap())
        .collect()
}

const REDELIVER_BUTTON: &str = r#"value="redeliver_webhook""#;

fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

fn in_spanish(session: &Session) -> String {
    format!("{}; locale=es", session.cookie)
}

async fn redelivery_audits(gq: &Instance) -> Vec<AuditEntry> {
    gitquarry_core::storage::audit::list_recent(&gq.ctx.backend(), &gq.ctx.cipher)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.action == "webhook.redeliver")
        .collect()
}

#[tokio::test]
async fn the_log_shows_newest_first_what_each_delivery_did_and_never_its_body_or_secret() {
    let s = setup(receiver(|n| if n == 0 { 200 } else { 500 })).await;
    s.push().await;
    assert_eq!(s.engine.poll().await.unwrap(), 1);
    s.clock.advance(Duration::from_secs(1));
    let issue = RepoEvent::Issue {
        repo_uid: s.uid.clone(),
        number: 3,
        action: IssueAction::Opened,
    };
    assert_eq!(s.engine.enqueue(&issue).await.unwrap(), 1);
    assert_eq!(s.engine.poll().await.unwrap(), 1);
    let listed = s.deliveries().await;
    assert_eq!(listed[0].status, DeliveryStatus::Pending);
    assert_eq!(listed[1].status, DeliveryStatus::Succeeded);
    let alice = s.gq.login("alice").await;

    let list = s.gq.get(&settings_url("settings_webhooks"), Some(&alice)).await;
    assert!(
        list.body.contains(&format!("&amp;deliveries={}", s.hook)),
        "{}",
        list.body
    );

    let page = s.gq.get(&s.page_url(), Some(&alice)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("latest 50 deliveries"), "{}", page.body);
    let rows = rows(&page.body);
    assert_eq!(rows.len(), 2, "{}", page.body);

    let pending = rows[0];
    assert!(pending.contains("tasks"), "{pending}");
    assert!(pending.contains(">pending<"), "{pending}");
    assert!(pending.contains("<td>1</td>"), "attempts: {pending}");
    assert!(pending.contains("<td>500</td>"), "{pending}");
    assert!(pending.contains("answered with a status outside 2xx"), "{pending}");
    assert_eq!(
        pending.matches("<time").count(),
        2,
        "created and next attempt: {pending}"
    );
    assert!(!pending.contains(REDELIVER_BUTTON), "{pending}");

    let succeeded = rows[1];
    assert!(succeeded.contains("push"), "{succeeded}");
    assert!(succeeded.contains(">succeeded<"), "{succeeded}");
    assert!(succeeded.contains("<td>200</td>"), "{succeeded}");
    assert!(succeeded.contains(" ms</td>"), "{succeeded}");
    assert_eq!(succeeded.matches("<time").count(), 1, "{succeeded}");
    assert!(succeeded.contains(REDELIVER_BUTTON), "{succeeded}");
    let id = listed[1].id.as_str();
    assert!(
        succeeded.contains(&format!(r#"title="{id}">{}</code>"#, &id[id.len() - 8..])),
        "{succeeded}"
    );

    for leaked in [SECRET, PAYLOAD_MARKER, "query-marker-368", "sha256=", "1111111111"] {
        assert!(!page.body.contains(leaked), "{leaked} in {}", page.body);
    }
}

#[tokio::test]
async fn failures_read_as_words_in_both_locales() {
    let s = setup(receiver(|_| 200)).await;
    s.resolver.set("10.0.0.7");
    s.push().await;
    s.drain().await;
    let alice = s.gq.login("alice").await;

    let en = s.gq.get(&s.page_url(), Some(&alice)).await;
    assert!(en.body.contains(">failed<"), "{}", en.body);
    assert!(
        en.body.contains("destination refused by the server's webhook policy"),
        "{}",
        en.body
    );
    assert!(!en.body.contains("destination_refused"), "{}", en.body);

    let es = Session::get_as(&s.gq.app, &s.page_url(), Some(&in_spanish(&alice))).await;
    assert_eq!(es.status, StatusCode::OK);
    assert!(es.body.contains(">fallida<"), "{}", es.body);
    assert!(
        es.body
            .contains("destino rechazado por la política de webhooks del servidor"),
        "{}",
        es.body
    );
    assert!(es.body.contains("reenviar"), "{}", es.body);
}

#[tokio::test]
async fn the_log_stops_at_fifty_and_a_webhook_disabled_by_failures_comes_back_when_reactivated() {
    let s = setup(receiver(|_| 200)).await;
    s.resolver.set("10.0.0.7");
    for _ in 0..55 {
        s.push().await;
    }
    s.drain().await;
    let alice = s.gq.login("alice").await;

    let page = s.gq.get(&s.page_url(), Some(&alice)).await;
    assert_eq!(rows(&page.body).len(), 50);
    assert_eq!(page.body.matches(REDELIVER_BUTTON).count(), 50);
    assert!(page.body.contains("the webhook was disabled"), "{}", page.body);

    let disabled = webhook::get(&s.gq.ctx, &s.uid, &s.hook).await.unwrap();
    assert!(!disabled.active);
    let list = s.gq.get(&settings_url("settings_webhooks"), Some(&alice)).await;
    assert!(
        list.body.contains("disabled: too many failed deliveries"),
        "{}",
        list.body
    );
    let es = Session::get_as(&s.gq.app, &settings_url("settings_webhooks"), Some(&in_spanish(&alice))).await;
    assert!(
        es.body.contains("desactivado: demasiadas entregas fallidas"),
        "{}",
        es.body
    );

    // An IP literal: saving it checks the address without a lookup.
    let saved =
        s.gq.save(
            &alice,
            &[
                ("conf_action", "edit_webhook"),
                ("reauth", PASSWORD),
                ("webhook_id", s.hook.as_str()),
                ("webhook_url", "https://93.184.216.34/hook"),
                ("webhook_push", "1"),
                ("webhook_active", "1"),
            ],
        )
        .await;
    assert_eq!(saved.status, StatusCode::OK);
    let back = webhook::get(&s.gq.ctx, &s.uid, &s.hook).await.unwrap();
    assert!(back.active);
    assert_eq!(back.consecutive_failures, 0);
    assert_eq!(back.disabled_reason, None);
    let list = s.gq.get(&settings_url("settings_webhooks"), Some(&alice)).await;
    assert!(!list.body.contains("too many failed deliveries"), "{}", list.body);
}

#[tokio::test]
async fn redeliver_requeues_audits_and_refuses_pending_and_too_soon() {
    let s = setup(receiver(|_| 200)).await;
    s.push().await;
    s.clock.advance(Duration::from_secs(1));
    s.push().await;
    s.drain().await;
    let listed = s.deliveries().await;
    let (newer, older) = (listed[0].id.to_string(), listed[1].id.to_string());
    let alice = s.gq.login("alice").await;

    let before = unix_ms();
    let queued = s.redeliver(&alice, &older).await;
    let after = unix_ms();
    assert_eq!(queued.status, StatusCode::OK, "{}", queued.body);
    assert!(queued.body.contains("delivery queued again."), "{}", queued.body);
    let shown = rows(&queued.body);
    assert_eq!(shown.len(), 2, "the answer is the deliveries page: {}", queued.body);
    assert!(
        shown[1].contains(">pending<") && shown[1].contains(">redelivery<"),
        "{}",
        shown[1]
    );
    assert!(!shown[1].contains(REDELIVER_BUTTON));
    let again = s.deliveries().await;
    assert_eq!(again[1].id.as_str(), older);
    assert_eq!(again[1].status, DeliveryStatus::Pending);
    assert!(again[1].redelivery);
    assert_eq!(again[1].attempts, 0);

    let entries = redelivery_audits(&s.gq).await;
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0].actor, "alice");
    assert_eq!(entries[0].target, REPO);
    assert_eq!(
        entries[0].detail.as_deref(),
        Some(format!("id={} delivery={older}", s.hook).as_str())
    );

    let pending = s.redeliver(&alice, &older).await;
    assert!(
        pending.body.contains("that delivery is still pending"),
        "{}",
        pending.body
    );
    let stamp = s.hold_cooldown().await;
    assert!((before..=after).contains(&stamp), "{before} {stamp} {after}");
    let too_soon = s.redeliver(&alice, &newer).await;
    assert!(too_soon.body.contains("try again in "), "{}", too_soon.body);
    let es = Session {
        cookie: in_spanish(&alice),
        csrf: alice.csrf.clone(),
    };
    let too_soon = s.redeliver(&es, &newer).await;
    assert!(too_soon.body.contains("vuelve a intentarlo en "), "{}", too_soon.body);
    assert_eq!(s.deliveries().await[0].status, DeliveryStatus::Succeeded);

    for unknown in ["01900000-0000-7000-8000-000000000000", "../../x"] {
        let page = s.redeliver(&alice, unknown).await;
        assert!(page.body.contains("no such delivery"), "{unknown}: {}", page.body);
    }
    assert_eq!(redelivery_audits(&s.gq).await.len(), 1);

    s.drain().await;
    let redelivered = &s.deliveries().await[1];
    assert_eq!(redelivered.status, DeliveryStatus::Succeeded);
    assert!(redelivered.redelivery);
}

#[tokio::test]
async fn owner_and_maintainer_see_and_redeliver_nobody_else() {
    let s = setup(receiver(|_| 200)).await;
    s.push().await;
    s.clock.advance(Duration::from_secs(1));
    s.push().await;
    s.drain().await;
    let listed = s.deliveries().await;
    let ids = [listed[0].id.to_string(), listed[1].id.to_string()];
    let gq = &s.gq;
    gq.user_with_perm("maint", Permission::Maintainer).await;
    gq.user_with_perm("dev", Permission::Developer).await;
    gq.user_with_perm("rep", Permission::Reporter).await;
    let url = s.page_url();

    for (user, id) in ["alice", "maint"].into_iter().zip(&ids) {
        let session = gq.login(user).await;
        let page = gq.get(&url, Some(&session)).await;
        assert_eq!(page.status, StatusCode::OK, "{user}");
        assert_eq!(rows(&page.body).len(), 2, "{user}");
        let posted = s.redeliver(&session, id).await;
        assert_eq!(posted.status, StatusCode::OK, "{user}");
    }
    assert!(redelivery_audits(gq).await.iter().any(|e| e.actor == "alice"));

    for user in ["dev", "rep"] {
        let session = gq.login(user).await;
        assert_eq!(
            gq.get(&url, Some(&session)).await.status,
            StatusCode::FORBIDDEN,
            "{user}"
        );
        assert_eq!(
            s.redeliver(&session, &ids[0]).await.status,
            StatusCode::FORBIDDEN,
            "{user}"
        );
    }
    assert_eq!(gq.get(&url, None).await.status, StatusCode::SEE_OTHER);
    let fields = [
        ("conf_action", "redeliver_webhook"),
        ("reauth", PASSWORD),
        ("webhook_id", s.hook.as_str()),
        ("delivery_id", ids[0].as_str()),
    ];
    let anonymous = gitquarry_test_support::post_form(&gq.app, &format!("/{REPO}"), None, &fields).await;
    assert_eq!(anonymous.status, StatusCode::BAD_REQUEST);
    let alice = gq.login("alice").await;
    let forged = Session {
        cookie: alice.cookie.clone(),
        csrf: String::new(),
    };
    assert_eq!(s.redeliver(&forged, &ids[0]).await.status, StatusCode::BAD_REQUEST);
    assert!(
        redelivery_audits(gq)
            .await
            .iter()
            .all(|e| e.actor == "alice" || e.actor == "maint")
    );

    let unknown = format!("{}&deliveries=0123456789abcdef", settings_url("settings_webhooks"));
    assert_eq!(gq.get(&unknown, Some(&alice)).await.status, StatusCode::NOT_FOUND);
    let bad = format!("{}&deliveries=../x", settings_url("settings_webhooks"));
    assert_eq!(gq.get(&bad, Some(&alice)).await.status, StatusCode::NOT_FOUND);

    let owner = gitquarry_core::domain::repo::resolve_owner_ref(&gq.ctx, "alice")
        .await
        .unwrap();
    gitquarry_core::domain::repo::create(&gq.ctx, "alice/hidden", None, owner, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    gq.user("stranger", false).await;
    let hidden = format!("/alice/hidden?view=settings_webhooks&deliveries={}", s.hook);
    let stranger = gq.login("stranger").await;
    assert_eq!(gq.get(&hidden, Some(&stranger)).await.status, StatusCode::NOT_FOUND);
    assert_eq!(gq.get(&hidden, None).await.status, StatusCode::NOT_FOUND);
}

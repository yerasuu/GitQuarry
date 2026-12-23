//! A change to a peer that another one overtook is an error to whoever made
//! it, never a ban or a lowered access level reported as done and not stored.
//! And a sister deleted while its bans are being applied leaves none behind.

use gitquarry_federation::access;
use gitquarry_federation::domain::peer;
use gitquarry_federation::entities::{Peer, PeerAccessLevel};
use gitquarry_federation::sister::{self, BanAction, BanEventWire};
use gitquarry_federation::user_error::UserError;
use gitquarry_federation::validate::PeerTransport::AllowInsecure;
use gitquarry_test_support::{backend, cipher};
use s3db::{Backend, Cas, Cipher};
use std::path::Path;
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq)]
enum Before {
    Put,
    Delete,
}

type Action = std::pin::Pin<Box<dyn Future<Output = ()> + Send>>;

/// The bucket it wraps, where `action` happens right before the first `call`
/// on `key`: another request landing between a read and the write based on it.
struct Interrupted {
    inner: Arc<dyn Backend>,
    call: Before,
    key: &'static str,
    action: tokio::sync::Mutex<Option<Action>>,
}

impl Interrupted {
    fn new(
        inner: Arc<dyn Backend>,
        call: Before,
        key: &'static str,
        action: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        Self {
            inner,
            call,
            key,
            action: tokio::sync::Mutex::new(Some(Box::pin(action))),
        }
    }

    /// Whether the action has run.
    async fn happened(&self) -> bool {
        self.action.lock().await.is_none()
    }

    async fn reached(&self, call: Before, key: &str) {
        if call == self.call && key == self.key {
            let action = self.action.lock().await.take();
            if let Some(action) = action {
                action.await;
            }
        }
    }
}

impl std::fmt::Debug for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Interrupted").field("key", &self.key).finish()
    }
}

#[async_trait::async_trait]
impl Backend for Interrupted {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.inner.get(key).await
    }
    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        self.reached(Before::Put, key).await;
        self.inner.put_cas(key, body, expected_etag).await
    }
    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.reached(Before::Delete, key).await;
        self.inner.delete(key).await
    }
    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete_many(keys).await
    }
    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }
    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.inner.put_stream(key, source).await
    }
    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }
    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// `acme` linked in a bucket where its rate limit changes right before the
/// next write to it.
async fn contended(bucket: &Arc<dyn Backend>, cipher: &Arc<Cipher>, acme: Peer) -> Interrupted {
    let acme = Peer {
        name: "acme".to_string(),
        web_base_url: "https://acme.example".to_string(),
        git_base_url: "https://acme.example".to_string(),
        ..acme
    };
    let (_, etag) = Peer::get(bucket.as_ref(), cipher, "acme").await.unwrap();
    access::put_peer(bucket.as_ref(), cipher, &acme, etag.as_deref())
        .await
        .unwrap();
    let (other, cipher) = (Arc::clone(bucket), Arc::clone(cipher));
    Interrupted::new(Arc::clone(bucket), Before::Put, ".conf/peers/acme.json", async move {
        peer::set_rate_limit_override(other.as_ref(), &cipher, "acme", Some(7))
            .await
            .unwrap();
    })
}

#[tokio::test]
async fn an_overtaken_change_to_a_peer_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let (bucket, cipher) = (backend(dir.path()), cipher());
    let cipher = &cipher;

    let busy = contended(&bucket, cipher, Peer::default()).await;
    let banned = peer::ban(&busy, cipher, "acme", "spam", "admin", AllowInsecure).await;
    assert!(busy.happened().await);
    let shown = banned.unwrap_err().downcast::<UserError>().unwrap().to_string();
    assert!(shown.contains("try again"), "{shown}");

    let busy = contended(&bucket, cipher, Peer::default()).await;
    let lowered = peer::set_access_level(&busy, cipher, "acme", PeerAccessLevel::BrowseOnly).await;
    assert!(lowered.is_err(), "access level");

    let busy = contended(&bucket, cipher, Peer::default()).await;
    let limited = peer::set_rate_limit_override(&busy, cipher, "acme", Some(1)).await;
    assert!(limited.is_err(), "rate limit");

    let banned = Peer {
        banned: true,
        ..Default::default()
    };
    let busy = contended(&bucket, cipher, banned).await;
    let unbanned = peer::unban(&busy, cipher, "acme", AllowInsecure).await;
    assert!(unbanned.is_err(), "unban");

    let busy = contended(&bucket, cipher, Peer::default()).await;
    assert!(sister::request(&busy, cipher, "acme").await.is_err(), "sister request");

    let requested = Peer {
        sister_requested: true,
        ..Default::default()
    };
    let busy = contended(&bucket, cipher, requested).await;
    let confirmed = sister::confirm_after_handshake(&busy, cipher, "acme", "shared").await;
    assert!(confirmed.is_err(), "sister confirmation");
}

/// A confirmed sister `sis` whose ban list is just `victim`.
async fn spawn_sister(bucket: &dyn Backend, cipher: &Cipher) -> Peer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().fallback(|| async {
        (
            [("content-type", "application/json")],
            r#"[{"peer_name":"victim","git_base_url":"https://victim.example","ban_reason":"x","banned_by":"m","banned_at":null}]"#,
        )
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let peer = Peer {
        name: "sis".to_string(),
        web_base_url: url.clone(),
        git_base_url: url,
        ..Default::default()
    };
    access::put_peer(bucket, cipher, &peer, None).await.unwrap();
    sister::request(bucket, cipher, "sis").await.unwrap();
    sister::confirm_after_handshake(bucket, cipher, "sis", "shared")
        .await
        .unwrap();
    access::get_peer(bucket, cipher, "sis").await.unwrap().unwrap()
}

#[tokio::test]
async fn a_sister_deleted_while_its_list_is_applied_leaves_no_ban() {
    let dir = tempfile::tempdir().unwrap();
    let (bucket, cipher) = (backend(dir.path()), cipher());
    let sis = spawn_sister(bucket.as_ref(), &cipher).await;
    let (admins, admins_cipher) = (Arc::clone(&bucket), Arc::clone(&cipher));
    let busy = Interrupted::new(
        Arc::clone(&bucket),
        Before::Put,
        ".conf/peers/victim.json",
        async move { peer::delete(admins.as_ref(), &admins_cipher, "sis").await.unwrap() },
    );

    sister::reconcile_with_sister(&busy, &cipher, &sis, "shared", AllowInsecure)
        .await
        .unwrap();

    assert!(busy.happened().await);
    let left = access::list_all_peers(bucket.as_ref(), &cipher).await.unwrap();
    assert!(left.is_empty(), "{left:?}");
}

/// The other order: its bans have been lifted, the sister itself is about to
/// go, and a push or a round that was under way stores one more.
#[tokio::test]
async fn a_ban_arriving_as_its_sister_is_deleted_does_not_stay() {
    let dir = tempfile::tempdir().unwrap();
    let (bucket, cipher) = (backend(dir.path()), cipher());
    let sis = spawn_sister(bucket.as_ref(), &cipher).await;
    let (sisters, sisters_cipher) = (Arc::clone(&bucket), Arc::clone(&cipher));
    let busy = Interrupted::new(
        Arc::clone(&bucket),
        Before::Delete,
        ".conf/peers/sis.json",
        async move {
            let event = BanEventWire {
                peer_name: "victim".to_string(),
                git_base_url: "https://victim.example".to_string(),
                web_base_url: None,
                action: BanAction::Ban,
                reason: Some("x".to_string()),
                banned_by: "m".to_string(),
                banned_at: None,
            };
            let _ = sister::receive_ban_event(sisters.as_ref(), &sisters_cipher, &sis, &event).await;
        },
    );

    peer::delete(&busy, &cipher, "sis").await.unwrap();

    assert!(busy.happened().await);
    let left = access::list_all_peers(bucket.as_ref(), &cipher).await.unwrap();
    assert!(left.is_empty(), "{left:?}");
}

//! Webhook delivery over HTTPS with the destination pinned by the guard: the
//! TCP connection goes to the address `DestinationPolicy::check` approved
//! (127.0.0.1, reached through a test resolver for `hook.example.test`),
//! while SNI and certificate verification still use the URL's host name.
//!
//! The production client trusts the platform roots, which rustls-native-certs
//! reads from `SSL_CERT_FILE` alone when it is set. Setting it in this process
//! would need `unsafe` (`std::env::set_var`, edition 2024) and would leak into
//! other tests, so each test issues its certificates here and re-runs this
//! binary's ignored [`deliver_in_child`] with the variable set on the child.
//! The child writes what it saw to a file the parent then checks. Nothing
//! leaves 127.0.0.1.

use gitquarry_core::app::AppContext;
use gitquarry_core::domain::repo;
use gitquarry_core::domain::webhook::{self, NewWebhook, SecretChoice};
use gitquarry_core::events::{RefUpdate, RepoEvent};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::webhooks::delivery::{self, DeliveryFailure, DeliveryStatus, Engine, SystemClock};
use gitquarry_core::webhooks::{DestinationPolicy, Resolver, WebhookEvent};
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair, KeyUsagePurpose};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::net::IpAddr;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const HOST: &str = "hook.example.test";
const SECRET: &str = "https-secret-marker-374-abcdef012";
/// Set on the child only; its value is the directory holding the leaf and
/// where the outcome goes.
const CHILD_DIR: &str = "GITQUARRY_TEST_WEBHOOK_HTTPS_DIR";

type Ca = CertifiedIssuer<'static, KeyPair>;

fn ca(name: &str) -> Ca {
    let mut params = CertificateParams::new(Vec::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, format!("{name} test CA"));
    CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap()
}

/// What the child reports.
struct Outcome {
    status: DeliveryStatus,
    last_error: Option<DeliveryFailure>,
    /// SNI of every ClientHello the receiver got.
    server_names: Vec<Option<String>>,
    /// Head of every HTTP request that made it through the handshake.
    requests: Vec<String>,
    logs: String,
}

/// Writes `trusted` as the only root of the child's trust store and serves
/// `leaf` (a certificate signed by `signer`) on 127.0.0.1, then runs one
/// delivery to `https://hook.example.test:<port>/hook` in the child.
fn deliver(trusted: &Ca, signer: &Ca, leaf: CertificateParams) -> Outcome {
    let dir = tempfile::tempdir().unwrap();
    let roots = dir.path().join("roots.pem");
    std::fs::write(&roots, trusted.pem()).unwrap();
    let key = KeyPair::generate().unwrap();
    let cert = leaf.signed_by(&key, signer).unwrap();
    std::fs::write(dir.path().join("leaf.der"), cert.der()).unwrap();
    std::fs::write(dir.path().join("leaf.key.der"), key.serialize_der()).unwrap();

    let run = Command::new(std::env::current_exe().unwrap())
        .args(["deliver_in_child", "--exact", "--ignored", "--test-threads=1"])
        .env(CHILD_DIR, dir.path())
        .env("SSL_CERT_FILE", &roots)
        .env_remove("SSL_CERT_DIR")
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "child failed: {}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    let raw = std::fs::read(dir.path().join("outcome.json")).expect("the child ran and wrote its outcome");
    let json: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    let strings = |field: &str| -> Vec<String> {
        json[field]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    };
    Outcome {
        status: serde_json::from_value(json["status"].clone()).unwrap(),
        last_error: serde_json::from_value(json["last_error"].clone()).unwrap(),
        server_names: json["server_names"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().map(str::to_string))
            .collect(),
        requests: strings("requests"),
        logs: json["logs"].as_str().unwrap().to_string(),
    }
}

fn leaf_for(name: &str) -> CertificateParams {
    CertificateParams::new(vec![name.to_string()]).unwrap()
}

/// A failed attempt went out to the pinned address with the URL's host as
/// SNI and was refused by the client during the handshake. No log line holds
/// the secret or the certificate error, and the engine's own lines don't
/// name the destination (hyper-util's trace and debug lines do, which is
/// theirs and below the default level).
fn assert_refused_in_handshake(outcome: &Outcome) {
    assert_eq!(outcome.status, DeliveryStatus::Pending, "a failure is retried later");
    assert_eq!(outcome.last_error, Some(DeliveryFailure::Connect));
    assert_eq!(outcome.server_names, [Some(HOST.to_string())]);
    assert!(
        outcome.requests.is_empty(),
        "no request crossed: {:?}",
        outcome.requests
    );
    assert!(!outcome.logs.contains(SECRET), "a log line holds the secret");
    assert!(
        !outcome.logs.to_ascii_lowercase().contains("certificate"),
        "a log line carries the certificate error: {}",
        outcome.logs
    );
    for line in outcome.logs.lines().filter(|line| line.contains("gitquarry::webhooks")) {
        assert!(!line.contains(HOST), "the engine logged the destination: {line}");
    }
}

#[test]
fn https_delivery_to_a_pinned_address_verifies_the_url_host() {
    let ca = ca("trusted");
    let outcome = deliver(&ca, &ca, leaf_for(HOST));

    assert_eq!(outcome.status, DeliveryStatus::Succeeded, "logs: {}", outcome.logs);
    assert_eq!(outcome.last_error, None);
    assert_eq!(
        outcome.server_names,
        [Some(HOST.to_string())],
        "SNI is the URL's host, not the pinned IP"
    );
    let [head] = outcome.requests.as_slice() else {
        panic!("expected one request, got {:?}", outcome.requests);
    };
    assert!(head.starts_with("POST /hook HTTP/1.1\r\n"), "{head}");
    let lower = head.to_ascii_lowercase();
    assert!(lower.contains(&format!("\r\nhost: {HOST}:")), "{head}");
    assert!(lower.contains("\r\nx-gitquarry-signature: sha256="), "{head}");
}

#[test]
fn a_certificate_for_another_host_fails_the_delivery() {
    let ca = ca("trusted");
    assert_refused_in_handshake(&deliver(&ca, &ca, leaf_for("other.example.test")));
}

#[test]
fn a_certificate_for_the_pinned_ip_does_not_stand_in_for_the_host() {
    let ca = ca("trusted");
    let mut leaf = CertificateParams::new(Vec::new()).unwrap();
    leaf.subject_alt_names = vec![rcgen::SanType::IpAddress("127.0.0.1".parse().unwrap())];
    assert_refused_in_handshake(&deliver(&ca, &ca, leaf));
}

#[test]
fn an_expired_certificate_fails_the_delivery() {
    let ca = ca("trusted");
    let mut leaf = leaf_for(HOST);
    leaf.not_before = rcgen::date_time_ymd(2020, 1, 1);
    leaf.not_after = rcgen::date_time_ymd(2021, 1, 1);
    assert_refused_in_handshake(&deliver(&ca, &ca, leaf));
}

#[test]
fn a_certificate_from_an_untrusted_ca_fails_the_delivery() {
    let trusted = ca("trusted");
    let unknown = ca("unknown");
    assert_refused_in_handshake(&deliver(&trusted, &unknown, leaf_for(HOST)));
}

/// Only `hook.example.test`, only to 127.0.0.1: anything else asking proves
/// the client resolved on its own.
struct Pinned;

#[async_trait::async_trait]
impl Resolver for Pinned {
    async fn lookup(&self, host: &str) -> std::io::Result<Vec<IpAddr>> {
        if host == HOST {
            Ok(vec![IpAddr::from([127, 0, 0, 1])])
        } else {
            Err(std::io::Error::other(format!("unexpected lookup of {host}")))
        }
    }
}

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

/// A TLS receiver on 127.0.0.1 that records the SNI of every ClientHello and
/// the head of every request it gets, answering 200.
async fn receiver(dir: &Path, server_names: Arc<Mutex<Vec<Option<String>>>>, requests: Arc<Mutex<Vec<String>>>) -> u16 {
    let cert = CertificateDer::from(std::fs::read(dir.join("leaf.der")).unwrap());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        std::fs::read(dir.join("leaf.key.der")).unwrap(),
    ));
    let config = Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let (config, server_names, requests) =
                (Arc::clone(&config), Arc::clone(&server_names), Arc::clone(&requests));
            tokio::spawn(async move {
                let acceptor = rustls::server::Acceptor::default();
                let Ok(start) = tokio_rustls::LazyConfigAcceptor::new(acceptor, tcp).await else {
                    return;
                };
                server_names
                    .lock()
                    .unwrap()
                    .push(start.client_hello().server_name().map(str::to_string));
                let Ok(mut tls) = start.into_stream(config).await else {
                    return;
                };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let head_end = loop {
                    let n = tls.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break at + 4;
                    }
                };
                requests
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..head_end]).into_owned());
                let _ = tls
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                let _ = tls.shutdown().await;
            });
        }
    });
    port
}

/// The child half of every test above; a no-op unless a parent started it.
#[tokio::test]
#[ignore = "run by the https tests in a child process with SSL_CERT_FILE set"]
async fn deliver_in_child() {
    let Some(dir) = std::env::var_os(CHILD_DIR) else {
        return;
    };
    let dir = Path::new(&dir);
    let logs = Capture(Arc::new(Mutex::new(Vec::new())));
    let writer = logs.clone();
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish(),
    )
    .unwrap();

    let server_names = Arc::new(Mutex::new(Vec::new()));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let port = receiver(dir, Arc::clone(&server_names), Arc::clone(&requests)).await;

    let bucket = tempfile::tempdir().unwrap();
    let ctx = Arc::new(AppContext {
        webhooks: toml::from_str::<DestinationPolicy>("allow_cidrs = [\"127.0.0.1/32\"]").unwrap(),
        ..gitquarry_test_support::ctx(bucket.path())
    });
    let resolver = Arc::new(Pinned);
    let repo = repo::create(&ctx, "alice/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let url = format!("https://{HOST}:{port}/hook");
    let hook = webhook::create(
        &ctx,
        &repo.uid,
        NewWebhook {
            url: &url,
            events: [WebhookEvent::Push].into_iter().collect(),
            secret: SecretChoice::Own(SECRET),
            created_by: "alice",
        },
        resolver.as_ref(),
    )
    .await
    .unwrap()
    .webhook
    .id;
    let engine = Engine::new(Arc::clone(&ctx), resolver, Arc::new(SystemClock));
    let push = RepoEvent::Push {
        repo_uid: repo.uid.clone(),
        refs: vec![RefUpdate {
            refname: "refs/heads/main".to_string(),
            old: None,
            new: Some("1111111111111111111111111111111111111111".to_string()),
        }],
        pusher: Some("alice".to_string()),
    };
    assert_eq!(engine.enqueue(&push).await.unwrap(), 1);
    assert_eq!(engine.poll().await.unwrap(), 1);

    let summary = delivery::list_deliveries(&ctx, &repo.uid, &hook, 1)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(summary.attempts, 1);
    let outcome = serde_json::json!({
        "status": summary.status,
        "last_error": summary.last_error,
        "server_names": *server_names.lock().unwrap(),
        "requests": *requests.lock().unwrap(),
        "logs": String::from_utf8(logs.0.lock().unwrap().clone()).unwrap(),
    });
    std::fs::write(dir.join("outcome.json"), outcome.to_string()).unwrap();
}

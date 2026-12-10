//! Which key-exchange group the outbound HTTP clients negotiate once
//! `gitquarry_wire::tls::install_crypto_provider` has run, as every binary's
//! `main` does. The OIDC client is the one that matters: `openidconnect`
//! builds it on reqwest 0.12, which falls back to `ring` (classical only)
//! when no process default is installed.
//!
//! The local server accepts both X25519 and X25519MLKEM768 and, like a
//! default rustls server, takes the client's order, so the group it records
//! is the one the client prefers. It holds no usable key: the handshake stops
//! right after the group is chosen, which is all the test needs, and the
//! client's own certificate checks never get a say.

use gitquarry_auth_crypto::oidc::{OidcSettings, discover};
use rustls::crypto::aws_lc_rs::{self, kx_group};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::{CertifiedKey, Signer, SigningKey};
use rustls::{NamedGroup, ServerConfig, ServerConnection, SignatureAlgorithm, SignatureScheme};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;

#[derive(Debug)]
struct NoSignature;

impl SigningKey for NoSignature {
    fn choose_scheme(&self, _offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        None
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        SignatureAlgorithm::ECDSA
    }
}

#[derive(Debug)]
struct NoCertificate(Arc<CertifiedKey>);

impl ResolvesServerCert for NoCertificate {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(Arc::clone(&self.0))
    }
}

/// Accepts one TLS connection and resolves to the group it negotiated, or
/// `None` if the client offered none the server accepts.
fn record_negotiated_group() -> (String, JoinHandle<Option<NamedGroup>>) {
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = vec![kx_group::X25519, kx_group::X25519MLKEM768];
    let resolver = NoCertificate(Arc::new(CertifiedKey::new(Vec::new(), Arc::new(NoSignature))));
    let config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(resolver));

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}/", listener.local_addr().unwrap());
    let server = tokio::task::spawn_blocking(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut conn = ServerConnection::new(Arc::new(config)).unwrap();
        while conn.negotiated_key_exchange_group().is_none() {
            // EOF, a read timeout and a fatal alert all end it without a group.
            let progressed =
                conn.read_tls(&mut stream).is_ok_and(|read| read > 0) && conn.process_new_packets().is_ok();
            if !progressed {
                break;
            }
        }
        conn.negotiated_key_exchange_group().map(|group| group.name())
    });
    (url, server)
}

#[tokio::test]
async fn oidc_discovery_negotiates_x25519mlkem768() {
    gitquarry_wire::tls::install_crypto_provider();
    let (issuer, server) = record_negotiated_group();

    let settings = OidcSettings {
        issuer_url: Some(issuer),
        client_id: Some("gitquarry".into()),
        client_secret: Some("secret".into()),
        redirect_base_url: Some("https://gitquarry.example".into()),
    };
    assert!(
        discover(&settings).await.is_err(),
        "the test server never completes a handshake"
    );

    assert_eq!(server.await.unwrap(), Some(NamedGroup::X25519MLKEM768));
}

#[tokio::test]
async fn reqwest_client_negotiates_x25519mlkem768() {
    gitquarry_wire::tls::install_crypto_provider();
    let (url, server) = record_negotiated_group();

    let client = gitquarry_wire::ipc::loopback_client().unwrap();
    assert!(
        client.get(&url).send().await.is_err(),
        "the test server never completes a handshake"
    );

    assert_eq!(server.await.unwrap(), Some(NamedGroup::X25519MLKEM768));
}

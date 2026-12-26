//! `ssh-mldsa44-ed25519` as host and user key of `git::ssh::run_server`, with
//! russh as the client so that it runs whatever OpenSSH is installed. The one
//! with the real client is in `gitquarry-server` (`headless/ssh_mldsa.rs`).

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user;
use gitquarry_core::storage::list_all_keys;
use gitquarry_i18n::Locale;
use russh::client::{self, Handler};
use russh::keys::{Algorithm, PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use std::borrow::Cow;
use std::path::Path;
use std::sync::{Arc, OnceLock};

const USER: &str = "rita";
const HYBRID_OBJECT: &str = ".conf/ssh_host_key_mldsa44_ed25519.json";

/// Accepts any host and keeps the key it proved to have.
struct Probe(Arc<OnceLock<String>>);

impl Handler for Probe {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            return Ok(false);
        };
        let _ = self.0.set(key.to_openssh().unwrap());
        Ok(true)
    }
}

/// Connects as a client that takes the host key types of `accepted`, in that
/// order, and returns the session with the host key it was shown.
async fn connect(port: u16, accepted: &[Algorithm]) -> Result<(client::Handle<Probe>, String), russh::Error> {
    let mut config = client::Config::default();
    config.preferred.key = Cow::Owned(accepted.to_vec());
    let shown = Arc::new(OnceLock::new());
    let session = client::connect(Arc::new(config), ("127.0.0.1", port), Probe(Arc::clone(&shown))).await?;
    let host_key = shown.get().unwrap().clone();
    Ok((session, host_key))
}

fn context(root: &Path, hybrid: bool) -> Arc<AppContext> {
    Arc::new(AppContext {
        ssh_hybrid_host_key: hybrid,
        ..gitquarry_test_support::ctx(root)
    })
}

fn new_key(algorithm: Algorithm) -> PrivateKey {
    PrivateKey::random(&mut rand::rng(), algorithm).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_hybrid_host_key_is_for_clients_that_ask_for_it_and_outlives_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path(), true);
    let port = gitquarry_test_support::ssh_server(Arc::clone(&ctx)).await;

    let (_, hybrid) = connect(port, &[Algorithm::MlDsa44Ed25519]).await.unwrap();
    assert!(hybrid.starts_with("ssh-mldsa44-ed25519 "), "{hybrid}");
    let (_, classic) = connect(port, &[Algorithm::Ed25519]).await.unwrap();
    assert!(classic.starts_with("ssh-ed25519 "), "{classic}");
    // OpenSSH's default order: a client that knows both keeps the one it had.
    let (_, both) = connect(port, &[Algorithm::Ed25519, Algorithm::MlDsa44Ed25519])
        .await
        .unwrap();
    assert_eq!(both, classic);

    let again = gitquarry_test_support::ssh_server(ctx).await;
    assert_eq!(connect(again, &[Algorithm::MlDsa44Ed25519]).await.unwrap().1, hybrid);
    assert_eq!(connect(again, &[Algorithm::Ed25519]).await.unwrap().1, classic);
}

#[tokio::test(flavor = "multi_thread")]
async fn turned_off_there_is_only_the_ed25519_key_and_nothing_is_stored() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path(), false);
    let port = gitquarry_test_support::ssh_server(Arc::clone(&ctx)).await;

    connect(port, &[Algorithm::Ed25519]).await.unwrap();
    let refused = connect(port, &[Algorithm::MlDsa44Ed25519]).await;
    assert!(matches!(refused, Err(russh::Error::NoCommonAlgo { .. })));
    let stored = list_all_keys(ctx.backend().as_ref(), ".conf/ssh_host_key")
        .await
        .unwrap();
    assert_eq!(stored, [".conf/ssh_host_key.json"]);
}

/// The Ed25519 key of a bucket from before the hybrid one is what every
/// client has in its `known_hosts`.
#[tokio::test(flavor = "multi_thread")]
async fn adding_the_hybrid_key_to_a_bucket_leaves_its_ed25519_key_alone() {
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = gitquarry_test_support::ctx(dir.path());
    ctx.ssh_hybrid_host_key = false;
    let backend = Arc::clone(&ctx.backend);
    let before = gitquarry_test_support::ssh_server(Arc::new(ctx)).await;
    let (_, known) = connect(before, &[Algorithm::Ed25519]).await.unwrap();

    let after = AppContext {
        backend: Arc::clone(&backend),
        ..gitquarry_test_support::ctx(&dir.path().join("after"))
    };
    let after = gitquarry_test_support::ssh_server(Arc::new(after)).await;
    assert_eq!(connect(after, &[Algorithm::Ed25519]).await.unwrap().1, known);
    connect(after, &[Algorithm::MlDsa44Ed25519]).await.unwrap();
    let stored = list_all_keys(backend.as_ref(), HYBRID_OBJECT).await.unwrap();
    assert_eq!(stored, [HYBRID_OBJECT]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hybrid_user_key_authenticates_once_registered_and_until_removed() {
    let dir = tempfile::tempdir().unwrap();
    // The host key's switch has no say in the keys of users.
    let ctx = context(dir.path(), false);
    gitquarry_test_support::account(&ctx, USER, None).await;
    let port = gitquarry_test_support::ssh_server(Arc::clone(&ctx)).await;
    let key = Arc::new(new_key(Algorithm::MlDsa44Ed25519));
    let line = key.public_key().to_openssh().unwrap();
    let authenticates = async || {
        let (mut session, _) = connect(port, &[Algorithm::Ed25519]).await.unwrap();
        let signer = PrivateKeyWithHashAlg::new(Arc::clone(&key), None);
        session.authenticate_publickey(USER, signer).await.unwrap().success()
    };

    assert!(!authenticates().await, "nobody has the key yet");
    let _ = user::add_pubkey(&ctx, USER, &line, Locale::En).await.unwrap();
    assert!(authenticates().await);
    let fingerprint = access::key_fingerprint(&line).unwrap();
    let _ = user::remove_pubkey(&ctx, USER, &fingerprint, Locale::En).await.unwrap();
    assert!(!authenticates().await, "the key was removed");
}

/// russh and ssh-key bring this type along with the one above. No OpenSSH has
/// it, and nobody decided to take it.
#[test]
fn the_other_composite_type_is_not_registered() {
    let line = new_key(Algorithm::MlDsa87P384).public_key().to_openssh().unwrap();
    assert!(line.starts_with("ssh-mldsa87-p384 "), "{line}");
    assert!(access::key_fingerprint(&line).is_err());
}

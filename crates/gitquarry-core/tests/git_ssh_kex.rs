//! Pins the post-quantum hybrid key exchange of `git::ssh::run_server`.
//!
//! Nothing in `Config` names a KEX: `mlkem768x25519-sha256`
//! ([RFC 10042](https://datatracker.ietf.org/doc/draft-ietf-sshm-mlkem-hybrid-kex/))
//! is offered only because russh's `Preferred::DEFAULT` lists it and
//! `run_server` takes `..Default::default()` (see
//! [russh::kex](https://docs.rs/russh/0.65.4/russh/kex/index.html)). A russh
//! upgrade or an explicit `Preferred` would drop it silently, so a client that
//! offers nothing else must still complete the handshake and authenticate.
//! Skipped (not failed) without `ssh-keygen` on `PATH`.

use gitquarry_core::auth::domain::user::{self, NewUser};
use gitquarry_i18n::Locale;
use russh::client::{self, Handler};
use russh::keys::{PrivateKeyWithHashAlg, load_secret_key};
use russh::{Preferred, kex};
use std::borrow::Cow;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

const USER: &str = "rita";

struct Probe {
    negotiated: Arc<OnceLock<String>>,
}

impl Handler for Probe {
    type Error = russh::Error;

    async fn check_server_key(&mut self, _: &russh::keys::PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        Ok(true)
    }

    async fn kex_done(
        &mut self,
        _: Option<&[u8]>,
        names: &russh::Names,
        _: &mut client::Session,
    ) -> Result<(), Self::Error> {
        let _ = self.negotiated.set(names.kex.as_ref().to_owned());
        Ok(())
    }
}

struct Fixture {
    port: u16,
    key: russh::keys::PrivateKey,
    _bucket: tempfile::TempDir,
}

async fn start() -> Option<Fixture> {
    let keys = tempfile::tempdir().unwrap();
    let key_path = keys.path().join(USER);
    let generated = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", USER, "-f"])
        .arg(&key_path)
        .status()
        .ok()?;
    assert!(generated.success());
    let pubkey = std::fs::read_to_string(key_path.with_extension("pub")).unwrap();

    let bucket = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(bucket.path()));
    user::create(
        &ctx,
        NewUser {
            username: USER,
            email: None,
            pubkey: None,
            password_plain: None,
            is_admin: false,
            repos_field: "",
            locale: Locale::En,
        },
    )
    .await
    .unwrap()
    .unwrap();
    user::add_pubkey(&ctx, USER, pubkey.trim(), Locale::En).await.unwrap();

    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    tokio::spawn(async move {
        gitquarry_core::git::ssh::run_server(&format!("127.0.0.1:{port}"), ctx)
            .await
            .unwrap();
    });
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    Some(Fixture {
        port,
        key: load_secret_key(&key_path, None).unwrap(),
        _bucket: bucket,
    })
}

fn client_config(only: kex::Name) -> Arc<client::Config> {
    Arc::new(client::Config {
        preferred: Preferred {
            kex: Cow::Owned(vec![only]),
            ..Preferred::default()
        },
        ..Default::default()
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn client_offering_only_mlkem768x25519_negotiates_it_and_authenticates() {
    let Some(fx) = start().await else { return };
    let negotiated = Arc::new(OnceLock::new());
    let handler = Probe {
        negotiated: Arc::clone(&negotiated),
    };

    let mut session = client::connect(
        client_config(kex::MLKEM768X25519_SHA256),
        ("127.0.0.1", fx.port),
        handler,
    )
    .await
    .unwrap();
    let auth = session
        .authenticate_publickey(USER, PrivateKeyWithHashAlg::new(Arc::new(fx.key), None))
        .await
        .unwrap();

    assert!(auth.success());
    assert_eq!(negotiated.get().map(String::as_str), Some("mlkem768x25519-sha256"));
}

/// Guards the test above against passing vacuously: a KEX the server doesn't
/// offer must abort the handshake.
#[tokio::test(flavor = "multi_thread")]
async fn client_offering_only_a_kex_the_server_lacks_is_refused() {
    let Some(fx) = start().await else { return };
    let negotiated = Arc::new(OnceLock::new());
    let handler = Probe {
        negotiated: Arc::clone(&negotiated),
    };

    let connected = tokio::time::timeout(
        Duration::from_secs(10),
        client::connect(client_config(kex::DH_G1_SHA1), ("127.0.0.1", fx.port), handler),
    )
    .await
    .unwrap();

    assert!(connected.is_err());
    assert!(negotiated.get().is_none());
}

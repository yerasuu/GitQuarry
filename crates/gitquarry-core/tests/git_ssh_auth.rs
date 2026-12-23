//! Pins what `git::ssh::run_server` grants at the publickey step: a session
//! is authenticated only by a signature russh has verified, made by a key
//! stored on a user. russh answers the unsigned probe (`PK_OK`) for any key,
//! so offering a registered key without its private half must lead nowhere.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user::{self, NewUser};
use gitquarry_core::auth::entities::Permission;
use gitquarry_i18n::Locale;
use russh::client::{self, Handler};
use russh::keys::agent::AgentIdentity;
use russh::keys::signature::Signer as _;
use russh::keys::ssh_encoding::Encode;
use russh::keys::ssh_key::Signature;
use russh::keys::{Algorithm, HashAlg, PrivateKey, PrivateKeyWithHashAlg};
use std::sync::Arc;
use std::time::Duration;

const USER: &str = "rita";
const REPO: &str = "team/proj";

struct AnyHost;

impl Handler for AnyHost {
    type Error = russh::Error;

    async fn check_server_key(&mut self, _: &russh::keys::PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        Ok(true)
    }
}

/// Answers the server's sign request with a signature from a key other than
/// the one offered, as a client holding only someone's public key would.
/// `asked` records that the server got past the probe and asked for a
/// signature, so a refusal can't come from the probe alone.
struct Impostor {
    key: PrivateKey,
    asked: bool,
}

impl russh::Signer for Impostor {
    type Error = russh::AgentAuthError;

    async fn auth_sign(
        &mut self,
        _: &AgentIdentity,
        _: Option<HashAlg>,
        mut to_sign: Vec<u8>,
    ) -> Result<Vec<u8>, Self::Error> {
        self.asked = true;
        let signature: Signature = self.key.try_sign(&to_sign).unwrap();
        signature.encode_prefixed(&mut to_sign).unwrap();
        Ok(to_sign)
    }
}

fn new_key() -> PrivateKey {
    PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap()
}

struct Fixture {
    ctx: Arc<AppContext>,
    port: u16,
    registered: PrivateKey,
    _bucket: tempfile::TempDir,
}

async fn start() -> Fixture {
    let registered = new_key();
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
    let pubkey = registered.public_key().to_openssh().unwrap();
    user::add_pubkey(&ctx, USER, &pubkey, Locale::En).await.unwrap();

    let server_ctx = Arc::clone(&ctx);
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    tokio::spawn(async move {
        gitquarry_core::git::ssh::run_server(&format!("127.0.0.1:{port}"), server_ctx)
            .await
            .unwrap();
    });
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    Fixture {
        ctx,
        port,
        registered,
        _bucket: bucket,
    }
}

async fn connect(port: u16) -> client::Handle<AnyHost> {
    client::connect(Arc::new(client::Config::default()), ("127.0.0.1", port), AnyHost)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_registered_key_signing_for_itself_authenticates() {
    let fx = start().await;
    let mut session = connect(fx.port).await;

    let auth = session
        .authenticate_publickey(USER, PrivateKeyWithHashAlg::new(Arc::new(fx.registered), None))
        .await
        .unwrap();

    assert!(auth.success());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_no_user_holds_is_refused() {
    let fx = start().await;
    let mut session = connect(fx.port).await;

    let auth = session
        .authenticate_publickey(USER, PrivateKeyWithHashAlg::new(Arc::new(new_key()), None))
        .await
        .unwrap();

    assert!(!auth.success());
}

#[tokio::test(flavor = "multi_thread")]
async fn offering_a_registered_key_signed_by_another_is_refused() {
    let fx = start().await;
    let mut session = connect(fx.port).await;

    let mut impostor = Impostor {
        key: new_key(),
        asked: false,
    };

    let auth = session
        .authenticate_publickey_with(USER, fx.registered.public_key().clone(), None, &mut impostor)
        .await
        .unwrap();

    assert!(impostor.asked);
    assert!(!auth.success());
}

/// Runs a fetch that wants nothing on a new channel of `session` and says
/// whether the server let it start. Waits for it to end: while it runs it
/// holds the mirror's lock, which the next one needs.
async fn fetch_starts(session: &client::Handle<AnyHost>) -> bool {
    let mut channel = session.channel_open_session().await.unwrap();
    channel.exec(true, format!("git-upload-pack '/{REPO}'")).await.unwrap();
    let mut started = false;
    while let Some(message) = tokio::time::timeout(Duration::from_secs(30), channel.wait())
        .await
        .unwrap()
    {
        match message {
            russh::ChannelMsg::Success => {
                started = true;
                channel.data(&b"0000"[..]).await.unwrap();
                channel.eof().await.unwrap();
            }
            russh::ChannelMsg::Failure => return false,
            _ => {}
        }
    }
    started
}

/// OpenSSH's `ControlPersist` keeps one connection open for hours and runs
/// every git command over it.
#[tokio::test(flavor = "multi_thread")]
async fn a_revoked_grant_or_key_stops_the_next_command_on_an_open_connection() {
    let fx = start().await;
    gitquarry_test_support::repo(&fx.ctx, REPO).await;
    let grant = |permission| user::set_repo_perm(&fx.ctx, USER, REPO, permission, Locale::En);
    grant(Some(Permission::Reporter)).await.unwrap();
    let pubkey = fx.registered.public_key().to_openssh().unwrap();
    let mut session = connect(fx.port).await;
    let auth = session
        .authenticate_publickey(USER, PrivateKeyWithHashAlg::new(Arc::new(fx.registered.clone()), None))
        .await
        .unwrap();
    assert!(auth.success());
    assert!(fetch_starts(&session).await);

    grant(None).await.unwrap();
    assert!(!fetch_starts(&session).await, "the grant is gone");
    grant(Some(Permission::Reporter)).await.unwrap();
    assert!(fetch_starts(&session).await, "the grant is back");

    let fingerprint = access::key_fingerprint(&pubkey).unwrap();
    user::remove_pubkey(&fx.ctx, USER, &fingerprint, Locale::En)
        .await
        .unwrap();
    assert!(!fetch_starts(&session).await, "the key is gone");
}

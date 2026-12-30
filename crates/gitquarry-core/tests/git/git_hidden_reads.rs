//! What git over HTTP and ssh is told about a repo it can't have, and what the server reads
//! to do so, against the same for a name of no repo.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Lifetime, Selection};
use gitquarry_core::auth::domain::user as accounts;
use gitquarry_core::auth::entities::{Group, Permission};
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_i18n::Locale;
use gitquarry_test_support::counted::{Counted, damage};
use gitquarry_test_support::namespaces::{group_of, lose_group, move_repo, owned_repo, set_role};
use gitquarry_test_support::{PASSWORD, account, send, ssh_server, user};
use russh::ChannelMsg;
use russh::client::{self, Handler};
use russh::keys::{Algorithm, PrivateKey, PrivateKeyWithHashAlg};
use s3db::Entity;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

/// Names under `other` that stand for a repo in some way, all private.
const HIDDEN: [&str; 7] = ["hidden", "deleted", "damaged", "moved", "left", "ruined", "orphaned"];
const NEVER: &str = "never";

struct World {
    dir: tempfile::TempDir,
    ctx: AppContext,
    /// A git token of eve's over a group of hers.
    placed: String,
    /// One that names `other/left`, which she can't read any more.
    named: String,
}

async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = account(&ctx, "alice", None).await.uid;
    user(&ctx, "eve", false).await;
    let eve = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "eve")
        .await
        .unwrap()
        .0
        .unwrap()
        .uid;
    let other = group_of(&ctx, &alice, "other", None).await;
    let deep = group_of(&ctx, &alice, "deep", Some(&other)).await;
    let own = group_of(&ctx, &eve, "own", None).await;
    owned_repo(&ctx, "other/hidden").await;
    let left = owned_repo(&ctx, "other/left").await;
    let deleted = owned_repo(&ctx, "other/deleted").await;
    repo::delete(&ctx, &deleted, "other/deleted").await.unwrap();
    let damaged = owned_repo(&ctx, "other/damaged").await;
    damage(&ctx, &RepoConfig::COLLECTION.key(damaged.uid.as_str()).unwrap()).await;
    let moved = owned_repo(&ctx, "other/moved").await;
    move_repo(&ctx, &moved, "other/moved", "other/deep/now").await;
    let ruined = owned_repo(&ctx, "other/ruined").await;
    group_of(&ctx, &alice, "damaged", Some(&deep)).await;
    move_repo(&ctx, &ruined, "other/ruined", "other/deep/damaged/now").await;
    damage_group(&ctx, "other/deep/damaged").await;
    let orphaned = owned_repo(&ctx, "other/orphaned").await;
    let gone = group_of(&ctx, &alice, "gone", None).await;
    let inner = group_of(&ctx, &alice, "inner", Some(&gone)).await;
    group_of(&ctx, &alice, "most", Some(&inner)).await;
    move_repo(&ctx, &orphaned, "other/orphaned", "gone/inner/most/now").await;
    for group in ["gone/inner/most", "gone/inner", "gone"] {
        lose_group(&ctx, group).await;
    }

    let token = async |repos, namespaces| {
        let selection = Selection { repos, namespaces };
        let made = pat::create_over(&ctx, &eve, "laptop", selection, None, Lifetime::Default).await;
        made.unwrap().unwrap().1
    };
    let placed = token(BTreeMap::new(), BTreeMap::from([(own.uid.clone(), Permission::Owner)])).await;
    set_role(&ctx, &other, "eve", Some("developer")).await;
    let named = token(BTreeMap::from([(left.uid.clone(), Permission::Owner)]), BTreeMap::new()).await;
    set_role(&ctx, &other, "eve", None).await;
    World {
        dir,
        ctx,
        placed,
        named,
    }
}

async fn damage_group(ctx: &AppContext, name: &str) {
    damage(ctx, &Group::COLLECTION.key(name).unwrap()).await;
}

type Answer = (StatusCode, Option<String>, String, (usize, usize));

/// What the git middleware answers twice, of a server that has read nothing yet.
async fn ask(world: &World, name: &str, endpoint: &str, secret: Option<&str>) -> [Answer; 2] {
    let dir = tempfile::tempdir_in(world.dir.path()).unwrap();
    let counted = Counted::over(&world.ctx, dir.path()).await;
    let app = axum::Router::new()
        .fallback(|| async { StatusCode::IM_A_TEAPOT })
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(&counted.ctx),
            gitquarry_core::git::http::middleware,
        ));
    let once = async || {
        counted.reset();
        let mut request = match endpoint.ends_with("-pack") && !endpoint.contains('?') {
            true => Request::post(format!("/other/{name}/{endpoint}")),
            false => Request::get(format!("/other/{name}/{endpoint}")),
        };
        if let Some(secret) = secret {
            let basic = BASE64.encode(format!("eve:{secret}"));
            request = request.header(header::AUTHORIZATION, format!("Basic {basic}"));
        }
        let page = send(&app, request.body(Body::from("0000")).unwrap()).await;
        let challenge = page.headers.get(header::WWW_AUTHENTICATE);
        let challenge = challenge.map(|value| value.to_str().unwrap().to_string());
        (page.status, challenge, page.body, counted.reads().await)
    };
    [once().await, once().await]
}

#[tokio::test]
async fn http_answers_a_hidden_repo_as_a_missing_one_and_reads_as_much() {
    let world = world().await;
    let credentials = [
        ("nobody", None, StatusCode::UNAUTHORIZED),
        ("a wrong password", Some("wrong"), StatusCode::UNAUTHORIZED),
        ("a password", Some(PASSWORD), StatusCode::NOT_FOUND),
        (
            "a token over a group",
            Some(world.placed.as_str()),
            StatusCode::UNAUTHORIZED,
        ),
        (
            "a token over a repo",
            Some(world.named.as_str()),
            StatusCode::UNAUTHORIZED,
        ),
    ];
    for endpoint in ["info/refs?service=git-upload-pack", "git-receive-pack"] {
        for (who, secret, status) in credentials {
            let missing = ask(&world, NEVER, endpoint, secret).await;
            assert_eq!(missing[0].0, status, "{who}, {endpoint}");
            for name in HIDDEN {
                let answer = ask(&world, name, endpoint, secret).await;
                assert_eq!(answer, missing, "{name}, {who}, {endpoint}");
            }
        }
    }
}

/// Any name in a damaged group fails for whoever sends a credential, one of a repo no
/// sooner than another.
#[tokio::test]
async fn a_damaged_group_tells_no_hidden_repo_in_it_from_a_missing_one() {
    let world = world().await;
    damage_group(&world.ctx, "other").await;
    let failure = StatusCode::INTERNAL_SERVER_ERROR;
    for (secret, status) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some("wrong"), failure),
        (Some(PASSWORD), failure),
        (Some(world.placed.as_str()), failure),
        (Some(world.named.as_str()), failure),
    ] {
        for endpoint in ["info/refs?service=git-upload-pack", "git-receive-pack"] {
            let missing = ask(&world, NEVER, endpoint, secret).await;
            assert_eq!(missing[0].0, status, "{endpoint}");
            for name in HIDDEN {
                assert_eq!(ask(&world, name, endpoint, secret).await, missing, "{name}, {endpoint}");
            }
        }
    }
}

/// A request that is wrong in itself, from a git client and from a browser.
#[tokio::test]
async fn a_malformed_request_tells_no_hidden_repo_from_a_missing_one() {
    let world = world().await;
    for (secret, endpoint) in [
        (Some(PASSWORD), "info/refs?service=git-nothing"),
        (Some("wrong"), "info/refs"),
        (None, "info/refs"),
    ] {
        let missing = ask(&world, NEVER, endpoint, secret).await;
        for name in HIDDEN {
            assert_eq!(ask(&world, name, endpoint, secret).await, missing, "{name}, {endpoint}");
        }
    }
}

struct AnyHost;

impl Handler for AnyHost {
    type Error = russh::Error;

    async fn check_server_key(&mut self, _: &russh::keys::PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        Ok(true)
    }
}

/// What the server says to `command` before it refuses it.
async fn refusal(session: &client::Handle<AnyHost>, command: &str) -> String {
    let mut channel = session.channel_open_session().await.unwrap();
    channel.exec(true, command).await.unwrap();
    let mut said = String::new();
    let mut is_refused = false;
    // The refusal can overtake the reason for it.
    while !is_refused || said.is_empty() {
        let message = tokio::time::timeout(Duration::from_secs(30), channel.wait()).await;
        match message.expect("a refusal with its reason") {
            Some(ChannelMsg::ExtendedData { data, .. }) => said.push_str(&String::from_utf8_lossy(&data)),
            Some(ChannelMsg::Failure) => is_refused = true,
            None => break,
            Some(ChannelMsg::Success) => panic!("{command} was served"),
            Some(_) => {}
        }
    }
    said
}

#[tokio::test(flavor = "multi_thread")]
async fn ssh_answers_a_hidden_repo_as_a_missing_one_and_reads_as_much() {
    let world = world().await;
    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let pubkey = key.public_key().to_openssh().unwrap();
    let _ = accounts::add_pubkey(&world.ctx, "eve", &pubkey, Locale::En)
        .await
        .unwrap();
    let ask = async |command: &str, name: &str| {
        let dir = tempfile::tempdir_in(world.dir.path()).unwrap();
        let counted = Counted::over(&world.ctx, dir.path()).await;
        let port = ssh_server(Arc::clone(&counted.ctx)).await;
        let config = Arc::new(client::Config::default());
        let mut session = client::connect(config, ("127.0.0.1", port), AnyHost).await.unwrap();
        let key = PrivateKeyWithHashAlg::new(Arc::new(key.clone()), None);
        assert!(session.authenticate_publickey("git", key).await.unwrap().success());
        counted.reset();
        let said = refusal(&session, &format!("{command} '/other/{name}'")).await;
        (said.replace(name, "NAME"), counted.reads().await)
    };
    for command in ["git-upload-pack", "git-receive-pack"] {
        let missing = ask(command, NEVER).await;
        assert!(missing.0.contains("other/NAME"), "{}", missing.0);
        for name in HIDDEN {
            assert_eq!(ask(command, name).await, missing, "{name}, {command}");
        }
    }
}

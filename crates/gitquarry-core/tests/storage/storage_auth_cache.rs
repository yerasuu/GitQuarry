//! How long a backend from `storage::build_server_backend` keeps answering
//! with what another process changed in the bucket: about two seconds for
//! what decides who may do what, `resilience.cache.ttl` for the rest.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::{Group, Passkey, Permission, PersonalAccessToken, User};
use gitquarry_core::config::Config;
use gitquarry_core::storage::entities::{RepoConfig, Visibility};
use gitquarry_core::storage::{Backend, Cas, build_backend, build_server_backend, settings};
use gitquarry_i18n::Locale;
use s3db::{BatchOp, BatchOutcome, Entity};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Past the two seconds, far from the default thirty.
const PAST_AUTH_TTL: Duration = Duration::from_millis(2500);

fn config(dir: &Path, engine: &str) -> Config {
    let path = dir.join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &path,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = {engine:?}\nbucket = {:?}\npassphrase = \"unused\"\n",
            dir.join("shared").to_string_lossy()
        ),
    )
    .unwrap();
    Config::load_from(&path).unwrap()
}

/// The server's backend and a CLI command's over the same bucket. The Files
/// engine, because redb lets only one of them open it.
fn server_and_cli(dir: &Path) -> (Arc<dyn Backend>, Arc<dyn Backend>) {
    let config = config(dir, "files");
    let bucket = config.bucket("main").unwrap();
    (
        build_server_backend(bucket).unwrap().backend,
        build_backend(bucket).unwrap().backend,
    )
}

async fn body(backend: &dyn Backend, key: &str) -> Vec<u8> {
    backend.get(key).await.unwrap().0
}

#[tokio::test]
async fn auth_objects_expire_in_seconds_and_the_rest_keep_the_configured_ttl() {
    let dir = tempfile::tempdir().unwrap();
    let (server, cli) = server_and_cli(dir.path());
    let auth = [
        User::COLLECTION.key("rita").unwrap(),
        Group::COLLECTION.key("acme").unwrap(),
        PersonalAccessToken::COLLECTION.key("t1").unwrap(),
        Passkey::COLLECTION.key("p1").unwrap(),
        RepoConfig::COLLECTION.key("r1").unwrap(),
        ".conf/users.index/uid/u1.json".to_string(),
        ".conf/groups.index/uid/g1.json".to_string(),
        ".conf/tokens/f1.json".to_string(),
        ".conf/peer-tokens/u1/peer.json".to_string(),
        ".conf/index/pubkey/k1.json".to_string(),
        ".conf/index/repo-name/n1.json".to_string(),
        ".conf/index/repo-permission/r1/u1.json".to_string(),
    ];
    let rest = [
        "repos/r1/refs.json",
        "repos/r1/merges/1.json",
        ".conf/commit-sig/c1.json",
    ];
    let all: Vec<&str> = auth.iter().map(String::as_str).chain(rest).collect();
    for key in &all {
        assert_eq!(server.put_cas(key, b"old".to_vec(), None).await.unwrap(), Cas::Ok);
        assert_eq!(body(server.as_ref(), key).await, b"old", "{key}");
    }

    for key in &all {
        let (_, etag) = cli.get(key).await.unwrap();
        let written = cli.put_cas(key, b"new".to_vec(), etag.as_deref()).await.unwrap();
        assert_eq!(written, Cas::Ok, "{key}");
    }
    tokio::time::sleep(PAST_AUTH_TTL).await;

    for key in &auth {
        assert_eq!(body(server.as_ref(), key).await, b"new", "{key}");
    }
    for key in rest {
        assert_eq!(body(server.as_ref(), key).await, b"old", "{key}");
    }
}

#[tokio::test]
async fn a_grant_revoked_and_a_repo_made_private_by_the_cli_reach_the_server() {
    const REPO: &str = "team/proj";
    let dir = tempfile::tempdir().unwrap();
    let (server, cli) = server_and_cli(dir.path());
    let cli = AppContext {
        backend: cli,
        ..gitquarry_test_support::ctx(dir.path())
    };
    gitquarry_test_support::account(&cli, "rita", None).await;
    let repo = gitquarry_test_support::repo(&cli, REPO).await;
    let _ = user::set_repo_perm(&cli, "rita", REPO, Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let as_seen_by_the_server = || async {
        let permission = access::effective_permission_for(server.as_ref(), &cli.cipher, "rita", REPO)
            .await
            .unwrap();
        let (config, _etag) = settings::get_repo_config(server.as_ref(), repo.uid.as_str(), &cli.cipher)
            .await
            .unwrap();
        (permission, config.visibility)
    };
    assert_eq!(
        as_seen_by_the_server().await,
        (Some(Permission::Developer), Visibility::Public)
    );

    let _ = user::set_repo_perm(&cli, "rita", REPO, None, Locale::En).await.unwrap();
    let (config, etag) = repo.remote.get_repo_config().await.unwrap();
    let private = RepoConfig {
        visibility: Visibility::Private,
        ..config
    };
    let stored = settings::put_repo_config(
        cli.backend.as_ref(),
        repo.uid.as_str(),
        &private,
        etag.as_deref(),
        &cli.cipher,
    )
    .await
    .unwrap();
    assert_eq!(stored, Cas::Ok);
    tokio::time::sleep(PAST_AUTH_TTL).await;

    assert_eq!(as_seen_by_the_server().await, (None, Visibility::Private));
}

/// One call can touch keys of both caches, and neither may go on answering
/// with what the call replaced.
#[tokio::test]
async fn a_batch_or_a_bulk_delete_is_seen_at_once_by_its_own_process() {
    const KEYS: [&str; 2] = [".conf/users/rita.json", "repos/r1/refs.json"];
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path(), "redb");
    let backend = build_server_backend(config.bucket("main").unwrap()).unwrap().backend;
    let mut ops = Vec::new();
    for key in KEYS {
        let _ = backend.put_cas(key, b"old".to_vec(), None).await.unwrap();
        let (_, expected_etag) = backend.get(key).await.unwrap();
        ops.push(BatchOp::Put {
            key: key.to_string(),
            body: b"new".to_vec(),
            expected_etag,
        });
    }

    let atomic = backend.as_atomic().expect("redb commits batches");
    assert_eq!(atomic.commit_batch(ops).await.unwrap(), BatchOutcome::Applied);
    for key in KEYS {
        assert_eq!(body(backend.as_ref(), key).await, b"new", "{key}");
    }

    let _ = backend.delete_many(&KEYS.map(str::to_string)).await.unwrap();
    for key in KEYS {
        assert_eq!(backend.get(key).await.unwrap().1, None, "{key}");
    }
}

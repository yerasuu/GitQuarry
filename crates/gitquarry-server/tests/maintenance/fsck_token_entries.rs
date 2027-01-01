//! `gitquarry fsck` run as the real binary on a bucket that holds index entries
//! of tokens that no longer exist (#1279): it deletes those, only with
//! `--apply`, and never one of a token that exists or is being created.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::backup::replica_mark;
use gitquarry_core::crypto::bootstrap::get_or_create_cipher;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, list_all_keys, put_json};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{files_backend, stored_by_names};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

const PASSPHRASE: &str = "hunter2";
const COLLECTIONS: [&str; 2] = [".conf/pat", ".conf/tokens"];

/// The `files` engine, which a server and a command can have open at once.
async fn lab(dir: &Path) -> AppContext {
    let backend = files_backend(&dir.join("bucket"));
    let cipher = Arc::new(get_or_create_cipher(backend.as_ref(), PASSPHRASE).await.unwrap());
    AppContext {
        backend,
        cipher,
        ..gitquarry_test_support::ctx(&dir.join("ctx"))
    }
}

fn config(dir: &Path) -> PathBuf {
    let config = dir.join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"files\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n",
            dir.join("bucket").to_string_lossy()
        ),
    )
    .unwrap();
    config
}

fn fsck(config: &Path, args: &[&str]) -> (Option<i32>, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .arg("fsck")
        .args(args)
        .env("GITQUARRY_CONFIG", config)
        .env("RUST_LOG", "info")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.code(), text)
}

async fn mint(ctx: &AppContext) -> (String, String) {
    let scopes = BTreeMap::from([(Uid::new(), Permission::Developer)]);
    let (token, secret) = pat::create(ctx, &Uid::new(), "t", scopes, Lifetime::Default)
        .await
        .unwrap()
        .unwrap();
    (token.uid.to_string(), secret)
}

async fn mint_federation(ctx: &AppContext) -> (String, String) {
    let repos = BTreeSet::from([Uid::new()]);
    let (backend, cipher) = (ctx.backend(), &ctx.cipher);
    let owner = gitquarry_test_support::token_owner("alice");
    let created =
        gitquarry_federation::domain::token::create(backend.as_ref(), cipher, &owner, "t", repos, false, None);
    let (token, secret) = created.await.unwrap().unwrap();
    (token.uid.to_string(), secret)
}

/// An entry that leads to `uid`, which no token has.
async fn plant_orphan(ctx: &AppContext, collection: &str, uid: &str) {
    let key = format!("{collection}.index/token_hash/{uid:0>64}.json");
    let _ = put_json(ctx.backend().as_ref(), &key, &json!({"key": uid}), None, &ctx.cipher)
        .await
        .unwrap();
}

async fn entries(backend: &dyn Backend) -> Vec<String> {
    let mut keys = Vec::new();
    for collection in COLLECTIONS {
        keys.extend(list_all_keys(backend, &format!("{collection}.index/")).await.unwrap());
    }
    keys.sort();
    keys
}

#[tokio::test]
async fn entries_without_a_token_are_deleted_only_when_applied() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = lab(dir.path()).await;
    let (config, backend) = (config(dir.path()), ctx.backend());
    let (uid, secret) = mint(&ctx).await;
    let (federation_uid, federation_secret) = mint_federation(&ctx).await;
    let garbage = format!(".conf/pat.index/token_hash/{}.json", "f".repeat(64));
    let _ = backend.put_cas(&garbage, b"not sealed".to_vec(), None).await.unwrap();
    let kept = entries(backend.as_ref()).await;
    plant_orphan(&ctx, ".conf/pat", "pat-gone").await;
    plant_orphan(&ctx, ".conf/tokens", "fed-gone").await;
    let before = entries(backend.as_ref()).await;
    assert_eq!(before.len(), kept.len() + 2);

    let (code, text) = fsck(&config, &[]);

    assert_eq!(code, Some(0), "{text}");
    for line in [
        "- access token pat-gone\n",
        "- federation token fed-gone\n",
        &format!("- {garbage}: "),
    ] {
        assert!(text.contains(line), "missing {line:?} in:\n{text}");
    }
    assert!(!text.contains(&uid) && !text.contains(&federation_uid), "{text}");
    assert_eq!(entries(backend.as_ref()).await, before);

    let (code, text) = fsck(&config, &["--apply"]);

    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains("2 index entr(y/ies) of revoked tokens deleted"), "{text}");
    assert_eq!(entries(backend.as_ref()).await, kept);
    let found = access::resolve_by_secret(backend.as_ref(), &ctx.cipher, &secret).await;
    assert_eq!(found.unwrap().unwrap().uid.as_str(), uid);
    let found = gitquarry_federation::access::resolve_by_token(backend.as_ref(), &ctx.cipher, &federation_secret).await;
    assert_eq!(found.unwrap().unwrap().1.uid.as_str(), federation_uid);

    let (code, text) = fsck(&config, &["--apply"]);
    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains("nothing --apply can fix"), "{text}");
}

/// An API token is stored by permissions, or by scope names as 0.8.0 did.
#[tokio::test]
async fn the_entry_of_an_api_token_is_kept_whichever_form_it_is_in() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = lab(dir.path()).await;
    let backend = ctx.backend();
    let mut secrets = Vec::new();
    for _ in 0..2 {
        let scopes = BTreeMap::from([(Uid::new(), Permission::Developer)]);
        let grant = ApiGrant {
            scopes: BTreeSet::from([ApiScope::RepoWrite]),
            ..ApiGrant::default()
        };
        let made = pat::create_api(&ctx, &Uid::new(), "t", scopes, grant, Lifetime::Default).await;
        secrets.push(made.unwrap().unwrap());
    }
    let older = &secrets[1].0.uid;
    stored_by_names(backend.as_ref(), &ctx.cipher, older, &[ApiScope::RepoWrite]).await;
    let kept = entries(backend.as_ref()).await;
    plant_orphan(&ctx, ".conf/pat", "pat-gone").await;

    let (code, text) = fsck(&config(dir.path()), &["--apply"]);

    assert_eq!(code, Some(0), "{text}");
    assert_eq!(entries(backend.as_ref()).await, kept, "{text}");
    for (token, secret) in &secrets {
        let found = access::resolve_by_secret(backend.as_ref(), &ctx.cipher, secret).await;
        let grant = found.unwrap().unwrap().api.unwrap();
        assert_eq!(grant.is_older_form(), token.uid == *older);
    }
}

/// Without native transactions the entry is stored before its token, and so
/// looks like an orphan if the command runs in between.
#[tokio::test]
async fn the_entry_of_a_token_being_created_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let calm = lab(dir.path()).await;
    let config = config(dir.path());
    for collection in COLLECTIONS {
        let output = Arc::new(Mutex::new(None));
        let between = {
            let (bucket, config, output) = (calm.backend(), config.clone(), Arc::clone(&output));
            async move {
                let stored = entries(bucket.as_ref()).await.len();
                *output.lock().unwrap() = Some((stored, fsck(&config, &["--apply"])));
            }
        };
        let raced = AppContext {
            backend: Arc::new(Interrupted::new(
                calm.backend(),
                Before::PutUnder,
                format!("{collection}/"),
                between,
            )),
            cipher: Arc::clone(&calm.cipher),
            ..gitquarry_test_support::ctx(&dir.path().join("raced"))
        };
        let before = entries(calm.backend().as_ref()).await.len();

        let (uid, secret) = if collection == ".conf/pat" {
            mint(&raced).await
        } else {
            mint_federation(&raced).await
        };

        let (stored, (code, text)) = output.lock().unwrap().take().unwrap();
        assert_eq!(stored, before + 1, "the command ran with the entry stored");
        assert_eq!(code, Some(0), "{text}");
        let backend = calm.backend();
        let found = if collection == ".conf/pat" {
            let found = access::resolve_by_secret(backend.as_ref(), &calm.cipher, &secret).await;
            found.unwrap().map(|token| token.uid)
        } else {
            let found = gitquarry_federation::access::resolve_by_token(backend.as_ref(), &calm.cipher, &secret).await;
            found.unwrap().map(|(_, token)| token.uid)
        };
        assert_eq!(found.as_ref().map(Uid::as_str), Some(uid.as_str()), "{text}");
    }
}

#[tokio::test]
async fn none_is_deleted_from_a_replica() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = lab(dir.path()).await;
    plant_orphan(&ctx, ".conf/pat", "pat-gone").await;
    let _ = ctx
        .backend()
        .put_cas(replica_mark::KEY, b"{}".to_vec(), None)
        .await
        .unwrap();

    let (code, text) = fsck(&config(dir.path()), &["--apply"]);

    assert_eq!(code, Some(1), "{text}");
    assert!(
        text.contains("1 index entr(y/ies) of revoked tokens weren't deleted"),
        "{text}"
    );
    assert_eq!(entries(ctx.backend().as_ref()).await.len(), 1);
}

//! `gitquarry fsck --revoked-token-copies` run as the real binary on a bucket
//! that holds what earlier versions archived of a revoked token (#1514).

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::backup::replica_mark;
use gitquarry_core::crypto::bootstrap::get_or_create_cipher;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{audit, list_all_keys};
use gitquarry_test_support::files_backend;
use s3db::Collection;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

const PASSPHRASE: &str = "hunter2";

/// On the `files` engine, which a server and a command can have open at once.
async fn lab(dir: &Path) -> (AppContext, PathBuf) {
    let backend = files_backend(&dir.join("bucket"));
    let cipher = Arc::new(get_or_create_cipher(backend.as_ref(), PASSPHRASE).await.unwrap());
    let config = dir.join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"files\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n",
            dir.join("bucket").to_string_lossy()
        ),
    )
    .unwrap();
    let ctx = AppContext {
        backend,
        cipher,
        ..gitquarry_test_support::ctx(&dir.join("ctx"))
    };
    (ctx, config)
}

fn fsck(config: &Path, args: &[&str]) -> (Option<i32>, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .args(["fsck", "--revoked-token-copies"])
        .args(args)
        .env("GITQUARRY_CONFIG", config)
        .env("GITQUARRY_ACTOR", "root")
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

/// A token whose entry in its owner's index was archived, and its hash.
async fn token(ctx: &AppContext, owner: &Uid) -> (Uid, String) {
    let scopes = BTreeMap::from([(Uid::new(), Permission::Developer)]);
    let made = pat::create(ctx, owner, "t", scopes, Lifetime::Default).await;
    let (token, _secret) = made.unwrap().unwrap();
    let index = Collection::new_owned(format!(".conf/index/pat-owner/{owner}")).without_history();
    index
        .delete(ctx.backend.as_ref(), &ctx.cipher, token.uid.as_str())
        .await
        .unwrap();
    (token.uid, token.token_hash)
}

async fn keys(ctx: &AppContext) -> Vec<String> {
    let mut keys = list_all_keys(ctx.backend.as_ref(), "").await.unwrap();
    keys.retain(|key| !key.starts_with(".conf/audit/"));
    keys
}

#[tokio::test]
async fn it_lists_by_default_and_deletes_only_with_apply() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, config) = lab(dir.path()).await;
    let owner = Uid::new();
    let (gone, hash) = token(&ctx, &owner).await;
    let (live, _) = token(&ctx, &owner).await;
    pat::revoke(&ctx, &owner, gone.as_str(), false).await.unwrap();
    let before = keys(&ctx).await;
    let copies = format!(".conf/index/pat-owner/{owner}/.history/{gone}/");
    let versions: Vec<&str> = before.iter().filter_map(|key| key.strip_prefix(&copies)).collect();
    assert_eq!(versions.len(), 2, "{before:?}");

    let (code, text) = fsck(&config, &[]);

    assert_eq!(code, Some(0), "{text}");
    assert!(
        text.contains(&format!("- token {gone}: 1")) && text.contains("dry-run"),
        "{text}"
    );
    assert!(!text.contains(live.as_str()) && !text.contains(&hash), "{text}");
    let etag = versions[0].split('.').next().unwrap();
    assert!(!text.contains(etag), "{etag} in {text}");
    assert_eq!(keys(&ctx).await, before);

    let (code, text) = fsck(&config, &["--apply"]);

    assert_eq!(code, Some(0), "{text}");
    assert!(
        text.contains("1 archived copies of 1 revoked token(s) deleted"),
        "{text}"
    );
    let mut kept = before.clone();
    kept.retain(|key| !key.starts_with(&copies));
    assert_eq!(keys(&ctx).await, kept);
    let trail = audit::list_recent(&ctx.latest_backend(), &ctx.cipher).await.unwrap();
    let purges = trail.iter().filter(|e| e.action.starts_with("pat.purge_copies"));
    assert_eq!(purges.filter(|e| e.actor == "root").count(), 2);

    let (code, text) = fsck(&config, &["--apply"]);
    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains("nothing was changed"), "{text}");
    assert_eq!(keys(&ctx).await, kept);
}

#[tokio::test]
async fn it_covers_federation_tokens_too() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, config) = lab(dir.path()).await;
    let backend = ctx.backend.as_ref();
    let repos = BTreeSet::from([Uid::new()]);
    let made = gitquarry_federation::domain::token::create(
        backend,
        &ctx.cipher,
        &gitquarry_test_support::token_owner("alice"),
        "t",
        repos,
        false,
        None,
    )
    .await;
    let (token, _secret) = made.unwrap().unwrap();
    let gone = token.uid;
    let index = Collection::new(".conf/index/token-owner/alice").without_history();
    index.delete(backend, &ctx.cipher, gone.as_str()).await.unwrap();
    let revoked = gitquarry_federation::domain::token::revoke(
        backend,
        &ctx.cipher,
        &gitquarry_test_support::token_owner("alice"),
        gone.as_str(),
    )
    .await;
    assert!(revoked.unwrap());
    let before = keys(&ctx).await;
    let copies = format!(".conf/index/token-owner/alice/.history/{gone}/");
    assert!(before.iter().any(|key| key.starts_with(&copies)), "{before:?}");

    let (code, text) = fsck(&config, &[]);

    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains(&format!("- federation token {gone}: 1")), "{text}");
    assert_eq!(keys(&ctx).await, before);

    let (code, text) = fsck(&config, &["--apply"]);

    assert_eq!(code, Some(0), "{text}");
    let mut kept = before;
    kept.retain(|key| !key.starts_with(&copies));
    assert_eq!(keys(&ctx).await, kept);
}

#[tokio::test]
async fn a_replica_is_only_listed() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, config) = lab(dir.path()).await;
    let owner = Uid::new();
    let (gone, _) = token(&ctx, &owner).await;
    pat::revoke(&ctx, &owner, gone.as_str(), false).await.unwrap();
    let mark = ctx.backend.put_cas(replica_mark::KEY, b"a mark".to_vec(), None).await;
    let _ = mark.unwrap();
    let before = keys(&ctx).await;

    let (code, text) = fsck(&config, &[]);
    assert!(code == Some(0) && text.contains(gone.as_str()), "{text}");
    let (code, text) = fsck(&config, &["--apply"]);
    assert!(code == Some(1) && text.contains("replica"), "{text}");
    assert_eq!(keys(&ctx).await, before);
}

#[tokio::test]
async fn it_does_not_combine_with_the_other_checks() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, config) = lab(dir.path()).await;
    for other in [
        "--git",
        "--archived-credentials",
        "--unfinished-repos",
        "--inherited-data",
    ] {
        let (code, text) = fsck(&config, &[other]);
        assert!(
            code == Some(1) && text.contains("doesn't combine"),
            "{other}: {code:?} {text}"
        );
    }
}

//! `RepoConfig::created_at`/`updated_at`: stamped by the creation paths and
//! by every config write, absent (not invented) on a repo stored before
//! they existed.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig, Visibility};
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use std::time::{SystemTime, UNIX_EPOCH};

const LONG_AGO: u64 = 1_000_000_000;

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

fn config_key(uid: &Uid) -> String {
    format!("repos/{}/.conf/config.json", uid.as_str())
}

async fn create(ctx: &AppContext, full_name: &str) -> ResolvedRepo {
    repo::create(ctx, full_name, None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap()
}

/// Rewrites the stored config with both stamps far in the past, bypassing
/// `put_repo_config`, which would stamp `updated_at` with the current time.
async fn backdate(ctx: &AppContext, resolved: &ResolvedRepo) {
    let (current, etag) = resolved.remote.get_repo_config().await.unwrap();
    let old = RepoConfig {
        created_at: Some(LONG_AGO),
        updated_at: Some(LONG_AGO),
        ..current
    };
    let _ = s3db::payload::put_json(
        ctx.backend().as_ref(),
        &config_key(&resolved.uid),
        &old,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
}

async fn stored(resolved: &ResolvedRepo) -> RepoConfig {
    resolved.remote.get_repo_config().await.unwrap().0
}

#[tokio::test]
async fn a_config_stored_without_stamps_loads_and_gets_no_created_at_on_write() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let uid = Uid::new();
    let legacy = serde_json::json!({
        "uid": uid.as_str(),
        "full_name": "acme/old",
        "visibility": "private",
        "archived": true,
    });
    let _ = s3db::payload::put_json(ctx.backend().as_ref(), &config_key(&uid), &legacy, None, &ctx.cipher)
        .await
        .unwrap();

    let (config, etag) = settings::get_repo_config(ctx.backend().as_ref(), uid.as_str(), &ctx.cipher)
        .await
        .unwrap();
    assert_eq!(config.full_name, "acme/old");
    assert_eq!(config.visibility, Visibility::Private);
    assert!(config.archived);
    assert_eq!((config.created_at, config.updated_at), (None, None));

    let before = now_secs();
    let _ = settings::put_repo_config(
        ctx.backend().as_ref(),
        uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
    let (rewritten, _) = settings::get_repo_config(ctx.backend().as_ref(), uid.as_str(), &ctx.cipher)
        .await
        .unwrap();
    assert_eq!(rewritten.created_at, None, "nothing knows when an old repo was created");
    assert!(rewritten.updated_at.unwrap() >= before);
}

#[tokio::test]
async fn a_new_repo_is_created_and_updated_now() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let before = now_secs();
    let resolved = create(&ctx, "acme/proj").await;
    let after = now_secs();

    let config = stored(&resolved).await;
    let created = config.created_at.unwrap();
    let updated = config.updated_at.unwrap();
    assert!((before..=after).contains(&created), "{before} <= {created} <= {after}");
    assert!(
        (created..=after).contains(&updated),
        "{created} <= {updated} <= {after}"
    );
}

#[tokio::test]
async fn a_settings_write_moves_updated_at_and_keeps_created_at() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let resolved = create(&ctx, "acme/proj").await;
    backdate(&ctx, &resolved).await;

    let before = now_secs();
    let patch = repo::ConfPatch {
        description: Some("now described".to_string()),
        owner: None,
        visibility: Visibility::Public,
        archived: false,
        is_template: false,
    };
    let _ = repo::set_conf(&ctx, &resolved, patch).await.unwrap();

    let config = stored(&resolved).await;
    assert_eq!(config.created_at, Some(LONG_AGO));
    assert!(config.updated_at.unwrap() >= before);
}

#[tokio::test]
async fn a_fork_is_stamped_as_new_not_copied_from_its_source() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let source = create(&ctx, "acme/lib").await;
    backdate(&ctx, &source).await;

    let before = now_secs();
    let owner = OwnerRef::User(Uid::from("bob-uid".to_string()));
    let fork = repo::fork(&ctx, &source, "bob/lib", None, owner, "bob", Locale::En)
        .await
        .unwrap()
        .unwrap();

    let config = stored(&fork).await;
    assert!(config.created_at.unwrap() >= before);
    assert!(config.updated_at.unwrap() >= config.created_at.unwrap());
    assert_eq!(stored(&source).await.created_at, Some(LONG_AGO));
}

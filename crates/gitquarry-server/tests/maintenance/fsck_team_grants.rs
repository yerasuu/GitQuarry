//! `gitquarry fsck` run as the real binary on buckets where the migration from
//! teams to group members gave permissions it shouldn't have: it lists them,
//! no other permission, and changes nothing.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::domain::repo;
use gitquarry_core::migrations;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{audit, list_all_keys};
use gitquarry_test_support::{account, ctx};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

const PASSPHRASE: &str = "hunter2";
const LEFT_GROUP: &str = "a group that the repo had left";
const NO_CONFIG: &str = "without a usable config.json";

/// Dropped before the binary runs: redb holds an exclusive lock.
async fn instance(dir: &Path) -> AppContext {
    let base = ctx(dir);
    let cipher = bootstrap::get_or_create_cipher(base.backend.as_ref(), PASSPHRASE)
        .await
        .unwrap();
    AppContext {
        cipher: Arc::new(cipher),
        ..base
    }
}

/// What `gitquarry fsck` printed.
fn fsck(dir: &Path, args: &[&str]) -> String {
    let config = dir.join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"redb\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n",
            dir.join("bucket").to_string_lossy()
        ),
    )
    .unwrap();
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
    assert!(out.status.success(), "{text}");
    text
}

async fn create(ctx: &AppContext, name: &str) -> Uid {
    let made = repo::create(ctx, name, None, None, None, Default::default()).await;
    made.unwrap().expect("the name is free").uid
}

/// As the migration did it: on the user alone, with no entry in the trail.
async fn grant(ctx: &AppContext, username: &str, repo: &Uid, tier: Permission) {
    let backend = ctx.backend.as_ref();
    let (user, etag) = access::get_user(backend, &ctx.cipher, username).await.unwrap();
    let mut user = user.unwrap();
    user.repos.insert(repo.clone(), tier);
    let _ = access::put_user(backend, &ctx.cipher, &user, etag.as_deref())
        .await
        .unwrap();
}

async fn record(ctx: &AppContext, action: &str, target: &str, detail: &str) {
    let detail = Some(detail.to_string());
    audit::record(ctx.backend.as_ref(), &ctx.cipher, "root", action, target, detail).await;
    // Entries are ordered by their millisecond.
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
}

async fn migrate(ctx: &AppContext) {
    migrations::run_pending(&ctx.backend, &ctx.cipher, migrations::Step::Rolling)
        .await
        .unwrap();
    // The trail and the migration are dated to the second.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
}

async fn contents(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let ctx = instance(dir).await;
    let mut contents = Vec::new();
    for key in list_all_keys(ctx.backend.as_ref(), "").await.unwrap() {
        let (body, _etag) = ctx.backend.get(&key).await.unwrap();
        contents.push((key, body));
    }
    contents
}

#[tokio::test]
async fn a_team_kept_on_a_repo_that_had_left_its_group_is_listed() {
    let dir = tempfile::tempdir().unwrap();
    let web = {
        let ctx = instance(dir.path()).await;
        for name in ["alice", "bob", "carol", "dave"] {
            account(&ctx, name, None).await;
        }
        let web = create(&ctx, "bob/site").await;
        let deeper = create(&ctx, "acme/sites/api").await;
        let later = create(&ctx, "bob/later").await;
        record(&ctx, "repo.move", "acme/web", "bob/web").await;
        record(&ctx, "repo.move", "acme/api", "acme/sites/api").await;
        record(&ctx, "repo.move", "alice/cli", "bob/cli").await;
        migrate(&ctx).await;
        record(&ctx, "repo.batch.move", "bob/web", "plan=abc to=bob/site").await;
        record(&ctx, "repo.move", "acme/later", "bob/later").await;
        record(&ctx, "repo.set_perm", "bob/site", "carol: reporter").await;
        record(&ctx, "user.add_repo_perm", "dave", "bob/site").await;

        grant(&ctx, "alice", &web, Permission::Maintainer).await;
        // By hand, and the owner's own.
        for name in ["bob", "carol", "dave"] {
            grant(&ctx, name, &web, Permission::Reporter).await;
        }
        // Still in the group, and moved out once the grant was right.
        grant(&ctx, "alice", &deeper, Permission::Developer).await;
        grant(&ctx, "alice", &later, Permission::Developer).await;
        web
    };
    let before = contents(dir.path()).await;

    for args in [&[][..], &["--apply"]] {
        let out = fsck(dir.path(), args);
        assert!(out.contains(LEFT_GROUP) && !out.contains("fsck clean"), "{out}");
        let line = format!("- alice: maintainer on bob/site (repo {web}), moved out of acme on ");
        assert!(out.contains(&line), "{out}");
        assert_eq!(out.matches("moved out of").count(), 1, "{out}");
        assert!(!out.contains(NO_CONFIG), "{out}");
    }
    assert_eq!(contents(dir.path()).await, before);
}

#[tokio::test]
async fn a_grant_on_a_repo_without_a_config_is_listed_and_one_on_a_purged_repo_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let lost = {
        let ctx = instance(dir.path()).await;
        account(&ctx, "alice", None).await;
        let lost = create(&ctx, "acme/web").await;
        let config = format!("repos/{lost}/.conf/config.json");
        let _ = ctx.backend.delete(&config).await.unwrap();
        grant(&ctx, "alice", &lost, Permission::Developer).await;
        grant(&ctx, "alice", &Uid::new(), Permission::Developer).await;
        migrate(&ctx).await;
        lost
    };
    let before = contents(dir.path()).await;

    for args in [&[][..], &["--apply"]] {
        let out = fsck(dir.path(), args);
        assert!(out.contains(NO_CONFIG), "{out}");
        assert!(out.contains(&format!("- alice: developer on repo {lost}")), "{out}");
        assert_eq!(out.matches("- alice:").count(), 1, "{out}");
    }
    assert_eq!(contents(dir.path()).await, before);
}

/// The next owner of a name must not be taken for the repo that had it.
#[tokio::test]
async fn a_repo_that_took_the_name_of_one_that_moved_is_clean() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ctx = instance(dir.path()).await;
        for name in ["alice", "bob"] {
            account(&ctx, name, None).await;
        }
        record(&ctx, "repo.move", "acme/web", "bob/web").await;
        migrate(&ctx).await;
        record(&ctx, "repo.move", "bob/web", "bob/gone").await;
        record(&ctx, "repo.create", "bob/web", "").await;
        let successor = create(&ctx, "bob/web").await;
        grant(&ctx, "alice", &successor, Permission::Developer).await;
    }

    let out = fsck(dir.path(), &[]);
    assert!(out.contains("fsck clean"), "{out}");
}

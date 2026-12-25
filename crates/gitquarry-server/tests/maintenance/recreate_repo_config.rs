//! `gitquarry recreate-repo-config` run as the real binary against a local
//! bucket: what a repo that lost its `config.json` gets back, and everything
//! the command must refuse or leave alone.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::{RepoConfig, Visibility};
use gitquarry_core::storage::remote::Manifest;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{audit, settings};
use gitquarry_i18n::Locale;
use gitquarry_test_support::{account, ctx};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

const PASSPHRASE: &str = "hunter2";
const REPO: &str = "team/proj";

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

struct Fixture {
    dir: tempfile::TempDir,
    config: PathBuf,
    uid: Uid,
}

impl Fixture {
    /// A public [`REPO`] with one branch, on which `rita` holds a grant and
    /// `omar` none.
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("gitquarry.toml");
        gitquarry_test_support::private_file::write_private(
            &config,
            format!(
                "[buckets.main]\ndriver = \"local\"\nengine = \"redb\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n",
                dir.path().join("bucket").to_string_lossy()
            ),
        )
        .unwrap();
        let ctx = instance(dir.path()).await;
        account(&ctx, "rita", None).await;
        account(&ctx, "omar", None).await;
        let resolved = repo::create(&ctx, REPO, None, None, None, Visibility::Public)
            .await
            .unwrap()
            .unwrap();
        let _ = user::set_repo_perm(&ctx, "rita", REPO, Some(Permission::Reporter), Locale::En)
            .await
            .unwrap();
        let (_, etag) = resolved.remote.get_manifest().await.unwrap();
        let mut manifest = Manifest::default();
        manifest.refs.insert("refs/heads/main".to_string(), "a".repeat(40));
        let _ = resolved.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
        Fixture {
            uid: resolved.uid,
            dir,
            config,
        }
    }

    async fn without_config() -> Self {
        let fixture = Self::new().await;
        let ctx = instance(fixture.dir.path()).await;
        let _ = ctx.backend.delete(&fixture.key(".conf/config.json")).await.unwrap();
        fixture
    }

    fn key(&self, suffix: &str) -> String {
        format!("repos/{}/{suffix}", self.uid)
    }

    async fn stored(&self) -> Option<RepoConfig> {
        let ctx = instance(self.dir.path()).await;
        settings::find_repo_config(ctx.backend.as_ref(), self.uid.as_str(), &ctx.cipher)
            .await
            .unwrap()
            .map(|(config, _etag)| config)
    }

    /// The sealed bytes and etag, so a rewrite of the same refs shows too.
    async fn refs(&self) -> (Vec<u8>, Option<String>) {
        let ctx = instance(self.dir.path()).await;
        ctx.backend.get(&self.key("refs.json")).await.unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_gitquarry"))
            .arg("recreate-repo-config")
            .args(args)
            .env("GITQUARRY_CONFIG", &self.config)
            .env_remove("RUST_LOG")
            .output()
            .unwrap()
    }
}

fn log(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[tokio::test]
async fn writes_a_private_config_with_no_owner_and_leaves_the_refs_alone() {
    let fixture = Fixture::without_config().await;
    let refs = fixture.refs().await;
    assert!(refs.1.is_some());

    let planned = fixture.run(&[fixture.uid.as_str()]);
    assert!(planned.status.success(), "{}", log(&planned));
    assert!(log(&planned).contains("dry-run"), "{}", log(&planned));
    assert!(fixture.stored().await.is_none(), "a dry run writes nothing");

    let done = fixture.run(&[fixture.uid.as_str(), "--apply"]);
    assert!(done.status.success(), "{}", log(&done));
    // The grant is on rita's own record, so the operator has to be told.
    assert!(log(&done).contains("rita"), "{}", log(&done));
    assert!(!log(&done).contains("omar"), "{}", log(&done));

    let config = fixture.stored().await.expect("the config was written");
    assert_eq!(config.uid, fixture.uid);
    assert_eq!(config.full_name, REPO);
    assert_eq!(config.visibility, Visibility::Private);
    assert!(config.owner.is_none());
    assert_eq!(fixture.refs().await, refs);

    let ctx = instance(fixture.dir.path()).await;
    let listed = settings::list_visible_repo_uids(ctx.backend.as_ref()).await.unwrap();
    assert!(!listed.contains(&fixture.uid));
    let entries = audit::list_recent_for(&ctx.backend, &ctx.cipher, REPO).await.unwrap();
    assert_eq!(entries.iter().filter(|e| e.action == "repo.recreate_config").count(), 1);
}

#[tokio::test]
async fn refuses_a_repo_that_has_a_config() {
    let fixture = Fixture::new().await;
    let out = fixture.run(&[fixture.uid.as_str(), "--apply"]);
    assert!(!out.status.success());
    assert!(log(&out).contains("already has a config.json"), "{}", log(&out));
    assert_eq!(fixture.stored().await.unwrap().visibility, Visibility::Public);
}

#[tokio::test]
async fn refuses_a_repo_that_does_not_exist() {
    let fixture = Fixture::new().await;
    let missing = Uid::new();
    let out = fixture.run(&[missing.as_str(), "--name", "team/new", "--apply"]);
    assert!(!out.status.success());
    assert!(log(&out).contains("doesn't exist"), "{}", log(&out));

    let ctx = instance(fixture.dir.path()).await;
    let config = settings::find_repo_config(ctx.backend.as_ref(), missing.as_str(), &ctx.cipher)
        .await
        .unwrap();
    assert!(config.is_none());
    assert!(ctx.resolve_repo("team/new").await.unwrap().is_none());
}

#[tokio::test]
async fn a_repo_the_name_index_lost_needs_a_free_name() {
    let fixture = Fixture::without_config().await;
    {
        let ctx = instance(fixture.dir.path()).await;
        settings::release_repo_name(ctx.backend.as_ref(), &ctx.cipher, REPO, &fixture.uid)
            .await
            .unwrap();
        repo::create(&ctx, "team/taken", None, None, None, Visibility::Public)
            .await
            .unwrap()
            .unwrap();
    }
    let uid = fixture.uid.as_str();

    let unnamed = fixture.run(&[uid, "--apply"]);
    assert!(!unnamed.status.success());
    assert!(log(&unnamed).contains("--name"), "{}", log(&unnamed));
    let taken = fixture.run(&[uid, "--name", "team/taken", "--apply"]);
    assert!(!taken.status.success());
    assert!(fixture.stored().await.is_none());

    let named = fixture.run(&[uid, "--name", "team/found", "--apply"]);
    assert!(named.status.success(), "{}", log(&named));
    assert_eq!(fixture.stored().await.unwrap().full_name, "team/found");
    let ctx = instance(fixture.dir.path()).await;
    let resolved = ctx.resolve_repo("team/found").await.unwrap().unwrap();
    assert_eq!(resolved.uid, fixture.uid);
}

/// The accounts that still reach the repo are listed for the operator to judge
/// by, so a list that may lack one is no answer.
#[tokio::test]
async fn nothing_is_recreated_while_a_user_record_cant_be_read() {
    let fixture = Fixture::without_config().await;
    let key = ".conf/users/rita.json";
    {
        let ctx = instance(fixture.dir.path()).await;
        let (_, etag) = ctx.backend.get(key).await.unwrap();
        let _ = ctx
            .backend
            .put_cas(key, b"garbage".to_vec(), etag.as_deref())
            .await
            .unwrap();
    }

    let out = fixture.run(&[fixture.uid.as_str(), "--apply"]);

    assert!(!out.status.success(), "{}", log(&out));
    assert!(log(&out).contains("rita"), "{}", log(&out));
    assert!(fixture.stored().await.is_none());
}

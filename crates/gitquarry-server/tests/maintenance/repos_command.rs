//! `gitquarry repos` run as the real binary against a local bucket: a plan
//! writes nothing, `--apply` needs the plan's digest, and `purge` reaches
//! only soft-deleted repos and only with its explicit acknowledgement.

use gitquarry_core::app::AppContext;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_test_support::ctx;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

const PASSPHRASE: &str = "hunter2";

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

fn config(dir: &Path) -> PathBuf {
    config_on(dir, "redb")
}

fn config_on(dir: &Path, engine: &str) -> PathBuf {
    let config = dir.join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = {engine:?}\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n",
            dir.join("bucket").to_string_lossy()
        ),
    )
    .unwrap();
    config
}

fn repos(config: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .arg("repos")
        .args(args)
        .arg("--json")
        .env("GITQUARRY_CONFIG", config)
        // Quiet logs, so what stderr still carries is the command's own.
        .env("RUST_LOG", "error")
        .output()
        .unwrap()
}

fn json(out: &Output) -> Value {
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

/// Sorted: the command orders by uid, which is random.
fn names(list: &Value) -> Vec<&str> {
    let mut names: Vec<&str> = list["repos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    names
}

async fn bucket_with_three_repos() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let ctx = instance(dir.path()).await;
    for name in ["alice/a", "alice/b", "bob/c"] {
        gitquarry_core::domain::repo::create(&ctx, name, None, None, None, Visibility::Public)
            .await
            .unwrap()
            .unwrap();
    }
    drop(ctx);
    (dir, config)
}

#[tokio::test]
async fn archives_only_with_the_digest_of_the_plan() {
    let (_dir, config) = bucket_with_three_repos().await;

    let list = json(&repos(&config, &["list", "--namespace", "alice"]));
    assert_eq!(names(&list), ["alice/a", "alice/b"]);

    let planned = repos(&config, &["archive", "--name", "alice/*"]);
    let plan = json(&planned);
    assert_eq!(plan["applied"], false);
    let digest = plan["plan_digest"].as_str().unwrap().to_string();
    // `repos` runs with RUST_LOG=error, which would hide it if it were logged.
    assert!(String::from_utf8_lossy(&planned.stderr).contains(&format!("--apply --plan-digest {digest}")));
    assert_eq!(plan["items"].as_array().unwrap().len(), 2);
    let unchanged = json(&repos(&config, &["list", "--archived"]));
    assert!(names(&unchanged).is_empty());

    assert!(
        !repos(&config, &["archive", "--name", "alice/*", "--apply"])
            .status
            .success()
    );
    let wrong = repos(
        &config,
        &[
            "archive",
            "--name",
            "alice/*",
            "--apply",
            "--plan-digest",
            &"0".repeat(64),
        ],
    );
    assert!(!wrong.status.success());
    assert!(names(&json(&repos(&config, &["list", "--archived"]))).is_empty());

    let done = json(&repos(
        &config,
        &["archive", "--name", "alice/*", "--apply", "--plan-digest", &digest],
    ));
    assert_eq!(done["results"].as_array().unwrap().len(), 2);
    assert_eq!(
        names(&json(&repos(&config, &["list", "--archived"]))),
        ["alice/a", "alice/b"]
    );
}

#[tokio::test]
async fn purge_reaches_only_soft_deleted_repos_and_needs_its_acknowledgement() {
    let (_dir, config) = bucket_with_three_repos().await;

    let plan = json(&repos(&config, &["delete", "--name", "bob/c"]));
    let digest = plan["plan_digest"].as_str().unwrap();
    json(&repos(
        &config,
        &["delete", "--name", "bob/c", "--apply", "--plan-digest", digest],
    ));

    // A selector naming a live repo still matches nothing live.
    let live_only = json(&repos(&config, &["purge", "--name", "alice/*"]));
    assert!(names(&live_only).is_empty());
    assert!(!repos(&config, &["purge", "--not-deleted"]).status.success());

    // Deleted a moment ago: still inside its grace window.
    assert!(names(&json(&repos(&config, &["purge"]))).is_empty());
    assert!(!repos(&config, &["archive", "--ignore-grace"]).status.success());
    let plan = json(&repos(&config, &["purge", "--ignore-grace"]));
    assert_eq!(names(&plan), ["bob/c"]);
    let digest = plan["plan_digest"].as_str().unwrap();

    let no_ack = repos(
        &config,
        &["purge", "--ignore-grace", "--apply", "--plan-digest", digest],
    );
    assert!(!no_ack.status.success());
    let no_digest = repos(&config, &["purge", "--ignore-grace", "--apply", "--i-understand-purge"]);
    assert!(!no_digest.status.success());
    let wrong = repos(
        &config,
        &[
            "purge",
            "--ignore-grace",
            "--apply",
            "--plan-digest",
            &"0".repeat(64),
            "--i-understand-purge",
        ],
    );
    assert!(!wrong.status.success());
    // The plan without --ignore-grace is a different (empty) one.
    let graced = repos(
        &config,
        &["purge", "--apply", "--plan-digest", digest, "--i-understand-purge"],
    );
    assert!(!graced.status.success());
    assert_eq!(names(&json(&repos(&config, &["list", "--deleted"]))), ["bob/c"]);

    let done = json(&repos(
        &config,
        &[
            "purge",
            "--ignore-grace",
            "--apply",
            "--plan-digest",
            digest,
            "--i-understand-purge",
        ],
    ));
    assert_eq!(done["results"][0]["result"], "purged");
    assert_eq!(names(&json(&repos(&config, &["list"]))), ["alice/a", "alice/b"]);
}

/// The Files driver, because its delete reports a key whose lock it can't
/// take as unconfirmed, which is how a wipe that only half lands looks.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_purge_is_audited_with_its_plan_and_error() {
    use gitquarry_core::domain::repo;
    use gitquarry_core::storage;
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let config = config_on(dir.path(), "files");
    let bucket = dir.path().join("bucket");
    let backend = gitquarry_test_support::files_backend(&bucket);
    let cipher = Arc::new(
        bootstrap::get_or_create_cipher(backend.as_ref(), PASSPHRASE)
            .await
            .unwrap(),
    );
    let ctx = AppContext {
        backend,
        cipher,
        ..ctx(dir.path())
    };
    let resolved = repo::create(&ctx, "bob/c", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let stuck = format!("repos/{}/objects/pack/stuck.pack", resolved.uid.as_str());
    let _ = ctx.backend().put_cas(&stuck, b"pack".to_vec(), None).await.unwrap();
    let lock = bucket.join(format!("{stuck}.s3dblock"));
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o400)).unwrap();
    soft_delete_past_grace(&ctx, &resolved).await;

    let plan = json(&repos(&config, &["purge"]));
    let digest = plan["plan_digest"].as_str().unwrap();
    let failed = repos(
        &config,
        &["purge", "--apply", "--plan-digest", digest, "--i-understand-purge"],
    );
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(!failed.status.success());
    let report: Value = serde_json::from_slice(&failed.stdout).unwrap();
    assert_eq!(report["results"][0]["result"], "failed");

    let audit = storage::audit::list_recent_for(&ctx.backend, &ctx.cipher, "bob/c")
        .await
        .unwrap();
    let entry = |action: &str| {
        audit
            .iter()
            .find(|e| e.action == action)
            .and_then(|e| e.detail.clone())
            .unwrap_or_else(|| panic!("no {action} entry in {audit:?}"))
    };
    assert!(entry("repo.purge.start").contains(&format!("plan={digest}")));
    let failure = entry("repo.purge.failed");
    assert!(failure.contains(&format!("plan={digest}")), "{failure}");
    assert!(failure.contains("error="), "{failure}");

    // Still listed as deleted, so planning again finds and finishes it.
    let plan = json(&repos(&config, &["purge"]));
    assert_eq!(names(&plan), ["bob/c"]);
    let digest = plan["plan_digest"].as_str().unwrap();
    let done = json(&repos(
        &config,
        &["purge", "--apply", "--plan-digest", digest, "--i-understand-purge"],
    ));
    assert_eq!(done["results"][0]["result"], "purged");
}

/// `repo::delete` always stamps now; past the grace window is only
/// reachable by writing the stamp back.
async fn soft_delete_past_grace(ctx: &AppContext, resolved: &gitquarry_core::app::ResolvedRepo) {
    use gitquarry_core::domain::repo;
    use gitquarry_core::storage::{self, entities::RepoConfig};

    repo::delete(ctx, resolved, "").await.unwrap();
    let (current, etag) = resolved.remote.get_repo_config().await.unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let backdated = RepoConfig {
        deleted_at: Some(now - repo::DELETE_GRACE_SECS - 100),
        ..current
    };
    let _ = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &backdated,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn purge_takes_repos_past_their_grace_and_refuses_more_than_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let ctx = instance(dir.path()).await;
    for i in 0..=gitquarry_core::domain::repo_batch::MAX_BATCH_ITEMS {
        let resolved =
            gitquarry_core::domain::repo::create(&ctx, &format!("old/r{i}"), None, None, None, Visibility::Public)
                .await
                .unwrap()
                .unwrap();
        soft_delete_past_grace(&ctx, &resolved).await;
    }
    let recent = gitquarry_core::domain::repo::create(&ctx, "new/r", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    gitquarry_core::domain::repo::delete(&ctx, &recent, "new/r")
        .await
        .unwrap();
    drop((recent, ctx));

    let over = repos(&config, &["purge"]);
    assert!(!over.status.success());
    assert!(String::from_utf8_lossy(&over.stderr).contains("narrow the selector"));
    let plan = json(&repos(&config, &["purge", "--name", "old/r1?"]));
    assert_eq!(names(&plan).len(), 10);
    assert!(names(&json(&repos(&config, &["purge", "--namespace", "new"]))).is_empty());
}

#[tokio::test]
async fn selectors_take_only_minted_uids() {
    let (_dir, config) = bucket_with_three_repos().await;
    let list = json(&repos(&config, &["list", "--name", "bob/c"]));
    let uid = list["repos"][0]["uid"].as_str().unwrap().to_string();

    assert_eq!(names(&json(&repos(&config, &["list", "--uid", &uid]))), ["bob/c"]);
    for bad in [
        String::new(),
        format!(" {uid}"),
        uid.to_uppercase(),
        format!("{uid}/.."),
        "../x".to_string(),
    ] {
        let out = repos(&config, &["list", "--uid", &bad]);
        assert!(!out.status.success(), "--uid {bad:?} was accepted");
    }
    for bad in ["user:", "user:../x", "group:abc", &format!("user:{uid}/x")] {
        let out = repos(&config, &["list", "--owner", bad]);
        assert!(!out.status.success(), "--owner {bad:?} was accepted");
    }
    assert!(
        repos(&config, &["list", "--owner", &format!("user:{uid}")])
            .status
            .success()
    );
}

#[tokio::test]
async fn a_purge_digest_confirms_only_the_bucket_it_was_planned_on() {
    let (dir, _config) = bucket_with_three_repos().await;
    let ctx = instance(dir.path()).await;
    let resolved = ctx.resolve_repo("bob/c").await.unwrap().unwrap();
    soft_delete_past_grace(&ctx, &resolved).await;
    drop((resolved, ctx));
    // A byte-for-byte copy: same uids, same etags, same key.
    let copy = dir.path().join("copy");
    std::fs::create_dir(&copy).unwrap();
    for entry in std::fs::read_dir(dir.path().join("bucket")).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), copy.join(entry.file_name())).unwrap();
    }
    let config = dir.path().join("two.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"redb\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n\n\
             [buckets.copy]\ndriver = \"local\"\nengine = \"redb\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n",
            dir.path().join("bucket").to_string_lossy(),
            copy.to_string_lossy()
        ),
    )
    .unwrap();

    let plan = json(&repos(&config, &["purge", "--bucket", "main"]));
    let digest = plan["plan_digest"].as_str().unwrap();
    let other = repos(
        &config,
        &[
            "purge",
            "--bucket",
            "copy",
            "--apply",
            "--plan-digest",
            digest,
            "--i-understand-purge",
        ],
    );
    assert!(!other.status.success());
    assert!(String::from_utf8_lossy(&other.stderr).contains("changed since the plan"));
    assert_eq!(
        names(&json(&repos(&config, &["list", "--deleted", "--bucket", "copy"]))),
        ["bob/c"]
    );
}

#[tokio::test]
async fn usage_reports_owner_totals_against_their_quota_and_the_largest_repos() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let ctx = instance(dir.path()).await;
    let alice = gitquarry_test_support::account(&ctx, "alice", None).await;
    let _ =
        gitquarry_core::auth::domain::user::set_storage_quota(&ctx, "alice", Some(1000), gitquarry_i18n::Locale::En)
            .await
            .unwrap();
    let owner = gitquarry_core::storage::entities::OwnerRef::User(alice.uid.clone());
    for (name, owner, bytes) in [
        ("alice/big", Some(owner.clone()), 600),
        ("alice/small", Some(owner), 100),
        ("bob/free", None, 5),
    ] {
        let repo = gitquarry_core::domain::repo::create(&ctx, name, None, owner, None, Visibility::Public)
            .await
            .unwrap()
            .unwrap();
        gitquarry_core::storage::settings::bump_pack_bytes(ctx.backend().as_ref(), &ctx.cipher, &repo.uid, bytes).await;
    }
    drop(ctx);

    let report = json(&repos(&config, &["list", "--usage", "--top", "2"]));
    let owners = report["owners"].as_array().unwrap();
    let alice = owners
        .iter()
        .find(|o| o["owner"].as_str().unwrap().starts_with("user:"))
        .unwrap();
    assert_eq!(alice["repos"], 2);
    assert_eq!(alice["used_bytes"], 700);
    assert_eq!(alice["quota_bytes"], 1000);
    assert_eq!(alice["percent"], 70);
    let free = owners.iter().find(|o| o["owner"] == "-").unwrap();
    assert!(free["used_bytes"].is_null() && free["quota_bytes"].is_null());
    let top: Vec<&str> = report["top"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    assert_eq!(top, ["alice/big", "alice/small"]);

    let narrowed = json(&repos(&config, &["list", "--usage", "--name", "bob/*"]));
    assert_eq!(narrowed["owners"].as_array().unwrap().len(), 1);
    assert!(!repos(&config, &["archive", "--usage"]).status.success());
    assert!(!repos(&config, &["list", "--top", "3"]).status.success());
}

#[tokio::test]
async fn reconcile_usage_reports_drift_and_corrects_it_only_with_apply() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let ctx = instance(dir.path()).await;
    let mut uids = Vec::new();
    for (name, lfs_objects, recorded) in [
        ("alice/drifted", vec![b"abc".to_vec(), vec![7u8; 5000]], 99_999),
        ("alice/empty-object", vec![Vec::new()], 0),
        ("alice/clean", vec![b"xy".to_vec()], 2),
        ("alice/purging", vec![b"zzzz".to_vec()], 500),
    ] {
        let repo = gitquarry_core::domain::repo::create(&ctx, name, None, None, None, Visibility::Public)
            .await
            .unwrap()
            .unwrap();
        for (i, body) in lfs_objects.iter().enumerate() {
            let file = dir.path().join("object");
            std::fs::write(&file, body).unwrap();
            repo.remote
                .upload_lfs_object(&format!("{i:064x}"), &file)
                .await
                .unwrap();
        }
        gitquarry_core::storage::settings::bump_lfs_bytes(ctx.backend().as_ref(), &ctx.cipher, &repo.uid, recorded)
            .await;
        uids.push(repo.uid);
    }
    let backend = ctx.backend();
    let (mut purging, etag) =
        gitquarry_core::storage::settings::get_repo_config(backend.as_ref(), uids[3].as_str(), &ctx.cipher)
            .await
            .unwrap();
    purging.deleted_at = Some(1);
    purging.purge_started_at = Some(2);
    let _ = gitquarry_core::storage::settings::put_repo_config(
        backend.as_ref(),
        uids[3].as_str(),
        &purging,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
    drop(backend);
    drop(ctx);

    let row = |report: &Value, name: &str| {
        report["repos"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == name)
            .unwrap()
            .clone()
    };
    let plan = json(&repos(&config, &["reconcile-usage"]));
    assert_eq!(plan["applied"], false);
    let drifted = row(&plan, "alice/drifted");
    assert_eq!(drifted["recorded_bytes"], 99_999);
    assert_eq!(drifted["actual_bytes"], 5003);
    assert_eq!(drifted["delta_bytes"], 5003 - 99_999);
    assert_eq!(drifted["state"], "drifted");
    assert_eq!(row(&plan, "alice/empty-object")["state"], "in_sync");
    assert_eq!(row(&plan, "alice/clean")["state"], "in_sync");
    assert_eq!(row(&plan, "alice/purging")["state"], "purging");
    assert_eq!(
        row(&json(&repos(&config, &["reconcile-usage"])), "alice/drifted")["recorded_bytes"],
        99_999
    );

    assert!(
        !repos(&config, &["reconcile-usage", "--apply", "--plan-digest", "00"])
            .status
            .success()
    );
    let done = json(&repos(&config, &["reconcile-usage", "--apply", "--name", "alice/*"]));
    assert_eq!(row(&done, "alice/drifted")["state"], "corrected");
    assert_eq!(row(&done, "alice/purging")["state"], "purging");

    let after = json(&repos(&config, &["reconcile-usage"]));
    assert_eq!(row(&after, "alice/drifted")["recorded_bytes"], 5003);
    assert_eq!(row(&after, "alice/drifted")["state"], "in_sync");
    assert_eq!(row(&after, "alice/purging")["recorded_bytes"], 500);

    let ctx = instance(dir.path()).await;
    let audit = gitquarry_core::storage::audit::list_recent(&ctx.backend(), &ctx.cipher)
        .await
        .unwrap();
    assert_eq!(audit.iter().filter(|e| e.action == "repo.reconcile_usage").count(), 1);
}

/// What `username` was given on the repo called `repo` itself.
async fn granted(dir: &Path, username: &str, repo: &str) -> Option<gitquarry_core::auth::entities::Permission> {
    let ctx = instance(dir).await;
    let uid = ctx
        .resolve_repo(repo)
        .await
        .unwrap()
        .expect("a repo is called that")
        .uid;
    let (user, _etag) = gitquarry_core::auth::access::get_user(ctx.backend.as_ref(), &ctx.cipher, username)
        .await
        .unwrap();
    user.unwrap().repos.get(&uid).copied()
}

#[tokio::test]
async fn grants_are_given_revoked_and_dropped_by_a_move_through_a_plan() {
    use gitquarry_core::auth::entities::Permission;
    let (dir, config) = bucket_with_three_repos().await;
    {
        let ctx = instance(dir.path()).await;
        for name in ["rita", "dest"] {
            gitquarry_test_support::account(&ctx, name, None).await;
        }
    }
    let apply = |mut args: Vec<&str>| {
        let digest = json(&repos(&config, &args))["plan_digest"]
            .as_str()
            .unwrap()
            .to_string();
        args.extend(["--apply", "--plan-digest"]);
        let mut args: Vec<String> = args.into_iter().map(str::to_string).collect();
        args.push(digest);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        json(&repos(&config, &args))
    };

    for refused in [
        &["grant", "rita"][..],
        &["grant", "rita", "admin"],
        &["revoke", "rita", "developer"],
        &["archive", "--drop-grants"],
        &["grant", "nobody", "developer"],
    ] {
        assert!(!repos(&config, refused).status.success(), "{refused:?}");
    }

    let plan = json(&repos(&config, &["grant", "rita", "developer", "--namespace", "alice"]));
    assert_eq!(plan["action"], "grant");
    assert_eq!(plan["items"].as_array().unwrap().len(), 2);
    assert_eq!(granted(dir.path(), "rita", "alice/a").await, None, "a plan wrote");
    let done = apply(vec!["grant", "rita", "developer", "--namespace", "alice"]);
    assert_eq!(done["results"][0]["result"], "applied");
    assert_eq!(
        granted(dir.path(), "rita", "alice/a").await,
        Some(Permission::Developer)
    );
    assert_eq!(granted(dir.path(), "rita", "bob/c").await, None);

    apply(vec!["revoke", "rita", "--name", "alice/b"]);
    assert_eq!(granted(dir.path(), "rita", "alice/b").await, None);
    assert_eq!(
        granted(dir.path(), "rita", "alice/a").await,
        Some(Permission::Developer)
    );

    let plan = json(&repos(&config, &["move", "dest", "--drop-grants", "--name", "alice/a"]));
    assert_eq!(plan["items"][0]["drops_grants_of"], serde_json::json!(["rita"]));
    apply(vec!["move", "dest", "--drop-grants", "--name", "alice/a"]);
    assert_eq!(granted(dir.path(), "rita", "dest/a").await, None);
}

//! `gitquarry fsck` run as the real binary against a local bucket, so what is
//! checked is what an operator gets: which objects `--apply` deletes and
//! which it must leave alone.

use gitquarry_core::app::AppContext;
use gitquarry_core::backup::replica_mark;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::domain::repo;
use gitquarry_core::lease;
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::remote::{AssetMeta, ReleaseMeta, Remote, TrashCause};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Cas, list_all_keys, put_json, settings};
use gitquarry_i18n::Locale;
use gitquarry_test_support::undeletable::Undeletable;
use gitquarry_test_support::{account, backend, ctx};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

const KNOWN: [&str; 5] = [
    "repos/a/refs.json",
    "repos/a/packs.json",
    "repos/a/.conf/config.json",
    "repos/a/objects/pack/pack-abc123.pack",
    "repos/a/objects/pack/pack-abc123.idx",
];
const MARKERS: [&str; 2] = ["repos/a/objects/", "repos/a/.conf/"];
const UNEXPECTED: [&str; 2] = ["repos/a/README.md", "repos/a/objects/pack/junk.txt"];

async fn present(bucket: &Path) -> Vec<String> {
    let b = backend(bucket);
    let mut keys = Vec::with_capacity(KNOWN.len() + MARKERS.len() + UNEXPECTED.len());
    for key in KNOWN.iter().chain(&MARKERS).chain(&UNEXPECTED) {
        // An existing key always carries an etag, even a zero-byte placeholder.
        if b.get(key).await.unwrap().1.is_some() {
            keys.push(key.to_string());
        }
    }
    keys
}

/// Runs the binary and returns whether it succeeded and what it printed,
/// stdout then stderr.
fn run_fsck(config: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .arg("fsck")
        .args(args)
        .env("GITQUARRY_CONFIG", config)
        .output()
        .unwrap();
    let printed = [out.stdout, out.stderr].concat();
    (out.status.success(), String::from_utf8_lossy(&printed).into_owned())
}

/// What a run that must succeed printed.
fn fsck(config: &Path, args: &[&str]) -> String {
    let (succeeded, out) = run_fsck(config, args);
    assert!(succeeded, "{out}");
    out
}

fn write_config(dir: &Path, bucket: &Path) -> std::path::PathBuf {
    let config = dir.join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"redb\"\nbucket = {:?}\npassphrase = \"hunter2\"\n",
            bucket.to_string_lossy()
        ),
    )
    .unwrap();
    config
}

/// The pack catalog is something gitquarry writes, so a repo holding it
/// beside its manifest and packs is clean, not "unexpected".
#[tokio::test]
async fn a_repo_with_only_known_objects_is_reported_clean() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    {
        let b = backend(&bucket);
        for key in KNOWN {
            let _ = b.put_cas(key, b"data".to_vec(), None).await.unwrap();
        }
    }
    let config = write_config(dir.path(), &bucket);

    let out = fsck(&config, &[]);
    assert!(out.contains("fsck clean"), "{out}");
}

/// What a repo holds besides its git data is just as much gitquarry's own, and
/// a warning on each of them would bury the object that isn't.
#[tokio::test]
async fn a_repo_in_full_use_is_reported_clean_and_a_stray_object_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let in_use = [
        "lfs/0123abcd",
        "lfs-locks/one.json",
        "lfs-lock-paths/YS5wc2Q.json",
        "releases/v1.0.0/assets/tool.tar.gz",
        "merges/1.json",
        "merges/1/comments/c1.json",
        "merges/1/reviews/r1.json",
        "mirrors/m1.json",
        "mirrors/m1/mr-links/1.json",
        "publish-mirrors/p1.json",
        "publish-log/p1.json",
        "publish/p1/1/map/a7",
        "publish/p1/1/objects/pack/pack-abc123.pack",
        "publish/p1/1/objects/pack/pack-abc123.idx",
        "webhooks/w1.json",
        "webhook-deliveries/w1/d1.json",
        "webhook-queue/w1/d1.json",
        "search-index/index.json",
        "issues/1.json",
        "issues/1/comments/c1.json",
        "issue-index/state/state.json",
        "board/board.json",
        "milestones/1.json",
    ];
    {
        let b = backend(&bucket);
        let cipher = bootstrap::get_or_create_cipher(b.as_ref(), "hunter2").await.unwrap();
        for key in KNOWN {
            let _ = b.put_cas(key, b"data".to_vec(), None).await.unwrap();
        }
        for suffix in in_use {
            let key = format!("repos/a/{suffix}");
            let _ = b.put_cas(&key, b"data".to_vec(), None).await.unwrap();
        }
        // Real ones, since fsck reads which assets they list.
        let remote = Remote::new(b, "repos/a".to_string(), Arc::new(cipher));
        for tag in ["v1.0.0", "v0.9.0"] {
            let release = ReleaseMeta {
                tag: tag.to_string(),
                assets: vec![AssetMeta {
                    filename: "tool.tar.gz".to_string(),
                    size: 4,
                    sha256: "0".repeat(64),
                    uploaded_at: "2026-12-01T00:00:00Z".to_string(),
                    uploaded_by: "alice".to_string(),
                    signature: None,
                    signature_verified: false,
                    object: None,
                }],
                ..Default::default()
            };
            assert_eq!(remote.put_release(&release, None).await.unwrap(), Cas::Ok);
        }
        let cause = TrashCause {
            deleted_by: "alice",
            reason: "deleted by hand",
            origin: "web",
        };
        remote.trash_release("v0.9.0", cause).await.unwrap();
    }
    let config = write_config(dir.path(), &bucket);
    let out = fsck(&config, &[]);
    assert!(out.contains("fsck clean"), "{out}");

    let stray = ["repos/a/releases.txt", "repos/a/issuesx/1.json"];
    {
        let b = backend(&bucket);
        for key in stray {
            let _ = b.put_cas(key, b"data".to_vec(), None).await.unwrap();
        }
    }
    let out = fsck(&config, &[]);
    for key in stray {
        assert!(out.contains(&format!("- {key}")), "{out}");
    }
    assert_eq!(out.matches("  - repos/").count(), stray.len(), "{out}");
}

#[tokio::test]
async fn apply_deletes_only_folder_placeholders_and_never_unexpected_data() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    {
        // Dropped before the binary runs: redb holds an exclusive lock.
        let b = backend(&bucket);
        for key in KNOWN.iter().chain(&UNEXPECTED) {
            let _ = b.put_cas(key, b"data".to_vec(), None).await.unwrap();
        }
        for key in MARKERS {
            let _ = b.put_cas(key, Vec::new(), None).await.unwrap();
        }
    }
    let config = write_config(dir.path(), &bucket);

    let everything: Vec<String> = KNOWN
        .iter()
        .chain(&MARKERS)
        .chain(&UNEXPECTED)
        .map(|k| k.to_string())
        .collect();

    fsck(&config, &[]);
    assert_eq!(present(&bucket).await, everything, "a dry run deletes nothing");

    fsck(&config, &["--apply"]);
    let kept: Vec<String> = KNOWN.iter().chain(&UNEXPECTED).map(|k| k.to_string()).collect();
    assert_eq!(present(&bucket).await, kept);
}

/// Such a repo is served to nobody, so this is where an operator learns why
/// it vanished.
#[tokio::test]
async fn a_repo_without_its_config_is_reported_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let kept = ["repos/a/refs.json", "repos/a/packs.json"];
    {
        let b = backend(&bucket);
        for key in kept {
            let _ = b.put_cas(key, b"data".to_vec(), None).await.unwrap();
        }
    }
    let config = write_config(dir.path(), &bucket);

    for args in [&[][..], &["--apply"]] {
        let out = fsck(&config, args);
        assert!(!out.contains("fsck clean"), "{out}");
        assert!(out.contains("without a config.json"), "{out}");
        assert!(out.contains("repos/a"), "{out}");
    }
    assert_eq!(present(&bucket).await, kept);
}

/// [`present`] knows only its own keys, so the bucket is listed instead.
async fn listed(bucket: &Path) -> Vec<String> {
    list_all_keys(backend(bucket).as_ref(), "").await.unwrap()
}

#[tokio::test]
async fn a_repo_that_lost_its_refs_is_reported_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let uid = "0123456789abcdef0123456789abcdef";
    let kept = [
        format!("repos/{uid}/.conf/config.json"),
        format!("repos/{uid}/objects/pack/pack-abc123.idx"),
        format!("repos/{uid}/objects/pack/pack-abc123.pack"),
    ];
    {
        let b = backend(&bucket);
        for key in &kept {
            let _ = b.put_cas(key, b"data".to_vec(), None).await.unwrap();
        }
    }
    let config = write_config(dir.path(), &bucket);

    for args in [&[][..], &["--apply"]] {
        let out = fsck(&config, args);
        assert!(!out.contains("fsck clean"), "{out}");
        assert!(out.contains("without a refs.json"), "{out}");
        assert!(out.contains(uid), "{out}");
    }
    assert_eq!(listed(&bucket).await, kept);
}

#[tokio::test]
async fn half_a_pack_is_reported_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let halves = [
        "repos/a/objects/pack/pack-noidx.pack",
        "repos/a/objects/pack/pack-nopack.idx",
    ];
    {
        let b = backend(&bucket);
        for key in KNOWN.iter().chain(&halves) {
            let _ = b.put_cas(key, b"data".to_vec(), None).await.unwrap();
        }
    }
    let config = write_config(dir.path(), &bucket);

    for args in [&[][..], &["--apply"]] {
        let out = fsck(&config, args);
        for key in halves {
            assert!(out.contains(key), "{out}");
        }
        assert!(!out.contains("pack-abc123"), "{out}");
    }
    assert_eq!(listed(&bucket).await.len(), KNOWN.len() + halves.len());
}

/// A move that couldn't release the old name leaves it claimed, and only this
/// says so and frees it.
#[tokio::test]
async fn a_name_a_move_left_behind_is_reported_and_released_with_apply() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), &dir.path().join("bucket"));
    let uid = {
        // Dropped before the binary runs: redb holds an exclusive lock.
        let base = ctx(dir.path());
        let cipher = bootstrap::get_or_create_cipher(base.backend.as_ref(), "hunter2")
            .await
            .unwrap();
        let ctx = AppContext {
            backend: Undeletable::over(Arc::clone(&base.backend), ".conf/index/repo-name/"),
            cipher: Arc::new(cipher),
            ..base
        };
        let owner = || OwnerRef::User("some-uid".to_string().into());
        let created = repo::create(&ctx, "alice/proj", None, Some(owner()), None, Visibility::Private).await;
        let repo = created.unwrap().unwrap();
        repo::create(&ctx, "alice/other", None, Some(owner()), None, Visibility::Private)
            .await
            .unwrap()
            .unwrap();
        repo::rename(&ctx, &repo, "alice/proj", "bob/proj", owner(), None, Locale::En)
            .await
            .unwrap_err();
        repo.uid
    };

    for args in [&[][..], &["--apply"]] {
        let out = fsck(&config, args);
        assert!(!out.contains("fsck clean"), "{out}");
        assert!(out.contains(&format!("alice/proj: repo {uid}, now bob/proj")), "{out}");
        assert!(!out.contains("alice/other"), "{out}");
        assert_eq!(out.contains("1 former name(s) released"), !args.is_empty(), "{out}");
    }

    let out = fsck(&config, &[]);
    assert!(out.contains("fsck clean"), "{out}");
    let base = ctx(dir.path());
    let cipher = bootstrap::open_cipher(base.backend.as_ref(), "hunter2").await.unwrap();
    let ctx = AppContext {
        cipher: Arc::new(cipher),
        ..base
    };
    assert!(ctx.resolve_repo("bob/proj").await.unwrap().is_some());
    assert!(ctx.resolve_repo("alice/other").await.unwrap().is_some());
    let owner = OwnerRef::User("some-uid".to_string().into());
    let successor = repo::create(&ctx, "alice/proj", None, Some(owner), None, Visibility::Private).await;
    assert!(successor.unwrap().is_some());
}

/// Three repos moved from `alice` to `bob` in a bucket that keeps every
/// redirect: `gone` was purged since, `taken` lost its former name to a new
/// repo, and `live` is where its redirect leads.
async fn with_stale_redirects(dir: &Path) {
    let base = ctx(dir);
    let cipher = bootstrap::get_or_create_cipher(base.backend.as_ref(), "hunter2")
        .await
        .unwrap();
    let ctx = AppContext {
        backend: Undeletable::over(Arc::clone(&base.backend), ".conf/index/repo-redirect/"),
        cipher: Arc::new(cipher),
        ..base
    };
    let owner = || OwnerRef::User("some-uid".to_string().into());
    let create = async |name: &str| {
        repo::create(&ctx, name, None, Some(owner()), None, Visibility::Private)
            .await
            .unwrap()
            .unwrap()
    };
    for name in ["gone", "taken", "live"] {
        let (from, to) = (format!("alice/{name}"), format!("bob/{name}"));
        let moved = create(&from).await;
        repo::rename(&ctx, &moved, &from, &to, owner(), None, Locale::En)
            .await
            .unwrap()
            .unwrap();
        if name == "gone" {
            repo::delete(&ctx, &moved, &to).await.unwrap();
            repo::purge(&ctx, &moved, &to).await.unwrap();
        }
    }
    create("alice/taken").await;
}

/// The former names of [`with_stale_redirects`] that still have an entry.
async fn redirected(dir: &Path) -> Vec<&'static str> {
    let base = ctx(dir);
    let cipher = bootstrap::open_cipher(base.backend.as_ref(), "hunter2").await.unwrap();
    let mut found = Vec::new();
    for former in ["alice/gone", "alice/taken", "alice/live"] {
        let to: Option<Uid> = settings::repo_redirect(base.backend.as_ref(), &cipher, former)
            .await
            .unwrap();
        found.extend(to.map(|_| former));
    }
    found
}

#[tokio::test]
async fn redirects_that_ended_are_reported_and_removed_with_apply() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), &dir.path().join("bucket"));
    with_stale_redirects(dir.path()).await;

    let out = fsck(&config, &[]);
    assert!(out.contains("- alice/gone: "), "{out}");
    assert!(out.contains("- alice/taken: "), "{out}");
    assert!(!out.contains("alice/live"), "{out}");
    let all = ["alice/gone", "alice/taken", "alice/live"];
    assert_eq!(redirected(dir.path()).await, all, "a dry run removed one");

    let out = fsck(&config, &["--apply"]);
    assert!(out.contains("2 redirect(s) removed"), "{out}");
    assert_eq!(redirected(dir.path()).await, ["alice/live"]);
    let out = fsck(&config, &[]);
    assert!(out.contains("fsck clean"), "{out}");
}

#[tokio::test]
async fn redirects_that_ended_stay_in_a_replica() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), &dir.path().join("bucket"));
    with_stale_redirects(dir.path()).await;
    let _ = backend(&dir.path().join("bucket"))
        .put_cas(replica_mark::KEY, b"mark".to_vec(), None)
        .await
        .unwrap();

    let (succeeded, out) = run_fsck(&config, &["--apply"]);

    assert!(!succeeded, "{out}");
    assert!(out.contains(replica_mark::KEY), "{out}");
    assert_eq!(redirected(dir.path()).await.len(), 3);
}

/// The bucket under `dir`, with the key the binary opens it with.
async fn opened(dir: &Path) -> AppContext {
    let base = ctx(dir);
    let cipher = bootstrap::get_or_create_cipher(base.backend.as_ref(), "hunter2")
        .await
        .unwrap();
    AppContext {
        cipher: Arc::new(cipher),
        ..base
    }
}

/// What a move from `former` to `bob/proj` leaves when another repo takes that
/// name meanwhile and the move can't be undone: the two repos, the stranded one
/// first.
async fn with_a_stranded_repo(ctx: &AppContext, former: &str) -> [Uid; 2] {
    let bob = Some(OwnerRef::User(account(ctx, "bob", None).await.uid));
    let backend = ctx.backend.as_ref();
    let mut uids = Vec::new();
    for name in [former, "bob/proj"] {
        let created = repo::create(ctx, name, None, bob.clone(), None, Visibility::Private).await;
        uids.push(created.unwrap().unwrap().uid);
    }
    let [stranded, other] = <[Uid; 2]>::try_from(uids).unwrap();
    let (mut config, etag) = settings::get_repo_config(backend, stranded.as_str(), &ctx.cipher)
        .await
        .unwrap();
    config.full_name = "bob/proj".to_string();
    config.display_name = Some("Proj of Bob".to_string());
    let _ = settings::put_repo_config(backend, stranded.as_str(), &config, etag.as_deref(), &ctx.cipher)
        .await
        .unwrap();
    [stranded, other]
}

#[tokio::test]
async fn a_repo_that_opens_under_no_name_is_put_back_with_apply() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), &dir.path().join("bucket"));
    let (alice, stranded, other) = {
        // Dropped before the binary runs: redb holds an exclusive lock.
        let ctx = opened(dir.path()).await;
        let alice = OwnerRef::User(account(&ctx, "alice", None).await.uid);
        let [stranded, other] = with_a_stranded_repo(&ctx, "alice/proj").await;
        assert!(ctx.resolve_repo("alice/proj").await.unwrap().is_none());
        (alice, stranded, other)
    };

    for args in [&[][..], &["--apply"]] {
        let out = fsck(&config, args);
        assert!(
            out.contains(&format!("alice/proj: repo {stranded}, calls itself bob/proj")),
            "{out}"
        );
        assert_eq!(out.contains("1 repo(s) put back"), !args.is_empty(), "{out}");
    }

    let out = fsck(&config, &[]);
    assert!(out.contains("fsck clean"), "{out}");
    let ctx = opened(dir.path()).await;
    let back = ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
    assert_eq!(back.uid, stranded);
    assert_eq!(ctx.resolve_repo("bob/proj").await.unwrap().unwrap().uid, other);
    let (stored, _etag) = back.remote.get_repo_config().await.unwrap();
    assert_eq!((stored.owner.as_ref(), stored.display_name), (Some(&alice), None));
    let owned = settings::list_owned_repo_uids(ctx.backend.as_ref(), &alice).await;
    assert_eq!(owned.unwrap(), [stranded]);
}

/// Whoever makes that namespace next would own the repo.
#[tokio::test]
async fn a_repo_whose_former_namespace_is_gone_is_not_put_back() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), &dir.path().join("bucket"));
    {
        let ctx = opened(dir.path()).await;
        with_a_stranded_repo(&ctx, "nobody/proj").await;
    }

    let (succeeded, out) = run_fsck(&config, &["--apply"]);

    assert!(!succeeded, "{out}");
    assert!(out.contains("no user or group has that namespace"), "{out}");
    let ctx = opened(dir.path()).await;
    assert!(ctx.resolve_repo("nobody/proj").await.unwrap().is_none());
}

/// Leases on the mirrors of three repos: of a purged one, of one that exists,
/// and one of a purged repo that a server still holds.
async fn with_mirror_leases(ctx: &AppContext) -> [Uid; 3] {
    let live = repo::create(ctx, "alice/live", None, None, None, Visibility::Private).await;
    let uids = [Uid::new(), live.unwrap().unwrap().uid, Uid::new()];
    for uid in &uids {
        let record = serde_json::json!({
            "holder_id": "a server",
            "acquired_at_ms": 0,
            "renewed_at_ms": if *uid == uids[2] { u64::MAX } else { 0 },
            "ttl_ms": 1,
        });
        let _ = put_json(ctx.backend.as_ref(), &lease_key(uid), &record, None, &ctx.cipher)
            .await
            .unwrap();
    }
    uids
}

fn lease_key(uid: &Uid) -> String {
    format!("{}/mirror-sync/{uid}/WRITER-LEASE.json", lease::PREFIX)
}

#[tokio::test]
async fn an_expired_lease_of_a_purged_repo_is_removed_with_apply() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), &dir.path().join("bucket"));
    let [purged, live, held] = with_mirror_leases(&opened(dir.path()).await).await;
    let before = listed(&dir.path().join("bucket")).await;

    let out = fsck(&config, &[]);
    assert!(out.contains(&format!("- repo {purged}")), "{out}");
    assert!(!out.contains(live.as_str()) && !out.contains(held.as_str()), "{out}");
    assert_eq!(listed(&dir.path().join("bucket")).await, before);

    let out = fsck(&config, &["--apply"]);
    assert!(out.contains("1 lease(s) removed"), "{out}");
    let mut kept = before;
    kept.retain(|key| *key != lease_key(&purged));
    assert_eq!(listed(&dir.path().join("bucket")).await, kept);
}

#[tokio::test]
async fn a_replica_keeps_its_leases_and_its_stranded_repos() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), &dir.path().join("bucket"));
    {
        let ctx = opened(dir.path()).await;
        account(&ctx, "alice", None).await;
        with_mirror_leases(&ctx).await;
        with_a_stranded_repo(&ctx, "alice/proj").await;
        let _ = ctx
            .backend
            .put_cas(replica_mark::KEY, b"mark".to_vec(), None)
            .await
            .unwrap();
    }
    let before = listed(&dir.path().join("bucket")).await;

    let (succeeded, out) = run_fsck(&config, &["--apply"]);

    assert!(!succeeded, "{out}");
    assert!(
        out.contains("no lease is removed") && out.contains("no repo is put back"),
        "{out}"
    );
    assert_eq!(listed(&dir.path().join("bucket")).await, before);
    let ctx = opened(dir.path()).await;
    assert!(ctx.resolve_repo("alice/proj").await.unwrap().is_none());
}

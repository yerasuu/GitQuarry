use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::release::*;
use gitquarry_core::domain::repo::{TagHasRelease, delete_tag};
use gitquarry_core::storage::remote::{Manifest, ReleaseMeta, Remote};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_test_support::ctx;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use s3db::{CacheConfig, CachedBackend};
use std::sync::Arc;

async fn test_resolved(ctx: &AppContext) -> ResolvedRepo {
    let uid = Uid::from("team/proj".to_string());
    gitquarry_test_support::repo_config(ctx.backend().as_ref(), &ctx.cipher, &uid, "team/proj").await;
    ResolvedRepo {
        uid,
        remote: Remote::new(ctx.backend(), "repos/team/proj".to_string(), Arc::clone(&ctx.cipher)),
    }
}

async fn put_tag(resolved: &ResolvedRepo, tag: &str) {
    let mut manifest = Manifest::default();
    manifest.refs.insert(format!("refs/tags/{tag}"), "a".repeat(40));
    let _ = resolved.remote.put_manifest(&manifest, None).await.unwrap();
}

#[tokio::test]
async fn create_rejects_a_nonexistent_tag() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let resolved = test_resolved(&ctx).await;
    assert!(
        create(
            &ctx,
            &resolved,
            "v1.0",
            "First",
            "notes",
            false,
            false,
            "alice",
            gitquarry_i18n::Locale::Es
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn create_then_get_roundtrips_and_conflicts_on_a_second_create() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let resolved = test_resolved(&ctx).await;
    put_tag(&resolved, "v1.0").await;
    assert_eq!(
        create(
            &ctx,
            &resolved,
            "v1.0",
            "First",
            "notes",
            false,
            false,
            "alice",
            gitquarry_i18n::Locale::Es
        )
        .await
        .unwrap(),
        Cas::Ok
    );
    let (release, etag) = resolved.remote.get_release("v1.0").await.unwrap();
    assert!(etag.is_some());
    assert_eq!(release.title, "First");
    assert_eq!(release.created_by, "alice");

    assert_eq!(
        create(
            &ctx,
            &resolved,
            "v1.0",
            "Dup",
            "notes",
            false,
            false,
            "bob",
            gitquarry_i18n::Locale::Es
        )
        .await
        .unwrap(),
        Cas::Conflict
    );
}

#[tokio::test]
async fn edit_requires_an_existing_release() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let resolved = test_resolved(&ctx).await;
    assert!(
        edit(
            &resolved,
            "v1.0",
            "New title",
            "new notes",
            false,
            false,
            gitquarry_i18n::Locale::Es
        )
        .await
        .is_err()
    );

    put_tag(&resolved, "v1.0").await;
    let _ = create(
        &ctx,
        &resolved,
        "v1.0",
        "First",
        "notes",
        false,
        false,
        "alice",
        gitquarry_i18n::Locale::Es,
    )
    .await
    .unwrap();
    assert_eq!(
        edit(
            &resolved,
            "v1.0",
            "New title",
            "new notes",
            false,
            false,
            gitquarry_i18n::Locale::Es
        )
        .await
        .unwrap(),
        Cas::Ok
    );
    let (release, _etag) = resolved.remote.get_release("v1.0").await.unwrap();
    assert_eq!(release.title, "New title");
}

#[tokio::test]
async fn create_and_edit_roundtrip_the_prerelease_flag() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let resolved = test_resolved(&ctx).await;
    put_tag(&resolved, "v1.0").await;
    let _ = create(
        &ctx,
        &resolved,
        "v1.0",
        "First",
        "notes",
        true,
        false,
        "alice",
        gitquarry_i18n::Locale::Es,
    )
    .await
    .unwrap();
    let (release, _etag) = resolved.remote.get_release("v1.0").await.unwrap();
    assert!(release.is_prerelease);

    let _ = edit(
        &resolved,
        "v1.0",
        "First",
        "notes",
        false,
        false,
        gitquarry_i18n::Locale::Es,
    )
    .await
    .unwrap();
    let (release, _etag) = resolved.remote.get_release("v1.0").await.unwrap();
    assert!(!release.is_prerelease);
}

#[tokio::test]
async fn updated_at_moves_on_a_change_and_not_on_a_save_that_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let resolved = test_resolved(&ctx).await;
    put_tag(&resolved, "v1.0").await;
    let locale = gitquarry_i18n::Locale::Es;
    let _ = create(&ctx, &resolved, "v1.0", "First", "notes", false, false, "alice", locale)
        .await
        .unwrap();
    let (mut release, etag) = resolved.remote.get_release("v1.0").await.unwrap();
    assert!(release.updated_at.is_some_and(|t| t > 1));

    release.updated_at = Some(1);
    let written = resolved.remote.put_release(&release, etag.as_deref()).await.unwrap();
    assert_eq!(written, Cas::Ok);
    let _ = edit(&resolved, "v1.0", "First", "notes", false, false, locale)
        .await
        .unwrap();
    assert_eq!(resolved.remote.get_release("v1.0").await.unwrap().0.updated_at, Some(1));

    let _ = edit(&resolved, "v1.0", "Second", "notes", false, false, locale)
        .await
        .unwrap();
    let release = resolved.remote.get_release("v1.0").await.unwrap().0;
    assert!(release.updated_at.is_some_and(|t| t > 1));
}

#[tokio::test]
async fn add_asset_then_remove_asset_roundtrips() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let resolved = test_resolved(&ctx).await;
    put_tag(&resolved, "v1.0").await;
    let _ = create(
        &ctx,
        &resolved,
        "v1.0",
        "First",
        "notes",
        false,
        false,
        "alice",
        gitquarry_i18n::Locale::Es,
    )
    .await
    .unwrap();

    let src_dir = tempfile::tempdir().unwrap();
    let asset_path = src_dir.path().join("a.bin");
    tokio::fs::write(&asset_path, b"hello").await.unwrap();

    assert_eq!(
        add_asset(
            &ctx,
            &resolved,
            NewAsset {
                tag: "v1.0",
                filename: "a.bin",
                source: &asset_path,
                size: 5,
                sha256: "deadbeef",
                uploaded_by: "alice",
                signature: None,
                locale: gitquarry_i18n::Locale::Es
            }
        )
        .await
        .unwrap(),
        Cas::Ok
    );
    let (release, _etag) = resolved.remote.get_release("v1.0").await.unwrap();
    assert_eq!(release.assets.len(), 1);
    assert_eq!(release.assets[0].filename, "a.bin");

    assert!(
        add_asset(
            &ctx,
            &resolved,
            NewAsset {
                tag: "v1.0",
                filename: "a.bin",
                source: &asset_path,
                size: 5,
                sha256: "deadbeef",
                uploaded_by: "alice",
                signature: None,
                locale: gitquarry_i18n::Locale::Es
            }
        )
        .await
        .is_err()
    );

    assert_eq!(
        remove_asset(&resolved, "v1.0", "a.bin", gitquarry_i18n::Locale::Es)
            .await
            .unwrap(),
        Cas::Ok
    );
    let (release, _etag) = resolved.remote.get_release("v1.0").await.unwrap();
    assert!(release.assets.is_empty());
    assert!(
        remove_asset(&resolved, "v1.0", "a.bin", gitquarry_i18n::Locale::Es)
            .await
            .is_err()
    );
}

/// Both uploads pass the duplicate check before either CAS lands; whichever
/// wins, the bytes served must be the ones its own metadata describes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_uploads_of_one_filename_never_pair_bytes_with_the_other_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let resolved = test_resolved(&ctx).await;
    let src_dir = tempfile::tempdir().unwrap();
    let path_a = src_dir.path().join("a");
    let path_b = src_dir.path().join("b");
    tokio::fs::write(&path_a, b"bytes of upload a").await.unwrap();
    tokio::fs::write(&path_b, b"bytes of upload b").await.unwrap();

    let mut manifest = Manifest::default();
    for round in 0..8 {
        manifest.refs.insert(format!("refs/tags/v{round}"), "a".repeat(40));
    }
    let _ = resolved.remote.put_manifest(&manifest, None).await.unwrap();

    for round in 0..8 {
        let tag = format!("v{round}");
        let _ = create(
            &ctx,
            &resolved,
            &tag,
            "t",
            "",
            false,
            false,
            "alice",
            gitquarry_i18n::Locale::Es,
        )
        .await
        .unwrap();
        let upload = |source: &'static str, sha256: &'static str| {
            let source = src_dir.path().join(source);
            let (ctx, resolved, tag) = (&ctx, &resolved, &tag);
            async move {
                add_asset(
                    ctx,
                    resolved,
                    NewAsset {
                        tag,
                        filename: "app.bin",
                        source: &source,
                        size: 17,
                        sha256,
                        uploaded_by: "alice",
                        signature: None,
                        locale: gitquarry_i18n::Locale::Es,
                    },
                )
                .await
            }
        };
        let (a, b) = tokio::join!(upload("a", "a"), upload("b", "b"));
        assert!(
            matches!(a, Ok(Cas::Ok)) || matches!(b, Ok(Cas::Ok)),
            "neither upload landed: {a:?} / {b:?}"
        );

        let (release, _etag) = resolved.remote.get_release(&tag).await.unwrap();
        assert_eq!(release.assets.len(), 1);
        let asset = &release.assets[0];
        let dest = src_dir.path().join(format!("out-{round}"));
        resolved
            .remote
            .download_asset(&tag, asset.object_name(), &dest)
            .await
            .unwrap();
        let expected = format!("bytes of upload {}", asset.sha256);
        assert_eq!(tokio::fs::read(&dest).await.unwrap(), expected.as_bytes());
    }
}

#[tokio::test]
async fn delete_removes_the_release_and_its_assets() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let resolved = test_resolved(&ctx).await;
    put_tag(&resolved, "v1.0").await;
    let _ = create(
        &ctx,
        &resolved,
        "v1.0",
        "First",
        "notes",
        false,
        false,
        "alice",
        gitquarry_i18n::Locale::Es,
    )
    .await
    .unwrap();
    delete(&resolved, "v1.0").await.unwrap();
    assert!(resolved.remote.get_release("v1.0").await.unwrap().1.is_none());
}

/// End-to-end through the real path `webui::repo::releases::handler_create_post`
/// spawns: a real bare repo pre-placed exactly where `AppContext::open_mirror`
/// would put it (so the sync step finds everything already local — no S3
/// pack upload/download machinery needed for this test), a real manifest
/// entry for the tag (same as a real push's pre-receive hook would leave),
/// and a real release to attach the generated assets to.
#[tokio::test]
async fn generate_source_archives_uploads_both_as_real_release_assets() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let resolved = test_resolved(&ctx).await;

    let git_dir = ctx.mirrors_root.join("team/proj");
    let run = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .env("GIT_DIR", &git_dir)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    };
    std::fs::create_dir_all(&git_dir).unwrap();
    run(&["init", "--quiet", "--bare"]);
    // A bare repo has no working tree to commit from directly — a throwaway
    // index + tree write is the plumbing-level way to create a commit
    // straight into a bare repo's object store.
    let blob = std::process::Command::new("git")
        .env("GIT_DIR", &git_dir)
        .args(["hash-object", "-w", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            child.stdin.take().unwrap().write_all(b"hello\n")?;
            child.wait_with_output()
        })
        .unwrap();
    let blob_sha = String::from_utf8(blob.stdout).unwrap().trim().to_string();
    let mktree = std::process::Command::new("git")
        .env("GIT_DIR", &git_dir)
        .args(["mktree"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            writeln!(child.stdin.take().unwrap(), "100644 blob {blob_sha}\tf.txt")?;
            child.wait_with_output()
        })
        .unwrap();
    let tree_sha = String::from_utf8(mktree.stdout).unwrap().trim().to_string();
    let commit = std::process::Command::new("git")
        .env("GIT_DIR", &git_dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .args(["commit-tree", &tree_sha, "-m", "initial"])
        .output()
        .unwrap();
    let commit_sha = String::from_utf8(commit.stdout).unwrap().trim().to_string();

    let mut manifest = Manifest::default();
    manifest.refs.insert("refs/tags/v1.0".to_string(), commit_sha);
    let _ = resolved.remote.put_manifest(&manifest, None).await.unwrap();
    let _ = create(
        &ctx,
        &resolved,
        "v1.0",
        "First",
        "notes",
        false,
        false,
        "alice",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();

    generate_source_archives(
        &ctx,
        &resolved,
        "team/proj",
        "v1.0",
        "alice",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();

    let (release, _etag) = resolved.remote.get_release("v1.0").await.unwrap();
    assert_eq!(release.assets.len(), 2);
    let names: Vec<&str> = release.assets.iter().map(|a| a.filename.as_str()).collect();
    assert!(names.contains(&"proj-v1.0.tar.gz"), "{names:?}");
    assert!(names.contains(&"proj-v1.0.zip"), "{names:?}");
    for asset in &release.assets {
        assert!(asset.size > 0);
        assert_eq!(asset.sha256.len(), 64);
    }
}

/// Bare-repo plumbing commit, same trick [`generate_source_archives_uploads_both_as_real_release_assets`]
/// uses — a bare repo has no working tree to commit from directly, so this
/// writes a blob+tree+commit straight into the object store. Every commit
/// reuses the same tree (content is irrelevant here, only the parent chain
/// and subject line matter for [`generate_notes`]'s own commit-range walk).
fn git_commit(git_dir: &std::path::Path, tree_sha: &str, message: &str, seconds: u64, parent: Option<&str>) -> String {
    let mut args = vec!["commit-tree", tree_sha, "-m", message];
    if let Some(parent) = parent {
        args.push("-p");
        args.push(parent);
    }
    // Explicit, strictly increasing dates: `for-each-ref --sort=-creatordate`
    // (what `generate_notes` uses to find "the previous tag") would
    // otherwise order same-second commits ambiguously, since these all run
    // in a tight loop and could land on the same wall-clock second.
    let date = format!("{} +0000", 1_700_000_000 + seconds);
    let out = std::process::Command::new("git")
        .env("GIT_DIR", git_dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_DATE", &date)
        .args(&args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// Sets up a real bare repo at `ctx.mirrors_root/team/proj` (same path
/// `AppContext::open_mirror` would use, so it finds everything already
/// local) with a 3-commit linear history and two tags: `v1.0` on the first
/// commit, `v2.0` on the third — real git objects/tags, since
/// [`generate_notes`] walks `git log` ranges, not the S3 manifest.
async fn setup_two_tags(root: &std::path::Path) -> (ResolvedRepo, AppContext) {
    let ctx = ctx(root);
    let resolved = test_resolved(&ctx).await;
    let git_dir = ctx.mirrors_root.join("team/proj");
    std::fs::create_dir_all(&git_dir).unwrap();
    let status = std::process::Command::new("git")
        .env("GIT_DIR", &git_dir)
        .args(["init", "--quiet", "--bare"])
        .status()
        .unwrap();
    assert!(status.success());

    // The well-known empty-tree object — always present in every git repo,
    // no need to write it first.
    let tree_sha = "4b825dc642cb6eb9a060e54bf8d69288fbee4904".to_string();

    let c1 = git_commit(&git_dir, &tree_sha, "first", 1_000, None);
    let c2 = git_commit(&git_dir, &tree_sha, "second", 2_000, Some(&c1));
    let c3 = git_commit(&git_dir, &tree_sha, "third", 3_000, Some(&c2));

    let mut manifest = Manifest::default();
    manifest.refs.insert("refs/tags/v1.0".to_string(), c1);
    manifest.refs.insert("refs/tags/v2.0".to_string(), c3.clone());
    manifest.head = Some("refs/heads/main".to_string());
    manifest.refs.insert("refs/heads/main".to_string(), c3);
    let _ = resolved.remote.put_manifest(&manifest, None).await.unwrap();
    (resolved, ctx)
}

#[tokio::test]
async fn generate_notes_rejects_a_nonexistent_tag() {
    let dir = tempfile::tempdir().unwrap();
    let (resolved, ctx) = setup_two_tags(dir.path()).await;
    assert!(
        generate_notes(&ctx, &resolved, "v9.9", gitquarry_i18n::Locale::En)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn generate_notes_lists_only_commits_since_the_previous_tag() {
    let dir = tempfile::tempdir().unwrap();
    let (resolved, ctx) = setup_two_tags(dir.path()).await;

    let notes = generate_notes(&ctx, &resolved, "v2.0", gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    assert!(notes.contains("second"), "{notes}");
    assert!(notes.contains("third"), "{notes}");
    assert!(!notes.contains("first"), "{notes}");
}

#[tokio::test]
async fn generate_notes_on_the_first_tag_has_no_previous_tag_to_diff_against() {
    let dir = tempfile::tempdir().unwrap();
    let (resolved, ctx) = setup_two_tags(dir.path()).await;

    let notes = generate_notes(&ctx, &resolved, "v1.0", gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    assert!(notes.contains("first"), "{notes}");
    assert!(!notes.contains("second"), "{notes}");
    assert!(!notes.contains("third"), "{notes}");
}

#[tokio::test]
async fn create_rejects_a_title_or_notes_over_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let resolved = test_resolved(&ctx).await;
    put_tag(&resolved, "v1").await;
    let locale = gitquarry_i18n::Locale::En;
    for (title, notes) in [
        ("t".repeat(MAX_TITLE_BYTES + 1), String::new()),
        (String::new(), "n".repeat(MAX_NOTES_BYTES + 1)),
    ] {
        let err = create(&ctx, &resolved, "v1", &title, &notes, false, false, "alice", locale)
            .await
            .unwrap_err();
        assert_eq!(Rejection::of(&err).map(Rejection::kind), Some(RejectionKind::TooLarge));
    }
    assert!(resolved.remote.get_release("v1").await.unwrap().1.is_none());
}

const MANIFEST_KEY: &str = "repos/team/proj/refs.json";

fn over(backend: Arc<dyn Backend>) -> ResolvedRepo {
    ResolvedRepo {
        uid: Uid::from("team/proj".to_string()),
        remote: Remote::new(backend, "repos/team/proj".to_string(), gitquarry_test_support::cipher()),
    }
}

async fn create_plain(ctx: &AppContext, resolved: &ResolvedRepo) -> anyhow::Result<Cas> {
    let en = gitquarry_i18n::Locale::En;
    create(ctx, resolved, "v1.0", "First", "", false, false, "alice", en).await
}

async fn has_tag_and_release(resolved: &ResolvedRepo) -> (bool, bool) {
    let (manifest, _) = resolved.remote.get_manifest().await.unwrap();
    let (_, release) = resolved.remote.get_release("v1.0").await.unwrap();
    (manifest.refs.contains_key("refs/tags/v1.0"), release.is_some())
}

#[tokio::test]
async fn a_tag_deleted_while_its_release_is_created_leaves_no_release() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let resolved = test_resolved(&ctx).await;
    put_tag(&resolved, "v1.0").await;
    let other = over(ctx.backend());
    // A delete that looked for the release before it was stored.
    let delete = async move {
        let (mut manifest, etag) = other.remote.get_manifest().await.unwrap();
        manifest.refs.clear();
        let cas = other.remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
        assert_eq!(cas, Cas::Ok);
    };
    let release_key = "repos/team/proj/releases/v1.0/meta.json";
    let racing = Arc::new(Interrupted::new(ctx.backend(), Before::Put, release_key, delete));

    assert!(create_plain(&ctx, &over(racing.clone())).await.is_err());

    assert!(racing.happened().await);
    assert_eq!(has_tag_and_release(&resolved).await, (false, false));
}

#[tokio::test]
async fn a_release_created_while_its_tag_is_deleted_keeps_the_tag() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    let resolved = test_resolved(&ctx).await;
    put_tag(&resolved, "v1.0").await;
    let (other, plain) = (Arc::clone(&ctx), over(ctx.backend()));
    let release = async move {
        assert_eq!(create_plain(&other, &plain).await.unwrap(), Cas::Ok);
    };
    let racing = Arc::new(Interrupted::new(ctx.backend(), Before::Put, MANIFEST_KEY, release));

    let deleted = delete_tag(&over(racing.clone()), "v1.0", gitquarry_i18n::Locale::En).await;

    assert!(racing.happened().await);
    assert!(deleted.unwrap_err().is::<TagHasRelease>());
    assert_eq!(has_tag_and_release(&resolved).await, (true, true));
}

/// Another instance created the release while this one still remembers that
/// the tag had none.
#[tokio::test]
async fn a_tag_is_not_deleted_on_a_cached_lack_of_release() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let resolved = test_resolved(&ctx).await;
    put_tag(&resolved, "v1.0").await;
    let stale = over(Arc::new(CachedBackend::new(ctx.backend(), CacheConfig::default())));
    let release = ReleaseMeta {
        tag: "v1.0".to_string(),
        ..ReleaseMeta::default()
    };
    assert_eq!(has_tag_and_release(&stale).await, (true, false));
    let _ = resolved.remote.put_release(&release, None).await.unwrap();

    let deleted = delete_tag(&stale, "v1.0", gitquarry_i18n::Locale::En).await;

    assert!(deleted.unwrap_err().is::<TagHasRelease>());
    assert_eq!(has_tag_and_release(&resolved).await, (true, true));
}

/// Runs `read` and asserts that no sync can write the mirror, and delete the
/// packs the bucket no longer lists, while its git reads it.
///
/// `read` has to name the tag `v2.0` to git, which looks for it at `refs/v2.0`
/// first: a FIFO there holds that git until the other end is closed.
async fn assert_reads_under_the_lock<T>(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    read: impl Future<Output = anyhow::Result<T>>,
) {
    let fifo = ctx.open_mirror(resolved).await.unwrap().path.join("refs/v2.0");
    let made = std::process::Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(made.success());
    let read = async {
        let read = read.await;
        // Lets go of a probe that no git has met, which would wait for ever.
        let _ = std::fs::File::options().read(true).write(true).open(&fifo);
        read
    };
    let probe = async {
        let path = fifo.clone();
        // Returns once a git has it open for reading.
        let held = tokio::task::spawn_blocking(move || std::fs::File::options().write(true).open(path))
            .await
            .unwrap()
            .unwrap();
        let wait = std::time::Duration::from_millis(200);
        let writer = tokio::time::timeout(wait, ctx.locks.lock(resolved.uid.as_str())).await;
        // Out of the way of the gits still to come before this one goes on.
        std::fs::remove_file(&fifo).unwrap();
        drop(held);
        writer.is_ok()
    };
    let (read, written_meanwhile) = tokio::join!(read, probe);
    read.unwrap();
    assert!(!written_meanwhile, "the mirror could be written while git read it");
}

#[tokio::test]
async fn a_release_reads_the_mirror_under_its_lock() {
    use gitquarry_i18n::Locale;
    let dir = tempfile::tempdir().unwrap();
    let (resolved, ctx) = setup_two_tags(dir.path()).await;
    let _ = create(
        &ctx,
        &resolved,
        "v2.0",
        "Second",
        "notes",
        false,
        false,
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    let head = resolved.remote.get_manifest().await.unwrap().0.refs["refs/heads/main"].clone();

    let notes = generate_notes(&ctx, &resolved, "v2.0", Locale::En);
    assert_reads_under_the_lock(&ctx, &resolved, notes).await;
    let notes = generate_notes_at(&ctx, &resolved, &head, Locale::En);
    assert_reads_under_the_lock(&ctx, &resolved, notes).await;
    let archives = generate_source_archives(&ctx, &resolved, "team/proj", "v2.0", "alice", Locale::En);
    assert_reads_under_the_lock(&ctx, &resolved, archives).await;
}

/// They belong to a release published before the repo was archived, and are
/// made in the background after its author was told that it was published.
#[tokio::test]
async fn a_release_gets_its_source_archives_though_its_repo_is_archived_right_after() {
    use gitquarry_i18n::Locale;
    let dir = tempfile::tempdir().unwrap();
    let (resolved, ctx) = setup_two_tags(dir.path()).await;
    let _ = create(
        &ctx,
        &resolved,
        "v2.0",
        "Second",
        "notes",
        false,
        false,
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    gitquarry_test_support::set_archived(&ctx, &resolved, true).await;

    generate_source_archives(&ctx, &resolved, "team/proj", "v2.0", "alice", Locale::En)
        .await
        .unwrap();

    let (release, _etag) = resolved.remote.get_release("v2.0").await.unwrap();
    let names: Vec<&str> = release.assets.iter().map(|a| a.filename.as_str()).collect();
    assert_eq!(names, ["proj-v2.0.tar.gz", "proj-v2.0.zip"]);
}

async fn delete_softly(
    ctx_backend: Arc<dyn Backend>,
    cipher: &gitquarry_core::crypto::Cipher,
    resolved: &ResolvedRepo,
) {
    let (mut config, etag) = resolved.remote.get_repo_config().await.unwrap();
    config.deleted_at = Some(1);
    let _ = gitquarry_core::storage::settings::put_repo_config(
        ctx_backend.as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        cipher,
    )
    .await
    .unwrap();
}

async fn release_of_v2(ctx: &AppContext, resolved: &ResolvedRepo) {
    let locale = gitquarry_i18n::Locale::En;
    let _ = create(ctx, resolved, "v2.0", "Second", "notes", false, false, "alice", locale)
        .await
        .unwrap();
}

async fn asset_names(resolved: &ResolvedRepo) -> Vec<String> {
    let (release, _etag) = resolved.remote.get_release("v2.0").await.unwrap();
    release.assets.into_iter().map(|a| a.filename).collect()
}

#[tokio::test]
async fn a_deleted_repo_gets_no_source_archives() {
    let dir = tempfile::tempdir().unwrap();
    let (resolved, ctx) = setup_two_tags(dir.path()).await;
    release_of_v2(&ctx, &resolved).await;
    delete_softly(ctx.backend(), &ctx.cipher, &resolved).await;

    let locale = gitquarry_i18n::Locale::En;
    let made = generate_source_archives(&ctx, &resolved, "team/proj", "v2.0", "alice", locale).await;

    assert!(made.is_err());
    assert!(asset_names(&resolved).await.is_empty());
}

#[tokio::test]
async fn a_repo_deleted_while_the_source_archives_upload_gets_no_more_of_them() {
    let dir = tempfile::tempdir().unwrap();
    let (resolved, ctx) = setup_two_tags(dir.path()).await;
    release_of_v2(&ctx, &resolved).await;
    let (backend, cipher) = (ctx.backend(), Arc::clone(&ctx.cipher));
    let there = ResolvedRepo {
        uid: resolved.uid.clone(),
        remote: Remote::new(ctx.backend(), "repos/team/proj".to_string(), Arc::clone(&ctx.cipher)),
    };
    let racing = Arc::new(Interrupted::new(
        ctx.backend(),
        Before::Upload,
        "repos/team/proj/releases/",
        async move { delete_softly(backend, &cipher, &there).await },
    ));
    let server = AppContext {
        backend: racing.clone(),
        ..ctx
    };
    let served = ResolvedRepo {
        uid: resolved.uid.clone(),
        remote: Remote::new(
            server.backend(),
            "repos/team/proj".to_string(),
            Arc::clone(&server.cipher),
        ),
    };

    let locale = gitquarry_i18n::Locale::En;
    let made = generate_source_archives(&server, &served, "team/proj", "v2.0", "alice", locale).await;

    assert!(racing.happened().await);
    assert!(made.is_err());
    assert!(!asset_names(&resolved).await.contains(&"proj-v2.0.zip".to_string()));
}

/// `releases/v1/meta.json/meta.json` sits below the metadata of the release of
/// `v1`, and MinIO leaves it out of the listings.
#[tokio::test]
async fn a_tag_below_the_metadata_of_another_release_gets_none() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let resolved = test_resolved(&ctx).await;
    put_tag(&resolved, "v1/meta.json").await;
    let locale = gitquarry_i18n::Locale::En;

    let planned = plan_tag(&ctx, &resolved, "v1/meta.json", None, locale)
        .await
        .unwrap_err();
    let created = create(&ctx, &resolved, "v1/meta.json", "t", "", false, false, "alice", locale)
        .await
        .unwrap_err();
    for refused in [planned, created] {
        let rejection = Rejection::of(&refused).expect("a rejection, not a storage failure");
        assert_eq!(rejection.kind(), RejectionKind::Invalid);
    }
    assert!(resolved.remote.list_release_tags().await.unwrap().is_empty());
}

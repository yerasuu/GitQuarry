use gitquarry_core::git::ObjectFormat;
use gitquarry_core::mirror::ensure_bare_repo;
use gitquarry_test_support::{Work, git};

// The hook script embeds the binary's absolute path; a space or a `'` in it
// must neither split the command nor inject into it, so run the installed
// hook for real against an executable whose path contains both.
#[tokio::test]
async fn pre_receive_hook_runs_an_exe_whose_path_has_spaces_and_quotes() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let exe_dir = dir.path().join("a b'c");
    std::fs::create_dir(&exe_dir).unwrap();
    let exe = exe_dir.join("fake gitquarry");
    let out = dir.path().join("called-with");
    std::fs::write(&exe, format!("#!/bin/sh\nprintf '%s' \"$1\" > '{}'\n", out.display())).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
    let bare = dir.path().join("repo.git");

    ensure_bare_repo(&bare, &exe, async { Ok(ObjectFormat::Sha1) })
        .await
        .unwrap();

    let hook = bare.join("hooks/pre-receive");
    assert_eq!(std::fs::metadata(&hook).unwrap().permissions().mode() & 0o777, 0o700);
    // A child that another test thread forks inherits the hook's descriptor, still
    // open for writing, until it execs, and the kernel runs no such file.
    let status = loop {
        match std::process::Command::new(&hook).status() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            status => break status.unwrap(),
        }
    };
    assert!(status.success());
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "pre-receive-hook");
}

/// An upgrade's old and new binaries (different `exe_path`s) reopening one
/// mirror while git reads its hook: every read sees one whole script, never
/// an empty or cut one, and no temp file is left behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_hook_is_replaced_whole_while_it_is_read() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let bare = dir.path().join("repo.git");
    let hook = bare.join("hooks/pre-receive");
    let old = dir.path().join("old/gitquarry");
    let new = dir.path().join("a much longer directory for the new release/gitquarry");
    let mut whole = Vec::new();
    for exe in [&old, &new] {
        ensure_bare_repo(&bare, exe, async { Ok(ObjectFormat::Sha1) })
            .await
            .unwrap();
        whole.push(std::fs::read(&hook).unwrap());
    }
    assert_ne!(whole[0], whole[1]);

    let stop = Arc::new(AtomicBool::new(false));
    let readers: Vec<_> = (0..3)
        .map(|_| {
            let (hook, whole, stop) = (hook.clone(), whole.clone(), Arc::clone(&stop));
            std::thread::spawn(move || {
                let mut reads = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let seen = std::fs::read(&hook).unwrap();
                    assert!(whole.contains(&seen), "read a partial hook: {seen:?}");
                    reads += 1;
                }
                reads
            })
        })
        .collect();
    let writers: Vec<_> = [old, new]
        .into_iter()
        .map(|exe| {
            let bare = bare.clone();
            tokio::spawn(async move {
                for _ in 0..300 {
                    ensure_bare_repo(&bare, &exe, async { Ok(ObjectFormat::Sha1) })
                        .await
                        .unwrap();
                }
            })
        })
        .collect();
    for writer in writers {
        writer.await.unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    for reader in readers {
        assert!(reader.join().unwrap() > 0);
    }

    assert_eq!(std::fs::metadata(&hook).unwrap().permissions().mode() & 0o777, 0o700);
    let leftovers: Vec<_> = std::fs::read_dir(bare.join("hooks"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name.to_string_lossy().starts_with('.'))
        .collect();
    assert!(leftovers.is_empty(), "left behind in hooks/: {leftovers:?}");
}

/// Reopening with the same binary leaves the hook file alone, so a reader
/// never races a rewrite that changes nothing.
#[tokio::test]
async fn reopening_with_the_same_binary_keeps_the_hook_file() {
    use std::os::unix::fs::MetadataExt;

    let dir = tempfile::tempdir().unwrap();
    let bare = dir.path().join("repo.git");
    let exe = dir.path().join("gitquarry");
    let hook = bare.join("hooks/pre-receive");
    ensure_bare_repo(&bare, &exe, async { Ok(ObjectFormat::Sha1) })
        .await
        .unwrap();
    let first = std::fs::metadata(&hook).unwrap().ino();
    ensure_bare_repo(&bare, &exe, async { Ok(ObjectFormat::Sha1) })
        .await
        .unwrap();
    assert_eq!(std::fs::metadata(&hook).unwrap().ino(), first);
}

/// End-to-end: seeds a real repo on "instance B" (a minimal axum server
/// running just [`crate::git::http::middleware`] — no `gitquarry-webui`
/// dependency needed here, this only exercises git-smart-HTTP serving
/// from a real local-filesystem-backed `Remote`), then has "instance A"
/// fetch it via `AppContext::open_remote_mirror` against B's real HTTP
/// URL — the same mechanism `webui::repo::handler_remote_repo` (in
/// `gitquarry-webui`) uses, exercised over a genuine git-smart-HTTP
/// round trip. Mirrors `federation::tests`' own "spin up a real peer"
/// pattern used for layer 1.
#[tokio::test]
async fn open_remote_mirror_fetches_a_real_peers_repo_over_git_smart_http() {
    use gitquarry_core::storage::entities::{RepoConfig, Visibility};
    use gitquarry_core::storage::settings;
    use std::sync::Arc;
    use std::time::Duration;

    let dir_b = tempfile::tempdir().unwrap();
    let ctx_b = Arc::new(gitquarry_test_support::ctx(dir_b.path()));

    let resolved = ctx_b.create_repo("acme/demo").await.unwrap().unwrap();
    let config = RepoConfig {
        uid: resolved.uid.clone(),
        full_name: "acme/demo".to_string(),
        visibility: Visibility::Public,
        ..Default::default()
    };
    let _ = settings::put_repo_config(
        ctx_b.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        None,
        &ctx_b.cipher,
    )
    .await
    .unwrap();
    settings::set_visible_index(ctx_b.backend().as_ref(), &ctx_b.cipher, &resolved.uid, true).await;

    // A real commit via a real scratch working tree — simpler and more
    // realistic than hand-building blob/tree/commit objects.
    let work = gitquarry_test_support::Work::new().await;
    let sha = work.commit(&[("README.md", "hello from B\n")], "init").await;
    work.push(&resolved, "refs/heads/main").await;

    let bind_addr = "127.0.0.1:18454";
    tokio::spawn(async move {
        // `.fallback()` before `.layer()`: a layer only wraps whatever
        // the router already has at the point it's added, so the
        // middleware has to come last to also cover the fallback route.
        let app = axum::Router::new()
            .fallback(|| async { axum::http::StatusCode::NOT_FOUND })
            .layer(axum::middleware::from_fn_with_state(
                ctx_b,
                gitquarry_core::git::http::middleware,
            ));
        let listener = tokio::net::TcpListener::bind(bind_addr).await.unwrap();
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let probe = reqwest::Client::new();
    for _ in 0..100 {
        if probe
            .get(format!("http://{bind_addr}/_api/instance"))
            .send()
            .await
            .is_ok()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let dir_a = tempfile::tempdir().unwrap();
    let ctx_a = gitquarry_test_support::lab_peers(dir_a.path());

    let mirror = ctx_a
        .open_remote_mirror_at("instance-b", &format!("http://{bind_addr}"), "acme/demo")
        .await
        .unwrap();
    let head = gitquarry_core::git::browse::resolve_head(&mirror.path)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(head, "refs/heads/main");
    let log = gitquarry_core::git::browse::log(&mirror.path, "main", 10, None)
        .await
        .unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].sha, sha);
}

async fn local_packs(bare: &std::path::Path) -> std::collections::BTreeSet<String> {
    gitquarry_core::git::local_pack_names(bare)
        .await
        .unwrap()
        .into_iter()
        .collect()
}

/// A push that git's own housekeeping then folds into a pack the bucket doesn't have: the next open must
/// leave the mirror with the bucket's packs and nothing else, so no sync downloads a pack twice.
#[tokio::test]
async fn the_mirror_keeps_exactly_the_buckets_packs_through_several_pushes() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let repo = ctx.create_repo("alice/repo").await.unwrap().unwrap();
    let work = gitquarry_test_support::Work::new().await;

    for round in 0..3 {
        work.commit(&[(format!("f{round}.txt").as_str(), "x\n")], "c").await;
        work.push(&repo, "refs/heads/main").await;
        let mirror = ctx.open_mirror(&repo).await.unwrap();
        let bare = mirror.path.clone();
        drop(mirror);

        let bucket: std::collections::BTreeSet<String> =
            repo.remote.list_pack_names().await.unwrap().into_iter().collect();
        assert_eq!(local_packs(&bare).await, bucket, "round {round}");

        // What an auto-gc would have done after the push, under a name the bucket never heard of.
        let extra = gitquarry_test_support::git(
            &bare,
            &[
                "commit-tree",
                "-m",
                round.to_string().as_str(),
                "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
            ],
        )
        .await;
        gitquarry_test_support::git(&bare, &["update-ref", "refs/folded", extra.trim()]).await;
        gitquarry_test_support::git(&bare, &["repack", "-a", "-d", "-q"]).await;
        assert_ne!(local_packs(&bare).await, bucket);
        std::fs::remove_file(bare.join(".gitquarry-synced-etag")).unwrap();
    }
    let mirror = ctx.open_mirror(&repo).await.unwrap();
    let bucket: std::collections::BTreeSet<String> = repo.remote.list_pack_names().await.unwrap().into_iter().collect();
    assert_eq!(local_packs(&mirror.path).await, bucket);
}

#[tokio::test]
async fn opening_a_mirror_turns_git_maintenance_off_even_for_an_existing_one() {
    let dir = tempfile::tempdir().unwrap();
    let bare = dir.path().join("repo.git");
    let exe = dir.path().join("gitquarry");
    gitquarry_core::git::init_bare(&bare, ObjectFormat::Sha1).await.unwrap();
    for _ in 0..2 {
        ensure_bare_repo(&bare, &exe, async { Ok(ObjectFormat::Sha1) })
            .await
            .unwrap();
        for (key, want) in [
            ("gc.auto", "0"),
            ("gc.autodetach", "false"),
            ("receive.autogc", "false"),
            ("maintenance.auto", "false"),
        ] {
            let got = gitquarry_test_support::git(&bare, &["config", "--local", "--get", key]).await;
            assert_eq!(got.trim(), want, "{key}");
        }
    }
}

const REFS: [&str; 2] = ["for-each-ref", "--format=%(refname) %(objectname)"];

/// The manifest can name a branch that is no commit: git runs the hook, which
/// writes it, before it refuses to move the ref itself.
#[tokio::test]
async fn a_ref_git_refuses_does_not_keep_the_rest_of_a_repo_from_being_opened() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let repo = ctx.create_repo("acme/demo").await.unwrap().unwrap();
    let work = Work::new().await;
    work.commit(&[("a.txt", "a")], "init").await;
    let good = git(work.path(), &REFS).await;
    let blob = git(work.path(), &["rev-parse", "HEAD:a.txt"]).await;
    std::fs::write(work.git_dir().join("refs/heads/a-blob"), format!("{blob}\n")).unwrap();
    work.push(&repo, "refs/heads/main").await;

    let mirror = ctx.open_mirror(&repo).await.unwrap();

    assert_eq!(git(&mirror.path, &REFS).await, good);
}

/// Another host took the push, so this mirror learns of both changes at once.
#[tokio::test]
async fn a_branch_replaced_by_a_folder_of_branches_is_synced_from_the_bucket() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let repo = ctx.create_repo("acme/demo").await.unwrap().unwrap();
    let work = Work::new().await;
    work.commit(&[("a.txt", "a")], "init").await;
    git(work.path(), &["branch", "a"]).await;
    work.push(&repo, "refs/heads/main").await;
    drop(ctx.open_mirror(&repo).await.unwrap());
    git(work.path(), &["branch", "-D", "a"]).await;
    git(work.path(), &["branch", "a/b"]).await;
    work.push(&repo, "refs/heads/main").await;

    let mirror = ctx.open_mirror(&repo).await.unwrap();

    assert_eq!(git(&mirror.path, &REFS).await, git(work.path(), &REFS).await);
}

/// A read that had to bring the mirror up to date is still a read afterwards:
/// the next one doesn't wait for it, a writer does, and that writer queued
/// behind it goes on as soon as it ends.
#[tokio::test]
async fn a_read_that_synced_the_mirror_lets_other_reads_in_but_no_writer() {
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let repo = ctx.create_repo("alice/repo").await.unwrap().unwrap();
    let work = gitquarry_test_support::Work::new().await;
    for round in ["missing", "stale"] {
        let sha = work.commit(&[("f.txt", round)], round).await;
        work.push(&repo, "refs/heads/main").await;

        let synced = ctx.open_mirror_read(&repo).await.unwrap();
        let tip = gitquarry_test_support::git(&synced.path, &["rev-parse", "refs/heads/main"]).await;
        assert_eq!(tip.trim(), sha, "{round}");
        let other = tokio::time::timeout(Duration::from_secs(8), ctx.open_mirror_read(&repo))
            .await
            .unwrap_or_else(|_| panic!("{round}: a read waited for the one that synced"))
            .unwrap();
        drop(other);

        let writer = ctx.locks.lock(repo.uid.as_str());
        tokio::pin!(writer);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut writer)
                .await
                .is_err(),
            "{round}: a writer got in during a read"
        );
        drop(synced);
        tokio::time::timeout(Duration::from_secs(8), writer)
            .await
            .unwrap_or_else(|_| panic!("{round}: the writer never got in"));
    }
}

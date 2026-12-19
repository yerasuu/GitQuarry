use gitquarry_core::git::ObjectFormat;
use gitquarry_core::mirror::ensure_bare_repo;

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
    let status = std::process::Command::new(&hook).status().unwrap();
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
    settings::put_repo_config(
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

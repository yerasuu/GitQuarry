//! Pushes git refuses only after the `pre-receive` hook has accepted them:
//! what the client is told and what `refs.json` holds must agree.

use super::{new_repo, new_repo_in, push_trunk_and_side, repo_with_trunk_and_side, server_ctx};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain::user;
use gitquarry_core::storage::remote::{Manifest, Remote};
use gitquarry_test_support::module_process::free_port;
use gitquarry_test_support::{Work, git};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;

/// `refs.json` as another process reads it, past the server's cache.
pub(super) async fn manifest(root: &Path, ctx: &AppContext) -> Manifest {
    let resolved = ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
    let backend = gitquarry_test_support::files_backend(&root.join("bucket"));
    Remote::new(backend, format!("repos/{}", resolved.uid), Arc::clone(&ctx.cipher))
        .get_manifest()
        .await
        .unwrap()
        .0
}

pub(super) async fn mirror_path(ctx: &AppContext) -> PathBuf {
    let resolved = ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
    ctx.open_mirror_read(&resolved).await.unwrap().path.clone()
}

async fn push(work: &Work, args: &[&str]) -> Output {
    tokio::process::Command::new("git")
        .current_dir(work.path())
        .arg("push")
        .args(args)
        .output()
        .await
        .unwrap()
}

/// `git push url refspecs` fails, says so without naming a server path, and
/// leaves `refs.json` as it was. Returns what the client printed.
async fn assert_refused(root: &Path, ctx: &AppContext, work: &Work, args: &[&str]) -> String {
    let before = manifest(root, ctx).await;
    let out = push(work, args).await;
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success(), "{args:?} was accepted:\n{stderr}");
    let after = manifest(root, ctx).await;
    assert_eq!(after.refs, before.refs, "{args:?} moved refs.json:\n{stderr}");
    assert_eq!(after.head, before.head, "{args:?} moved HEAD:\n{stderr}");
    super::assert_clean_remote_output(&stderr, root);
    stderr
}

/// What a client sends receive-pack for `commands` as they are, with a pack of
/// no objects behind them.
pub(super) fn push_body(work: &Work, commands: &[String]) -> Vec<u8> {
    let mut body = Vec::new();
    for (i, command) in commands.iter().enumerate() {
        let capabilities = if i == 0 { "\0report-status" } else { "" };
        let line = format!("{command}{capabilities}");
        body.extend_from_slice(format!("{:04x}{line}", line.len() + 4).as_bytes());
    }
    body.extend_from_slice(b"0000");
    let empty_pack = std::process::Command::new("git")
        .args(["pack-objects", "--stdout", "-q"])
        .stdin(std::process::Stdio::null())
        .current_dir(work.path())
        .output()
        .unwrap();
    assert!(empty_pack.status.success());
    body.extend_from_slice(&empty_pack.stdout);
    body
}

/// Sends [`push_body`], for what git's own client refuses to send.
pub(super) async fn raw_push(work: &Work, url: &str, commands: &[String]) -> (reqwest::StatusCode, String) {
    let body = push_body(work, commands);
    let response = reqwest::Client::new()
        .post(format!("{url}/git-receive-pack"))
        .header("content-type", "application/x-git-receive-pack-request")
        .body(body)
        .send()
        .await
        .unwrap();
    let status = response.status();
    (
        status,
        String::from_utf8_lossy(&response.bytes().await.unwrap()).into_owned(),
    )
}

#[tokio::test]
async fn a_branch_that_does_not_point_at_a_commit_is_never_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, url, work) = repo_with_trunk_and_side(dir.path()).await;
    git(work.path(), &["tag", "-a", "-m", "v1", "v1"]).await;

    for source in ["HEAD^{tree}", "HEAD:a.txt", "v1"] {
        let sha = git(work.path(), &["rev-parse", source]).await;
        assert_refused(dir.path(), &ctx, &work, &[&url, &format!("{sha}:refs/heads/bad")]).await;
        assert_refused(
            dir.path(),
            &ctx,
            &work,
            &["-f", &url, &format!("{sha}:refs/heads/side")],
        )
        .await;
        // Only a branch has to be a commit.
        let tag = format!("refs/tags/of-{}", &sha[..7]);
        let out = push(&work, &[&url, &format!("{sha}:{tag}")]).await;
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(manifest(dir.path(), &ctx).await.refs[&tag], sha);
    }
}

#[tokio::test]
async fn one_bad_ref_keeps_the_rest_of_its_push_out_too() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, url, work) = repo_with_trunk_and_side(dir.path()).await;

    let refspecs = ["HEAD:refs/heads/good", "HEAD^{tree}:refs/heads/bad"];
    let stderr = assert_refused(dir.path(), &ctx, &work, &[&url, refspecs[0], refspecs[1]]).await;
    assert!(stderr.contains("refs/heads/bad"), "the culprit isn't named:\n{stderr}");
}

#[tokio::test]
async fn a_ref_nested_in_another_is_never_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, url, work) = repo_with_trunk_and_side(dir.path()).await;
    git(work.path(), &["push", "-q", &url, "HEAD:refs/heads/dir/leaf"]).await;

    for refspecs in [
        &["HEAD:refs/heads/side/nested"][..],
        &["HEAD:refs/heads/dir"],
        &["HEAD:refs/heads/new", "HEAD:refs/heads/new/nested"],
        &[":refs/heads/side", "HEAD:refs/heads/side/x", "HEAD:refs/heads/side/x/y"],
        &[
            ":refs/heads/dir/leaf",
            "HEAD:refs/heads/dir",
            "HEAD:refs/heads/dir/other",
        ],
    ] {
        let args: Vec<&str> = std::iter::once(url.as_str()).chain(refspecs.iter().copied()).collect();
        assert_refused(dir.path(), &ctx, &work, &args).await;
    }

    // What a mirror built from scratch needs from refs.json.
    tokio::fs::remove_dir_all(mirror_path(&ctx).await).await.unwrap();
    git(work.path(), &["ls-remote", &url]).await;
}

#[tokio::test]
async fn a_ref_name_too_long_for_the_mirror_is_never_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, url, work) = repo_with_trunk_and_side(dir.path()).await;

    // 251 bytes fit in a file name, their `.lock` doesn't.
    for len in [251, 300] {
        let refspec = format!("HEAD:refs/heads/{}", "x".repeat(len));
        assert_refused(dir.path(), &ctx, &work, &[&url, &refspec]).await;
    }
}

/// The lock appears as the hook starts: a sync takes one it finds for the
/// leftover of a killed git and removes it, and any push may sync first.
#[tokio::test]
async fn a_ref_whose_lock_is_held_in_the_mirror_is_never_recorded() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let (exe, held) = (dir.path().join("hook.sh"), dir.path().join("held"));
    std::fs::write(
        &exe,
        format!(
            "#!/bin/sh\n[ -e '{held}' ] && : > \"$(cat '{held}')\"\nexec '{}' \"$@\"\n",
            env!("CARGO_BIN_EXE_gitquarry"),
            held = held.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
    let ctx = AppContext {
        exe_path: exe,
        ..server_ctx(dir.path()).await
    };
    let (ctx, url) = new_repo_in(ctx).await;
    let work = push_trunk_and_side(&url).await;
    git(work.path(), &["push", "-q", &url, "HEAD:refs/heads/dir/leaf"]).await;
    let heads = mirror_path(&ctx).await.join("refs/heads");

    for (lock, refspecs) in [
        ("new.lock", &["HEAD:refs/heads/new"][..]),
        ("side.lock", &[":refs/heads/side"]),
        ("dir.lock", &[":refs/heads/dir/leaf", "HEAD:refs/heads/dir"]),
    ] {
        let lock = heads.join(lock);
        std::fs::write(&held, lock.to_str().unwrap()).unwrap();
        let args: Vec<&str> = std::iter::once(url.as_str()).chain(refspecs.iter().copied()).collect();
        let stderr = assert_refused(dir.path(), &ctx, &work, &args).await;
        assert!(stderr.contains("it is locked"), "{stderr}");
        // The sync after the push removes it first when the cached manifest
        // expired during the push: it then syncs in full, waits out the lock's
        // age and takes it for abandoned.
        match std::fs::remove_file(&lock) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            removed => removed.unwrap(),
        }
        std::fs::remove_file(&held).unwrap();
    }
}

#[tokio::test]
async fn a_ref_the_reference_transaction_hook_refuses_is_never_recorded() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let (ctx, url, work) = repo_with_trunk_and_side(dir.path()).await;
    let hook = mirror_path(&ctx).await.join("hooks/reference-transaction");
    std::fs::write(&hook, "#!/bin/sh\n! grep -q refs/heads/no\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700)).unwrap();

    assert_refused(dir.path(), &ctx, &work, &[&url, "HEAD:refs/heads/no"]).await;
    git(work.path(), &["push", "-q", &url, "HEAD:refs/heads/yes"]).await;
}

#[tokio::test]
async fn a_ref_the_hosts_git_config_refuses_is_never_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, url, work) = repo_with_trunk_and_side(dir.path()).await;
    let mirror = mirror_path(&ctx).await;
    git(work.path(), &["checkout", "-q", "--orphan", "unrelated"]).await;
    work.commit(&[("b.txt", "two\n")], "unrelated").await;

    for (key, value, refspec) in [
        ("receive.denyNonFastForwards", "true", "+unrelated:refs/heads/side"),
        ("receive.denyDeletes", "yes", ":refs/heads/side"),
        ("receive.hideRefs", "refs/heads/hidden", "trunk:refs/heads/hidden/x"),
    ] {
        git(&mirror, &["config", key, value]).await;
        assert_refused(dir.path(), &ctx, &work, &[&url, refspec]).await;
        git(&mirror, &["config", "--unset", key]).await;
        git(work.path(), &["push", "-q", &url, refspec]).await;
        git(work.path(), &["push", "-q", "-f", &url, "trunk:refs/heads/side"]).await;
    }
}

#[tokio::test]
async fn a_shallow_push_git_refuses_is_never_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, url) = new_repo(dir.path()).await;
    let full = Work::new().await;
    full.commit(&[("a.txt", "one\n")], "first").await;
    full.commit(&[("a.txt", "two\n")], "second").await;
    let shallow = Work::new().await;
    let source = format!("file://{}", full.path().display());
    git(shallow.path(), &["fetch", "-q", "--depth=1", &source, "main"]).await;

    assert_refused(dir.path(), &ctx, &shallow, &[&url, "FETCH_HEAD:refs/heads/main"]).await;
}

#[tokio::test]
async fn a_push_no_git_client_would_send_is_never_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, url, work) = repo_with_trunk_and_side(dir.path()).await;
    let sha = git(work.path(), &["rev-parse", "HEAD"]).await;
    let zero = "0".repeat(sha.len());
    let before = manifest(dir.path(), &ctx).await;

    let create = |name: &str| format!("{zero} {sha} {name}");
    for commands in [
        vec![create("refs/heads/bad.lock")],
        vec![create("refs/heads/a..b")],
        vec![create("refs/heads/two words")],
        vec![create("refs/onelevel")],
        vec![create("HEAD")],
        vec![create("outside/refs")],
        vec![create("refs/heads/twice"), create("refs/heads/twice")],
        vec![format!(
            "{}\n{}",
            create("refs/heads/first"),
            create("refs/heads/second")
        )],
        vec![format!("{sha} {zero} refs/heads/side"), create("refs/heads/side")],
    ] {
        let (status, report) = raw_push(&work, &url, &commands).await;
        assert!(
            !status.is_success() || report.contains("ng "),
            "{commands:?} was accepted: {report}"
        );
        assert_eq!(
            manifest(dir.path(), &ctx).await.refs,
            before.refs,
            "{commands:?}: {report}"
        );
    }

    let (_, report) = raw_push(&work, &url, &[create("refs/heads/fine")]).await;
    assert!(report.contains("ok refs/heads/fine"), "{report}");
    assert_eq!(manifest(dir.path(), &ctx).await.refs["refs/heads/fine"], sha);
}

/// git deletes first and creates after, in two transactions, unless the push
/// is atomic: only then does it refuse to put a ref where another one was.
#[tokio::test]
async fn replacing_a_branch_by_one_nested_in_its_name_lands_unless_the_push_is_atomic() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, url, work) = repo_with_trunk_and_side(dir.path()).await;
    let swap = [":refs/heads/side", "HEAD:refs/heads/side/x"];
    assert_refused(dir.path(), &ctx, &work, &["--atomic", &url, swap[0], swap[1]]).await;

    git(work.path(), &["push", "-q", &url, swap[0], swap[1]]).await;
    let refs = manifest(dir.path(), &ctx).await.refs;
    assert_eq!(
        refs.into_keys().collect::<Vec<_>>(),
        ["refs/heads/side/x", "refs/heads/trunk"]
    );

    let back = [":refs/heads/side/x", "HEAD:refs/heads/side"];
    git(work.path(), &["push", "-q", &url, back[0], back[1]]).await;
    git(
        work.path(),
        &["push", "-q", "--atomic", &url, "HEAD:refs/heads/p", ":refs/heads/side"],
    )
    .await;
    let refs = manifest(dir.path(), &ctx).await.refs;
    assert_eq!(
        refs.into_keys().collect::<Vec<_>>(),
        ["refs/heads/p", "refs/heads/trunk"]
    );
}

#[tokio::test]
async fn an_atomic_push_over_ssh_is_told_apart_too() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, url, work) = repo_with_trunk_and_side(dir.path()).await;
    let key = dir.path().join("key");
    let keygen = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key)
        .status();
    if !keygen.is_ok_and(|s| s.success()) {
        eprintln!("skipped: no ssh-keygen");
        return;
    }
    let public = std::fs::read_to_string(key.with_extension("pub")).unwrap();
    let _ = user::add_pubkey(&ctx, "alice", public.trim(), gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    let port = free_port();
    let server_ctx = Arc::clone(&ctx);
    tokio::spawn(async move { gitquarry_core::git::ssh::run_server(&format!("127.0.0.1:{port}"), server_ctx).await });
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let command = format!(
        "ssh -F /dev/null -i {} -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o BatchMode=yes -o LogLevel=ERROR",
        key.display()
    );
    git(work.path(), &["config", "core.sshCommand", &command]).await;
    let ssh_url = format!("ssh://git@127.0.0.1:{port}/alice/proj");

    let swap = [":refs/heads/side", "HEAD:refs/heads/side/x"];
    assert_refused(dir.path(), &ctx, &work, &["--atomic", &ssh_url, swap[0], swap[1]]).await;
    // Over the other transport, so a mark the atomic push left would show.
    git(work.path(), &["push", "-q", &url, swap[0], swap[1]]).await;
    let back = [":refs/heads/side/x", "HEAD:refs/heads/side"];
    git(work.path(), &["push", "-q", &ssh_url, back[0], back[1]]).await;
    assert!(manifest(dir.path(), &ctx).await.refs.contains_key("refs/heads/side"));
}

/// Two hosts over one bucket: the second one's mirror still has the branch
/// the first one replaced.
#[tokio::test]
async fn a_mirror_that_is_behind_follows_a_branch_replaced_by_a_nested_one() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, url, work) = repo_with_trunk_and_side(dir.path()).await;
    let behind = AppContext {
        mirrors_root: dir.path().join("other-host"),
        backend: gitquarry_test_support::files_backend(&dir.path().join("bucket")),
        cipher: Arc::clone(&ctx.cipher),
        ..gitquarry_test_support::ctx(&dir.path().join("unused"))
    };
    mirror_path(&behind).await;

    git(work.path(), &["push", "-q", &url, ":side", "HEAD:refs/heads/side/x"]).await;

    let mirror = mirror_path(&behind).await;
    let refs = git(&mirror, &["for-each-ref", "--format=%(refname)"]).await;
    assert_eq!(refs, "refs/heads/side/x\nrefs/heads/trunk");
}

/// What `git push`, and so any tool over it, can do to the refs of an archived repo.
#[tokio::test]
async fn an_archived_repo_takes_no_new_tag_and_loses_no_ref() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, url, work) = repo_with_trunk_and_side(dir.path()).await;
    git(work.path(), &["push", "-q", &url, "HEAD:refs/tags/kept"]).await;
    let resolved = ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
    gitquarry_test_support::set_archived(&ctx, &resolved, true).await;

    for refspec in [
        "HEAD:refs/tags/new",
        "HEAD:refs/heads/new",
        ":refs/tags/kept",
        ":refs/heads/side",
    ] {
        let stderr = assert_refused(dir.path(), &ctx, &work, &[&url, refspec]).await;
        assert!(stderr.contains("archived"), "{refspec}:\n{stderr}");
    }
}

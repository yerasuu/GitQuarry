//! A push over `ssh://` whose client left: finished as one over HTTP is.
//! Skipped (not failed) without `ssh`/`ssh-keygen` on `PATH`.

use super::abandoned_push::{assert_announced_and_indexed, stall_hook, stalled, watch_pushes};
use super::refused_refs::{mirror_path, push_body};
use super::{repo_with_trunk_and_side, server_ctx};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain::user;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_i18n::Locale;
use gitquarry_test_support::git;
use gitquarry_test_support::leaving_client::HeldWrite;
use gitquarry_test_support::module_process::free_port;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command};

pub(super) fn tools_available() -> bool {
    ["ssh", "ssh-keygen"]
        .iter()
        .all(|tool| std::process::Command::new(tool).arg("-V").output().is_ok())
}

/// Gives `username` an ssh key, whose path it returns, and serves `ctx` over ssh
/// on the port it returns.
pub(super) async fn serve_ssh(root: &Path, ctx: &Arc<AppContext>, username: &str) -> (PathBuf, u16) {
    let key = root.join(format!("{username}-key"));
    let made = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key)
        .status()
        .unwrap();
    assert!(made.success());
    let public = std::fs::read_to_string(key.with_extension("pub")).unwrap();
    let _ = user::add_pubkey(ctx, username, public.trim(), Locale::En)
        .await
        .unwrap();

    let port = free_port();
    let served = Arc::clone(ctx);
    tokio::spawn(async move {
        gitquarry_core::git::ssh::run_server(&format!("127.0.0.1:{port}"), served)
            .await
            .unwrap();
    });
    let listening = tokio::time::timeout(Duration::from_secs(30), async {
        while tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    listening.await.expect("the ssh server never listened");
    (key, port)
}

/// What the clients of one key say, printed if the test fails. Declare it after
/// the test's directory, which has to outlive it.
pub(super) struct SshLog(PathBuf);

impl SshLog {
    pub(super) fn of(key: &Path) -> Self {
        SshLog(key.with_extension("log"))
    }

    /// For what the server sends to a client's stderr.
    fn writer(&self) -> std::fs::File {
        std::fs::File::options()
            .create(true)
            .append(true)
            .open(&self.0)
            .unwrap()
    }
}

impl Drop for SshLog {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let said = std::fs::read(&self.0).unwrap_or_default();
            eprintln!("ssh said:\n{}", String::from_utf8_lossy(&said));
        }
    }
}

/// The `ssh` a `git push` to `repo` runs, for the test to kill.
fn receive_pack(key: &Path, port: u16, repo: &str) -> Child {
    receive_pack_command(key, port, repo)
        .stdout(Stdio::null())
        .stderr(SshLog::of(key).writer())
        .spawn()
        .unwrap()
}

pub(super) fn receive_pack_command(key: &Path, port: u16, repo: &str) -> Command {
    let mut ssh = Command::new("ssh");
    // Its own messages go to the log, so stderr has only what the server says.
    ssh.arg("-E").arg(&SshLog::of(key).0);
    ssh.args(["-F", "/dev/null", "-i"])
        .arg(key)
        .args(["-p", &port.to_string()])
        .args([
            "-o",
            "IdentitiesOnly=yes",
            "-o",
            "BatchMode=yes",
            "-o",
            "LogLevel=DEBUG1",
        ])
        .args(["-o", "StrictHostKeyChecking=no", "-o", "UserKnownHostsFile=/dev/null"])
        .args(["git@127.0.0.1", &format!("git-receive-pack '{repo}'")])
        .stdin(Stdio::piped())
        .kill_on_drop(true);
    ssh
}

/// Returns once the server has seen the connection close.
async fn leave(ctx: &AppContext, mut client: Child) {
    client.kill().await.unwrap();
    let noticed = tokio::time::timeout(Duration::from_secs(30), async {
        while ctx.shutdown.in_flight().ssh_sessions > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    noticed.await.expect("the server never noticed that the client left");
}

#[tokio::test]
async fn a_push_over_ssh_whose_client_left_is_announced_and_indexed() {
    if !tools_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (ctx, url, work) = repo_with_trunk_and_side(dir.path()).await;
    let old = git(work.path(), &["rev-parse", "trunk"]).await;
    git(work.path(), &["switch", "-q", "trunk"]).await;
    let new = work.commit(&[("b.rs", "fn b() {}\n")], "second").await;
    // Its objects first, since `push_body` holds none.
    git(work.path(), &["push", "-q", &url, "trunk:refs/heads/next"]).await;
    let (key, port) = serve_ssh(dir.path(), &ctx, "alice").await;
    let _log = SshLog::of(&key);
    let mirror = mirror_path(&ctx).await;
    let gate = stall_hook(&mirror);
    let pushes = watch_pushes(&ctx);

    let mut client = receive_pack(&key, port, "alice/proj");
    let mut commands = vec![format!("{old} {new} refs/heads/trunk")];
    // Git answers a line per ref: more than a pipe holds, so it can only finish
    // if somebody still reads it.
    let (zero, long) = ("0".repeat(new.len()), "x".repeat(180));
    commands.extend((0..500).map(|i| format!("{zero} {new} refs/tags/{long}-{i}")));
    let body = push_body(&work, &commands);
    let mut stdin = client.stdin.take().unwrap();
    stdin.write_all(&body).await.unwrap();
    stdin.flush().await.unwrap();
    stalled(&mirror).await;
    leave(&ctx, client).await;
    std::fs::remove_file(&gate).unwrap();

    assert_announced_and_indexed(dir.path(), &ctx, pushes, &new).await;
}

#[tokio::test]
async fn a_repo_whose_first_push_left_while_it_was_created_is_whole() {
    if !tools_available() {
        return;
    }
    for suffix in ["/refs.json", "/.conf/config.json"] {
        let dir = tempfile::tempdir().unwrap();
        let base = server_ctx(dir.path()).await;
        let held = HeldWrite::over(Arc::clone(&base.backend));
        let ctx = Arc::new(AppContext {
            backend: held.clone(),
            push_create: Some(Visibility::Private),
            ..base
        });
        gitquarry_test_support::user(&ctx, "alice", false).await;
        let (key, port) = serve_ssh(dir.path(), &ctx, "alice").await;
        let _log = SshLog::of(&key);

        held.arm(suffix);
        let mut client = receive_pack(&key, port, "alice/fresh");
        let reached = tokio::time::timeout(Duration::from_secs(30), held.reached());
        reached.await.expect("the push never got to the write");
        client.kill().await.unwrap();
        // The session is busy with the write, so nothing here can see when the
        // closed connection reaches the server.
        tokio::time::sleep(Duration::from_millis(500)).await;
        held.let_go();

        let whole = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Some(made) = ctx.resolve_repo("alice/fresh").await.unwrap()
                    && made.remote.exists().await.unwrap()
                    && let Some((config, _etag)) = made.remote.find_repo_config().await.unwrap()
                {
                    break config;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let config = whole.await.unwrap_or_else(|_| panic!("cut at {suffix}"));
        assert_eq!(config.full_name, "alice/fresh");
        assert!(config.owner.is_some());
    }
}

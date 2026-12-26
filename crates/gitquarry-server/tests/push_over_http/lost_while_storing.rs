//! A push whose hook has checked everything and is packing what it uploads,
//! with what let it through taken away by another process meanwhile: its refs
//! don't move.

use super::abandoned_ssh_push::{SshLog, serve_ssh, tools_available};
use super::late_body::{Loss, World, lose, world_on};
use super::server_ctx;
use axum::Json;
use gitquarry_core::app::{AppContext, FederationLink};
use gitquarry_core::domain::repo;
use gitquarry_i18n::Locale;
use gitquarry_test_support::git;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Where the hook of a [`paused_world`] stops: at its first `git pack-objects`
/// once `pause` is there, until `go` is.
struct Pause(PathBuf);

impl Pause {
    /// The `gitquarry` a hook runs, whose `git` stops here.
    fn exe(dir: &Path) -> (Self, PathBuf) {
        let bin = dir.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let path = std::env::var_os("PATH").unwrap();
        let git = std::env::split_paths(&path)
            .map(|dir| dir.join("git"))
            .find(|git| git.is_file())
            .unwrap();
        let (at, git) = (dir.display(), git.display());
        write_script(
            &bin.join("git"),
            &format!(
                "case \" $* \" in *' pack-objects '*)\n\
                 if [ -e '{at}/pause' ]; then\n\
                 touch '{at}/reached'\n\
                 while [ ! -e '{at}/go' ]; do sleep 0.05; done\n\
                 fi;;\n\
                 esac\n\
                 exec '{git}' \"$@\""
            ),
        );
        let exe = dir.join("gitquarry");
        let real = env!("CARGO_BIN_EXE_gitquarry");
        write_script(&exe, &format!("PATH='{at}/bin':$PATH exec '{real}' \"$@\""));
        (Pause(dir.to_path_buf()), exe)
    }

    fn arm(&self) {
        std::fs::write(self.0.join("pause"), "").unwrap();
    }

    async fn reached(&self) {
        while !self.0.join("reached").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn let_go(&self) {
        std::fs::write(self.0.join("go"), "").unwrap();
    }
}

fn write_script(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

async fn paused_world() -> (World, Pause) {
    let dir = tempfile::tempdir().unwrap();
    let (pause, exe_path) = Pause::exe(dir.path());
    let server = AppContext {
        exe_path,
        ..server_ctx(dir.path()).await
    };
    (world_on(dir, server).await, pause)
}

struct Pushed {
    output: Output,
    landed: bool,
}

/// Pushes a new commit to `side` at `url`, with `first` done while the hook is
/// packing it.
async fn push(
    w: &World,
    pause: &Pause,
    url: &str,
    ssh_command: Option<&str>,
    first: impl Future<Output = ()>,
) -> Pushed {
    git(w.work.path(), &["switch", "-q", "side"]).await;
    let new = w.work.commit(&[("a.txt", "two\n")], "second").await;
    pause.arm();
    let mut client = tokio::process::Command::new("git");
    client
        .current_dir(w.work.path())
        .args(["push", url, "side"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    if let Some(command) = ssh_command {
        client.env("GIT_SSH_COMMAND", command);
    }
    let mut pushed = std::pin::pin!(client.output());
    tokio::select! {
        early = &mut pushed => panic!("over before anything was packed: {early:?}"),
        () = pause.reached() => {}
    }
    first.await;
    pause.let_go();
    Pushed {
        output: pushed.await.unwrap(),
        landed: w.side().await == new,
    }
}

impl Pushed {
    fn assert_judged(&self, what: impl std::fmt::Debug, refused_for: Option<&str>) {
        let told = String::from_utf8_lossy(&self.output.stderr);
        assert_eq!(self.landed, refused_for.is_none(), "{what:?}: {told}");
        assert_eq!(self.output.status.success(), refused_for.is_none(), "{what:?}: {told}");
        if let Some(reason) = refused_for {
            assert!(told.contains(reason), "{what:?}: {told}");
        }
    }
}

fn refused_for(loss: Loss) -> Option<&'static str> {
    match loss {
        Loss::Nothing | Loss::Name => None,
        _ => Some("nothing was written"),
    }
}

fn url_of(w: &World, credentials: &str) -> String {
    let (_, address) = w.url.split_once('@').unwrap();
    format!("http://{}@{address}", credentials.replace(' ', "%20"))
}

#[tokio::test]
async fn a_push_over_http_lands_only_if_it_still_may_once_its_pack_is_stored() {
    for loss in [
        Loss::Nothing,
        Loss::Name,
        Loss::Token,
        Loss::Password,
        Loss::Account,
        Loss::Successor,
        Loss::Grant,
        Loss::Archived,
        Loss::Repo,
    ] {
        let (w, pause) = paused_world().await;
        let url = url_of(&w, &w.credentials(loss).await);

        let pushed = push(&w, &pause, &url, None, lose(&w.elsewhere, &w.proj, loss)).await;

        pushed.assert_judged(loss, refused_for(loss));
    }
}

/// Skipped (not failed) without `ssh`/`ssh-keygen` on `PATH`.
#[tokio::test]
async fn a_push_over_ssh_lands_only_if_it_still_may_once_its_pack_is_stored() {
    if !tools_available() {
        return;
    }
    for loss in [
        Loss::Nothing,
        Loss::Name,
        Loss::Key,
        Loss::Account,
        Loss::Successor,
        Loss::Grant,
        Loss::Archived,
        Loss::Repo,
    ] {
        let (w, pause) = paused_world().await;
        let (key, port) = serve_ssh(w.dir.path(), &w.server, "bob").await;
        let _log = SshLog::of(&key);
        let ssh = format!(
            "ssh -E '{0}.log' -F /dev/null -i '{0}' -o IdentitiesOnly=yes -o BatchMode=yes -o LogLevel=DEBUG1 \
             -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null",
            key.display()
        );
        let url = format!("ssh://git@127.0.0.1:{port}/alice/proj");

        let pushed = push(&w, &pause, &url, Some(&ssh), lose(&w.elsewhere, &w.proj, loss)).await;

        pushed.assert_judged(loss, refused_for(loss));
    }
}

#[tokio::test]
async fn a_branch_protected_while_its_pack_is_stored_does_not_move() {
    let (w, pause) = paused_world().await;
    let url = url_of(&w, &w.credentials(Loss::Nothing).await);
    let protect = async {
        let _ = repo::set_protected_branches(&w.elsewhere, &w.proj, "side", Locale::En)
            .await
            .unwrap();
    };

    let pushed = push(&w, &pause, &url, None, protect).await;

    pushed.assert_judged("protected", Some("only an owner may push directly"));
}

/// The hook asks federation by itself, from the `[federation]` of its config.
#[tokio::test]
async fn a_push_with_a_federation_token_revoked_while_its_pack_is_stored_does_not_land() {
    for revoked in [false, true] {
        let live = Arc::new(AtomicBool::new(true));
        let answers = Arc::clone(&live);
        let federation = axum::Router::new().fallback(move |asked: String| {
            // Alice's password is asked about too.
            let ok = asked.contains("token_") && answers.load(Ordering::SeqCst);
            async move { Json(serde_json::json!({"ok": ok, "username": "bob", "write": true})) }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, federation).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let (pause, exe_path) = Pause::exe(dir.path());
        let server = server_ctx(dir.path()).await;
        let mut toml = std::fs::read_to_string(&server.config_path).unwrap();
        toml.push_str(&format!(
            "[federation]\ninternal_bind = \"127.0.0.1:1\"\ninternal_token = \"{}\"\nfederation_url = \"http://{address}\"\n",
            "t".repeat(64)
        ));
        std::fs::write(&server.config_path, toml).unwrap();
        let server = AppContext {
            exe_path,
            federation: Some(FederationLink {
                base_url: format!("http://{address}"),
                internal_token: "t".repeat(64),
                http: gitquarry_wire::ipc::loopback_client().unwrap(),
                peer_transport: gitquarry_core::peer_guard::PeerTransport::SecureOnly,
            }),
            ..server
        };
        let w = world_on(dir, server).await;
        let url = url_of(&w, &format!("token_{}:", "ab".repeat(20)));

        let revoke = async { live.store(!revoked, Ordering::SeqCst) };
        let pushed = push(&w, &pause, &url, None, revoke).await;

        pushed.assert_judged(revoked, revoked.then_some("nothing was written"));
    }
}

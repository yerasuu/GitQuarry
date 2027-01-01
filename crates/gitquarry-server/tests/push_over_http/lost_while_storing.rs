//! A push whose hook has checked everything and is packing what it uploads,
//! with what let it through taken away by another process meanwhile: its refs
//! don't move.

use super::abandoned_ssh_push::{SshLog, serve_ssh, tools_available};
use super::late_body::{Loss, World, lose, world, world_on};
use super::server_ctx;
use axum::Json;
use gitquarry_core::app::{AppContext, FederationLink};
use gitquarry_core::auth::domain::pat::{self, Edit, EditOutcome, Widening};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::settings;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{PASSWORD, git, set_admin};
use gitquarry_wire::Uid;
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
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

fn ssh_command(key: &Path) -> String {
    format!(
        "ssh -E '{0}.log' -F /dev/null -i '{0}' -o IdentitiesOnly=yes -o BatchMode=yes -o LogLevel=DEBUG1 \
         -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null",
        key.display()
    )
}

async fn protect(w: &World, branch: &str) {
    let _ = repo::set_protected_branches(&w.elsewhere, &w.proj, branch, Locale::En)
        .await
        .unwrap();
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
        let ssh = ssh_command(&key);
        let url = format!("ssh://git@127.0.0.1:{port}/alice/proj");

        let pushed = push(&w, &pause, &url, Some(&ssh), lose(&w.elsewhere, &w.proj, loss)).await;

        pushed.assert_judged(loss, refused_for(loss));
    }
}

#[tokio::test]
async fn a_branch_protected_while_its_pack_is_stored_does_not_move() {
    let (w, pause) = paused_world().await;
    let url = url_of(&w, &w.credentials(Loss::Nothing).await);

    let pushed = push(&w, &pause, &url, None, protect(&w, "side")).await;

    pushed.assert_judged("protected", Some("only an owner may push directly"));
}

#[tokio::test]
async fn a_token_lowered_while_its_pack_is_stored_does_not_move_a_protected_branch() {
    for lowered in [false, true] {
        let (w, pause) = paused_world().await;
        protect(&w, "side").await;
        let (token, secret) = w.token("alice", Permission::Owner).await;
        let url = url_of(&w, &format!("alice:{secret}"));
        let lower = async {
            if !lowered {
                return;
            }
            let change = Edit {
                repos: Some(BTreeMap::from([(w.proj.uid.clone(), Permission::Developer)])),
                ..Edit::default()
            };
            let edited = pat::edit(
                &w.elsewhere,
                &token.owner_uid,
                token.uid.as_str(),
                &change,
                Widening::Refused,
            )
            .await;
            assert!(matches!(edited, Ok(EditOutcome::Edited(_))), "{edited:?}");
        };

        let pushed = push(&w, &pause, &url, None, lower).await;

        pushed.assert_judged(lowered, lowered.then_some("this token's ceiling is lower"));
    }
}

/// `git push url refspecs`: whether it was taken, and what the client was told.
async fn push_plainly(w: &World, url: &str, ssh_command: Option<&str>, refspec: &str) -> (bool, String) {
    let mut client = tokio::process::Command::new("git");
    client
        .current_dir(w.work.path())
        .args(["push", url, refspec])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    if let Some(command) = ssh_command {
        client.env("GIT_SSH_COMMAND", command);
    }
    let output = client.output().await.unwrap();
    let told = String::from_utf8_lossy(&output.stderr).into_owned();
    (output.status.success(), told)
}

#[tokio::test]
async fn an_owners_token_below_owner_pushes_to_no_protected_ref() {
    let w = world().await;
    protect(&w, "side").await;
    let (mut config, etag) = w.proj.remote.get_repo_config().await.unwrap();
    config.protected_branches.insert("hotfix".to_string());
    config.protected_tags.insert("lts".to_string());
    let backend = w.elsewhere.backend();
    let _ = settings::put_repo_config(
        backend.as_ref(),
        w.proj.uid.as_str(),
        &config,
        etag.as_deref(),
        &w.elsewhere.cipher,
    )
    .await
    .unwrap();
    git(w.work.path(), &["switch", "-q", "side"]).await;
    w.work.commit(&[("a.txt", "two\n")], "second").await;
    let before = w.proj.remote.get_latest_manifest().await.unwrap().0.refs;
    let refspecs = ["side", "side:refs/heads/hotfix", "side:refs/tags/lts"];

    for ceiling in [Permission::Developer, Permission::Maintainer] {
        let (_, secret) = w.token("alice", ceiling).await;
        let url = url_of(&w, &format!("alice:{secret}"));
        for refspec in refspecs {
            let (taken, told) = push_plainly(&w, &url, None, refspec).await;
            assert!(!taken, "{ceiling:?} {refspec}: {told}");
            assert!(
                told.contains("this token's ceiling is lower"),
                "{ceiling:?} {refspec}: {told}"
            );
        }
    }
    assert_eq!(w.proj.remote.get_latest_manifest().await.unwrap().0.refs, before);

    let (_, secret) = w.token("alice", Permission::Developer).await;
    let url = url_of(&w, &format!("alice:{secret}"));
    let (taken, told) = push_plainly(&w, &url, None, "side:refs/heads/free").await;
    assert!(taken, "{told}");
    let (_, secret) = w.token("alice", Permission::Owner).await;
    let url = url_of(&w, &format!("alice:{secret}"));
    for refspec in refspecs {
        let (taken, told) = push_plainly(&w, &url, None, refspec).await;
        assert!(taken, "{refspec}: {told}");
    }
}

/// A password and an SSH key have no ceiling of their own. Skipped (not failed)
/// without `ssh`/`ssh-keygen` on `PATH`.
#[tokio::test]
async fn an_owner_pushes_to_a_protected_branch_by_password_or_key() {
    if !tools_available() {
        return;
    }
    let w = world().await;
    protect(&w, "side").await;
    git(w.work.path(), &["switch", "-q", "side"]).await;
    w.work.commit(&[("a.txt", "two\n")], "second").await;
    let (taken, told) = push_plainly(&w, &w.url, None, "side").await;
    assert!(taken, "{told}");

    let new = w.work.commit(&[("a.txt", "three\n")], "third").await;
    let (key, port) = serve_ssh(w.dir.path(), &w.server, "alice").await;
    let _log = SshLog::of(&key);
    let url = format!("ssh://git@127.0.0.1:{port}/alice/proj");
    let (taken, told) = push_plainly(&w, &url, Some(&ssh_command(&key)), "side").await;
    assert!(taken, "{told}");
    assert_eq!(w.side().await, new);
}

/// An instance admin who is only a developer on the repo: what an admin may do on any
/// repo comes with their password and their key, never with a token.
#[tokio::test]
async fn an_admins_token_pushes_to_a_protected_ref_only_by_their_role_in_the_repo() {
    let live = Arc::new(AtomicBool::new(true));
    let (w, _pause, federation_token) = federated_world(&live).await;
    protect(&w, "side").await;
    set_admin(&w.elsewhere, "bob", true).await;
    git(w.work.path(), &["switch", "-q", "side"]).await;
    let new = w.work.commit(&[("a.txt", "two\n")], "second").await;
    let before = w.side().await;

    let (_, secret) = w.token("bob", Permission::Owner).await;
    for (what, credentials) in [("git", format!("bob:{secret}")), ("federation", federation_token)] {
        let url = url_of(&w, &credentials);
        let (taken, told) = push_plainly(&w, &url, None, "side").await;
        assert!(!taken, "{what}: {told}");
        assert!(told.contains("only an owner may push directly"), "{what}: {told}");
        // The token itself is good for the rest of the repo.
        let (taken, told) = push_plainly(&w, &url, None, &format!("side:refs/heads/{what}")).await;
        assert!(taken, "{what}: {told}");
    }
    assert_eq!(w.side().await, before);

    let url = url_of(&w, &format!("bob:{PASSWORD}"));
    let (taken, told) = push_plainly(&w, &url, None, "side").await;
    assert!(taken, "{told}");
    assert_eq!(w.side().await, new);

    if tools_available() {
        let newer = w.work.commit(&[("a.txt", "three\n")], "third").await;
        let (key, port) = serve_ssh(w.dir.path(), &w.server, "bob").await;
        let _log = SshLog::of(&key);
        let url = format!("ssh://git@127.0.0.1:{port}/alice/proj");
        let (taken, told) = push_plainly(&w, &url, Some(&ssh_command(&key)), "side").await;
        assert!(taken, "{told}");
        assert_eq!(w.side().await, newer);
    }
}

/// [`paused_world`] with a federation that knows one token while `live`, bob's to
/// write, and the credentials it goes by. The hook asks federation by itself, from
/// the `[federation]` of its config.
async fn federated_world(live: &Arc<AtomicBool>) -> (World, Pause, String) {
    let answers = Arc::clone(live);
    // Federation has to be up before there are accounts.
    let bob = Arc::new(OnceLock::new());
    let owner = Arc::clone(&bob);
    let federation = axum::Router::new().fallback(move |asked: String| {
        // Passwords are asked about too.
        let ok = asked.contains("token_") && answers.load(Ordering::SeqCst);
        let uid = owner.get().map_or("", Uid::as_str);
        let answer = serde_json::json!({"ok": ok, "username": "bob", "owner_uid": uid, "write": true});
        async move { Json(answer) }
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
    bob.set(w.uid_of("bob").await).unwrap();
    (w, pause, format!("token_{}:", "ab".repeat(20)))
}

#[tokio::test]
async fn a_push_with_a_federation_token_revoked_while_its_pack_is_stored_does_not_land() {
    for revoked in [false, true] {
        let live = Arc::new(AtomicBool::new(true));
        let (w, pause, credentials) = federated_world(&live).await;
        let url = url_of(&w, &credentials);

        let revoke = async { live.store(!revoked, Ordering::SeqCst) };
        let pushed = push(&w, &pause, &url, None, revoke).await;

        pushed.assert_judged(revoked, revoked.then_some("nothing was written"));
    }
}

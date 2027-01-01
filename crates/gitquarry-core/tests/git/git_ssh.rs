//! Drives `git::ssh::run_server` over a real socket with the system `ssh`
//! client and `git`, so every assertion goes through pubkey auth, exec
//! parsing and the permission gate exactly as a remote user hits them.
//! Skipped (not failed) if `ssh`/`ssh-keygen` isn't on `PATH`, same
//! tolerance `gitquarry-gpg`'s tests have for `gpg`.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::group;
use gitquarry_core::auth::domain::user::{self, NewUser};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::settings;
use gitquarry_i18n::Locale;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

const REPO: &str = "team/proj";
/// What [`Server::move_repo`] calls [`REPO`].
const MOVED: &str = "owner/moved";

fn tools_available() -> bool {
    ["ssh", "ssh-keygen"]
        .iter()
        .all(|tool| std::process::Command::new(tool).arg("-V").output().is_ok())
}

struct Server {
    ctx: Arc<AppContext>,
    port: u16,
    // Held so the bucket and generated keys outlive every client call.
    _bucket: tempfile::TempDir,
    keys: tempfile::TempDir,
}

impl Server {
    async fn start() -> Self {
        Self::start_with(|_| ()).await
    }

    /// [`Self::start`] with a context `configure` changed first.
    async fn start_with(configure: impl FnOnce(&mut AppContext)) -> Self {
        let bucket = tempfile::tempdir().unwrap();
        let mut ctx = gitquarry_test_support::ctx(bucket.path());
        configure(&mut ctx);
        let ctx = Arc::new(ctx);
        gitquarry_test_support::repo(&ctx, REPO).await;

        let port = gitquarry_test_support::ssh_server(Arc::clone(&ctx)).await;

        Server {
            ctx,
            port,
            _bucket: bucket,
            keys: tempfile::tempdir().unwrap(),
        }
    }

    /// Creates `username` with a fresh ed25519 key and, if `perm` is set,
    /// that grant on [`REPO`]; returns the private key's path.
    async fn add_user(&self, username: &str, perm: Option<Permission>) -> PathBuf {
        let key = self.keys.path().join(username);
        let status = std::process::Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-C", username, "-f"])
            .arg(&key)
            .status()
            .unwrap();
        assert!(status.success());
        let pubkey = std::fs::read_to_string(key.with_extension("pub")).unwrap();

        let _ = user::create(
            &self.ctx,
            NewUser {
                username,
                email: None,
                pubkey: None,
                password_plain: None,
                is_admin: false,
                repos_field: "",
                locale: Locale::En,
            },
            &mut Vec::new(),
        )
        .await
        .unwrap()
        .unwrap();
        let _ = user::add_pubkey(&self.ctx, username, pubkey.trim(), Locale::En)
            .await
            .unwrap();
        if perm.is_some() {
            let _ = user::set_repo_perm(&self.ctx, username, REPO, perm, Locale::En)
                .await
                .unwrap();
        }
        key
    }

    fn ssh_args(&self, key: &Path) -> Vec<String> {
        vec![
            "-F".into(),
            "/dev/null".into(),
            "-i".into(),
            key.display().to_string(),
            "-p".into(),
            self.port.to_string(),
            "-o".into(),
            "IdentitiesOnly=yes".into(),
            "-o".into(),
            "StrictHostKeyChecking=no".into(),
            "-o".into(),
            "UserKnownHostsFile=/dev/null".into(),
            "-o".into(),
            "BatchMode=yes".into(),
            "-o".into(),
            "LogLevel=ERROR".into(),
        ]
    }

    fn ssh(&self, key: &Path, exec: &str) -> Command {
        let mut cmd = Command::new("ssh");
        cmd.args(self.ssh_args(key))
            .arg("git@127.0.0.1")
            .arg(exec)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cmd
    }

    /// Runs `exec` and immediately answers the ref advertisement with a
    /// flush-pkt: "want nothing" for upload-pack, "update nothing" for
    /// receive-pack, so either succeeds for anyone the server let through
    /// without touching the repo (or running the pre-receive hook).
    async fn exec(&self, key: &Path, exec: &str) -> Output {
        let mut child = self.ssh(key, exec).spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"0000").await.unwrap();
        drop(stdin);
        tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
            .await
            .unwrap()
            .unwrap()
    }

    async fn git(&self, key: &Path, args: &[&str]) -> Output {
        let ssh_command = format!("ssh {}", self.ssh_args(key).join(" "));
        let fut = Command::new("git")
            .env("GIT_SSH_COMMAND", ssh_command)
            .args(args)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output();
        tokio::time::timeout(Duration::from_secs(30), fut)
            .await
            .unwrap()
            .unwrap()
    }

    /// Moves [`REPO`] to [`MOVED`], under a new owner.
    async fn move_repo(&self) {
        self.move_from(REPO).await;
    }

    /// Moves `former` to [`MOVED`], under a new owner.
    async fn move_from(&self, former: &str) {
        let owner = gitquarry_test_support::account(&self.ctx, "owner", None).await.uid;
        let resolved = self.ctx.resolve_repo(former).await.unwrap().unwrap();
        gitquarry_core::domain::repo::rename(
            &self.ctx,
            &resolved,
            former,
            MOVED,
            gitquarry_core::storage::entities::OwnerRef::User(owner),
            None,
            Locale::En,
        )
        .await
        .unwrap()
        .unwrap();
    }

    fn url(&self, path: &str) -> String {
        format!("ssh://git@127.0.0.1:{}/{path}", self.port)
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The server's reason goes out as extended data just before the channel
/// failure, but OpenSSH exits on that failure without flushing it, so the
/// refusal itself is all a real client observes. Matching OpenSSH's own
/// wording tells it apart from an auth or transport failure.
fn assert_refused(out: &Output) {
    assert!(!out.status.success());
    assert!(
        stderr(out).contains("exec request failed"),
        "not an exec refusal: {}",
        stderr(out)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn git_ls_remote_sends_a_quoted_path_that_reaches_the_repo() {
    if !tools_available() {
        return;
    }
    let server = Server::start().await;
    let key = server.add_user("rita", Some(Permission::Reporter)).await;

    let out = server.git(&key, &["ls-remote", &server.url(REPO)]).await;
    assert!(out.status.success(), "ls-remote failed: {}", stderr(&out));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unquoted_path_reaches_the_repo_too() {
    if !tools_available() {
        return;
    }
    let server = Server::start().await;
    let key = server.add_user("rita", Some(Permission::Reporter)).await;

    let out = server.exec(&key, &format!("git-upload-pack /{REPO}")).await;
    assert!(out.status.success(), "upload-pack failed: {}", stderr(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("capabilities^{}"),
        "no ref advertisement in {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_quoted_path_with_an_escaped_single_quote_is_refused() {
    if !tools_available() {
        return;
    }
    let server = Server::start().await;
    let key = server.add_user("rita", Some(Permission::Reporter)).await;

    // Unquoting `'\''` can only ever yield a name containing `'`, which no
    // repo name may hold, so refusal is the one outcome a client can see.
    let out = server.exec(&key, r"git-upload-pack '/team/a'\''b'").await;
    assert_refused(&out);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_service_is_refused() {
    if !tools_available() {
        return;
    }
    let server = Server::start().await;
    let key = server.add_user("rita", Some(Permission::Reporter)).await;

    let out = server.exec(&key, "git-upload-archive '/x'").await;
    assert_refused(&out);

    let out = server.exec(&key, "just-a-word").await;
    assert_refused(&out);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reporter_can_fetch_but_not_push() {
    if !tools_available() {
        return;
    }
    let server = Server::start().await;
    let key = server.add_user("rita", Some(Permission::Reporter)).await;

    let out = server.exec(&key, &format!("git-upload-pack '/{REPO}'")).await;
    assert!(out.status.success(), "upload-pack failed: {}", stderr(&out));

    let out = server.exec(&key, &format!("git-receive-pack '/{REPO}'")).await;
    assert_refused(&out);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_developer_can_push() {
    if !tools_available() {
        return;
    }
    let server = Server::start().await;
    let key = server.add_user("dev", Some(Permission::Developer)).await;

    let out = server.exec(&key, &format!("git-receive-pack '/{REPO}'")).await;
    assert!(out.status.success(), "receive-pack failed: {}", stderr(&out));
    assert!(String::from_utf8_lossy(&out.stdout).contains("report-status"));
}

/// Another process took the grant away, or deleted the repo, and the server's cache still
/// has both as they were.
#[tokio::test(flavor = "multi_thread")]
async fn a_push_goes_by_the_grant_and_the_repo_as_stored_now() {
    if !tools_available() {
        return;
    }
    for delete_repo in [false, true] {
        let mut bucket = None;
        let server = Server::start_with(|ctx| {
            let direct = Arc::clone(&ctx.backend);
            ctx.backend = Arc::new(s3db::CachedBackend::new(
                Arc::clone(&direct),
                s3db::CacheConfig::default(),
            ));
            bucket = Some(direct);
        })
        .await;
        let elsewhere = AppContext {
            backend: bucket.unwrap(),
            cipher: Arc::clone(&server.ctx.cipher),
            ..gitquarry_test_support::ctx(&server.keys.path().join("elsewhere"))
        };
        let key = server.add_user("dev", Some(Permission::Developer)).await;
        let push = format!("git-receive-pack '/{REPO}'");
        let out = server.exec(&key, &push).await;
        assert!(out.status.success(), "receive-pack failed: {}", stderr(&out));

        let resolved = elsewhere.resolve_repo(REPO).await.unwrap().unwrap();
        if delete_repo {
            let (mut config, etag) = resolved.remote.get_repo_config().await.unwrap();
            config.deleted_at = Some(1);
            let (backend, uid) = (elsewhere.backend(), resolved.uid.as_str());
            let _ = settings::put_repo_config(backend.as_ref(), uid, &config, etag.as_deref(), &elsewhere.cipher)
                .await
                .unwrap();
        } else {
            let _ = repo::set_permission(&elsewhere, &resolved.uid, "dev", None, Locale::En)
                .await
                .unwrap();
        }

        assert_refused(&server.exec(&key, &push).await);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guest_cannot_even_fetch() {
    if !tools_available() {
        return;
    }
    let server = Server::start().await;
    let key = server.add_user("gus", Some(Permission::Guest)).await;

    let out = server.git(&key, &["ls-remote", &server.url(REPO)]).await;
    assert_refused(&out);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_hanging_up_mid_session_leaves_the_server_serving() {
    if !tools_available() {
        return;
    }
    let server = Server::start().await;
    let key = server.add_user("rita", Some(Permission::Reporter)).await;

    // Killed while upload-pack is still waiting for its wants, so the
    // server sees the TCP connection drop rather than a clean close.
    let mut child = server.ssh(&key, &format!("git-upload-pack '/{REPO}'")).spawn().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut first = [0u8; 4];
    tokio::time::timeout(Duration::from_secs(30), stdout.read_exact(&mut first))
        .await
        .unwrap()
        .unwrap();
    child.kill().await.unwrap();

    let out = server.git(&key, &["ls-remote", &server.url(REPO)]).await;
    assert!(
        out.status.success(),
        "ls-remote after a hangup failed: {}",
        stderr(&out)
    );
}

/// Without its config nothing says whether the repo is deleted or archived,
/// so a grant alone must not open it.
#[tokio::test(flavor = "multi_thread")]
async fn a_repo_that_lost_its_config_can_neither_be_fetched_nor_pushed_to() {
    if !tools_available() {
        return;
    }
    let server = Server::start().await;
    let key = server.add_user("dora", Some(Permission::Developer)).await;
    for service in ["git-upload-pack", "git-receive-pack"] {
        let out = server.exec(&key, &format!("{service} '{REPO}'")).await;
        assert!(out.status.success(), "{service}: {}", stderr(&out));
    }

    let uid = server.ctx.resolve_repo(REPO).await.unwrap().unwrap().uid;
    let config = format!("repos/{uid}/.conf/config.json");
    let _ = server.ctx.backend().delete(&config).await.unwrap();
    for service in ["git-upload-pack", "git-receive-pack"] {
        assert_refused(&server.exec(&key, &format!("{service} '{REPO}'")).await);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fetch_under_a_former_name_is_served_to_who_can_read_the_repo() {
    if !tools_available() {
        return;
    }
    let server = Server::start().await;
    let reader = server.add_user("rita", Some(Permission::Reporter)).await;
    let stranger = server.add_user("eve", None).await;
    server.move_repo().await;

    let out = server.git(&reader, &["ls-remote", &server.url(REPO)]).await;
    assert!(out.status.success(), "ls-remote failed: {}", stderr(&out));

    let out = server.git(&stranger, &["ls-remote", &server.url(REPO)]).await;
    assert_refused(&out);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_under_a_former_name_is_refused() {
    if !tools_available() {
        return;
    }
    let server = Server::start().await;
    let key = server.add_user("dev", Some(Permission::Developer)).await;
    server.move_repo().await;

    let out = server.exec(&key, &format!("git-receive-pack '/{REPO}'")).await;
    assert_refused(&out);

    let out = server.exec(&key, &format!("git-receive-pack '/{MOVED}'")).await;
    assert!(out.status.success(), "receive-pack failed: {}", stderr(&out));
}

/// The group `crew` with one repo, `crew/proj`, that was moved to [`MOVED`]:
/// `boss` owns the group and `dev` is a developer in it. Both may push to the
/// repo under its new name.
async fn a_group_with_a_moved_repo(server: &Server) -> (PathBuf, PathBuf) {
    let boss = server.add_user("boss", None).await;
    let dev = server.add_user("dev", None).await;
    let backend = server.ctx.backend();
    let (user, _etag) = access::get_user(backend.as_ref(), &server.ctx.cipher, "boss")
        .await
        .unwrap();
    let _ = group::create(&server.ctx, "crew", None, user.unwrap().uid, None, Locale::En)
        .await
        .unwrap()
        .unwrap();
    let (crew, etag) = access::get_group(backend.as_ref(), &server.ctx.cipher, "crew")
        .await
        .unwrap();
    let mut crew = crew.unwrap();
    group::set_member(&server.ctx, &mut crew, "dev", "developer", Locale::En)
        .await
        .unwrap();
    let _ = access::put_group(backend.as_ref(), &server.ctx.cipher, &crew, etag.as_deref())
        .await
        .unwrap();

    let moved = gitquarry_test_support::repo(&server.ctx, "crew/proj").await;
    for username in ["boss", "dev"] {
        let _ = repo::set_permission(
            &server.ctx,
            &moved.uid,
            username,
            Some(Permission::Developer),
            Locale::En,
        )
        .await
        .unwrap();
    }
    server.move_from("crew/proj").await;
    (boss, dev)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_creates_a_repo_under_a_former_name_for_the_owner_of_its_namespace_only() {
    if !tools_available() {
        return;
    }
    let server = Server::start_with(|ctx| ctx.push_create = Some(Visibility::Private)).await;
    let (boss, dev) = a_group_with_a_moved_repo(&server).await;
    let moved = server.ctx.resolve_repo(MOVED).await.unwrap().unwrap().uid;

    // A developer's push creates repos in the group too, but this one would
    // have reached the moved repo before.
    let out = server.exec(&dev, "git-receive-pack '/crew/proj'").await;
    assert_refused(&out);
    assert!(server.ctx.resolve_repo("crew/proj").await.unwrap().is_none());

    let out = server.exec(&boss, "git-receive-pack '/crew/proj'").await;
    assert!(out.status.success(), "receive-pack failed: {}", stderr(&out));

    let created = server.ctx.resolve_repo("crew/proj").await.unwrap().unwrap();
    assert_ne!(created.uid, moved);
    let backend = server.ctx.backend();
    let redirect = settings::repo_redirect(backend.as_ref(), &server.ctx.cipher, "crew/proj").await;
    assert_eq!(redirect.unwrap(), None, "the former name still redirects");
    let still = server.ctx.resolve_repo(MOVED).await.unwrap().unwrap().uid;
    assert_eq!(still, moved);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_under_a_former_name_creates_a_repo_in_the_pusher_s_own_namespace() {
    if !tools_available() {
        return;
    }
    let server = Server::start_with(|ctx| ctx.push_create = Some(Visibility::Private)).await;
    let key = server.add_user("dora", None).await;
    let moved = repo::create(&server.ctx, "dora/proj", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap()
        .uid;
    let _ = repo::set_permission(&server.ctx, &moved, "dora", Some(Permission::Reporter), Locale::En)
        .await
        .unwrap();
    server.move_from("dora/proj").await;

    // Reading creates nothing: the owner's fetch is still sent to the repo.
    let out = server.git(&key, &["ls-remote", &server.url("dora/proj")]).await;
    assert!(out.status.success(), "ls-remote failed: {}", stderr(&out));
    assert!(server.ctx.resolve_repo("dora/proj").await.unwrap().is_none());

    let out = server.exec(&key, "git-receive-pack '/dora/proj'").await;
    assert!(out.status.success(), "receive-pack failed: {}", stderr(&out));
    let created = server.ctx.resolve_repo("dora/proj").await.unwrap().unwrap();
    assert_ne!(created.uid, moved);
    // What is pushed to the remote of a private repo must not be published.
    let config = created.remote.get_repo_config().await.unwrap().0;
    assert_eq!(config.visibility, Visibility::Private);
}

/// Nothing would say whose the repo is, once somebody takes the namespace.
#[tokio::test(flavor = "multi_thread")]
async fn a_push_creates_no_repo_in_a_namespace_nobody_has() {
    if !tools_available() {
        return;
    }
    let server = Server::start_with(|ctx| ctx.push_create = Some(Visibility::Private)).await;
    let dora = server.add_user("dora", None).await;
    let backend = server.ctx.backend();
    let (account, etag) = access::get_user(backend.as_ref(), &server.ctx.cipher, "dora")
        .await
        .unwrap();
    let mut account = account.unwrap();
    account.default_permission = Some(Permission::Developer);
    let _ = access::put_user(backend.as_ref(), &server.ctx.cipher, &account, etag.as_deref())
        .await
        .unwrap();

    let out = server.exec(&dora, "git-receive-pack '/ghost/proj'").await;

    assert_refused(&out);
    assert!(server.ctx.resolve_repo("ghost/proj").await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_creates_no_repo_past_the_limit_but_for_an_admin() {
    if !tools_available() {
        return;
    }
    let server = Server::start_with(|ctx| {
        ctx.push_create = Some(Visibility::Private);
        ctx.max_repos_per_account = std::num::NonZeroU32::new(1);
    })
    .await;
    let dora = server.add_user("dora", None).await;
    let root = server.add_user("root", None).await;
    let backend = server.ctx.backend();
    let (account, etag) = access::get_user(backend.as_ref(), &server.ctx.cipher, "root")
        .await
        .unwrap();
    let account = gitquarry_core::auth::entities::User {
        is_admin: true,
        ..account.unwrap()
    };
    let _ = access::put_user(backend.as_ref(), &server.ctx.cipher, &account, etag.as_deref())
        .await
        .unwrap();

    for (key, name, created) in [
        (&dora, "dora/one", true),
        (&dora, "dora/two", false),
        (&root, "root/one", true),
        (&root, "root/two", true),
    ] {
        let out = server.exec(key, &format!("git-receive-pack '/{name}'")).await;
        if created {
            assert!(out.status.success(), "{name}: {}", stderr(&out));
        } else {
            assert_refused(&out);
        }
        assert_eq!(
            server.ctx.resolve_repo(name).await.unwrap().is_some(),
            created,
            "{name}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_owner_s_push_under_a_former_name_is_refused_without_push_create() {
    if !tools_available() {
        return;
    }
    let server = Server::start().await;
    let (boss, _dev) = a_group_with_a_moved_repo(&server).await;

    let out = server.exec(&boss, "git-receive-pack '/crew/proj'").await;

    assert_refused(&out);
    assert!(server.ctx.resolve_repo("crew/proj").await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repo_created_under_a_former_name_is_no_more_open_than_the_config_or_the_moved_repo() {
    use Visibility::{Limited, Private, Public, Unlisted};
    if !tools_available() {
        return;
    }
    let reader = Some(Permission::Reporter);
    for (configured, former, grant, expected) in [
        (Private, Public, reader, Private),
        (Public, Private, reader, Private),
        // The pusher lost access to the repo, but may still have a clone.
        (Public, Private, None, Private),
        (Private, Public, None, Private),
        (Limited, Unlisted, reader, Private),
        (Public, Public, reader, Public),
    ] {
        let case = format!("configured {configured}, moved {former}, grant {grant:?}");
        let server = Server::start_with(|ctx| ctx.push_create = Some(configured)).await;
        let key = server.add_user("dora", None).await;
        let moved = repo::create(&server.ctx, "dora/proj", None, None, None, former)
            .await
            .unwrap()
            .unwrap()
            .uid;
        if grant.is_some() {
            let _ = repo::set_permission(&server.ctx, &moved, "dora", grant, Locale::En)
                .await
                .unwrap();
        }
        server.move_from("dora/proj").await;

        let out = server.exec(&key, "git-receive-pack '/dora/proj'").await;

        assert!(out.status.success(), "{case}: {}", stderr(&out));
        let created = server.ctx.resolve_repo("dora/proj").await.unwrap().unwrap();
        assert_ne!(created.uid, moved, "{case}");
        let config = created.remote.get_repo_config().await.unwrap().0;
        assert_eq!(config.visibility, expected, "{case}");
        let still = server.ctx.resolve_repo(MOVED).await.unwrap().unwrap();
        let config = still.remote.get_repo_config().await.unwrap().0;
        assert_eq!(config.visibility, former, "{case}: the moved repo changed");
    }
}

/// A clone made before the move still pushes to the former name, whatever
/// became of the repo since.
#[tokio::test(flavor = "multi_thread")]
async fn a_repo_created_under_the_former_name_of_a_deleted_one_is_no_more_open_than_that_one() {
    use Visibility::{Private, Public};
    if !tools_available() {
        return;
    }
    let reader = Some(Permission::Reporter);
    for (configured, former, grant, expected) in [
        (Public, Private, reader, Private),
        (Public, Private, None, Private),
        (Private, Public, reader, Private),
        (Public, Public, reader, Public),
    ] {
        let case = format!("configured {configured}, deleted {former}, grant {grant:?}");
        let server = Server::start_with(|ctx| ctx.push_create = Some(configured)).await;
        let key = server.add_user("dora", None).await;
        let moved = repo::create(&server.ctx, "dora/proj", None, None, None, former)
            .await
            .unwrap()
            .unwrap()
            .uid;
        if grant.is_some() {
            let _ = repo::set_permission(&server.ctx, &moved, "dora", grant, Locale::En)
                .await
                .unwrap();
        }
        server.move_from("dora/proj").await;
        let resolved = server.ctx.resolve_repo(MOVED).await.unwrap().unwrap();
        repo::delete(&server.ctx, &resolved, MOVED).await.unwrap();

        // The deleted repo is given away to nobody by its former name.
        let out = server.git(&key, &["ls-remote", &server.url("dora/proj")]).await;
        assert!(!out.status.success(), "{case}: a deleted repo was served");

        let out = server.exec(&key, "git-receive-pack '/dora/proj'").await;

        assert!(out.status.success(), "{case}: {}", stderr(&out));
        let created = server.ctx.resolve_repo("dora/proj").await.unwrap().unwrap();
        assert_ne!(created.uid, moved, "{case}");
        let config = created.remote.get_repo_config().await.unwrap().0;
        assert_eq!(config.visibility, expected, "{case}");
    }
}

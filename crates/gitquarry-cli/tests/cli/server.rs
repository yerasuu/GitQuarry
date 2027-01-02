//! A real GitQuarry API on an ephemeral loopback port, over a fresh bucket
//! with real git history, and `gq` run against it as a subprocess with its
//! own temporary HOME.

use gitquarry_core::api;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain::pat::{self, Edit, EditOutcome, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::auth::token_permissions::{Level, Permissions, Subject};
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Work, git, serve_core_tracker_api, spawn_tracker};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

pub const REPO: &str = "alice/proj";

pub struct Server {
    pub ctx: Arc<AppContext>,
    pub url: String,
    /// A full-scope token of alice's naming [`REPO`].
    pub token: String,
    pub home: TempDir,
    alice: Uid,
    tracker: bool,
    _bucket: TempDir,
    work: Work,
}

/// One `gq` run.
pub struct Run {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Run {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| {
            panic!(
                "stdout is not one JSON document ({e}):\n{}\nstderr: {}",
                self.stdout, self.stderr
            )
        })
    }

    #[track_caller]
    pub fn ok(&self) -> &Run {
        assert_eq!(self.code, 0, "stdout: {}\nstderr: {}", self.stdout, self.stderr);
        self
    }

    #[track_caller]
    pub fn exits(&self, code: i32) -> &Run {
        assert_eq!(self.code, code, "stdout: {}\nstderr: {}", self.stdout, self.stderr);
        self
    }
}

impl Server {
    /// `alice/proj` (alice is an instance admin): `main` with two commits,
    /// tag `v0.1` on the first, and `feature` one commit ahead of `main`.
    pub async fn start() -> Server {
        Server::start_with(false).await
    }

    /// [`Self::start`] with a real `gitquarry-tracker` behind the API, and
    /// tokens that also hold `tracker:read` and `tracker:write`.
    pub async fn start_tracker() -> Server {
        Server::start_with(true).await
    }

    async fn start_with(tracker: bool) -> Server {
        let bucket = tempfile::tempdir().unwrap();
        let base = gitquarry_test_support::ctx(bucket.path());
        let (link, port) = if tracker {
            let (_, link, port) = spawn_tracker(&base).await;
            (Some(link), Some(port))
        } else {
            (None, None)
        };
        let ctx = Arc::new(AppContext { tracker: link, ..base });
        if let Some(port) = port {
            serve_core_tracker_api(Arc::clone(&ctx), port).await;
        }
        gitquarry_test_support::user(&ctx, "alice", true).await;
        let alice = gitquarry_core::auth::access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
            .await
            .unwrap()
            .0
            .unwrap()
            .uid;
        let resolved = gitquarry_core::domain::repo::create(
            &ctx,
            REPO,
            None,
            Some(OwnerRef::User(alice.clone())),
            Some("the project".to_string()),
            Visibility::Private,
        )
        .await
        .unwrap()
        .unwrap();
        let work = Work::new().await;
        work.commit(
            &[
                ("README.md", "# proj\n\nline three\nline four\n"),
                ("src/lib.rs", "pub fn answer() -> u32 {\n    42\n}\n"),
            ],
            "first",
        )
        .await;
        git(work.path(), &["tag", "v0.1"]).await;
        work.commit(
            &[("src/lib.rs", "pub fn answer() -> u32 {\n    43 // needle\n}\n")],
            "second",
        )
        .await;
        git(work.path(), &["checkout", "-q", "-b", "feature"]).await;
        work.commit(&[("src/extra.rs", "pub fn extra() {}\n")], "add extra")
            .await;
        git(work.path(), &["checkout", "-q", "main"]).await;
        work.push(&resolved, "refs/heads/main").await;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new()
            .merge(api::router(&ctx))
            .with_state(Arc::clone(&ctx));
        tokio::spawn(async move { axum::serve(listener, app).await });

        let mut server = Server {
            ctx,
            url,
            token: String::new(),
            home: tempfile::tempdir().unwrap(),
            alice,
            tracker,
            _bucket: bucket,
            work,
        };
        server.token = server.token_for(&[REPO]).await;
        server
    }

    /// Commits `files` to `main` of [`REPO`].
    pub async fn push(&self, files: &[(&str, &str)], message: &str) {
        self.work.commit(files, message).await;
        let repo = self.ctx.resolve_repo(REPO).await.unwrap().unwrap();
        self.work.push(&repo, "refs/heads/main").await;
    }

    /// A new token of alice's with every repo scope over `repos`.
    pub async fn token_for(&self, repos: &[&str]) -> String {
        let mut scopes_held = vec![ApiScope::RepoRead, ApiScope::RepoWrite, ApiScope::RepoAdmin];
        if self.tracker {
            scopes_held.extend([ApiScope::TrackerRead, ApiScope::TrackerWrite]);
        }
        self.token_with(repos, &scopes_held, &[]).await
    }

    /// A new token of alice's with `held` over `repos`, confined in each to
    /// `paths` unless that is empty.
    pub async fn token_with(&self, repos: &[&str], held: &[ApiScope], paths: &[&str]) -> String {
        let mut scopes = BTreeMap::new();
        let mut confined = BTreeMap::new();
        for repo in repos {
            let uid = self.ctx.resolve_repo(repo).await.unwrap().unwrap().uid;
            if !paths.is_empty() {
                confined.insert(uid.clone(), paths.iter().map(ToString::to_string).collect());
            }
            scopes.insert(uid, Permission::Owner);
        }
        let grant = ApiGrant {
            scopes: held.iter().copied().collect(),
            paths: confined,
            ..ApiGrant::default()
        };
        gitquarry_core::auth::domain::pat::create_api(&self.ctx, &self.alice, "cli", scopes, grant, Lifetime::Default)
            .await
            .unwrap()
            .unwrap()
            .1
    }

    /// A new account, reporter on [`REPO`], and a token of theirs that reads
    /// and writes its issues.
    pub async fn reporter_token(&self, name: &str) -> String {
        gitquarry_test_support::user(&self.ctx, name, false).await;
        let repo = self.ctx.resolve_repo(REPO).await.unwrap().unwrap().uid;
        let set = gitquarry_core::domain::repo::set_permission(
            &self.ctx,
            &repo,
            name,
            Some(Permission::Reporter),
            Locale::En,
        )
        .await;
        assert_eq!(set.unwrap(), s3db::Cas::Ok);
        let grant = ApiGrant {
            scopes: [ApiScope::RepoRead, ApiScope::TrackerWrite].into(),
            ..ApiGrant::default()
        };
        self.granted_over(name, BTreeMap::from([(repo, Permission::Reporter)]), grant)
            .await
    }

    /// A new token of `owner`'s with `scopes` and no repo, for the account
    /// and admin commands.
    pub async fn account_token(&self, owner: &str, scopes: &[ApiScope]) -> String {
        let grant = ApiGrant {
            scopes: scopes.iter().copied().collect(),
            ..ApiGrant::default()
        };
        self.granted(owner, grant).await
    }

    /// [`Self::account_token`] with `account:write`, that runs `owner`'s groups
    /// too.
    pub async fn groups_token(&self, owner: &str) -> String {
        let account = ApiGrant {
            scopes: [ApiScope::AccountWrite].into(),
            ..ApiGrant::default()
        };
        let mut grant = account.translated().into_owned();
        grant.permissions.insert(Subject::Groups, Level::Write);
        self.granted(owner, grant).await
    }

    /// [`Self::token_with`] `contents:write` over [`REPO`], that creates and
    /// deletes its branches and tags too.
    pub async fn refs_token(&self) -> String {
        self.writer_with(Subject::Refs, Level::Write).await
    }

    /// [`Self::token_with`] `contents:write` over [`REPO`], that changes its rules
    /// too.
    pub async fn rules_token(&self) -> String {
        self.writer_with(Subject::Rules, Level::Write).await
    }

    /// [`Self::token_with`] `contents:write` over [`REPO`], that changes its labels,
    /// states, priorities, kinds and board columns too.
    pub async fn tracker_settings_token(&self) -> String {
        self.writer_with(Subject::TrackerSettings, Level::Write).await
    }

    /// [`Self::tracker_settings_token`] that is shown every issue, which changing
    /// all but the labels and the columns takes.
    pub async fn tracker_lists_token(&self) -> String {
        let more = [Subject::TrackerSettings, Subject::Issues, Subject::ConfidentialIssues];
        self.writer_with_all(&more.map(|subject| (subject, Level::Write))).await
    }

    /// [`Self::token_with`] `contents:write` over [`REPO`], that is shown its
    /// confidential issues too, at `level`.
    pub async fn confidential_token(&self, level: Level) -> String {
        self.writer_with(Subject::ConfidentialIssues, level).await
    }

    /// A new token of alice's that reads [`REPO`], to look its uid up, and holds
    /// `more`.
    pub async fn reader_with(&self, more: &[(Subject, Level)]) -> String {
        let repo = self.ctx.resolve_repo(REPO).await.unwrap().unwrap().uid;
        let mut grant = ApiGrant::default();
        grant.permissions.insert(Subject::Contents, Level::Read);
        grant.permissions.extend(more.iter().copied());
        self.granted_over("alice", BTreeMap::from([(repo, Permission::Owner)]), grant)
            .await
    }

    async fn writer_with(&self, subject: Subject, level: Level) -> String {
        self.writer_with_all(&[(subject, level)]).await
    }

    async fn writer_with_all(&self, more: &[(Subject, Level)]) -> String {
        let repo = self.ctx.resolve_repo(REPO).await.unwrap().unwrap().uid;
        let writer = ApiGrant {
            scopes: [ApiScope::RepoWrite].into(),
            ..ApiGrant::default()
        };
        let mut grant = writer.translated().into_owned();
        grant.permissions.extend(more.iter().copied());
        self.granted_over("alice", BTreeMap::from([(repo, Permission::Owner)]), grant)
            .await
    }

    /// Makes alice's token `secret` hold `levels` and nothing else, as she can on
    /// its page while it is in use.
    pub async fn regrant(&self, secret: &str, levels: &[(Subject, Level)]) {
        let backend = self.ctx.backend();
        let token = gitquarry_core::auth::access::resolve_by_secret(backend.as_ref(), &self.ctx.cipher, secret)
            .await
            .unwrap()
            .unwrap();
        let change = Edit {
            permissions: Some(Permissions {
                levels: levels.iter().copied().collect(),
                ..Permissions::default()
            }),
            ..Edit::default()
        };
        let (outcome, _) = pat::edit_confirmed(&self.ctx, &self.alice, token.uid.as_str(), &change)
            .await
            .unwrap();
        assert!(matches!(outcome, EditOutcome::Edited(_)));
    }

    async fn granted(&self, owner: &str, grant: ApiGrant) -> String {
        self.granted_over(owner, BTreeMap::new(), grant).await
    }

    async fn granted_over(&self, owner: &str, repos: BTreeMap<Uid, Permission>, grant: ApiGrant) -> String {
        let owner = gitquarry_core::auth::access::get_user(self.ctx.backend().as_ref(), &self.ctx.cipher, owner)
            .await
            .unwrap()
            .0
            .unwrap()
            .uid;
        gitquarry_core::auth::domain::pat::create_api(&self.ctx, &owner, "cli", repos, grant, Lifetime::Default)
            .await
            .unwrap()
            .unwrap()
            .1
    }

    /// `gq args` against this server with `token` instead of [`Self::token`].
    pub async fn gq_as(&self, token: &str, args: &[&str]) -> Run {
        let run = self
            .gq_with(args, &[("GQ_HOST", &self.url), ("GQ_TOKEN", token)], None)
            .await;
        for output in [&run.stdout, &run.stderr] {
            assert!(!output.contains(token), "the token leaked into gq's output: {output}");
        }
        run
    }

    pub fn config_dir(&self) -> PathBuf {
        self.home.path().join("config").join("gq")
    }

    /// `gq args` with `GQ_HOST` and `GQ_TOKEN` set to this server and its
    /// token.
    pub async fn gq(&self, args: &[&str]) -> Run {
        self.gq_with(args, &[("GQ_HOST", &self.url), ("GQ_TOKEN", &self.token)], None)
            .await
    }

    /// `gq args` with only `env` (plus the temporary HOME), stdin `stdin`
    /// or empty. Asserts that no token of this server shows up in its
    /// output.
    pub async fn gq_with(&self, args: &[&str], env: &[(&str, &str)], stdin: Option<&[u8]>) -> Run {
        let run = run_gq(self.home.path(), args, env, stdin).await;
        for output in [&run.stdout, &run.stderr] {
            assert!(
                !output.contains(&self.token),
                "the token leaked into gq's output: {output}"
            );
        }
        run
    }
}

/// `gq` with a clean environment: nothing of the developer's own `GQ_*`
/// or config reaches it, and stdin is never a terminal. The developer's
/// keyring doesn't either: logins use the file, and D-Bus is given a dead
/// address because without one it falls back to `/run/user/UID/bus`, the
/// real session's.
pub fn gq_command(home: &Path, args: &[&str], env: &[(&str, &str)]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gq"));
    command
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("GQ_TOKEN_STORE", "file")
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}", home.join("no-bus").display()),
        )
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    command
}

/// [`gq_command`] run to its end, with `stdin` or an empty one.
pub async fn run_gq(home: &Path, args: &[&str], env: &[(&str, &str)], stdin: Option<&[u8]>) -> Run {
    let mut child = gq_command(home, args, env).spawn().expect("starting gq");
    let mut input = child.stdin.take().unwrap();
    if let Some(stdin) = stdin {
        input.write_all(stdin).await.unwrap();
    }
    drop(input);
    let output = child.wait_with_output().await.unwrap();
    Run {
        code: output.status.code().expect("gq was killed by a signal"),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// 25 comments on merge request 1, 1.5 MB in all: more than one API answer holds.
pub async fn comment_past_the_response_cap(server: &Server) {
    for n in 1..=25 {
        let body = format!("comment {n} {}", "c".repeat(60_000));
        server
            .gq(&["mr", "comment", "-R", REPO, "1", "--body", &body])
            .await
            .ok();
    }
}

/// 25 reviews of merge request 1, 1.5 MB in all: more than one API answer holds.
pub async fn review_past_the_response_cap(server: &Server) {
    for n in 1..=25 {
        let body = format!("review {n} {}", "r".repeat(60_000));
        server
            .gq(&["mr", "review", "-R", REPO, "1", "--comment", "--body", &body])
            .await
            .ok();
    }
}

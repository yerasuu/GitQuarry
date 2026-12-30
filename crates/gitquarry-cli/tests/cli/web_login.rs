//! `gq auth login --web` against the real pages: `gq` runs as a subprocess, and
//! the test plays the browser of whoever reads its terminal.

use crate::server::{Run, Server, gq_command};
use axum::Router;
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse};
use axum::routing::post;
use gitquarry_core::auth::access;
use gitquarry_test_support::{PASSWORD, Page, Session};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, ChildStderr};

const PAGE: &str = "/_account/pat/authorize";

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = app.into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move { axum::serve(listener, app).await });
    url
}

/// A server with its pages, and alice's browser in it.
struct Web {
    server: Server,
    app: Router,
    url: String,
    session: Session,
}

/// A `gq auth login --web` that waits for somebody to approve it.
struct Waiting {
    child: Child,
    stderr: BufReader<ChildStderr>,
    /// What it has said so far.
    said: String,
    code: String,
    confirmation: String,
}

impl Web {
    async fn start() -> Web {
        let server = Server::start().await;
        let app = gitquarry_webui::webui::router(Arc::clone(&server.ctx));
        Web {
            url: serve(app.clone()).await,
            session: Session::login(&app, "alice").await,
            server,
            app,
        }
    }

    async fn login(&self, args: &[&str], env: &[(&str, &str)]) -> Waiting {
        let mut all = vec!["auth", "login", "--web", "--host", self.url.as_str()];
        all.extend_from_slice(args);
        let mut child = gq_command(self.server.home.path(), &all, env)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let mut said = String::new();
        let after = |said: &str, label: &str| {
            let (_, rest) = said.split_once(label)?;
            Some(rest.lines().next()?.trim().to_string())
        };
        loop {
            let read = stderr.read_line(&mut said).await.unwrap();
            assert_ne!(read, 0, "gq ended before asking for anything: {said}");
            if let Some(confirmation) = after(&said, "this confirmation") {
                return Waiting {
                    code: after(&said, "shows the code").unwrap(),
                    confirmation,
                    child,
                    stderr,
                    said,
                };
            }
        }
    }

    async fn answer(&self, action: &str, login: &Waiting) -> Page {
        let fields = [
            ("pat_action", action),
            ("code", login.code.as_str()),
            ("confirmation", login.confirmation.as_str()),
            ("label", "gq on a-laptop"),
            ("permission:repo", "repo:create"),
            ("create_in", "own"),
            ("reauth", PASSWORD),
        ];
        let page = self.session.post(&self.app, PAGE, &fields).await;
        assert!(page.body.contains("flash-ok"), "{}", page.body);
        page
    }

    /// The labels of alice's tokens.
    async fn labels(&self) -> Vec<String> {
        let ctx = &self.server.ctx;
        let backend = ctx.backend();
        let (alice, _) = access::get_user(backend.as_ref(), &ctx.cipher, "alice").await.unwrap();
        let tokens = access::list_tokens_for_owner(backend.as_ref(), &ctx.cipher, &alice.unwrap().uid)
            .await
            .unwrap();
        tokens.into_iter().map(|token| token.label).collect()
    }

    fn hosts(&self) -> PathBuf {
        self.server.config_dir().join("hosts.toml")
    }
}

impl Waiting {
    async fn end(mut self) -> Run {
        self.stderr.read_to_string(&mut self.said).await.unwrap();
        let output = self.child.wait_with_output().await.unwrap();
        Run {
            code: output.status.code().unwrap(),
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: self.said,
        }
    }
}

/// Whether `text` holds 64 hexadecimal digits in a row, as a verifier is.
fn has_verifier(text: &str) -> bool {
    text.split(|c: char| !c.is_ascii_hexdigit()).any(|run| run.len() >= 64)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_approved_login_ends_in_the_store_and_on_no_screen() {
    let web = Web::start().await;
    let login = web.login(&["--no-browser", "--verbose", "--json"], &[]).await;
    let opened = web.session.get(&web.app, &format!("{PAGE}?code={}", login.code)).await;
    assert!(opened.body.contains(&login.code), "{}", opened.body);
    let approved = web.answer("approve", &login).await;
    let run = login.end().await;
    run.ok();
    assert_eq!(run.json()["user"], "alice");
    assert_eq!(run.json()["token_store"], "file");

    let hosts = std::fs::read_to_string(web.hosts()).unwrap();
    assert_eq!(
        std::fs::metadata(web.hosts()).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let (_, rest) = hosts.split_once("token = \"").unwrap();
    let (token, _) = rest.split_once('"').unwrap();
    assert!(token.starts_with("gqpat_"));
    for (name, text) in [
        ("stdout", &run.stdout),
        ("stderr", &run.stderr),
        ("the page", &opened.body),
        ("its answer", &approved.body),
    ] {
        assert!(!text.contains(token), "the token is in {name}");
    }
    assert!(
        !has_verifier(&run.stdout) && !has_verifier(&run.stderr),
        "{}",
        run.stderr
    );

    let status = web.server.gq_with(&["auth", "status", "--json"], &[], None).await;
    status.ok();
    assert_eq!(status.json()["host"], web.url);
    assert!(web.labels().await.contains(&"gq on a-laptop".to_string()));
}

/// The arguments of a program are there for every user of the computer to see.
#[tokio::test(flavor = "multi_thread")]
async fn the_browser_is_given_the_page_and_not_the_confirmation() {
    let web = Web::start().await;
    let home = web.server.home.path();
    let bin = home.join("bin");
    std::fs::create_dir(&bin).unwrap();
    for name in ["xdg-open", "open"] {
        let program = bin.join(name);
        std::fs::write(
            &program,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$HOME/opening\"\nmv \"$HOME/opening\" \"$HOME/opened\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let login = web.login(&[], &[("PATH", &path), ("DISPLAY", ":99")]).await;

    let opened = home.join("opened");
    for _ in 0..100 {
        if opened.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let arguments = std::fs::read_to_string(&opened).unwrap();
    assert_eq!(arguments, format!("{}{PAGE}?code={}\n", web.url, login.code));
    assert!(!arguments.contains(&login.confirmation));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_denied_login_stores_nothing() {
    let web = Web::start().await;
    let login = web.login(&["--no-browser", "--json"], &[]).await;
    web.answer("deny", &login).await;
    let run = login.end().await;
    run.exits(3);
    assert_eq!(run.json()["error"]["code"], "not_logged_in");
    assert!(!web.hosts().exists());
    assert_eq!(web.labels().await, ["cli"]);
}

/// Only on Linux, as `auth::without_a_keyring`.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_token_that_cannot_be_stored_is_revoked() {
    let web = Web::start().await;
    let login = web.login(&["--no-browser", "--token-store", "keyring"], &[]).await;
    web.answer("approve", &login).await;
    let run = login.end().await;
    run.exits(1);
    assert!(run.stderr.contains("revoked it"), "{}", run.stderr);
    assert!(!web.hosts().exists());
    assert_eq!(web.labels().await, ["cli"]);
}

/// `gq auth login --web` against a server that answers a new login with `answer`.
async fn against(answer: impl IntoResponse + Clone + Send + Sync + 'static) -> Run {
    let app = Router::new().route("/_login/gq", post(move || async move { answer }));
    let url = serve(app).await;
    let home = tempfile::tempdir().unwrap();
    let args = ["auth", "login", "--web", "--no-browser", "--json", "--host", &url];
    crate::server::run_gq(home.path(), &args, &[], None).await
}

/// The code goes into a terminal and into the arguments of another program.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_answers_anything_but_a_code_is_refused() {
    let long = "A".repeat(33);
    for (code, confirmation) in [
        ("BCDF&calc", "WXYZ"),
        ("BCDF\u{1b}[2J", "WXYZ"),
        ("", "WXYZ"),
        (long.as_str(), "WXYZ"),
        ("BCDF-GHJK", "type your password"),
    ] {
        let body: Value = json!({ "code": code, "confirmation": confirmation, "expires_in": 600, "interval": 3 });
        let run = against(axum::Json(body)).await;
        run.exits(1);
        assert_eq!(run.json()["error"]["code"], "invalid_response", "{code}");
        assert!(!run.stderr.contains("Approve this login"), "{}", run.stderr);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_without_the_browser_login_says_what_to_use_instead() {
    let run = against((StatusCode::NOT_FOUND, Html("<h1>Not found</h1>"))).await;
    assert_ne!(run.code, 0);
    let hint = run.json()["error"]["hint"].to_string();
    assert!(hint.contains("--with-token"), "{hint}");
}

#[tokio::test(flavor = "multi_thread")]
async fn what_fills_the_page_in_goes_with_web_alone() {
    let home = tempfile::tempdir().unwrap();
    for args in [
        &[
            "auth",
            "login",
            "--host",
            "https://git.example",
            "--with-token",
            "--web",
        ][..],
        &[
            "auth",
            "login",
            "--host",
            "https://git.example",
            "--with-token",
            "--use",
            "gq",
        ],
        &["auth", "login", "--host", "https://git.example"],
    ] {
        crate::server::run_gq(home.path(), args, &[], None).await.exits(2);
    }
}

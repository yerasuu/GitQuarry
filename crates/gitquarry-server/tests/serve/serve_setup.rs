//! The first-run wizard as the real `gitquarry` binary reaches it: a config
//! that already exists and connects, over a bucket with no admin yet. And what
//! SIGTERM and SIGINT do before the server is up: as the first process of a
//! container it only stops on a signal it handles, which outside of one shows
//! as an exit status instead of a death by that signal.

use axum::http::Method;
use gitquarry_core::auth::access::namespace_reservation_key;
use gitquarry_core::auth::entities::User;
use gitquarry_test_support::fake_s3::FakeS3;
use gitquarry_test_support::module_process::{HeldRequest, free_port, listens};
use s3db::Entity;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// The server derives its key before it serves or fails: seconds of CPU in a
/// debug build, minutes on a machine running many at once.
const STARTUP: Duration = Duration::from_secs(300);

/// A stop takes milliseconds, and seconds on a loaded machine. It stays under
/// [`GRACE_SECS`], so that a wizard held until its grace runs out still fails.
const STOP: Duration = STARTUP;

/// The largest grace the server takes.
const GRACE_SECS: &str = "3600";

struct Server(Child);

impl Server {
    fn signal(&self, name: &str) {
        let status = Command::new("kill")
            .args([&format!("-{name}"), &self.0.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    }

    fn wait_exit(&mut self, within: Duration) -> ExitStatus {
        let deadline = Instant::now() + within;
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "still running after {within:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn wait_for(http: &reqwest::Client, url: &str) -> reqwest::Response {
    let deadline = Instant::now() + STARTUP;
    while Instant::now() < deadline {
        if let Ok(resp) = http.get(url).send().await {
            return resp;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("nothing answered at {url}");
}

/// The line the wizard logs about its link. It comes after the bind, so it
/// also proves the port is this server's; `None` if the server ends without it.
/// Keeps draining stderr afterwards so the server never blocks on a full pipe.
fn link_line(server: &mut Server) -> Option<String> {
    let stderr = server.0.stderr.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if line.contains("it dies with the process") {
                let _ = tx.send(line);
            }
        }
    });
    rx.recv_timeout(STARTUP).ok()
}

/// The token of the link in `text`.
fn token_in(text: &str) -> String {
    let (_, rest) = text.split_once("/_setup?token=").expect("no setup link");
    rest.chars().take_while(char::is_ascii_hexdigit).collect()
}

/// Where the wizard on port `web` stores its link.
fn link_file(mirrors: &Path, web: u16) -> PathBuf {
    let cache = mirrors.with_file_name("cache");
    cache.join(format!("gitquarry/setup-link-{web}"))
}

/// The server on fresh ports, with its web port and the token of the link it
/// stored, read as its operator would.
fn start_wizard(config: &Path, mirrors: &Path) -> (Server, u16, String) {
    let (server, web, line) = launch_wizard(config, mirrors, &[], |_| ());
    let path = link_file(mirrors, web);
    assert!(line.contains(&*path.to_string_lossy()), "{line}");
    let link = std::fs::read_to_string(path).unwrap();
    (server, web, token_in(&link))
}

/// Starts the wizard with `env` added, and returns its web port and
/// [`link_line`]. `before` runs ahead of each launch with that port. Relaunches
/// when the server ends first: another process can take a port between the pick
/// and the bind.
fn launch_wizard(config: &Path, mirrors: &Path, env: &[(&str, &str)], before: impl Fn(u16)) -> (Server, u16, String) {
    for _ in 0..4 {
        let (web, ssh) = (free_port(), free_port());
        before(web);
        let mut server = Server(
            Command::new(env!("CARGO_BIN_EXE_gitquarry"))
                .args([
                    "--web-bind",
                    &format!("127.0.0.1:{web}"),
                    "--ssh-bind",
                    &format!("127.0.0.1:{ssh}"),
                ])
                .arg("--mirrors-dir")
                .arg(mirrors)
                .env("GITQUARRY_CONFIG", config)
                .env("XDG_DATA_HOME", mirrors.with_file_name("data"))
                .env("XDG_CACHE_HOME", mirrors.with_file_name("cache"))
                .env("NO_COLOR", "1")
                .env("GITQUARRY_SHUTDOWN_GRACE", GRACE_SECS)
                .envs(env.iter().copied())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        if let Some(line) = link_line(&mut server) {
            return (server, web, line);
        }
    }
    panic!("the wizard never logged where its link is");
}

#[test]
fn the_log_names_a_private_file_with_the_link_and_never_the_token() {
    let dir = tempfile::tempdir().unwrap();
    let mirrors = dir.path().join("mirrors");
    let (mut server, web, line) = launch_wizard(&dir.path().join("gitquarry.toml"), &mirrors, &[], |_| ());
    let path = link_file(&mirrors, web);

    assert!(!line.contains("token="), "{line}");
    let token = token_in(&std::fs::read_to_string(&path).unwrap());
    assert_eq!(token.len(), 48);
    assert!(!line.contains(&token), "{line}");
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);

    server.signal("TERM");
    server.wait_exit(STOP);
    assert!(!path.exists(), "the link outlived the wizard");
}

#[test]
fn the_link_is_logged_only_when_asked_to() {
    let dir = tempfile::tempdir().unwrap();
    let mirrors = dir.path().join("mirrors");
    let config = dir.path().join("gitquarry.toml");
    let print = [("GITQUARRY_PRINT_SETUP_TOKEN", "1")];
    let (_server, web, line) = launch_wizard(&config, &mirrors, &print, |_| ());

    assert_eq!(token_in(&line).len(), 48, "{line}");
    assert!(!link_file(&mirrors, web).exists());
}

/// What a killed wizard left has a dead token.
#[test]
fn the_link_of_a_killed_wizard_is_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let mirrors = dir.path().join("mirrors");
    let stale = "http://127.0.0.1:1/_setup?token=00ff";
    let (_server, web, _line) = launch_wizard(&dir.path().join("gitquarry.toml"), &mirrors, &[], |web| {
        let path = link_file(&mirrors, web);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("{stale}\n")).unwrap();
    });

    let path = link_file(&mirrors, web);
    assert_ne!(token_in(&std::fs::read_to_string(&path).unwrap()), "00ff");
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
}

/// A bucket with a config and no admin yet starts the wizard pre-filled, which
/// seeds it and hands the port over to the server.
#[tokio::test]
async fn a_prefilled_wizard_over_a_local_redb_bucket_completes_and_hands_off() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let config = dir.path().join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"redb\"\nbucket = {:?}\npassphrase = \"hunter2\"\n",
            bucket.to_string_lossy()
        ),
    )
    .unwrap();
    let mirrors = dir.path().join("mirrors");
    let (server, web, token) = start_wizard(&config, &mirrors);
    let link = link_file(&mirrors, web);
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let base = format!("http://127.0.0.1:{web}");
    let form = wait_for(&http, &format!("{base}/_setup?token={token}")).await;
    assert_eq!(form.status().as_u16(), 200);
    // The wizard has no readiness: an instance on a bucket nobody has set
    // up yet must never pass a deploy's health gate.
    let readyz = http.get(format!("{base}/_readyz")).send().await.unwrap();
    assert_eq!(readyz.status().as_u16(), 404);

    // Left half sent by whoever reached the port, it must not keep it either.
    let form = "Content-Type: application/x-www-form-urlencoded\r\n";
    let stranger = HeldRequest::open(web, "POST", "/_setup", form, b"token=x", 5);
    stranger.wait_served(server.0.id());

    let bucket = bucket.to_string_lossy().to_string();
    let fields = [
        ("token", token.as_str()),
        ("name", "main"),
        ("driver", "local"),
        ("local_bucket", bucket.as_str()),
        ("admin_username", "admin"),
        ("admin_password", "pw"),
        ("admin_password_confirm", "pw"),
    ];
    let done = http.post(format!("{base}/_setup")).form(&fields).send().await.unwrap();
    let status = done.status().as_u16();
    let body = done.text().await.unwrap();
    assert_eq!(status, 200, "{body}");

    // The real server takes over the same port: the wizard route is gone,
    // the login page answers and, once ssh:// listens too, so does
    // `/_readyz`.
    let deadline = Instant::now() + STARTUP;
    while Instant::now() < deadline {
        if listens(server.0.id(), web)
            && let Ok(resp) = http.get(format!("{base}/_readyz")).send().await
            && resp.status().as_u16() == 200
        {
            assert!(!link.exists(), "the setup link outlived the wizard");
            let login = http.get(format!("{base}/_login")).send().await.unwrap();
            assert_eq!(login.status().as_u16(), 200);
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the server never took over from the wizard");
}

#[test]
fn the_wizard_stops_on_a_signal() {
    for signal in ["TERM", "INT"] {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("gitquarry.toml");
        let (mut server, web, _token) = start_wizard(&config, &dir.path().join("mirrors"));
        // Browsers open connections ahead of use; one must not hold the stop.
        let _unused = std::net::TcpStream::connect(("127.0.0.1", web)).unwrap();

        server.signal(signal);

        let status = server.wait_exit(STOP);
        assert_eq!(status.code(), Some(0), "SIG{signal}: {status}");
    }
}

/// A submit of `body` with only its start sent when SIGTERM comes, once the
/// wizard takes no more connections.
fn submit_cut_by_sigterm(server: &Server, web: u16, body: &str) -> HeldRequest {
    let form = "Content-Type: application/x-www-form-urlencoded\r\n";
    let submit = HeldRequest::open(web, "POST", "/_setup", form, body.as_bytes(), 5);
    submit.wait_served(server.0.id());
    server.signal("TERM");
    let deadline = Instant::now() + STOP;
    while listens(server.0.id(), web) {
        assert!(Instant::now() < deadline, "still accepting after SIGTERM");
        std::thread::sleep(Duration::from_millis(20));
    }
    submit
}

/// Cut half-way, a submit can leave a bucket with an admin and no config.
#[test]
fn a_submit_under_way_finishes_before_the_wizard_stops() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("gitquarry.toml");
    let bucket = dir.path().join("bucket");
    let (mut server, web, token) = start_wizard(&config, &dir.path().join("mirrors"));
    let body = format!(
        "token={token}&name=main&driver=local&local_bucket={}&passphrase=hunter2\
         &admin_username=admin&admin_password=pw&admin_password_confirm=pw",
        bucket.to_string_lossy()
    );
    let submit = submit_cut_by_sigterm(&server, web, &body);
    let response = submit.finish();

    assert!(response.starts_with("HTTP/1.1 200"), "{response:?}");
    let status = server.wait_exit(STOP);
    assert_eq!(status.code(), Some(0), "{status}");
    assert!(config.is_file());
}

/// No connection is left to wait for then, only the submit itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_submit_whose_browser_left_finishes_before_the_wizard_stops() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = FakeS3::start().await;
    let url = endpoint.params().endpoint_url.unwrap();
    let config = dir.path().join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"s3\"\nbucket = \"bucket\"\nregion = \"us-east-1\"\nendpoint_url = \"{url}\"\n\
             access_key_id = \"id\"\nsecret_access_key = \"secret\"\npath_style = true\nallow_insecure_http = true\n\
             passphrase = \"hunter2\"\n"
        ),
    )
    .unwrap();
    let (mut server, web, token) = start_wizard(&config, &dir.path().join("mirrors"));
    let held = endpoint.hold_next(Method::PUT, namespace_reservation_key("admin").unwrap());
    let fields = [
        ("token", token.as_str()),
        ("name", "main"),
        ("driver", "s3"),
        ("s3_bucket", "bucket"),
        ("s3_region", "us-east-1"),
        ("s3_endpoint_url", &url),
        ("s3_access_key_id", "id"),
        ("s3_path_style", "1"),
        ("admin_username", "admin"),
        ("admin_password", "pw"),
        ("admin_password_confirm", "pw"),
    ];
    let submit = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{web}/_setup"))
        .form(&fields)
        .send();
    let browser = tokio::spawn(submit);
    let reached = tokio::time::timeout(STARTUP, held.reached()).await;
    reached.expect("the submit never reserved the name");
    browser.abort();
    assert!(browser.await.unwrap_err().is_cancelled());

    server.signal("TERM");
    let deadline = Instant::now() + STOP;
    while listens(server.0.id(), web) {
        assert!(Instant::now() < deadline, "still accepting after SIGTERM");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    held.let_go();

    let status = server.wait_exit(STARTUP);
    assert_eq!(status.code(), Some(0), "{status}");
    let admin = User::COLLECTION.key("admin").unwrap();
    assert!(endpoint.stored(&admin).is_some(), "the submit was cut");
}

#[test]
fn a_second_signal_does_not_wait_for_a_submit() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("gitquarry.toml");
    let (mut server, web, _token) = start_wizard(&config, &dir.path().join("mirrors"));
    let _submit = submit_cut_by_sigterm(&server, web, "token=x");
    assert!(server.0.try_wait().unwrap().is_none(), "didn't wait for the submit");
    server.signal("TERM");

    let status = server.wait_exit(STOP);
    assert_eq!(status.code(), Some(1), "{status}");
}

/// The storage takes the connection and never answers.
#[test]
fn a_start_that_waits_for_the_storage_stops_on_a_signal() {
    let dir = tempfile::tempdir().unwrap();
    let storage = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let config = dir.path().join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"s3\"\nbucket = \"b\"\nregion = \"us-east-1\"\nendpoint_url = \"http://{}\"\n\
             access_key_id = \"k\"\nsecret_access_key = \"s\"\npath_style = true\nallow_insecure_http = true\n\
             passphrase = \"hunter2\"\n",
            storage.local_addr().unwrap()
        ),
    )
    .unwrap();
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_gitquarry"))
            .env("GITQUARRY_CONFIG", &config)
            .env("XDG_DATA_HOME", dir.path().join("data"))
            .env("XDG_CACHE_HOME", dir.path().join("cache"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let _held = storage.accept().unwrap();

    server.signal("TERM");

    let status = server.wait_exit(STOP);
    assert_eq!(status.code(), Some(0), "{status}");
}

//! The real `gitquarry` binary with a proxy in its environment, as a host
//! that needs one for S3 has: what it sends to its modules and to itself goes
//! straight there, since the proxy would read each `internal_token` in clear.

use gitquarry_core::app::AppContext;
use gitquarry_core::config::Config;
use gitquarry_core::crypto::bootstrap;
use gitquarry_test_support::FakeProxy;
use gitquarry_wire::ipc::INTERNAL_TOKEN_HEADER;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PASSPHRASE: &str = "hunter2";
const TOKENS: [&str; 3] = [
    "federation-internal-token",
    "tracker-internal-token",
    "artifacts-internal-token",
];

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Stands for all three modules: healthy, and keeps the token of each call.
async fn fake_modules() -> (String, Arc<Mutex<Vec<String>>>) {
    let tokens = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&tokens);
    let app = axum::Router::new().route(
        "/_internal/health",
        axum::routing::get(move |headers: axum::http::HeaderMap| async move {
            let token = headers.get(INTERNAL_TOKEN_HEADER).and_then(|v| v.to_str().ok());
            seen.lock().unwrap().push(token.unwrap_or_default().to_owned());
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, tokens)
}

/// A bucket with one user, so the server starts instead of the wizard, and a
/// config with the three modules at `modules_url`.
async fn seed(root: &Path, modules_url: &str) {
    let bucket = root.join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let config_path = root.join("gitquarry.toml");
    let mut config = format!(
        "[buckets.main]\ndriver = \"local\"\nengine = \"files\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n",
        bucket.to_string_lossy()
    );
    for (module, token) in ["federation", "tracker", "artifacts"].into_iter().zip(TOKENS) {
        config.push_str(&format!(
            "[{module}]\ninternal_bind = \"127.0.0.1:{}\"\ninternal_token = {token:?}\n{module}_url = {modules_url:?}\n",
            free_port()
        ));
    }
    gitquarry_test_support::private_file::write_private(&config_path, config).unwrap();
    let config = Config::load_from(&config_path).unwrap();
    let backend = gitquarry_core::storage::build_backend(config.bucket("main").unwrap())
        .unwrap()
        .backend;
    let cipher = Arc::new(
        bootstrap::get_or_create_cipher(backend.as_ref(), PASSPHRASE)
            .await
            .unwrap(),
    );
    let ctx = AppContext {
        bucket: "main".to_string(),
        config_path,
        backend,
        cipher,
        ..gitquarry_test_support::ctx(root)
    };
    gitquarry_test_support::user(&ctx, "alice", false).await;
}

/// The binary, killed on drop.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn calls_to_the_modules_never_go_through_the_proxy_of_the_environment() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (modules_url, tokens) = fake_modules().await;
    seed(root, &modules_url).await;
    let proxy = FakeProxy::start();
    let web_port = free_port();
    let log = root.join("server.log");
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_gitquarry"))
            .arg("--web-bind")
            .arg(format!("127.0.0.1:{web_port}"))
            .arg("--ssh-bind")
            .arg(format!("127.0.0.1:{}", free_port()))
            .arg("--mirrors-dir")
            .arg(root.join("mirrors"))
            .env("GITQUARRY_CONFIG", root.join("gitquarry.toml"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("NO_COLOR", "1")
            .envs(proxy.env())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    let log = || std::fs::read_to_string(&log).unwrap_or_default();
    let deadline = Instant::now() + Duration::from_secs(60);
    while std::net::TcpStream::connect(("127.0.0.1", web_port)).is_err() {
        let exited = server.0.try_wait().unwrap();
        assert!(exited.is_none(), "exited at startup:\n{}", log());
        assert!(Instant::now() < deadline, "never listened:\n{}", log());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Readiness asks each module for its health over the same client every
    // other call to that module uses.
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let ready = client
        .get(format!("http://127.0.0.1:{web_port}/_readyz"))
        .send()
        .await
        .unwrap();
    assert_eq!(proxy.requests(), [""; 0], "the proxy saw core's calls");
    assert_eq!(ready.status(), reqwest::StatusCode::OK, "{}", log());
    let tokens = tokens.lock().unwrap();
    for token in TOKENS {
        assert!(tokens.iter().any(|t| t == token), "{token} not in {tokens:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn healthcheck_asks_the_server_and_not_the_proxy() {
    let app = axum::Router::new().route("/_readyz", axum::routing::get(|| async { "ready" }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/_readyz", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let proxy = FakeProxy::start();

    let out = Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .args(["healthcheck", "--url", &url])
        .envs(proxy.env())
        .output()
        .unwrap();

    assert_eq!(proxy.requests(), [""; 0], "the proxy saw the probe");
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
}

use gitquarry_tracker::config::Config;
use std::sync::{Arc, Mutex};

const VALID: &str = r#"
    driver = "local"
    bucket = "test"
    passphrase = "secret"
    listen = "127.0.0.1:9091"
    core_internal_url = "http://127.0.0.1:9090/_internal"
    internal_token = "shared-secret"
"#;

fn load(extra: &str) -> anyhow::Result<Config> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gitquarry-tracker.toml");
    gitquarry_test_support::private_file::write_private(&path, format!("{VALID}\n{extra}")).unwrap();
    Config::load_from(&path)
}

#[test]
fn shutdown_grace_secs_defaults_to_120_and_must_be_in_range() {
    assert_eq!(load("").unwrap().shutdown_grace.duration().as_secs(), 120);
    assert_eq!(
        load("shutdown_grace_secs = 1")
            .unwrap()
            .shutdown_grace
            .duration()
            .as_secs(),
        1
    );
    assert_eq!(
        load("shutdown_grace_secs = 3600")
            .unwrap()
            .shutdown_grace
            .duration()
            .as_secs(),
        3600
    );
    for bad in ["0", "3601", "-5"] {
        let err = load(&format!("shutdown_grace_secs = {bad}")).unwrap_err();
        assert!(format!("{err:#}").contains("shutdown_grace_secs"), "{bad}: {err:#}");
    }
}

fn load_listen(listen: &str, extra: &str) -> anyhow::Result<Config> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gitquarry-tracker.toml");
    let toml = VALID.replace("127.0.0.1:9091", listen);
    gitquarry_test_support::private_file::write_private(&path, format!("{toml}\n{extra}")).unwrap();
    Config::load_from(&path)
}

#[test]
fn listen_must_be_a_loopback_ip_unless_allow_non_loopback_is_set() {
    for listen in ["127.0.0.1:9091", "[::1]:9091"] {
        load_listen(listen, "").unwrap();
    }
    for listen in ["0.0.0.0:9091", "localhost:9091"] {
        let err = load_listen(listen, "").unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("listen") && (msg.contains("allow_non_loopback") || msg.contains("ip:port")),
            "{msg}"
        );
    }
    load_listen("0.0.0.0:9091", "allow_non_loopback = true").unwrap();
    assert!(load_listen("localhost:9091", "allow_non_loopback = true").is_err());
}

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The warnings logged while `f` runs.
fn warnings(f: impl FnOnce()) -> String {
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt().with_writer(move || writer.clone()).finish();
    tracing::subscriber::with_default(subscriber, f);
    let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    text.lines().filter(|line| line.contains("WARN")).collect()
}

#[test]
fn a_non_loopback_listen_warns_that_the_internal_secret_travels_unencrypted() {
    let logs = warnings(|| {
        load_listen("0.0.0.0:9091", "allow_non_loopback = true").unwrap();
    });
    assert!(logs.contains("plain HTTP") && logs.contains("TLS"), "{logs}");
    let logs = warnings(|| {
        load_listen("127.0.0.1:9091", "").unwrap();
    });
    assert_eq!(logs, "");
}

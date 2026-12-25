use gitquarry_test_support::warnings;
use gitquarry_tracker::config::Config;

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
    let toml = VALID.replace("127.0.0.1:9091", listen);
    load_toml(&format!("{toml}\n{extra}"))
}

fn load_toml(toml: &str) -> anyhow::Result<Config> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gitquarry-tracker.toml");
    gitquarry_test_support::private_file::write_private(&path, toml).unwrap();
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

#[test]
fn a_core_internal_url_that_sends_the_internal_secret_in_clear_warns() {
    let logs = |url: &str| {
        let toml = VALID.replace("http://127.0.0.1:9090/_internal", url);
        warnings(|| {
            load_toml(&toml).unwrap();
        })
    };
    for url in ["http://10.0.0.7:9090/_internal", "http://core.example:9090/_internal"] {
        let logs = logs(url);
        assert!(
            logs.contains("core_internal_url") && logs.contains("plain HTTP") && logs.contains("TLS"),
            "{url}: {logs}"
        );
    }
    for url in [
        "http://127.0.0.1:9090/_internal",
        "http://[::1]:9090/_internal",
        "http://localhost:9090/_internal",
        "https://core.example/_internal",
    ] {
        assert_eq!(logs(url), "", "{url}");
    }
}

#[test]
fn an_unknown_key_is_warned_about_and_the_config_still_loads() {
    let logs = warnings(|| {
        load("shutdown_grace_sec = 5\n[tls]\ncert = \"not-for-the-log\"").unwrap();
    });
    assert!(logs.contains("shutdown_grace_sec") && logs.contains("tls"), "{logs}");
    assert!(!logs.contains("not-for-the-log"), "{logs}");
}

#[test]
fn every_key_the_tracker_reads_loads_without_a_warning() {
    let logs = warnings(|| {
        load(
            "allow_non_loopback = false\ninternal_token_previous = \"old\"\nshutdown_grace_secs = 5\nengine = \"redb\"",
        )
        .unwrap();
    });
    assert!(!logs.contains("unknown config key"), "{logs}");
}

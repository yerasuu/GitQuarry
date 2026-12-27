use gitquarry_federation::config::*;
use gitquarry_test_support::warnings;

#[test]
fn rejects_a_config_missing_the_passphrase() {
    let toml = r#"
            driver = "local"
            bucket = "/tmp/whatever"
            listen = "127.0.0.1:8181"
            core_internal_url = "http://127.0.0.1:8090/_internal"
            internal_token = "shh"
            passphrase = ""
            instance_name = "acme"
        "#;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gitquarry-federation.toml");
    gitquarry_test_support::private_file::write_private(&path, toml).unwrap();
    let err = Config::load_from(&path).unwrap_err();
    assert!(err.to_string().contains("passphrase"));
}

const MINIMAL: &str = r#"
        driver = "local"
        bucket = "/tmp/whatever"
        listen = "127.0.0.1:8181"
        core_internal_url = "http://127.0.0.1:8090/_internal"
        internal_token = "shh"
        passphrase = "pass"
        instance_name = "acme"
    "#;

fn load(extra: &str) -> anyhow::Result<Config> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gitquarry-federation.toml");
    gitquarry_test_support::private_file::write_private(&path, format!("{MINIMAL}\n{extra}")).unwrap();
    Config::load_from(&path)
}

#[test]
fn insecure_peers_are_off_unless_opted_in() {
    use gitquarry_federation::validate::PeerTransport;
    assert_eq!(load("").unwrap().peer_transport(), PeerTransport::SecureOnly);
    assert_eq!(
        load("allow_insecure_peers = true").unwrap().peer_transport(),
        PeerTransport::AllowInsecure
    );
}

#[test]
fn an_http_seed_peer_fails_the_load_without_the_opt_in() {
    let err = load(r#"seed_peers = ["http://seed.example"]"#).unwrap_err();
    assert!(format!("{err:#}").contains("seed_peers"), "{err:#}");
    assert!(format!("{err:#}").contains("insecure peers are not allowed"), "{err:#}");

    assert!(load("seed_peers = [\"https://seed.example\"]").is_ok());
    assert!(load("allow_insecure_peers = true\nseed_peers = [\"http://seed.example\"]").is_ok());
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

fn load_with(key: &str, value: &str, extra: &str) -> anyhow::Result<Config> {
    let toml: String = MINIMAL
        .lines()
        .filter(|line| !line.trim_start().starts_with(&format!("{key} =")))
        .map(|line| format!("{line}\n"))
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gitquarry-federation.toml");
    gitquarry_test_support::private_file::write_private(&path, format!("{toml}\n{key} = \"{value}\"\n{extra}"))
        .unwrap();
    Config::load_from(&path)
}

fn refusal(loaded: anyhow::Result<Config>, expected: &str) {
    let err = format!("{:#}", loaded.expect_err(expected));
    assert!(err.contains(expected), "no {expected:?} in {err}");
}

/// What is not an address there may be a secret meant for another key.
#[test]
fn a_listen_address_that_is_none_is_not_repeated() {
    let err = format!("{:#}", load_with("listen", "opensesame", "").unwrap_err());
    assert!(err.contains("`listen`") && !err.contains("opensesame"), "{err}");
}

#[test]
fn a_listen_address_off_loopback_needs_the_opt_in() {
    for listen in ["0.0.0.0:8181", "192.168.1.5:8181", "[::]:8181"] {
        refusal(load_with("listen", listen, ""), "not a loopback address");
        assert!(
            load_with("listen", listen, "allow_non_loopback = true").is_ok(),
            "{listen}"
        );
    }
    refusal(load_with("listen", "localhost", ""), "not an ip:port");
    assert!(load_with("listen", "[::1]:8181", "").is_ok());
}

#[test]
fn core_is_reached_over_loopback_unless_opted_in() {
    let remote = "http://10.0.0.7:8090/_internal";
    refusal(load_with("core_internal_url", remote, ""), "not loopback");
    assert!(load_with("core_internal_url", remote, "allow_non_loopback = true").is_ok());
    for url in [
        "http://localhost:8090/_internal",
        "http://[::1]:8090/_internal",
        "http://127.0.0.1:8090/_internal/",
    ] {
        assert!(load_with("core_internal_url", url, "").is_ok(), "{url}");
    }
    refusal(
        load_with("core_internal_url", "http://localhost.evil.example/_internal", ""),
        "not loopback",
    );
}

#[test]
fn a_core_internal_url_that_would_only_get_404s_stops_the_load() {
    for url in [
        "http://127.0.0.1:8090",
        "http://127.0.0.1:8090/",
        "http://127.0.0.1:8090/internal",
        "http://127.0.0.1:8090/_internal/repos",
    ] {
        refusal(load_with("core_internal_url", url, ""), "/_internal");
    }
    refusal(
        load_with("core_internal_url", "ftp://127.0.0.1/_internal", ""),
        "expected http://",
    );
    refusal(load_with("core_internal_url", "127.0.0.1", ""), "not a URL");
}

#[test]
fn own_urls_other_instances_would_refuse_stop_the_load() {
    for (url, why) in [
        ("ftp://git.example.org", "invalid instance URL"),
        ("http://git.example.org", "insecure peers are not allowed"),
        ("https://192.168.1.5", "private"),
        ("https://127.0.0.1:8443", "loopback"),
        ("https://[fd00::1]", "private"),
        ("https://localhost", "this machine"),
        ("https://user:pw@git.example.org", "credentials"),
    ] {
        for key in ["own_web_base_url", "own_git_base_url"] {
            let line = format!("{key} = \"{url}\"");
            refusal(load(&line), why);
            refusal(load(&line), key);
        }
    }
    refusal(load("own_git_base_url = \"ssh://git@10.0.0.7:2222\""), "private");

    assert!(
        load("own_web_base_url = \"https://git.example.org\"\nown_git_base_url = \"ssh://git@git.example.org:2222\"")
            .is_ok()
    );
    assert!(load("allow_insecure_peers = true\nown_web_base_url = \"http://127.0.0.1:8080\"").is_ok());
}

#[test]
fn auto_link_needs_at_least_one_source() {
    refusal(load("auto_link_min_sources = 0"), "auto_link_min_sources");
    assert!(load("auto_link_min_sources = 1").is_ok());
}

#[test]
fn a_misspelt_key_stops_the_load_and_is_named() {
    refusal(load("allow_insecure_peer = true"), "allow_insecure_peer");
    refusal(load("[federation]\nlisten = \"127.0.0.1:1\""), "federation");
    // A key of another driver is as useless here as a misspelt one.
    refusal(load("endpoint_url = \"http://127.0.0.1:9000\""), "endpoint_url");
    assert!(load("engine = \"redb\"").is_ok(), "a storage key is known");
}

/// This binary refuses keys it doesn't know, and MinIO and R2 needed this one before v0.8.0.
#[test]
fn a_leftover_allow_unconditional_delete_does_not_stop_the_load() {
    load("allow_unconditional_delete = true").unwrap();
}

#[test]
fn an_unknown_key_s_value_is_never_quoted() {
    let err = format!("{:#}", load("internal_tokn = \"hunter2\"").unwrap_err());
    assert!(!err.contains("hunter2"), "{err}");
}

#[test]
fn the_shipped_example_loads() {
    let example = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../deploy/gitquarry-federation.minio-test.toml.example"
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gitquarry-federation.toml");
    gitquarry_test_support::private_file::write_private(&path, std::fs::read(example).unwrap()).unwrap();
    Config::load_from(&path).unwrap();
}

#[test]
fn the_instance_name_is_mandatory_and_a_valid_peer_name() {
    assert_eq!(load("").unwrap().instance_name, "acme");
    let without: String = MINIMAL
        .lines()
        .filter(|line| !line.contains("instance_name"))
        .map(|line| format!("{line}\n"))
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gitquarry-federation.toml");
    gitquarry_test_support::private_file::write_private(&path, without).unwrap();
    refusal(Config::load_from(&path), "instance_name");
    for name in ["", "/srv/git/bucket", "..", "-rf", "<b>", "\u{430}cme"] {
        refusal(load_with("instance_name", name, ""), "invalid `instance_name`");
    }
}

#[test]
fn an_address_off_loopback_warns_that_the_internal_secret_travels_unencrypted() {
    let logs = |key: &str, value: &str| {
        warnings(|| {
            load_with(key, value, "allow_non_loopback = true").unwrap();
        })
    };
    for (key, value) in [
        ("listen", "0.0.0.0:8181"),
        ("core_internal_url", "http://10.0.0.7:8090/_internal"),
        ("core_internal_url", "http://core.example:8090/_internal"),
    ] {
        let logs = logs(key, value);
        assert!(
            logs.contains(key) && logs.contains("plain HTTP") && logs.contains("TLS"),
            "{value}: {logs}"
        );
    }
    for (key, value) in [
        ("listen", "127.0.0.1:8181"),
        ("core_internal_url", "http://localhost:8090/_internal"),
        ("core_internal_url", "https://core.example/_internal"),
    ] {
        assert_eq!(logs(key, value), "", "{value}");
    }
}

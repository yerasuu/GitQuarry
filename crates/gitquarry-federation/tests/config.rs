use gitquarry_federation::config::*;

#[test]
fn rejects_a_config_missing_the_passphrase() {
    let toml = r#"
            driver = "local"
            bucket = "/tmp/whatever"
            listen = "127.0.0.1:8181"
            core_internal_url = "http://127.0.0.1:8090/_internal"
            internal_token = "shh"
            passphrase = ""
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

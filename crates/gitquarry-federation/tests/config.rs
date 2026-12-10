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
    std::fs::write(&path, toml).unwrap();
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
    std::fs::write(&path, format!("{MINIMAL}\n{extra}")).unwrap();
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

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

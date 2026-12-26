use gitquarry_artifacts::config::{Config, Limits};
use gitquarry_test_support::warnings;

fn write_config(dir: &std::path::Path, contents: &str) -> std::path::PathBuf {
    let path = dir.join("gitquarry-artifacts.toml");
    gitquarry_test_support::private_file::write_private(&path, contents).unwrap();
    path
}

const VALID: &str = r#"
    driver = "local"
    bucket = "test"
    passphrase = "secret"
    listen = "127.0.0.1:9092"
    core_internal_url = "http://127.0.0.1:9090/_internal"
    internal_token = "shared-secret"
"#;

fn load(contents: &str) -> anyhow::Result<Config> {
    let dir = tempfile::tempdir().unwrap();
    Config::load_from(&write_config(dir.path(), contents))
}

#[test]
fn load_from_rejects_a_blank_internal_token_previous() {
    let err = load(&format!("{VALID}internal_token_previous = \"\"\n")).unwrap_err();
    assert!(err.to_string().contains("internal_token_previous"), "{err}");
}

#[test]
fn load_from_rejects_a_missing_key() {
    let without_listen = VALID.replace("listen = \"127.0.0.1:9092\"", "");
    assert!(load(&without_listen).is_err());
}

#[test]
fn load_from_rejects_a_non_loopback_listen() {
    for listen in ["0.0.0.0:9092", "192.168.1.5:9092", "localhost:9092"] {
        let text = VALID.replace("127.0.0.1:9092", listen);
        assert!(load(&text).is_err(), "{listen} was accepted");
    }
    assert!(load(&VALID.replace("127.0.0.1:9092", "[::1]:9092")).is_ok());
}

#[test]
fn load_from_rejects_a_limit_out_of_range() {
    for extra in [
        "max_blob_bytes = 0",
        "max_blob_bytes = 99999999999999",
        "quota_bytes = 0",
        "max_versions_per_package = 0",
        "max_versions_per_package = 10001",
        "max_packument_bytes = 1048575",
        "max_packument_bytes = 4294967297",
        "max_concurrent_downloads = 0",
        "max_concurrent_downloads = 1025",
        "max_concurrent_publishes = 0",
        "max_concurrent_publishes = 1025",
        "download_idle_timeout_secs = 0",
        "download_idle_timeout_secs = 3601",
        "core_timeout_secs = 0",
        "core_timeout_secs = 3600",
        "core_connect_timeout_secs = 0",
    ] {
        let text = format!("{VALID}\n{extra}\n");
        assert!(load(&text).is_err(), "{extra} was accepted");
    }
}

#[test]
fn load_from_applies_limit_defaults_and_overrides() {
    let config = load(VALID).unwrap();
    assert_eq!(config.max_blob_bytes, 256 << 20);
    assert_eq!(config.quota_bytes, 10 << 30);
    assert_eq!(config.max_versions_per_package, 1000);
    assert_eq!(Limits::from(&config).max_versions_per_package, 1000);
    assert_eq!(Limits::from(&config).max_packument_bytes, 64 << 20);
    assert_eq!(Limits::from(&config).max_concurrent_downloads, 16);
    assert_eq!(Limits::from(&config).max_concurrent_publishes, 4);
    assert_eq!(Limits::from(&config).download_idle_timeout_secs, 60);
    assert_eq!(config.core_timeout_secs, 10);
    assert_eq!(config.core_connect_timeout_secs, 3);
    let config = load(&format!(
        "{VALID}\nmax_blob_bytes = 1048576\nmax_concurrent_downloads = 1\nmax_concurrent_publishes = 1024\ndownload_idle_timeout_secs = 3600\n"
    ))
    .unwrap();
    assert_eq!(config.max_blob_bytes, 1 << 20);
    assert_eq!(Limits::from(&config).max_concurrent_downloads, 1);
    assert_eq!(Limits::from(&config).max_concurrent_publishes, 1024);
    assert_eq!(Limits::from(&config).download_idle_timeout_secs, 3600);
}

#[test]
fn load_from_rejects_a_missing_passphrase() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_config(
        dir.path(),
        r#"
        driver = "local"
        bucket = "test"
        passphrase = ""
        listen = "127.0.0.1:9092"
        core_internal_url = "http://127.0.0.1:9090/_internal"
        internal_token = "shared-secret"
        "#,
    );
    assert!(Config::load_from(&path).is_err());
}

#[test]
fn load_from_rejects_a_missing_internal_token() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_config(
        dir.path(),
        r#"
        driver = "local"
        bucket = "test"
        passphrase = "secret"
        listen = "127.0.0.1:9092"
        core_internal_url = "http://127.0.0.1:9090/_internal"
        internal_token = ""
        "#,
    );
    assert!(Config::load_from(&path).is_err());
}

#[test]
fn load_from_accepts_a_valid_config() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_config(
        dir.path(),
        r#"
        driver = "local"
        bucket = "test"
        passphrase = "secret"
        listen = "127.0.0.1:9092"
        core_internal_url = "http://127.0.0.1:9090/_internal"
        internal_token = "shared-secret"
        "#,
    );
    let config = Config::load_from(&path).unwrap();
    assert_eq!(config.listen, "127.0.0.1:9092");
    assert_eq!(config.core_internal_url, "http://127.0.0.1:9090/_internal");
}

#[test]
fn shutdown_grace_secs_defaults_to_120_and_must_be_in_range() {
    let with = |extra: &str| load(&format!("{VALID}\n{extra}"));
    assert_eq!(with("").unwrap().shutdown_grace.duration().as_secs(), 120);
    assert_eq!(
        with("shutdown_grace_secs = 1")
            .unwrap()
            .shutdown_grace
            .duration()
            .as_secs(),
        1
    );
    assert_eq!(
        with("shutdown_grace_secs = 3600")
            .unwrap()
            .shutdown_grace
            .duration()
            .as_secs(),
        3600
    );
    for bad in ["0", "3601", "-5"] {
        let err = with(&format!("shutdown_grace_secs = {bad}")).unwrap_err();
        assert!(format!("{err:#}").contains("shutdown_grace_secs"), "{bad}: {err:#}");
    }
}

#[test]
fn a_core_internal_url_that_sends_the_internal_secret_in_clear_warns() {
    let logs = |url: &str| {
        let toml = VALID.replace("http://127.0.0.1:9090/_internal", url);
        warnings(|| {
            load(&toml).unwrap();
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
        load(&format!("{VALID}quota_byte = 5\n[tls]\ncert = \"not-for-the-log\"\n")).unwrap();
    });
    assert!(logs.contains("quota_byte") && logs.contains("tls"), "{logs}");
    assert!(!logs.contains("not-for-the-log"), "{logs}");
}

#[test]
fn every_key_artifacts_reads_loads_without_a_warning() {
    let every = "internal_token_previous = \"old\"\n\
        max_blob_bytes = 1048576\n\
        quota_bytes = 1048576\n\
        max_versions_per_package = 1\n\
        max_packument_bytes = 1048576\n\
        max_concurrent_downloads = 1\n\
        max_concurrent_publishes = 1\n\
        download_idle_timeout_secs = 1\n\
        core_timeout_secs = 1\n\
        core_connect_timeout_secs = 1\n\
        shutdown_grace_secs = 1\n\
        engine = \"redb\"\n";
    let logs = warnings(|| {
        load(&format!("{VALID}{every}")).unwrap();
    });
    assert!(!logs.contains("unknown config key"), "{logs}");
}

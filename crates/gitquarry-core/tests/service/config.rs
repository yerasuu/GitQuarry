use gitquarry_core::config::*;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_test_support::warnings;
use std::time::Duration;

fn load(toml: &str) -> anyhow::Result<Config> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(&path, toml).unwrap();
    Config::load_from(&path)
}

#[test]
fn parses_an_s3_bucket_with_driver_tag() {
    let toml = r#"
        [buckets.main]
        driver = "s3"
        bucket = "my-bucket"
        region = "us-east-1"
        access_key_id = "AKIA"
        secret_access_key = "secret"
        passphrase = "hunter2"
    "#;
    let config = load(toml).unwrap();
    let cfg = config.bucket("main").unwrap();
    assert_eq!(cfg.passphrase.expose(), "hunter2");
    let BackendConfig::S3(params) = &cfg.backend else {
        panic!("expected driver s3");
    };
    assert_eq!(params.bucket, "my-bucket");
    assert_eq!(params.region.as_deref(), Some("us-east-1"));
}

#[test]
fn parses_an_r2_bucket_deriving_endpoint_from_account_id() {
    let toml = r#"
        [buckets.cache]
        driver = "r2"
        bucket = "my-bucket"
        account_id = "abc123"
        access_key_id = "AKIA"
        secret_access_key = "secret"
        passphrase = "hunter2"
    "#;
    let config = load(toml).unwrap();
    let cfg = config.bucket("cache").unwrap();
    let BackendConfig::R2(params) = &cfg.backend else {
        panic!("expected driver r2");
    };
    assert_eq!(params.account_id, "abc123");
}

#[test]
fn rejects_a_bucket_missing_the_driver_tag() {
    // No `driver = "..."`: same "hard error over silent fallback"
    // stance as a missing `passphrase` — this used to be a valid
    // pre-driver config, so an existing gitquarry.toml needs the
    // one-line edit rather than getting silently guessed at.
    let toml = r#"
        [buckets.main]
        bucket = "my-bucket"
        access_key_id = "AKIA"
        secret_access_key = "secret"
        passphrase = "hunter2"
    "#;
    assert!(load(toml).is_err());
}

/// Two buckets is the normal shape once one exists purely as a backup
/// destination or a mirror target, so the served one has to be named.
#[test]
fn default_bucket_picks_the_served_one_among_several() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &path,
        r#"
        default_bucket = "main"

        [buckets.main]
        driver = "local"
        bucket = "/tmp/main"
        passphrase = "hunter2"

        [buckets.offsite]
        driver = "local"
        bucket = "/tmp/offsite"
        passphrase = "hunter2"
    "#,
    )
    .unwrap();
    let cfg = Config::load_from(&path).unwrap();
    assert_eq!(cfg.default_bucket_name(), Some("main"));
}

#[test]
fn several_buckets_without_a_default_leave_the_choice_to_the_caller() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &path,
        r#"
        [buckets.main]
        driver = "local"
        bucket = "/tmp/main"
        passphrase = "hunter2"

        [buckets.offsite]
        driver = "local"
        bucket = "/tmp/offsite"
        passphrase = "hunter2"
    "#,
    )
    .unwrap();
    let cfg = Config::load_from(&path).unwrap();
    assert_eq!(cfg.default_bucket_name(), None);
}

#[test]
fn a_single_bucket_still_needs_no_default() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &path,
        r#"
        [buckets.main]
        driver = "local"
        bucket = "/tmp/main"
        passphrase = "hunter2"
    "#,
    )
    .unwrap();
    let cfg = Config::load_from(&path).unwrap();
    assert_eq!(cfg.default_bucket_name(), Some("main"));
}

/// A typo'd default would otherwise only surface at startup, as the far
/// less obvious "bucket 'mian' not configured".
#[test]
fn rejects_a_default_bucket_naming_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &path,
        r#"
        default_bucket = "mian"

        [buckets.main]
        driver = "local"
        bucket = "/tmp/main"
        passphrase = "hunter2"
    "#,
    )
    .unwrap();
    let err = Config::load_from(&path).unwrap_err().to_string();
    assert!(err.contains("default_bucket"), "unexpected error: {err}");
}

/// s3db's relative `./local` default would follow each process's cwd (a git
/// hook runs inside the mirror) and be shared by every bucket in the file;
/// each bucket must get its own fixed spool directory instead.
#[test]
fn each_bucket_gets_its_own_absolute_spool_dir_by_default() {
    let toml = r#"
        [buckets.main]
        driver = "local"
        bucket = "/srv/main"
        passphrase = "hunter2"

        [buckets.backup]
        driver = "local"
        bucket = "/srv/backup"
        passphrase = "hunter2"
    "#;
    let config = load(toml).unwrap();
    let main = &config.bucket("main").unwrap().resilience.local_dir;
    let backup = &config.bucket("backup").unwrap().resilience.local_dir;
    assert!(main.is_absolute(), "{}", main.display());
    assert_ne!(main, backup);
}

#[test]
fn a_relative_spool_dir_resolves_against_the_config_file() {
    let config_path = std::path::Path::new("/etc/gitquarry/gitquarry.toml");
    assert_eq!(
        resolve_local_dir("main", std::path::Path::new("state"), config_path),
        std::path::Path::new("/etc/gitquarry/state")
    );
    assert_eq!(
        resolve_local_dir("main", std::path::Path::new("/var/lib/gq"), config_path),
        std::path::Path::new("/var/lib/gq")
    );
}

/// s3db wipes an on-disk cache dir whenever a backend is built over it, so a
/// relative one must not follow the cwd (a hook runs inside the mirror) or
/// be shared by buckets: it goes under each bucket's own cache directory.
#[test]
fn a_relative_cache_dir_lands_under_the_buckets_own_cache_dir() {
    let toml = r#"
        [buckets.main]
        driver = "local"
        bucket = "/srv/main"
        passphrase = "hunter2"
        [buckets.main.resilience.cache.backing]
        kind = "disk"
        dir = "s3db"

        [buckets.other]
        driver = "local"
        bucket = "/srv/other"
        passphrase = "hunter2"
        [buckets.other.resilience.cache.backing]
        kind = "redb"
        dir = "/var/cache/gq/other"
    "#;
    let config = load(toml).unwrap();
    let s3db::CacheBacking::Disk { dir, .. } = &config.bucket("main").unwrap().resilience.cache.backing else {
        panic!("not a disk backing");
    };
    assert!(dir.is_absolute(), "{}", dir.display());
    assert!(dir.ends_with("gitquarry/s3db-cache/main/s3db"), "{}", dir.display());
    let s3db::CacheBacking::Redb { dir, .. } = &config.bucket("other").unwrap().resilience.cache.backing else {
        panic!("not a redb backing");
    };
    assert_eq!(dir, std::path::Path::new("/var/cache/gq/other"));
}

#[test]
fn rejects_a_tracker_section_with_a_blank_internal_token() {
    for token in ["", "   "] {
        let toml = format!(
            r#"
            [buckets.main]
            driver = "s3"
            bucket = "my-bucket"
            access_key_id = "AKIA"
            secret_access_key = "secret"
            passphrase = "hunter2"

            [tracker]
            internal_bind = "127.0.0.1:8091"
            internal_token = "{token}"
            tracker_url = "http://127.0.0.1:8092"
            "#
        );
        let err = load(&toml).unwrap_err();
        assert!(err.to_string().contains("internal_token"), "{err}");
    }
}

#[test]
fn rejects_an_artifacts_section_with_a_blank_internal_token() {
    for token in ["", "   "] {
        let toml = format!(
            r#"
            [buckets.main]
            driver = "s3"
            bucket = "my-bucket"
            access_key_id = "AKIA"
            secret_access_key = "secret"
            passphrase = "hunter2"

            [artifacts]
            internal_bind = "127.0.0.1:8093"
            internal_token = "{token}"
            artifacts_url = "http://127.0.0.1:9092"
            "#
        );
        let err = load(&toml).unwrap_err();
        assert!(err.to_string().contains("[artifacts]"), "{err}");
    }
}

#[test]
fn reads_an_artifacts_section() {
    let toml = r#"
        [buckets.main]
        driver = "s3"
        bucket = "my-bucket"
        access_key_id = "AKIA"
        secret_access_key = "secret"
        passphrase = "hunter2"

        [artifacts]
        internal_bind = "127.0.0.1:8093"
        internal_token = "t"
        artifacts_url = "http://127.0.0.1:9092"
    "#;
    let config = load(toml).unwrap();
    let artifacts = config.artifacts().unwrap();
    assert_eq!(artifacts.internal_bind, "127.0.0.1:8093");
    assert_eq!(artifacts.artifacts_url, "http://127.0.0.1:9092");
}

#[test]
fn rejects_a_blank_internal_token_previous_in_every_module_section() {
    let sections = [
        ("federation", "federation_url"),
        ("tracker", "tracker_url"),
        ("artifacts", "artifacts_url"),
    ];
    for (section, url_key) in sections {
        let toml = format!(
            r#"
            [buckets.main]
            driver = "local"
            bucket = "/tmp/gq"
            passphrase = "hunter2"

            [{section}]
            internal_bind = "127.0.0.1:8090"
            internal_token = "t"
            internal_token_previous = "  "
            {url_key} = "http://127.0.0.1:8181"
            "#
        );
        let err = load(&toml).unwrap_err();
        assert!(err.to_string().contains("internal_token_previous"), "{err}");
    }
}

#[test]
fn rejects_a_federation_section_with_a_blank_internal_token() {
    for token in ["", "   "] {
        let toml = format!(
            r#"
            [buckets.main]
            driver = "s3"
            bucket = "my-bucket"
            access_key_id = "AKIA"
            secret_access_key = "secret"
            passphrase = "hunter2"

            [federation]
            internal_bind = "127.0.0.1:8090"
            internal_token = "{token}"
            federation_url = "http://127.0.0.1:8181"
            "#
        );
        let err = load(&toml).unwrap_err();
        assert!(err.to_string().contains("internal_token"), "{err}");
    }
}

const ONE_BUCKET: &str = r#"
    [buckets.main]
    driver = "local"
    bucket = "/tmp/gq"
    passphrase = "hunter2"
"#;

#[test]
fn a_config_without_an_api_section_keeps_the_api_defaults() {
    let config = load(ONE_BUCKET).unwrap();
    assert_eq!(config.api().requests_per_minute, 120);
    assert_eq!(config.api().failed_auth_per_minute, 30);
    assert_eq!(config.api().max_page_size, 100);
    assert_eq!(config.api().max_response_bytes, 1024 * 1024);
}

#[test]
fn the_api_section_lowers_the_limits() {
    let config = load(&format!(
        "{ONE_BUCKET}\n[api]\nrequests_per_minute = 10\nmax_page_size = 20\nmax_response_bytes = 65536\n"
    ))
    .unwrap();
    assert_eq!(config.api().requests_per_minute, 10);
    assert_eq!(config.api().max_page_size, 20);
    assert_eq!(config.api().max_response_bytes, 65536);
    assert_eq!(config.api().failed_auth_per_minute, 30);
}

#[test]
fn rejects_api_limits_outside_their_range_or_unknown_keys() {
    for section in [
        "requests_per_minute = 0",
        "requests_per_minute = 1201",
        "failed_auth_per_minute = 301",
        "max_page_size = 0",
        "max_page_size = 101",
        "max_response_bytes = 4095",
        "max_response_bytes = 8388609",
        "request_per_minute = 10",
    ] {
        assert!(load(&format!("{ONE_BUCKET}\n[api]\n{section}\n")).is_err(), "{section}");
    }
}

#[test]
fn the_lfs_section_defaults_and_overrides() {
    let config = load(ONE_BUCKET).unwrap();
    assert_eq!(config.lfs().max_object_bytes, 2 << 30);
    assert_eq!(config.lfs().max_concurrent_downloads, 16);
    let config = load(&format!(
        "{ONE_BUCKET}\n[lfs]\nmax_object_bytes = 1048576\nmax_concurrent_downloads = 2\n"
    ))
    .unwrap();
    assert_eq!(config.lfs().max_object_bytes, 1 << 20);
    assert_eq!(config.lfs().max_concurrent_downloads, 2);
}

#[test]
fn rejects_lfs_limits_outside_their_range_or_unknown_keys() {
    for section in [
        "max_object_bytes = 1048575",
        "max_object_bytes = 68719476737",
        "max_concurrent_downloads = 0",
        "max_concurrent_downloads = 1025",
        "max_object_size = 1048576",
    ] {
        assert!(load(&format!("{ONE_BUCKET}\n[lfs]\n{section}\n")).is_err(), "{section}");
    }
}

#[test]
fn the_automatic_repack_is_off_unless_given_a_number_of_packs_in_range() {
    assert_eq!(load(ONE_BUCKET).unwrap().maintenance().repack_at_packs, 0);
    let section = |line: &str| load(&format!("{ONE_BUCKET}\n[maintenance]\n{line}\n"));
    assert_eq!(section("").unwrap().maintenance().repack_at_packs, 0);
    for packs in [0, 2, 10_000] {
        let config = section(&format!("repack_at_packs = {packs}")).unwrap();
        assert_eq!(config.maintenance().repack_at_packs, packs);
    }
    for packs in [1, 10_001] {
        let err = section(&format!("repack_at_packs = {packs}")).unwrap_err();
        assert!(format!("{err:#}").contains("out of range"), "{err:#}");
    }
    assert!(section("repack_at_pack = 50").is_err());
}

#[test]
fn the_shutdown_grace_is_unset_by_default_and_read_in_seconds() {
    assert_eq!(load(ONE_BUCKET).unwrap().shutdown_grace(), None);
    let config = load(&format!("shutdown_grace_secs = 30\n{ONE_BUCKET}")).unwrap();
    assert_eq!(
        config.shutdown_grace().map(|g| g.duration()),
        Some(std::time::Duration::from_secs(30))
    );
}

#[test]
fn rejects_a_shutdown_grace_outside_one_second_to_an_hour() {
    for secs in [0, 3601] {
        let err = load(&format!("shutdown_grace_secs = {secs}\n{ONE_BUCKET}")).unwrap_err();
        assert!(format!("{err:#}").contains("out of range"), "{err:#}");
    }
    assert!(load(&format!("shutdown_grace_secs = 3600\n{ONE_BUCKET}")).is_ok());
}

#[test]
fn the_shutdown_unready_phase_is_unset_by_default_and_admits_zero() {
    assert_eq!(load(ONE_BUCKET).unwrap().shutdown_unready(), None);
    let config = load(&format!("shutdown_unready_secs = 0\n{ONE_BUCKET}")).unwrap();
    assert_eq!(
        config.shutdown_unready().map(|u| u.duration()),
        Some(std::time::Duration::ZERO)
    );
    let err = load(&format!("shutdown_unready_secs = 301\n{ONE_BUCKET}")).unwrap_err();
    assert!(format!("{err:#}").contains("out of range"), "{err:#}");
}

#[test]
fn a_push_creates_no_repo_by_default_and_a_private_one_once_allowed() {
    assert_eq!(load(ONE_BUCKET).unwrap().push_create(), None);
    let allowed = load(&format!("allow_push_create = true\n{ONE_BUCKET}")).unwrap();
    assert_eq!(allowed.push_create(), Some(Visibility::Private));
}

#[test]
fn the_push_create_visibility_counts_only_where_a_push_may_create() {
    for (value, expected) in [
        ("public", Visibility::Public),
        ("limited", Visibility::Limited),
        ("private", Visibility::Private),
        ("unlisted", Visibility::Unlisted),
    ] {
        let chosen = format!("push_create_visibility = \"{value}\"\n{ONE_BUCKET}");
        assert_eq!(load(&chosen).unwrap().push_create(), None, "{value}");
        let allowed = load(&format!("allow_push_create = true\n{chosen}")).unwrap();
        assert_eq!(allowed.push_create(), Some(expected), "{value}");
    }
}

#[test]
fn rejects_a_push_create_visibility_that_does_not_exist() {
    for value in ["Public", "internal", ""] {
        let err = load(&format!("push_create_visibility = \"{value}\"\n{ONE_BUCKET}")).unwrap_err();
        assert!(format!("{err:#}").contains("push_create_visibility"), "{err:#}");
    }
}

#[test]
fn accounts_have_no_repo_limit_unless_one_above_zero_is_set() {
    assert_eq!(load(ONE_BUCKET).unwrap().max_repos_per_account(), None);
    for (value, expected) in [("0", None), ("25", std::num::NonZeroU32::new(25))] {
        let config = load(&format!("max_repos_per_account = {value}\n{ONE_BUCKET}")).unwrap();
        assert_eq!(config.max_repos_per_account(), expected, "{value}");
    }
    for value in ["-1", "\"many\"", "4294967296"] {
        let err = load(&format!("max_repos_per_account = {value}\n{ONE_BUCKET}")).unwrap_err();
        assert!(format!("{err:#}").contains("max_repos_per_account"), "{err:#}");
    }
}

#[test]
fn the_configuration_doc_example_loads_with_the_push_create_keys_at_top_level() {
    let doc = include_str!("../../../../docs/configuration.md");
    let example = doc
        .split("```toml\n")
        .skip(1)
        .filter_map(|block| block.split("```").next())
        .find(|block| block.contains("[buckets.myrepo]"))
        .unwrap();
    let config = load(example).unwrap();
    assert_eq!(config.push_create(), Some(Visibility::Private));
    assert!(config.bucket("myrepo").is_ok());
}

/// Writes a one-bucket `gitquarry.toml` over the local bucket `data` in `dir`
/// with `passphrase` as written, and loads it.
fn local_bucket_config(dir: &std::path::Path, passphrase: &str) -> Config {
    let path = dir.join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &path,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"redb\"\nbucket = \"{}\"\npassphrase = \"{passphrase}\"\n\
             [buckets.main.resilience]\nlocal_dir = \"spool\"\n",
            dir.join("data").display()
        ),
    )
    .unwrap();
    Config::load_from(&path).unwrap()
}

/// Bootstraps (or reopens) the bucket's key under its configured passphrase
/// and returns its cipher.
async fn open_bucket(config: &Config) -> anyhow::Result<gitquarry_core::crypto::Cipher> {
    let bucket = config.bucket("main").unwrap();
    let backend = gitquarry_core::storage::build_backend(bucket).unwrap().backend;
    gitquarry_core::crypto::bootstrap::get_or_create_cipher(backend.as_ref(), bucket.passphrase.expose()).await
}

#[tokio::test]
async fn a_passphrase_from_a_file_opens_the_bucket_sealed_with_the_literal() {
    use gitquarry_core::crypto::CompressionStrategy;
    let dir = tempfile::tempdir().unwrap();
    let literal = open_bucket(&local_bucket_config(dir.path(), "correct horse"))
        .await
        .unwrap();
    let sealed = literal.seal("probe", b"payload", CompressionStrategy::None).unwrap();
    drop(literal);

    let good = dir.path().join("passphrase");
    gitquarry_test_support::private_file::write_private(&good, "correct horse\n").unwrap();
    let config = local_bucket_config(dir.path(), &format!("file:{}", good.display()));
    assert_eq!(config.bucket("main").unwrap().passphrase.expose(), "correct horse");
    let from_file = open_bucket(&config).await.unwrap();
    assert_eq!(from_file.open("probe", &sealed).unwrap(), b"payload");
    drop(from_file);

    let wrong = dir.path().join("wrong");
    gitquarry_test_support::private_file::write_private(&wrong, "battery staple\n").unwrap();
    let config = local_bucket_config(dir.path(), &format!("file:{}", wrong.display()));
    assert!(open_bucket(&config).await.is_err());
}

#[test]
fn a_missing_credential_source_fails_the_load_without_showing_other_secrets() {
    let toml = r#"
        [buckets.main]
        driver = "s3"
        bucket = "my-bucket"
        access_key_id = "AKIA-LITERAL"
        secret_access_key = "file:/gitquarry-test/absent"
        passphrase = "hunter2"
    "#;
    let err = format!("{:#}", load(toml).unwrap_err());
    assert!(err.contains("`file:/gitquarry-test/absent`"), "{err}");
    assert!(err.contains("buckets.main.secret_access_key"), "{err}");
    assert!(!err.contains("AKIA-LITERAL") && !err.contains("hunter2"), "{err}");
}

#[test]
fn write_new_keeps_a_passphrase_that_looks_like_a_source_literal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gitquarry.toml");
    let bucket = BucketConfig {
        backend: BackendConfig::Local(LocalParams::new(
            dir.path().join("data").display().to_string(),
            LocalEngine::Redb,
        )),
        passphrase: "env:NOT_A_VARIABLE".to_string().into(),
        resilience: Default::default(),
    };
    Config::write_new(&path, "main", &bucket).unwrap();

    let config = Config::load_from(&path).unwrap();
    assert_eq!(config.bucket("main").unwrap().passphrase.expose(), "env:NOT_A_VARIABLE");
}

#[test]
fn rejects_a_module_internal_bind_that_is_not_loopback() {
    let sections = [
        ("federation", "federation_url"),
        ("tracker", "tracker_url"),
        ("artifacts", "artifacts_url"),
    ];
    for (section, url_key) in sections {
        for bind in ["0.0.0.0:8091", "192.168.1.5:8091", "localhost:8091"] {
            let toml = format!(
                r#"
                [buckets.main]
                driver = "s3"
                bucket = "my-bucket"
                access_key_id = "AKIA"
                secret_access_key = "secret"
                passphrase = "hunter2"

                [{section}]
                internal_bind = "{bind}"
                internal_token = "t"
                {url_key} = "http://127.0.0.1:9092"
                "#
            );
            let err = load(&toml).unwrap_err();
            assert!(err.to_string().contains("internal_bind"), "{section} {bind}: {err}");
        }
    }
}

#[test]
fn the_token_lifetime_maximum_defaults_to_a_year_and_only_an_explicit_zero_lifts_it() {
    use gitquarry_core::auth::domain::pat::DEFAULT_MAX_LIFETIME_DAYS;
    let config = load(ONE_BUCKET).unwrap();
    assert_eq!(config.api().max_token_lifetime_days, None);
    let limits = gitquarry_core::api::limits::ApiLimits::new(config.api());
    assert_eq!(limits.max_token_lifetime_days(), Some(DEFAULT_MAX_LIFETIME_DAYS));
    assert_eq!(DEFAULT_MAX_LIFETIME_DAYS, 365);

    let config = load(&format!("{ONE_BUCKET}\n[api]\nrequests_per_minute = 60\n")).unwrap();
    let limits = gitquarry_core::api::limits::ApiLimits::new(config.api());
    assert_eq!(limits.max_token_lifetime_days(), Some(DEFAULT_MAX_LIFETIME_DAYS));

    let config = load(&format!("{ONE_BUCKET}\n[api]\nmax_token_lifetime_days = 0\n")).unwrap();
    assert_eq!(config.api().max_token_lifetime_days, Some(0));
    let limits = gitquarry_core::api::limits::ApiLimits::new(config.api());
    assert_eq!(limits.max_token_lifetime_days(), None);

    let config = load(&format!("{ONE_BUCKET}\n[api]\nmax_token_lifetime_days = 30\n")).unwrap();
    let limits = gitquarry_core::api::limits::ApiLimits::new(config.api());
    assert_eq!(limits.max_token_lifetime_days(), Some(30));

    let ceiling = gitquarry_core::auth::domain::pat::MAX_LIFETIME_DAYS;
    assert!(load(&format!("{ONE_BUCKET}\n[api]\nmax_token_lifetime_days = {ceiling}\n")).is_ok());
    assert!(
        load(&format!(
            "{ONE_BUCKET}\n[api]\nmax_token_lifetime_days = {}\n",
            ceiling + 1
        ))
        .is_err()
    );
}

/// `[api] {keys}`, and the most days it gives a token by how much it can do.
fn token_maxima(keys: &str) -> anyhow::Result<[Option<u32>; 3]> {
    use gitquarry_core::auth::token_permissions::Risk;
    let config = load(&format!("{ONE_BUCKET}\n[api]\n{keys}\n"))?;
    let limits = gitquarry_core::api::limits::ApiLimits::new(config.api());
    Ok([Risk::Normal, Risk::Sensitive, Risk::Administration].map(|risk| limits.max_token_lifetime_days_for(risk)))
}

#[test]
fn the_maxima_of_riskier_tokens_never_pass_the_general_one_nor_are_lifted() {
    for (keys, maxima) in [
        ("", [Some(365), Some(90), Some(30)]),
        ("max_token_lifetime_days = 0", [None, Some(90), Some(30)]),
        ("max_token_lifetime_days = 60", [Some(60), Some(60), Some(30)]),
        ("max_token_lifetime_days = 7", [Some(7), Some(7), Some(7)]),
        (
            "max_sensitive_token_lifetime_days = 14",
            [Some(365), Some(14), Some(14)],
        ),
        (
            "max_sensitive_token_lifetime_days = 200\nmax_admin_token_lifetime_days = 200",
            [Some(365), Some(200), Some(200)],
        ),
        ("max_admin_token_lifetime_days = 1", [Some(365), Some(90), Some(1)]),
    ] {
        assert_eq!(token_maxima(keys).unwrap(), maxima, "{keys}");
    }
    for (keys, at_fault) in [
        ("max_sensitive_token_lifetime_days = 0", "max_sensitive"),
        ("max_admin_token_lifetime_days = 0", "max_admin"),
        ("max_sensitive_token_lifetime_days = 366", "max_sensitive"),
        (
            "max_token_lifetime_days = 60\nmax_sensitive_token_lifetime_days = 61",
            "max_sensitive",
        ),
        (
            "max_token_lifetime_days = 0\nmax_sensitive_token_lifetime_days = 3651",
            "max_sensitive",
        ),
        ("max_admin_token_lifetime_days = 91", "max_admin"),
        (
            "max_sensitive_token_lifetime_days = 14\nmax_admin_token_lifetime_days = 15",
            "max_admin",
        ),
    ] {
        let refused = token_maxima(keys).unwrap_err().to_string();
        assert!(
            refused.contains(at_fault) && refused.contains("out of range"),
            "{keys}: {refused}"
        );
    }
}

#[test]
fn the_tracker_internal_bind_may_be_non_loopback_only_with_the_flag() {
    let toml = |bind: &str, extra: &str| {
        format!(
            r#"
            [buckets.main]
            driver = "s3"
            bucket = "my-bucket"
            access_key_id = "AKIA"
            secret_access_key = "secret"
            passphrase = "hunter2"

            [tracker]
            internal_bind = "{bind}"
            internal_token = "t"
            tracker_url = "http://127.0.0.1:9092"
            {extra}
            "#
        )
    };
    for bind in ["127.0.0.1:8091", "[::1]:8091"] {
        load(&toml(bind, "")).unwrap();
    }
    for bind in ["0.0.0.0:8091", "localhost:8091"] {
        let err = load(&toml(bind, "")).unwrap_err();
        assert!(err.to_string().contains("allow_non_loopback") || err.to_string().contains("not an ip:port"));
    }
    load(&toml("0.0.0.0:8091", "allow_non_loopback = true")).unwrap();
    let err = load(&toml("localhost:8091", "allow_non_loopback = true")).unwrap_err();
    assert!(err.to_string().contains("not an ip:port"), "{err}");
}

const MIRRORS_BASE: &str = r#"
    [buckets.main]
    driver = "local"
    bucket = "/tmp/x"
    passphrase = "hunter2"
"#;

fn ranges(config: &Config, host: &str) -> Vec<String> {
    let trust = &config.mirrors().asset_trust;
    trust.for_host(host).iter().map(ToString::to_string).collect()
}

#[test]
fn mirrors_asset_trust_defaults_to_none() {
    let config = load(MIRRORS_BASE).unwrap();
    assert!(ranges(&config, "ghes.example.com").is_empty());
    assert_eq!(config.mirrors().asset_trust.to_string(), "asset_trusted_cidrs: none");
}

#[test]
fn mirrors_asset_trust_belongs_to_the_exact_forge_host() {
    let config = load(&format!(
        r#"{MIRRORS_BASE}
        [mirrors.forges."GHES.example.com"]
        asset_trusted_cidrs = ["10.0.0.0/8", "192.168.1.5"]
        [mirrors.forges."[fd00:0::1]"]
        asset_trusted_cidrs = ["fd00::/64"]
        "#
    ))
    .unwrap();
    assert_eq!(ranges(&config, "ghes.example.com"), ["10.0.0.0/8", "192.168.1.5/32"]);
    assert_eq!(ranges(&config, "fd00::1"), ["fd00::/64"]);
    for other in ["example.com", "a.ghes.example.com", "github.com", "fd00::2", ""] {
        assert!(ranges(&config, other).is_empty(), "{other}");
    }
    assert_eq!(
        config.mirrors().asset_trust.to_string(),
        "asset_trusted_cidrs: fd00::1 -> fd00::/64; ghes.example.com -> 10.0.0.0/8, 192.168.1.5/32"
    );
}

#[test]
fn mirrors_reject_nonsense() {
    let forge = |host: &str, cidr: &str| {
        format!("{MIRRORS_BASE}\n[mirrors.forges.\"{host}\"]\nasset_trusted_cidrs = [{cidr}]\n")
    };
    for bad in ["\"storage.internal\"", "\"10.0.0.1/8\"", "\"10.0.0.0/33\"", "\"\""] {
        let err = load(&forge("ghes.example.com", bad)).unwrap_err();
        assert!(format!("{err:#}").contains("asset_trusted_cidrs"), "{bad}: {err:#}");
    }
    for host in [
        "",
        "*.example.com",
        "https://ghes.example.com",
        "ghes.example.com:8443",
        "ghes/x",
    ] {
        let err = load(&forge(host, "\"10.0.0.0/8\"")).unwrap_err();
        assert!(format!("{err:#}").contains("one forge host"), "{host}: {err:#}");
    }
    let twice = format!(
        "{}[mirrors.forges.\"GHES.example.com\"]\nasset_trusted_cidrs = []\n",
        forge("ghes.example.com", "")
    );
    let err = load(&twice).unwrap_err();
    assert!(format!("{err:#}").contains("already declared"), "{err:#}");
    assert!(load(&format!("{MIRRORS_BASE}\n[mirrors]\nunknown = 1\n")).is_err());
}

#[test]
fn mirrors_pack_memory_has_no_limit_until_one_is_set() {
    assert_eq!(load(MIRRORS_BASE).unwrap().mirrors().pack_max_memory(), None);
    let with = |value: &str| load(&format!("{MIRRORS_BASE}\n[mirrors]\npack_max_memory_mib = {value}\n"));
    let config = with("2048").unwrap();
    assert_eq!(config.mirrors().pack_max_memory(), Some(2 << 30));
    for bad in ["0", "-1", "\"2GiB\""] {
        let err = with(bad).unwrap_err();
        assert!(format!("{err:#}").contains("pack_max_memory_mib"), "{bad}: {err:#}");
    }
}

#[test]
fn mirrors_former_global_ranges_are_refused_even_empty() {
    for old in ["[\"10.0.0.0/8\"]", "[]", "\"10.0.0.0/8\""] {
        let err = load(&format!("{MIRRORS_BASE}\n[mirrors]\nasset_trusted_cidrs = {old}\n")).unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("no longer accepted") && text.contains("[mirrors.forges."),
            "{old}: {text}"
        );
    }
}

#[test]
fn a_non_loopback_tracker_bind_warns_that_the_internal_secret_travels_unencrypted() {
    let toml = |bind: &str, extra: &str| {
        format!(
            r#"{MIRRORS_BASE}
            [tracker]
            internal_bind = "{bind}"
            internal_token = "t"
            tracker_url = "http://127.0.0.1:9092"
            {extra}
            "#
        )
    };
    let logs = warnings(|| {
        load(&toml("0.0.0.0:8091", "allow_non_loopback = true")).unwrap();
    });
    assert!(logs.contains("plain HTTP") && logs.contains("TLS"), "{logs}");
    let logs = warnings(|| {
        load(&toml("127.0.0.1:8091", "")).unwrap();
    });
    assert_eq!(logs, "");
}

#[test]
fn a_module_url_that_sends_the_internal_secret_in_clear_warns() {
    for (section, key) in [
        ("federation", "federation_url"),
        ("tracker", "tracker_url"),
        ("artifacts", "artifacts_url"),
    ] {
        let logs = |url: &str| {
            let toml = format!(
                r#"{MIRRORS_BASE}
                [{section}]
                internal_bind = "127.0.0.1:8091"
                internal_token = "t"
                {key} = "{url}"
                "#
            );
            warnings(|| {
                load(&toml).unwrap();
            })
        };
        for url in ["http://10.0.0.7:9092", "HTTP://user:pw@modules.example:9092"] {
            let logs = logs(url);
            assert!(
                logs.contains(&format!("[{section}] {key}")) && logs.contains("plain HTTP") && logs.contains("TLS"),
                "{url}: {logs}"
            );
            assert!(!logs.contains("pw"), "{logs}");
        }
        for url in [
            "http://127.0.0.1:9092",
            "http://[::1]:9092",
            "http://localhost:9092",
            "https://modules.example",
        ] {
            assert_eq!(logs(url), "", "{url}");
        }
    }
}

/// The pre-receive hook loads the config once per push.
#[test]
fn a_quiet_load_does_not_repeat_the_cleartext_url_warning() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gitquarry.toml");
    let toml = format!(
        r#"{MIRRORS_BASE}
        [tracker]
        internal_bind = "127.0.0.1:8091"
        internal_token = "t"
        tracker_url = "http://10.0.0.7:9092"
        "#
    );
    gitquarry_test_support::private_file::write_private(&path, toml).unwrap();
    let logs = warnings(|| {
        Config::load_from_quiet(&path).unwrap();
    });
    assert_eq!(logs, "");
}

/// The pre-receive hook loads the config once per push.
#[test]
fn a_quiet_load_does_not_repeat_the_non_loopback_bind_warning() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gitquarry.toml");
    let toml = format!(
        r#"{MIRRORS_BASE}
        [tracker]
        internal_bind = "0.0.0.0:8091"
        internal_token = "t"
        tracker_url = "http://127.0.0.1:9092"
        allow_non_loopback = true
        "#
    );
    gitquarry_test_support::private_file::write_private(&path, toml).unwrap();
    let logs = warnings(|| {
        Config::load_from_quiet(&path).unwrap();
    });
    assert_eq!(logs, "");
}

#[test]
fn the_web_ui_is_on_unless_turned_off() {
    assert!(load(MIRRORS_BASE).unwrap().web().enabled);
    let off = load(&format!("{MIRRORS_BASE}\n[web]\nenabled = false\n")).unwrap();
    assert!(!off.web().enabled);
}

/// A misspelt key would leave the UI on without a word.
#[test]
fn an_unknown_web_key_is_refused() {
    let error = load(&format!("{MIRRORS_BASE}\n[web]\nenable = false\n")).unwrap_err();
    assert!(format!("{error:#}").contains("unknown field `enable`"), "{error:#}");
}

#[test]
fn the_hybrid_ssh_host_key_is_on_unless_turned_off() {
    assert!(load(ONE_BUCKET).unwrap().ssh().hybrid_host_key);
    let off = load(&format!("{ONE_BUCKET}\n[ssh]\nhybrid_host_key = false\n")).unwrap();
    assert!(!off.ssh().hybrid_host_key);
    let error = load(&format!("{ONE_BUCKET}\n[ssh]\nhybrid_key = false\n")).unwrap_err();
    assert!(format!("{error:#}").contains("unknown field `hybrid_key`"), "{error:#}");
}

/// The quoted keys of the unknown key warnings that loading `toml` logs,
/// whether the load then succeeds or not.
fn unknown_keys(toml: &str) -> Vec<String> {
    let logs = warnings(|| drop(load(toml)));
    logs.lines()
        .filter(|line| line.contains("unknown config key"))
        .map(|line| line.rsplit_once("key=").unwrap().1.trim_matches('"').to_string())
        .collect()
}

/// A misspelt key leaves its default in force, which nothing else tells.
#[test]
fn an_unknown_key_is_warned_about_at_every_level_and_does_not_stop_the_load() {
    let toml = r#"
        allow_push_create = true
        push_create_visiblity = "unlisted"
        [buckets.main]
        driver = "s3"
        bucket = "my-bucket"
        regoin = "us-east-1"
        access_key_id = "AKIA"
        secret_access_key = "secret"
        passphrase = "hunter2"
        [buckets.main.resilience]
        max_retrys = 1
        [buckets.main.resilience.circuit_breaker]
        threshold = 1
        [buckets.main.resilience.cache]
        max_entrys = 1
        [buckets.main.resilience.cache.backing]
        kind = "disk"
        dir = "c"
        path = "c"
        [federation]
        internal_bind = "127.0.0.1:1"
        internal_token = "t"
        federation_url = "http://127.0.0.1:2"
        allow_insecure_peer = true
        [tracker]
        internal_bind = "127.0.0.1:3"
        internal_token = "t"
        tracker_url = "http://127.0.0.1:4"
        internal_token_prev = "leaked-secret"
        [artifacts]
        internal_bind = "127.0.0.1:5"
        internal_token = "t"
        artifacts_url = "http://127.0.0.1:6"
        quota_bytes = 1
        [hooks]
        log_max_mb = 1
        [webhook]
        allow_http = true
    "#;
    let config = load(toml).unwrap();
    assert_eq!(config.push_create(), Some(Visibility::Private));

    let mut keys = unknown_keys(toml);
    keys.sort();
    assert_eq!(
        keys,
        [
            "artifacts.quota_bytes",
            "buckets.main.regoin",
            "buckets.main.resilience.cache.backing.path",
            "buckets.main.resilience.cache.max_entrys",
            "buckets.main.resilience.circuit_breaker.threshold",
            "buckets.main.resilience.max_retrys",
            "federation.allow_insecure_peer",
            "hooks.log_max_mb",
            "push_create_visiblity",
            "tracker.internal_token_prev",
            "webhook",
        ]
    );
    let logs = warnings(|| drop(load(toml)));
    assert!(!logs.contains("leaked-secret"), "{logs}");
}

/// The misspelt key is what explains the error that follows.
#[test]
fn an_unknown_key_is_warned_about_even_if_the_load_fails_for_want_of_the_right_one() {
    let toml = "[buckets.main]\ndriver = \"local\"\nbucket = \"/tmp/gq\"\npasphrase = \"hunter2\"\n";
    assert!(load(toml).is_err());
    assert_eq!(unknown_keys(toml), ["buckets.main.pasphrase"]);
}

#[test]
fn a_quiet_load_does_not_warn_about_an_unknown_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(&path, format!("nonsense = 1\n{ONE_BUCKET}")).unwrap();
    let logs = warnings(|| {
        Config::load_from_quiet(&path).unwrap();
    });
    assert_eq!(logs, "");
}

/// `text` with its commented-out keys and sections turned on.
fn uncommented(text: &str) -> String {
    let is_toml = |line: &str| {
        let key = line.split(" = ").next().unwrap_or_default();
        line.starts_with('[') && line.split('#').next().unwrap_or_default().trim_end().ends_with(']')
            || line.contains(" = ")
                && key
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    };
    text.lines()
        .map(|line| line.strip_prefix("# ").filter(|rest| is_toml(rest)).unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn no_example_or_documented_key_is_taken_for_an_unknown_one() {
    let docs = [
        include_str!("../../../../README.md"),
        include_str!("../../../../docs/configuration.md"),
        include_str!("../../../../docs/docker.md"),
        include_str!("../../../../docs/mirror-releases.md"),
        include_str!("../../../../docs/federation-binary-split-concept.md"),
        include_str!("../../../../docs/federation-test-catalog.md"),
    ];
    let of_core = |block: &&str| {
        ["[buckets.", "[federation]", "[artifacts]", "[mirrors."]
            .iter()
            .any(|s| block.contains(s))
    };
    let blocks = docs
        .iter()
        .flat_map(|doc| doc.split("```toml\n").skip(1))
        .filter_map(|block| block.split("```").next())
        .filter(of_core);
    let example = include_str!("../../../../deploy/gitquarry.minio-test.toml.example");
    let mut seen = String::new();
    for block in blocks.chain([example]) {
        let mut toml = uncommented(block).replace("<name>", "myrepo");
        if !toml.contains("[buckets.") {
            toml = format!("{toml}\n{ONE_BUCKET}");
        }
        toml.parse::<toml::Table>().unwrap_or_else(|e| panic!("{e}\n{toml}"));
        assert_eq!(unknown_keys(&toml), [""; 0], "{toml}");
        seen.push_str(&toml);
    }
    for key in [
        "[api]",
        "[hooks]",
        "[webhooks]",
        "[mirrors]",
        "local_dir",
        "internal_token_previous",
        "artifacts_url",
    ] {
        assert!(seen.contains(key), "no block with {key} was checked");
    }
}

/// Written for 0.7, whose names s3db refuses by now.
#[test]
fn a_renamed_resilience_key_still_works_and_its_new_name_is_logged() {
    let toml = r#"
        [buckets.main]
        driver = "local"
        engine = "redb"
        bucket = "/tmp/gq"
        passphrase = "hunter2"
        [buckets.main.resilience]
        base_backoff = 7
        circuit_breaker = { open_duration = 8 }
        cache = { ttl = 9 }
    "#;
    let config = load(toml).unwrap();
    let resilience = &config.bucket("main").unwrap().resilience;
    assert_eq!(resilience.base_backoff, Duration::from_millis(7));
    assert_eq!(resilience.circuit_breaker.open_duration, Duration::from_millis(8));
    assert_eq!(resilience.cache.ttl, Duration::from_millis(9));
    assert_eq!(unknown_keys(toml), [""; 0]);

    let logs = warnings(|| drop(load(toml)));
    for key in ["base_backoff_ms", "circuit_breaker.open_duration_ms", "cache.ttl_ms"] {
        assert!(logs.contains(&format!("buckets.main.resilience.{key}")), "{logs}");
    }
}

#[test]
fn a_resilience_key_under_both_names_stops_the_load() {
    let error = load(
        r#"
        [buckets.main]
        driver = "local"
        engine = "redb"
        bucket = "/tmp/gq"
        passphrase = "hunter2"
        [buckets.main.resilience.cache]
        ttl = 1
        ttl_ms = 2
    "#,
    )
    .unwrap_err();
    let error = format!("{error:#}");
    assert!(error.contains("buckets.main.resilience.cache.ttl_ms"), "{error}");
}

/// MinIO and R2 needed it before v0.8.0, and s3db now refuses it as it does any key it
/// doesn't know.
#[test]
fn a_leftover_allow_unconditional_delete_warns_and_the_config_loads() {
    let toml = "[buckets.main]\ndriver = \"s3\"\nbucket = \"b\"\naccess_key_id = \"id\"\n\
         secret_access_key = \"secret\"\npassphrase = \"hunter2\"\nallow_unconditional_delete = true\n";

    let logs = warnings(|| drop(load(toml).unwrap()));

    assert!(logs.contains("buckets.main.allow_unconditional_delete"), "{logs}");
    assert!(logs.contains("config key without effect"), "{logs}");
    assert_eq!(unknown_keys(toml), [""; 0]);
}

/// The keys the examples leave out.
#[test]
fn a_key_that_is_only_read_in_some_setups_is_known() {
    let toml = r#"
        default_bucket = "main"
        trust_forwarded_for = true
        shutdown_grace_secs = 5
        shutdown_unready_secs = 0
        [buckets.main]
        driver = "local"
        engine = "redb"
        bucket = "/tmp/gq"
        passphrase = "hunter2"
        [buckets.main.resilience]
        local_dir = "spool"
        max_concurrent_get = 1
        max_concurrent_put = 1
        max_concurrent_list = 1
        max_retries = 1
        base_backoff_ms = 5
        circuit_breaker = { failure_threshold = 1, open_duration_ms = 5 }
        cache = { max_entries = 1, max_bytes = 1, ttl_ms = 5, backing = { kind = "redb", dir = "c" } }
        [buckets.replica]
        driver = "r2"
        bucket = "b"
        account_id = "a"
        access_key_id = "AKIA"
        secret_access_key = "secret"
        passphrase = "hunter2"
        [buckets.other]
        driver = "s3"
        bucket = "b"
        access_key_id = "AKIA"
        secret_access_key = "secret"
        allow_insecure_http = true
        passphrase = "hunter2"
        [tracker]
        internal_bind = "127.0.0.1:3"
        allow_non_loopback = false
        internal_token = "t"
        internal_token_previous = "u"
        tracker_url = "http://127.0.0.1:4"
    "#;
    load(toml).unwrap();
    assert_eq!(unknown_keys(toml), [""; 0]);
}

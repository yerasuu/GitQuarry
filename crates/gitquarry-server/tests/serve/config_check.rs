//! `gitquarry config check` run as the real binary against local buckets.

use gitquarry_test_support::private_file::write_private;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PASSPHRASE: &str = "passphrase-marker-5b1e9c";
const WRONG_PASSPHRASE: &str = "wrong-marker-77c2d4";
const TOKEN: &str = "token-marker-a90f31";
const MODULE_TOKEN: &str = "module-token-marker-3e6b08";
/// What the config of `gitquarry-tracker` and `gitquarry-artifacts` needs
/// besides its two secrets.
const MODULE_BASE: &str = "driver = \"local\"\nbucket = \"/nonexistent\"\nlisten = \"127.0.0.1:2\"\n\
                           core_internal_url = \"http://127.0.0.1:1/_internal\"\n";
const TOKEN_VAR: &str = "GQ_CONFIG_CHECK_TEST_TOKEN";

/// A temp dir holding an empty `files` bucket (the engine whose layout shows
/// whether `.conf/encryption.json` exists) and nothing else.
struct Setup {
    dir: tempfile::TempDir,
}

impl Setup {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("bucket")).unwrap();
        Setup { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Writes `gitquarry.toml` with `passphrase` as written (a literal or a
    /// source) and `extra` appended.
    fn config(&self, passphrase: &str, extra: &str) -> PathBuf {
        let path = self.path("gitquarry.toml");
        let text = format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"files\"\nbucket = {:?}\npassphrase = {passphrase:?}\n{extra}",
            self.path("bucket").to_string_lossy()
        );
        write_private(&path, text).unwrap();
        path
    }

    fn command(&self, subcommand: &str) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_gitquarry"));
        cmd.arg(subcommand)
            .current_dir(self.dir.path())
            .env_remove("GITQUARRY_CONFIG")
            .env_remove("GITQUARRY_FEDERATION_CONFIG")
            .env_remove("GITQUARRY_TRACKER_CONFIG")
            .env_remove("GITQUARRY_ARTIFACTS_CONFIG")
            .env("XDG_CONFIG_HOME", self.path("xdg-config"))
            .env("XDG_DATA_HOME", self.path("xdg-data"))
            .env("XDG_CACHE_HOME", self.path("xdg-cache"))
            .env("NO_COLOR", "1");
        cmd
    }

    /// Bootstraps the bucket the way a server's first start does.
    fn initialise(&self) {
        let backend = gitquarry_test_support::files_backend(&self.path("bucket"));
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(gitquarry_core::crypto::bootstrap::get_or_create_cipher(
                backend.as_ref(),
                PASSPHRASE,
            ))
            .unwrap();
    }

    fn check(&self, config: &Path, configure: impl FnOnce(&mut Command)) -> Output {
        let mut cmd = self.command("config");
        cmd.arg("check").arg("--config").arg(config);
        configure(&mut cmd);
        cmd.output().unwrap()
    }

    fn encryption_meta(&self) -> PathBuf {
        self.path("bucket/.conf/encryption.json")
    }
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn stdout_lines(out: &Output) -> Vec<String> {
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Every output line is a check line, and no secret value appears anywhere.
fn assert_clean(out: &Output) {
    let all = text(out);
    for marker in [PASSPHRASE, WRONG_PASSPHRASE, TOKEN, MODULE_TOKEN] {
        assert!(!all.contains(marker), "{marker} leaked:\n{all}");
    }
    assert!(!all.contains('\u{1b}'), "ANSI escape in:\n{all}");
    for line in stdout_lines(out) {
        assert!(
            ["ok ", "warn ", "fail "].iter().any(|p| line.starts_with(p)),
            "not a check line: {line:?}"
        );
    }
}

fn assert_has(out: &Output, line: &str) {
    assert!(
        stdout_lines(out).iter().any(|l| l == line),
        "missing {line:?} in:\n{}",
        text(out)
    );
}

fn fail_lines(out: &Output) -> Vec<String> {
    stdout_lines(out)
        .into_iter()
        .filter(|l| l.starts_with("fail "))
        .collect()
}

#[test]
fn a_good_config_reports_every_check_ok() {
    let s = Setup::new();
    s.initialise();
    let secret = s.path("passphrase");
    write_private(&secret, format!("{PASSPHRASE}\n")).unwrap();
    let tracker = format!(
        "\n[tracker]\ninternal_bind = \"127.0.0.1:1\"\ninternal_token = \"env:{TOKEN_VAR}\"\ntracker_url = \"http://127.0.0.1:2\"\n"
    );
    let config = s.config(&format!("file:{}", secret.display()), &tracker);
    let module = s.path("gitquarry-tracker.toml");
    write_private(
        &module,
        format!("{MODULE_BASE}passphrase = {PASSPHRASE:?}\ninternal_token = {MODULE_TOKEN:?}\n"),
    )
    .unwrap();

    let out = s.check(&config, |cmd| {
        cmd.env(TOKEN_VAR, TOKEN);
    });

    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_clean(&out);
    assert_has(&out, &format!("ok config: {}", config.display()));
    assert_has(
        &out,
        &format!("ok secret buckets.main.passphrase: file:{}", secret.display()),
    );
    assert_has(&out, &format!("ok secret tracker.internal_token: env:{TOKEN_VAR}"));
    assert_has(&out, "ok bucket main: the passphrase opens the bucket");
    assert_has(&out, "ok tracker: [tracker] valid");
    assert_has(&out, "ok federation: [federation] absent");
    assert_has(
        &out,
        "ok webhooks: [webhooks] absent: https only; allow_hosts: none; allow_cidrs: none",
    );
    assert_has(
        &out,
        "ok mirrors: [mirrors] absent: asset_trusted_cidrs: none; pack_max_memory_mib: none",
    );
    // The module's own file is found in the cwd and only informs.
    assert_has(
        &out,
        &format!(
            "warn tracker-config: {}: internal_token differs from [tracker].internal_token in gitquarry.toml",
            module.display()
        ),
    );
    assert!(fail_lines(&out).is_empty(), "{}", text(&out));
}

#[test]
fn a_previous_token_is_reported_and_one_equal_to_the_current_warns() {
    let s = Setup::new();
    s.initialise();
    let previous = s.path("previous-token");
    write_private(&previous, format!("{TOKEN}\n")).unwrap();
    let tracker = format!(
        "\n[tracker]\ninternal_bind = \"127.0.0.1:1\"\ninternal_token = {TOKEN:?}\n\
         internal_token_previous = \"file:{}\"\ntracker_url = \"http://127.0.0.1:2\"\n",
        previous.display()
    );
    let config = s.config(PASSPHRASE, &tracker);
    let module = s.path("gitquarry-tracker.toml");
    write_private(
        &module,
        format!(
            "{MODULE_BASE}passphrase = {PASSPHRASE:?}\ninternal_token = {TOKEN:?}\n\
             internal_token_previous = {TOKEN:?}\n"
        ),
    )
    .unwrap();

    let out = s.check(&config, |_| {});

    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_clean(&out);
    assert_has(
        &out,
        &format!("ok secret tracker.internal_token_previous: file:{}", previous.display()),
    );
    assert_has(
        &out,
        "warn tracker: [tracker]: internal_token_previous equals internal_token, so the token was not rotated",
    );
    assert_has(
        &out,
        &format!(
            "warn tracker-config: {}: internal_token_previous equals internal_token, so the token was not rotated",
            module.display()
        ),
    );
    assert_has(
        &out,
        &format!(
            "ok tracker-config: {}: internal_token matches [tracker]",
            module.display()
        ),
    );
}

#[test]
fn a_wrong_passphrase_fails_once_without_naming_either() {
    let s = Setup::new();
    s.initialise();
    let config = s.config(WRONG_PASSPHRASE, "");

    let out = s.check(&config, |_| {});

    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_clean(&out);
    assert_has(&out, "ok secret buckets.main.passphrase: literal");
    let fails = fail_lines(&out);
    assert_eq!(fails.len(), 1, "{}", text(&out));
    assert!(fails[0].starts_with("fail bucket main: "), "{}", fails[0]);
    assert!(fails[0].contains("doesn't match the passphrase"), "{}", fails[0]);
}

#[test]
fn a_missing_secret_file_fails() {
    let s = Setup::new();
    let missing = s.path("no-such-secret");
    let config = s.config(&format!("file:{}", missing.display()), "");

    let out = s.check(&config, |_| {});

    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_clean(&out);
    let fails = fail_lines(&out);
    assert_eq!(fails.len(), 1, "{}", text(&out));
    assert!(fails[0].starts_with("fail load: "), "{}", fails[0]);
    assert!(
        fails[0].contains(&format!("file:{}", missing.display())),
        "{}",
        fails[0]
    );
    assert!(
        !text(&out).contains("bucket main"),
        "went on to the bucket:\n{}",
        text(&out)
    );
}

#[test]
fn a_group_writable_secret_file_fails() {
    let s = Setup::new();
    let secret = s.path("passphrase");
    write_private(&secret, PASSPHRASE).unwrap();
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o620)).unwrap();
    let config = s.config(&format!("file:{}", secret.display()), "");

    let out = s.check(&config, |_| {});

    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_clean(&out);
    let fails = fail_lines(&out);
    assert_eq!(fails.len(), 1, "{}", text(&out));
    assert!(fails[0].contains("lets group or others write it"), "{}", fails[0]);
}

#[test]
fn an_uninitialised_bucket_is_reported_and_left_alone() {
    let s = Setup::new();
    let config = s.config(PASSPHRASE, "");

    for _ in 0..2 {
        let out = s.check(&config, |_| {});
        assert_eq!(out.status.code(), Some(0), "{}", text(&out));
        assert_clean(&out);
        assert_has(
            &out,
            "ok bucket main: not initialised (no .conf/encryption.json; the server creates it on its first start)",
        );
        assert!(!s.encryption_meta().exists(), "the check initialised the bucket");
    }
}

/// The binaries before v0.8.0 needed it on MinIO and R2, so a deploy may still have it.
#[test]
fn a_leftover_allow_unconditional_delete_only_warns() {
    let s = Setup::new();
    let path = s.path("gitquarry.toml");
    let bucket = format!(
        "driver = \"s3\"\nbucket = \"b\"\nregion = \"us-east-1\"\nendpoint_url = \"http://127.0.0.1:9\"\n\
         allow_insecure_http = true\naccess_key_id = \"id\"\nsecret_access_key = {TOKEN:?}\n\
         passphrase = {PASSPHRASE:?}\n"
    );
    let module = bucket.clone()
        + &format!(
            "listen = \"127.0.0.1:2\"\ncore_internal_url = \"http://127.0.0.1:1/_internal\"\n\
             internal_token = {MODULE_TOKEN:?}\n"
        );
    let fast = "[buckets.main.resilience]\nmax_retries = 0\n";
    let key = "allow_unconditional_delete = true\n";
    write_private(&path, format!("[buckets.main]\n{bucket}{key}{fast}")).unwrap();
    write_private(s.path("gitquarry-artifacts.toml"), format!("{module}{key}")).unwrap();

    let out = s.check(&path, |_| {});

    assert_clean(&out);
    let warned: Vec<_> = stdout_lines(&out)
        .into_iter()
        .filter(|line| line.contains("config key without effect"))
        .collect();
    assert!(warned.iter().all(|line| line.starts_with("warn ")), "{}", text(&out));
    assert!(
        warned
            .iter()
            .any(|line| line.contains("buckets.main.allow_unconditional_delete")),
        "{}",
        text(&out)
    );
    let module = s.path("gitquarry-artifacts.toml");
    assert_has(&out, &format!("ok artifacts-config: {}: loads", module.display()));
}

/// The TOML parser quotes the line it stops at; that line may be a literal
/// secret, so only its number is reported.
#[test]
fn a_toml_error_does_not_echo_the_line() {
    let s = Setup::new();
    let config = s.path("gitquarry.toml");
    write_private(&config, format!("[buckets.main]\npassphrase = \"{PASSPHRASE}\n")).unwrap();

    let out = s.check(&config, |_| {});

    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_clean(&out);
    let fails = fail_lines(&out);
    assert_eq!(fails.len(), 1, "{}", text(&out));
    assert!(fails[0].contains("is not valid TOML at line 2"), "{}", fails[0]);
}

#[test]
fn bad_arguments_exit_two() {
    let s = Setup::new();
    for args in [&[][..], &["bogus"], &["check", "--config"], &["check", "--nope"]] {
        let out = s.command("config").args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", text(&out));
        assert!(out.stdout.is_empty(), "{args:?}: {}", text(&out));
    }
}

#[test]
fn the_webhooks_policy_is_reported_and_a_bad_cidr_fails_the_load() {
    let s = Setup::new();
    s.initialise();
    let good = s.config(
        PASSPHRASE,
        "\n[webhooks]\nallow_hosts = [\"ci.internal\"]\nallow_cidrs = [\"10.20.0.0/16\"]\n",
    );

    let out = s.check(&good, |_| {});

    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_clean(&out);
    assert_has(
        &out,
        "ok webhooks: [webhooks] valid: https only; allow_hosts: ci.internal; allow_cidrs: 10.20.0.0/16",
    );

    let bad = s.config(PASSPHRASE, "\n[webhooks]\nallow_cidrs = [\"10.20.0.1/16\"]\n");

    let out = s.check(&bad, |_| {});

    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_clean(&out);
    let fails = fail_lines(&out);
    assert!(
        fails.len() == 1 && fails[0].starts_with("fail load: ") && fails[0].contains("host bits"),
        "{}",
        text(&out)
    );
}

#[test]
fn mirrors_asset_trusted_cidrs_are_reported_and_a_hostname_fails() {
    let s = Setup::new();
    s.initialise();
    let good = s.config(
        PASSPHRASE,
        "\n[mirrors.forges.\"ghes.example.com\"]\nasset_trusted_cidrs = [\"10.0.0.0/8\"]\n",
    );

    let out = s.check(&good, |_| {});

    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_has(
        &out,
        "ok mirrors: [mirrors] valid: asset_trusted_cidrs: ghes.example.com -> 10.0.0.0/8; pack_max_memory_mib: none",
    );

    let bad = s.config(
        PASSPHRASE,
        "\n[mirrors.forges.\"ghes.example.com\"]\nasset_trusted_cidrs = [\"storage.internal\"]\n",
    );

    let out = s.check(&bad, |_| {});

    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let fails = fail_lines(&out);
    assert!(
        fails.len() == 1 && fails[0].starts_with("fail load: ") && fails[0].contains("asset_trusted_cidrs"),
        "{}",
        text(&out)
    );
}

/// The loader is the one the server starts with, so refusing here is
/// refusing to start.
#[test]
fn the_memory_limit_of_mirror_packs_is_reported_from_the_file_and_the_environment() {
    let s = Setup::new();
    s.initialise();
    let config = s.config(PASSPHRASE, "\n[mirrors]\npack_max_memory_mib = 512\n");

    let out = s.check(&config, |_| {});
    assert_has(
        &out,
        "ok mirrors: [mirrors] valid: asset_trusted_cidrs: none; pack_max_memory_mib: 512",
    );

    let out = s.check(&config, |cmd| {
        cmd.env("GITQUARRY__MIRRORS__PACK_MAX_MEMORY_MIB", "1024");
    });
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_has(
        &out,
        "ok mirrors: [mirrors] valid: asset_trusted_cidrs: none; pack_max_memory_mib: 1024",
    );
}

#[test]
fn the_former_global_asset_trusted_cidrs_fails_naming_the_new_shape() {
    let s = Setup::new();
    s.initialise();
    let old = s.config(PASSPHRASE, "\n[mirrors]\nasset_trusted_cidrs = [\"10.0.0.0/8\"]\n");

    let out = s.check(&old, |_| {});

    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let fails = fail_lines(&out);
    assert!(
        fails.len() == 1
            && fails[0].starts_with("fail load: ")
            && fails[0].contains("no longer accepted")
            && fails[0].contains("[mirrors.forges."),
        "{}",
        text(&out)
    );
}

#[test]
fn a_module_url_that_sends_the_internal_secret_in_clear_warns() {
    let s = Setup::new();
    let config = s.config(
        PASSPHRASE,
        &format!(
            "\n[artifacts]\ninternal_bind = \"127.0.0.1:1\"\ninternal_token = {TOKEN:?}\n\
             artifacts_url = \"http://10.0.0.7:9092\"\n"
        ),
    );

    let out = s.check(&config, |_| {});

    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_clean(&out);
    assert!(
        stdout_lines(&out)
            .iter()
            .any(|l| l.starts_with("warn load: [artifacts] artifacts_url is not loopback") && l.contains("10.0.0.7")),
        "{}",
        text(&out)
    );
}

/// What stops `gitquarry-federation` at startup shows here first, with the
/// binary's own wording.
#[test]
fn the_federation_module_config_is_held_to_its_own_startup_rules() {
    let s = Setup::new();
    s.initialise();
    let core = format!(
        "\n[federation]\ninternal_bind = \"127.0.0.1:1\"\ninternal_token = {TOKEN:?}\nfederation_url = \"http://127.0.0.1:2\"\n"
    );
    let config = s.config(PASSPHRASE, &core);
    let module = s.path("gitquarry-federation.toml");
    let good = format!(
        "driver = \"local\"\nbucket = \"/nonexistent\"\npassphrase = {PASSPHRASE:?}\ninstance_name = \"acme\"\n\
         listen = \"127.0.0.1:2\"\ncore_internal_url = \"http://127.0.0.1:1/_internal\"\ninternal_token = {TOKEN:?}\n"
    );
    let check_with = |text: &str, status: i32| {
        write_private(&module, text).unwrap();
        let out = s.check(&config, |_| {});
        assert_eq!(out.status.code(), Some(status), "{}", self::text(&out));
        assert_clean(&out);
        out
    };

    let out = check_with(&good, 0);
    assert_has(
        &out,
        &format!(
            "ok federation-config: {}: internal_token matches [federation]",
            module.display()
        ),
    );

    for (bad, named) in [
        (good.replace("instance_name = \"acme\"\n", ""), "instance_name"),
        (good.replace("/_internal", ""), "core_internal_url"),
        (good.replace("127.0.0.1:2", "0.0.0.0:2"), "listen"),
        (format!("{good}auto_link_min_sources = 0\n"), "auto_link_min_sources"),
        (format!("{good}rate_limit_publik_max = 9\n"), "rate_limit_publik_max"),
        (
            format!("{good}own_web_base_url = \"http://git.example.org\"\n"),
            "own_web_base_url",
        ),
    ] {
        let out = check_with(&bad, 1);
        let fails = fail_lines(&out);
        assert!(
            fails.len() == 1 && fails[0].starts_with("fail federation-config: ") && fails[0].contains(named),
            "{named}: {}",
            self::text(&out)
        );
    }
}

/// Core and the module are deployed together: a module that can't start is a
/// failed deploy even though core would come up.
#[test]
fn an_enabled_tracker_or_artifacts_that_would_not_start_fails() {
    for module in ["tracker", "artifacts"] {
        let s = Setup::new();
        s.initialise();
        let section = format!(
            "\n[{module}]\ninternal_bind = \"127.0.0.1:1\"\ninternal_token = {TOKEN:?}\n\
             {module}_url = \"http://127.0.0.1:2\"\n"
        );
        let config = s.config(PASSPHRASE, &section);
        let file = s.path(&format!("gitquarry-{module}.toml"));
        let good = format!("{MODULE_BASE}passphrase = {PASSPHRASE:?}\ninternal_token = {TOKEN:?}\n");
        for (bad, named) in [
            (
                good.replace(&format!("passphrase = {PASSPHRASE:?}\n"), ""),
                "passphrase",
            ),
            (good.replace(PASSPHRASE, ""), "passphrase"),
            (
                good.replace(&format!("internal_token = {TOKEN:?}\n"), ""),
                "internal_token",
            ),
            (good.replace("bucket = \"/nonexistent\"\n", ""), "bucket"),
            (good.replace("127.0.0.1:2", "0.0.0.0:2"), "listen"),
        ] {
            write_private(&file, &bad).unwrap();
            let out = s.check(&config, |_| {});
            assert_eq!(out.status.code(), Some(1), "{module}, {named}: {}", text(&out));
            assert_clean(&out);
            let fails = fail_lines(&out);
            assert!(
                fails.len() == 1
                    && fails[0].starts_with(&format!("fail {module}-config: "))
                    && fails[0].contains(named),
                "{module}, {named}: {}",
                text(&out)
            );
        }

        write_private(&file, &good).unwrap();
        let out = s.check(&config, |_| {});
        assert_eq!(out.status.code(), Some(0), "{module}: {}", text(&out));

        // Its service unit may be the only place that sets the variable.
        write_private(
            &file,
            good.replace(&format!("{PASSPHRASE:?}"), &format!("\"env:{TOKEN_VAR}\"")),
        )
        .unwrap();
        let out = s.check(&config, |_| {});
        assert_eq!(out.status.code(), Some(0), "{module}: {}", text(&out));
        assert!(
            stdout_lines(&out)
                .iter()
                .any(|l| l.starts_with(&format!("warn {module}-config: ")) && l.contains(TOKEN_VAR)),
            "{module}: {}",
            text(&out)
        );

        // The same file with the module off is no reason to stop a deploy.
        write_private(&file, good.replace(PASSPHRASE, "")).unwrap();
        let out = s.check(&s.config(PASSPHRASE, ""), |_| {});
        assert_eq!(out.status.code(), Some(0), "{module}: {}", text(&out));
        assert!(
            text(&out).contains(&format!("warn {module}-config: ")),
            "{}",
            text(&out)
        );
    }
}

/// Each module's own file goes through the loader its binary starts with, so
/// what isn't echoed here isn't in that binary's log either.
#[test]
fn a_broken_config_never_echoes_its_secrets() {
    const NUMERIC: &str = "8675309";
    let s = Setup::new();
    s.initialise();
    let good = s.config(PASSPHRASE, "");
    for module in ["federation", "tracker", "artifacts"] {
        let file = s.path(&format!("gitquarry-{module}.toml"));
        for bad in [
            format!("internal_token = \"{MODULE_TOKEN}\n"),
            format!("internal_token = {NUMERIC}\n"),
        ] {
            write_private(&file, &bad).unwrap();
            let out = s.check(&good, |_| {});
            assert_clean(&out);
            let all = text(&out);
            assert!(!all.contains(NUMERIC), "{all}");
            assert!(all.contains(&format!("warn {module}-config: ")), "{all}");
        }
        std::fs::remove_file(&file).unwrap();
    }

    let core = s.path("gitquarry.toml");
    for bad in [
        format!("[buckets]\npassphrase = \"{PASSPHRASE}\"\n"),
        format!("[buckets.main]\ndriver = \"local\"\nbucket = \"b\"\npassphrase = {NUMERIC}\n"),
    ] {
        write_private(&core, bad).unwrap();
        let out = s.check(&core, |_| {});
        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
        assert_clean(&out);
        assert!(!text(&out).contains(NUMERIC), "{}", text(&out));
    }
}

fn unknown_key_lines(out: &Output) -> Vec<String> {
    stdout_lines(out)
        .into_iter()
        .filter(|l| l.contains("unknown config key"))
        .collect()
}

/// Wherever the resolution order finds the file, and for an override too.
#[test]
fn an_unknown_key_warns_in_every_place_the_config_is_looked_for() {
    let s = Setup::new();
    s.initialise();
    let written = s.config(PASSPHRASE, "\n[hooks]\nlog_max_mb = 1\n");
    let repo = s.path("repo");
    std::fs::create_dir_all(repo.join("sub")).unwrap();
    std::fs::create_dir_all(s.path("xdg-config/gitquarry")).unwrap();
    let init = Command::new("git").arg("init").arg("-q").arg(&repo).status().unwrap();
    assert!(init.success());

    for (place, cwd, by_variable) in [
        ("elsewhere.toml", s.path("bucket"), true),
        ("repo/sub/gitquarry.toml", repo.join("sub"), false),
        ("repo/gitquarry.toml", repo.join("sub"), false),
        ("xdg-config/gitquarry/config.toml", repo.join("sub"), false),
    ] {
        let path = s.path(place);
        std::fs::copy(&written, &path).unwrap();
        let mut cmd = s.command("config");
        cmd.arg("check").current_dir(cwd);
        if by_variable {
            cmd.env("GITQUARRY_CONFIG", &path);
        }
        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{}", text(&out));
        assert_clean(&out);
        assert_has(&out, &format!("ok config: {}", path.display()));
        let warned = unknown_key_lines(&out);
        assert!(
            warned.len() == 1 && warned[0].starts_with("warn load: ") && warned[0].contains("hooks.log_max_mb"),
            "{place}: {}",
            text(&out)
        );
        std::fs::remove_file(path).unwrap();
    }

    let config = s.config(PASSPHRASE, "");
    let out = s.check(&config, |cmd| {
        cmd.args(["--set", "push_create_visiblity=public"])
            .env("GITQUARRY__HOOKS__LOG_MAX_MB", "1");
    });
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let warned = unknown_key_lines(&out).join("\n");
    assert!(
        warned.contains("push_create_visiblity") && warned.contains("hooks.log_max_mb"),
        "{}",
        text(&out)
    );
}

/// Their keys belong to other binaries, whose files this command also reads.
#[test]
fn the_example_configs_of_the_modules_hold_no_unknown_key() {
    let s = Setup::new();
    s.initialise();
    let config = s.config(PASSPHRASE, "");
    for (name, example) in [
        (
            "gitquarry-federation.toml",
            include_str!("../../../../deploy/gitquarry-federation.minio-test.toml.example"),
        ),
        (
            "gitquarry-tracker.toml",
            include_str!("../../../../gitquarry-tracker.toml.example"),
        ),
        (
            "gitquarry-artifacts.toml",
            include_str!("../../../../gitquarry-artifacts.toml.example"),
        ),
    ] {
        write_private(s.path(name), example).unwrap();
    }

    let out = s.check(&config, |_| {});

    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    for module in ["federation", "tracker", "artifacts"] {
        let file = s.path(&format!("gitquarry-{module}.toml"));
        assert_has(&out, &format!("ok {module}-config: {}: loads", file.display()));
    }
    assert!(!text(&out).contains("unknown"), "{}", text(&out));
}

#[test]
fn it_knows_the_maximum_lifetimes_of_tokens_that_administer_something() {
    let setup = Setup::new();
    setup.initialise();
    let keys = "[api]\nmax_sensitive_token_lifetime_days = 14\nmax_admin_token_lifetime_days";
    let out = setup.check(&setup.config(PASSPHRASE, &format!("{keys} = 7\n")), |_| {});
    assert!(out.status.success(), "{}", text(&out));

    let out = setup.check(&setup.config(PASSPHRASE, &format!("{keys} = 15\n")), |_| {});
    assert!(!out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains("max_admin_token_lifetime_days = 15") && text(&out).contains("use 1 to 14"),
        "{}",
        text(&out)
    );
}

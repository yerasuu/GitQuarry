use gitquarry_config::{Secret, literal_source, load_toml};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Deserialize)]
struct App {
    token: Secret,
    #[serde(default)]
    other: Option<Secret>,
}

#[derive(Debug, Deserialize)]
struct Backend {
    access_key_id: String,
    secret_access_key: String,
}

#[derive(Debug, Deserialize)]
struct WithBuckets {
    buckets: std::collections::BTreeMap<String, Backend>,
}

struct Dir {
    dir: tempfile::TempDir,
}

impl Dir {
    fn new() -> Self {
        Dir {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn file(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.dir.path().join(name);
        std::fs::write(&path, contents).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        path
    }

    fn config(&self, toml: &str) -> PathBuf {
        self.file("app.toml", toml)
    }
}

fn load<T: serde::de::DeserializeOwned>(path: &Path) -> anyhow::Result<T> {
    load_toml(path, "unused")
}

#[test]
fn a_literal_is_taken_as_written() {
    let dir = Dir::new();
    let app: App = load(&dir.config("token = \"plain value\"")).unwrap();
    assert_eq!(app.token.expose(), "plain value");
}

#[test]
fn a_file_source_reads_the_file_without_one_trailing_newline() {
    let dir = Dir::new();
    let lf = dir.file("lf", "from-file\n");
    let crlf = dir.file("crlf", "from-crlf\r\n");
    let two = dir.file("two", "kept\n\n");
    let config = dir.config(&format!(
        "token = \"file:{}\"\nother = \"file:{}\"",
        lf.display(),
        crlf.display()
    ));
    let app: App = load(&config).unwrap();
    assert_eq!(app.token.expose(), "from-file");
    assert_eq!(app.other.unwrap().expose(), "from-crlf");

    let app: App = load(&dir.config(&format!("token = \"file:{}\"", two.display()))).unwrap();
    assert_eq!(app.token.expose(), "kept\n");
}

#[test]
fn the_literal_prefix_is_stripped_once() {
    let dir = Dir::new();
    let app: App = load(&dir.config("token = \"literal:env:NOT_A_VAR\"\nother = \"literal:literal:x\"")).unwrap();
    assert_eq!(app.token.expose(), "env:NOT_A_VAR");
    assert_eq!(app.other.unwrap().expose(), "literal:x");
}

#[test]
fn literal_source_reads_back_as_the_same_literal() {
    let dir = Dir::new();
    for value in ["plain", "env:HOME", "file:/etc/hostname", "literal:x"] {
        let config = dir.config(&format!("token = {:?}", literal_source(value)));
        let app: App = load(&config).unwrap();
        assert_eq!(app.token.expose(), value);
    }
    assert_eq!(literal_source("plain"), "plain");
}

fn load_err(dir: &Dir, toml: &str) -> String {
    let err = load::<App>(&dir.config(toml)).unwrap_err();
    format!("{err:#}")
}

#[test]
fn a_missing_file_is_an_error_naming_the_key_and_the_source() {
    let dir = Dir::new();
    let missing = dir.dir.path().join("absent");
    let err = load_err(
        &dir,
        &format!("other = \"lit-value\"\ntoken = \"file:{}\"", missing.display()),
    );
    assert!(err.contains(&format!("`file:{}`", missing.display())), "{err}");
    assert!(err.contains("`token`"), "{err}");
    assert!(!err.contains("lit-value"), "{err}");
}

#[test]
fn an_empty_file_is_an_error() {
    let dir = Dir::new();
    for contents in ["", "\n"] {
        let empty = dir.file("empty", contents);
        let err = load_err(&dir, &format!("token = \"file:{}\"", empty.display()));
        assert!(err.contains("is empty"), "{err}");
        assert!(err.contains("`token`"), "{err}");
    }
}

#[test]
fn a_relative_file_path_is_an_error() {
    let dir = Dir::new();
    let err = load_err(&dir, "token = \"file:secrets/token\"");
    assert!(err.contains("`file:secrets/token`"), "{err}");
    assert!(err.contains("absolute"), "{err}");
}

#[test]
fn debug_never_shows_the_value() {
    let dir = Dir::new();
    let file = dir.file("token", "from-file\n");
    let config = dir.config(&format!(
        "token = \"literal-value\"\nother = \"file:{}\"",
        file.display()
    ));
    let app: App = load(&config).unwrap();
    let debug = format!("{app:?}");
    assert!(debug.contains("Secret(***)"), "{debug}");
    assert!(!debug.contains("literal-value"), "{debug}");
    assert!(!debug.contains("from-file"), "{debug}");
}

#[test]
fn backend_credentials_accept_sources_only_in_a_driver_table() {
    let dir = Dir::new();
    let id = dir.file("id", "AKID\n");
    let key = dir.file("key", "SECRET\n");
    let config = dir.config(&format!(
        "[buckets.main]\ndriver = \"s3\"\naccess_key_id = \"file:{}\"\nsecret_access_key = \"file:{}\"\n\
         [buckets.raw]\ndriver = \"s3\"\naccess_key_id = \"literal:file:x\"\nsecret_access_key = \"plain\"\n",
        id.display(),
        key.display()
    ));
    let cfg: WithBuckets = load(&config).unwrap();
    assert_eq!(cfg.buckets["main"].access_key_id, "AKID");
    assert_eq!(cfg.buckets["main"].secret_access_key, "SECRET");
    assert_eq!(cfg.buckets["raw"].access_key_id, "file:x");
    assert_eq!(cfg.buckets["raw"].secret_access_key, "plain");

    #[derive(Deserialize)]
    struct NoDriver {
        access_key_id: String,
    }
    let plain: NoDriver = load(&dir.config("access_key_id = \"file:/not/read\"")).unwrap();
    assert_eq!(plain.access_key_id, "file:/not/read");
}

#[test]
fn a_backend_credential_error_names_its_key() {
    let dir = Dir::new();
    let config = dir.config(
        "[buckets.main]\ndriver = \"s3\"\naccess_key_id = \"lit-id\"\nsecret_access_key = \"file:/gq/absent\"\n",
    );
    let err = format!("{:#}", load::<WithBuckets>(&config).unwrap_err());
    assert!(err.contains("`file:/gq/absent`"), "{err}");
    assert!(err.contains("`buckets.main.secret_access_key`"), "{err}");
    assert!(!err.contains("lit-id"), "{err}");
}

/// Set only in the re-executed child: the config it loads, and the file it
/// writes `ok:<value>` or `err:<error>` to.
const CONFIG_ENV: &str = "GQ_SECRET_TEST_CONFIG";
const OUT_ENV: &str = "GQ_SECRET_TEST_OUT";
const VALUE_ENV: &str = "GQ_SECRET_TEST_VALUE";

/// `env:` reads the process environment, which tests in one binary share
/// and which can't be set without `unsafe`, so each case re-runs this test
/// alone in a child with its own. Outside a child it does nothing.
#[test]
fn load_in_child() {
    let (Some(config), Some(out)) = (std::env::var_os(CONFIG_ENV), std::env::var_os(OUT_ENV)) else {
        return;
    };
    let result = match load::<App>(Path::new(&config)) {
        Ok(app) => format!("ok:{}", app.token.expose()),
        Err(e) => format!("err:{e:#}"),
    };
    std::fs::write(out, result).unwrap();
}

fn load_with_env(dir: &Dir, toml: &str, value: Option<&str>) -> String {
    let config = dir.config(toml);
    let out = dir.dir.path().join("out");
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "secret::load_in_child", "--test-threads=1"])
        .stdout(Stdio::null())
        .env(CONFIG_ENV, &config)
        .env(OUT_ENV, &out);
    match value {
        Some(value) => cmd.env(VALUE_ENV, value),
        None => cmd.env_remove(VALUE_ENV),
    };
    assert!(cmd.status().unwrap().success());
    std::fs::read_to_string(out).unwrap()
}

#[test]
fn an_env_source_reads_the_variable() {
    let dir = Dir::new();
    let toml = format!("token = \"env:{VALUE_ENV}\"");
    assert_eq!(load_with_env(&dir, &toml, Some("from env\n")), "ok:from env\n");
}

#[test]
fn a_missing_or_empty_env_var_is_an_error() {
    let dir = Dir::new();
    let toml = format!("other = \"lit-value\"\ntoken = \"env:{VALUE_ENV}\"");

    let missing = load_with_env(&dir, &toml, None);
    assert!(missing.starts_with("err:"), "{missing}");
    assert!(missing.contains(&format!("`env:{VALUE_ENV}`")), "{missing}");
    assert!(missing.contains("not set"), "{missing}");
    assert!(missing.contains("`token`"), "{missing}");
    assert!(!missing.contains("lit-value"), "{missing}");

    let empty = load_with_env(&dir, &toml, Some(""));
    assert!(empty.starts_with("err:"), "{empty}");
    assert!(empty.contains("is empty"), "{empty}");
}

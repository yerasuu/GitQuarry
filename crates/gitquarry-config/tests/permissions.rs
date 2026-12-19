#![cfg(unix)]

use gitquarry_config::{Secret, load_toml, load_toml_quiet};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const CONTENTS: &str = "s3cr3t-contents";

#[derive(Debug, Deserialize)]
struct App {
    token: Secret,
    #[serde(default)]
    other: Option<Secret>,
}

#[derive(Debug, Deserialize)]
struct Backend {
    #[serde(rename = "secret_access_key")]
    _secret_access_key: String,
}

/// Either kind of secret: a [`Secret`] field or an `s3db` backend credential.
#[derive(Debug, Deserialize)]
struct Mixed {
    #[serde(default, rename = "token")]
    _token: Option<Secret>,
    #[serde(default, rename = "buckets")]
    _buckets: BTreeMap<String, Backend>,
}

#[derive(Debug, Deserialize)]
struct NoSecrets {
    #[serde(rename = "name")]
    _name: String,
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

    fn file(&self, name: &str, contents: &str, mode: u32) -> PathBuf {
        let path = self.dir.path().join(name);
        std::fs::write(&path, contents).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    fn secret(&self, mode: u32) -> PathBuf {
        self.file(&format!("secret-{mode:o}"), &format!("{CONTENTS}\n"), mode)
    }

    fn config(&self, toml: &str, mode: u32) -> PathBuf {
        self.file("app.toml", toml, mode)
    }
}

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl io::Write for Logs {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Loads `path` under a subscriber of its own and returns what it logged.
fn load<T: serde::de::DeserializeOwned>(path: &Path) -> (anyhow::Result<T>, String) {
    logged(|| load_toml(path, "unused"))
}

fn load_quiet<T: serde::de::DeserializeOwned>(path: &Path) -> (anyhow::Result<T>, String) {
    logged(|| load_toml_quiet(path, "unused"))
}

fn logged<T>(f: impl FnOnce() -> T) -> (T, String) {
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt().with_writer(move || writer.clone()).finish();
    let result = tracing::subscriber::with_default(subscriber, f);
    let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    (result, text)
}

fn warnings(logs: &str) -> usize {
    logs.lines().filter(|line| line.contains("WARN")).count()
}

#[test]
fn a_private_secret_file_loads_silently() {
    let dir = Dir::new();
    for mode in [0o600, 0o400] {
        let secret = dir.secret(mode);
        let config = dir.config(&format!("token = \"file:{}\"", secret.display()), 0o600);
        let (app, logs) = load::<App>(&config);
        assert_eq!(app.unwrap().token.expose(), CONTENTS);
        assert_eq!(logs, "", "mode {mode:o}");
    }
}

#[test]
fn a_secret_file_readable_by_others_loads_and_warns_once_per_load() {
    let dir = Dir::new();
    for mode in [0o644, 0o444, 0o640] {
        let secret = dir.secret(mode);
        let config = dir.config(
            &format!("token = \"file:{0}\"\nother = \"file:{0}\"", secret.display()),
            0o600,
        );
        let (app, logs) = load::<App>(&config);
        assert_eq!(app.unwrap().other.unwrap().expose(), CONTENTS);
        assert_eq!(warnings(&logs), 1, "{logs}");
        assert!(logs.contains(&secret.display().to_string()), "{logs}");
        assert!(logs.contains(&format!("{mode:04o}")), "{logs}");
        assert!(!logs.contains(CONTENTS), "{logs}");

        let (_, again) = load::<App>(&config);
        assert_eq!(warnings(&again), 1, "{again}");
    }
}

#[test]
fn a_secret_file_writable_by_others_is_refused_without_its_contents() {
    let dir = Dir::new();
    for mode in [0o660, 0o666, 0o620] {
        let secret = dir.secret(mode);
        let config = dir.config(&format!("token = \"file:{}\"", secret.display()), 0o600);
        let (app, logs) = load::<App>(&config);
        let err = format!("{:#}", app.unwrap_err());
        assert!(err.contains(&format!("`file:{}`", secret.display())), "{err}");
        assert!(err.contains(&format!("{mode:04o}")), "{err}");
        assert!(err.contains("`token`"), "{err}");
        assert!(!err.contains(CONTENTS), "{err}");
        assert!(!logs.contains(CONTENTS), "{logs}");
    }
}

#[test]
fn a_symlinked_secret_is_judged_by_its_target() {
    let dir = Dir::new();
    for (mode, ok) in [(0o600, true), (0o666, false)] {
        let target = dir.secret(mode);
        let link = dir.dir.path().join(format!("link-{mode:o}"));
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let config = dir.config(&format!("token = \"file:{}\"", link.display()), 0o600);
        let (app, _) = load::<App>(&config);
        assert_eq!(app.is_ok(), ok, "target mode {mode:o}");
    }
}

#[test]
fn a_config_with_a_literal_secret_writable_by_others_is_refused() {
    let dir = Dir::new();
    for toml in [
        "token = \"literal-value\"",
        "token = \"literal:env:X\"",
        "[buckets.main]\ndriver = \"s3\"\nsecret_access_key = \"literal-value\"",
    ] {
        let config = dir.config(toml, 0o664);
        let (cfg, _) = load::<Mixed>(&config);
        let err = format!("{:#}", cfg.unwrap_err());
        assert!(err.contains(&config.display().to_string()), "{err}");
        assert!(err.contains("0664"), "{err}");
        assert!(!err.contains("literal-value"), "{err}");
    }
}

#[test]
fn a_config_with_a_literal_secret_readable_by_others_warns() {
    let dir = Dir::new();
    let config = dir.config("token = \"literal-value\"\nother = \"literal-other\"", 0o644);
    let (app, logs) = load::<App>(&config);
    assert_eq!(app.unwrap().token.expose(), "literal-value");
    assert_eq!(warnings(&logs), 1, "{logs}");
    assert!(logs.contains(&config.display().to_string()), "{logs}");
    assert!(logs.contains("0644"), "{logs}");
    assert!(!logs.contains("literal-value"), "{logs}");

    let private = dir.config("token = \"literal-value\"", 0o600);
    let (app, logs) = load::<App>(&private);
    assert!(app.is_ok());
    assert_eq!(logs, "");
}

#[test]
fn a_config_without_literal_secrets_is_not_checked() {
    let dir = Dir::new();
    let secret = dir.secret(0o600);
    for mode in [0o644, 0o664] {
        // `PATH` is set wherever cargo runs tests, and setting a variable of
        // our own would need `unsafe`.
        let config = dir.config(
            &format!("token = \"file:{}\"\nother = \"env:PATH\"", secret.display()),
            mode,
        );
        let (app, logs) = load::<App>(&config);
        assert!(app.is_ok(), "mode {mode:o}");
        assert_eq!(logs, "", "mode {mode:o}");
    }
    let config = dir.config("name = \"no secrets\"", 0o666);
    let (cfg, logs) = load::<NoSecrets>(&config);
    assert!(cfg.is_ok());
    assert_eq!(logs, "");
}

#[test]
fn a_quiet_load_of_a_readable_config_with_a_literal_secret_does_not_warn() {
    let dir = Dir::new();
    let config = dir.config("token = \"literal-value\"", 0o644);
    let (app, logs) = load_quiet::<App>(&config);
    assert_eq!(app.unwrap().token.expose(), "literal-value");
    assert_eq!(logs, "");

    let (app, logs) = load::<App>(&config);
    assert!(app.is_ok());
    assert_eq!(warnings(&logs), 1, "{logs}");
}

#[test]
fn a_quiet_load_still_refuses_a_writable_config_with_a_literal_secret() {
    let dir = Dir::new();
    let config = dir.config("token = \"literal-value\"", 0o664);
    let (app, _) = load_quiet::<App>(&config);
    let err = format!("{:#}", app.unwrap_err());
    assert!(err.contains("0664"), "{err}");
}

#[test]
fn a_quiet_load_of_a_readable_secret_file_does_not_warn_and_refuses_a_writable_one() {
    let dir = Dir::new();
    let readable = dir.secret(0o644);
    let config = dir.config(&format!("token = \"file:{}\"", readable.display()), 0o600);
    let (app, logs) = load_quiet::<App>(&config);
    assert_eq!(app.unwrap().token.expose(), CONTENTS);
    assert_eq!(logs, "");

    let writable = dir.secret(0o666);
    let config = dir.config(&format!("token = \"file:{}\"", writable.display()), 0o600);
    let (app, _) = load_quiet::<App>(&config);
    let err = format!("{:#}", app.unwrap_err());
    assert!(err.contains("0666"), "{err}");
}

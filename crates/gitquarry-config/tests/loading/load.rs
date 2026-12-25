use gitquarry_config::load_toml;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct Sample {
    name: String,
}

#[test]
fn parses_a_valid_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.toml");
    std::fs::write(&path, "name = \"x\"").unwrap();

    let sample: Sample = load_toml(&path, "see app.toml.example").unwrap();
    assert_eq!(sample.name, "x");
}

#[test]
fn a_missing_file_names_the_path_and_the_hint() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.toml");

    let err = load_toml::<Sample>(&path, "see app.toml.example").unwrap_err();
    assert_eq!(
        err.to_string(),
        format!("couldn't read config {} (see app.toml.example)", path.display())
    );
}

#[test]
fn a_schema_mismatch_names_the_path_and_keeps_the_parser_cause() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.toml");
    std::fs::write(&path, "other = 1").unwrap();

    let err = load_toml::<Sample>(&path, "unused").unwrap_err();
    assert_eq!(err.to_string(), format!("invalid config in {}", path.display()));
    assert!(format!("{err:#}").contains("name"), "{err:#}");
}

/// A container process that isn't root opening a host file mode 0600 owned
/// by someone else: the hint to create the file would send the operator the
/// wrong way.
#[test]
fn an_unreadable_file_names_the_permission_fix_instead_of_the_hint() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.toml");
    std::fs::write(&path, "name = \"x\"").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&path).is_ok() {
        // Running as root: permissions don't bind, nothing to show.
        return;
    }

    let err = load_toml::<Sample>(&path, "see app.toml.example").unwrap_err();
    let message = err.to_string();
    assert!(message.contains("no read permission"), "{message}");
    assert!(!message.contains("see app.toml.example"), "{message}");
}

const SECRET: &str = "hunter2-marker";

#[derive(Debug, Deserialize)]
struct WithSecrets {
    #[serde(rename = "passphrase")]
    _passphrase: gitquarry_config::Secret,
    #[serde(default, rename = "buckets")]
    _buckets: std::collections::BTreeMap<String, Sample>,
    #[serde(default, rename = "engine")]
    _engine: Option<Engine>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Engine {
    Files,
    Redb,
}

fn load_error(text: &str) -> String {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.toml");
    std::fs::write(&path, text).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let err = load_toml::<WithSecrets>(&path, "unused").unwrap_err();
    format!("{err:#}\n{err:?}")
}

/// The parser quotes the line it stops at, and these files hold secrets.
#[test]
fn a_syntax_error_names_the_line_without_quoting_it() {
    for (text, line) in [
        (format!("# one\npassphrase = \"{SECRET}\n"), "line 2"),
        (format!("passphrase = {SECRET}\n"), "line 1"),
        (format!("passphrase = \"{SECRET}\" x\n"), "line 1"),
        (
            format!("passphrase = \"{SECRET}\"\n\npassphrase = \"{SECRET}\"\n"),
            "line 3",
        ),
    ] {
        let err = load_error(&text);
        assert!(!err.contains(SECRET), "{err}");
        assert!(err.contains(line), "{line}: {err}");
    }
}

/// serde quotes the value of the wrong type: an unquoted numeric secret, or
/// one written a level above where it belongs.
#[test]
fn a_value_of_the_wrong_type_names_its_key_and_not_the_value() {
    let err = load_error("passphrase = 8675309\n");
    assert!(!err.contains("8675309"), "{err}");
    assert!(err.contains("invalid type: integer, expected a string"), "{err}");
    assert!(err.contains("in `passphrase`"), "{err}");

    let err = load_error(&format!(
        "passphrase = \"x\"\n[buckets]\npassphrase = \"{SECRET}, expected \\\"\"\n"
    ));
    assert!(!err.contains(SECRET), "{err}");
    assert!(err.contains("invalid type: string, expected struct Sample"), "{err}");
    assert!(err.contains("in `buckets.passphrase`"), "{err}");
}

/// A secret pasted into a key that takes one of a few words.
#[test]
fn a_word_the_key_does_not_take_is_not_repeated() {
    let err = load_error(&format!("passphrase = \"x\"\nengine = \"{SECRET}`, expected \\\"\"\n"));
    assert!(!err.contains(SECRET), "{err}");
    assert!(err.contains("unknown variant, expected `files` or `redb`"), "{err}");
    assert!(err.contains("in `engine`"), "{err}");
}

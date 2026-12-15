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

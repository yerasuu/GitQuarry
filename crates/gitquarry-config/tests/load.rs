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

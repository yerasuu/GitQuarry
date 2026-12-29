//! `scripts/release-notes.sh`, the body of a GitHub release.

use std::process::Command;

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/release-notes.sh");
const URL: &str = "https://example.test/blob/v1.0.0/CHANGELOG.md";
/// What GitHub accepts in a release body.
const LIMIT: usize = 125_000;

fn notes(changelog: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("CHANGELOG.md");
    std::fs::write(&path, changelog).unwrap();
    let out = Command::new("bash")
        .arg(SCRIPT)
        .arg("v1.0.0")
        .arg(&path)
        .arg(URL)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn a_section_that_fits_is_the_whole_body() {
    let body = notes(
        "## [1.0.0] — 2026-01-01\n\nRelease notes: [`x`](x.md).\n\nSummary.\n\n### Fixed\n\n- one\n\n## [0.9.0]\n\n- older\n",
    );
    assert!(body.contains("### Fixed\n\n- one\n"), "{body}");
    assert!(body.contains("Summary."), "{body}");
    assert!(!body.contains("](x.md)"), "{body}");
    assert!(body.contains("technical-notes-v1.0.0.md"), "{body}");
    assert!(!body.contains("older") && !body.contains(URL), "{body}");
}

#[test]
fn a_section_too_long_keeps_what_an_operator_needs_and_links_the_rest() {
    let long = "- a fix\n".repeat(20_000);
    let body = notes(&format!(
        "## [1.0.0]\n\n### Breaking\n\n- broke\n\n### Fixed\n\n{long}\n### Security\n\n- hole\n"
    ));
    assert!(body.len() <= LIMIT, "{}", body.len());
    assert!(body.contains("- broke") && body.contains("- hole"));
    assert!(!body.contains("- a fix"));
    assert!(body.contains("Fixed") && body.contains(URL));
}

#[test]
fn a_version_without_a_section_has_no_body() {
    assert_eq!(notes("## [0.9.0]\n\n- older\n"), "");
}

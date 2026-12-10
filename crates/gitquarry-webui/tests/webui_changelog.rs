//! The release notes `/_changelog` compiles in have to be *this* version's.
//!
//! The build already fails if `tag-changelog/v<version>.md` is missing, so
//! what is left to check is the case it can't see: a file present under the
//! right name whose contents were copied from the previous release and
//! never retitled. The page would then confidently describe the wrong one.

/// The heading is the file's own claim about which release it documents;
/// it has to agree with the version the crate was built at.
#[test]
fn the_release_notes_are_titled_with_the_version_they_ship_in() {
    let version = env!("CARGO_PKG_VERSION");
    let notes = std::fs::read_to_string(format!(
        "{}/../../tag-changelog/v{version}.md",
        env!("CARGO_MANIFEST_DIR")
    ))
    .expect("no release notes for this version");

    let heading = notes.lines().next().unwrap_or_default().trim();

    assert_eq!(heading, format!("# v{version}"));
}

/// The first release whose notes carry a `compat:` line; older ones predate
/// the rule and are never rewritten for it.
const FIRST_DECLARED: (u32, u32, u32) = (0, 7, 0);

fn release_of(file_name: &str) -> Option<(u32, u32, u32)> {
    let mut parts = file_name.strip_prefix('v')?.strip_suffix(".md")?.split('.');
    let release = (
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    );
    parts.next().is_none().then_some(release)
}

/// The deploy script decides between a rolling update and a stop from this
/// line (`gitquarry release-compat`), so a release cut without a valid one
/// fails here rather than at deploy time.
#[test]
fn every_release_since_the_rule_declares_its_compat() {
    let dir = format!("{}/../../tag-changelog", env!("CARGO_MANIFEST_DIR"));
    let mut checked = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        let Some(release) = release_of(&name) else { continue };
        if release < FIRST_DECLARED {
            continue;
        }
        let notes = std::fs::read_to_string(format!("{dir}/{name}")).unwrap();
        if let Err(e) = gitquarry_core::migrations::compat::declared(&notes) {
            panic!("tag-changelog/{name}: {e}");
        }
        checked.push(release);
    }
    let version = env!("CARGO_PKG_VERSION");
    let current = release_of(&format!("v{version}.md")).expect("a plain X.Y.Z version");
    assert!(
        checked.contains(&current),
        "this version's notes weren't checked: {checked:?}"
    );
}

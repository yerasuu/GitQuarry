//! The `compat:` line a release's notes declare, as the deploy script reads it.

use gitquarry_core::migrations::compat::{self, Compat, CompatError};

#[test]
fn a_declaration_right_under_the_title_is_read() {
    let notes = "# v1.2.3\n\ncompat: rolling\n\nRange: `v1.2.2..v1.2.3`.\n";
    assert_eq!(compat::declared(notes), Ok(Compat::Rolling));
    let notes = "# v1.2.3\r\n\r\ncompat: stop-the-world  \r\n\r\nWhy.\r\n";
    assert_eq!(compat::declared(notes), Ok(Compat::StopTheWorld));
    assert_eq!(Compat::StopTheWorld.to_string(), "stop-the-world");
}

#[test]
fn notes_without_a_declaration_are_refused() {
    assert_eq!(
        compat::declared("# v1.2.3\n\nRange: `v1.2.2..v1.2.3`.\n"),
        Err(CompatError::Missing)
    );
    // Only a line that starts with it counts: indented or quoted text doesn't.
    assert_eq!(
        compat::declared("# v1.2.3\n\n  compat: rolling\n> compat: rolling\n"),
        Err(CompatError::Missing)
    );
}

/// Even two equal lines: one of them was meant to be edited.
#[test]
fn a_second_declaration_is_refused() {
    let notes = "# v1.2.3\n\ncompat: rolling\n\n## Ops\n\ncompat: rolling\n";
    assert_eq!(
        compat::declared(notes),
        Err(CompatError::Duplicated { lines: vec![3, 7] })
    );
}

#[test]
fn a_declaration_below_other_text_is_refused() {
    let notes = "# v1.2.3\n\nRange: `v1.2.2..v1.2.3`.\n\ncompat: rolling\n";
    assert_eq!(compat::declared(notes), Err(CompatError::Misplaced { line: 5 }));
}

#[test]
fn an_unknown_value_is_refused() {
    for text in [
        "compat: Rolling",
        "compat: rolling, mostly",
        "compat:rolling",
        "compat:",
    ] {
        let notes = format!("# v1.2.3\n\n{text}\n");
        assert_eq!(
            compat::declared(&notes),
            Err(CompatError::UnknownValue {
                line: 3,
                text: text.to_string()
            }),
            "{notes:?}"
        );
    }
}

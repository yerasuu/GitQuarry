//! What a viewer grants once it has crossed the wire: anything left out or
//! made up on the way narrows it, never widens it.

use gitquarry_wire::Uid;
use gitquarry_wire::tracker::Viewer;

fn uid() -> Uid {
    Uid::from("abc123".to_string())
}

fn read(json: &str) -> Viewer {
    serde_json::from_str(json).unwrap()
}

#[test]
fn a_viewer_arrives_as_it_was_sent() {
    for viewer in [
        Viewer::public(),
        Viewer::account(uid(), false),
        Viewer::account(uid(), true),
    ] {
        let json = serde_json::to_string(&viewer).unwrap();
        assert_eq!(read(&json), viewer, "{json}");
    }
    assert!(Viewer::account(uid(), true).sees_confidential());
    assert!(!Viewer::account(uid(), false).sees_confidential());
}

#[test]
fn what_the_sender_leaves_out_grants_nothing() {
    assert_eq!(read("{}"), Viewer::public());
    assert!(!read(r#"{"uid":"abc123"}"#).sees_confidential());
    // A grant of a later release that this one doesn't know.
    assert_eq!(read(r#"{"sees_everything":true}"#), Viewer::public());
}

#[test]
fn a_grant_that_names_no_account_sees_nothing_confidential() {
    assert!(!read(r#"{"sees_confidential":true}"#).sees_confidential());
    assert!(!Viewer::public().sees_confidential());
    assert_eq!(Viewer::account(Uid::from(String::new()), true), Viewer::public());
}

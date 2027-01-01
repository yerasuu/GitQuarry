//! Whether a record signed with a username is of the account that has it now.

use gitquarry_wire::Uid;
use gitquarry_wire::authorship::{Account, Signature, Whose};

const AT: &str = "2026-06-01T12:00:00Z";

fn uid(text: &str) -> Uid {
    Uid::from(text.to_string())
}

#[test]
fn a_recorded_account_is_the_only_thing_that_counts() {
    let (first, second, nobody) = (uid("1"), uid("2"), uid(""));
    for (signed, asks, name, expected) in [
        (&first, &first, "alice", Whose::Theirs),
        (&first, &second, "alice", Whose::Others),
        (&first, &second, "bob", Whose::Others),
        // A damaged record and an account without one don't make a pair.
        (&nobody, &nobody, "alice", Whose::Others),
    ] {
        let signature = Signature {
            username: "alice",
            uid: Some(signed),
            at: AT,
        };
        for created_at in [None, Some("2020-01-01T00:00:00Z"), Some("2999-01-01T00:00:00Z")] {
            let account = Account {
                username: name,
                uid: asks,
                created_at,
            };
            assert_eq!(signature.whose(&account), expected, "{signature:?} {account:?}");
            assert_eq!(signature.is_of(&account), expected == Whose::Theirs);
        }
    }
}

#[test]
fn a_name_alone_is_proven_by_an_account_that_was_there_before() {
    let (known, nobody) = (uid("1"), uid(""));
    for (name, uid, created_at, at, expected) in [
        ("alice", &known, Some("2026-06-01T11:59:59Z"), AT, Whose::Theirs),
        ("alice", &known, Some("2026-06-01T12:00:01Z"), AT, Whose::Others),
        ("alice", &known, Some(AT), AT, Whose::Unproven),
        ("alice", &known, None, AT, Whose::Unproven),
        ("alice", &known, Some("2020-01-01T00:00:00Z"), "", Whose::Unproven),
        ("alice", &nobody, Some("2020-01-01T00:00:00Z"), AT, Whose::Unproven),
        ("bob", &known, Some("2020-01-01T00:00:00Z"), AT, Whose::Others),
    ] {
        let signature = Signature {
            username: "alice",
            uid: None,
            at,
        };
        let account = Account {
            username: name,
            uid,
            created_at,
        };
        assert_eq!(signature.whose(&account), expected, "{account:?} at {at:?}");
    }
}

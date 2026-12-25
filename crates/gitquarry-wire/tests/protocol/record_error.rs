//! What an error that comes from reading a stored record may show.

use anyhow::Context;
use gitquarry_wire::without_contents;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct Account {
    #[expect(dead_code, reason = "only decoded")]
    keys: Vec<String>,
}

fn misplaced_key() -> anyhow::Error {
    let stored = rmp_serde::to_vec_named(&serde_json::json!({ "keys": "a-private-key" })).unwrap();
    rmp_serde::from_slice::<Account>(&stored)
        .context(".conf/users/bob.json is invalid")
        .unwrap_err()
}

#[test]
fn a_record_that_does_not_parse_is_named_but_not_quoted() {
    assert!(format!("{:#}", misplaced_key()).contains("a-private-key"));
    assert_eq!(
        without_contents(&misplaced_key().context("reading user bob")),
        "reading user bob: .conf/users/bob.json is invalid: what it holds isn't a valid record"
    );
}

#[test]
fn any_other_error_keeps_all_its_causes() {
    let error = anyhow::anyhow!("access denied").context("listing").context("no users");
    assert_eq!(without_contents(&error), format!("{error:#}"));
}

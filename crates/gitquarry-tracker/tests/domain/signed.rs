//! Who signs the issues and comments of these tests, and who asks to change them.

use crate::common::FakeCore;
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::issue::{self, NewIssue, Requester};
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::{NamedAccount, Viewer};

/// Has core know an account called `username`, older than any record of the test.
pub fn account(fake: &FakeCore, username: &str) -> Uid {
    let account = NamedAccount {
        uid: uid_of(username),
        created_at: Some("2020-01-01T00:00:00Z".to_string()),
        vouched_since: None,
    };
    fake.accounts.lock().unwrap().insert(username.to_string(), account);
    uid_of(username)
}

pub fn requester<'a>(username: &'a str, uid: &'a Uid) -> Requester<'a> {
    Requester {
        username,
        uid: Some(uid),
        is_moderator: false,
    }
}

pub fn moderator<'a>(username: &'a str, uid: &'a Uid) -> Requester<'a> {
    Requester {
        is_moderator: true,
        ..requester(username, uid)
    }
}

fn uid_of(username: &str) -> Uid {
    let hex: String = username.bytes().map(|b| format!("{b:02x}")).collect();
    Uid::from(format!("{hex:0<32}"))
}

pub fn viewer_of(username: &str) -> Viewer {
    Viewer::account(uid_of(username), false)
}

/// The number of an issue that [`viewer_of`] `author` filed.
pub async fn opened_by(state: &TrackerState, target: &TrackerTarget, author: &str) -> u64 {
    let new = NewIssue {
        title: "title",
        author,
        author_uid: Some(&uid_of(author)),
        ..Default::default()
    };
    let locale = Locale::En;
    issue::create_issue(state, target, &viewer_of(author), new, locale)
        .await
        .unwrap()
        .number
}

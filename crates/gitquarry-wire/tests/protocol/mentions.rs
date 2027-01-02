//! The `#N` / `!N` / `@user` scanner core, the tracker and webui share.

use gitquarry_wire::mentions::{
    MAX_MENTIONS_PER_TEXT, MAX_USER_MENTIONS_PER_TEXT, MentionKind, mentioned_numbers, mentioned_users,
    scan_number_mentions, scan_user_mentions,
};
use std::fmt::Write;

fn issues(text: &str) -> Vec<u64> {
    mentioned_numbers(text, MentionKind::Issue).into_iter().collect()
}

#[test]
fn each_sigil_mentions_its_own_kind() {
    let text = "fixes #12, after !7 and (#3)";
    assert_eq!(issues(text), [3, 12]);
    assert_eq!(
        mentioned_numbers(text, MentionKind::MergeRequest)
            .into_iter()
            .collect::<Vec<_>>(),
        [7]
    );
}

#[test]
fn a_glued_sigil_a_bare_one_and_an_overflowing_number_are_no_mention() {
    assert!(issues("abc#1 page.html#2x a!3 # 4 #x #99999999999999999999999").is_empty());
    assert_eq!(issues("ñ#1 ##2 #3#4"), [1, 2, 3]);
}

#[test]
fn spans_cover_the_sigil_and_its_digits() {
    let text = "é #12!";
    let spans: Vec<_> = scan_number_mentions(text)
        .map(|(span, key)| (&text[span], key))
        .collect();
    assert_eq!(spans, [("#12", (MentionKind::Issue, 12))]);
}

#[test]
fn only_the_first_distinct_numbers_count() {
    let mut text = "#1 #1 ".to_string();
    for n in 1..=MAX_MENTIONS_PER_TEXT + 5 {
        write!(text, "#{n} ").unwrap();
    }
    let found = issues(&text);
    assert_eq!(found.len(), MAX_MENTIONS_PER_TEXT);
    assert_eq!(found.last(), Some(&(MAX_MENTIONS_PER_TEXT as u64)));
}

fn users(text: &str) -> Vec<String> {
    mentioned_users(text).into_iter().collect()
}

#[test]
fn a_name_ends_where_the_sentence_goes_on() {
    assert_eq!(
        users("@alice, (@bob) and @carol.\n@dave's @eve-2... @john_doe @ana.b @álvaro"),
        ["alice", "ana.b", "bob", "carol", "dave", "eve-2", "john_doe", "álvaro"]
    );
}

#[test]
fn an_address_a_package_and_an_account_elsewhere_mention_nobody() {
    let text = "me@example.com https://x.test/@alice @types/node @alice@other.test @ @- @. @@bob a_@bob";
    assert!(users(text).is_empty(), "{:?}", users(text));
}

#[test]
fn a_user_span_covers_the_sigil_and_the_name() {
    let text = "é @ana.";
    let spans: Vec<_> = scan_user_mentions(text)
        .map(|(span, name)| (&text[span], name))
        .collect();
    assert_eq!(spans, [("@ana", "ana")]);
}

#[test]
fn a_name_longer_than_an_account_can_have_is_no_mention() {
    assert_eq!(users(&format!("@{}", "a".repeat(128))).len(), 1);
    assert!(users(&format!("@{}", "a".repeat(129))).is_empty());
}

#[test]
fn only_the_first_distinct_users_count() {
    let mut text = "@u00 ".to_string();
    for n in 0..MAX_USER_MENTIONS_PER_TEXT + 5 {
        write!(text, "@u{n:02} ").unwrap();
    }
    let found = users(&text);
    assert_eq!(found.len(), MAX_USER_MENTIONS_PER_TEXT);
    assert_eq!(found.last(), Some(&format!("u{:02}", MAX_USER_MENTIONS_PER_TEXT - 1)));
}

//! The `#N` / `!N` scanner core, the tracker and webui share.

use gitquarry_wire::mentions::{MAX_MENTIONS_PER_TEXT, MentionKind, mentioned_numbers, scan_number_mentions};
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

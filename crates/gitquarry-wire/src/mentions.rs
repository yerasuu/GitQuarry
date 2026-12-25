//! The one scanner of `#N` and `!N` in user-written text: what webui links,
//! what the tracker indexes and what core notifies the tracker of have to be
//! the same mentions.

use std::collections::BTreeSet;
use std::ops::Range;

/// What a mention's sigil names: `#123` is an issue, `!123` a merge request
/// (the GitLab convention, kb #169). The two number sequences are
/// independent, so the sigil is the only thing that tells them apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MentionKind {
    Issue,
    MergeRequest,
}

/// Distinct numbers of one kind a text can mention and have them count, in
/// the order they first appear. Each may cost a stored object (an index
/// entry, an issue event), so this bounds the writes one edit causes.
pub const MAX_MENTIONS_PER_TEXT: usize = 100;

/// Byte spans of every `#<digits>` and `!<digits>` in `text`, with the kind
/// and number parsed. A sigil glued to the end of a word (`abc#1`, `a!1`) is
/// not a mention: it is far more often part of an identifier or a URL
/// fragment than a reference. Requiring digits right after `!` is what keeps
/// an image (`![alt](x)`) or `!important` out.
///
/// It reads raw text, so a mention inside a Markdown code block counts too;
/// only a caller that parsed the Markdown can leave it out.
pub fn scan_number_mentions(text: &str) -> impl Iterator<Item = (Range<usize>, (MentionKind, u64))> {
    text.match_indices(['#', '!']).filter_map(|(at, sigil)| {
        let kind = if sigil == "#" {
            MentionKind::Issue
        } else {
            MentionKind::MergeRequest
        };
        if text[..at].ends_with(|c: char| c.is_ascii_alphanumeric()) {
            return None;
        }
        let rest = &text[at + 1..];
        let digits = &rest[..rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len())];
        let number = digits.parse().ok()?;
        Some((at..at + 1 + digits.len(), (kind, number)))
    })
}

/// The numbers `text` mentions as `kind`, the first [`MAX_MENTIONS_PER_TEXT`]
/// distinct ones; the rest are ignored.
pub fn mentioned_numbers(text: &str, kind: MentionKind) -> BTreeSet<u64> {
    let mut found = BTreeSet::new();
    for (_, (mentioned, number)) in scan_number_mentions(text) {
        if found.len() == MAX_MENTIONS_PER_TEXT {
            break;
        }
        if mentioned == kind {
            found.insert(number);
        }
    }
    found
}

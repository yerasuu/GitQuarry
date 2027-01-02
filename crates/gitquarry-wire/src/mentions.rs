//! The one scanner of `#N`, `!N` and `@user` in user-written text: what webui
//! links, what the tracker indexes and notifies about, and what core notifies
//! the tracker of have to be the same mentions.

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

/// Distinct accounts a text can mention and have them count, in the order they
/// first appear. Each costs an account lookup and maybe a notice, so this bounds
/// how many people one text can reach.
pub const MAX_USER_MENTIONS_PER_TEXT: usize = 20;

/// Core's limit on a username, in bytes.
const MAX_MENTIONED_NAME_LEN: usize = 128;

/// Byte spans of every `@name` in `text`, each with its name. Whether an
/// account has that name is not known here, nor may a caller tell its reader.
///
/// A name is letters, digits, `_`, `-` and `.`, never starting with one of the
/// last two nor ending in them, as they are punctuation there. Core
/// takes usernames with other characters, spaces included; those can't be
/// mentioned. An `@` after a word character, a `/` or another `@` is part of an
/// e-mail address or a URL, and a name that goes on with `/` or `@` is a
/// package (`@scope/name`) or an account elsewhere (`@user@host`).
///
/// It reads raw text, as [`scan_number_mentions`] does.
pub fn scan_user_mentions(text: &str) -> impl Iterator<Item = (Range<usize>, &str)> {
    text.match_indices('@').filter_map(|(at, _)| {
        if text[..at].ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '/' | '@')) {
            return None;
        }
        let rest = &text[at + 1..];
        let end = rest
            .find(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '-' | '.'))
            .unwrap_or(rest.len());
        if !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_') || rest[end..].starts_with(['/', '@']) {
            return None;
        }
        let name = rest[..end].trim_end_matches(['.', '-']);
        (name.len() <= MAX_MENTIONED_NAME_LEN).then_some((at..at + 1 + name.len(), name))
    })
}

/// Which of a text's user mentions count: those of its first
/// [`MAX_USER_MENTIONS_PER_TEXT`] distinct names. For a caller that reads the
/// text in pieces; [`mentioned_users`] is the same for a whole one.
#[derive(Debug, Default)]
pub struct UserMentions(BTreeSet<String>);

impl UserMentions {
    /// Takes the next mention in the order of the text, and whether it counts.
    pub fn admits(&mut self, name: &str) -> bool {
        if self.0.contains(name) {
            return true;
        }
        self.0.len() < MAX_USER_MENTIONS_PER_TEXT && self.0.insert(name.to_string())
    }
}

/// The names `text` mentions, the first [`MAX_USER_MENTIONS_PER_TEXT`] distinct
/// ones; the rest are ignored.
pub fn mentioned_users(text: &str) -> BTreeSet<String> {
    let mut found = UserMentions::default();
    for (_, name) in scan_user_mentions(text) {
        if !found.admits(name) {
            break;
        }
    }
    found.0
}

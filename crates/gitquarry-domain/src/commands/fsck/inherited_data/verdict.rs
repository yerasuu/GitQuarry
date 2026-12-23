//! Which of a repo's entries came with the copy, and how sure that is.

use super::scan::{BOARD_SUFFIX, Entry, Kind, Release, Repo};
use gitquarry_core::storage::REPOS_PREFIX;
use gitquarry_core::storage::uid::Uid;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Certainty {
    /// The same entry is in the repo it was copied from, or in an older one.
    Certain,
    /// It is older than its repo, and no repo it could come from has it now.
    Likely,
    /// It may as well be the repo's own.
    Possible,
}

impl Certainty {
    pub(super) fn label(self) -> &'static str {
        match self {
            Certainty::Certain => "certain",
            Certainty::Likely => "likely",
            Certainty::Possible => "possible",
        }
    }
}

const SAME_ENTRY: &str = "also in the repo it was copied from or an older one";
const ONLY_OLDER: &str = "older than the repo, though no repo it could come from has it now";
const NO_DATES: &str = "also in another repo, with no date to tell which of the two is the copy";
const DRAFT_NOW: &str = "copied, but it may have been published then and made a draft here";
const DRAFT_OLDER: &str = "older than the repo, but it may have been a published release made a draft here";
const DRAFT_FROM_MIRROR: &str = "older than the repo, but written by an external mirror's sync";
const PUBLISHED_HERE: &str = "copied and published here, while it is still a draft in the other repo";
const SAME_CARDS: &str = "with the same cards as the one in another repo";
const BESIDE_ISSUES: &str = "undated, in a repo that inherited other tracker data";

/// Entries of one kind that share the verdict and the reason for it.
pub(super) struct Finding<'a> {
    pub certainty: Certainty,
    pub kind: Kind,
    pub reason: &'static str,
    /// The repo that has them too.
    pub other: Option<&'a Uid>,
    pub keys: Vec<String>,
}

type Holders<'a> = HashMap<(Kind, &'a str), Vec<(&'a Repo, &'a Entry)>>;

/// The findings of each of `repos`, in the same order.
pub(super) fn judge(repos: &[Repo]) -> impl Iterator<Item = Vec<Finding<'_>>> {
    let mut holders: Holders<'_> = HashMap::new();
    for repo in repos {
        for entry in &repo.entries {
            holders
                .entry((entry.kind, entry.id.as_str()))
                .or_default()
                .push((repo, entry));
        }
    }
    repos.iter().map(move |repo| judge_repo(repo, repos, &holders))
}

fn judge_repo<'a>(repo: &'a Repo, repos: &'a [Repo], holders: &Holders<'a>) -> Vec<Finding<'a>> {
    let mut grouped: BTreeMap<_, Vec<String>> = BTreeMap::new();
    for entry in &repo.entries {
        let copied = holders
            .get(&(entry.kind, entry.id.as_str()))
            .and_then(|holders| copied(repo, entry, holders));
        if let Some((certainty, reason, other)) = verdict(repo, entry, copied) {
            grouped
                .entry((entry.kind, certainty, reason, other))
                .or_default()
                .push(entry.key.clone());
        }
    }
    let mut findings: Vec<Finding<'a>> = grouped
        .into_iter()
        .map(|((kind, certainty, reason, other), keys)| Finding {
            certainty,
            kind,
            reason,
            other,
            keys,
        })
        .collect();
    findings.extend(judge_board(repo, repos, &findings));
    findings
}

enum Copied<'a> {
    From(&'a Repo, &'a Entry),
    /// Older than the repo, which is all there is to go by.
    Before,
    /// One of the two is the copy.
    Either(&'a Repo),
}

/// Whether `entry` was made in another repo, going by who else holds it. `None`
/// if it may be `repo`'s own.
fn copied<'a>(repo: &Repo, entry: &Entry, holders: &[(&'a Repo, &'a Entry)]) -> Option<Copied<'a>> {
    // Whatever was forked from this repo says nothing of where this one got it.
    let others = || {
        holders
            .iter()
            .filter(|(other, _)| other.uid != repo.uid && other.source.as_ref() != Some(&repo.uid))
    };
    if let Some((source, held)) = others().find(|(other, _)| repo.source.as_ref() == Some(&other.uid)) {
        return Some(Copied::From(source, held));
    }
    let older_than = |repo: &Repo| repo.made_at.as_ref().map(|made_at| entry.made_at < *made_at);
    match older_than(repo) {
        Some(true) => {
            // A later repo with the same entry may be a copy of this one. One
            // with no date is from before configs had it, or lost its config.
            let earlier = others().find(|(other, _)| other.made_at.is_none() || other.made_at < repo.made_at);
            Some(earlier.map_or(Copied::Before, |(other, held)| Copied::From(other, held)))
        }
        Some(false) => None,
        None => others()
            .find(|(other, _)| older_than(other) == Some(false))
            .map(|(other, held)| Copied::From(other, held))
            .or_else(|| {
                others()
                    .find(|(other, _)| older_than(other).is_none())
                    .map(|(other, _)| Copied::Either(other))
            }),
    }
}

fn verdict<'a>(
    repo: &Repo,
    entry: &Entry,
    copied: Option<Copied<'a>>,
) -> Option<(Certainty, &'static str, Option<&'a Uid>)> {
    use Certainty::{Certain, Likely, Possible};
    let Some(release) = &entry.release else {
        return Some(match copied? {
            Copied::From(other, _) => (Certain, SAME_ENTRY, Some(&other.uid)),
            Copied::Before => (Likely, ONLY_OLDER, None),
            Copied::Either(other) => (Possible, NO_DATES, Some(&other.uid)),
        });
    };
    if !release.draft {
        return match copied? {
            Copied::From(other, held) if is_draft(held) => Some((Possible, PUBLISHED_HERE, Some(&other.uid))),
            _ => None,
        };
    }
    Some(match copied? {
        Copied::From(other, held) if is_draft(held) || came_as_it_is(repo, release) => {
            (Certain, SAME_ENTRY, Some(&other.uid))
        }
        Copied::From(other, _) => (Possible, DRAFT_NOW, Some(&other.uid)),
        Copied::Before if release.from_mirror => (Possible, DRAFT_FROM_MIRROR, None),
        Copied::Before if came_as_it_is(repo, release) => (Likely, ONLY_OLDER, None),
        Copied::Before => (Possible, DRAFT_OLDER, None),
        Copied::Either(other) => (Possible, NO_DATES, Some(&other.uid)),
    })
}

fn is_draft(entry: &Entry) -> bool {
    entry.release.as_ref().is_some_and(|release| release.draft)
}

/// Whether the release's last edit is from before the copy, so that it was a
/// draft already when it was copied.
fn came_as_it_is(repo: &Repo, release: &Release) -> bool {
    match (&release.edited_at, &repo.made_at) {
        (Some(edited_at), Some(made_at)) => edited_at < made_at,
        _ => false,
    }
}

/// A board has no date and one key, so it is told only by its cards or by the
/// rest of what the repo inherited.
fn judge_board<'a>(repo: &'a Repo, repos: &'a [Repo], findings: &[Finding<'a>]) -> Option<Finding<'a>> {
    let board = repo.board.as_ref()?;
    let origins: BTreeSet<&Uid> = findings
        .iter()
        .filter(|finding| finding.certainty == Certainty::Certain)
        .filter_map(|finding| finding.other)
        .chain(&repo.source)
        .collect();
    let same = repos
        .iter()
        .filter(|other| origins.contains(&other.uid))
        .find(|other| other.board.as_ref().is_some_and(|theirs| same_cards(board, theirs)));
    let (certainty, reason) = if same.is_some() {
        (Certainty::Likely, SAME_CARDS)
    } else if findings.iter().any(|finding| finding.kind.is_tracker()) {
        (Certainty::Possible, BESIDE_ISSUES)
    } else {
        return None;
    };
    Some(Finding {
        certainty,
        kind: Kind::Board,
        reason,
        other: same.map(|other| &other.uid),
        keys: vec![format!("{REPOS_PREFIX}/{}/{BOARD_SUFFIX}", repo.uid)],
    })
}

/// Two boards that are the same whole, or share a note. A shared issue card
/// alone says little: any two boards may start with a card for issue 1.
fn same_cards(ours: &Value, theirs: &Value) -> bool {
    let is_note = |card: &&Value| card.pointer("/card/Note").is_some();
    if ours == theirs {
        return cards(ours).next().is_some();
    }
    cards(ours)
        .filter(is_note)
        .any(|card| cards(theirs).any(|other| other == card))
}

fn cards(board: &Value) -> impl Iterator<Item = &Value> {
    let columns = board.get("columns").and_then(Value::as_array).into_iter().flatten();
    columns.flat_map(|column| column.get("cards").and_then(Value::as_array).into_iter().flatten())
}

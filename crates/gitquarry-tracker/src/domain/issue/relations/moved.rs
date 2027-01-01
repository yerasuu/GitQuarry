//! Where the dependencies of an issue are stored once it is marked as
//! confidential or the mark is taken off: one between a public issue and a
//! confidential one is in the confidential one alone.

use super::{Mirror, Pair, around_by_scan, sync_mirror};
use crate::domain::issue::index;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issues::{self, IssueMeta};
use anyhow::Result;
use gitquarry_i18n::Locale;
use std::collections::{BTreeSet, HashMap};

/// What has to be written in other issues around the write of the marked one.
#[derive(Default)]
pub(in crate::domain::issue) struct Moved {
    /// Before it: what it is about to lose is stored nowhere else.
    pub(in crate::domain::issue) first: Vec<Pair>,
    pub(in crate::domain::issue) then: Vec<Pair>,
}

impl Moved {
    pub(in crate::domain::issue) fn is_empty(&self) -> bool {
        self.first.is_empty() && self.then.is_empty()
    }

    pub(in crate::domain::issue) fn others(&self) -> impl Iterator<Item = u64> {
        self.first.iter().chain(&self.then).map(|pair| pair.other)
    }
}

/// Settles which dependencies `after` stores, and gives the writes that leave the
/// other issues agreeing with it. No dependency is lost: each half is added where
/// it belongs before it is taken from where it was. An issue that can't be parsed
/// keeps its half, and so does `after` its own about it, which no reader shows.
pub(in crate::domain::issue) async fn move_links(
    state: &TrackerState,
    target: &TrackerTarget,
    before: &IssueMeta,
    after: &mut IssueMeta,
) -> Result<Moved> {
    let number = before.number;
    let (in_blocked_by, in_blocks) = match index::issue_links(state, target, before).await {
        Some((links, unread)) if unread.is_empty() => (links.listed_in_blocked_by, links.listed_in_blocks),
        _ => {
            let around = around_by_scan(state, target, number).await?;
            (around.in_blocked_by, around.in_blocks)
        }
    };
    let named: BTreeSet<u64> = in_blocked_by
        .iter()
        .chain(&in_blocks)
        .chain(&before.blocks)
        .chain(&before.blocked_by)
        .copied()
        .filter(|other| *other != number)
        .collect();
    let named: Vec<u64> = named.into_iter().collect();
    let found =
        issues::get_readable_issues_unfiltered(state.backend.as_ref(), &state.cipher, &target.uid, &named).await?;
    let confidential: HashMap<u64, bool> = found
        .issues
        .iter()
        .map(|other| (other.number, other.confidential))
        .collect();

    let mut moved = Moved::default();
    for (mirror, listing) in [(Mirror::BlockedBy, in_blocked_by), (Mirror::Blocks, in_blocks)] {
        let own = mirror.other().list_mut(after);
        let pair = |other: u64, linked: bool| Pair {
            other,
            mirror,
            linked,
            was_linked: true,
            one_sided: true,
        };
        let is = |other: &u64, wanted: bool| confidential.get(other) == Some(&wanted);
        if !before.confidential {
            for other in listing.into_iter().filter(|other| is(other, false)) {
                if !own.contains(&other) {
                    own.push(other);
                }
                moved.then.push(pair(other, false));
            }
            continue;
        }
        moved.first.extend(
            own.iter()
                .filter(|other| is(other, true))
                .map(|other| pair(*other, true)),
        );
        own.retain(|other| !is(other, true));
        moved.then.extend(
            own.iter()
                .filter(|other| is(other, false))
                .map(|other| pair(*other, true)),
        );
    }
    Ok(moved)
}

/// Writes one pair of [`Moved`], with `issue` as it is stored at that moment.
/// Records no event: the two issues were linked already.
pub(in crate::domain::issue) async fn sync_moved(
    state: &TrackerState,
    target: &TrackerTarget,
    issue: &IssueMeta,
    pair: &Pair,
    locale: Locale,
) -> Result<()> {
    sync_mirror(state, target, issue, pair, None, locale).await.map(drop)
}

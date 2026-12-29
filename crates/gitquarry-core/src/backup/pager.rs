//! A paged key listing, handed out one `(key, size)` at a time.
//!
//! Hoisted out of [`super::replica`] once [`super::snapshot`] needed the same
//! thing: every pass in this module walks a whole bucket, and doing that
//! through `Backend::list_prefix` would hold every key in memory at once —
//! the one part of a backup that stops working as an instance grows, and
//! precisely the part that has to keep working when it's biggest.
//!
//! Every driver that matters overrides `Backend::list_page` natively (S3,
//! local files, redb, plus the resilience and cache wrappers); the ones that
//! don't fall back to `s3db`'s default, which re-lists and slices per page —
//! correct, just not cheap, which is worth knowing before pointing a very
//! large bucket's backup at one of those drivers.
//!
//! It also hands out each key as the one its object was sealed for, which the
//! `files` engine doesn't list for the instance's own federation secrets:
//! `gitquarry-federation` files them under an empty uid,
//! `.conf/peer-tokens//<peer>.json`, and a directory walk drops the empty
//! segment. Under the listed key none of them opens.

use crate::backup::inventory;
use crate::storage::Backend;
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::sync::Arc;

/// Keys per listing page. Big enough that a large bucket doesn't spend its
/// life in LIST round trips, small enough that a page in memory is nothing.
/// Matches S3's own maximum page size, which it clamps to anyway.
pub(crate) const PAGE_SIZE: usize = 1000;

/// `gitquarry_federation::access::peer_tokens`, one collection per uid.
const PEER_TOKENS: &str = ".conf/peer-tokens/";
const SNAPSHOTS: &str = ".conf/backups/";

pub(crate) struct KeyPages {
    backend: Arc<dyn Backend>,
    prefix: String,
    buf: VecDeque<(String, u64)>,
    after: Option<String>,
    exhausted: bool,
    /// Peer credentials already listed, put back in order.
    ready: VecDeque<(String, u64)>,
}

impl KeyPages {
    /// An empty `prefix` walks the whole bucket — which is what a backup
    /// wants: a prefix nobody taught [`super::inventory`] about is exactly
    /// the data `Class::Unknown` exists to carry, and it can only be seen by
    /// looking everywhere.
    pub(crate) fn new(backend: Arc<dyn Backend>, prefix: &str) -> Self {
        KeyPages {
            backend,
            prefix: prefix.to_string(),
            buf: VecDeque::new(),
            after: None,
            exhausted: false,
            ready: VecDeque::new(),
        }
    }

    /// The next key, in ascending order: two listings can be merged whichever
    /// engine each comes from.
    pub(crate) async fn next(&mut self) -> Result<Option<(String, u64)>> {
        if let Some(next) = self.ready.pop_front() {
            return Ok(Some(next));
        }
        let Some(first) = self.next_listed().await? else {
            return Ok(None);
        };
        let Some(root) = peer_tokens_root(&first.0).map(str::to_string) else {
            return Ok(Some(first));
        };
        // As sealed, the instance's own come before every user's, so none can
        // be handed out until all have been listed: a few per user.
        let mut group = vec![self.as_sealed(&root, first).await?];
        while let Some(listed) = self.next_listed().await? {
            if !listed.0.starts_with(&root) {
                self.buf.push_front(listed);
                break;
            }
            group.push(self.as_sealed(&root, listed).await?);
        }
        group.sort_unstable();
        group.dedup_by(|a, b| a.0 == b.0);
        self.ready = group.into();
        Ok(self.ready.pop_front())
    }

    /// Left as listed if nothing is under the other key, as in a bucket copied
    /// from the `files` engine by listed key: whoever opens it then reports it,
    /// while a key with nothing there would pass for one deleted meanwhile.
    async fn as_sealed(&self, root: &str, (key, size): (String, u64)) -> Result<(String, u64)> {
        let own = key
            .strip_prefix(root)
            // A uid holds no dot; `.history/` is the instance's collection's own.
            .filter(|rest| !rest.contains('/') || rest.starts_with('.'))
            .map(|rest| format!("{root}/{rest}"));
        if let Some(sealed) = own {
            let (_, etag) = self
                .backend
                .get(&sealed)
                .await
                .with_context(|| format!("reading {sealed}"))?;
            if etag.is_some() {
                return Ok((sealed, size));
            }
        }
        Ok((key, size))
    }

    async fn next_listed(&mut self) -> Result<Option<(String, u64)>> {
        while self.buf.is_empty() && !self.exhausted {
            let page = self
                .backend
                .list_page(&self.prefix, self.after.as_deref(), PAGE_SIZE)
                .await
                .with_context(|| format!("listing '{}'", self.prefix))?;
            self.after = page.next_after.clone();
            self.exhausted = page.next_after.is_none();
            self.buf.extend(page.entries);
        }
        Ok(self.buf.pop_front())
    }
}

/// Whether nothing is stored in `backend` besides `key`. What `s3db` writes to try
/// an endpoint out doesn't count: it holds nobody's data, and stays in the bucket
/// when the credentials can't delete.
///
/// # Errors
///
/// The listing failed.
pub(crate) async fn holds_at_most(backend: &dyn Backend, key: &str) -> Result<bool> {
    let mut after = None;
    // One object is enough to tell, unless they are all probes.
    let mut limit = 2;
    loop {
        let page = backend
            .list_page("", after.as_deref(), limit)
            .await
            .context("listing the bucket")?;
        if page
            .entries
            .iter()
            .any(|(found, _)| found != key && !inventory::is_probe(found))
        {
            return Ok(false);
        }
        let Some(next) = page.next_after else {
            return Ok(true);
        };
        after = Some(next);
        limit = PAGE_SIZE;
    }
}

/// The part of `key` up to and including [`PEER_TOKENS`], live or in a snapshot.
fn peer_tokens_root(key: &str) -> Option<&str> {
    let live = match key.strip_prefix(SNAPSHOTS) {
        Some(rest) => rest.split_once('/')?.1,
        None => key,
    };
    live.starts_with(PEER_TOKENS)
        .then(|| &key[..key.len() - live.len() + PEER_TOKENS.len()])
}

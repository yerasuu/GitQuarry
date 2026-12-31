//! Issue listings kept in memory for a moment: a listing reads and decrypts
//! every issue of the repo, and the issue list, the milestone pages, the `#`
//! completion and the API's list each ask for one per request.
//!
//! Holds no permission decision. Core checks the requester's access to the
//! repo before every call it makes here, so a revoked grant never gets as
//! far as a kept listing. For the same reason what is kept is every issue, and
//! who may see which is settled on each answer ([`Listing::visible_to`]).

use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issues::{self, IssueMeta};
use anyhow::Result;
use axum::extract::{Query, Request, State};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::Viewer;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::OnceCell;

/// How long a listing answers without being read again. Every write through
/// this process drops the repo's listing, so this only bounds what comes
/// from elsewhere: another process on the bucket, or a write whose request
/// was cut off while storage was still applying it.
const TTL: Duration = Duration::from_secs(10);

/// Text all kept listings hold together. The newest one stays whatever its
/// size: the repo too big for the budget is the one whose scan costs most.
const MAX_BYTES: usize = 64 * 1024 * 1024;

struct Loaded {
    at: Instant,
    bytes: usize,
    issues: Arc<Vec<IssueMeta>>,
    unreadable: usize,
}

/// Empty while its scan runs; whoever asks meanwhile waits for that scan.
type Slot = Arc<OnceCell<Loaded>>;

/// What a scan found, whoever asked for it: [`Self::visible_to`] is what an
/// answer is made from.
pub(super) struct Listing {
    issues: Arc<Vec<IssueMeta>>,
    unreadable: usize,
    /// Read for this very call, not kept from an earlier one or shared with
    /// one already running.
    pub(super) fresh: bool,
}

impl Listing {
    /// Those `viewer` may see, newest first. To count, sort or cut the listing
    /// comes after this, or the result tells of the ones left out.
    pub(super) fn visible_to<'a>(&'a self, viewer: &'a Viewer) -> impl Iterator<Item = &'a IssueMeta> + Clone {
        self.issues.iter().filter(|issue| issue.visible_to(viewer))
    }

    /// `issue`, one of [`Self::visible_to`], without its links to those `viewer`
    /// may not see.
    pub(super) fn told(&self, viewer: &Viewer, issue: &IssueMeta) -> IssueMeta {
        let mut issue = issue.clone();
        if !viewer.sees_confidential() {
            issue.retain_links(|number| {
                self.issues
                    .binary_search_by(|other| number.cmp(&other.number))
                    .is_ok_and(|at| self.issues[at].visible_to(viewer))
            });
        }
        issue
    }

    /// How many issues were left out for not parsing, as `viewer` may know it:
    /// any of them may be confidential.
    pub(super) fn unreadable_to(&self, viewer: &Viewer) -> usize {
        if viewer.sees_confidential() { self.unreadable } else { 0 }
    }

    /// Issues left out for not parsing, whoever asks, see
    /// [`issues::list_readable_issues_unfiltered`].
    pub(super) fn unreadable_unfiltered(&self) -> usize {
        self.unreadable
    }

    /// Every one, for what is counted and stored whoever asks.
    pub(super) fn unfiltered(&self) -> &[IssueMeta] {
        &self.issues
    }
}

#[derive(Default)]
pub(super) struct IssueListings {
    slots: Mutex<HashMap<Uid, Slot>>,
}

impl IssueListings {
    /// A panic can't leave the map half-updated: each change to it is one
    /// insert or remove.
    fn lock(&self) -> MutexGuard<'_, HashMap<Uid, Slot>> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn slot(&self, uid: &Uid) -> Slot {
        let mut slots = self.lock();
        slots.retain(|_, slot| match slot.get() {
            Some(loaded) => loaded.at.elapsed() < TTL,
            // Nobody else holds it: its scan failed or its request went away.
            None => Arc::strong_count(slot) > 1,
        });
        Arc::clone(slots.entry(uid.clone()).or_default())
    }

    /// Every issue of `target` that can be parsed, newest first, as of some
    /// moment after the last write that finished before this call.
    ///
    /// # Errors
    ///
    /// When the bucket can't be listed or an issue can't be read or
    /// decrypted; the next call tries again.
    pub(super) async fn issues(&self, state: &TrackerState, target: &TrackerTarget) -> Result<Listing> {
        let slot = self.slot(&target.uid);
        let mut fresh = false;
        let loaded = slot
            .get_or_try_init(|| async {
                fresh = true;
                let listed =
                    issues::list_readable_issues_unfiltered(&state.backend, &state.cipher, &target.uid).await?;
                let bytes = listed
                    .items
                    .iter()
                    .map(|issue| size_of::<IssueMeta>() + issue.title.len() + issue.body.len())
                    .sum();
                anyhow::Ok(Loaded {
                    at: Instant::now(),
                    bytes,
                    issues: Arc::new(listed.items),
                    unreadable: listed.unreadable,
                })
            })
            .await?;
        self.shed(&slot);
        Ok(Listing {
            issues: Arc::clone(&loaded.issues),
            unreadable: loaded.unreadable,
            fresh,
        })
    }

    /// Drops the oldest listings until the rest fit [`MAX_BYTES`], never
    /// `keep`.
    fn shed(&self, keep: &Slot) {
        let mut slots = self.lock();
        let mut held: Vec<_> = slots
            .iter()
            .filter_map(|(uid, slot)| slot.get().map(|loaded| (loaded.at, loaded.bytes, uid.clone())))
            .collect();
        let mut total: usize = held.iter().map(|(_, bytes, _)| bytes).sum();
        if total <= MAX_BYTES {
            return;
        }
        held.sort_unstable_by_key(|(at, ..)| *at);
        for (_, bytes, uid) in held {
            if total <= MAX_BYTES {
                break;
            }
            if slots.get(&uid).is_some_and(|slot| !Arc::ptr_eq(slot, keep)) {
                slots.remove(&uid);
                total -= bytes;
            }
        }
    }

    /// `None` drops every listing, for a write that doesn't say in its URL
    /// which repo it touches.
    fn forget(&self, uid: Option<&Uid>) {
        let mut slots = self.lock();
        match uid {
            Some(uid) => {
                slots.remove(uid);
            }
            None => slots.clear(),
        }
    }
}

/// Forgets when dropped, so a write whose request is cut off or panics
/// midway still does.
struct ForgetOnDrop<'a> {
    listings: &'a IssueListings,
    uid: Option<Uid>,
}

impl Drop for ForgetOnDrop<'_> {
    fn drop(&mut self) {
        self.listings.forget(self.uid.as_ref());
    }
}

/// Drops the repo's kept listing once a write to it ends and before its
/// answer leaves, whatever the outcome. Doing it at the end also discards a
/// scan that started during the write and may have missed it; one that
/// started before can still finish, but only answers requests that were
/// already waiting for it.
pub(super) async fn forget_on_write(State(listings): State<Arc<IssueListings>>, req: Request, next: Next) -> Response {
    if req.method() == Method::GET {
        return next.run(req).await;
    }
    let uid = Query::<HashMap<String, String>>::try_from_uri(req.uri())
        .ok()
        .and_then(|Query(params)| crate::validate::validate_uid(params.get("uid")?).ok());
    let _forget = ForgetOnDrop {
        listings: &listings,
        uid,
    };
    next.run(req).await
}

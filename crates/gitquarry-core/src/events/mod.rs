//! Single internal emission point for domain state changes — `RepoEvent`s
//! fanned out to whatever's registered as a consumer. Exists so every
//! would-be consumer shares one definition of "what counts as a push"
//! instead of each reimplementing it (`docs/webhooks-concept.md`'s Phase
//! 1). `gitquarry-server` registers the push audit entry and webhook
//! delivery (`crate::webhooks::delivery::Engine::consumer`); a consumer runs
//! on the emitter's thread, so it must hand its work off and never wait.

use crate::app::AppContext;
use crate::storage::merge_requests::ReviewVerdict;
use crate::storage::uid::Uid;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex};

/// One ref that moved during a push. `old`/`new` are `None` for a ref that
/// didn't exist before/after — a plain zero-oid sentinel would need to know
/// the repo's hash algorithm (sha1 vs sha256) to render correctly, and
/// nothing here needs that string form, just "did it exist".
#[derive(Debug, Clone)]
pub struct RefUpdate {
    pub refname: String,
    pub old: Option<String>,
    pub new: Option<String>,
}

/// Compares a manifest's `refs` map before and after a push and returns
/// every ref that changed — the post-`receive-pack`-success emission point
/// in `git::ssh`/`git::http` has no other way to learn which refs a push
/// touched (the `pre-receive` hook that actually parses `<old> <new>
/// <refname>` lines runs in a separate subprocess with no channel back to
/// the long-lived server process).
pub fn diff_refs(before: &BTreeMap<String, String>, after: &BTreeMap<String, String>) -> Vec<RefUpdate> {
    let mut refnames: Vec<&String> = before.keys().chain(after.keys()).collect();
    refnames.sort_unstable();
    refnames.dedup();
    refnames
        .into_iter()
        .filter_map(|refname| {
            let old = before.get(refname);
            let new = after.get(refname);
            if old == new {
                return None;
            }
            Some(RefUpdate {
                refname: refname.clone(),
                old: old.cloned(),
                new: new.cloned(),
            })
        })
        .collect()
}

/// The refs of a push's mirror, for [`diff_refs`] on either side of a
/// `receive-pack`. Read off the mirror held under the exclusive lock, never
/// the bucket manifest: the manifest is rewritten by the out-of-process
/// `pre-receive` hook, so this process's caching backends (the per-request
/// cache over HTTP, `CachedBackend`'s TTL over SSH) keep serving the
/// pre-push copy, and an "after" read through them diffs to nothing.
/// `None` when the mirror can't be listed, so no event is emitted from a
/// half-read snapshot.
pub(crate) async fn mirror_refs(mirror: &std::path::Path) -> Option<BTreeMap<String, String>> {
    match crate::git::list_refs_with_oids(mirror).await {
        Ok(refs) => Some(refs.into_iter().collect()),
        Err(e) => {
            tracing::warn!(error = %e, "couldn't list the mirror's refs for the push event");
            None
        }
    }
}

#[derive(Debug, Clone)]
pub enum MergeRequestAction {
    Opened,
    /// Its title, description, labels, assignees, reviewers or milestone
    /// were edited.
    Updated,
    /// Commits reached its source branch: a push, an API commit, or a merge
    /// whose target is that branch. Delivered as its own webhook type
    /// (`merge_request_updated`), apart from `Updated`.
    SourceMoved,
    Merged,
    Closed,
    Reopened,
}

#[derive(Debug, Clone)]
pub enum IssueAction {
    Opened,
    Closed,
    Reopened,
}

/// Carries just the ids/shas needed to identify what changed, not full
/// domain objects — a consumer that needs more (an MR's title, an issue's
/// body, ...) fetches it via the existing `domain::*` functions, same as any
/// other caller would.
#[derive(Debug, Clone)]
pub enum RepoEvent {
    Push {
        repo_uid: Uid,
        refs: Vec<RefUpdate>,
        pusher: Option<String>,
    },
    /// An external mirror's sync, or a force on one, stored a pack in the repo.
    /// Apart from `Push`, whose consumers record who pushed and tell webhooks and
    /// merge requests: a sync has no pusher and never raised any of that.
    PacksPulled {
        repo_uid: Uid,
    },
    MergeRequest {
        repo_uid: Uid,
        number: u64,
        action: MergeRequestAction,
        /// The user who acted: the author for `Opened` (`host/login` for one
        /// imported by an external mirror), the merger, the user who closed,
        /// reopened or edited it, or the pusher (the merger, for a merge) for
        /// `SourceMoved`. `None` when no local user acted (an
        /// external mirror recording an upstream close or merge).
        actor: Option<String>,
        /// The source branch's head when the event was raised; `None` when
        /// the branch, or the fork holding it, is gone or couldn't be read.
        head_sha: Option<String>,
        /// The commit the merge landed as; set only on `Merged`.
        merge_commit_sha: Option<String>,
    },
    /// A comment left on a merge request, on its thread or on a diff line.
    MergeRequestComment {
        repo_uid: Uid,
        number: u64,
        author: String,
    },
    MergeRequestReview {
        repo_uid: Uid,
        number: u64,
        author: String,
        verdict: ReviewVerdict,
    },
    Issue {
        repo_uid: Uid,
        number: u64,
        action: IssueAction,
    },
    Release {
        repo_uid: Uid,
        tag: String,
    },
}

pub type Consumer = Arc<dyn Fn(RepoEvent) + Send + Sync>;

/// Held on [`AppContext`]. Cheaply `Clone` (shares the same consumer list),
/// same as `AppContext`'s other shared-state fields.
#[derive(Default, Clone)]
pub struct EventBus {
    consumers: Arc<Mutex<Vec<Consumer>>>,
}

impl fmt::Debug for EventBus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.consumers.lock().expect("event bus mutex poisoned").len();
        f.debug_struct("EventBus").field("consumers", &count).finish()
    }
}

impl EventBus {
    pub fn register(&self, consumer: Consumer) {
        self.consumers.lock().expect("event bus mutex poisoned").push(consumer);
    }

    /// Drops every consumer: later events reach nobody. Consumers hold the
    /// [`AppContext`] that holds this bus, so without this the context, and
    /// the backend whose drop deletes its cache directory, outlive the server.
    pub fn close(&self) {
        // Dropped after the lock is released: a consumer's drop may free the
        // last context, bus included.
        let consumers = std::mem::take(&mut *self.consumers.lock().expect("event bus mutex poisoned"));
        drop(consumers);
    }
}

pub fn emit(ctx: &AppContext, event: RepoEvent) {
    let consumers = ctx.events.consumers.lock().expect("event bus mutex poisoned");
    for consumer in consumers.iter() {
        consumer(event.clone());
    }
}

//! What core's `/_internal-out/peer-repos` serves: every linked peer's repo
//! list, which core asks for on each anonymous index and search view. A view
//! never reads each peer from storage nor downloads its list; it shows what
//! was last fetched, and what is due is fetched again behind it.

use crate::validate::PeerTransport;
use anyhow::{Result, bail};
use axum::body::Bytes;
use gitquarry_wire::RepoSummary;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout_at};

/// How long a peer's `/_api/repos` answer is served before it is fetched anew.
const LIST_TTL: Duration = Duration::from_secs(60);

/// How long a peer whose fetch failed is left alone before it is dialed again,
/// doubled for each failure in a row up to [`LIST_TTL`]: one bad moment costs
/// a peer its place on the index for seconds, and one that stays down is
/// dialed once per TTL at most.
const LIST_RETRY: Duration = Duration::from_secs(5);

/// The oldest list a view shows while a newer one is on its way. Core also
/// goes by the list to decide what of a peer may be browsed and searched, so
/// this bounds how long a repo the peer has made private since stays open.
const LIST_MAX_AGE: Duration = Duration::from_secs(5 * 60);

/// Most peers dialed at once, however many are linked: each answer may take
/// up to [`crate::instance_client::MAX_PEER_RESPONSE_BYTES`] of memory.
const MAX_DIALS: usize = 8;

/// How long the fetches one view sets off may run in all. A peer not dialed
/// by then is left for a later view.
const ROUND_BUDGET: Duration = Duration::from_secs(30);

/// How long a view waits for peers it has nothing to show for yet. Past it
/// they are listed without repos until their fetch ends.
const VIEW_BUDGET: Duration = Duration::from_secs(3);

/// How long the peers read for an answer are used again before they are read
/// anew. Short, since a ban that doesn't go through
/// [`PeerReposCache::forget`] (one another process on the same bucket stored)
/// shows only once this runs out.
const VIEW_TTL: Duration = Duration::from_secs(10);

/// How long a failure to read them is repeated to further views. Views read
/// them one at a time, so without it each would wait in turn for a bucket
/// that isn't answering.
const VIEW_RETRY: Duration = Duration::from_secs(2);

/// A linked peer to show. A peer re-pointed elsewhere is another one: the old
/// address's list says nothing about it.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ListedPeer {
    pub name: String,
    pub web_base_url: String,
}

/// Each linked peer's last `/_api/repos` answer, and the answer to core built
/// from them. A failed fetch is remembered too, for less ([`LIST_RETRY`]), so
/// an unreachable peer isn't dialed again on every view either. Only peers
/// still linked and not banned have an entry.
pub struct PeerReposCache {
    lists: RwLock<Lists>,
    /// Held while the answer is made, so a burst of views makes it once and
    /// the rest wait for it.
    view: Mutex<Option<CachedView>>,
    /// Bumped by [`PeerReposCache::forget`]; an answer made before is stale.
    generation: AtomicU64,
    dials: Semaphore,
}

impl Default for PeerReposCache {
    fn default() -> Self {
        Self {
            lists: RwLock::default(),
            view: Mutex::default(),
            generation: AtomicU64::default(),
            dials: Semaphore::new(MAX_DIALS),
        }
    }
}

#[derive(Default)]
struct Lists {
    by_peer: HashMap<ListedPeer, PeerList>,
    /// Bumped whenever a fetch ends, for the answer to be written again.
    version: u64,
}

#[derive(Default)]
struct PeerList {
    /// A fetch is queued or running; it must not be started twice.
    fetching: bool,
    /// When the last fetch ended, well or not.
    fetched: Option<Instant>,
    /// Fetches failed in a row; `repos` is empty unless it is 0.
    failures: u32,
    repos: Vec<RepoSummary>,
}

impl PeerList {
    fn is_due(&self) -> bool {
        let keep = match self.failures.checked_sub(1) {
            None => LIST_TTL,
            Some(repeated) => LIST_RETRY.saturating_mul(2u32.saturating_pow(repeated)).min(LIST_TTL),
        };
        !self.fetching && self.fetched.is_none_or(|at| at.elapsed() >= keep)
    }

    /// Whether there is anything to show for the peer, "it didn't answer"
    /// included, so that a view needn't wait for it.
    fn is_known(&self) -> bool {
        self.fetched.is_some_and(|at| at.elapsed() < LIST_MAX_AGE)
    }
}

struct CachedView {
    /// When the peers were read, not when the answer was ready: what a ban
    /// has to wait out.
    read: Instant,
    generation: u64,
    /// `None` if they couldn't be read.
    answer: Option<Answer>,
}

struct Answer {
    peers: Vec<ListedPeer>,
    version: u64,
    body: Bytes,
}

#[derive(Serialize)]
struct PeerRepos<'a> {
    peer_name: &'a str,
    repos: &'a [RepoSummary],
}

impl PeerReposCache {
    /// The JSON answer over the peers `list_peers` returns, read again after
    /// [`VIEW_TTL`] or a [`Self::forget`], one made while this call waits
    /// included: a peer banned or unlinked is never shown from memory.
    ///
    /// Peers due for a fetch are fetched in the background, at most
    /// [`MAX_DIALS`] at once, and meanwhile shown as they last answered; only
    /// one never asked before is waited for, up to [`VIEW_BUDGET`].
    ///
    /// # Errors
    ///
    /// Whatever `list_peers` failed with, or, for [`VIEW_RETRY`] after that,
    /// that it did.
    pub async fn view<F>(self: &Arc<Self>, transport: PeerTransport, list_peers: impl Fn() -> F) -> Result<Bytes>
    where
        F: Future<Output = Result<Vec<ListedPeer>>>,
    {
        let mut view = self.view.lock().await;
        let mut generation = self.generation.load(Ordering::Acquire);
        if let Some(cached) = view.as_mut().filter(|v| v.generation == generation) {
            match &mut cached.answer {
                Some(answer) if cached.read.elapsed() < VIEW_TTL => {
                    if answer.version != self.version() {
                        (answer.version, answer.body) = self.write_answer(&answer.peers)?;
                    }
                    return Ok(answer.body.clone());
                }
                None if cached.read.elapsed() < VIEW_RETRY => bail!("the peers couldn't be read a moment ago"),
                _ => {}
            }
        }
        let mut read = Instant::now();
        let mut listed = list_peers().await;
        if let Ok(peers) = &listed {
            self.refresh(peers, transport, Some(read + VIEW_BUDGET)).await;
            let now = self.generation.load(Ordering::Acquire);
            if now != generation {
                generation = now;
                read = Instant::now();
                listed = list_peers().await;
                if let Ok(peers) = &listed {
                    self.refresh(peers, transport, None).await;
                }
            }
        }
        let peers = match listed {
            Ok(peers) => peers,
            Err(e) => {
                *view = Some(CachedView {
                    read: Instant::now(),
                    generation,
                    answer: None,
                });
                return Err(e);
            }
        };
        let (version, body) = self.write_answer(&peers)?;
        *view = Some(CachedView {
            read,
            generation,
            answer: Some(Answer {
                peers,
                version,
                body: body.clone(),
            }),
        });
        Ok(body)
    }

    /// Makes the next view read the peers again: for a change to them made
    /// on this instance (a link, a ban), which shouldn't wait out the TTL.
    /// Doesn't wait for an answer being made; that one is stale on arrival.
    pub fn forget(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Starts the fetches that are due and waits, until `wait_until` if
    /// given, for those of peers there is nothing to show for.
    async fn refresh(self: &Arc<Self>, peers: &[ListedPeer], transport: PeerTransport, wait_until: Option<Instant>) {
        let first = self.start_fetches(peers, transport);
        let Some(wait_until) = wait_until else {
            return;
        };
        let all = async {
            for fetch in first {
                let _ = fetch.await;
            }
        };
        if timeout_at(wait_until, all).await.is_err() {
            tracing::debug!(target: "gitquarry_federation::peer_repos", "answering without the repos of peers still being asked");
        }
    }

    /// Dropping the returned handles, one per peer never asked before, leaves
    /// the fetches running.
    fn start_fetches(self: &Arc<Self>, peers: &[ListedPeer], transport: PeerTransport) -> Vec<JoinHandle<()>> {
        let mut due = Vec::new();
        {
            let mut lists = self.lists.write().expect("peer repos cache lock poisoned");
            let listed: HashSet<&ListedPeer> = peers.iter().collect();
            lists.by_peer.retain(|peer, _| listed.contains(peer));
            for peer in peers {
                let list = lists.by_peer.entry(peer.clone()).or_default();
                if list.is_due() {
                    list.fetching = true;
                    due.push((list.fetched, list.is_known(), peer.clone()));
                }
            }
        }
        // The longest waiting first, never asked before all: when a round
        // runs out of time it isn't always the same peers that miss it.
        due.sort_by_key(|(fetched, ..)| *fetched);
        let deadline = Instant::now() + ROUND_BUDGET;
        let mut first = Vec::new();
        for (_, known, peer) in due {
            let fetch = tokio::spawn(Arc::clone(self).fetch(peer, transport, deadline));
            if !known {
                first.push(fetch);
            }
        }
        first
    }

    async fn fetch(self: Arc<Self>, peer: ListedPeer, transport: PeerTransport, deadline: Instant) {
        let fetched = match timeout_at(deadline, self.dials.acquire()).await {
            Ok(Ok(_permit)) => {
                let answer = crate::instance_client::fetch_repos(&peer.web_base_url, transport);
                let answer = timeout_at(deadline, answer).await;
                Some(answer.unwrap_or_else(|elapsed| Err(elapsed.into())))
            }
            _ => None,
        };
        let mut lists = self.lists.write().expect("peer repos cache lock poisoned");
        // Unlinked or banned since: storing it would bring the entry back.
        let Some(list) = lists.by_peer.get_mut(&peer) else {
            return;
        };
        list.fetching = false;
        match fetched {
            Some(Ok(repos)) => {
                list.failures = 0;
                list.repos = repos;
            }
            Some(Err(e)) => {
                tracing::warn!(target: "gitquarry_federation::peer_repos", peer = %peer.name, error = %format!("{e:#}"), "couldn't fetch a peer's repos");
                list.failures = list.failures.saturating_add(1);
                list.repos = Vec::new();
            }
            None => {
                tracing::warn!(target: "gitquarry_federation::peer_repos", peer = %peer.name, "too many slow peers: this one's repos wait for a later round");
                return;
            }
        }
        list.fetched = Some(Instant::now());
        lists.version += 1;
    }

    fn version(&self) -> u64 {
        self.lists.read().expect("peer repos cache lock poisoned").version
    }

    fn write_answer(&self, peers: &[ListedPeer]) -> Result<(u64, Bytes)> {
        let lists = self.lists.read().expect("peer repos cache lock poisoned");
        let answer: Vec<PeerRepos> = peers
            .iter()
            .map(|peer| PeerRepos {
                peer_name: &peer.name,
                repos: lists
                    .by_peer
                    .get(peer)
                    .filter(|list| list.is_known())
                    .map_or(&[], |list| &list.repos),
            })
            .collect();
        Ok((lists.version, Bytes::from(serde_json::to_vec(&answer)?)))
    }
}

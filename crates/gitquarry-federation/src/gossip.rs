//! Gossip P2P discovery (`docs/federation-binary-split-concept.md` section
//! 5) — replaces the single-binary predecessor's admin-linked-only,
//! pull-based `PeerCache`/`run_periodic_refresh` with peer-sampling gossip:
//! federation binaries exchange candidate lists directly, and a candidate
//! corroborated by enough already-linked sources for long enough
//! auto-promotes to a real [`crate::entities::Peer`].
//!
//! Two peer concepts, deliberately kept separate: [`crate::entities::Peer`]
//! (linked, browsable/forkable/searchable) vs. [`GossipTable`]'s
//! candidates (unlinked, unverified-until-independently-checked, just a
//! catalog). Nothing here ever makes a candidate browsable/forkable
//! directly — only [`crate::domain::peer::add`] (the same path a manual
//! admin-add uses) does that, called from the auto-link tick once a
//! candidate qualifies.

use crate::backoff::{Backoff, dial_key};
use crate::entities::Peer;
use crate::state::FederationState;
use crate::validate::{
    PeerTransport, instance_key, validate_git_base_url, validate_gossip_candidate, validate_web_base_url,
};
use gitquarry_wire::shutdown::ModuleShutdown;
use gitquarry_wire::without_contents;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::{OnceCell, Semaphore};
use tokio::time::Instant;

/// Past this the oldest-by-`last_seen` entry no linked peer vouches for is
/// dropped first ([`eviction_victim`]), so a flood of anonymous announces
/// can't push corroborated candidates out and reset their age.
const MAX_CANDIDATES: usize = 500;

/// Per linked peer and tick, and per inbound announce, whose sender is
/// anonymous and sizes its list as it likes; also the most this instance relays at once and
/// verifies from one seed's answer.
pub(crate) const MAX_RELAYED_CANDIDATES: usize = 64;

/// Entries one linked peer may vouch for at a time: a peer that lists a
/// different batch every tick would otherwise fill the table with entries
/// eviction spares.
const MAX_ENTRIES_PER_REPORTER: usize = MAX_RELAYED_CANDIDATES;

/// How long an entry stays when nobody reports it any more and it doesn't
/// answer an announce, and how long a linked peer's vouch counts after the
/// last time that peer listed it: an instance that moved, or one that is gone.
const STALE_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// One outbound announce, the round trip plus verifying the answer. Each
/// dial has its own 10 s timeout (`instance_client`), so this is two of
/// them plus slack: a seed that hangs, or answers with candidates that do,
/// costs a tick this much and no more.
const ANNOUNCE_BUDGET: Duration = Duration::from_secs(30);

/// Wait before the first [`retry_seeds`] attempt; each later one waits twice
/// as long as the one before, up to [`SEED_RETRY_MAX_DELAY`].
pub const SEED_RETRY_DELAY: Duration = Duration::from_secs(10);
const SEED_RETRY_MAX_DELAY: Duration = Duration::from_secs(60 * 60);

/// With the delays above, about two and a half hours: past an outage or a
/// restart, without calling a seed that is gone for as long as this runs.
const SEED_RETRY_ATTEMPTS: u32 = 10;

/// Candidates of one announce answer verified at a time. The tick announces
/// to up to 8 peers at once, so this bounds its dials at 8 times this.
const VERIFY_CONCURRENCY: usize = 16;

/// Dials that every inbound announce being answered may hold at once, all of
/// them together. They are anonymous and the rate limit counts per address, so
/// callers from many addresses could otherwise make this instance dial without
/// bound. Twice a full list, so that [`AnnouncedDials::take`] lets a caller
/// that is alone have all of its own checked.
const ANNOUNCED_CONCURRENCY: usize = 2 * MAX_RELAYED_CANDIDATES;

/// Dials the auto-link tick's corroboration makes at once, every linked
/// peer's list fetch and candidate checks together: each linked peer hands
/// it up to [`MAX_RELAYED_CANDIDATES`] candidates, and nothing bounds how
/// many peers are linked.
const CORROBORATE_CONCURRENCY: usize = 32;

/// Of [`CORROBORATE_CONCURRENCY`], the candidate checks one linked peer's
/// list may hold at once, so a peer listing candidates that hang can't take
/// every slot from the others.
const CORROBORATE_PER_PEER: usize = 4;

/// The whole corroboration pass, however many peers are linked. Checks still
/// running then are dropped; the tick auto-links with what was corroborated
/// so far, and the next tick asks again.
const CORROBORATE_BUDGET: Duration = ANNOUNCE_BUDGET;

/// How long [`GossipTable::vouched_for`] serves the linked peers it read:
/// anyone may ask for them, and each read costs the bucket one GET per peer.
const VOUCHED_TTL: Duration = Duration::from_secs(30);

/// One instance's self-description, both in an outbound announce (who
/// *we* are) and inside `known_peers` (who *they've* seen).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GossipCandidateWire {
    pub name: String,
    pub web_base_url: String,
    pub git_base_url: String,
}

#[derive(Debug, Deserialize)]
pub struct AnnounceRequest {
    pub instance: GossipCandidateWire,
    /// Only the first [`MAX_RELAYED_CANDIDATES`] are read.
    #[serde(default, deserialize_with = "crate::capped::first::<_, _, MAX_RELAYED_CANDIDATES>")]
    pub known_peers: Vec<GossipCandidateWire>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct AnnounceResponse {
    /// Only the first [`MAX_RELAYED_CANDIDATES`] are read.
    #[serde(deserialize_with = "crate::capped::first::<_, _, MAX_RELAYED_CANDIDATES>")]
    pub known_peers: Vec<GossipCandidateWire>,
    /// Whether `known_peers` are the peers the answering instance has itself
    /// linked rather than what it merely heard of. Only then do they
    /// corroborate anything. Absent, so `false`, from an instance older than
    /// this field, whose list mixes in whatever anyone announced to it.
    #[serde(default)]
    pub vouched: bool,
    /// Whether the answering instance goes by the name it was asked to
    /// confirm. Absent, so `false`, from an instance older than this field.
    #[serde(default)]
    pub confirmed: bool,
}

#[derive(Debug, Clone)]
struct Candidate {
    /// [`instance_key`] of `web_base_url`.
    instance: String,
    web_base_url: String,
    git_base_url: String,
    first_seen: Instant,
    last_seen: Instant,
    /// Names of peers that reported this candidate, and when each last did — restricted to
    /// currently-*linked* peers at auto-link evaluation time, not at
    /// insertion time (a name's linked status can change after the
    /// report landed).
    reported_by: HashMap<String, Instant>,
}

#[derive(Default)]
pub struct GossipTable {
    inner: RwLock<HashMap<String, Candidate>>,
    /// Held while the peers are read, so a burst of requests reads them once.
    vouched: tokio::sync::Mutex<Option<(Instant, Vec<GossipCandidateWire>)>>,
    /// [`instance_key`] of every peer banned here, as last read: an instance
    /// in it is neither dialed nor kept, whatever name it is announced under.
    banned: RwLock<HashSet<String>>,
    unreachable: Backoff,
    announced: Arc<AnnouncedDials>,
}

/// How many of the [`ANNOUNCED_CONCURRENCY`] dials each caller holds, by the
/// key the rate limit has for it. One that holds none has no entry.
#[derive(Default)]
struct AnnouncedDials(Mutex<HashMap<String, usize>>);

impl AnnouncedDials {
    /// One dial more for `caller`, if it holds fewer than are left free. With
    /// first come, first served, a single address announcing instances that
    /// hang holds them all, and nobody else's announce is ever checked. This
    /// way it gets half, however often it announces, and what each caller may
    /// hold shrinks as more of them take part.
    fn take(self: &Arc<Self>, caller: &str) -> Option<AnnouncedDial> {
        let mut held = self.0.lock().expect("announced dials lock poisoned");
        let free = ANNOUNCED_CONCURRENCY.saturating_sub(held.values().sum());
        if held.get(caller).copied().unwrap_or(0) >= free {
            return None;
        }
        *held.entry(caller.to_string()).or_default() += 1;
        Some(AnnouncedDial {
            dials: Arc::clone(self),
            caller: caller.to_string(),
        })
    }
}

/// The right to one dial an inbound announce causes, until dropped.
struct AnnouncedDial {
    dials: Arc<AnnouncedDials>,
    caller: String,
}

impl Drop for AnnouncedDial {
    fn drop(&mut self) {
        let mut held = self.dials.0.lock().expect("announced dials lock poisoned");
        if let Some(count) = held.get_mut(&self.caller) {
            *count -= 1;
            if *count == 0 {
                held.remove(&self.caller);
            }
        }
    }
}

impl GossipTable {
    /// Upserts one candidate. `reporter` is `None` for a self-announcement
    /// or an entry nobody can be held to, and `Some(name)` only when it came
    /// from the list of peers linked peer `name` has itself linked, fetched by
    /// this instance from the URL it stored for `name` — a name in a request
    /// body proves nothing, nor does an entry `name` only heard of, and every
    /// `Some` counts towards an auto-link. Either way
    /// the caller must have already independently verified this candidate
    /// really answers at `web_base_url` before calling this (see
    /// `web::gossip`'s own doc comment) and goes by `name`: this table never
    /// trusts an unverified entry. A candidate failing [`validate_gossip_candidate`] is
    /// dropped here too, whatever the caller checked.
    ///
    /// The first URLs reported under a name keep it until nobody has reported
    /// them for [`STALE_AFTER`]: a report of other URLs under that name
    /// is dropped, not merged. An entry nobody vouches for holds nothing
    /// against a linked peer's report, and an instance has one such entry at
    /// most, under the last name it confirmed: names are free, so one that
    /// confirms many would otherwise fill the table.
    pub fn report(&self, name: &str, web_base_url: &str, git_base_url: &str, reporter: Option<&str>) {
        if validate_gossip_candidate(name, web_base_url, git_base_url, PeerTransport::AllowInsecure).is_err() {
            return;
        }
        let Some(instance) = instance_key(web_base_url) else {
            return;
        };
        if self.is_banned(web_base_url) {
            return;
        }
        let now = Instant::now();
        let mut map = self.inner.write().expect("gossip table lock poisoned");
        let same_urls = |c: &Candidate| c.web_base_url == web_base_url && c.git_base_url == git_base_url;
        let fresh = match map.get(name) {
            Some(c) if same_urls(c) => false,
            // The name is self-chosen: letting other URLs replace a live entry
            // would hand any announcer the name of an instance others already
            // know, and what this instance relays under it.
            Some(c)
                if now.duration_since(c.last_seen) < STALE_AFTER
                    && (reporter.is_none() || !c.reported_by.is_empty()) =>
            {
                return;
            }
            _ => true,
        };
        if fresh
            && reporter.is_none()
            && map
                .iter()
                .any(|(n, c)| n != name && c.instance == instance && !c.reported_by.is_empty())
        {
            return;
        }
        let credit = reporter.filter(|r| {
            let already = !fresh && map.get(name).is_some_and(|c| c.reported_by.contains_key(*r));
            already || map.values().filter(|c| c.reported_by.contains_key(*r)).count() < MAX_ENTRIES_PER_REPORTER
        });
        if fresh && reporter.is_some() && credit.is_none() {
            return;
        }
        map.retain(|n, c| n == name || c.instance != instance || !c.reported_by.is_empty());
        if fresh {
            map.insert(
                name.to_string(),
                Candidate {
                    instance,
                    web_base_url: web_base_url.to_string(),
                    git_base_url: git_base_url.to_string(),
                    first_seen: now,
                    last_seen: now,
                    reported_by: HashMap::new(),
                },
            );
        }
        if let Some(entry) = map.get_mut(name) {
            entry.last_seen = now;
            if let Some(reporter) = credit {
                entry.reported_by.insert(reporter.to_string(), now);
            }
        }
        if map.len() > MAX_CANDIDATES
            && let Some(victim) = eviction_victim(&map)
        {
            map.remove(&victim);
        }
    }

    /// Holds every entry named like a peer stored here to that peer: its own
    /// URLs replace whatever gossip reported under the name, and the entry of
    /// a banned peer, or of a name known here only from a sister's ban, goes, as
    /// does one whose stored URLs fail today's rules: an old link may hold
    /// credentials in them, and what is here is relayed. So does any other
    /// entry at a banned address, which is refused from then on. Whatever this instance linked or banned under a name is what it
    /// relays for that name, whoever announced it first.
    pub fn align_with_peers(&self, peers: &[Peer]) {
        let banned = banned_instances(peers);
        self.banned
            .write()
            .expect("gossip bans lock poisoned")
            .clone_from(&banned);
        let mut map = self.inner.write().expect("gossip table lock poisoned");
        for peer in peers {
            let relayable = validate_web_base_url(&peer.web_base_url, PeerTransport::AllowInsecure)
                .and_then(|()| validate_git_base_url(&peer.git_base_url, PeerTransport::AllowInsecure));
            if peer.banned || relayable.is_err() {
                map.remove(&peer.name);
                continue;
            }
            let Some(entry) = map.get_mut(&peer.name) else {
                continue;
            };
            if entry.web_base_url != peer.web_base_url || entry.git_base_url != peer.git_base_url {
                entry.instance = instance_key(&peer.web_base_url).unwrap_or_default();
                entry.web_base_url.clone_from(&peer.web_base_url);
                entry.git_base_url.clone_from(&peer.git_base_url);
                entry.first_seen = Instant::now();
                entry.reported_by.clear();
            }
        }
        map.retain(|_, c| !banned.contains(&c.instance));
    }

    fn is_banned(&self, web_base_url: &str) -> bool {
        instance_key(web_base_url).is_some_and(|instance| {
            self.banned
                .read()
                .expect("gossip bans lock poisoned")
                .contains(&instance)
        })
    }

    /// Drops what is out of date: a vouch the linked peer hasn't repeated and
    /// an entry nobody has reported for [`STALE_AFTER`], and one that stopped
    /// answering, sooner when no linked peer vouches for it.
    pub fn expire(&self) {
        let now = Instant::now();
        self.inner.write().expect("gossip table lock poisoned").retain(|_, c| {
            c.reported_by
                .retain(|_, vouched| now.duration_since(*vouched) < STALE_AFTER);
            now.duration_since(c.last_seen) < STALE_AFTER
                && !(c.reported_by.is_empty() && self.unreachable.is_gone(&c.web_base_url))
        });
        self.unreachable.expire();
    }

    /// Whether an instance answers at `web_base_url`, dialed unless it failed
    /// lately ([`Backoff`]).
    async fn answers(&self, web_base_url: &str, transport: PeerTransport) -> bool {
        if self.unreachable.is_waiting(web_base_url) {
            return false;
        }
        let answers = crate::instance_client::verify_instance(web_base_url, transport)
            .await
            .is_ok();
        if answers {
            self.unreachable.reached(web_base_url);
        } else {
            self.unreachable.failed(web_base_url);
        }
        answers
    }

    /// Whether the instance at `web_base_url` says it is `name` there, dialed
    /// unless it failed lately. A "no" is an answer, not a failure: anyone can
    /// announce a live instance under a wrong name, and must not get it left
    /// alone for that.
    async fn confirms(&self, name: &str, web_base_url: &str, transport: PeerTransport) -> bool {
        if self.unreachable.is_waiting(web_base_url) {
            return false;
        }
        match crate::instance_client::confirm_name(web_base_url, name, transport).await {
            Ok(confirmed) => {
                self.unreachable.reached(web_base_url);
                confirmed
            }
            Err(e) => {
                tracing::debug!(target: "gitquarry_federation::gossip", name, web_base_url, error = %format!("{e:#}"), "gossip candidate didn't answer");
                self.unreachable.failed(web_base_url);
                false
            }
        }
    }

    /// An announce to `web_base_url` went through: as good as a report of it.
    fn announced_to(&self, web_base_url: &str) {
        self.unreachable.reached(web_base_url);
        let mut map = self.inner.write().expect("gossip table lock poisoned");
        for entry in map.values_mut().filter(|c| c.web_base_url == web_base_url) {
            entry.last_seen = Instant::now();
        }
    }

    /// The peers this instance vouches for: a bounded random sample of those
    /// it has linked and not banned, never anything it only heard of, since
    /// what one anonymous announce put in every table would otherwise come
    /// back as every instance's word. At most [`VOUCHED_TTL`] old. A peer
    /// gossip refuses (its git service on another host) is left out.
    ///
    /// # Errors
    ///
    /// When the peers can't be read.
    pub async fn vouched_for(
        &self,
        backend: &dyn s3db::Backend,
        cipher: &s3db::Cipher,
        transport: PeerTransport,
    ) -> anyhow::Result<Vec<GossipCandidateWire>> {
        let linked = self.read_peers(backend, cipher, transport).await?;
        Ok(random_sample(linked, MAX_RELAYED_CANDIDATES))
    }

    /// Brings the bans this table holds announces to up to date with the
    /// bucket, at most [`VOUCHED_TTL`] old. Before anything is announced or
    /// taken in: until the peers are read once, the table knows of no ban.
    ///
    /// # Errors
    ///
    /// When the peers can't be read.
    pub async fn refresh_bans(
        &self,
        backend: &dyn s3db::Backend,
        cipher: &s3db::Cipher,
        transport: PeerTransport,
    ) -> anyhow::Result<()> {
        self.read_peers(backend, cipher, transport).await.map(drop)
    }

    /// Makes the next [`Self::vouched_for`] or [`Self::refresh_bans`] read the
    /// peers again. A read under way is waited for, since it may have started
    /// before the change this is called for.
    pub async fn forget_peers(&self) {
        *self.vouched.lock().await = None;
    }

    /// All of [`Self::vouched_for`], with the table aligned to the peers
    /// whenever they are read anew.
    async fn read_peers(
        &self,
        backend: &dyn s3db::Backend,
        cipher: &s3db::Cipher,
        transport: PeerTransport,
    ) -> anyhow::Result<Vec<GossipCandidateWire>> {
        let mut cached = self.vouched.lock().await;
        if let Some((read, linked)) = cached.as_ref()
            && read.elapsed() < VOUCHED_TTL
        {
            return Ok(linked.clone());
        }
        let peers = crate::access::list_all_peers(backend, cipher).await?;
        self.align_with_peers(&peers);
        let linked: Vec<_> = peers
            .into_iter()
            .filter(|p| {
                !p.banned
                    && !self.is_banned(&p.web_base_url)
                    && validate_gossip_candidate(&p.name, &p.web_base_url, &p.git_base_url, transport).is_ok()
            })
            .map(|p| GossipCandidateWire {
                name: p.name,
                web_base_url: p.web_base_url,
                git_base_url: p.git_base_url,
            })
            .collect();
        *cached = Some((Instant::now(), linked.clone()));
        Ok(linked)
    }

    /// A bounded random sample of the table — what this instance answers an
    /// announce with, so another instance is never handed the whole table at
    /// once. Discovery only: it vouches for none of it.
    pub fn relay(&self) -> Vec<GossipCandidateWire> {
        self.sample(MAX_RELAYED_CANDIDATES)
    }

    /// Every candidate currently known. What leaves this instance is
    /// [`Self::relay`], never the whole table.
    pub fn snapshot(&self) -> Vec<GossipCandidateWire> {
        self.inner
            .read()
            .expect("gossip table lock poisoned")
            .iter()
            .map(|(name, c)| GossipCandidateWire {
                name: name.clone(),
                web_base_url: c.web_base_url.clone(),
                git_base_url: c.git_base_url.clone(),
            })
            .collect()
    }

    /// A random-order sample of up to `n` known candidates — what each
    /// gossip tick re-announces against, so discovery propagates
    /// transitively instead of staying pinned to the original seeds. One that
    /// failed lately is neither dialed nor passed on until its wait is over.
    pub fn sample(&self, n: usize) -> Vec<GossipCandidateWire> {
        let mut known = self.snapshot();
        known.retain(|c| !self.unreachable.is_waiting(&c.web_base_url));
        random_sample(known, n)
    }

    /// Not-yet-linked candidates whose corroboration already clears both
    /// bars — `reported_by` restricted to names that are *currently*
    /// linked by hand and unbanned in `peers`, evaluated now rather than cached,
    /// since a source's own linked status can change after it reported.
    /// Both conditions required: source-count alone is spammable in a
    /// burst from freshly-created sock-puppet "peers", age alone is
    /// satisfied by a single slow-dripping source.
    ///
    /// Sources and candidates are told apart by [`instance_key`], never by
    /// name: a peer linked under two names is one source, no instance is a
    /// source for itself, and one stored in `peers` under any name, banned
    /// included, is not offered again under another. A `min_sources` of 0
    /// counts as 1, or an anonymous announce would be enough.
    pub fn auto_link_candidates(
        &self,
        min_sources: u32,
        min_age_secs: u64,
        peers: &[Peer],
    ) -> Vec<GossipCandidateWire> {
        let now = Instant::now();
        let names: HashSet<&str> = peers.iter().map(|p| p.name.as_str()).collect();
        let banned = banned_instances(peers);
        let instances: HashSet<String> = peers.iter().filter_map(Peer::instance).collect();
        let sources: HashMap<&str, String> = peers
            .iter()
            .filter(|p| is_source(p))
            .filter_map(|p| Some((p.name.as_str(), instance_key(&p.web_base_url)?)))
            .filter(|(_, instance)| !banned.contains(instance))
            .collect();
        let map = self.inner.read().expect("gossip table lock poisoned");
        let mut qualified: Vec<_> = map
            .iter()
            .filter(|(name, c)| {
                let vouching: HashSet<&String> = c
                    .reported_by
                    .keys()
                    .filter_map(|r| sources.get(r.as_str()))
                    .filter(|source| **source != c.instance)
                    .collect();
                !names.contains(name.as_str())
                    && !instances.contains(&c.instance)
                    && vouching.len() >= min_sources.max(1) as usize
                    && now.duration_since(c.first_seen) >= Duration::from_secs(min_age_secs)
            })
            .collect();
        // One instance vouched for under two names is linked once, under the same one every time.
        qualified.sort_by(|a, b| (&a.1.instance, a.0).cmp(&(&b.1.instance, b.0)));
        qualified.dedup_by(|a, b| a.1.instance == b.1.instance);
        qualified
            .into_iter()
            .map(|(name, c)| GossipCandidateWire {
                name: name.clone(),
                web_base_url: c.web_base_url.clone(),
                git_base_url: c.git_base_url.clone(),
            })
            .collect()
    }
}

/// Fisher-Yates, `rand::random` per swap — no need to pull in a whole
/// `rand::seq` shuffle for an at-most-500-element list.
fn random_sample(mut all: Vec<GossipCandidateWire>, n: usize) -> Vec<GossipCandidateWire> {
    for i in (1..all.len()).rev() {
        let j = (rand::random::<u64>() as usize) % (i + 1);
        all.swap(i, j);
    }
    all.truncate(n);
    all
}

fn banned_instances(peers: &[Peer]) -> HashSet<String> {
    crate::access::instance_bans(peers)
        .map(|(instance, _)| instance)
        .collect()
}

fn eviction_victim(map: &HashMap<String, Candidate>) -> Option<String> {
    map.iter()
        .min_by_key(|(_, c)| (!c.reported_by.is_empty(), c.last_seen))
        .map(|(name, _)| name.clone())
}

/// Where the candidates of one [`Checks`] are listed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListedIn<'a> {
    /// `caller`'s announce to this one. Its dials count towards
    /// [`ANNOUNCED_CONCURRENCY`], and a candidate past `caller`'s share of
    /// that is skipped, not queued: whoever announced it does so again on its
    /// next tick, and a queue would grow with the flood that filled them.
    Announce { caller: &'a str },
    /// The answer to an announce this instance made.
    Answer,
    /// What the linked peers list, which the auto-link tick fetches.
    LinkedPeers,
}

impl ListedIn<'_> {
    /// Dials at once from one [`Checks`].
    const fn concurrency(self) -> usize {
        match self {
            // The whole list: the caller gives up on its announce after 10 s,
            // the time one candidate that hangs takes.
            Self::Announce { .. } => MAX_RELAYED_CANDIDATES,
            Self::Answer => VERIFY_CONCURRENCY,
            Self::LinkedPeers => CORROBORATE_CONCURRENCY,
        }
    }
}

/// Candidates checked together, each dialed once however many lists it is on.
struct Checks {
    gossip: Arc<GossipTable>,
    transport: PeerTransport,
    /// One per dial in flight.
    permits: Semaphore,
    /// Whether each candidate confirmed its name, by that name and [`dial_key`]
    /// on a line each: neither can hold a line break once validated.
    confirmed: Mutex<HashMap<String, Arc<OnceCell<bool>>>>,
}

impl Checks {
    fn new(gossip: Arc<GossipTable>, listed_in: ListedIn<'_>, transport: PeerTransport) -> Self {
        Self {
            gossip,
            transport,
            permits: Semaphore::new(listed_in.concurrency()),
            confirmed: Mutex::default(),
        }
    }

    /// Whether `candidate` may be dialed at all. Both its URLs are validated as
    /// an admin-supplied peer's are, plus the same-host rule an auto-link
    /// applies: a gossiped candidate is another instance's claim.
    fn may_dial(&self, candidate: &GossipCandidateWire) -> bool {
        let GossipCandidateWire {
            name,
            web_base_url,
            git_base_url,
        } = candidate;
        validate_gossip_candidate(name, web_base_url, git_base_url, self.transport).is_ok()
            && !self.gossip.is_banned(web_base_url)
    }

    /// Asks the instance at `candidate`'s own URL whether it goes by that name
    /// before ever letting it into the table: whoever announces it could name
    /// it anything, and take another instance's name (CWE-290). One that
    /// doesn't confirm it (unreachable, not a real gitquarry instance, known
    /// by another name, or too old to be asked) is silently dropped, never
    /// stored as a hint to try again later (the announcer, or another peer,
    /// will just re-offer it on a future tick if it's real). Nothing is dialed
    /// that fails [`Self::may_dial`].
    async fn verify_and_report(&self, candidate: &GossipCandidateWire, reporter: Option<&str>) {
        if !self.may_dial(candidate) {
            return;
        }
        let GossipCandidateWire {
            name,
            web_base_url,
            git_base_url,
        } = candidate;
        let confirmed = Arc::clone(
            self.confirmed
                .lock()
                .expect("gossip checks lock poisoned")
                .entry(format!("{name}\n{}", dial_key(web_base_url)))
                .or_default(),
        );
        if *confirmed
            .get_or_init(|| async {
                let Ok(_permit) = self.permits.acquire().await else {
                    return false;
                };
                self.gossip.confirms(name, web_base_url, self.transport).await
            })
            .await
        {
            self.gossip.report(name, web_base_url, git_base_url, reporter);
        }
    }
}

/// What of another instance's list is looked at: its first
/// [`MAX_RELAYED_CANDIDATES`], and each instance only once, or a list of
/// made-up names and paths on one host would aim that many dials at it.
fn bounded(mut candidates: Vec<GossipCandidateWire>) -> Vec<GossipCandidateWire> {
    candidates.truncate(MAX_RELAYED_CANDIDATES);
    let mut seen = HashSet::new();
    candidates.retain(|c| instance_key(&c.web_base_url).is_some_and(|instance| seen.insert(instance)));
    candidates
}

/// Checks what an announce or its answer listed and keeps what answers,
/// vouched for by nobody: whoever sent the list can't be held to it.
pub(crate) async fn ingest(
    gossip: &Arc<GossipTable>,
    candidates: Vec<GossipCandidateWire>,
    listed_in: ListedIn<'_>,
    transport: PeerTransport,
) {
    let checks = Arc::new(Checks::new(Arc::clone(gossip), listed_in, transport));
    let mut set = tokio::task::JoinSet::new();
    for candidate in bounded(candidates) {
        // Before a dial is taken for it, so that a list from an instance with
        // other rules doesn't spend its share on what is dropped anyway.
        if !checks.may_dial(&candidate) {
            continue;
        }
        // Here and not in the task, which may run in any order: the announcer
        // comes first in its own list, and is what a small share should go to.
        let dial = match listed_in {
            ListedIn::Answer | ListedIn::LinkedPeers => None,
            ListedIn::Announce { caller } => {
                let Some(dial) = gossip.announced.take(caller) else {
                    tracing::debug!(target: "gitquarry_federation::gossip", name = %candidate.name, "skipped an announced candidate: too many are being checked");
                    continue;
                };
                Some(dial)
            }
        };
        let checks = Arc::clone(&checks);
        set.spawn(async move {
            let _dial = dial;
            checks.verify_and_report(&candidate, None).await;
        });
    }
    while set.join_next().await.is_some() {}
}

/// Whether `peer`'s word counts towards an auto-link: only one an admin linked.
/// Were an auto-linked peer's enough, a few bad links would vouch for the next
/// ones with nobody here having chosen any of them.
fn is_source(peer: &Peer) -> bool {
    !peer.banned && !peer.auto_linked
}

/// What this instance already knows of its linked peers and, by
/// [`instance_key`], of the instances they list.
struct Known {
    /// Names of the peers [`is_source`] holds for.
    sources: HashSet<String>,
    linked: HashSet<String>,
    /// Banned here, or this instance itself: neither dialed nor kept.
    ignored: HashSet<String>,
}

/// Pulls the peers `peer` has linked from the URL this instance stored when it
/// linked it, and credits each verified entry to `peer` — the only way a
/// candidate gains a reporter, since an inbound announce can't prove who
/// sent it. A list `peer` doesn't mark as its own linked peers (an older
/// version's), or from a peer that isn't a source, is only discovery and
/// credits nobody; neither does an entry already linked here, which would use
/// up what `peer` may vouch for. Capped like an inbound announce: a linked peer
/// is trusted to vouch, not to make this instance dial an unbounded list.
/// `checks` is the whole tick's, so what several peers list is dialed once;
/// waiting for a dial another peer's list started takes only one of this
/// peer's own slots.
async fn corroborate_from(checks: Arc<Checks>, peer_name: String, web_base_url: String, known: Arc<Known>) {
    let fetched = {
        let Ok(_permit) = checks.permits.acquire().await else {
            return;
        };
        crate::instance_client::fetch_gossip_peers(&web_base_url, checks.transport).await
    };
    let AnnounceResponse {
        known_peers: candidates,
        vouched,
        ..
    } = match fetched {
        Ok(answer) => answer,
        Err(e) => {
            tracing::warn!(target: "gitquarry_federation::gossip", peer = %peer_name, error = %format!("{e:#}"), "couldn't fetch a linked peer's gossip list");
            return;
        }
    };
    let own = Arc::new(Semaphore::new(CORROBORATE_PER_PEER));
    let mut set = tokio::task::JoinSet::new();
    for candidate in bounded(candidates) {
        let Some(instance) = instance_key(&candidate.web_base_url) else {
            continue;
        };
        if known.ignored.contains(&instance) {
            continue;
        }
        let reporter = (vouched && known.sources.contains(&peer_name) && !known.linked.contains(&instance))
            .then(|| peer_name.clone());
        let (checks, own) = (Arc::clone(&checks), Arc::clone(&own));
        set.spawn(async move {
            let Ok(_own) = own.acquire_owned().await else {
                return;
            };
            checks.verify_and_report(&candidate, reporter.as_deref()).await;
        });
    }
    while set.join_next().await.is_some() {}
}

/// One join/bootstrap round against `seed_url` (section 5 step 1) — POSTs
/// `self_info` plus a sample of what's already known, merges back whatever
/// the seed answers with (each entry independently re-verified first, same
/// as `web::gossip::handler_announce` does for an inbound announce,
/// including its URL validation and its cap: the seed's answer is another
/// instance's claim, so an `http://` candidate is dropped here unless
/// `transport` allows it, and the seed can't size the work it causes here).
/// Takes at most [`ANNOUNCE_BUDGET`]; verifications still running then are
/// dropped. `false` when the seed didn't take the announce.
async fn announce_once(
    gossip: &Arc<GossipTable>,
    seed_url: &str,
    self_info: &GossipCandidateWire,
    transport: PeerTransport,
) -> bool {
    let round = announce_and_verify(gossip, seed_url, self_info, transport);
    if let Ok(taken) = tokio::time::timeout(ANNOUNCE_BUDGET, round).await {
        return taken;
    }
    tracing::warn!(target: "gitquarry_federation::gossip", seed_url, budget_secs = ANNOUNCE_BUDGET.as_secs(), "gossip announce ran out of time");
    // The announce itself times out well before the budget, so what ran out
    // was the time to check the answer.
    true
}

async fn announce_and_verify(
    gossip: &Arc<GossipTable>,
    seed_url: &str,
    self_info: &GossipCandidateWire,
    transport: PeerTransport,
) -> bool {
    if gossip.is_banned(seed_url) {
        // Left alone on purpose, so not one to retry.
        return true;
    }
    let sample = gossip.sample(32);
    let mut candidates = match crate::instance_client::announce(seed_url, self_info, &sample, transport).await {
        Ok(resp) => {
            gossip.announced_to(seed_url);
            resp.known_peers
        }
        Err(e) => {
            // Not proof that it is gone: an instance may be up and refuse the
            // announce, or take too long checking what it was told.
            gossip.answers(seed_url, transport).await;
            tracing::warn!(target: "gitquarry_federation::gossip", seed_url, error = %format!("{e:#}"), "gossip announce failed");
            return false;
        }
    };
    candidates.retain(|candidate| candidate.name != self_info.name);
    ingest(gossip, candidates, ListedIn::Answer, transport).await;
    true
}

/// Runs [`announce_once`] against every configured seed, once, at startup
/// — section 5 step 1. Best-effort per seed: one unreachable seed must
/// never stop the others. Each seed takes at most [`ANNOUNCE_BUDGET`], but
/// the caller still runs this off the startup path, since the seeds are
/// other instances and the listener must not wait on them. Returns the seeds
/// that didn't take the announce, for [`retry_seeds`].
pub async fn bootstrap_seeds(
    gossip: &Arc<GossipTable>,
    seed_peers: &[String],
    self_info: &GossipCandidateWire,
    transport: PeerTransport,
) -> Vec<String> {
    let mut failed = Vec::new();
    for seed in seed_peers {
        if !announce_once(gossip, seed, self_info, transport).await {
            failed.push(seed.clone());
        }
    }
    failed
}

/// Announces again to the `seeds` that failed at startup, waiting
/// `first_delay` and then twice as long each time, until all took it or
/// [`SEED_RETRY_ATTEMPTS`] are spent. Nothing else would: a tick only
/// announces to what is in the table, which a seed never contacted isn't.
/// A drain drops it at any point, since it only fills the in-memory table.
pub async fn retry_seeds(
    shutdown: gitquarry_wire::shutdown::ModuleShutdown,
    state: Arc<crate::state::FederationState>,
    seeds: Vec<String>,
    first_delay: Duration,
) {
    tokio::select! {
        () = shutdown.draining() => {}
        () = retry_until_spent(&state, seeds, first_delay) => {}
    }
}

async fn retry_until_spent(state: &crate::state::FederationState, mut seeds: Vec<String>, first_delay: Duration) {
    let Some(self_info) = &state.self_announce else {
        return;
    };
    let mut delay = first_delay;
    for _ in 0..SEED_RETRY_ATTEMPTS {
        if seeds.is_empty() {
            return;
        }
        tokio::time::sleep(delay).await;
        if knows_bans(state).await {
            seeds = bootstrap_seeds(&state.gossip, &seeds, self_info, state.peer_transport).await;
        }
        delay = (delay * 2).min(SEED_RETRY_MAX_DELAY);
    }
    for seed_url in &seeds {
        tracing::warn!(target: "gitquarry_federation::gossip", seed_url, attempts = SEED_RETRY_ATTEMPTS, "gave up on a seed until the next restart");
    }
}

/// Brings the bans up to date before this instance announces itself: the last
/// tick may be long ago, and a peer banned since must not hear from it. `false`
/// if they can't be read, when nothing is to be announced.
async fn knows_bans(state: &FederationState) -> bool {
    let read = state
        .gossip
        .refresh_bans(state.backend.as_ref(), &state.cipher, state.peer_transport)
        .await;
    if let Err(e) = &read {
        tracing::warn!(target: "gitquarry_federation::gossip", error = %without_contents(e), "couldn't read the bans, so nothing is announced for now");
    }
    read.is_ok()
}

/// Collects corroboration by pulling every non-banned linked peer's own
/// linked peers (at most [`CORROBORATE_CONCURRENCY`] dials at once, for at
/// most [`CORROBORATE_BUDGET`]), then checks every not-yet-linked candidate against the
/// auto-link threshold and promotes qualifying ones via the same
/// [`crate::domain::peer::add`] path a manual admin-add uses — section 5
/// step 5. A promotion failure (the candidate went down between
/// corroboration and promotion, a name collision, ...) is logged and
/// skipped, never fatal to the tick. Promotes nothing on an instance that
/// doesn't know its own URL ([`FederationState::self_announce`]).
///
/// Ends early once `shutdown` drains: every dial is dropped, since what it
/// would find is only in memory, but the write that links a peer is always
/// waited for.
pub async fn run_auto_link_tick(
    shutdown: &ModuleShutdown,
    state: &FederationState,
    min_sources: u32,
    min_age_secs: u64,
) {
    let (backend, cipher) = (state.backend.as_ref(), state.cipher.as_ref());
    let (gossip, transport) = (&state.gossip, state.peer_transport);
    let peers = match crate::access::list_all_peers(backend, cipher).await {
        Ok(peers) => peers,
        Err(e) => {
            tracing::warn!(target: "gitquarry_federation::gossip", error = %without_contents(&e), "auto-link tick couldn't list current peers");
            return;
        }
    };
    let own = state
        .self_announce
        .as_ref()
        .and_then(|own| instance_key(&own.web_base_url));
    let banned = banned_instances(&peers);
    let open = crate::access::open_in(&peers);
    let known = Arc::new(Known {
        sources: peers.iter().filter(|p| is_source(p)).map(|p| p.name.clone()).collect(),
        linked: peers
            .iter()
            .filter(|p| !p.banned)
            .filter_map(|p| instance_key(&p.web_base_url))
            .collect(),
        ignored: banned.iter().cloned().chain(own.clone()).collect(),
    });
    let checks = Arc::new(Checks::new(Arc::clone(gossip), ListedIn::LinkedPeers, transport));
    let mut set = tokio::task::JoinSet::new();
    for peer in peers.iter().filter(|p| open(p)) {
        set.spawn(corroborate_from(
            Arc::clone(&checks),
            peer.name.clone(),
            peer.web_base_url.clone(),
            Arc::clone(&known),
        ));
    }
    let corroboration = async { while set.join_next().await.is_some() {} };
    let in_time = tokio::select! {
        () = shutdown.draining() => return,
        done = tokio::time::timeout(CORROBORATE_BUDGET, corroboration) => done.is_ok(),
    };
    if !in_time {
        tracing::warn!(target: "gitquarry_federation::gossip", budget_secs = CORROBORATE_BUDGET.as_secs(), "gossip corroboration ran out of time; the checks left are dropped");
    }
    // Dropping the set aborts what is still running, nested checks included.
    drop(set);
    gossip.align_with_peers(&peers);
    // After the lists were asked for, so an interval longer than the expiry
    // doesn't drop what this very tick would have renewed.
    gossip.expire();
    // The instances that linked this one list it among their peers, so without
    // its own URL to tell it apart this instance would end up linking itself.
    let Some(own) = own else {
        return;
    };
    for candidate in gossip.auto_link_candidates(min_sources, min_age_secs, &peers) {
        if instance_key(&candidate.web_base_url).as_ref() == Some(&own) {
            continue;
        }
        let GossipCandidateWire {
            name,
            web_base_url,
            git_base_url,
        } = &candidate;
        let level = crate::entities::PeerAccessLevel::BrowseOnly;
        let checked = tokio::select! {
            () = shutdown.draining() => return,
            checked = crate::domain::peer::check_new(backend, cipher, name, web_base_url, git_base_url, level, true, transport) => checked,
        };
        let linked = match checked {
            Ok(peer) => peer.store(backend, cipher).await,
            Err(e) => Err(e),
        };
        match linked {
            Ok(Some(_)) => {
                tracing::info!(
                    target: "gitquarry_federation::gossip",
                    peer = %candidate.name,
                    min_sources,
                    min_age_secs,
                    "auto-linked after gossip corroboration"
                );
            }
            Ok(None) => {} // Name collision with an already-linked peer added concurrently — fine, skip.
            Err(e) => tracing::warn!(
                target: "gitquarry_federation::gossip",
                peer = %candidate.name,
                error = %without_contents(&e),
                "auto-link failed"
            ),
        }
    }
}

/// Runs [`announce_once`] against a fresh random sample every
/// `interval_secs`, then [`run_auto_link_tick`] — section 5 steps 3 and 5,
/// on the same tick (the doc's own "el refresh de lista de repos... pasa a
/// correr en el mismo tick de gossip" reasoning: one timer, not several
/// independently-drifting ones). A drain drops the announces in flight: they
/// only fill the in-memory table.
pub async fn run_periodic_tick(
    shutdown: ModuleShutdown,
    state: Arc<FederationState>,
    interval_secs: u64,
    auto_link_min_sources: u32,
    auto_link_min_age_secs: u64,
) {
    let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs.max(1)));
    while shutdown.next_tick(&mut ticker).await {
        if let Some(self_info) = &state.self_announce
            && knows_bans(&state).await
        {
            // At once, so the tick waits one `ANNOUNCE_BUDGET` rather than one per peer sampled.
            let mut set = tokio::task::JoinSet::new();
            for peer in state.gossip.sample(8) {
                let gossip = Arc::clone(&state.gossip);
                let self_info = self_info.clone();
                let transport = state.peer_transport;
                set.spawn(async move { announce_once(&gossip, &peer.web_base_url, &self_info, transport).await });
            }
            tokio::select! {
                () = shutdown.draining() => return,
                () = async { while set.join_next().await.is_some() {} } => {}
            }
        }
        run_auto_link_tick(&shutdown, &state, auto_link_min_sources, auto_link_min_age_secs).await;
    }
}

//! Federation layer 4's live MR-proxy tab on a `/_remote/<peer>/<repo>`
//! view (`docs/federation-concept.md`'s "Capa 4") — list/detail only,
//! always a live call straight to the peer's own public `/_api/pulls*`
//! JSON API, never cached (MR access is per-viewer, caching it would mix
//! viewers' results). The *write* side (`/_remote_pulls/*`) is
//! `gitquarry-federation`'s job now, proxied from core — see
//! `gitquarry-federation::web::remote_pulls`'s own doc comment on why the
//! read/write split falls exactly there: this half needs no peer-link
//! state at all, just the viewer's own credential secret (fetched via
//! `federation_client::lookup_credential`), so it never needed to move.
//!
//! No diff/commit-list here, unlike the local merge-request view
//! (`crate::webui::repo::merges::render_merge_detail`) — that needs the
//! peer's actual git objects synced locally first (federation layer 2's
//! mirror, a separate concern this tab doesn't take on); this is metadata
//! and comments only.

use crate::webui::PreEscaped;
use crate::webui::markdown::PeerMarkdown;
use crate::webui::repo::components::unreadable_notice;
use crate::webui::{AppError, csrf_field, repo_link};
use anyhow::{Context, Result, bail};
use axum::http::HeaderMap;
use gitquarry_core::auth::entities::User;
use gitquarry_core::peer_guard::CheckedPeerUrl;
use gitquarry_core::storage::merge_requests::MergeRequestMeta;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::remote_pulls as remote_pulls_t;
use gitquarry_i18n::web::repo::log as log_t;
use gitquarry_i18n::web::repo::merges as pulls_t;
use gitquarry_wire::{
    MrComment, MrDetail, MrList, MrReview, MrStatus, ReviewVerdict, next_before_in, omitted_in, unreadable_in,
};
use maud::html;
use serde::Deserialize;
use serde::de::{Deserializer, IgnoredAny, SeqAccess, Visitor};
use std::collections::{HashMap, VecDeque};
use std::marker::PhantomData;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Redirects are never followed, same as `gitquarry-federation::instance_client`:
/// a `Location` is an address [`gitquarry_core::peer_guard::check`] never saw, and reqwest
/// keeps the viewer's peer credential (`Authorization`) across a redirect
/// that changes only the scheme. No proxy either, since a proxy would
/// resolve the peer's name again past the pin.
fn http_client(peer: &CheckedPeerUrl) -> Result<reqwest::Client> {
    peer.pin(reqwest::Client::builder())
        .timeout(REQUEST_TIMEOUT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("building the remote-pulls HTTP client")
}

/// How long one peer call's outcome, failure included, answers every view of
/// the same page: the tab calls the peer on each visit, and a logged-in
/// account could otherwise turn this server into a request generator.
const LIST_TTL: Duration = Duration::from_secs(15);
/// Shorter than [`LIST_TTL`] because a viewer who has just commented expects
/// the comment on the page they land on, and nothing here learns of it.
const DETAIL_TTL: Duration = Duration::from_secs(3);
/// Few, because each outcome can reach [`MAX_PEER_BYTES`].
const CACHE_ENTRIES: usize = 32;

/// Largest answer read from a peer, the same as `gitquarry-federation` reads
/// of any. One of this version sends some 2 MiB at most, of a list as of the
/// threads of a merge request; an earlier one sends them whole.
const MAX_PEER_BYTES: usize = 8 * 1024 * 1024;

/// Outcomes keyed by peer address, repo and credential, so two viewers whose
/// credentials the peer treats differently never see each other's answer.
/// The map sits in the process: it holds no state worth sharing or keeping.
/// `None` is a failed call.
type Outcome<T> = Option<Arc<T>>;

struct PeerCallCache<T> {
    ttl: Duration,
    entries: Mutex<HashMap<String, (Instant, Outcome<T>)>>,
}

impl<T> PeerCallCache<T> {
    fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// `Some(None)` is a recent failure.
    fn get(&self, key: &str) -> Option<Outcome<T>> {
        let map = self.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        map.get(key)
            .filter(|(at, _)| at.elapsed() < self.ttl)
            .map(|(_, outcome)| outcome.clone())
    }

    fn put(&self, key: String, outcome: Outcome<T>) {
        let mut map = self.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // Each may hold megabytes of a peer's choosing, so none outlives its
        // use until the map fills up.
        map.retain(|_, (at, _)| at.elapsed() < self.ttl);
        if map.len() >= CACHE_ENTRIES && !map.contains_key(&key) {
            // Only the oldest: emptying the map would send every reader of every
            // peer back to it whenever one account visits enough repos.
            let oldest = map.iter().min_by_key(|(_, (at, _))| *at).map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                map.remove(&oldest);
            }
        }
        map.insert(key, (Instant::now(), outcome));
    }

    /// The cached outcome for `key`, or what `call` makes of the peer, which is
    /// logged on failure and shown to the viewer as a fixed sentence only.
    async fn through(
        &self,
        key: String,
        what: &'static str,
        locale: Locale,
        call: impl Future<Output = Result<T>>,
    ) -> Result<Arc<T>, AppError> {
        let outcome = match self.get(&key) {
            Some(outcome) => outcome,
            None => {
                let outcome = match call.await {
                    Ok(value) => Some(Arc::new(value)),
                    Err(error) => {
                        tracing::warn!(target: "gitquarry_webui::remote_pulls", what, error = %format!("{error:#}"), "peer call failed");
                        None
                    }
                };
                self.put(key, outcome.clone());
                outcome
            }
        };
        outcome.ok_or_else(|| AppError::bad_request(anyhow::anyhow!("{}", remote_pulls_t::peer_unavailable(locale))))
    }
}

static LIST_CACHE: LazyLock<PeerCallCache<PeerList>> = LazyLock::new(|| PeerCallCache::new(LIST_TTL));
static DETAIL_CACHE: LazyLock<PeerCallCache<MrDetail>> = LazyLock::new(|| PeerCallCache::new(DETAIL_TTL));

async fn fetch_remote_pull_requests(
    peer: &CheckedPeerUrl,
    repo_name: &str,
    before: Option<u64>,
    credential_secret: Option<&str>,
) -> Result<PeerList> {
    let client = http_client(peer)?;
    let url = format!("{}/_api/pulls", peer.url().trim_end_matches('/'));
    let mut req = client.get(&url).query(&[("repo", repo_name)]);
    if let Some(before) = before {
        req = req.query(&[("before", before)]);
    }
    if let Some(secret) = credential_secret {
        req = req.bearer_auth(secret);
    }
    let resp = req.send().await.with_context(|| format!("couldn't reach {url}"))?;
    if !resp.status().is_success() {
        bail!("{url} returned {}", resp.status());
    }
    let unreadable = unreadable_in(resp.headers());
    let omitted = omitted_in(resp.headers());
    let next_before = next_before_in(resp.headers());
    let body = read_capped(resp, &url).await?;
    let listed: Listed = serde_json::from_slice(&body).with_context(|| format!("{url} returned malformed JSON"))?;
    Ok(PeerList {
        prs: listed.prs,
        unreadable,
        omitted: omitted.saturating_add(listed.dropped),
        // The peer's next page starts after what was dropped, and one that
        // doesn't go back leads nowhere.
        next_before: next_before.filter(|next| listed.dropped == 0 && before.is_none_or(|before| *next < before)),
    })
}

async fn fetch_remote_pull_request_detail(
    peer: &CheckedPeerUrl,
    repo_name: &str,
    number: u64,
    credential_secret: Option<&str>,
) -> Result<MrDetail> {
    let client = http_client(peer)?;
    let url = format!("{}/_api/pulls/detail", peer.url().trim_end_matches('/'));
    let mut req = client
        .get(&url)
        .query(&[("repo", repo_name), ("number", &number.to_string())]);
    if let Some(secret) = credential_secret {
        req = req.bearer_auth(secret);
    }
    let resp = req.send().await.with_context(|| format!("couldn't reach {url}"))?;
    if !resp.status().is_success() {
        bail!("{url} returned {}", resp.status());
    }
    let body = read_capped(resp, &url).await?;
    serde_json::from_slice::<PeerDetail>(&body)
        .map(MrDetail::from)
        .with_context(|| format!("{url} returned malformed JSON"))
}

/// The body, refused once it passes [`MAX_PEER_BYTES`] instead of buffered
/// whole.
async fn read_capped(mut resp: reqwest::Response, url: &str) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .with_context(|| format!("{url} broke off its answer"))?
    {
        if body.len() + chunk.len() > MAX_PEER_BYTES {
            bail!("{url} returned more than {MAX_PEER_BYTES} bytes");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// A peer's list as the tab shows it.
struct PeerList {
    prs: Vec<ListedPull>,
    unreadable: usize,
    /// By the peer, and here.
    omitted: usize,
    /// The `before` for the page that lists the omitted ones. `None` too from a
    /// peer that predates it.
    next_before: Option<u64>,
}

/// What the tab shows of a merge request. The rest of what the peer sends,
/// descriptions above all, would only take up room in [`LIST_CACHE`].
#[derive(Deserialize)]
struct ListedPull {
    #[serde(default)]
    number: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    status: MrStatus,
    #[serde(default)]
    author: String,
}

/// The first [`MrList::MAX_ENTRIES`] of a peer's list, which are the newest,
/// for the same reasons as [`PeerDetail`].
struct Listed {
    prs: Vec<ListedPull>,
    dropped: usize,
}

impl<'de> Deserialize<'de> for Listed {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Pulls;

        impl<'de> Visitor<'de> for Pulls {
            type Value = Listed;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an array")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Listed, A::Error> {
                let mut prs = Vec::new();
                while prs.len() < MrList::MAX_ENTRIES {
                    match seq.next_element()? {
                        Some(pr) => prs.push(pr),
                        None => return Ok(Listed { prs, dropped: 0 }),
                    }
                }
                let mut dropped = 0;
                while seq.next_element::<IgnoredAny>()?.is_some() {
                    dropped += 1;
                }
                Ok(Listed { prs, dropped })
            }
        }

        deserializer.deserialize_seq(Pulls)
    }
}

/// [`MrDetail`] as a peer sends it, holding only the newest
/// [`MrDetail::MAX_THREAD_ENTRIES`] of each thread. The peer may predate that
/// limit or ignore it, and an entry of three bytes, `{},`, takes dozens of
/// times that in memory and on the page.
#[derive(Deserialize)]
struct PeerDetail {
    #[serde(default)]
    mr: MergeRequestMeta,
    #[serde(default)]
    comments: Newest<MrComment>,
    #[serde(default)]
    reviews: Newest<MrReview>,
    #[serde(default)]
    head_sha: Option<String>,
    #[serde(default)]
    unreadable: usize,
    #[serde(default)]
    comments_omitted: usize,
    #[serde(default)]
    reviews_omitted: usize,
}

impl From<PeerDetail> for MrDetail {
    fn from(peer: PeerDetail) -> Self {
        MrDetail {
            mr: peer.mr,
            comments_omitted: peer.comments_omitted.saturating_add(peer.comments.dropped),
            comments: peer.comments.entries.into(),
            reviews_omitted: peer.reviews_omitted.saturating_add(peer.reviews.dropped),
            reviews: peer.reviews.entries.into(),
            head_sha: peer.head_sha,
            unreadable: peer.unreadable,
        }
    }
}

/// The last [`MrDetail::MAX_THREAD_ENTRIES`] of a JSON array, the others
/// dropped as they are parsed.
struct Newest<T> {
    entries: VecDeque<T>,
    dropped: usize,
}

impl<T> Default for Newest<T> {
    fn default() -> Self {
        Newest {
            entries: VecDeque::new(),
            dropped: 0,
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Newest<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Entries<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for Entries<T> {
            type Value = Newest<T>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an array")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Newest<T>, A::Error> {
                let mut newest = Newest::default();
                while let Some(entry) = seq.next_element()? {
                    if newest.entries.len() == MrDetail::MAX_THREAD_ENTRIES {
                        newest.entries.pop_front();
                        newest.dropped += 1;
                    }
                    newest.entries.push_back(entry);
                }
                Ok(newest)
            }
        }

        deserializer.deserialize_seq(Entries(PhantomData))
    }
}

fn status_label(status: MrStatus, locale: Locale) -> String {
    match status {
        MrStatus::Open => pulls_t::open_status(locale),
        MrStatus::Closed => pulls_t::closed_status(locale),
        MrStatus::Merged => pulls_t::merged_status(locale),
    }
}

fn verdict_label(verdict: ReviewVerdict, locale: Locale) -> String {
    match verdict {
        ReviewVerdict::Approved => pulls_t::approved_verdict(locale),
        ReviewVerdict::ChangesRequested => pulls_t::changes_requested_verdict(locale),
        ReviewVerdict::Commented => pulls_t::commented_verdict(locale),
    }
}

/// Takes `peer` (already through [`gitquarry_core::peer_guard::check`]) and `credential`
/// resolved by the caller (`webui::remote_repo::handler_remote_repo`) rather
/// than deriving them itself. `before` asks for the page of those numbered
/// below it, which only a peer that offered it understands.
pub(super) async fn render_remote_pulls_list(
    peer: &CheckedPeerUrl,
    repo_name: &str,
    link_name: &str,
    before: Option<u64>,
    credential: Option<&str>,
    locale: Locale,
) -> Result<String, AppError> {
    let page = before.map(|before| before.to_string()).unwrap_or_default();
    let key = format!(
        "{}\0{repo_name}\0{page}\0{}",
        peer.url(),
        credential.unwrap_or_default()
    );
    let prs = LIST_CACHE
        .through(
            key,
            "list",
            locale,
            fetch_remote_pull_requests(peer, repo_name, before, credential),
        )
        .await?;

    Ok(html! {
        @if credential.is_some() {
            p { a class="btn" href=(repo_link(link_name, "new_merge", "").to_string()) { (pulls_t::new_merge_button(locale)) } }
        }
        (unreadable_notice(prs.unreadable, remote_pulls_t::unreadable_pulls_warning, locale))
        @if prs.next_before.is_none() {
            (unreadable_notice(prs.omitted, remote_pulls_t::omitted_pulls_notice, locale))
        }
        div class="table-scroll" {
        table class="list" {
            tr {
                th { (pulls_t::number_column(locale)) }
                th { (pulls_t::title_column(locale)) }
                th { (pulls_t::status_column(locale)) }
                th { (pulls_t::author_column(locale)) }
            }
            @if prs.prs.is_empty() && prs.unreadable == 0 && prs.omitted == 0 {
                tr { td colspan="4" {
                    div class="empty-state" {
                        span class="empty-state-icon" { (crate::webui::icons::fork()) }
                        div class="empty-state-title" { (remote_pulls_t::no_pulls_or_no_access_hint(locale)) }
                    }
                } }
            }
            @for pr in prs.prs.iter() {
                tr {
                    td { (pr.number) }
                    td { a href=(repo_link(link_name, "merge", "").number(pr.number).to_string()) { (pr.title) } }
                    td { (status_label(pr.status, locale)) }
                    td { (pr.author) }
                }
            }
        }
        }
        @if let Some(next) = prs.next_before {
            p { a href=(repo_link(link_name, "merges", "").before(next).to_string()) { (log_t::older_link(locale)) } }
        }
    }
    .into_string())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn render_remote_pull_detail(
    peer: &CheckedPeerUrl,
    peer_name: &str,
    repo_name: &str,
    number: u64,
    viewer: Option<&User>,
    credential: Option<&str>,
    headers: &HeaderMap,
    locale: Locale,
) -> Result<String, AppError> {
    let MrDetail {
        mr: pr,
        comments,
        reviews,
        head_sha,
        unreadable,
        comments_omitted,
        reviews_omitted,
    } = &*DETAIL_CACHE
        .through(
            format!(
                "{}\0{repo_name}\0{number}\0{}",
                peer.url(),
                credential.unwrap_or_default()
            ),
            "detail",
            locale,
            fetch_remote_pull_request_detail(peer, repo_name, number, credential),
        )
        .await?;
    let mut markdown = PeerMarkdown::new();

    Ok(html! {
        h3 { "!" (pr.number) " " (pr.title) }
        p class="muted" {
            (status_label(pr.status, locale)) " — " code { (pr.source_branch) } " -> " code { (pr.target_branch) }
        }
        p class="muted" { (pulls_t::opened_by_prefix(locale)) (pr.author) (pulls_t::opened_by_middle(locale)) (pr.created_at) }
        @if !pr.description.is_empty() {
            div class="readme plain" { (markdown.render(&pr.description)) }
        }

        // Read-only: only commenting is proxied cross-instance
        // (`/_remote_pulls/comment`), so a remote PR's reviews are shown as
        // the peer reports them, with no submit form of their own.
        (unreadable_notice(*unreadable, remote_pulls_t::unreadable_pull_thread_warning, locale))
        @let summary = gitquarry_core::domain::merge_request::review_summary(reviews, head_sha.as_deref());
        h4 { (pulls_t::reviews_heading(locale)) }
        (unreadable_notice(*reviews_omitted, remote_pulls_t::omitted_reviews_notice, locale))
        @if !summary.approved_by.is_empty() {
            p class="muted" { (pulls_t::approved_by_prefix(locale)) (summary.approved_by.join(", ")) }
        }
        @if !summary.changes_requested_by.is_empty() {
            p class="muted" { (pulls_t::changes_requested_by_prefix(locale)) (summary.changes_requested_by.join(", ")) }
        }
        @if reviews.is_empty() && *unreadable == 0 && *reviews_omitted == 0 {
            p class="muted" { (pulls_t::no_reviews_hint(locale)) }
        }
        @for review in reviews.iter() {
            div class="commit-meta" {
                p class="muted" {
                    strong { (review.author) } " " (verdict_label(review.verdict, locale)) " — " (review.created_at)
                    // A peer that predates `MrDetail::head_sha` sends none;
                    // marking every review outdated then would only say the
                    // peer is old.
                    @if head_sha.is_some() && !gitquarry_core::domain::merge_request::review_is_current(review, head_sha.as_deref()) {
                        " — " em { (pulls_t::outdated_review_marker(locale)) }
                        @if let Some(sha) = &review.head_sha {
                            " " code { (gitquarry_core::validate::short_sha(sha)) }
                        }
                    }
                }
                @if !review.body.is_empty() {
                    div class="readme plain" { (markdown.render(&review.body)) }
                }
            }
        }

        h4 { (pulls_t::comments_heading(locale)) }
        (unreadable_notice(*comments_omitted, remote_pulls_t::omitted_comments_notice, locale))
        @if comments.is_empty() && *unreadable == 0 && *comments_omitted == 0 {
            p class="muted" { (pulls_t::no_comments_hint(locale)) }
        }
        @for comment in comments.iter() {
            div class="commit-meta" {
                p class="muted" {
                    strong { (comment.author) } " — " (comment.created_at)
                    // This tab renders no diff at all (see the module doc),
                    // so a line comment can only name its position, never
                    // hang off the line itself the way the local view does.
                    @if let Some(anchor) = &comment.anchor {
                        " — " (pulls_t::line_comment_prefix(locale)) code { (anchor.path) ":" (anchor.line) }
                    }
                }
                div class="readme plain" { (markdown.render(&comment.body)) }
            }
        }
        @if credential.is_some() {
            form method="post" action="/_remote_pulls/comment" {
                (PreEscaped(csrf_field(headers)))
                input type="hidden" name="peer" value=(peer_name);
                input type="hidden" name="repo" value=(repo_name);
                input type="hidden" name="number" value=(pr.number);
                textarea name="body" rows="4" cols="60" {}
                p { button type="submit" { (pulls_t::comment_button(locale)) } }
            }
        } @else if viewer.is_some() {
            p class="muted" {
                (remote_pulls_t::link_credential_prompt_prefix(locale))
                a href="/_account/tokens" { (remote_pulls_t::link_credential_prompt_link(locale)) }
                (remote_pulls_t::link_credential_prompt_suffix(locale))
            }
        } @else {
            p class="muted" { (remote_pulls_t::log_in_to_comment_hint(locale)) }
        }
    }
    .into_string())
}

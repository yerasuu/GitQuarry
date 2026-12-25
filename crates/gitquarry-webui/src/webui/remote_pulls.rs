//! Federation layer 4's live MR-proxy tab on a `/_remote/<peer>/<repo>`
//! view (`docs/federation-concept.md`'s "Capa 4") — list/detail only,
//! always a live call straight to the peer's own public `/_api/pulls*`
//! JSON API, never cached (MR access is per-viewer, caching it would mix
//! viewers' results). The *write* side (`/_remote_pulls/comment`) is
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

use crate::webui::repo::components::unreadable_notice;
use crate::webui::{AppError, csrf_field, repo_link};
use anyhow::{Context, Result, bail};
use axum::http::HeaderMap;
use gitquarry_core::auth::entities::User;
use gitquarry_core::peer_guard::CheckedPeerUrl;
use gitquarry_core::storage::merge_requests::MergeRequestMeta;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::remote_pulls as remote_pulls_t;
use gitquarry_i18n::web::repo::merges as pulls_t;
use gitquarry_wire::{MrDetail, MrStatus, PartialListing, ReviewVerdict, unreadable_in};
use maud::{PreEscaped, html};
use std::collections::HashMap;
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
const CACHE_MAX_ENTRIES: usize = 256;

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
        if map.len() >= CACHE_MAX_ENTRIES {
            map.retain(|_, (at, _)| at.elapsed() < self.ttl);
            if map.len() >= CACHE_MAX_ENTRIES {
                map.clear();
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

static LIST_CACHE: LazyLock<PeerCallCache<PartialListing<MergeRequestMeta>>> =
    LazyLock::new(|| PeerCallCache::new(LIST_TTL));
static DETAIL_CACHE: LazyLock<PeerCallCache<MrDetail>> = LazyLock::new(|| PeerCallCache::new(DETAIL_TTL));

async fn fetch_remote_pull_requests(
    peer: &CheckedPeerUrl,
    repo_name: &str,
    credential_secret: Option<&str>,
) -> Result<PartialListing<MergeRequestMeta>> {
    let client = http_client(peer)?;
    let url = format!("{}/_api/pulls", peer.url().trim_end_matches('/'));
    let mut req = client.get(&url).query(&[("repo", repo_name)]);
    if let Some(secret) = credential_secret {
        req = req.bearer_auth(secret);
    }
    let resp = req.send().await.with_context(|| format!("couldn't reach {url}"))?;
    if !resp.status().is_success() {
        bail!("{url} returned {}", resp.status());
    }
    let unreadable = unreadable_in(resp.headers());
    let items = resp
        .json()
        .await
        .with_context(|| format!("{url} returned malformed JSON"))?;
    Ok(PartialListing { items, unreadable })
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
    resp.json()
        .await
        .with_context(|| format!("{url} returned malformed JSON"))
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
/// than deriving them itself.
pub(super) async fn render_remote_pulls_list(
    peer: &CheckedPeerUrl,
    repo_name: &str,
    link_name: &str,
    credential: Option<&str>,
    locale: Locale,
) -> Result<String, AppError> {
    let key = format!("{}\0{repo_name}\0{}", peer.url(), credential.unwrap_or_default());
    let prs = LIST_CACHE
        .through(
            key,
            "list",
            locale,
            fetch_remote_pull_requests(peer, repo_name, credential),
        )
        .await?;

    Ok(html! {
        (unreadable_notice(prs.unreadable, remote_pulls_t::unreadable_pulls_warning, locale))
        div class="table-scroll" {
        table class="list" {
            tr {
                th { (pulls_t::number_column(locale)) }
                th { (pulls_t::title_column(locale)) }
                th { (pulls_t::status_column(locale)) }
                th { (pulls_t::author_column(locale)) }
            }
            @if prs.items.is_empty() {
                tr { td colspan="4" {
                    div class="empty-state" {
                        span class="empty-state-icon" { (crate::webui::icons::fork()) }
                        div class="empty-state-title" { (remote_pulls_t::no_pulls_or_no_access_hint(locale)) }
                    }
                } }
            }
            @for pr in prs.items.iter() {
                tr {
                    td { (pr.number) }
                    td { a href=(repo_link(link_name, "merge", "").number(pr.number).to_string()) { (pr.title) } }
                    td { (status_label(pr.status, locale)) }
                    td { (pr.author) }
                }
            }
        }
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

    Ok(html! {
        h3 { "#" (pr.number) " " (pr.title) }
        p class="muted" {
            (status_label(pr.status, locale)) " — " code { (pr.source_branch) } " -> " code { (pr.target_branch) }
        }
        p class="muted" { (pulls_t::opened_by_prefix(locale)) (pr.author) (pulls_t::opened_by_middle(locale)) (pr.created_at) }
        @if !pr.description.is_empty() {
            p { (pr.description) }
        }

        // Read-only: only commenting is proxied cross-instance
        // (`/_remote_pulls/comment`), so a remote PR's reviews are shown as
        // the peer reports them, with no submit form of their own.
        (unreadable_notice(*unreadable, remote_pulls_t::unreadable_pull_thread_warning, locale))
        @let summary = gitquarry_core::domain::merge_request::review_summary(reviews, head_sha.as_deref());
        h4 { (pulls_t::reviews_heading(locale)) }
        @if !summary.approved_by.is_empty() {
            p class="muted" { (pulls_t::approved_by_prefix(locale)) (summary.approved_by.join(", ")) }
        }
        @if !summary.changes_requested_by.is_empty() {
            p class="muted" { (pulls_t::changes_requested_by_prefix(locale)) (summary.changes_requested_by.join(", ")) }
        }
        @if reviews.is_empty() && *unreadable == 0 {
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
                    p { (review.body) }
                }
            }
        }

        h4 { (pulls_t::comments_heading(locale)) }
        @if comments.is_empty() && *unreadable == 0 {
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
                p { (comment.body) }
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

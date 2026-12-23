//! `/_search`: cross-repo search — filenames and commit messages across
//! every repo this request can see. Same visibility rule as the index
//! ([`crate::webui::repo::visible_searchable_repos`]): `Public` always, `Limited`
//! only if logged in. A `Private` repo the caller has an explicit grant on,
//! or any `Unlisted` one, is still reached directly by URL, same as the
//! index — it just doesn't show up in search results either, consistent
//! with that same scope.
//!
//! Two independent primitives fan out per visible repo: [`filenames`]
//! (`git ls-tree -r`) and [`commits`] (`git log --grep`, reusing
//! [`gitquarry_core::git::browse::search_log`], the same primitive the per-repo log
//! view's own search box already uses). Both cap at [`MAX_RESULTS`] total
//! hits, repo-name order, with an explicit truncation notice rather than a
//! silent cut.
//!
//! Federation layer 3 (`docs/federation-concept.md` capa 3) extends both
//! halves without a third: [`filenames`]/[`commits`] already treat any repo
//! candidate as "just a bare repo at some path", so a linked peer's repo
//! whose mirror already exists under `_remote/<peer>/<repo>` (because
//! someone browsed or forked it before — see [`crate::webui::remote_repo::handler_remote_repo`])
//! rides the exact same two primitives, listed alongside local candidates
//! by [`list_synced_peer_repos`]. Never triggers a new `git fetch` on its
//! own — a peer repo nobody has opened yet simply isn't a candidate, same
//! "search reads what's already there, never syncs on demand" rule
//! [`mirror_and_head`] enforces for the peer branch. A mirror outlives the
//! link it came from, so only the ones federation still reports (peer
//! linked and not banned, repo listed as public by that peer right now) are
//! candidates, the same rule `/_remote/<peer>/<repo>` opens a repo by.
//! Metadata search (name/description/topics, via [`search_peer_metadata`])
//! reads that same report: `[]` unless `[federation]` is configured,
//! otherwise a live call to that separate process
//! (`docs/federation-binary-split-concept.md` section 8).

mod commits;
mod filenames;

use crate::auth::web::login;
use crate::webui::{AppError, State_, effective_density, effective_locale, effective_theme, layout, url_encode};
use axum::extract::{Query, State};
use axum::http::{Extensions, HeaderMap};
use axum::response::{Html, IntoResponse, Response};
use gitquarry_core::app::{AppContext, Mirror, PeerMirror};
use gitquarry_wire::RepoSummary;
use maud::{Markup, html};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Hard cap on hits shown per section (filenames, commits) — a query broad
/// enough to exceed it gets a "refine your search" notice instead of an
/// unbounded page.
pub(crate) const MAX_RESULTS: usize = 100;

/// How many repos either half of `/_search` scans at once. The scan used to
/// spawn one task per repo with no ceiling, which on a large instance turns
/// a single anonymous `GET /_search?q=a` into thousands of concurrent
/// backend reads and `git` invocations. The same repos still get scanned,
/// just a windowful at a time, which is plenty to keep the backend busy
/// without letting one request size itself off the repo count. How many
/// requests a caller gets is `AppContext::search_rate_limiter`'s job.
pub(super) const MAX_CONCURRENT_REPO_SCANS: usize = 32;

pub(crate) async fn handler_search_get(
    State(ctx): State_,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
    extensions: Extensions,
) -> Result<Response, AppError> {
    let locale = effective_locale(&ctx, &headers).await;
    let q = params.get("q").cloned().unwrap_or_default();
    let topnav = login::topnav(&ctx, &headers).await;

    let results = if q.is_empty() {
        None
    } else {
        gitquarry_core::validate::validate_query(&q).map_err(AppError::bad_request)?;
        let viewer = login::current_user(&ctx, &headers).await;
        let under_limit = match &viewer {
            Some(user) => ctx.search_rate_limiter.check_authenticated(&user.username),
            None => {
                let client = gitquarry_core::api::limits::client(&ctx, &headers, &extensions);
                ctx.search_rate_limiter.check_anonymous(&client)
            }
        };
        if !under_limit {
            return Ok(AppError::over_rate_limit(locale));
        }
        let viewer_logged_in = viewer.is_some();
        let repos = crate::webui::repo::visible_searchable_repos(&ctx, viewer_logged_in).await?;
        // A hit only carries the repo's `full_name` (that's what the scan
        // was keyed on, and what its links need), so the labels the rows
        // render come back alongside it as a lookup rather than per hit.
        let mut repo_names = Vec::with_capacity(repos.len());
        let mut labels = HashMap::with_capacity(repos.len());
        for (name, label) in repos {
            repo_names.push(name.clone());
            labels.insert(name, label);
        }
        let peer_repos = match &ctx.federation {
            Some(federation) => crate::webui::federation_client::peer_repos(federation).await,
            None => Vec::new(),
        };
        // Federation layer 3: a linked peer's repo whose mirror already
        // exists locally rides the same scan — no label lookup for these,
        // `labels.get`'s own fallback below just shows their `_remote/...`
        // path as-is.
        repo_names.extend(list_synced_peer_repos(&ctx, &peer_repos).await);
        let (file_hits, files_truncated) = filenames::search_all(&ctx, &repo_names, &q).await;
        let (commit_hits, commits_truncated) = commits::search_all(&ctx, &repo_names, &q).await;
        let (peer_metadata_hits, peers_truncated) = search_peer_metadata(peer_repos, &q);
        Some(SearchResults {
            file_hits,
            files_truncated,
            commit_hits,
            commits_truncated,
            peer_metadata_hits,
            peers_truncated,
            labels,
        })
    };

    let body = render_search_page(&q, results, locale).into_string();
    Ok(Html(layout(
        "search",
        "",
        &body,
        &topnav,
        effective_theme(&ctx, &headers).await,
        effective_density(&ctx, &headers).await,
        locale,
    ))
    .into_response())
}

/// `Some(uid)` if `repo` names a local repo this bucket tracks (never true
/// for a `"_remote/..."` peer mirror, which has no `RepoConfig`/uid of its
/// own) — what [`filenames::search_all`]/[`commits::search_all`] key
/// [`gitquarry_core::storage::search_index::get_search_index`] on, falling back to a
/// live git search when this is `None` or no index has been built yet.
async fn repo_uid_if_local(ctx: &AppContext, repo: &str) -> Option<gitquarry_core::storage::uid::Uid> {
    if repo.starts_with("_remote/") {
        return None;
    }
    ctx.resolve_repo(repo).await.ok()?.map(|r| r.uid)
}

/// A mirror being scanned. Holds its lock, so it has to outlive the scan: a
/// refresh or an eviction could otherwise change or remove it half-way.
enum ScannedMirror {
    Local(Mirror),
    Peer(PeerMirror),
}

impl ScannedMirror {
    fn path(&self) -> &Path {
        match self {
            ScannedMirror::Local(mirror) => &mirror.path,
            ScannedMirror::Peer(mirror) => &mirror.path,
        }
    }
}

/// Repo's local mirror and current head rev, or `None` if the repo no
/// longer resolves, its mirror can't be synced, or it has no commits yet —
/// any of these just means "no hits from this repo", not a search failure.
///
/// A `repo` starting with `_remote/` (from [`list_synced_peer_repos`]) is a
/// peer's already-synced mirror, and `None` too if its last fetch was cut.
/// Deliberately never opened through [`AppContext::open_remote_mirror_at`]:
/// that would sync (`git fetch`) on every search, which is exactly the "a
/// text query must never turn into a fetch against some peer" rule
/// `docs/federation-concept.md` capa 3 calls out.
async fn mirror_and_head(ctx: &AppContext, repo: &str) -> Option<(ScannedMirror, String)> {
    let mirror = if let Some(peer_repo) = repo.strip_prefix("_remote/") {
        let (peer, name) = peer_repo.split_once('/')?;
        ScannedMirror::Peer(ctx.open_existing_remote_mirror(peer, name).await.ok()??)
    } else {
        let resolved = ctx.resolve_repo(repo).await.ok()??;
        ScannedMirror::Local(ctx.open_mirror_read(&resolved).await.ok()?)
    };
    let head = gitquarry_core::git::browse::resolve_head(mirror.path()).await.ok()??;
    Some((mirror, head))
}

/// Every peer mirror already synced under `_remote/<peer>/<repo>` — same
/// bare-repo-marker (`HEAD` file) walk `mirror::gc::list_mirrors` uses to
/// find any mirror, just scoped to the `_remote/` subtree and not shared
/// with `gc` (that one also needs size/mtime for eviction, this only needs
/// the relative path). Returns `"_remote/<peer>/<repo...>"` strings, ready
/// to hand straight to [`mirror_and_head`], and only for a repo `listed`
/// names under that peer: the walk, not the peer's list, decides which paths
/// exist, so a peer-supplied name never becomes a path read here.
async fn list_synced_peer_repos(ctx: &AppContext, listed: &[(String, Vec<RepoSummary>)]) -> Vec<String> {
    let allowed: HashSet<String> = listed
        .iter()
        .flat_map(|(peer, repos)| repos.iter().map(move |repo| format!("_remote/{peer}/{}", repo.name)))
        .collect();
    if allowed.is_empty() {
        return Vec::new();
    }
    let root = ctx.mirrors_root.join("_remote");
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(dir) = stack.pop() {
        if tokio::fs::try_exists(dir.join("HEAD")).await.unwrap_or(false) {
            if let Ok(rel) = dir.strip_prefix(&ctx.mirrors_root) {
                let rel = rel.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/");
                if allowed.contains(&rel) {
                    out.push(rel);
                }
            }
            continue;
        }
        let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
            continue;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            if entry.file_type().await.is_ok_and(|ft| ft.is_dir()) {
                stack.push(entry.path());
            }
        }
    }
    out
}

pub(super) struct PeerMetadataHit {
    peer: String,
    name: String,
    description: Option<String>,
}

/// Substring match on name/description/topics against every linked peer's
/// repo list, as `GET /_internal-out/peer-repos` reported it. A repo nobody
/// has browsed/forked yet (so no local mirror exists) still shows up here —
/// content search is what needs the mirror, metadata search doesn't. Capped
/// at [`MAX_RESULTS`] like the other sections, the `bool` saying whether
/// that cut anything: how many repos a peer lists is the peer's choice.
fn search_peer_metadata(entries: Vec<(String, Vec<RepoSummary>)>, q: &str) -> (Vec<PeerMetadataHit>, bool) {
    let q_lower = q.to_ascii_lowercase();
    let mut hits = Vec::new();
    for (peer, repos) in entries {
        for r in repos {
            let matches = r.name.to_ascii_lowercase().contains(&q_lower)
                || r.description
                    .as_deref()
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .contains(&q_lower)
                || r.topics.iter().any(|t| t.to_ascii_lowercase().contains(&q_lower));
            if matches {
                hits.push(PeerMetadataHit {
                    peer: peer.clone(),
                    name: r.name,
                    description: r.description,
                });
            }
        }
    }
    hits.sort_by(|a, b| (&a.peer, &a.name).cmp(&(&b.peer, &b.name)));
    let truncated = hits.len() > MAX_RESULTS;
    hits.truncate(MAX_RESULTS);
    (hits, truncated)
}

/// `"_remote/<peer>/<repo>"` reads as `"<peer>/<repo> (remote)"` — same
/// cosmetic trim the `/` index's own federated section does, everywhere a
/// search hit's repo name is shown as text rather than built into an `href`
/// (`url_encode` already leaves `/` alone, so the raw `_remote/...` string
/// is a perfectly correct link target as-is, just an ugly label).
fn display_repo(repo: &str) -> String {
    match repo.strip_prefix("_remote/") {
        Some(rest) => format!("{rest} (remote)"),
        None => repo.to_string(),
    }
}

struct SearchResults {
    file_hits: Vec<filenames::FilenameHit>,
    files_truncated: bool,
    commit_hits: Vec<commits::CommitHit>,
    commits_truncated: bool,
    peer_metadata_hits: Vec<PeerMetadataHit>,
    peers_truncated: bool,
    labels: HashMap<String, String>,
}

/// A hit's row label out of [`SearchResults::labels`] — the raw name for a
/// repo missing from it (no `display_name`, or one added between the scan
/// and this render).
fn repo_label<'a>(labels: &'a HashMap<String, String>, name: &'a str) -> &'a str {
    labels.get(name).map(String::as_str).unwrap_or(name)
}

fn render_search_page(q: &str, results: Option<SearchResults>, locale: gitquarry_i18n::Locale) -> Markup {
    use gitquarry_i18n::web::search as t;
    html! {
        p class="muted" { (t::search_intro(locale)) }
        form method="get" action="/_search" {
            input name="q" value=(q) placeholder=(t::search_placeholder(locale));
            button type="submit" { (t::search_button(locale)) }
        }
        @if let Some(results) = results {
            h4 { (t::filenames_heading(locale)) }
            @if results.file_hits.is_empty() {
                p { em { (t::no_filename_matches(locale)) } }
            } @else {
                table class="list" {
                    tr { th { (t::table_header_repo(locale)) } th { (t::table_header_path(locale)) } }
                    @for hit in &results.file_hits {
                        tr {
                            td { a href=(format!("/{}", url_encode(&hit.repo))) { (display_repo(repo_label(&results.labels, &hit.repo))) } }
                            td { code { a href=(crate::webui::repo_link(&hit.repo, "blob", &hit.rev).path(&hit.path).to_string()) { (hit.path) } } }
                        }
                    }
                }
                @if results.files_truncated {
                    p { em { (t::results_truncated(locale, MAX_RESULTS)) } }
                }
            }
            h4 { (t::commits_heading(locale)) }
            @if results.commit_hits.is_empty() {
                p { em { (t::no_commit_matches(locale)) } }
            } @else {
                table class="list" {
                    tr { th { (t::table_header_repo(locale)) } th { (t::table_header_commit(locale)) } }
                    @for hit in &results.commit_hits {
                        tr {
                            td { a href=(format!("/{}", url_encode(&hit.repo))) { (display_repo(repo_label(&results.labels, &hit.repo))) } }
                            td { a href=(crate::webui::repo_link(&hit.repo, "commit", "").sha(&hit.sha).to_string()) { (hit.subject) } }
                        }
                    }
                }
                @if results.commits_truncated {
                    p { em { (t::results_truncated(locale, MAX_RESULTS)) } }
                }
            }
            @if !results.peer_metadata_hits.is_empty() {
                h4 { (t::remote_repos_heading(locale)) }
                p class="muted" { em { (t::remote_repos_hint(locale)) } }
                table class="list" {
                    tr { th { (t::table_header_repo(locale)) } th { (t::table_header_description(locale)) } }
                    @for hit in &results.peer_metadata_hits {
                        tr {
                            td { a href=(format!("/_remote/{}/{}", url_encode(&hit.peer), url_encode(&hit.name))) { (hit.name) " (" (hit.peer) ")" } }
                            td { (hit.description.clone().unwrap_or_default()) }
                        }
                    }
                }
                @if results.peers_truncated {
                    p { em { (t::results_truncated(locale, MAX_RESULTS)) } }
                }
            }
        }
    }
}

//! The index page at `/` and its recent activity sidebar.

use crate::auth::web::login;
use crate::webui::{Page, State_, effective_density, effective_locale, effective_theme, layout, url_encode};
use anyhow::Result;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::Html;
use gitquarry_core::app::AppContext;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::{domain, storage};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::task::JoinSet;

/// One index row's worth of `RepoConfig`, not the whole thing: the index
/// only ever needs these three, and threading the full config through would
/// invite reaching for fields (owner, description) that belong on the
/// repo's own page, not the list of all of them.
struct IndexRepo {
    name: String,
    /// What every row renders ([`crate::webui::repo_label::repo_label`]),
    /// while `name` above stays the string the row's href is built from.
    /// Derived once here rather than per render site: this page renders each
    /// row twice (cards and the compact table), sorts and filters on it too.
    label: String,
    description: Option<String>,
    archived: bool,
    topics: std::collections::BTreeSet<String>,
    star_count: u32,
    primary_language: Option<String>,
    last_push: Option<u64>,
    last_push_commits: Option<u32>,
    last_push_branch: Option<String>,
}

/// Compact stamp ("2h", "3d") for the sidebar's own `<time>` column and the
/// compact table's dense `.rl-meta` row, both too tight for full words —
/// coarse, single-unit buckets rather than a full duration breakdown.
/// Unlocalized like the rest of this fragment already is (`results`, below,
/// has no `locale` in scope — see its own doc comment): threading one
/// through just for this string would be the only i18n on an otherwise-
/// English page.
pub(crate) fn relative_time_ago(then: u64, now: u64) -> String {
    let diff = now.saturating_sub(then);
    if diff < 60 {
        return "just now".to_string();
    }
    let (value, unit) = if diff < 3600 {
        (diff / 60, "m")
    } else if diff < 86400 {
        (diff / 3600, "h")
    } else if diff < 604_800 {
        (diff / 86400, "d")
    } else if diff < 2_629_800 {
        (diff / 604_800, "w")
    } else if diff < 31_557_600 {
        (diff / 2_629_800, "mo")
    } else {
        (diff / 31_557_600, "y")
    };
    format!("{value}{unit} ago")
}

/// Full-words form ("updated 3 hours ago", "updated yesterday") for the
/// repo card's own meta line — that line has room `relative_time_ago`'s
/// compact stamp doesn't need to save, and reads better spelled out next to
/// the language name and star count it sits beside.
fn relative_time_words(then: u64, now: u64) -> String {
    let diff = now.saturating_sub(then);
    fn plural(n: u64, unit: &str) -> String {
        format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
    }
    if diff < 60 {
        return "just now".to_string();
    }
    if diff < 3600 {
        return plural(diff / 60, "minute");
    }
    if diff < 86400 {
        return plural(diff / 3600, "hour");
    }
    if diff < 172_800 {
        return "yesterday".to_string();
    }
    if diff < 604_800 {
        return plural(diff / 86400, "day");
    }
    if diff < 2_629_800 {
        return plural(diff / 604_800, "week");
    }
    if diff < 31_557_600 {
        return plural(diff / 2_629_800, "month");
    }
    plural(diff / 31_557_600, "year")
}

/// One entry in the home page's "recent activity" sidebar — deliberately
/// only these three: a push to any of a repo's branches (`IndexRepo::last_push`
/// et al, never `storage::audit`, see that field's own doc comment), a
/// release, or a merged MR. All three read as "important code changed" the
/// way GitHub's own dashboard activity does; everything else `storage::audit`
/// tracks (config saves, permission grants, star/watch toggles, ...) is
/// exactly what a repo's own `?view=activity` page deliberately dropped —
/// pulling it back in here just because this widget also touches `audit`
/// for release/MR entries would undo that.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ActivityKind {
    Push { commits: u32, branch: Option<String> },
    Release { tag: String },
    MrMerged { number: u64 },
}

impl ActivityKind {
    pub fn describe(&self) -> String {
        match self {
            ActivityKind::Push { commits, branch } => {
                let plural = if *commits == 1 { "" } else { "s" };
                match branch {
                    Some(b) => format!("{commits} commit{plural} pushed to {b}"),
                    None => format!("{commits} commit{plural} pushed"),
                }
            }
            ActivityKind::Release { tag } => format!("tagged {tag}"),
            ActivityKind::MrMerged { number } => format!("MR #{number} merged"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActivityItem {
    repo: String,
    at: u64,
    kind: ActivityKind,
}

/// Newest-first, capped at `limit` — the merge-sort half of the sidebar,
/// kept apart from the audit-reading/`IndexRepo`-scanning half above it.
fn top_recent_activity(mut items: Vec<ActivityItem>, limit: usize) -> Vec<ActivityItem> {
    items.sort_by_key(|i| std::cmp::Reverse(i.at));
    items.truncate(limit);
    items
}

pub(crate) async fn handler_index(
    State(ctx): State_,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Page {
    let viewer_logged_in = login::current_user(&ctx, &headers).await.is_some();
    let mut repos = list_visible_repos(&ctx, viewer_logged_in).await?;
    // Sorted on the label, not the slug: the rows below are ordered by what
    // the reader can actually see. Namespaces stay contiguous either way —
    // a label keeps its `<namespace>/` prefix.
    repos.sort_by(|a, b| a.label.cmp(&b.label));
    // Both stay unaffected by `?q=` below: they describe the whole visible
    // set, not the current search/filter.
    let repo_count = repos.len();
    let ns_count = repos
        .iter()
        .filter_map(|r| r.name.rsplit_once('/').map(|(ns, _)| ns))
        .collect::<HashSet<_>>()
        .len();

    let q = params.get("q").map(String::as_str).unwrap_or("");
    let q_lower = q.to_ascii_lowercase();
    // A topic badge links to `?q=<topic>`, so the same search box doubles
    // as a topic filter without a second query param/UI to maintain.
    let filtered: Vec<&IndexRepo> = repos
        .iter()
        .filter(|r| {
            q.is_empty()
                || r.name.to_ascii_lowercase().contains(&q_lower)
                // Matched on the label too, not just the slug — otherwise
                // typing what's on screen finds nothing.
                || r.label.to_ascii_lowercase().contains(&q_lower)
                || r.topics.iter().any(|t| t.contains(&q_lower))
        })
        .collect();

    // Repos are sorted, so a namespace (everything before the first `/`)
    // groups into a contiguous run: emit a header row each time it changes.
    // Repos with no `/` have no namespace and never get a header.
    let mut last_ns: Option<&str> = None;
    let rows: Vec<(Option<&str>, &IndexRepo)> = filtered
        .iter()
        .map(|repo| {
            let ns = repo.name.rsplit_once('/').map(|(ns, _)| ns);
            let header = if ns != last_ns { ns } else { None };
            last_ns = ns;
            (header, *repo)
        })
        .collect();

    let peer_sections = federated_index_sections(&ctx).await;
    // Per-card ssh clone hint (cards view only) — same host/port derivation
    // `super::summary::render_clone_urls` uses for a single repo's own clone table,
    // just inlined here instead of reused: that helper renders a whole
    // `<h3>+table>`, not a bare string, so there's nothing smaller to call.
    let ssh_host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.split(':').next())
        .unwrap_or("<host>");
    let ssh_port = ctx.ssh_bind.rsplit_once(':').map(|(_, p)| p).unwrap_or(&ctx.ssh_bind);
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    // `#repo-list`'s own inner content, factored out so the async path below
    // (live search-as-you-type, `style/app.js`'s `data-live-search`) can
    // return just this fragment instead of the whole page — same
    // `ASYNC_HEADER` convention the toggle forms use, just for a plain GET
    // instead of a form POST.
    let results = maud::html! {
        @if filtered.is_empty() {
            p { em { "(empty, nothing pushed yet)" } }
        }
        div class="repo-cards" {
            @for (header, repo) in &rows {
                @if let Some(ns) = header {
                    p class="repo-cards-ns" { (ns) }
                }
                div class="card card-pad repo-card" {
                    div class="repo-card-title" {
                        a href=(format!("/{}", url_encode(&repo.name))) { (repo.label) }
                        @if repo.archived {
                            " " span class="badge" { "archived" }
                        }
                        (maud::PreEscaped(crate::webui::topic_badges(&repo.topics)))
                        code class="clone-url" { "ssh://" (ssh_host) ":" (ssh_port) "/" (repo.name) }
                    }
                    @if let Some(desc) = &repo.description {
                        @if !desc.is_empty() {
                            p class="repo-card-desc" { (desc) }
                        }
                    }
                    @if repo.star_count > 0 || repo.primary_language.is_some() || repo.last_push.is_some() {
                        div class="repo-card-meta" {
                            @if let Some(lang) = &repo.primary_language {
                                span {
                                    span class=(format!("lang-swatch {}", super::summary::language_class(lang))) {}
                                    (lang)
                                }
                            }
                            @if repo.star_count > 0 {
                                span { (repo.star_count) " \u{2605}" }
                            }
                            @if let Some(last_push) = repo.last_push {
                                span { "updated " (relative_time_words(last_push, now_unix)) }
                            }
                        }
                    }
                }
            }
        }
        // Same rows, cgit-flavored dense table instead of cards — CSS-only
        // swap (`style/*.css`'s `[data-density='airy']` rule), same pattern as
        // `.header-lang`/`.sidebar-lang` already use for this axis: both
        // markups always render, `data-density` on `<html>` picks which one
        // is visible, no JS needed to switch view when the toggle fires.
        div class="repo-list-compact" {
            @for (header, repo) in &rows {
                @if let Some(ns) = header {
                    p class="repo-cards-ns" { (ns) }
                }
                div class="rl-row" {
                    div class="rl-name" {
                        a href=(format!("/{}", url_encode(&repo.name))) { (repo.label) }
                        @if repo.archived {
                            " " span class="badge" { "archived" }
                        }
                    }
                    div class="rl-desc" {
                        @if let Some(desc) = &repo.description {
                            @if !desc.is_empty() {
                                (desc)
                            }
                        }
                    }
                    div class="rl-topics" { (maud::PreEscaped(crate::webui::topic_badges(&repo.topics))) }
                    div class="rl-meta" {
                        @if let Some(lang) = &repo.primary_language {
                            span {
                                span class=(format!("lang-swatch {}", super::summary::language_class(lang))) {}
                                (lang)
                            }
                        }
                        @if repo.star_count > 0 {
                            span { (repo.star_count) " \u{2605}" }
                        }
                        @if let Some(last_push) = repo.last_push {
                            span class="muted" { (relative_time_ago(last_push, now_unix)) }
                        }
                    }
                }
            }
            @for (peer_name, repos) in &peer_sections {
                p class="repo-cards-ns" { (peer_name) " (remote)" }
                @for repo in repos {
                    div class="card card-pad repo-card" {
                        div class="repo-card-title" {
                            a href=(format!("/_remote/{}/{}", url_encode(peer_name), url_encode(&repo.name))) {
                                (repo.name)
                            }
                            (maud::PreEscaped(crate::webui::topic_badges(&repo.topics)))
                        }
                        @if let Some(desc) = &repo.description {
                            @if !desc.is_empty() {
                                p class="repo-card-desc" { (desc) }
                            }
                        }
                        @if repo.star_count > 0 {
                            div class="repo-card-meta" {
                                span { (repo.star_count) " \u{2605}" }
                            }
                        }
                    }
                }
            }
        }
    };
    if headers.contains_key(crate::webui::ASYNC_HEADER) {
        return Ok(Html(results.into_string()));
    }
    // Chrome around `results` that only a full page load needs — skipped on
    // the live-search fragment above, same reasoning `results` itself is
    // factored out for: no point re-fetching the user count or walking the
    // audit log on every keystroke.
    let user_count = ctx.user_count().await.unwrap_or(0);
    // Pushes come from each repo's own `last_push*` fields (see
    // `ActivityKind`'s own doc comment for why, never generic `storage::audit`
    // noise); releases and merged MRs are the two `storage::audit` actions
    // narrow and code-relevant enough to earn a deliberate exception. Same
    // visibility `repos` already has from `list_visible_repos` above, so
    // this can never surface a repo the viewer couldn't otherwise see.
    let visible_names: HashSet<&str> = repos.iter().map(|r| r.name.as_str()).collect();
    let mut activity: Vec<ActivityItem> = repos
        .iter()
        .filter_map(|r| {
            Some(ActivityItem {
                repo: r.name.clone(),
                at: r.last_push?,
                kind: ActivityKind::Push {
                    commits: r.last_push_commits.unwrap_or(0),
                    branch: r.last_push_branch.clone(),
                },
            })
        })
        .collect();
    // Cached across viewers and unfiltered: `visible_names` is what keeps a
    // repo this viewer can't see off their page.
    for e in ctx.code_activity().await.unwrap_or_default().iter() {
        let Some(at) = gitquarry_mirror_external::stamp::to_unix(&e.at).and_then(|s| u64::try_from(s).ok()) else {
            continue;
        };
        match e.action.as_str() {
            "release.create" => {
                if let Some((repo, tag)) = e.target.rsplit_once('@')
                    && visible_names.contains(repo)
                {
                    activity.push(ActivityItem {
                        repo: repo.to_string(),
                        at,
                        kind: ActivityKind::Release { tag: tag.to_string() },
                    });
                }
            }
            "merge_request.merge" => {
                if let Some((repo, number)) = e.target.rsplit_once('#')
                    && visible_names.contains(repo)
                    && let Ok(number) = number.parse::<u64>()
                {
                    activity.push(ActivityItem {
                        repo: repo.to_string(),
                        at,
                        kind: ActivityKind::MrMerged { number },
                    });
                }
            }
            _ => {}
        }
    }
    let recent_activity = top_recent_activity(activity, 5);
    // `ActivityItem::repo` is a `full_name` (it's also built from audit
    // targets, which only ever carry that), so the sidebar looks its label
    // back up here rather than carrying one per item.
    let labels: HashMap<&str, &str> = repos.iter().map(|r| (r.name.as_str(), r.label.as_str())).collect();
    let all_topics: std::collections::BTreeSet<String> = repos.iter().flat_map(|r| r.topics.iter().cloned()).collect();
    let body = maud::html! {
        div class="stats-strip" {
            div class="stat" { div class="n" { (repo_count) } div class="l" { "repositories" } }
            div class="stat" { div class="n" { (ns_count) } div class="l" { "namespaces" } }
            div class="stat" { div class="n" { (user_count) } div class="l" { "users" } }
            div class="stat" { div class="n" { "v" (env!("CARGO_PKG_VERSION")) } div class="l" { "server" } }
        }
        div class="repo-layout" {
            div class="repo-main" {
                div class="controls-row" {
                    form method="get" action="/" data-async data-live-search="#repo-list" {
                        input name="q" value=(q) placeholder="search repos or topics";
                        button type="submit" { "search" }
                    }
                    a class="btn" href="/_new" { "+ new repo" }
                }
                p class="muted" { a href="/_search" { "search filenames and commits across every repo" } }
                div id="repo-list" { (results) }
            }
            aside class="repo-sidebar" {
                @if !recent_activity.is_empty() {
                    div class="card card-pad sidebar-box" {
                        h4 class="sidebar-box-title" { "recent activity" }
                        ul class="index-activity" {
                            @for item in &recent_activity {
                                li {
                                    time { (relative_time_ago(item.at, now_unix)) }
                                    div {
                                        a href=(format!("/{}", url_encode(&item.repo))) { (labels.get(item.repo.as_str()).copied().unwrap_or(item.repo.as_str())) }
                                        " " span class="verb" { "— " (item.kind.describe()) }
                                    }
                                }
                            }
                        }
                    }
                }
                @if !all_topics.is_empty() {
                    div class="card card-pad sidebar-box" {
                        h4 class="sidebar-box-title" { "browse by topic" }
                        div class="index-topics" { (maud::PreEscaped(crate::webui::topic_badges(&all_topics))) }
                    }
                }
            }
        }
    }
    .into_string();
    let topnav = login::topnav(&ctx, &headers).await;
    let locale = effective_locale(&ctx, &headers).await;
    Ok(Html(layout(
        &ctx.bucket,
        "",
        &body,
        &topnav,
        effective_theme(&ctx, &headers).await,
        effective_density(&ctx, &headers).await,
        locale,
    )))
}

/// Repos visible to the anonymous-index-viewer or a logged-in-but-
/// otherwise-unprivileged one: `Public` always, `Limited` too if
/// `viewer_logged_in`, never `Private` or `Unlisted` — anyone with a
/// *specific* grant on a `Private` repo, or anyone at all for an `Unlisted`
/// one, still reaches it directly by URL; this is just what the index lists.
/// `archived`/`topics`/`star_count` ride along so the index can badge/filter/
/// sort without a second fetch — `star_count` in particular used to mean a
/// whole extra `access.json` fetch shared across every row; now it's just
/// another field on the same per-repo config already being fetched here.
/// Candidate uids come from `list_visible_repo_uids`
/// (`.conf/index/repo-visible/...`), not a bucket-wide scan — a `Private`
/// repo's config is never even fetched here now, instead of being fetched
/// on every anonymous home-page hit just to be filtered back out. Still one
/// config fetch per *candidate* repo, run concurrently, and still a real
/// re-check of `config.visibility` below: the index is a hint (a repo just
/// turned `Private` might still be in it until the next config write
/// self-heals it), never trusted on its own for a privacy decision.
async fn list_visible_repos(ctx: &AppContext, viewer_logged_in: bool) -> Result<Vec<IndexRepo>> {
    // Short-TTL-cached (`AppContext::visible_repo_uids`'s own doc comment):
    // this is a `list_prefix` call, which `CachedBackend` never caches, so
    // it used to hit the backend fresh on every single index/search render.
    let uids = ctx.visible_repo_uids().await?;
    let mut set = JoinSet::new();
    for uid in uids {
        let backend = ctx.backend();
        let cipher = Arc::clone(&ctx.cipher);
        set.spawn(async move {
            // A fetch error hides the repo rather than showing it: fail
            // closed on a privacy check, not open.
            let (config, etag) = storage::settings::get_repo_config(backend.as_ref(), uid.as_str(), &cipher).await?;
            // First uid-based load of a repo predating `display_name`
            // backfills it (and its slug, if drifted) — see
            // `domain::repo::backfill_slug`'s own doc comment for why this
            // has to happen on a listing rather than on a resolve-by-path.
            anyhow::Ok(domain::repo::backfill_slug(backend, cipher, &uid, config, etag).await)
        });
    }
    let mut visible = Vec::new();
    while let Some(result) = set.join_next().await {
        let Ok(Ok(config)) = result else { continue };
        // The candidates come from a cache that can predate the deletion.
        if config.deleted_at.is_some() {
            continue;
        }
        let show = match config.visibility {
            Visibility::Public => true,
            Visibility::Limited => viewer_logged_in,
            Visibility::Private | Visibility::Unlisted => false,
        };
        if show {
            visible.push(IndexRepo {
                label: crate::webui::repo_label(&config.full_name, config.display_name.as_deref()),
                name: config.full_name,
                description: config.description,
                archived: config.archived,
                topics: config.topics,
                star_count: config.star_count,
                primary_language: config.primary_language,
                last_push: config.last_push,
                last_push_commits: config.last_push_commits,
                last_push_branch: config.last_push_branch,
            });
        }
    }
    Ok(visible)
}

/// `(peer name, repos)` for every linked peer with at least one repo —
/// federation layer 1's "index federado" (`docs/federation-concept.md`).
/// `[]` if `[federation]` isn't configured — federation is an optional,
/// separately deployed component (`docs/federation-binary-split-concept.md`),
/// otherwise sourced live from `GET /_internal-out/peer-repos` on that
/// process (section 8). Each repo links to `/_remote/<peer>/<repo>`
/// (federation layer 2's local browse view over a peer-synced mirror), not
/// out to the peer's own web UI. A peer with an empty repo list is skipped
/// rather than rendering an empty section header.
async fn federated_index_sections(ctx: &AppContext) -> Vec<(String, Vec<gitquarry_wire::RepoSummary>)> {
    let Some(federation) = &ctx.federation else {
        return Vec::new();
    };
    let mut sections = crate::webui::federation_client::peer_repos(federation).await;
    sections.retain(|(_, repos)| !repos.is_empty());
    sections.sort_by(|a, b| a.0.cmp(&b.0));
    sections
}

/// Just the `(full_name, label)` pairs out of [`list_visible_repos`] — what
/// `search::web` needs to fan a cross-repo search out over (the name) and to
/// label the hits it gets back, without exposing [`IndexRepo`] (private to
/// this module, and its `archived`/`topics`/`star_count` fields are
/// index-page-only concerns search has no use for).
pub(crate) async fn visible_searchable_repos(
    ctx: &AppContext,
    viewer_logged_in: bool,
) -> Result<Vec<(String, String)>> {
    Ok(list_visible_repos(ctx, viewer_logged_in)
        .await?
        .into_iter()
        .map(|r| (r.name, r.label))
        .collect())
}

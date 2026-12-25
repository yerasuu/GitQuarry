//! Federation layer 2's read-only browse view over a linked peer's synced
//! mirror (`docs/federation-concept.md` capa 2) — [`handler_remote_repo`],
//! reusing [`crate::webui::repo`]'s own `render_tree`/`render_blob`/
//! `render_log`/`render_blame`/`render_commit` verbatim (they only ever
//! needed a bare-repo path) instead of duplicating them.
//!
//! One of the few pieces of the old single-binary federation module that
//! survived the core/federation binary split largely unchanged
//! (`docs/federation-binary-split-concept.md` section 2's table) — only how
//! `{peer}` resolves changed, from a local `.conf/peers` read to
//! `GET /_internal-out/peer/{name}` on the separate `gitquarry-federation`
//! process. Unreachable/unconfigured federation means this whole view is
//! unavailable, same "federation is an optional component" framing every
//! other federation-backed core route already follows.

use super::remote_new_merge::render_new_remote_merge;
use super::remote_pulls::{render_remote_pull_detail, render_remote_pulls_list};
use crate::auth::web::login;
use crate::webui;
use crate::webui::federation_client::{self, CredentialLookup};
use crate::webui::repo::blame::render_blame;
use crate::webui::repo::blob::render_blob;
use crate::webui::repo::commit::render_commit;
use crate::webui::repo::log::render_log;
use crate::webui::repo::merges::NewMergeFormValues;
use crate::webui::repo::tree::render_tree;
use crate::webui::repo::{
    MAX_DIFF_BYTES, RECENT_LOG_LIMIT, SUMMARY_REFS_LIMIT, components, require_number, require_sha,
};
use crate::webui::{
    AppError, State_, effective_density, effective_locale, effective_theme, layout, layout_for_viewer, repo_link,
};
use anyhow::Result;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Redirect, Response};
use gitquarry_core::app::FederationLink;
use gitquarry_core::auth::entities::User;
use gitquarry_core::git;
use gitquarry_core::validate;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::remote_pulls as remote_pulls_t;
use gitquarry_wire::without_contents;
use std::collections::HashMap;
use std::path::Path as FsPath;

fn federation_unavailable(locale: Locale) -> AppError {
    AppError::not_found(anyhow::anyhow!(
        "{}",
        gitquarry_i18n::shared::repo::repo_not_found_in_bucket(locale, "federation")
    ))
}

/// Federation layer 2: browsing one specific repo of a linked peer
/// (`docs/federation-concept.md` capa 2). Deliberately a narrower view set
/// than [`crate::webui::repo::handler_repo`] (`summary`/`tree`/`blob`/`log`/`blame` only, no
/// `settings`/`releases`/`pulls`/`stats`/`compare`/`commit`) — none of those
/// have any meaning without a local `RepoConfig`/uid, and this repo has
/// neither until someone forks it (federation layer 2's other half).
///
/// A repo the peer doesn't list as public opens for its merge requests only,
/// and only when the peer accepts the viewer's credential ([`unlisted_merges`]).
///
/// An account over its rate of merge request views gets a 429.
pub(crate) async fn handler_remote_repo(
    State(ctx): State_,
    Path((peer_name, raw_repo)): Path<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let repo_name = validate::sanitize_path(&raw_repo).map_err(AppError::bad_request)?;
    let locale = effective_locale(&ctx, &headers).await;

    let Some(federation) = &ctx.federation else {
        return Err(federation_unavailable(locale));
    };
    let view = params.get("view").map_or("summary", String::as_str);
    let viewer = login::current_user(&ctx, &headers).await;
    // Counted before the peer or the repo is looked up, whatever they turn out
    // to be, so that being refused tells nothing about either.
    if MERGE_VIEWS.contains(&view)
        && let Some(viewer) = &viewer
        && !ctx.remote_merges_rate_limiter.check_authenticated(&viewer.username)
    {
        return Ok(AppError::over_rate_limit(locale));
    }
    let Some(peer) = federation_client::lookup_peer(federation, &peer_name).await else {
        return Err(AppError::not_found(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::repo::repo_not_found_in_bucket(locale, &peer_name)
        )));
    };
    if peer.banned {
        return Err(AppError::not_found(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::repo::repo_not_found_in_bucket(locale, &peer_name)
        )));
    }

    // Combined so every link `render_tree`/`render_blob`/`render_log`/
    // `render_blame`/their own internal breadcrumbs build (they only ever
    // take a plain `repo_name: &str`) stays under `/_remote/<peer>/<repo>`
    // for free — `repo_link` needed zero changes for this.
    let link_name = format!("_remote/{peer_name}/{repo_name}");

    // Only what the peer itself lists as public, so a name nobody published
    // never becomes a fetch or a directory here.
    if !peer_lists(federation, &peer_name, &repo_name).await {
        let body = match &viewer {
            Some(viewer) => {
                unlisted_merges(
                    federation, &peer_name, &repo_name, view, &params, viewer, &headers, locale,
                )
                .await
            }
            None => None,
        };
        let Some(body) = body else {
            return Err(AppError::not_found(anyhow::anyhow!(
                "{}",
                gitquarry_i18n::shared::repo::repo_not_found_in_bucket(locale, &repo_name)
            )));
        };
        let header = render_remote_header(&peer_name, &repo_name, &link_name, "", "merges", &["merges"]);
        let topnav = login::topnav(&ctx, &headers).await;
        return Ok(
            Html(layout_for_viewer(&ctx, &headers, &repo_name, &header, &body, &topnav, locale).await).into_response(),
        );
    }
    // A visitor reads what is already mirrored and never makes this server
    // fetch: fetching is outbound traffic and disk spent on someone's behalf,
    // so it takes an account.
    let mirror = match &viewer {
        Some(_) => ctx
            .open_remote_mirror_at(&peer_name, &peer.git_base_url, &repo_name)
            .await
            .map_err(|e| remote_fetch_error(e, &peer_name, &repo_name, locale))?,
        None => match ctx
            .open_existing_remote_mirror(&peer_name, &repo_name)
            .await
            .map_err(|e| remote_fetch_error(e, &peer_name, &repo_name, locale))?
        {
            Some(mirror) => mirror,
            None => {
                let here = format!("/_remote/{peer_name}/{repo_name}");
                return Ok(Redirect::to(&format!("/_login?return_to={}", webui::url_encode(&here))).into_response());
            }
        },
    };
    let topnav = login::topnav(&ctx, &headers).await;

    let Some(head) = git::browse::resolve_head(&mirror.path).await? else {
        let header = render_remote_header(&peer_name, &repo_name, &link_name, "", "summary", &TABS);
        let body =
            maud::html! { p { em { "Empty repo, or the peer hasn't pushed anything to it yet." } } }.into_string();
        return Ok(
            Html(layout_for_viewer(&ctx, &headers, &repo_name, &header, &body, &topnav, locale).await).into_response(),
        );
    };
    let default_rev = head.strip_prefix("refs/heads/").unwrap_or(&head);
    let rev = params.get("ref").map_or(default_rev, String::as_str);
    let path = params.get("path").map_or("", String::as_str);
    validate::validate_rev(rev).map_err(AppError::bad_request)?;
    validate::validate_tree_path(path).map_err(AppError::bad_request)?;

    let active_tab = match view {
        "log" | "commit" => "log",
        "summary" => "summary",
        "merges" | "merge" | "new_merge" => "merges",
        _ => "tree", // tree, blob, blame
    };
    let theme = effective_theme(&ctx, &headers).await;
    let density = effective_density(&ctx, &headers).await;
    let body = match view {
        "summary" => {
            render_remote_summary(
                &ctx,
                &mirror.path,
                &link_name,
                &peer_name,
                &repo_name,
                rev,
                viewer.as_ref(),
                &headers,
                locale,
            )
            .await?
        }
        "tree" => render_tree(&ctx, &mirror.path, &link_name, None, rev, path, locale).await?,
        "blob" => render_blob(&mirror.path, &link_name, None, rev, path, locale).await?,
        "log" => {
            let q = params.get("q").filter(|q| !q.is_empty()).map(String::as_str);
            if let Some(q) = q {
                validate::validate_query(q).map_err(AppError::bad_request)?;
            }
            let skip: usize = params.get("skip").and_then(|s| s.parse().ok()).unwrap_or(0);
            render_log(&ctx, &mirror.path, &link_name, None, rev, path, q, skip, locale).await?
        }
        // Not one of the three tabs (only reachable via a commit-table row's
        // own link, same as local `handler_repo`'s "commit" isn't a tab
        // either) — supported anyway so `commit_table`'s sha links, reused
        // unmodified, don't 400 with "unknown view".
        "commit" => {
            let sha = require_sha(&params, locale)?;
            let (info, diff, truncated) = git::browse::show_commit_capped(&mirror.path, sha, MAX_DIFF_BYTES).await?;
            render_commit(&ctx, &mirror.path, &link_name, &info, &diff, truncated, &headers).await?
        }
        // Federation layer 4's live PR-proxy tab — always a fresh call to
        // the peer's own API, never cached like the rest of this view
        // (`open_remote_mirror_at`'s synced git objects are). Resolved here
        // (not inside the render fns) so they take an explicit
        // `viewer`/`credential` like `render_remote_summary` already does.
        "merges" | "merge" | "new_merge" => {
            // These views call the peer's API on every visit, outbound
            // traffic a visitor must not be able to trigger.
            let Some(viewer) = &viewer else {
                let here = format!("/_remote/{peer_name}/{repo_name}?view={view}");
                return Ok(Redirect::to(&format!("/_login?return_to={}", webui::url_encode(&here))).into_response());
            };
            // A peer slow to answer would otherwise hold the mirror's lock
            // against a refresh, and every read queued behind that one.
            drop(mirror);
            let credential = federation_client::lookup_credential(federation, &peer_name, &viewer.uid).await;
            if view == "new_merge" {
                let values = NewMergeFormValues {
                    target_branch: default_rev,
                    ..Default::default()
                };
                let can_open = credential.is_some();
                render_new_remote_merge(&peer_name, &repo_name, can_open, &values, &headers, locale).into_string()
            } else {
                render_merges(
                    federation,
                    &peer.web_base_url,
                    credential.as_ref(),
                    &peer_name,
                    &repo_name,
                    view,
                    &params,
                    viewer,
                    &headers,
                    locale,
                )
                .await?
            }
        }
        "blame" => {
            if path.is_empty() {
                return Err(AppError::bad_request(anyhow::anyhow!(
                    "{}",
                    gitquarry_i18n::shared::repo::blame_requires_path(locale)
                )));
            }
            render_blame(&mirror.path, &link_name, None, rev, path, locale).await?
        }
        other => {
            return Err(AppError::bad_request(anyhow::anyhow!(
                "{}",
                gitquarry_i18n::shared::repo::unknown_view(locale, other)
            )));
        }
    };
    let header = render_remote_header(&peer_name, &repo_name, &link_name, rev, active_tab, &TABS);
    Ok(Html(layout(&repo_name, &header, &body, &topnav, theme, density, locale)).into_response())
}

/// The merge request views of a repo the peer doesn't list. The peer alone
/// knows whether it exists and who may see it, so it is asked with the
/// viewer's own credential, and nothing of the repo is mirrored here.
///
/// `None`, which the caller answers as a repo that doesn't exist, for every
/// other view, without a credential, and for any failure: telling a refusal
/// from an outage or a missing merge request would tell a name that exists
/// from one that doesn't. The peer's failures are in the log.
#[allow(clippy::too_many_arguments)]
async fn unlisted_merges(
    federation: &FederationLink,
    peer_name: &str,
    repo_name: &str,
    view: &str,
    params: &HashMap<String, String>,
    viewer: &User,
    headers: &HeaderMap,
    locale: Locale,
) -> Option<String> {
    if !MERGE_VIEWS.contains(&view) {
        return None;
    }
    let credential = federation_client::lookup_credential(federation, peer_name, &viewer.uid).await?;
    // The form alone asks nothing of the peer, so its place is taken by the list,
    // which the peer only gives to a credential that can see the repo.
    let asked = if view == "new_merge" { "merges" } else { view };
    let body = render_merges(
        federation,
        &credential.web_base_url,
        Some(&credential),
        peer_name,
        repo_name,
        asked,
        params,
        viewer,
        headers,
        locale,
    )
    .await
    .ok()?;
    if view == "new_merge" {
        let values = NewMergeFormValues::default();
        return Some(render_new_remote_merge(peer_name, repo_name, true, &values, headers, locale).into_string());
    }
    Some(body)
}

/// The merge request list, or one merge request when `view` is `merge`, read
/// from the peer. `web_base_url` is only used without a `credential`: that
/// one's own address wins, because federation bound the pair in one read, so
/// a peer re-linked since the caller looked it up can't receive a secret
/// minted for another link.
#[allow(clippy::too_many_arguments)]
async fn render_merges(
    federation: &FederationLink,
    web_base_url: &str,
    credential: Option<&CredentialLookup>,
    peer_name: &str,
    repo_name: &str,
    view: &str,
    params: &HashMap<String, String>,
    viewer: &User,
    headers: &HeaderMap,
    locale: Locale,
) -> Result<String, AppError> {
    let web_base_url = credential.map_or(web_base_url, |c| &c.web_base_url);
    let peer_api = gitquarry_core::peer_guard::check(web_base_url, federation.peer_transport)
        .await
        .map_err(|e| {
            tracing::warn!(target: "gitquarry_webui::remote_repo", peer = %peer_name, error = %format!("{e:#}"), "peer address refused");
            AppError::bad_request(anyhow::anyhow!("{}", remote_pulls_t::peer_address_refused(locale)))
        })?;
    let secret = credential.map(|c| c.secret.as_str());
    if view == "merge" {
        let number = require_number(params, locale)?;
        return render_remote_pull_detail(
            &peer_api,
            peer_name,
            repo_name,
            number,
            Some(viewer),
            secret,
            headers,
            locale,
        )
        .await;
    }
    let before = params
        .get("before")
        .map(|before| before.parse())
        .transpose()
        .map_err(|_| AppError::bad_request(anyhow::anyhow!("{}", remote_pulls_t::invalid_before_param(locale))))?;
    let link_name = format!("_remote/{peer_name}/{repo_name}");
    render_remote_pulls_list(&peer_api, repo_name, &link_name, before, secret, locale).await
}

/// Whether `peer_name` lists `repo_name` among its public repos, as
/// federation last read them (cached there for a minute). An unreachable
/// federation lists nothing.
async fn peer_lists(federation: &FederationLink, peer_name: &str, repo_name: &str) -> bool {
    federation_client::peer_repos(federation)
        .await
        .into_iter()
        .any(|(peer, repos)| peer == peer_name && repos.iter().any(|repo| repo.name == repo_name))
}

/// Every fetch slot taken is this server being busy, not a bad request. Any
/// other failure carries git's command line and the peer's address, which
/// the operator gets from the log and the visitor never sees.
fn remote_fetch_error(error: anyhow::Error, peer: &str, repo: &str, locale: Locale) -> AppError {
    if error
        .chain()
        .any(|cause| cause.is::<gitquarry_core::mirror::peer::PeerFetchBusy>())
    {
        return AppError::service_unavailable(error);
    }
    tracing::warn!(target: "gitquarry_webui::remote_repo", peer, repo, error = %without_contents(&error), "peer mirror unavailable");
    AppError::bad_request(anyhow::anyhow!("{}", remote_pulls_t::peer_unavailable(locale)))
}

/// The views about a peer's merge requests, which count against an account's
/// rate of them.
const MERGE_VIEWS: [&str; 3] = ["merges", "merge", "new_merge"];

/// The views in the header of a repo the peer lists; an unlisted one has only
/// the last.
const TABS: [&str; 4] = ["summary", "log", "tree", "merges"];

/// Minimal chrome for a remote repo page — deliberately not
/// `page_chrome::header_bar` (its 8-tab bar assumes local-only views like
/// `settings`/`releases`/`pulls`/`stats` that have no meaning here).
pub(super) fn render_remote_header(
    peer_name: &str,
    repo_name: &str,
    link_name: &str,
    rev: &str,
    active: &str,
    tabs: &[&str],
) -> String {
    maud::html! {
        table class="header" {
            tr { td class="main" { a href="/" { "GitQuarry" } " / " (peer_name) " / " (repo_name) " " span class="badge" { "remote" } } }
        }
        table class="tabs" {
            tr { td {
                @for (i, tab) in tabs.iter().enumerate() {
                    @if i > 0 { " | " }
                    a class=[(active == *tab).then_some("active")] href=(repo_link(link_name, tab, if matches!(*tab, "summary" | "merges") { "" } else { rev }).to_string()) { (tab) }
                }
            } }
        }
    }
    .into_string()
}

/// A remote repo's front page: branches/tags, recent commits, and — logged
/// in only, federation layer 2's other half — a fork-to-my-namespace form.
/// No README/clone-URLs/star-watch buttons (all tied to a local
/// `RepoConfig`/uid this repo doesn't have until forked).
#[allow(clippy::too_many_arguments)]
async fn render_remote_summary(
    ctx: &gitquarry_core::app::AppContext,
    bare_repo: &FsPath,
    link_name: &str,
    peer_name: &str,
    repo_name: &str,
    rev: &str,
    viewer: Option<&User>,
    headers: &HeaderMap,
    locale: Locale,
) -> Result<String, AppError> {
    let refs = git::browse::list_refs_detailed(bare_repo, "refs/").await?;
    let (branches, tags) = components::split_refs(refs);
    let recent = git::browse::log(bare_repo, rev, RECENT_LOG_LIMIT, None).await?;
    let avatars = components::commit_avatars(ctx, bare_repo, &recent).await?;
    let branch_avatars =
        components::ref_avatars(ctx, bare_repo, &branches[..branches.len().min(SUMMARY_REFS_LIMIT)]).await?;
    let tag_avatars = components::ref_avatars(ctx, bare_repo, &tags[..tags.len().min(SUMMARY_REFS_LIMIT)]).await?;
    Ok(maud::html! {
        (components::ref_table(link_name, &branches, SUMMARY_REFS_LIMIT, false, &branch_avatars, locale))
        @if !tags.is_empty() {
            (components::ref_table(link_name, &tags, SUMMARY_REFS_LIMIT, false, &tag_avatars, locale))
        }
        (components::commit_table(link_name, &recent, &avatars, locale))
        @if let Some(viewer) = viewer {
            (render_remote_fork_form(peer_name, repo_name, viewer, headers, locale))
        }
    }
    .into_string())
}

/// Forks straight to the viewer's own namespace — no group picker like
/// local `crate::webui::repo::summary::render_fork_form` offers: keeping this
/// one field-simple since `webui::fork::handler_fork_post` already supports a
/// group destination generically for whoever wants it via a direct form
/// post, this is just the common-case one-click path from the browse page.
fn render_remote_fork_form(
    peer_name: &str,
    repo_name: &str,
    viewer: &User,
    headers: &HeaderMap,
    locale: Locale,
) -> maud::Html {
    use gitquarry_i18n::web::repo::summary as t;
    let default_name = repo_name.rsplit('/').next().unwrap_or(repo_name);
    maud::html! {
        form method="post" action=(format!("/_fork/{}", webui::url_encode(repo_name))) class="fork-form" {
            (crate::webui::PreEscaped(webui::csrf_field(headers)))
            input type="hidden" name="peer" value=(peer_name);
            input type="hidden" name="source" value=(repo_name);
            input type="hidden" name="namespace" value=(viewer.username);
            input name="name" size="20" value=(default_name) placeholder=(t::fork_name_placeholder(locale));
            button type="submit" class="btn" { (webui::icons::fork()) " " (t::fork_to_button(locale, &viewer.username)) }
        }
    }
}

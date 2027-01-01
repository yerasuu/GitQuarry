//! `GET /{*repo}`: resolves the repo and renders the view its `?view=` names.

use super::MAX_DIFF_BYTES;
use super::access::{Opened, Purpose, can_view_repo, open_repo};
use super::activity::render_activity;
use super::blame::render_blame;
use super::blob::render_blob;
#[cfg(feature = "tracker")]
use super::board::render_board;
use super::commit::render_commit;
use super::compare::render_compare;
#[cfg(feature = "tracker")]
use super::issues::{
    IssueListQuery, IssueView, NewIssueDraft, NewIssuePage, default_kind_under, open_milestones, render_issue_detail,
    render_issues_list, render_new_issue_form,
};
use super::log::render_log;
use super::merges::{NewMergeFormValues, render_merge_detail, render_merges_list, render_new_merge_form};
#[cfg(feature = "tracker")]
use super::milestones::{render_milestone_detail, render_milestones_list};
use super::params::{require_number, require_sha, require_tag};
use super::refs::render_refs;
use super::releases::{render_release_detail, render_releases_list};
use super::stats::render_stats;
use super::summary::{render_about, render_clone_urls, render_language_bar, render_summary};
use super::tree::render_tree;
use crate::auth::web::{login, reauth};
use crate::settings::web::require_admin;
use crate::webui::compound_path::Compound;
#[cfg(feature = "tracker")]
use crate::webui::project_subnav;
use crate::webui::repo_settings::Authority;
use crate::webui::{
    AppError, HeaderExtras, State_, compound_path, effective_density, effective_locale, effective_theme, header_bar,
    layout, owner_is_linkable, render_repo_action_buttons, render_text_size_buttons, repo_label, repo_link,
    repo_settings, tracker_ui_active,
};
use anyhow::{Context, Result};
use axum::extract::{Path, Query, RawQuery, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Response};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::domain::repo_lookup::NamedRepo;
use gitquarry_core::{git, validate};
use std::collections::HashMap;

pub(crate) async fn handler_repo(
    State(ctx): State_,
    Path(raw_repo): Path<String>,
    Query(params): Query<HashMap<String, String>>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let locale = effective_locale(&ctx, &headers).await;

    // GitHub-style `.../blob/{branch...}/{path...}` embedded in the same
    // wildcard capture, tried first: a plain repo genuinely named that
    // whole combined string essentially never exists, so this only ever
    // "steals" requests that were never going to resolve as a plain repo
    // name anyway. See `compound_path`'s module doc for why the split can't
    // just assume a fixed segment count.
    let compound = match compound_path::resolve_compound_path(&ctx, &headers, &raw_repo, &["blob"]).await? {
        Compound::Path(compound) => Some(compound),
        Compound::Moved(now, rest) => return Ok(super::moved::redirect("", &now, &rest, raw_query.as_deref())),
        Compound::No => None,
    };
    if let Some(compound) = compound {
        let description = compound.config.description.clone();
        let topnav = login::topnav(&ctx, &headers).await;
        return render_repo_view(
            &ctx,
            &headers,
            compound.name,
            compound.resolved,
            compound.config,
            description.as_deref(),
            &topnav,
            compound.mirror,
            "blob",
            &compound.branch,
            &compound.path,
            &params,
            locale,
        )
        .await;
    }

    // Without this, `/..%2f..%2fetc` would be a filesystem path outside
    // mirrors_root and an arbitrary S3 prefix.
    let name = validate::sanitize_path(&raw_repo).map_err(AppError::bad_request)?;

    // Only serve repos that already exist in the bucket: otherwise any
    // request to a made-up path would create an empty bare mirror on disk.
    let not_found = || {
        AppError::not_found(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::repo::repo_not_found_in_bucket(locale, &name)
        ))
    };
    let view = params.get("view").map_or("about", String::as_str);
    let is_settings = view == "settings" || view.starts_with("settings_");
    let purpose = if is_settings { Purpose::Settings } else { Purpose::View };
    // Same response for one the viewer can't see as for one that doesn't exist: it
    // doesn't confirm a private repo is merely hidden vs. genuinely absent.
    let NamedRepo { resolved, config, .. } = match open_repo(&ctx, &headers, &name, purpose).await? {
        Opened::Repo(repo) => *repo,
        Opened::Moved(now) => return Ok(super::moved::redirect("", &now, &[], raw_query.as_deref())),
        Opened::Hidden => return Err(not_found()),
    };
    let description = config.description.clone();
    let description = description.as_deref();
    let owner = access::resolve_owner_display(ctx.backend().as_ref(), &ctx.cipher, config.owner.as_ref()).await?;
    let owner = owner.as_deref();

    if is_settings {
        // Open to more than its page is (`Purpose::Settings`): it's the only place
        // Private -> Public is reversible from, and (once logged in, if a
        // login method is configured — see the admin gate right below) this
        // is the trusted operator surface, not the anonymous-facing one.
        // Webhooks and required reviewers are the sections a repo's own
        // `Maintainer` may open, the latter because a refused merge sends
        // them there to take off a reviewer who can't approve any more:
        // every other section's GET stays admin-only. An `Owner` who isn't
        // one also gets the section the repo is deleted and restored from,
        // which is what its settings open on for them, and all there is of a
        // deleted repo's. A repo the caller
        // can't see answers a refusal as if it didn't exist, like any other
        // view: the login redirect or 403 would confirm it does.
        let me = login::current_user(&ctx, &headers).await;
        let hidden = repo_settings::hidden_by_deletion(&config, me.as_ref());
        let not_admin = me
            .as_ref()
            .filter(|user| !user.is_admin && matches!(view, "settings" | "settings_danger_zone"));
        let as_owner = match not_admin {
            Some(user) => {
                let backend = ctx.backend();
                access::can_manage_repo_members_for(backend.as_ref(), &ctx.cipher, &user.username, &name).await?
            }
            None => false,
        };
        let view = if as_owner { "settings_danger_zone" } else { view };
        let refused = if as_owner {
            None
        } else if matches!(view, "settings_webhooks" | "settings_reviewers") {
            repo_settings::require_repo_authority(&ctx, &headers, &name, Authority::Settings).await?
        } else {
            let refused = require_admin(&ctx, &headers, &format!("/{raw_repo}?view={view}")).await;
            // "Not an admin" misleads whoever also lacks the repo's own tier.
            if refused.is_some() && me.is_some() {
                repo_settings::require_repo_authority(&ctx, &headers, &name, Authority::Settings)
                    .await?
                    .or(refused)
            } else {
                refused
            }
        };
        if let Some(resp) = refused {
            if !can_view_repo(&ctx, &headers, &name, &config).await? {
                return Err(AppError::not_found(anyhow::anyhow!(
                    "{}",
                    gitquarry_i18n::shared::repo::repo_not_found_in_bucket(locale, &name)
                )));
            }
            return Ok(resp);
        }
        if hidden && !as_owner {
            return Err(AppError::not_found(anyhow::anyhow!(
                "{}",
                gitquarry_i18n::shared::repo::repo_not_found_in_bucket(locale, &name)
            )));
        }
        let topnav = login::topnav(&ctx, &headers).await;
        let density = effective_density(&ctx, &headers).await;
        let actions = render_repo_action_buttons(&ctx, &name, &resolved.uid, &headers).await;
        let header = header_bar(
            &name,
            "",
            "settings",
            HeaderExtras {
                description,
                display_name: config.display_name.as_deref(),
                archived: config.archived,
                visibility: config.visibility,
                branches: &[],
                menu_extra: &actions,
                below_header: "",
                sub_tabs: "",
                tracker_active: tracker_ui_active(&ctx),
                owner_linked: owner_is_linkable(&ctx, &headers, &name).await,
                locale,
            },
        );
        // A repo can't go to an account that can't be read.
        let users = access::list_all_users(&ctx.backend(), &ctx.cipher).await?.items;
        let group_names = access::list_group_names(ctx.backend().as_ref()).await?;
        let granted = access::list_repo_permissions(&ctx.backend(), &ctx.cipher, &resolved.uid).await?;
        let reviewers_without_grant =
            repo_settings::fetch_reviewers_without_grant(&ctx, &resolved.uid, &config, view).await?;
        let (manifest, _etag) = resolved.remote.get_manifest().await?;
        let mirrors_list = gitquarry_mirror_external::domain::list_with_etags(&ctx, &resolved.uid).await?;
        let unfinished_deletions = gitquarry_mirror_external::domain::unfinished_deletions(&ctx, &resolved.uid).await?;
        let mr_links_by_mirror = repo_settings::fetch_mr_links_by_mirror(&ctx, &resolved.uid, &mirrors_list).await?;
        let deletion_records = repo_settings::fetch_deletion_records(&ctx, &resolved.uid, &mirrors_list).await?;
        let forced_records = repo_settings::fetch_forced_records(&ctx, &resolved.uid, &mirrors_list).await?;
        let release_links = repo_settings::fetch_release_links(&ctx, &resolved.uid, &mirrors_list).await?;
        let release_trash = repo_settings::fetch_release_trash(&resolved).await?;
        let publish_mirrors_list = repo_settings::list_publish_mirrors(&ctx, &resolved.uid).await?;
        let on_replica = repo_settings::mirrors_on_replica(&ctx, view).await?;
        let webhooks_list = gitquarry_core::domain::webhook::list(&ctx, &resolved.uid).await?;
        let delivery_log = match params.get("deliveries").filter(|_| view == "settings_webhooks") {
            Some(raw) => match repo_settings::fetch_delivery_log(&ctx, &resolved.uid, raw).await? {
                Some(log) => Some(log),
                None => {
                    return Err(AppError::not_found(anyhow::anyhow!(
                        "{}",
                        gitquarry_i18n::web::webhooks::unknown_webhook(locale)
                    )));
                }
            },
            None => None,
        };
        let move_targets =
            repo_settings::MoveTargets::for_actor(&ctx, me.as_ref(), (&name, &resolved.uid), &users, &group_names)
                .await?;
        let body = repo_settings::render_settings_section(
            view,
            &name,
            &config,
            owner.unwrap_or(""),
            repo_settings::Namespaces {
                move_targets: &move_targets,
            },
            repo_settings::RepoState {
                manifest: &manifest,
                granted: &granted,
                reviewers_without_grant: &reviewers_without_grant,
                mirrors: &mirrors_list,
                unfinished_mirror_deletions: &unfinished_deletions,
                mr_links: &mr_links_by_mirror,
                deletion_records: &deletion_records,
                forced_records: &forced_records,
                release_links: &release_links,
                release_trash: &release_trash,
                publish_mirrors: &publish_mirrors_list,
                on_replica,
                webhooks: &webhooks_list,
                webhook_deliveries: delivery_log.as_ref(),
            },
            repo_settings::PageChrome {
                csrf: &crate::webui::csrf_field(&headers),
                message: None,
                publish_preview: None,
                mirror_diff: None,
                mirror_force: None,
                mirror_delete: None,
                webhook_secret: None,
                confirm: &reauth::Control::for_access_change(
                    &ctx,
                    &headers,
                    repo_settings::section_url(&name, view, delivery_log.as_ref()),
                )
                .await,
                may_purge: me.as_ref().is_none_or(|u| u.is_admin),
                open: repo_settings::OpenSections::to(&ctx, me.as_ref(), &name, &config).await?,
                retry: None,
                locale,
            },
        )
        .into_string();
        return Ok(Html(layout(
            &repo_label(&name, config.display_name.as_deref()),
            &header,
            &body,
            &topnav,
            effective_theme(&ctx, &headers).await,
            density,
            locale,
        ))
        .into_response());
    }

    let topnav = login::topnav(&ctx, &headers).await;
    let mirror = ctx.open_mirror_read(&resolved).await?;

    let head = git::browse::resolve_head(&mirror.path).await?;
    let (rev, path) = match &head {
        Some(head) => {
            let default_rev = head.strip_prefix("refs/heads/").unwrap_or(head);

            let rev = params.get("ref").map_or(default_rev, String::as_str);
            let path = params.get("path").map_or("", String::as_str);
            validate::validate_rev(rev).map_err(AppError::bad_request)?;
            validate::validate_tree_path(path).map_err(AppError::bad_request)?;
            (rev, path)
        }
        // The tracker keeps its data in the bucket, so these pages have something
        // to show before the first push.
        #[cfg(feature = "tracker")]
        None if TRACKER_VIEWS.contains(&view) => ("", ""),
        None => {
            let size = crate::webui::effective_text_size(&ctx, &headers).await;
            let density = effective_density(&ctx, &headers).await;
            let menu_extra = format!(
                "{} {}",
                render_repo_action_buttons(&ctx, &name, &resolved.uid, &headers).await,
                render_text_size_buttons(
                    &repo_link(&name, "about", "").to_string(),
                    size,
                    &crate::webui::csrf_field(&headers)
                ),
            );
            let header = header_bar(
                &name,
                "",
                "about",
                HeaderExtras {
                    description,
                    display_name: config.display_name.as_deref(),
                    archived: config.archived,
                    visibility: config.visibility,
                    branches: &[],
                    menu_extra: &menu_extra,
                    below_header: "",
                    sub_tabs: "",
                    tracker_active: tracker_ui_active(&ctx),
                    owner_linked: owner_is_linkable(&ctx, &headers, &name).await,
                    locale,
                },
            );
            let body = empty_repo_body(&ctx, &name, &headers).await?;
            return Ok(Html(layout(
                &repo_label(&name, config.display_name.as_deref()),
                &header,
                &body,
                &topnav,
                effective_theme(&ctx, &headers).await,
                density,
                locale,
            ))
            .into_response());
        }
    };

    render_repo_view(
        &ctx,
        &headers,
        name,
        resolved,
        config,
        description,
        &topnav,
        mirror,
        view,
        rev,
        path,
        &params,
        locale,
    )
    .await
}

/// Same as `super::issues::templates` allows one issue template: a larger file is
/// left out, not cut.
const MAX_TEMPLATE_BYTES: u64 = 64 * 1024;

/// Reads `filename` from the repo's default branch tree, if any — the
/// pre-fill source for `new_merge`'s description textarea
/// (`MERGE_REQUEST_TEMPLATE.md`, GitHub's own file name and root-level-only
/// location). `None` for a missing file, a repo with no default branch yet,
/// a file over [`MAX_TEMPLATE_BYTES`], or any git error — this is a
/// convenience, never something worth failing the new-MR page render over.
async fn read_repo_template(
    resolved: &gitquarry_core::app::ResolvedRepo,
    mirror_path: &std::path::Path,
    filename: &str,
) -> Option<String> {
    let (manifest, _etag) = resolved.remote.get_manifest().await.ok()?;
    let head = manifest.head?;
    let (sha, size) = git::browse::blob_id(mirror_path, &head, filename).await.ok()?;
    if size > MAX_TEMPLATE_BYTES {
        return None;
    }
    let (bytes, _cut) = git::browse::read_blob_capped(mirror_path, &sha, MAX_TEMPLATE_BYTES)
        .await
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Bundled args for [`render_tracker_view`] — one struct instead of the same
/// seven positional args threaded through five near-identical arms. Fields
/// only read by the `#[cfg(feature = "tracker")]` inner implementation —
/// the tracker-off build's stub never touches them, hence the `allow`.
#[cfg_attr(not(feature = "tracker"), allow(dead_code))]
struct RepoViewArgs<'a> {
    ctx: &'a AppContext,
    resolved: &'a gitquarry_core::app::ResolvedRepo,
    name: &'a str,
    mirror_path: &'a std::path::Path,
    params: &'a HashMap<String, String>,
    headers: &'a HeaderMap,
    locale: gitquarry_i18n::Locale,
}

#[cfg(feature = "tracker")]
const TRACKER_VIEWS: &[&str] = &["issues", "issue", "new_issue", "milestones", "milestone", "board"];

/// The issues/board/milestones views, split out of `render_repo_view`'s
/// `match view` so this whole group can become a no-op together once the
/// `tracker` feature (`docs/tracker-binary-split-concept.md`) is off — `None`
/// means `view` isn't one of these, and the caller falls through to the
/// existing `unknown_view` error exactly as it did before this split.
#[cfg(feature = "tracker")]
async fn render_tracker_view(view: &str, args: RepoViewArgs<'_>) -> Option<Result<String, AppError>> {
    if !TRACKER_VIEWS.contains(&view) {
        return None;
    }
    Some(render_tracker_view_inner(view, args).await)
}

#[cfg(not(feature = "tracker"))]
async fn render_tracker_view(_view: &str, _args: RepoViewArgs<'_>) -> Option<Result<String, AppError>> {
    None
}

/// The `column` the new-issue page was asked to file into, and its name; only
/// for whoever may place cards there.
#[cfg(feature = "tracker")]
async fn new_task_column(a: &RepoViewArgs<'_>, raw: &str) -> Result<(usize, String), AppError> {
    let index = raw
        .parse()
        .map_err(|_| AppError::bad_request(anyhow::anyhow!("invalid column {raw:?}")))?;
    let Some(me) = login::current_user(a.ctx, a.headers).await else {
        return Err(AppError::forbidden(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::repo::write_permission_required(a.locale)
        )));
    };
    let name = super::board::require_column(a.ctx, a.resolved, a.name, &me, index, None, a.locale).await?;
    Ok((index, name))
}

#[cfg(feature = "tracker")]
async fn render_tracker_view_inner(view: &str, a: RepoViewArgs<'_>) -> Result<String, AppError> {
    match view {
        "issues" => {
            let me = login::current_user(a.ctx, a.headers).await.map(|user| user.username);
            let query = IssueListQuery::from_params(a.params, me.as_deref(), a.locale)?;
            render_issues_list(a.ctx, a.resolved, a.name, &query, a.headers, a.locale).await
        }
        "issue" => {
            let number = require_number(a.params, a.locale)?;
            let view = IssueView::from_params(a.params);
            render_issue_detail(a.ctx, a.resolved, a.name, number, view, a.headers, a.locale).await
        }
        "new_issue" => {
            let (config, _etag) = a.resolved.remote.get_repo_config().await?;
            super::require_unarchived(&config, a.locale)?;
            let templates = super::issues::templates::load(a.resolved, a.mirror_path).await;
            let selected = a
                .params
                .get("template")
                .filter(|id| super::issues::templates::valid_id(id))
                .and_then(|id| templates.list.iter().find(|t| t.id == *id));
            let viewer = crate::webui::tracker_client::viewer(a.ctx, a.headers, a.resolved).await?;
            let (milestones, unreadable_milestones) = open_milestones(a.ctx, a.resolved, &viewer).await?;
            let param = |name: &str| a.params.get(name).map(String::as_str).filter(|v| !v.is_empty());
            let parent = param("parent").and_then(|raw| raw.parse::<u64>().ok());
            let mut kind = param("kind").map(str::to_string);
            let mut confidential_parent = None;
            if let (Some(number), Some(tracker)) = (parent, &a.ctx.tracker)
                // Only picks what the form starts on: the parent is checked when
                // it is filed.
                && let Ok(Some(parent)) = crate::webui::tracker_client::get_issue(tracker, &a.resolved.uid, &viewer, number).await
            {
                kind = kind.or_else(|| default_kind_under(&config, parent.kind.as_deref()));
                confidential_parent = parent.confidential.then_some(number);
            }
            let parent = parent.map(|n| n.to_string()).unwrap_or_default();
            let column = match param("column") {
                None => None,
                Some(raw) => Some(new_task_column(&a, raw).await?),
            };
            let page = NewIssuePage {
                repo_name: a.name,
                templates: &super::issues::templates::NewIssueTemplates {
                    legacy: templates.legacy.as_deref(),
                    list: &templates.list,
                    selected,
                },
                draft: NewIssueDraft {
                    kind: kind.as_deref(),
                    parent: &parent,
                    milestone: param("milestone").and_then(|raw| raw.parse().ok()),
                    column: column.as_ref().map(|(index, name)| (*index, name.as_str())),
                    confidential: confidential_parent.is_some() || param("confidential") == Some("1"),
                    confidential_parent,
                    ..NewIssueDraft::default()
                },
                config: &config,
                milestones: &milestones,
                unreadable_milestones,
                logged_in: login::current_user(a.ctx, a.headers).await.is_some(),
                error: None,
            };
            Ok(render_new_issue_form(&page, a.headers, a.locale).into_string())
        }
        "milestone" => {
            let number = require_number(a.params, a.locale)?;
            let show_closed = a.params.get("status").is_some_and(|status| status == "closed");
            let viewer = crate::webui::tracker_client::viewer(a.ctx, a.headers, a.resolved).await?;
            render_milestone_detail(a.ctx, a.resolved, &viewer, a.name, number, show_closed, a.locale).await
        }
        "milestones" => render_milestones_list(a.ctx, a.resolved, a.name, a.headers, a.locale).await,
        "board" => render_board(a.ctx, a.resolved, a.name, a.headers, a.params, a.locale).await,
        _ => unreachable!("checked by TRACKER_VIEWS above"),
    }
}

/// The shared HTML-rendering tail once a repo, its config, an open mirror,
/// and a view/rev/path are all known — reached either the normal way
/// (`handler_repo`'s `?view=`/`?ref=`/`?path=` dispatch) or via a
/// GitHub-style `.../blob/{branch}/{path}` compound URL, which resolves all
/// of the same inputs by a different route (see `compound_path`).
#[allow(clippy::too_many_arguments)]
async fn render_repo_view(
    ctx: &AppContext,
    headers: &HeaderMap,
    name: String,
    resolved: gitquarry_core::app::ResolvedRepo,
    config: gitquarry_core::storage::entities::RepoConfig,
    description: Option<&str>,
    topnav: &str,
    mirror: gitquarry_core::app::Mirror,
    view: &str,
    rev: &str,
    path: &str,
    params: &HashMap<String, String>,
    locale: gitquarry_i18n::Locale,
) -> Result<Response, AppError> {
    // See `page_chrome::tracker_ui_active`'s own doc comment: `true` only
    // when both `feature = "tracker"` is compiled in *and* `[tracker]` is
    // actually configured for this deploy — either alone isn't enough.
    let tracker_active = tracker_ui_active(ctx);
    let active_tab = match view {
        "log" | "commit" => "log",
        "refs" | "compare" => "refs",
        "stats" => "stats",
        "about" | "activity" => "about",
        "summary" => "summary",
        "releases" | "release" => "releases",
        "issues" | "issue" | "new_issue" | "milestones" | "milestone" | "merges" | "merge" | "new_merge" | "board"
            if tracker_active =>
        {
            "issues"
        }
        "merges" | "merge" | "new_merge" => "merges",
        _ => "tree", // tree, blob, blame
    };
    // Which of the "issues" tab's own sub-nav entries to highlight — see
    // `page_chrome::project_subnav`'s own doc comment on why issues/merges/
    // board/milestones share one top-level tab now. Only meaningful when
    // `active_tab == "issues"`, which — per the match above — only happens
    // when `tracker_active`; the sole reader (`sub_tabs` below) is itself
    // `#[cfg(feature = "tracker")]`-gated, same as `project_subnav` it calls.
    #[cfg(feature = "tracker")]
    let active_sub = match view {
        "merges" | "merge" | "new_merge" => "merges",
        "board" => "board",
        "milestones" | "milestone" => "milestones",
        _ => "issues",
    };
    let density = effective_density(ctx, headers).await;
    let menu_extra = if active_tab == "about" {
        let size = crate::webui::effective_text_size(ctx, headers).await;
        format!(
            "{} {}",
            render_repo_action_buttons(ctx, &name, &resolved.uid, headers).await,
            render_text_size_buttons(
                &repo_link(&name, "about", rev).to_string(),
                size,
                &crate::webui::csrf_field(headers)
            ),
        )
    } else {
        render_repo_action_buttons(ctx, &name, &resolved.uid, headers).await
    };
    // Fetched once, rendered twice (`below_header` here and `render_about`'s
    // own sidebar copy below) — not gated on density the way it used to be,
    // so a density flip can hide/show whichever copy applies with pure CSS
    // (`.header-lang`/`.sidebar-lang` in style/*.css) instead of needing a
    // reload to pick the other one up. Still about-only: every other tab
    // never pays for this walk at all.
    let languages = if active_tab == "about" {
        git::browse::language_stats(&mirror.path, rev).await?
    } else {
        Vec::new()
    };
    let below_header = if active_tab == "about" {
        maud::html! { div class="header-lang" { (render_language_bar(&languages, locale)) } }.into_string()
    } else {
        String::new()
    };
    #[cfg(feature = "tracker")]
    let sub_tabs = if active_tab == "issues" {
        project_subnav(&name, active_sub, locale).into_string()
    } else {
        String::new()
    };
    #[cfg(not(feature = "tracker"))]
    let sub_tabs = String::new();
    // Cheap (`for-each-ref`, no history walk) compared to `language_stats`
    // above, so unlike that one this runs on every tab, not just summary —
    // the ref switcher next to the title is meant to work from wherever
    // you already are, not just the refs tab.
    let branches = git::browse::branch_names(&mirror.path).await?;
    let header = header_bar(
        &name,
        rev,
        active_tab,
        HeaderExtras {
            description,
            display_name: config.display_name.as_deref(),
            archived: config.archived,
            visibility: config.visibility,
            branches: &branches,
            menu_extra: &menu_extra,
            below_header: &below_header,
            sub_tabs: &sub_tabs,
            tracker_active,
            owner_linked: owner_is_linkable(ctx, headers, &name).await,
            locale,
        },
    );

    let theme = effective_theme(ctx, headers).await;
    let body = match view {
        "about" => render_about(ctx, &resolved, &mirror.path, &name, rev, &config, headers, &languages).await?,
        "summary" => render_summary(ctx, &mirror.path, &name, rev, headers).await?,
        "activity" => render_activity(ctx, &mirror.path, &name, rev, locale).await?,
        "refs" => render_refs(ctx, &mirror.path, &name, config.archived, headers, None, locale).await?,
        "tree" => {
            render_tree(
                ctx,
                &mirror.path,
                &name,
                config.display_name.as_deref(),
                rev,
                path,
                locale,
            )
            .await?
        }
        "blob" => render_blob(&mirror.path, &name, config.display_name.as_deref(), rev, path, locale).await?,
        "log" => {
            let q = params.get("q").filter(|q| !q.is_empty()).map(String::as_str);
            if let Some(q) = q {
                validate::validate_query(q).map_err(AppError::bad_request)?;
            }
            let skip: usize = params.get("skip").and_then(|s| s.parse().ok()).unwrap_or(0);
            render_log(
                ctx,
                &mirror.path,
                &name,
                config.display_name.as_deref(),
                rev,
                path,
                q,
                skip,
                locale,
            )
            .await?
        }
        "commit" => {
            let sha = require_sha(params, locale)?;
            let (info, diff, truncated) = git::browse::show_commit_capped(&mirror.path, sha, MAX_DIFF_BYTES).await?;
            render_commit(ctx, &mirror.path, &name, &info, &diff, truncated, headers).await?
        }
        "compare" => {
            let base = params
                .get("base")
                .context(gitquarry_i18n::shared::repo::missing_base_param(locale))
                .map_err(AppError::bad_request)?;
            let head = params
                .get("head")
                .context(gitquarry_i18n::shared::repo::missing_head_param(locale))
                .map_err(AppError::bad_request)?;
            validate::validate_rev(base).map_err(AppError::bad_request)?;
            validate::validate_rev(head).map_err(AppError::bad_request)?;
            render_compare(ctx, &mirror.path, &name, base, head, headers, locale).await?
        }
        "stats" => render_stats(&mirror.path, rev, locale).await?,
        "releases" => render_releases_list(ctx, &resolved, &name, headers).await?,
        "release" => {
            let tag = require_tag(params, locale)?;
            render_release_detail(ctx, &resolved, &name, tag, headers, locale).await?
        }
        "merges" => {
            let status = params.get("status").map(String::as_str).unwrap_or("open");
            let q = params.get("q").filter(|q| !q.is_empty()).map(String::as_str);
            if let Some(q) = q {
                validate::validate_query(q).map_err(AppError::bad_request)?;
            }
            render_merges_list(ctx, &resolved, &name, status, q, headers, locale).await?
        }
        "merge" => {
            let number = require_number(params, locale)?;
            render_merge_detail(ctx, &resolved, &name, &mirror.path, number, params, headers, locale).await?
        }
        "new_merge" => {
            super::require_unarchived(&config, locale)?;
            let refs = git::list_refs(&mirror.path).await?;
            let ref_names: Vec<&str> = refs.iter().filter_map(|r| r.strip_prefix("refs/heads/")).collect();
            let template = read_repo_template(&resolved, &mirror.path, "MERGE_REQUEST_TEMPLATE.md").await;
            render_new_merge_form(
                &name,
                &resolved.uid,
                &ref_names,
                template.as_deref(),
                NewMergeFormValues {
                    source_repo: "",
                    source_branch: "",
                    target_branch: "",
                    title: "",
                    description: "",
                    error: None,
                },
                headers,
                locale,
            )
            .into_string()
        }
        "blame" => {
            if path.is_empty() {
                return Err(AppError::bad_request(anyhow::anyhow!(
                    "{}",
                    gitquarry_i18n::shared::repo::blame_requires_path(locale)
                )));
            }
            render_blame(&mirror.path, &name, config.display_name.as_deref(), rev, path, locale).await?
        }
        other => match render_tracker_view(
            other,
            RepoViewArgs {
                ctx,
                resolved: &resolved,
                name: &name,
                mirror_path: &mirror.path,
                params,
                headers,
                locale,
            },
        )
        .await
        {
            Some(body) => body?,
            None => {
                return Err(AppError::bad_request(anyhow::anyhow!(
                    "{}",
                    gitquarry_i18n::shared::repo::unknown_view(locale, other)
                )));
            }
        },
    };
    // The browser tab reads the repo's public name, same as the heading —
    // the slug is already in the url right next to it.
    let title = repo_label(&name, config.display_name.as_deref());
    Ok(Html(layout(&title, &header, &body, topnav, theme, density, locale)).into_response())
}

/// `git push` never happened yet (see [`git::browse::resolve_head`]) — same
/// clone URL table [`render_clone_urls`] shows on a non-empty repo's
/// summary tab, plus the actual command to push an existing local repo
/// into it. `git push -u origin HEAD` instead of `... origin main`: it
/// pushes whatever branch is currently checked out under its own name and
/// sets it as upstream, so it doesn't need to guess "main" vs "master" vs
/// anything else the pusher happens to be using.
pub(super) async fn empty_repo_body(ctx: &AppContext, name: &str, headers: &HeaderMap) -> Result<String, AppError> {
    let clone_urls = render_clone_urls(ctx, name, headers).await?;
    Ok(maud::html! {
        p { em { "Empty repo: nothing pushed yet." } }
        (clone_urls)
        h4 { "push an existing repo" }
        pre class="diff" { "git remote add origin <one of the URLs above>\ngit push -u origin HEAD" }
    }
    .into_string())
}

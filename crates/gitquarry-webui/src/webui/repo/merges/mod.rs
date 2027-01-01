//! The `merges`/`merge`/`new_merge` views (merge requests, same-repo or
//! cross-fork — see `domain::merge_request`'s own doc comment). The
//! `/_merges*` mutation handlers those views' forms POST to live in
//! [`handlers`]: top-level routes, not nested under the repo's own
//! `/{*repo}` path — same shape as `/_releases` (`super::releases`'s doc
//! comment explains why: that path is a full-path catch-all already bound
//! to one POST handler, so a second mutation action set needs its own
//! literal route, taking the repo's full name as a hidden form field
//! instead of a path segment).

use super::components::{commit_table, side_by_side_diff};
use super::composer;
use crate::auth::web::login;
use crate::webui::PreEscaped;
use crate::webui::{
    AppError, DiffView, csrf_field, effective_diff_view, render_diff_view_buttons, repo_link, url_encode,
};
use axum::http::HeaderMap;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::entities::User;
use gitquarry_core::domain;
use gitquarry_core::storage::merge_requests::{MergeRequestMeta, MrReview, MrStatus, ReviewVerdict};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::merges as t;
#[cfg(feature = "tracker")]
use gitquarry_wire::authorship::Whose;
use gitquarry_wire::without_contents;
use maud::{Html, html};

pub(in crate::webui::repo) fn status_label(status: MrStatus, locale: Locale) -> String {
    match status {
        MrStatus::Open => t::open_status(locale),
        MrStatus::Closed => t::closed_status(locale),
        MrStatus::Merged => t::merged_status(locale),
    }
}

/// `styler` badge variant for the merges-list status pill: open is
/// `.badge.ok`, merged is `.badge.info` (`--info` is already aliased to
/// this project's own `--link` blue, see `light.css`/`dark.css`), closed
/// stays the neutral bare `.badge`.
pub(in crate::webui::repo) fn status_badge_class(status: MrStatus) -> &'static str {
    match status {
        MrStatus::Open => "badge ok",
        MrStatus::Closed => "badge",
        MrStatus::Merged => "badge info",
    }
}

/// What to show when the MR can't fast-forward cleanly: which files
/// collide, and the exact commands to resolve it locally.
///
/// Everything here used to be a `400` page thrown by the merge handler,
/// which meant the one moment a reader most needs the file list is the one
/// moment they get taken off the page — and a reload lost it entirely.
/// It's part of the MR now, visible before anyone presses merge.
///
/// The instructions are deliberately the plain git ones rather than a
/// button: this web UI never writes repository content (see
/// `webui`'s own module doc), so resolving a conflict is a local
/// operation, and pretending otherwise would be the one place the UI
/// promised an edit it can't perform.
fn render_conflict_notice(
    repo_name: &str,
    mr: &gitquarry_core::storage::merge_requests::MergeRequestMeta,
    paths: &[String],
    locale: Locale,
) -> Html {
    html! {
        div class="alert alert-warn" {
            span class="alert-body" {
                strong { (t::conflicts_heading(locale)) }
                " " (t::conflicts_intro(locale, mr.target_branch.as_str()))
            }
        }
        ul class="conflict-paths" {
            @for path in paths {
                li { code { (path) } }
            }
        }
        details class="conflict-help" {
            summary { (t::conflicts_howto_summary(locale)) }
            pre { (conflict_commands(repo_name, mr)) }
        }
    }
}

/// The copy-pasteable resolution sequence. `repo_name` only appears in a
/// comment line, never interpolated into a shell word that could run —
/// nothing here is executed by the server, but a repo name reaching a
/// `pre` block is still untrusted text, and `maud` escapes it on the way
/// out.
fn conflict_commands(repo_name: &str, mr: &gitquarry_core::storage::merge_requests::MergeRequestMeta) -> String {
    format!(
        "# {repo_name}\n\
         git fetch origin\n\
         git switch {source}\n\
         git merge origin/{target}\n\
         # resolve the files listed above, then:\n\
         git add -A && git commit\n\
         git push origin {source}\n",
        source = mr.source_branch,
        target = mr.target_branch,
    )
}

/// Status line + close/reopen/merge buttons + merged-by paragraph, factored
/// out of [`render_merge_detail`] so the close/reopen/merge handlers can
/// return just this fragment (wrapped in `#mr-actions`, see the `data-async`
/// forms below) after an async submit — closing an MR changes all of this
/// at once (status text, which button shows next, whether the merged-by
/// line appears), not just one button's own label the way star/watch/theme
/// do, so the whole block has to refresh together.
#[allow(clippy::too_many_arguments)]
fn render_mr_actions(
    mr: &gitquarry_core::storage::merge_requests::MergeRequestMeta,
    can_manage: bool,
    can_merge: bool,
    is_same_repo: bool,
    source_branch_protected: bool,
    fast_forwardable: bool,
    repo_name: &str,
    repo_uid: &gitquarry_core::storage::uid::Uid,
    csrf_html: &str,
    notice: Option<&str>,
    locale: Locale,
) -> Html {
    html! {
        div id="mr-actions" {
            @if let Some(notice) = notice {
                div class="alert alert-warn" role="alert" { span class="alert-body" { (notice) } }
            }
            p class="muted" {
                (status_label(mr.status, locale))
                @if mr.is_draft && mr.status == MrStatus::Open {
                    " " span class="badge warn" { (t::draft_badge(locale)) }
                }
            }
            @if can_manage {
                @match mr.status {
                    MrStatus::Open => {
                        form method="post" action=(mutation_url("close", repo_name)) class="inline-form" data-async data-async-target="#mr-actions" data-confirm=(t::close_confirm(locale, mr.number, &mr.title)) {
                            (PreEscaped(csrf_html))
                            input type="hidden" name="number" value=(mr.number);
                            input type="hidden" name="repo_uid" value=(repo_uid);
                            button type="submit" { (t::close_button(locale)) }
                        }
                        " "
                        @if mr.is_draft {
                            form method="post" action=(mutation_url("mark_ready", repo_name)) class="inline-form" data-async data-async-target="#mr-actions" {
                                (PreEscaped(csrf_html))
                                input type="hidden" name="number" value=(mr.number);
                            input type="hidden" name="repo_uid" value=(repo_uid);
                                button type="submit" { (t::mark_ready_button(locale)) }
                            }
                        } @else {
                            form method="post" action=(mutation_url("mark_draft", repo_name)) class="inline-form" data-async data-async-target="#mr-actions" {
                                (PreEscaped(csrf_html))
                                input type="hidden" name="number" value=(mr.number);
                            input type="hidden" name="repo_uid" value=(repo_uid);
                                button type="submit" { (t::mark_draft_button(locale)) }
                            }
                        }
                    }
                    MrStatus::Closed => {
                        form method="post" action=(mutation_url("reopen", repo_name)) class="inline-form" data-async data-async-target="#mr-actions" {
                            (PreEscaped(csrf_html))
                            input type="hidden" name="number" value=(mr.number);
                            input type="hidden" name="repo_uid" value=(repo_uid);
                            button type="submit" { (t::reopen_button(locale)) }
                        }
                    }
                    MrStatus::Merged => {}
                }
            }
            @if can_merge && !mr.is_draft && mr.status == MrStatus::Open {
                form method="post" action=(mutation_url("merge", repo_name)) class="inline-form" data-async data-async-target="#mr-actions" data-confirm=(if is_same_repo && !source_branch_protected { t::merge_confirm_with_branch_delete(locale, mr.number, &mr.title) } else { t::merge_confirm(locale, mr.number, &mr.title) }) {
                    (PreEscaped(csrf_html))
                    input type="hidden" name="number" value=(mr.number);
                            input type="hidden" name="repo_uid" value=(repo_uid);
                    label for="merge-strategy" class="muted" { (t::merge_strategy_label(locale)) }
                    select id="merge-strategy" name="strategy" {
                        option value="Merge" { (t::merge_strategy_merge_option(locale)) }
                        option value="Squash" { (t::merge_strategy_squash_option(locale)) }
                        option value="Rebase" { (t::merge_strategy_rebase_option(locale)) }
                        // Disabled rather than hidden when the branches have
                        // diverged: an option that silently disappears reads
                        // as "this forge can't do that", where a greyed one
                        // says "not for this merge request, right now".
                        option value="FastForward" disabled[!fast_forwardable] {
                            (t::merge_strategy_fast_forward_option(locale))
                            @if !fast_forwardable { " " (t::merge_strategy_fast_forward_unavailable(locale)) }
                        }
                    }
                    @if is_same_repo && !source_branch_protected {
                        label {
                            input type="checkbox" name="delete_branch" value="1";
                            " " (t::delete_branch_checkbox_label(locale))
                        }
                    }
                    button type="submit" { (t::merge_button(locale)) }
                }
            }
            @if let MrStatus::Merged = mr.status {
                p class="muted" {
                    (t::merged_by_prefix(locale))
                    (mr.merged_by.as_deref().unwrap_or(""))
                    (t::merged_by_middle(locale))
                    (mr.merged_at.as_deref().unwrap_or(""))
                }
                @if let Some(sha) = &mr.merge_commit_sha {
                    p class="muted" { (t::merge_commit_prefix(locale)) code { (gitquarry_core::validate::short_sha(sha)) } }
                }
            }
        }
    }
}

fn verdict_label(verdict: ReviewVerdict, locale: Locale) -> String {
    match verdict {
        ReviewVerdict::Approved => t::approved_verdict(locale),
        ReviewVerdict::ChangesRequested => t::changes_requested_verdict(locale),
        ReviewVerdict::Commented => t::commented_verdict(locale),
    }
}

/// The review thread plus its collapsed [`domain::merge_request::counted_reviews`]
/// state, and — for a logged-in viewer — the submit form. The verdict
/// options offered depend on whether the viewer authored the MR: an author
/// can only leave a neutral review (`domain::merge_request::add_review`
/// rejects anything else regardless of what this form offered).
/// `bodies` holds one pre-rendered body per entry of `reviews`, in the same
/// order. `head_sha` is the source head the page's diff
/// shows: approvals count against it, and the form sends it back as the
/// head the reviewer saw.
#[allow(clippy::too_many_arguments)]
fn render_reviews(
    reviews: &[MrReview],
    unreadable: usize,
    split: &domain::merge_request::CountedReviews,
    bodies: &[String],
    head_sha: Option<&str>,
    repo_name: &str,
    repo_uid: &gitquarry_core::storage::uid::Uid,
    number: u64,
    viewer: Option<&User>,
    mr: &MergeRequestMeta,
    headers: &HeaderMap,
    locale: Locale,
) -> Html {
    let summary = &split.counted;
    let is_discounted = |review: &MrReview| match review.verdict {
        ReviewVerdict::Approved => split.discounted.approved_by.contains(&review.author),
        ReviewVerdict::ChangesRequested => split.discounted.changes_requested_by.contains(&review.author),
        ReviewVerdict::Commented => false,
    };
    // As `add_review` decides it, which refuses too an author that can't be told.
    let is_own_mr = viewer.is_some_and(|viewer| mr.signature().whose(&viewer.account()) != Whose::Others);

    html! {
        h4 { (t::reviews_heading(locale)) }
        @if !summary.approved_by.is_empty() {
            p class="muted" { (t::approved_by_prefix(locale)) (summary.approved_by.join(", ")) }
        }
        @if !summary.changes_requested_by.is_empty() {
            p class="muted" { (t::changes_requested_by_prefix(locale)) (summary.changes_requested_by.join(", ")) }
        }
        @if reviews.is_empty() && unreadable == 0 {
            p class="muted" { (t::no_reviews_hint(locale)) }
        }
        @for (i, review) in reviews.iter().enumerate() {
            div class="commit-meta" {
                p class="muted" {
                    strong { (review.author) } " " (verdict_label(review.verdict, locale)) " — " (review.created_at)
                    // With no head to compare against (the branch is gone)
                    // every review would read as outdated, which says
                    // nothing; the marker is for a branch that moved on.
                    @if head_sha.is_some() && !domain::merge_request::review_is_current(review, head_sha) {
                        " — " em { (t::outdated_review_marker(locale)) }
                        @if let Some(sha) = &review.head_sha {
                            " " code { (gitquarry_core::validate::short_sha(sha)) }
                        }
                    }
                    @if is_discounted(review) {
                        " — " em { (t::review_without_grant_marker(locale)) }
                    }
                }
                @if !review.body.is_empty() {
                    div class="readme plain" { (PreEscaped(&bodies[i])) }
                }
            }
        }
        @if viewer.is_some() {
            form method="post" action=(mutation_url("review", repo_name)) {
                (PreEscaped(csrf_field(headers)))
                input type="hidden" name="repo_uid" value=(repo_uid);
                input type="hidden" name="number" value=(number);
                input type="hidden" name="head_sha" value=(head_sha.unwrap_or(""));
                @if is_own_mr {
                    p class="muted" { (t::own_merge_request_review_hint(locale)) }
                    input type="hidden" name="verdict" value="commented";
                } @else {
                    p {
                        label for="mr-review-verdict" { (t::review_verdict_label(locale)) " " }
                        select name="verdict" id="mr-review-verdict" {
                            option value="commented" { (t::commented_verdict(locale)) }
                            option value="approved" { (t::approved_verdict(locale)) }
                            option value="changes_requested" { (t::changes_requested_verdict(locale)) }
                        }
                    }
                }
                label class="sr-only" for="mr-review-body" { (t::comments_heading(locale)) }
                (composer::composer_textarea("mr-review-body", "body", repo_name, ""))
                p { button type="submit" { (t::submit_review_button(locale)) } }
            }
        }
    }
}

/// Same shape as `issues::status_tabs` — a "closed" tab intentionally
/// includes `Merged` too (matches GitHub's own MR list: the "closed" tab
/// shows merged MRs with a purple badge rather than splitting into a third
/// tab), so it maps to "not open" here, not `MrStatus::Closed` alone.
fn status_tabs(repo_name: &str, status: &str, q: Option<&str>, locale: Locale) -> Html {
    let q_suffix = q.map(|q| format!("&q={}", url_encode(q))).unwrap_or_default();
    let tabs: Vec<(&str, String, String)> = [
        ("open", t::open_status(locale)),
        ("closed", t::closed_status(locale)),
        ("all", t::all_status_filter(locale)),
    ]
    .into_iter()
    .map(|(id, label)| {
        (
            id,
            format!("/{}?view=merges&status={id}{q_suffix}", url_encode(repo_name)),
            label,
        )
    })
    .collect();
    html! {
        // `.subnav`: stacks directly under the main tabs bar's own row --
        // see `style/*.css`'s own doc comment on `table.tabs.subnav`. No
        // hamburger toggle (`tab_links`'s own `toggle: None`) -- only 3
        // entries, already reads fine as a short always-visible stack on
        // mobile.
        table class="tabs subnav" {
            tr {
                td { (crate::webui::tab_links(None, &tabs, status)) }
            }
        }
    }
}

/// `status` narrows to `"open"`/`"closed"` (the latter meaning "not open",
/// see [`status_tabs`]), anything else (including `"all"`) shows every MR.
/// `q`, when given, further keeps only MRs whose title or description
/// contains it (case-insensitive) — same substring-`retain()` shape
/// `issues::render_issues_list`'s own `q` filter already uses.
pub(super) async fn render_merges_list(
    ctx: &AppContext,
    target: &ResolvedRepo,
    repo_name: &str,
    status: &str,
    q: Option<&str>,
    headers: &HeaderMap,
    locale: Locale,
) -> Result<String, AppError> {
    let filter = match status {
        "open" => domain::merge_request::StatusFilter::Open,
        "closed" => domain::merge_request::StatusFilter::NotOpen,
        _ => domain::merge_request::StatusFilter::All,
    };
    let found = domain::merge_request::search(ctx, target, filter, q).await?;
    let mrs = found.items;
    let avatars = gitquarry_core::auth::access::avatar_content_types(
        &ctx.backend(),
        &ctx.cipher,
        mrs.iter().map(|mr| mr.author.clone()),
    )
    .await?;
    let archived = target.remote.get_repo_config().await?.0.archived;
    let can_open = !archived && login::current_user(ctx, headers).await.is_some();
    // Same `Developer`+ bar `can_merge` already gates a single MR's merge
    // button on — a bulk selection can span MRs opened by different
    // authors, so this checks the one thing true (or not) for the whole
    // batch, same reasoning `issues::require_developer_permission` uses.
    let can_bulk_manage = !archived && can_merge(ctx, headers, repo_name).await?;
    let narrowed = q.is_some() || status != "open";
    let no_matches_hint = if narrowed {
        t::no_matches_hint(locale)
    } else {
        t::no_merges_yet_hint(locale)
    };
    let csrf_html = csrf_field(headers);

    Ok(html! {
        (status_tabs(repo_name, status, q, locale))
        (super::components::unreadable_notice(found.unreadable, t::unreadable_merges_warning, locale))
        div class="list-toolbar" {
            form method="get" action=(format!("/{}", url_encode(repo_name))) {
                input type="hidden" name="view" value="merges";
                input type="hidden" name="status" value=(status);
                input name="q" value=(q.unwrap_or("")) placeholder=(t::search_merges_placeholder(locale));
                button type="submit" { (t::search_button(locale)) }
            }
            @if can_open {
                a class="btn" href=(format!("/{}?view=new_merge", url_encode(repo_name))) { (t::new_merge_button(locale)) }
            }
        }
        @if can_bulk_manage {
            form method="post" action=(mutation_url("bulk", repo_name)) data-confirm=(t::bulk_apply_confirm(locale)) {
                (PreEscaped(&csrf_html))
                input type="hidden" name="repo_uid" value=(target.uid);
                div class="table-scroll" {
                table class="list" {
                    tr {
                        th {}
                        th { (t::number_column(locale)) } th { (t::title_column(locale)) } th { (t::status_column(locale)) } th { (t::author_column(locale)) }
                    }
                    @if mrs.is_empty() {
                        tr { td colspan="5" { div class="empty-state" { div class="empty-state-title" { (no_matches_hint) } } } }
                    }
                    @for mr in &mrs {
                        tr {
                            td { @if mr.status != MrStatus::Merged { input type="checkbox" name="numbers" value=(mr.number); } }
                            td { (mr.number) }
                            td { a href=(repo_link(repo_name, "merge", "").number(mr.number).to_string()) { (mr.title) } }
                            td { span class=(status_badge_class(mr.status)) { (status_label(mr.status, locale)) } }
                            td { (crate::webui::identicon::account_avatar(&mr.author, avatars.get(&mr.author).map(String::as_str))) " " (mr.author) }
                        }
                    }
                }
                }
                @if !mrs.is_empty() {
                    p {
                        select name="action" {
                            option value="close" { (t::bulk_close_option(locale)) }
                            option value="reopen" { (t::bulk_reopen_option(locale)) }
                        }
                        button type="submit" { (t::bulk_apply_button(locale)) }
                    }
                }
            }
        } @else {
            div class="table-scroll" {
            table class="list" {
                tr { th { (t::number_column(locale)) } th { (t::title_column(locale)) } th { (t::status_column(locale)) } th { (t::author_column(locale)) } }
                @if mrs.is_empty() {
                    tr { td colspan="4" { div class="empty-state" { div class="empty-state-title" { (no_matches_hint) } } } }
                }
                @for mr in &mrs {
                    tr {
                        td { (mr.number) }
                        td { a href=(repo_link(repo_name, "merge", "").number(mr.number).to_string()) { (mr.title) } }
                        td { span class=(status_badge_class(mr.status)) { (status_label(mr.status, locale)) } }
                        td { (crate::webui::identicon::account_avatar(&mr.author, avatars.get(&mr.author).map(String::as_str))) " " (mr.author) }
                    }
                }
            }
            }
        }
        // See `issues::render_issues_list`'s matching comment: `.btn` on a
        // plain `<a>` (a GET navigation, not a mutation). No `milestones`
        // cross-link here anymore -- `page_chrome::project_subnav` (this
        // tab's own sub-nav, rendered above) already covers that.
    }
    .into_string())
}

/// A GET form (linkable/bookmarkable, unlike the settings tab's POST forms) —
/// same shape as `compare::render_compare_form`, with every branch as options
/// on both source and target, free text also works (`validate_rev` at the
/// handler is the real gate).
/// `template` is `MERGE_REQUEST_TEMPLATE.md`'s content from the repo's
/// default branch, if the file exists — pre-fills the description textarea
/// the same way GitHub's own MR template does, editable/clearable before
/// submit like any other pre-filled form field, never enforced at the
/// handler.
/// Values to redisplay after a rejected `POST /_merges/create/{repo}`
/// (bad rev, no diff,
/// ...) — all `""`/`None` for the plain GET landing, same
/// [`render_new_merge_form`] either way so a failure just shows the reason
/// next to the still-filled-in form instead of losing it.
#[derive(Default)]
pub(crate) struct NewMergeFormValues<'a> {
    pub(crate) source_repo: &'a str,
    pub(crate) source_branch: &'a str,
    pub(crate) target_branch: &'a str,
    pub(crate) title: &'a str,
    pub(crate) description: &'a str,
    pub(crate) error: Option<&'a str>,
}

/// The POST target for one merge-request mutation on one repo.
///
/// The repo is a path segment, not a hidden form field: a rejected submit
/// renders in the POST response (that's what keeps the typed title and
/// description), so this URL is what the browser is left holding, and it
/// has to say which repo it belongs to. The action comes first and the
/// repo last for the same reason `raw::handler_raw_plain`'s routes do — a
/// catch-all has to be the final segment, and a repo whose namespace
/// happened to be `merge` must not be able to look like one.
fn mutation_url(action: &str, repo_name: &str) -> String {
    format!("/_merges/{action}/{}", url_encode(repo_name))
}

pub(super) fn render_new_merge_form(
    repo_name: &str,
    repo_uid: &gitquarry_core::storage::uid::Uid,
    ref_names: &[&str],
    template: Option<&str>,
    values: NewMergeFormValues<'_>,
    headers: &HeaderMap,
    locale: Locale,
) -> Html {
    let description = if values.description.is_empty() {
        template.unwrap_or("")
    } else {
        values.description
    };
    let hidden = html! { input type="hidden" name="repo_uid" value=(repo_uid); };
    new_merge_form(
        &mutation_url("create", repo_name),
        Some(repo_name),
        &hidden,
        ref_names,
        &NewMergeFormValues { description, ..values },
        headers,
        locale,
    )
}

/// The form for a merge request on this instance or, from
/// [`crate::webui::remote_new_merge`], on a peer. `hidden` is what tells `action`
/// which repo it is for.
pub(crate) fn new_merge_form(
    action: &str,
    repo_name: Option<&str>,
    hidden: &Html,
    ref_names: &[&str],
    values: &NewMergeFormValues<'_>,
    headers: &HeaderMap,
    locale: Locale,
) -> Html {
    html! {
        h3 { (t::new_merge_heading(locale)) }
        @if let Some(msg) = values.error {
            p class="alert alert-err" { (msg) }
        }
        div class="card card-pad" {
        form method="post" action=(action) class="form-grid" {
            (PreEscaped(csrf_field(headers)))
            (hidden)
            div class="field wide" {
                label for="mr-source-repo" { (t::source_repo_label(locale)) }
                input name="source_repo" size="30" placeholder=(t::source_repo_placeholder(locale)) value=(values.source_repo) id="mr-source-repo";
            }
            div class="field" {
                label for="mr-source-branch" { (t::source_branch_label(locale)) }
                input list="merge-refs" name="source_branch" size="30" required value=(values.source_branch) id="mr-source-branch";
            }
            div class="field" {
                label for="mr-target-branch" { (t::target_branch_label(locale)) }
                input list="merge-refs" name="target_branch" size="30" required value=(values.target_branch) id="mr-target-branch";
            }
            div class="field wide" {
                label for="mr-title" { (t::title_label(locale)) }
                input name="title" size="40" value=(values.title) id="mr-title";
            }
            div class="field wide" {
                label for="mr-description" { (t::description_label(locale)) }
                @match repo_name {
                    Some(repo_name) => {
                        (composer::composer_textarea("mr-description", "description", repo_name, values.description))
                    }
                    None => textarea name="description" id="mr-description" rows="6" cols="60" { "\n" (values.description) },
                }
            }
            datalist id="merge-refs" {
                @for name in ref_names {
                    option value=(name) { (name) }
                }
            }
            p class="wide" { button type="submit" { (t::create_merge_button(locale)) } }
        }
        }
        @if repo_name.is_some() {
            (composer::composer_script(locale))
        }
    }
}

/// `true` if the current session can close/reopen this MR: its own author,
/// or `Developer`+ on the repo — the actual mutation handlers below
/// re-check this themselves rather than trusting that a form was only ever
/// shown to someone entitled to submit it.
async fn can_manage(
    ctx: &AppContext,
    headers: &HeaderMap,
    repo_name: &str,
    mr: &MergeRequestMeta,
) -> Result<bool, AppError> {
    let Some(user) = login::current_user(ctx, headers).await else {
        return Ok(false);
    };
    if mr.signature().is_of(&user.account()) {
        return Ok(true);
    }
    let perm = gitquarry_core::auth::access::effective_permission_for_user(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &user,
        repo_name,
    )
    .await?;
    Ok(domain::merge_request::may_manage(mr, &user, perm))
}

/// `true` if the current session can merge this MR: `Developer`+ on the
/// repo, no author exemption — opening an MR only needs view access, but
/// landing it on the target branch is a write to that branch, same bar
/// every other write to this repo already has.
async fn can_merge(ctx: &AppContext, headers: &HeaderMap, repo_name: &str) -> Result<bool, AppError> {
    let Some(user) = login::current_user(ctx, headers).await else {
        return Ok(false);
    };
    let perm = gitquarry_core::auth::access::effective_permission_for_user(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &user,
        repo_name,
    )
    .await?;
    Ok(domain::merge_request::may_merge(perm))
}

/// Same `#[allow]` every other multi-source webui view carries
/// (`remote_merges::render_remote_merge_detail`, `repo::handler_repo`): the
/// params are all genuinely independent request inputs, and bundling them
/// into a struct only to unpack it at the single call site buys nothing.
#[allow(clippy::too_many_arguments)]
pub(super) async fn render_merge_detail(
    ctx: &AppContext,
    target: &ResolvedRepo,
    repo_name: &str,
    git_dir: &std::path::Path,
    number: u64,
    params: &std::collections::HashMap<String, String>,
    headers: &HeaderMap,
    locale: Locale,
) -> Result<String, AppError> {
    let Some(mr) = domain::merge_request::get(ctx, target, number).await? else {
        return Err(AppError::not_found(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::merge_request::merge_request_not_found(locale, number)
        )));
    };
    let repo_uid = &target.uid;
    let (target_config, _etag) = target.remote.get_repo_config().await?;
    let archived = target_config.archived;
    let can_manage = !archived && can_manage(ctx, headers, repo_name, &mr).await?;
    let can_merge = !archived && can_merge(ctx, headers, repo_name).await?;
    let label_colors: std::collections::HashMap<&str, &str> = target_config
        .labels
        .iter()
        .map(|l| (l.name.as_str(), l.color.as_str()))
        .collect();
    let d = domain::merge_request::diff(ctx, target, git_dir, &mr, super::MAX_DIFF_BYTES).await?;
    // Only for an open MR anyone may merge: on a closed one the whole merge
    // form is absent, so the probe would be a `git merge-base` spawn for an
    // answer nothing renders.
    let fast_forwardable = if mr.status == MrStatus::Open && can_merge {
        domain::merge_request::fast_forwardable(ctx, target, git_dir, &mr).await?
    } else {
        false
    };
    // Only for an open MR: a merged or closed one has nothing left to
    // merge, so the probe would be a `git merge-tree` spawn per render for
    // an answer nobody can act on.
    let conflicts = if mr.status == MrStatus::Open {
        domain::merge_request::conflicts(ctx, target, git_dir, &mr).await?
    } else {
        None
    };
    let commit_avatars = super::components::commit_avatars(ctx, git_dir, &d.commits).await?;
    let listed_comments = domain::merge_request::list_readable_comments(ctx, target, number).await?;
    let listed_reviews = domain::merge_request::list_readable_reviews(ctx, target, number).await?;
    let unreadable_comments = listed_comments.unreadable;
    let unreadable_reviews = listed_reviews.unreadable;
    let comments = listed_comments.items;
    let reviews: Vec<_> = listed_reviews.items.into_iter().map(|(_key, review)| review).collect();
    let counted = domain::merge_request::counted_reviews(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &target.uid,
        &target_config.full_name,
        &reviews,
        d.head_sha.as_deref(),
    )
    .await?;
    // Only the forms ask who is looking, and an archived repo gets none.
    let viewer = if archived {
        None
    } else {
        login::current_user(ctx, headers).await
    };
    let logged_in = viewer.is_some();
    let diff_view = effective_diff_view(headers);
    let return_to = repo_link(repo_name, "merge", "").number(mr.number).to_string();

    // Only the unified view can place a comment on a line (see
    // `annotated_diff`'s own doc comment) — in the split view every anchored
    // comment stays unplaced and shows up in the flat thread below instead.
    // Rendered up front, and for the whole comment list rather than just the
    // anchored ones: which comments the diff actually places is decided
    // inside `annotated_diff::render`, and it indexes into this by the same
    // position, so the two have to line up one-for-one.
    // One lookup for the description, the thread and the reviews together, so
    // what the page costs doesn't grow with them.
    let bodies: Vec<&str> = std::iter::once(mr.description.as_str())
        .chain(comments.iter().map(|(_, c)| c.body.as_str()))
        .chain(reviews.iter().map(|r| r.body.as_str()))
        .collect();
    #[cfg(feature = "tracker")]
    let seen_by = crate::webui::tracker_client::viewer(ctx, headers, target).await?;
    #[cfg(not(feature = "tracker"))]
    let seen_by = gitquarry_wire::tracker::Viewer::public();
    let mentions = super::components::resolve_number_mentions(ctx, target, &seen_by, repo_name, &bodies).await;
    let mut markdown = crate::webui::markdown::ThreadMarkdown::new(&mentions);
    let description_html = markdown.render(&mr.description);
    let comment_bodies: Vec<String> = comments.iter().map(|(_, c)| markdown.render(&c.body)).collect();
    let review_htmls: Vec<String> = reviews.iter().map(|r| markdown.render(&r.body)).collect();

    let active_anchor = annotated_diff::active_anchor(params);
    let annotated = match diff_view {
        DiffView::Unified => Some(annotated_diff::render(
            &d.diff,
            &comments,
            &annotated_diff::View {
                comment_bodies: &comment_bodies,
                repo_name,
                repo_uid,
                number: mr.number,
                can_comment: logged_in,
                active: active_anchor.as_ref(),
                viewer: viewer.as_ref(),
                can_moderate: can_merge,
                headers,
                locale,
            },
        )),
        DiffView::Split => None,
    };
    let placed = annotated.as_ref().map(|a| &a.placed);
    // Kept as indexes, not just the pairs: `comment_bodies` is keyed by
    // position in `comments`, so this is what lets the flat thread reuse the
    // bodies already rendered above instead of rendering them a second time.
    let thread_indexes: Vec<usize> = comments
        .iter()
        .enumerate()
        .filter(|(index, _)| !placed.is_some_and(|placed| placed.contains(index)))
        .map(|(index, _)| index)
        .collect();
    let thread: Vec<_> = thread_indexes.iter().map(|&index| &comments[index]).collect();

    // A cross-fork MR's source branch lives on a different repo — resolve
    // that repo's current display name (best-effort: a deleted fork, or one
    // this viewer may not see listed, falls back to its raw uid, same dangling-fork tolerance
    // `webui::repo::summary::render_summary`'s `forked_from` link already has)
    // so the source shows as `owner/name:branch`, not a bare branch name
    // that'd otherwise look same-repo.
    let source_label = if mr.source_repo == target.uid {
        mr.source_branch.clone()
    } else {
        let repo_label = match super::listable_repo(ctx, headers, &mr.source_repo).await? {
            Some(source) => crate::webui::repo_label(&source.full_name, source.display_name.as_deref()),
            None => mr.source_repo.to_string(),
        };
        format!("{repo_label}:{}", mr.source_branch)
    };
    // Milestones are owned by the optional `gitquarry-tracker` crate
    // (`docs/tracker-binary-split-concept.md`) — computed as a cfg'd binding
    // before the `html!` macro below (maud can't take `#[cfg]` inside a
    // fragment), empty/no-op when tracker is off. This also means a
    // tracker-off build skips an otherwise-unconditional `list` round-trip
    // on every MR render.
    // A tracker that is down costs the page only what comes from it, so the
    // rest, the edit form included, stays usable.
    #[cfg(feature = "tracker")]
    let mut tracker_down = false;
    #[cfg(not(feature = "tracker"))]
    let tracker_down = false;
    #[cfg(feature = "tracker")]
    let (milestone_title, milestone_field): (Option<String>, Html) = match &ctx.tracker {
        Some(tracker) => match crate::webui::tracker_client::list_milestones(tracker, &target.uid, &seen_by).await {
            Ok(listed) => {
                let unreadable = listed.unreadable;
                let milestones = listed.items;
                let title = mr
                    .milestone
                    .and_then(|number| super::milestones::milestone_name(&milestones, unreadable, number));
                // The one it already holds stays selectable even when closed;
                // otherwise saving this form would silently clear it.
                let selectable: Vec<_> = milestones
                    .into_iter()
                    .filter(|m| {
                        m.status == gitquarry_wire::tracker::MilestoneStatus::Open || mr.milestone == Some(m.number)
                    })
                    .collect();
                (
                    title,
                    html! {
                        div class="field" {
                            label for="mr-edit-milestone" { (t::milestone_label(locale)) }
                            (super::milestones::render_milestone_select(Some("mr-edit-milestone"), &selectable, unreadable, mr.milestone, locale))
                            (super::components::unreadable_notice(
                                unreadable,
                                gitquarry_i18n::web::repo::milestones::unreadable_milestones_warning,
                                locale,
                            ))
                        }
                    },
                )
            }
            Err(e) => {
                tracing::warn!(target: "gitquarry_webui::merges", repo = %target.uid, error = %without_contents(&e), "couldn't list the milestones of a merge request page");
                tracker_down = true;
                (
                    mr.milestone.map(|number| format!("#{number}")),
                    // The form posts back what the merge request holds, which
                    // the handler accepts without asking the tracker.
                    html! { @if let Some(number) = mr.milestone { input type="hidden" name="milestone" value=(number); } },
                )
            }
        },
        // `[tracker]` compiled in but not configured for this deploy —
        // same "skip the cross-read entirely" tolerance the compiled-out
        // branch below already has.
        None => (None, html! {}),
    };
    #[cfg(not(feature = "tracker"))]
    let (milestone_title, milestone_field): (Option<String>, Html) = (None, html! {});
    #[cfg(feature = "tracker")]
    let mentioned_in = match &ctx.tracker {
        Some(tracker) => {
            match crate::webui::tracker_client::merge_request_mentions(tracker, &target.uid, &seen_by, mr.number).await
            {
                Ok(mentions) => html! {
                    (super::components::unreadable_notice(
                        mentions.unreadable,
                        gitquarry_i18n::web::repo::issues::unreadable_links_warning,
                        locale,
                    ))
                    (super::issues::render_mentioned_in(&mentions.mentioned_in, repo_name, locale))
                },
                Err(e) => {
                    tracing::warn!(target: "gitquarry_webui::merges", repo = %target.uid, error = %without_contents(&e), "couldn't read the issues mentioning a merge request");
                    tracker_down = true;
                    html! {}
                }
            }
        }
        None => html! {},
    };
    #[cfg(not(feature = "tracker"))]
    let mentioned_in = html! {};
    #[cfg(feature = "tracker")]
    let linked_issues = match &ctx.tracker {
        Some(tracker) => match linked_issues::load(tracker, target, &seen_by, &mr).await {
            Ok(section) => {
                section.map(|section| section.render(repo_name, repo_uid.as_str(), can_manage, headers, locale))
            }
            Err(e) => {
                tracing::warn!(target: "gitquarry_webui::merges", repo = %target.uid, error = %without_contents(&e), "couldn't read the issues linked to a merge request");
                tracker_down = true;
                None
            }
        },
        None => None,
    };
    #[cfg(not(feature = "tracker"))]
    let linked_issues: Option<Html> = None;
    let thread_htmls: Vec<String> = thread_indexes
        .iter()
        .map(|&index| comment_bodies[index].clone())
        .collect();

    let has_meta = !mr.labels.is_empty()
        || !mr.assignees.is_empty()
        || !mr.requested_reviewers.is_empty()
        || milestone_title.is_some();
    Ok(html! {
        h3 { "!" (mr.number) " " (mr.title) }
        p class="muted" {
            code { (source_label) } " -> " code { (mr.target_branch) }
        }
        p class="muted" { (t::opened_by_prefix(locale)) (mr.author) (t::opened_by_middle(locale)) (mr.created_at) }
        div class=(if has_meta { "mr-top" } else { "mr-top no-side" }) {
            div class="mr-top-main" {
            @if tracker_down {
                p class="alert alert-warn" role="status" {
                    (t::tracker_unavailable_notice(locale))
                    @if mr.status == MrStatus::Open { ". " (t::tracker_unavailable_merge_notice(locale)) }
                }
            }
            @if !mr.description.is_empty() {
                div class="readme plain" { (PreEscaped(&description_html)) }
            }
            (mentioned_in)
            @if let Some(section) = &linked_issues { (section) }
            @if let Some(paths) = &conflicts {
                (render_conflict_notice(repo_name, &mr, paths, locale))
            }
            (render_mr_actions(
                &mr,
                can_manage,
                can_merge,
                mr.source_repo == target.uid,
                mr.source_repo == target.uid && target_config.protected_branches.contains(mr.source_branch.as_str()),
                fast_forwardable,
                repo_name,
                repo_uid,
                &csrf_field(headers),
                None,
                locale,
            ))

            @if can_manage && mr.status == MrStatus::Open {
                details class="mr-edit" {
                summary { (t::edit_metadata_heading(locale)) }
                form method="post" action=(mutation_url("edit_metadata", repo_name)) class="form-grid" {
                    (PreEscaped(csrf_field(headers)))
                    input type="hidden" name="number" value=(mr.number);
                                input type="hidden" name="repo_uid" value=(repo_uid);
                    div class="field wide" {
                        label for="mr-edit-title" { (t::title_label(locale)) }
                        input name="title" size="40" value=(mr.title) id="mr-edit-title";
                    }
                    div class="field wide" {
                        label for="mr-edit-description" { (t::description_label(locale)) }
                        (composer::composer_textarea("mr-edit-description", "description", repo_name, &mr.description))
                    }
                    div class="field" {
                        label for="mr-edit-labels" { (t::labels_label(locale)) }
                        input name="labels" size="40" value=(mr.labels.join(", ")) placeholder=(t::labels_placeholder(locale)) id="mr-edit-labels";
                    }
                    div class="field" {
                        label for="mr-edit-assignees" { (t::assignees_label(locale)) }
                        input name="assignees" size="40" value=(mr.assignees.join(", ")) placeholder=(t::assignees_placeholder(locale)) id="mr-edit-assignees";
                    }
                    div class="field" {
                        label for="mr-edit-reviewers" { (t::reviewers_label(locale)) }
                        input name="reviewers" size="40" value=(mr.requested_reviewers.join(", ")) placeholder=(t::reviewers_placeholder(locale)) id="mr-edit-reviewers";
                    }
                    (milestone_field)
                    p class="wide" { button type="submit" { (t::save_button(locale)) } }
                }
                }
            }
            }
            @if has_meta {
                aside class="mr-side" {
            @if !mr.labels.is_empty() {
                p {
                    @for name in &mr.labels {
                        (super::components::label_pill(name, label_colors.get(name.as_str()).copied().unwrap_or("#999999")))
                        " "
                    }
                }
            }
            @if !mr.assignees.is_empty() {
                p class="muted" { (t::assignees_label(locale)) ": " (mr.assignees.join(", ")) }
            }
            @if !mr.requested_reviewers.is_empty() {
                p class="muted" { (t::reviewers_label(locale)) ": " (mr.requested_reviewers.join(", ")) }
            }
            @if let Some(title) = &milestone_title {
                p class="muted" { (t::milestone_label(locale)) ": " (title) }
            }
                }
            }
        }

        @if d.commits.is_empty() {
            p class="muted" { (t::no_commits_hint(locale)) }
        } @else {
            (commit_table(repo_name, &d.commits, &commit_avatars, locale))
        }
        @if !d.stat.trim().is_empty() {
            div class="scroll-x" { pre class="diff" { (d.stat) } }
        }
        @if d.truncated {
            p class="muted" {
                (gitquarry_i18n::web::repo::components::diff_truncated(locale, super::MAX_DIFF_BYTES >> 10))
            }
        }
        p { (PreEscaped(render_diff_view_buttons(&return_to, diff_view, locale))) }
        @match &annotated {
            Some(annotated) => div class="scroll-x" { (annotated.markup) },
            None => div class="scroll-x full-bleed" { (side_by_side_diff(&d.diff)) },
        }

        (super::components::unreadable_notice(
            unreadable_comments + unreadable_reviews,
            t::unreadable_mr_thread_warning,
            locale,
        ))
        (render_reviews(&reviews, unreadable_reviews, &counted, &review_htmls, d.head_sha.as_deref(), repo_name, repo_uid, mr.number, viewer.as_ref(), &mr, headers, locale))

        h4 { (t::comments_heading(locale)) }
        @if thread.is_empty() && unreadable_comments == 0 {
            p class="muted" { (t::no_comments_hint(locale)) }
        }
        @for (i, (comment_id, comment)) in thread.iter().enumerate() {
            div class="commit-meta" {
                p class="muted" {
                    strong { (comment.author) } " — " (comment.created_at)
                    @if let Some(anchor) = &comment.anchor {
                        " — " (t::line_comment_prefix(locale)) code { (anchor.path) ":" (anchor.line) }
                    }
                }
                div class="readme plain" { (PreEscaped(&thread_htmls[i])) }
                @let is_comment_author = viewer.as_ref().is_some_and(|viewer| comment.signature().is_of(&viewer.account()));
                (super::components::comment_edit_delete_controls(
                    "/_merges",
                    repo_name,
                    repo_uid,
                    mr.number,
                    comment_id,
                    &comment.body,
                    is_comment_author,
                    is_comment_author || can_merge,
                    headers,
                    locale,
                ))
            }
        }
        @if logged_in {
            form method="post" action=(mutation_url("comment", repo_name)) {
                (PreEscaped(csrf_field(headers)))
                input type="hidden" name="number" value=(mr.number);
                            input type="hidden" name="repo_uid" value=(repo_uid);
                label class="sr-only" for="mr-comment-body" { (t::comments_heading(locale)) }
                (composer::composer_textarea("mr-comment-body", "body", repo_name, ""))
                p { button type="submit" { (t::comment_button(locale)) } }
            }
        }
        (composer::composer_script(locale))
    }
    .into_string())
}

mod annotated_diff;
mod handlers;
#[cfg(feature = "tracker")]
mod linked_issues;

#[cfg(feature = "tracker")]
pub(crate) use linked_issues::handler_linked_issues_post;

pub(crate) use handlers::{
    handler_bulk_post, handler_close_post, handler_comment_delete_post, handler_comment_edit_post,
    handler_comment_post, handler_create_get, handler_create_post, handler_edit_metadata_post, handler_mark_draft_post,
    handler_mark_ready_post, handler_merge_post, handler_mutation_get, handler_reopen_post, handler_review_post,
};

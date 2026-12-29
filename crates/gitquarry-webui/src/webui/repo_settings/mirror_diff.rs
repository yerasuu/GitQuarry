//! "View difference" for a diverged ref of an external mirror (#295): the
//! `view_mirror_diff` action and the panel it renders above the mirrors tab.
//! The fetch, the comparison and every limit are
//! `gitquarry_mirror_external::divergence`'s; nothing here reads git.
//!
//! A POST with CSRF and Owner tier like every other mirror action, although
//! it changes nothing: it makes this server open a connection to the forge
//! with the mirror's token, which a cross-site GET must not be able to
//! trigger. Follow-ups (the next page, one file's diff) carry the two shas the
//! panel showed, so they describe those commits or refuse.

use super::{FlashOutcome, RepoConfForm};
use crate::webui::PreEscaped;
use crate::webui::{AppError, repo_link};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::validate::short_sha;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::mirror_diff as t;
use gitquarry_mirror_external::access::{SyncDirection, cap_error};
use gitquarry_mirror_external::divergence::{
    ChangeKind, CommitPage, DiffLimits, DiffPath, Divergence, DivergenceRefused, FileDiff, FileSummary, MirrorRefName,
    Offsets, Pins, RefSide, Side, TagKind, Workspace,
};
use gitquarry_mirror_external::domain;
use gitquarry_wire::without_contents;
use maud::{Html, html};

/// A difference just computed, rendered in the response to the click that
/// asked for it and never stored.
pub(crate) struct ShownDiff {
    mirror_id: String,
    mirror_label: String,
    /// Which sides the force buttons under the panel may offer.
    mirror_direction: SyncDirection,
    divergence: Divergence,
    offsets: Offsets,
    file: Option<ShownFile>,
}

struct ShownFile {
    side: Side,
    path: String,
    diff: FileDiff,
}

fn refused_text(refused: &DivergenceRefused, locale: Locale) -> String {
    match refused {
        DivergenceRefused::OutOfScope => t::refused_out_of_scope(locale),
        DivergenceRefused::MissingLocal => t::refused_missing_local(locale),
        DivergenceRefused::MissingRemote => t::refused_missing_remote(locale),
        DivergenceRefused::Moved(Side::Local) => t::refused_moved_local(locale),
        DivergenceRefused::Moved(Side::Remote) => t::refused_moved_remote(locale),
        DivergenceRefused::FetchTooLarge => t::refused_too_large(locale),
        DivergenceRefused::FetchTimedOut => t::refused_timed_out(locale),
    }
}

/// What the form asked for, every field checked before anything reaches the
/// forge.
struct Request {
    ref_name: MirrorRefName,
    pins: Option<(String, String)>,
    offsets: Offsets,
    file: Option<(Side, DiffPath)>,
}

fn parse_offset(raw: &str) -> Option<usize> {
    match raw.trim() {
        "" => Some(0),
        n => n.parse().ok(),
    }
}

fn parse_request(form: &RepoConfForm) -> Option<Request> {
    let ref_name = form.diff_ref.parse().ok()?;
    let pins = match (form.diff_local_sha.as_str(), form.diff_remote_sha.as_str()) {
        ("", "") => None,
        (local, remote) => {
            gitquarry_core::validate::validate_sha(local).ok()?;
            gitquarry_core::validate::validate_sha(remote).ok()?;
            Some((local.to_string(), remote.to_string()))
        }
    };
    let offsets = Offsets {
        local: parse_offset(&form.diff_local_offset)?,
        remote: parse_offset(&form.diff_remote_offset)?,
    };
    let file = match form.diff_path.as_str() {
        "" => None,
        // A file's diff is only ever asked for from a panel already shown,
        // so it is always about the commits that panel named.
        _ if pins.is_none() => return None,
        path => Some((form.diff_side.parse().ok()?, path.parse().ok()?)),
    };
    Some(Request {
        ref_name,
        pins,
        offsets,
        file,
    })
}

/// Dispatches `view_mirror_diff`.
pub(super) async fn view_diff(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    form: &RepoConfForm,
    locale: Locale,
) -> Result<(FlashOutcome, Option<ShownDiff>), AppError> {
    let Some((mirror, _etag)) = domain::get(ctx, &resolved.uid, &form.mirror_id)
        .await
        .map_err(AppError::from)?
    else {
        return Err(AppError::not_found(anyhow::anyhow!("no such mirror")));
    };
    let Some(request) = parse_request(form) else {
        return Ok((FlashOutcome::Invalid(t::invalid_request(locale)), None));
    };
    let pins = request.pins.as_ref().map(|(local, remote)| Pins { local, remote });
    let shown = async {
        let workspace = Workspace::open(ctx, resolved, &mirror, &request.ref_name, pins, DiffLimits::default()).await?;
        let divergence = workspace.summary(request.offsets).await?;
        let file = match &request.file {
            Some((side, path)) => Some(ShownFile {
                side: *side,
                path: path.as_str().to_string(),
                diff: workspace.file_diff(*side, path).await?,
            }),
            None => None,
        };
        anyhow::Ok(ShownDiff {
            mirror_id: mirror.id.clone(),
            mirror_label: mirror.display_name(),
            mirror_direction: mirror.direction,
            divergence,
            offsets: request.offsets,
            file,
        })
    }
    .await;
    match shown {
        Ok(shown) => Ok((FlashOutcome::Ok(t::computed(locale)), Some(shown))),
        Err(e) => Ok((
            FlashOutcome::Invalid(match e.downcast_ref::<DivergenceRefused>() {
                Some(refused) => refused_text(refused, locale),
                // Already without the mirror's token: `Workspace::open`
                // redacts every error it doesn't type.
                None => cap_error(&without_contents(&e)),
            }),
            None,
        )),
    }
}

/// The form every button of the panel submits: the ref, the shown shas, and
/// whatever the button changes.
struct Target<'a> {
    action_url: &'a str,
    csrf: &'a str,
    mirror_id: &'a str,
    ref_name: &'a str,
    pins: Option<(&'a str, &'a str)>,
    offsets: Offsets,
    file: Option<(Side, &'a str)>,
}

fn diff_form(target: &Target<'_>, label: String) -> Html {
    html! {
        form method="post" action=(target.action_url) class="inline-form" {
            (PreEscaped(target.csrf))
            input type="hidden" name="conf_action" value="view_mirror_diff";
            input type="hidden" name="mirror_id" value=(target.mirror_id);
            input type="hidden" name="diff_ref" value=(target.ref_name);
            @if let Some((local, remote)) = target.pins {
                input type="hidden" name="diff_local_sha" value=(local);
                input type="hidden" name="diff_remote_sha" value=(remote);
            }
            input type="hidden" name="diff_local_offset" value=(target.offsets.local);
            input type="hidden" name="diff_remote_offset" value=(target.offsets.remote);
            @if let Some((side, path)) = target.file {
                input type="hidden" name="diff_side" value=(side.as_str());
                input type="hidden" name="diff_path" value=(path);
            }
            button type="submit" { (label) }
        }
        " "
    }
}

/// The button next to a diverged ref in the mirror's status, which opens the
/// panel for it.
pub(super) fn view_button(repo_name: &str, mirror_id: &str, ref_name: &str, csrf: &str, locale: Locale) -> Html {
    let action_url = repo_link(repo_name, "settings", "").to_string();
    diff_form(
        &Target {
            action_url: &action_url,
            csrf,
            mirror_id,
            ref_name,
            pins: None,
            offsets: Offsets::default(),
            file: None,
        },
        t::view_button(locale),
    )
}

fn side_label(side: Side, locale: Locale) -> String {
    match side {
        Side::Local => t::side_local(locale),
        Side::Remote => t::side_remote(locale),
    }
}

fn change_letter(kind: ChangeKind) -> &'static str {
    match kind {
        ChangeKind::Added => "A",
        ChangeKind::Modified => "M",
        ChangeKind::Deleted => "D",
        ChangeKind::TypeChanged => "T",
        ChangeKind::Other => "?",
    }
}

fn render_ref_side(side: Side, ref_side: &RefSide, locale: Locale) -> Html {
    html! {
        tr {
            th { (side_label(side, locale)) }
            td { code { (ref_side.sha) } }
            td {
                @if let Some(tag) = &ref_side.tag {
                    (match tag.kind {
                        TagKind::Lightweight => t::tag_lightweight(locale),
                        TagKind::Annotated => t::tag_annotated(locale),
                        TagKind::Signed => t::tag_signed(locale),
                    })
                    ", " (t::tag_target(locale, &tag.target_type, short_sha(&tag.target)))
                }
            }
        }
    }
}

/// One side's commits. Only the local ones link to their page: a remote
/// commit isn't in this repo, so its id and subject are plain text.
fn render_commits(repo_name: &str, side: Side, page: &CommitPage, paging: &Target<'_>, locale: Locale) -> Html {
    let offset_for = |offset: usize| match side {
        Side::Local => Offsets {
            local: offset,
            ..paging.offsets
        },
        Side::Remote => Offsets {
            remote: offset,
            ..paging.offsets
        },
    };
    let shown_to = page.offset + page.commits.len();
    html! {
        h6 { (t::commits_heading(locale, page.total)) }
        @if page.commits.is_empty() {
            p class="muted" { em { (t::none(locale)) } }
        } @else {
            p class="muted" { (t::commits_range(locale, page.offset + 1, shown_to, page.total)) }
            div class="scroll-x" {
                table class="list" {
                    @for commit in &page.commits {
                        tr {
                            td {
                                @if side == Side::Local {
                                    a href=(repo_link(repo_name, "commit", "").sha(&commit.sha).to_string()) { code { (short_sha(&commit.sha)) } }
                                } @else {
                                    code { (short_sha(&commit.sha)) }
                                }
                            }
                            td { (commit.author) }
                            td { (commit.subject) }
                        }
                    }
                }
            }
            @if page.has_more() {
                (diff_form(&Target { offsets: offset_for(shown_to), ..*paging }, t::more_commits(locale)))
            }
            @if page.offset > 0 {
                (diff_form(&Target { offsets: offset_for(0), ..*paging }, t::first_commits(locale)))
            }
        }
    }
}

fn render_files(side: Side, files: &FileSummary, max: usize, paging: &Target<'_>, locale: Locale) -> Html {
    html! {
        h6 { (t::files_heading(locale)) }
        @if files.files.is_empty() {
            p class="muted" { em { (t::none(locale)) } }
        } @else {
            ul class="mirror-diff-files" {
                @for file in &files.files {
                    li {
                        code { (change_letter(file.kind)) } " " code { (file.path) } " "
                        (diff_form(&Target { file: Some((side, &file.path)), ..*paging }, t::view_file_button(locale)))
                    }
                }
            }
            @if files.truncated {
                p class="muted" { (t::files_truncated(locale, max)) }
            }
        }
    }
}

fn render_file(file: &ShownFile, locale: Locale) -> Html {
    html! {
        h5 { (t::file_heading(locale, &side_label(file.side, locale))) ": " code { (file.path) } }
        @match &file.diff {
            FileDiff::Text { patch, truncated } => {
                div class="scroll-x" { pre class="diff" { (patch) } }
                @if *truncated { p class="muted" { (t::file_truncated(locale)) } }
            }
            FileDiff::Binary => p class="muted" { (t::file_binary(locale)) },
            FileDiff::TooLarge { bytes } => p class="muted" { (t::file_too_large(locale, *bytes)) },
            FileDiff::Unchanged => p class="muted" { (t::file_unchanged(locale)) },
        }
    }
}

/// The panel, above the mirrors list. Commit subjects, author names, paths
/// and tag messages are whatever the forge's side holds: maud escapes each,
/// and none becomes a link.
pub(super) fn render_panel(repo_name: &str, shown: &ShownDiff, archived: bool, csrf: &str, locale: Locale) -> Html {
    let action_url = repo_link(repo_name, "settings", "").to_string();
    let d = &shown.divergence;
    let paging = Target {
        action_url: &action_url,
        csrf,
        mirror_id: &shown.mirror_id,
        ref_name: &d.ref_name,
        pins: Some((&d.local.sha, &d.remote.sha)),
        offsets: shown.offsets,
        file: None,
    };
    let max_files = DiffLimits::default().max_files;
    let tag_messages = [(Side::Local, &d.local), (Side::Remote, &d.remote)]
        .into_iter()
        .filter_map(|(side, s)| s.tag.as_ref().filter(|t| !t.message.is_empty()).map(|t| (side, t)));
    html! {
        div class="mirror-diff" id="mirror-diff" {
            h4 { (t::heading(locale, &d.ref_name, &shown.mirror_label)) }
            p class="hint" { (t::prose(locale)) }
            div class="scroll-x" {
                table class="list" {
                    (render_ref_side(Side::Local, &d.local, locale))
                    (render_ref_side(Side::Remote, &d.remote, locale))
                }
            }
            @for (side, tag) in tag_messages {
                h6 { (side_label(side, locale)) }
                div class="scroll-x" { pre class="diff" { (tag.message) } }
                @if tag.message_truncated { p class="muted" { (t::tag_message_truncated(locale)) } }
            }
            @match &d.comparison {
                None => p class="muted" { (t::not_comparable(locale)) },
                Some(c) => {
                    p {
                        @match &c.merge_base {
                            Some(base) => a href=(repo_link(repo_name, "commit", "").sha(base).to_string()) { (t::merge_base(locale, short_sha(base))) },
                            None => (t::no_merge_base(locale)),
                        }
                    }
                    p class="hint" { (t::remote_unlinked_hint(locale)) }
                    div class="mirror-diff-side" {
                        h5 { (side_label(Side::Local, locale)) }
                        (render_commits(repo_name, Side::Local, &c.local_commits, &paging, locale))
                        (render_files(Side::Local, &c.local_files, max_files, &paging, locale))
                    }
                    div class="mirror-diff-side" {
                        h5 { (side_label(Side::Remote, locale)) }
                        (render_commits(repo_name, Side::Remote, &c.remote_commits, &paging, locale))
                        (render_files(Side::Remote, &c.remote_files, max_files, &paging, locale))
                    }
                }
            }
            @if let Some(file) = &shown.file {
                (render_file(file, locale))
            }
            (super::mirror_force::force_buttons(
                &action_url,
                csrf,
                &shown.mirror_id,
                shown.mirror_direction,
                archived,
                (&d.ref_name, &d.local.sha, &d.remote.sha),
                locale,
            ))
        }
    }
}

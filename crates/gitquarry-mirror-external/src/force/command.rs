//! `gitquarry mirror diff` and `gitquarry mirror force`: the operator's view
//! of a diverged ref and of forcing it, over [`crate::divergence`] and
//! [`super::preview_force`] / [`super::apply_force`]. Dispatched from
//! [`crate::deletion::command`], which owns the `mirror` namespace.
//!
//! A run is one process, so the pins an apply needs are the shas this same
//! run's preview showed; a side that moved in between refuses the apply.

use super::{ForceConfirmation, ForceDirection, ForcePreview, ForceRequest, apply_force, preview_force};
use crate::deletion::command::{ACTOR, open, stored_mirror};
use crate::divergence::{
    ChangeKind, CommitPage, Comparison, DiffLimits, DiffPath, Divergence, FileDiff, FileSummary, MirrorRefName,
    Offsets, Pins, RefSide, Side, Workspace,
};
use crate::validate::validate_mirror_id;
use anyhow::{Context, Result, bail};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::validate;
use std::fmt::Write as _;

const USAGE: &str = "\
usage:
  gitquarry mirror diff --repo OWNER/NAME --mirror ID --ref REF [--file PATH]
                        [--local-offset N] [--remote-offset N] [--bucket NAME]
  gitquarry mirror force --repo OWNER/NAME --mirror ID --ref REF --direction local|remote
                         [--apply --confirm-ref REF [--confirm-head]] [--bucket NAME]

diff shows how a branch or tag differs between this repo (local) and the
mirror's remote: both shas, the merge base, the commits each side has that
the other lacks and the files each side changed since the base, with the
same limits as the web view (50 commits per page, 300 files per side). With
--file it shows that path's patch on each side instead. --local-offset and
--remote-offset start a side's commit list further down.

force makes one side's ref equal to the other's, overwriting it. --direction
names the side that is OVERWRITTEN:
  --direction remote   this repo wins: the remote's ref is replaced by the local one
  --direction local    the remote wins: this repo's ref is replaced by the remote one
Without --apply it only shows both shas and the commits the overwritten side
would lose. With --apply it overwrites exactly the shas that preview showed,
and refuses if a side moved meanwhile. --apply needs --confirm-ref with the
same full ref name as --ref, and --confirm-head as well when the ref is the
repo's default branch. Protected branches and tags are never forced, at most
10 forces per mirror in 24 hours apply, and the overwritten sha stays
restorable (see 'gitquarry repack'). Audited as mirror.ref.force with actor
'operator'.

  --repo OWNER/NAME  the repo
  --mirror ID        the external mirror (16 lowercase hex digits)
  --ref REF          the full ref name, e.g. refs/heads/main or refs/tags/v1
  --bucket NAME      the bucket, when the config has several";

#[derive(Debug)]
enum Action {
    Diff {
        file: Option<DiffPath>,
        offsets: Offsets,
    },
    Force {
        direction: ForceDirection,
        apply: bool,
        confirm_ref: Option<String>,
        confirm_head: bool,
    },
}

#[derive(Debug)]
struct Args {
    bucket: Option<String>,
    repo: String,
    mirror: String,
    ref_name: MirrorRefName,
    action: Action,
}

/// `Ok(None)` when `--help` was asked for and already printed.
fn parse_args(rest: &[String]) -> Result<Option<Args>> {
    let mut it = rest.iter();
    let force = match it.next().map(String::as_str) {
        Some("diff") => false,
        Some("force") => true,
        _ => bail!("unknown mirror command\n\n{USAGE}"),
    };
    let (mut bucket, mut repo, mut mirror, mut ref_name) = (None, None, None, None);
    let (mut file, mut offsets) = (None, Offsets::default());
    let (mut direction, mut apply, mut confirm_ref, mut confirm_head) = (None, false, None, false);
    while let Some(arg) = it.next() {
        let mut value = || it.next().cloned().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--bucket" => bucket = Some(value()?),
            "--repo" => repo = Some(validate::sanitize_path(&value()?)?),
            "--mirror" => {
                let id = value()?;
                validate_mirror_id(&id)?;
                mirror = Some(id);
            }
            "--ref" => ref_name = Some(value()?.parse::<MirrorRefName>()?),
            "--file" if !force => file = Some(value()?.parse::<DiffPath>()?),
            "--local-offset" if !force => offsets.local = value()?.parse().context("--local-offset is a number")?,
            "--remote-offset" if !force => offsets.remote = value()?.parse().context("--remote-offset is a number")?,
            "--direction" if force => {
                direction = Some(match value()?.as_str() {
                    "remote" => ForceDirection::LocalWins,
                    "local" => ForceDirection::RemoteWins,
                    other => bail!("--direction is local or remote, not {other:?}"),
                })
            }
            "--apply" if force => apply = true,
            "--confirm-ref" if force => confirm_ref = Some(value()?),
            "--confirm-head" if force => confirm_head = true,
            "--help" | "-h" => {
                println!("{USAGE}"); // stdout, not tracing, because --help output is the CLI's answer
                return Ok(None);
            }
            other => bail!("unexpected argument: {other}\n\n{USAGE}"),
        }
    }
    let action = match force {
        false => Action::Diff { file, offsets },
        true => {
            if !apply && (confirm_ref.is_some() || confirm_head) {
                bail!("--confirm-ref and --confirm-head only go with --apply");
            }
            Action::Force {
                direction: direction.context("--direction is required (local or remote)")?,
                apply,
                confirm_ref,
                confirm_head,
            }
        }
    };
    Ok(Some(Args {
        bucket,
        repo: repo.with_context(|| format!("--repo is required\n\n{USAGE}"))?,
        mirror: mirror.context("--mirror is required")?,
        ref_name: ref_name.context("--ref is required")?,
        action,
    }))
}

/// `before_manifest_write` is [`crate::deletion::command::run`]'s.
pub(crate) async fn run(
    rest: &[String],
    before_manifest_write: impl AsyncFn(&mut AppContext, &ResolvedRepo),
) -> Result<()> {
    let Some(args) = parse_args(rest)? else {
        return Ok(());
    };
    if let Action::Force {
        apply: true,
        confirm_ref,
        ..
    } = &args.action
        && confirm_ref.as_deref() != Some(args.ref_name.as_str())
    {
        bail!(
            "--apply needs --confirm-ref with the exact ref name, {}",
            args.ref_name.as_str()
        );
    }
    let cache = tempfile::tempdir().context("creating a temporary mirror directory")?;
    let mut ctx = open(args.bucket, cache.path()).await?;
    let resolved = ctx
        .resolve_repo(&args.repo)
        .await?
        .with_context(|| format!("repo '{}' doesn't exist in bucket '{}'", args.repo, ctx.bucket))?;
    if matches!(args.action, Action::Force { apply: true, .. }) {
        before_manifest_write(&mut ctx, &resolved).await;
    }
    let mirror = stored_mirror(&ctx, &resolved, &args.mirror).await?;
    let out = match args.action {
        Action::Diff { file, offsets } => {
            let workspace =
                Workspace::open(&ctx, &resolved, &mirror, &args.ref_name, None, DiffLimits::default()).await?;
            match file {
                None => render_divergence(&workspace.summary(offsets).await?),
                Some(path) => {
                    let mut out = String::new();
                    for side in [Side::Local, Side::Remote] {
                        let _ = writeln!(out, "== {} {}", side.as_str(), clean(path.as_str()));
                        render_file_diff(&mut out, &workspace.file_diff(side, &path).await?);
                    }
                    out
                }
            }
        }
        Action::Force {
            direction,
            apply,
            confirm_ref,
            confirm_head,
        } => {
            let mut request = ForceRequest {
                ref_name: &args.ref_name,
                direction,
                pins: None,
                limits: DiffLimits::default(),
            };
            let preview = preview_force(&ctx, &resolved, &mirror, &request).await?;
            let mut out = render_preview(&preview);
            if apply {
                let (local, remote) = (&preview.divergence.local.sha, &preview.divergence.remote.sha);
                request.pins = Some(Pins { local, remote });
                let confirmation = ForceConfirmation {
                    typed_ref_name: confirm_ref.as_deref().unwrap_or_default(),
                    confirm_head,
                };
                let forced = apply_force(&ctx, &resolved, &mirror, &request, confirmation, ACTOR).await?;
                let _ = writeln!(
                    out,
                    "forced: {} {} {} -> {} (recorded, restorable until the record expires)",
                    forced.side.as_str(),
                    forced.ref_name,
                    forced.overwritten_sha,
                    forced.written_sha
                );
            } else {
                out.push_str("(preview only -- run again with --apply --confirm-ref REF to force)\n");
            }
            out
        }
    };
    print!("{out}"); // stdout, not tracing, because the outcome is the CLI's answer
    Ok(())
}

/// Control characters of untrusted text (commit subjects, paths, tag
/// messages) would drive the operator's terminal: they are shown as `?`.
fn clean(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { '?' } else { c }).collect()
}

fn render_preview(preview: &ForcePreview) -> String {
    let mut out = render_divergence(&preview.divergence);
    let (overwritten, written) = (preview.direction.overwritten(), preview.written_sha());
    let _ = writeln!(
        out,
        "\nforce: the {} ref {} would go from {} to {written}",
        overwritten.as_str(),
        preview.divergence.ref_name,
        preview.overwritten_sha()
    );
    if let Some(lost) = preview.lost_commits() {
        let _ = writeln!(
            out,
            "the {} side would lose {} commit(s), listed above under its own commits",
            overwritten.as_str(),
            lost.total
        );
    }
    if preview.is_head {
        out.push_str("this is the default branch: --apply also needs --confirm-head\n");
    }
    out
}

fn render_divergence(d: &Divergence) -> String {
    let mut out = format!("ref {}\n", clean(&d.ref_name));
    for (name, side) in [("local", &d.local), ("remote", &d.remote)] {
        render_side(&mut out, name, side);
    }
    let Some(c) = &d.comparison else {
        out.push_str("a side leads to a tree or a blob: no merge base or commit list\n");
        return out;
    };
    render_comparison(&mut out, c);
    out
}

fn render_side(out: &mut String, name: &str, side: &RefSide) {
    let _ = writeln!(out, "{name}: {}", side.sha);
    if let Some(tag) = &side.tag {
        let _ = writeln!(
            out,
            "  tag {:?} -> {} {}",
            tag.kind,
            tag.target_type,
            clean(&tag.target)
        );
        for line in tag.message.lines() {
            let _ = writeln!(out, "    {}", clean(line));
        }
        if tag.message_truncated {
            out.push_str("    (message cut)\n");
        }
    }
}

fn render_comparison(out: &mut String, c: &Comparison) {
    match &c.merge_base {
        Some(base) => {
            let _ = writeln!(out, "merge base: {base}");
        }
        None => out.push_str("merge base: none (unrelated histories)\n"),
    }
    for (name, commits, files) in [
        ("local", &c.local_commits, &c.local_files),
        ("remote", &c.remote_commits, &c.remote_files),
    ] {
        render_commits(out, name, commits);
        render_files(out, name, files);
    }
}

fn render_commits(out: &mut String, name: &str, page: &CommitPage) {
    let _ = writeln!(out, "\n{name} commits ({} in total):", page.total);
    for commit in &page.commits {
        let _ = writeln!(
            out,
            "  {} {} {}",
            commit.sha,
            clean(&commit.author),
            clean(&commit.subject)
        );
    }
    if page.has_more() {
        let next = page.offset + page.commits.len();
        let _ = writeln!(out, "  ... more: --{name}-offset {next}");
    }
}

fn render_files(out: &mut String, name: &str, summary: &FileSummary) {
    let _ = writeln!(out, "{name} changed files:");
    for file in &summary.files {
        let kind = match file.kind {
            ChangeKind::Added => 'A',
            ChangeKind::Modified => 'M',
            ChangeKind::Deleted => 'D',
            ChangeKind::TypeChanged => 'T',
            ChangeKind::Other => '?',
        };
        let _ = writeln!(out, "  {kind} {}", clean(&file.path));
    }
    if summary.truncated {
        out.push_str("  ... more files than the limit\n");
    }
}

fn render_file_diff(out: &mut String, diff: &FileDiff) {
    match diff {
        FileDiff::Text { patch, truncated } => {
            for line in patch.lines() {
                let _ = writeln!(
                    out,
                    "{}",
                    line.chars()
                        .map(|c| if c == '\t' || !c.is_control() { c } else { '?' })
                        .collect::<String>()
                );
            }
            if *truncated {
                out.push_str("(patch cut at the size limit)\n");
            }
        }
        FileDiff::Binary => out.push_str("(binary file)\n"),
        FileDiff::TooLarge { bytes } => {
            let _ = writeln!(out, "(file too large for a patch: {bytes} bytes)");
        }
        FileDiff::Unchanged => out.push_str("(this side didn't change that path)\n"),
    }
}

//! `gitquarry mirror list|show|add|edit|sync|delete|forced|restore-forced`: the
//! external mirrors section of a repo's settings tab. The rest of `gitquarry mirror` is
//! [`gitquarry_mirror_external::deletion::command`]'s, which [`run`] hands
//! over to.

use anyhow::{Context, Result, bail, ensure};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::repo::parse_csv_field;
use gitquarry_core::storage::{Cas, audit};
use gitquarry_core::validate;
use gitquarry_domain::commands::args::{Args, Shape, shown_on_off};
use gitquarry_domain::commands::{operator, secret_input};
use gitquarry_mirror_external::access::{ExternalMirror, RefSyncStatus, SyncPriority};
use gitquarry_mirror_external::divergence::{MirrorRefName, Side};
use gitquarry_mirror_external::domain::{self, DeleteConfirmation, DeletedIncompletely, RestorableRecords};
use gitquarry_mirror_external::force::{self, ForceRestoreRequest, ForcedStatus};
use gitquarry_mirror_external::notice::SyncNotice;
use gitquarry_mirror_external::publish::MirrorToken;
use gitquarry_mirror_external::{deletion, engine};
use std::collections::BTreeSet;
use std::str::FromStr;

const USAGE: &str = "\
usage:
  gitquarry mirror list --repo OWNER/NAME
  gitquarry mirror show --repo OWNER/NAME --mirror ID
  gitquarry mirror add --repo OWNER/NAME --url URL [--token-file FILE] [SETTING...]
  gitquarry mirror edit --repo OWNER/NAME --mirror ID [--url URL]
                        [--new-token | --token-file FILE] [SETTING...]
  gitquarry mirror sync --repo OWNER/NAME --mirror ID
  gitquarry mirror delete --repo OWNER/NAME --mirror ID [--purge-restorable]
  gitquarry mirror forced --repo OWNER/NAME --mirror ID
  gitquarry mirror restore-forced --repo OWNER/NAME --mirror ID --ref REF
                                  --side local|remote --sha SHA
Every one of them takes [--bucket NAME].

Manages a repo's external mirrors, as its settings tab does. The host of URL
must be one 'gitquarry settings external-mirrors' allows. The forge's token is
the content of FILE, else it is asked for on a terminal or read from stdin; it
is never taken as an argument nor shown. 'edit' keeps it, unless URL moves to
another host.

Settings, left as they are by an 'edit' that doesn't name them:
  --label TEXT
  --provider github|gitlab|codeberg|other          github when left out
  --direction push_only|pull_only|bidirectional    bidirectional when left out
  --enabled on|off                                 on when left out
  --merge-requests on|off, --releases on|off       sync those too
  --branches LIST, --tags LIST                     comma-separated names or
                                                   globs, '' for all
  --deletions off|confirm|auto
  --max-deletions N                                per run, '' for the default
  --retention-days N                               of the records of deletions
  --release-trash-days N                           0 keeps them for good
  --move-tags on|off
  --on-diverge-branches, --on-diverge-tags, --on-diverge-releases,
  --on-diverge-assets manual|local_wins|remote_wins|newest_wins
  --priority N                                     0 to 100

'sync' runs one sync of the mirror now, enabled or not, and waits for it. While
the repo is archived it fails and nothing is synced.

'delete' also removes the records of what the mirror deleted or overwrote. While
some of them could still restore a ref it says so and needs
--purge-restorable.

'forced' lists what 'mirror force', or a conflict the mirror resolved on its
own, overwrote. 'restore-forced' puts back the SHA one of them lists as
OVERWRITTEN, unless the ref moved since.";

const EDITABLE: [&str; 22] = [
    "--repo",
    "--mirror",
    "--url",
    "--token-file",
    "--label",
    "--provider",
    "--direction",
    "--enabled",
    "--merge-requests",
    "--releases",
    "--branches",
    "--tags",
    "--deletions",
    "--max-deletions",
    "--retention-days",
    "--release-trash-days",
    "--move-tags",
    "--on-diverge-branches",
    "--on-diverge-tags",
    "--on-diverge-releases",
    "--on-diverge-assets",
    "--priority",
];

fn shape(command: &str) -> Option<Shape> {
    let (options, switches): (&[_], &[_]) = match command {
        "list" => (&["--repo"], &[]),
        "show" | "sync" | "forced" => (&["--repo", "--mirror"], &[]),
        "restore-forced" => (&["--repo", "--mirror", "--ref", "--side", "--sha"], &[]),
        "delete" => (&["--repo", "--mirror"], &["--purge-restorable"]),
        "add" => (&EDITABLE, &[]),
        "edit" => (&EDITABLE, &["--new-token"]),
        _ => return None,
    };
    Some(Shape {
        options,
        switches,
        ..Shape::default()
    })
}

/// Runs the command; `rest` is everything after `mirror`.
///
/// # Errors
///
/// Bad arguments, a config or bucket that can't be opened, and whatever the
/// action itself is refused for.
pub async fn run(rest: &[String]) -> Result<()> {
    let command = rest.first().map(String::as_str).unwrap_or_default();
    let Some(shape) = shape(command) else {
        if matches!(command, "" | "--help" | "-h") {
            println!("{USAGE}\n"); // stdout, not tracing, because --help output is the CLI's answer
        }
        return deletion::command::run(rest, crate::unsaved_refs::keep_before_command).await;
    };
    let rest = &rest[1..];
    if rest.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{USAGE}"); // stdout, not tracing, because --help output is the CLI's answer
        return Ok(());
    }
    let mut args = Args::parse(rest, &shape, USAGE)?;
    let repo = args
        .option("--repo")
        .with_context(|| format!("--repo is required\n\n{USAGE}"))?;
    let id = args.option("--mirror");
    ensure!(
        id.is_some() != matches!(command, "list" | "add"),
        "{}\n\n{USAGE}",
        if id.is_some() {
            "'add' gives the mirror its id"
        } else {
            "--mirror is required"
        }
    );
    if let Some(id) = &id {
        gitquarry_mirror_external::validate::validate_mirror_id(id)?;
    }
    let id = id.unwrap_or_default();
    let mut ctx = operator::instance(args.bucket()).await?;
    let cache = tempfile::tempdir().context("creating a temporary mirror directory")?;
    ctx.mirrors_root = cache.path().to_path_buf();
    let name = validate::sanitize_path(&repo)?;
    let repo = operator::live_repo(&ctx, &name).await?;
    match command {
        "list" => list(&ctx, &repo).await,
        "show" => {
            print!("{}", shown(&stored(&ctx, &repo, &id).await?.0)); // stdout, not tracing, because the settings are the CLI's answer
            Ok(())
        }
        "add" => add(&ctx, &repo, &name, &mut args).await,
        "edit" => edit(&ctx, &repo, &name, &id, &mut args).await,
        "sync" => {
            ctx.mirror_asset_trust = operator::config(&ctx)?.mirrors().asset_trust.clone();
            crate::unsaved_refs::keep_before_command(&mut ctx, &repo).await;
            // Read after that, which corrects what the mirror last synced.
            let (mirror, _etag) = stored(&ctx, &repo, &id).await?;
            engine::sync_one_mirror_now(&ctx, &repo, &mirror).await?;
            audited(&ctx, "mirror.sync", &name, mirror.display_name()).await;
            println!("{} synced", mirror.display_name()); // stdout, not tracing, because the outcome is the CLI's answer
            Ok(())
        }
        "forced" => forced(&ctx, &repo, &stored(&ctx, &repo, &id).await?.0).await,
        "restore-forced" => {
            crate::unsaved_refs::keep_before_command(&mut ctx, &repo).await;
            let mirror = stored(&ctx, &repo, &id).await?.0;
            restore_forced(&ctx, &repo, &mirror, &mut args).await
        }
        _ => delete(&ctx, &repo, &name, &id, args.switch("--purge-restorable")).await,
    }
}

pub(crate) async fn audited(ctx: &AppContext, action: &str, repo: &str, detail: String) {
    let actor = operator::actor();
    let detail = (!detail.is_empty()).then_some(detail);
    audit::record(ctx.backend().as_ref(), &ctx.cipher, &actor, action, repo, detail).await;
}

async fn stored(ctx: &AppContext, repo: &ResolvedRepo, id: &str) -> Result<(ExternalMirror, String)> {
    domain::get(ctx, &repo.uid, id)
        .await?
        .with_context(|| format!("the repo has no external mirror {id} ('gitquarry mirror list' shows them)"))
}

/// The value of `option` as one of the names its enum has.
pub(crate) fn named<T>(args: &mut Args, option: &'static str) -> Result<Option<T>>
where
    T: FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    args.option(option).map(|name| name.parse().context(option)).transpose()
}

/// A number that `''` clears.
fn number(args: &mut Args, option: &'static str) -> Result<Option<Option<u32>>> {
    let Some(value) = args.setting(option) else {
        return Ok(None);
    };
    let number = value.map(|value| {
        value
            .parse()
            .with_context(|| format!("{option}: '{value}' is not a number"))
    });
    Ok(Some(number.transpose()?))
}

/// Puts what was given into `mirror`. Ranges and what a direction rules out are
/// for [`domain::create`] and [`domain::update`] to refuse.
fn apply(mirror: &mut ExternalMirror, args: &mut Args) -> Result<()> {
    fn put<T>(field: &mut T, given: Option<T>) {
        if let Some(value) = given {
            *field = value;
        }
    }
    let list = |given: Option<String>| given.map(|value| parse_csv_field(&value));
    put(
        &mut mirror.remote_url,
        args.option("--url").map(|url| url.trim().to_string()),
    );
    put(
        &mut mirror.label,
        args.option("--label").map(|label| label.trim().to_string()),
    );
    put(&mut mirror.provider, named(args, "--provider")?);
    put(&mut mirror.direction, named(args, "--direction")?);
    put(&mut mirror.enabled, args.on_off("--enabled")?);
    put(&mut mirror.sync_merge_requests, args.on_off("--merge-requests")?);
    put(&mut mirror.sync_releases, args.on_off("--releases")?);
    put(&mut mirror.branch_patterns, list(args.option("--branches")));
    put(&mut mirror.tag_patterns, list(args.option("--tags")));
    put(&mut mirror.deletions, named(args, "--deletions")?);
    put(&mut mirror.max_deletions_per_run, number(args, "--max-deletions")?);
    put(&mut mirror.applied_retention_days, number(args, "--retention-days")?);
    put(
        &mut mirror.release_trash_retention_days,
        number(args, "--release-trash-days")?,
    );
    put(&mut mirror.move_tags, args.on_off("--move-tags")?);
    put(&mut mirror.on_diverge.branches, named(args, "--on-diverge-branches")?);
    put(&mut mirror.on_diverge.tags, named(args, "--on-diverge-tags")?);
    put(&mut mirror.on_diverge.releases, named(args, "--on-diverge-releases")?);
    put(&mut mirror.on_diverge.assets, named(args, "--on-diverge-assets")?);
    let priority = args.setting("--priority").map(|value| match value {
        None => Ok(SyncPriority::default()),
        Some(value) => value
            .parse()
            .map(SyncPriority)
            .with_context(|| format!("--priority: '{value}' is not a number from 0 to 100")),
    });
    put(&mut mirror.sync_priority, priority.transpose()?);
    Ok(())
}

async fn add(ctx: &AppContext, repo: &ResolvedRepo, name: &str, args: &mut Args) -> Result<()> {
    let token_file = args.path("--token-file");
    let mut mirror = ExternalMirror {
        enabled: true,
        ..Default::default()
    };
    apply(&mut mirror, args)?;
    ensure!(!mirror.remote_url.is_empty(), "--url is required\n\n{USAGE}");
    let token = secret_input::read_secret(token_file, "token").await?;
    mirror.token = MirrorToken::new(token.trim().to_string());
    let created = domain::create(ctx, &repo.uid, mirror).await?;
    audited(ctx, "mirror.add", name, created.display_name()).await;
    println!("{}", created.id); // stdout, not tracing, because the id is the CLI's answer
    Ok(())
}

async fn edit(ctx: &AppContext, repo: &ResolvedRepo, name: &str, id: &str, args: &mut Args) -> Result<()> {
    ensure!(args.has_more(), "nothing to change\n\n{USAGE}");
    let ask = args.switch("--new-token");
    let token_file = args.path("--token-file");
    let (mut mirror, etag) = stored(ctx, repo, id).await?;
    apply(&mut mirror, args)?;
    if ask || token_file.is_some() {
        let token = secret_input::read_secret(token_file, "token").await?;
        mirror.token = MirrorToken::new(token.trim().to_string());
    }
    match domain::update(ctx, &repo.uid, &mirror, &etag).await? {
        Cas::Ok => {}
        Cas::Conflict => bail!("the mirror changed meanwhile, nothing was saved: run it again"),
    }
    audited(ctx, "mirror.edit", name, mirror.display_name()).await;
    println!("{} saved", mirror.display_name()); // stdout, not tracing, because the outcome is the CLI's answer
    Ok(())
}

async fn delete(ctx: &AppContext, repo: &ResolvedRepo, name: &str, id: &str, purge: bool) -> Result<()> {
    let stored = domain::get(ctx, &repo.uid, id).await?;
    let display_name = stored.map_or_else(|| id.to_string(), |(mirror, _etag)| mirror.display_name());
    let confirmation = match purge {
        true => DeleteConfirmation::PurgeRestorable,
        false => DeleteConfirmation::Unconfirmed,
    };
    let records = match domain::delete(ctx, &repo.uid, id, confirmation).await {
        Ok(records) => records.with_context(|| format!("the repo has no external mirror {id}"))?,
        Err(e) if e.is::<RestorableRecords>() => {
            return Err(e.context("not deleted: add --purge-restorable to delete it with them"));
        }
        Err(e) => {
            if let Some(DeletedIncompletely(records)) = e.downcast_ref() {
                audited(ctx, "mirror.delete", name, records.audit_detail(&display_name, id)).await;
            }
            return Err(e);
        }
    };
    audited(ctx, "mirror.delete", name, records.audit_detail(&display_name, id)).await;
    println!("{display_name} deleted, with {} record(s)", records.total); // stdout, not tracing, because the outcome is the CLI's answer
    Ok(())
}

async fn list(ctx: &AppContext, repo: &ResolvedRepo) -> Result<()> {
    println!("ID\tNAME\tURL\tPROVIDER\tDIRECTION\tENABLED\tLAST ERROR\tNOTICE"); // stdout, not tracing, because the list is the CLI's answer
    for mirror in domain::list(ctx, &repo.uid).await? {
        // stdout, not tracing, because the list is the CLI's answer
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            mirror.id,
            mirror.display_name(),
            mirror.remote_url,
            mirror.provider.as_str(),
            mirror.direction.as_str(),
            shown_on_off(mirror.enabled),
            one_line(mirror.last_error.as_deref()),
            notice_kind(mirror.last_notice.as_ref()),
        );
    }
    for id in domain::unfinished_deletions(ctx, &repo.uid).await? {
        // stderr, not tracing: for the person at the terminal, apart from the list.
        eprintln!("the deletion of {id} didn't finish and its token is still in the bucket: delete it again");
    }
    Ok(())
}

async fn forced(ctx: &AppContext, repo: &ResolvedRepo, mirror: &ExternalMirror) -> Result<()> {
    println!("REF\tSIDE\tOVERWRITTEN\tWRITTEN\tWHEN\tBY\tSTATE"); // stdout, not tracing, because the list is the CLI's answer
    for record in force::list_forced(ctx, &repo.uid, &mirror.id).await? {
        let state = match record.status {
            ForcedStatus::Restored => "restored",
            ForcedStatus::Applied if force::restorable(mirror, &record) => "restorable",
            ForcedStatus::Applied if force::on_former_remote(mirror, &record) => "former-remote",
            ForcedStatus::Applied => "expired",
        };
        // stdout, not tracing, because the list is the CLI's answer
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{state}",
            record.ref_name,
            record.side.as_str(),
            record.overwritten_sha,
            record.written_sha,
            record.created_at,
            record.forced_by,
        );
    }
    Ok(())
}

/// Audited by [`force::restore_overwritten`] itself.
async fn restore_forced(ctx: &AppContext, repo: &ResolvedRepo, mirror: &ExternalMirror, args: &mut Args) -> Result<()> {
    let mut required = |option: &str| {
        args.option(option)
            .with_context(|| format!("{option} is required\n\n{USAGE}"))
    };
    let ref_name: MirrorRefName = required("--ref")?.parse()?;
    let side: Side = required("--side")?.parse()?;
    let sha = required("--sha")?;
    validate::validate_sha(&sha)?;
    let request = ForceRestoreRequest {
        side,
        ref_name: ref_name.as_str(),
        overwritten_sha: &sha,
    };
    let plan = force::restore_overwritten(ctx, repo, mirror, request, &operator::actor()).await?;
    let said = match plan.already_there {
        true => "was already back at",
        false => "is back at",
    };
    println!("{} {} {said} {sha}", side.as_str(), ref_name.as_str()); // stdout, not tracing, because the outcome is the CLI's answer
    Ok(())
}

/// A stored error, which quotes what the far side sent, as one table cell.
pub(crate) fn one_line(error: Option<&str>) -> String {
    error
        .unwrap_or("-")
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// `-` when `last_error` is empty or a real failure.
fn notice_kind(notice: Option<&SyncNotice>) -> &'static str {
    notice.map_or("-", SyncNotice::kind)
}

/// The settings as `edit` takes them, then where each ref stands.
fn shown(mirror: &ExternalMirror) -> String {
    let joined = |set: &BTreeSet<String>| set.iter().map(String::as_str).collect::<Vec<_>>().join(",");
    let number = |number: Option<u32>| number.map(|n| n.to_string()).unwrap_or_default();
    let token = if mirror.token.is_empty() { "not set" } else { "set" };
    let mut lines = vec![
        ("id", mirror.id.clone()),
        ("url", mirror.remote_url.clone()),
        ("token", token.to_string()),
        ("label", mirror.label.clone()),
        ("provider", mirror.provider.as_str().to_string()),
        ("direction", mirror.direction.as_str().to_string()),
        ("enabled", shown_on_off(mirror.enabled).to_string()),
        ("merge-requests", shown_on_off(mirror.sync_merge_requests).to_string()),
        ("releases", shown_on_off(mirror.sync_releases).to_string()),
        ("branches", joined(&mirror.branch_patterns)),
        ("tags", joined(&mirror.tag_patterns)),
        ("deletions", mirror.deletions.as_str().to_string()),
        ("max-deletions", number(mirror.max_deletions_per_run)),
        ("retention-days", number(mirror.applied_retention_days)),
        ("release-trash-days", number(mirror.release_trash_retention_days)),
        ("move-tags", shown_on_off(mirror.move_tags).to_string()),
        ("on-diverge-branches", mirror.on_diverge.branches.as_str().to_string()),
        ("on-diverge-tags", mirror.on_diverge.tags.as_str().to_string()),
        ("on-diverge-releases", mirror.on_diverge.releases.as_str().to_string()),
        ("on-diverge-assets", mirror.on_diverge.assets.as_str().to_string()),
        ("priority", mirror.sync_priority.0.to_string()),
        ("last-error", one_line(mirror.last_error.as_deref())),
        ("last-notice", notice_kind(mirror.last_notice.as_ref()).to_string()),
    ];
    let refs = mirror
        .ref_status
        .iter()
        .map(|(ref_name, status)| (ref_name.as_str(), ref_status(status)));
    lines.extend(refs);
    lines
        .into_iter()
        .map(|(name, value)| format!("{name}\t{value}\n"))
        .collect()
}

pub(crate) fn ref_status(status: &RefSyncStatus) -> String {
    match status {
        RefSyncStatus::InSync => "in sync".to_string(),
        RefSyncStatus::Diverged => "diverged".to_string(),
        RefSyncStatus::Error(error) => format!("error: {}", one_line(Some(error))),
    }
}

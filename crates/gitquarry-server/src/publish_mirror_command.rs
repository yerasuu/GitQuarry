//! `gitquarry publish-mirror`: the publish mirrors section of a repo's
//! settings tab. `publish-gc`, `publish-inverse-backfill` and
//! `publish-inbound-dry-run` stay commands of their own.

use crate::mirror_command::{audited, named, one_line, ref_status};
use anyhow::{Context, Result, bail, ensure};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::repo::parse_csv_field;
use gitquarry_core::storage::Cas;
use gitquarry_core::validate;
use gitquarry_domain::commands::args::{Args, Shape, shown_on_off};
use gitquarry_domain::commands::{operator, secret_input};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::publish_mirrors as t;
use gitquarry_mirror_external::publish::audit::GateReport;
use gitquarry_mirror_external::publish::log::{PublishLog, RunOutcome};
use gitquarry_mirror_external::publish::preview::{Preview, PublicSide, preview};
use gitquarry_mirror_external::publish::report::{finding_text, gate_label, rule_label};
use gitquarry_mirror_external::publish::run::publish_mirror_now;
use gitquarry_mirror_external::publish::{
    self, DeletedIncompletely, IdentityMapping, MirrorToken, PublishMirror, Publisher, SecretAllow,
};
use std::collections::BTreeSet;
use std::fmt::Write;

const USAGE: &str = "\
usage:
  gitquarry publish-mirror list --repo OWNER/NAME
  gitquarry publish-mirror show --repo OWNER/NAME --mirror ID
  gitquarry publish-mirror add --repo OWNER/NAME --url URL [--token-file FILE] [SETTING...]
  gitquarry publish-mirror edit --repo OWNER/NAME --mirror ID [--url URL]
                                [--new-token | --token-file FILE] [--bump-epoch] [SETTING...]
  gitquarry publish-mirror preview --repo OWNER/NAME --mirror ID
  gitquarry publish-mirror publish --repo OWNER/NAME --mirror ID
  gitquarry publish-mirror delete --repo OWNER/NAME --mirror ID
Every one of them takes [--bucket NAME].

Manages the mirrors that publish a filtered copy of a private repo, as its
settings tab does (docs/publish-mirror-concept.md). The host of URL must be one
'gitquarry settings external-mirrors' allows. The remote's token is the content
of FILE, else it is asked for on a terminal or read from stdin; it is never
taken as an argument nor shown. 'edit' keeps it, unless URL moves to another
host.

Settings, left as they are by an 'edit' that doesn't name them. LINES has one
entry per line:
  --label TEXT
  --enabled on|off                    publish periodically; off when left out
  --mode snapshot|history             snapshot when left out
  --publisher 'NAME <EMAIL>'          author of the snapshots, '' for none
  --filter allowlist|exclude          allowlist when left out
  --include LINES, --exclude LINES    path patterns
  --exclude-submodules on|off, --strip-empty-dirs on|off
  --branches LIST, --tags LIST        comma-separated names or globs
  --identities LINES                  'private@mail public@mail [name]'
  --unmapped block|passthrough        an address with no identity
  --spdx ID                           the licence the tree must declare
  --secret-allowlist LINES            'SHA [path]' of a false positive

An edit that changes what a history mirror publishes needs --bump-epoch: the
next publish then rewrites the public history with a force push.

'preview' says what a publish would do and pushes nothing. 'publish' runs
every check and, if they all pass, pushes. While the repo is archived it fails
and nothing is published.

'delete' leaves on the public remote what was published there.";

const EDITABLE: [&str; 19] = [
    "--repo",
    "--mirror",
    "--url",
    "--token-file",
    "--label",
    "--enabled",
    "--mode",
    "--publisher",
    "--filter",
    "--include",
    "--exclude",
    "--exclude-submodules",
    "--strip-empty-dirs",
    "--branches",
    "--tags",
    "--identities",
    "--unmapped",
    "--spdx",
    "--secret-allowlist",
];

fn shape(command: &str) -> Option<Shape> {
    let (options, switches): (&[_], &[_]) = match command {
        "list" => (&["--repo"], &[]),
        "show" | "preview" | "publish" | "delete" => (&["--repo", "--mirror"], &[]),
        "add" => (&EDITABLE, &[]),
        "edit" => (&EDITABLE, &["--new-token", "--bump-epoch"]),
        _ => return None,
    };
    Some(Shape {
        options,
        switches,
        ..Shape::default()
    })
}

/// Runs the command; `rest` is everything after `publish-mirror`.
///
/// # Errors
///
/// Bad arguments, a config or bucket that can't be opened, and whatever the
/// action itself is refused for.
pub async fn run(rest: &[String]) -> Result<()> {
    if rest.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{USAGE}"); // stdout, not tracing, because --help output is the CLI's answer
        return Ok(());
    }
    let (command, rest) = rest
        .split_first()
        .with_context(|| format!("missing subcommand\n\n{USAGE}"))?;
    let shape = shape(command).with_context(|| format!("unknown subcommand: {command}\n\n{USAGE}"))?;
    let mut args = Args::parse(rest, &shape, USAGE)?;
    let repo = args
        .option("--repo")
        .with_context(|| format!("--repo is required\n\n{USAGE}"))?;
    let id = args.option("--mirror");
    ensure!(
        id.is_some() != matches!(command.as_str(), "list" | "add"),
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
    let name = validate::sanitize_path(&repo)?;
    let repo = operator::live_repo(&ctx, &name).await?;
    let cache = tempfile::tempdir().context("creating a temporary mirror directory")?;
    ctx.mirrors_root = cache.path().to_path_buf();
    match command.as_str() {
        "list" => list(&ctx, &repo).await,
        "show" => {
            let (mirror, _etag) = stored(&ctx, &repo, &id).await?;
            let log = publish::log::get(&ctx, &repo.uid, &id).await?;
            print!("{}", shown(&mirror, &log)); // stdout, not tracing, because the settings are the CLI's answer
            Ok(())
        }
        "add" => add(&ctx, &repo, &name, &mut args).await,
        "edit" => edit(&ctx, &repo, &name, &id, &mut args).await,
        "preview" => {
            let (mirror, _etag) = stored(&ctx, &repo, &id).await?;
            let preview = preview(&ctx, &repo, &mirror).await?;
            print!("{}", previewed(&preview)?); // stdout, not tracing, because the preview is the CLI's answer
            Ok(())
        }
        "publish" => {
            let (mirror, _etag) = stored(&ctx, &repo, &id).await?;
            let run = publish_mirror_now(&ctx, &repo, &mirror).await?;
            audited(&ctx, "publish_mirror.publish", &name, mirror.display_name()).await;
            let outcome = match run.outcome {
                RunOutcome::Unchanged => "had nothing new to publish",
                _ => "published",
            };
            println!("{} {outcome}", mirror.display_name()); // stdout, not tracing, because the outcome is the CLI's answer
            Ok(())
        }
        _ => {
            ensure!(
                publish::can_delete(&ctx, &repo.uid, &id).await?,
                "the repo has no publish mirror {id}"
            );
            let deleted = publish::delete(&ctx, &repo.uid, &id).await;
            if deleted.as_ref().err().is_none_or(|e| e.is::<DeletedIncompletely>()) {
                audited(&ctx, "publish_mirror.delete", &name, id.clone()).await;
            }
            deleted?;
            println!("{id} deleted"); // stdout, not tracing, because the outcome is the CLI's answer
            Ok(())
        }
    }
}

async fn stored(ctx: &AppContext, repo: &ResolvedRepo, id: &str) -> Result<(PublishMirror, String)> {
    publish::get(ctx, &repo.uid, id)
        .await?
        .with_context(|| format!("the repo has no publish mirror {id} ('gitquarry publish-mirror list' shows them)"))
}

fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines().map(str::trim).filter(|line| !line.is_empty())
}

/// `NAME <EMAIL>`, as git writes an author.
fn publisher(text: &str) -> Result<Publisher> {
    let (name, email) = text
        .strip_suffix('>')
        .and_then(|rest| rest.split_once('<'))
        .context("--publisher takes 'NAME <EMAIL>'")?;
    Ok(Publisher {
        name: name.trim().to_string(),
        email: email.trim().to_string(),
    })
}

/// Puts what was given into `mirror`; [`publish::validate_publish_mirror`]
/// checks it before it is stored.
fn apply(mirror: &mut PublishMirror, args: &mut Args) -> Result<()> {
    fn put<T>(field: &mut T, given: Option<T>) {
        if let Some(value) = given {
            *field = value;
        }
    }
    let list = |given: Option<String>| given.map(|value| parse_csv_field(&value));
    let patterns = |given: Option<String>| given.map(|value| lines(&value).map(str::to_string).collect::<Vec<_>>());
    put(
        &mut mirror.remote_url,
        args.option("--url").map(|url| url.trim().to_string()),
    );
    put(
        &mut mirror.label,
        args.option("--label").map(|label| label.trim().to_string()),
    );
    put(&mut mirror.enabled, args.on_off("--enabled")?);
    put(&mut mirror.mode, named(args, "--mode")?);
    let given = args.setting("--publisher");
    put(
        &mut mirror.publisher,
        given
            .map(|value| value.as_deref().map(publisher).transpose())
            .transpose()?,
    );
    put(&mut mirror.filter.mode, named(args, "--filter")?);
    put(&mut mirror.filter.include, patterns(args.option("--include")));
    put(&mut mirror.filter.exclude, patterns(args.option("--exclude")));
    put(
        &mut mirror.filter.exclude_submodules,
        args.on_off("--exclude-submodules")?,
    );
    put(&mut mirror.filter.strip_empty_dirs, args.on_off("--strip-empty-dirs")?);
    put(&mut mirror.publish_branches, list(args.option("--branches")));
    put(&mut mirror.publish_tags, list(args.option("--tags")));
    if let Some(text) = args.option("--identities") {
        let identities = lines(&text).map(|line| {
            IdentityMapping::from_line(line)
                .with_context(|| format!("--identities: '{line}' is not 'private@mail public@mail [name]'"))
        });
        mirror.identities = identities.collect::<Result<_>>()?;
    }
    put(&mut mirror.unmapped, named(args, "--unmapped")?);
    put(&mut mirror.spdx, args.setting("--spdx"));
    if let Some(text) = args.option("--secret-allowlist") {
        mirror.secret_allowlist = lines(&text).map(SecretAllow::from_line).collect();
    }
    Ok(())
}

async fn add(ctx: &AppContext, repo: &ResolvedRepo, name: &str, args: &mut Args) -> Result<()> {
    let token_file = args.path("--token-file");
    let mut mirror = PublishMirror::default();
    apply(&mut mirror, args)?;
    ensure!(!mirror.remote_url.is_empty(), "--url is required\n\n{USAGE}");
    let token = secret_input::read_secret(token_file, "token").await?;
    mirror.token = MirrorToken::new(token.trim().to_string());
    let created = publish::create(ctx, &repo.uid, mirror).await?;
    audited(ctx, "publish_mirror.add", name, created.display_name()).await;
    println!("{}", created.id); // stdout, not tracing, because the id is the CLI's answer
    Ok(())
}

async fn edit(ctx: &AppContext, repo: &ResolvedRepo, name: &str, id: &str, args: &mut Args) -> Result<()> {
    ensure!(args.has_more(), "nothing to change\n\n{USAGE}");
    let (ask, bump) = (args.switch("--new-token"), args.switch("--bump-epoch"));
    let token_file = args.path("--token-file");
    let (mut mirror, etag) = stored(ctx, repo, id).await?;
    apply(&mut mirror, args)?;
    if ask || token_file.is_some() {
        let token = secret_input::read_secret(token_file, "token").await?;
        mirror.token = MirrorToken::new(token.trim().to_string());
    }
    if bump {
        mirror.filter_epoch = mirror.filter_epoch.saturating_add(1);
    }
    match publish::update(ctx, &repo.uid, &mirror, &etag).await {
        Ok(Cas::Ok) => {}
        Ok(Cas::Conflict) => bail!("the mirror changed meanwhile, nothing was saved: run it again"),
        Err(e) if e.is::<publish::epoch::EpochBumpRequired>() => {
            return Err(e.context("not saved: add --bump-epoch to accept it"));
        }
        Err(e) => return Err(e),
    }
    let display_name = mirror.display_name();
    let (action, detail, said) = match bump {
        true => {
            let epoch = format!("{display_name} epoch {}", mirror.filter_epoch);
            let said = format!("{display_name} saved, at epoch {}", mirror.filter_epoch);
            ("publish_mirror.epoch_bump", epoch, said)
        }
        false => {
            let said = format!("{display_name} saved");
            ("publish_mirror.edit", display_name, said)
        }
    };
    audited(ctx, action, name, detail).await;
    println!("{said}"); // stdout, not tracing, because the outcome is the CLI's answer
    Ok(())
}

async fn list(ctx: &AppContext, repo: &ResolvedRepo) -> Result<()> {
    println!("ID\tNAME\tURL\tMODE\tENABLED\tLAST ERROR"); // stdout, not tracing, because the list is the CLI's answer
    for (mirror, _etag) in publish::list_with_etags(ctx, &repo.uid).await? {
        let log = publish::log::get(ctx, &repo.uid, &mirror.id).await?;
        // stdout, not tracing, because the list is the CLI's answer
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}",
            mirror.id,
            mirror.display_name(),
            mirror.remote_url,
            mirror.mode.as_str(),
            shown_on_off(mirror.enabled),
            one_line(log.last_error.as_deref()),
        );
    }
    let mut unfinished = publish::unforgotten_copies(ctx, &repo.uid).await?;
    unfinished.extend(publish::orphaned_logs(ctx, &repo.uid).await?);
    for id in unfinished {
        // stderr, not tracing: for the person at the terminal, apart from the list.
        eprintln!("the deletion of {id} didn't finish and its token may still be in the bucket: delete it again");
    }
    Ok(())
}

/// The settings as `edit` takes them, then where each public ref stands and
/// how the last runs ended.
fn shown(mirror: &PublishMirror, log: &PublishLog) -> String {
    let joined = |set: &BTreeSet<String>| set.iter().map(String::as_str).collect::<Vec<_>>().join(",");
    let token = if mirror.token.is_empty() { "not set" } else { "set" };
    let publisher = mirror.publisher.as_ref().map(|p| format!("{} <{}>", p.name, p.email));
    let identities: Vec<_> = mirror.identities.iter().map(IdentityMapping::to_line).collect();
    let allowed: Vec<_> = mirror.secret_allowlist.iter().map(SecretAllow::to_line).collect();
    let mut lines = vec![
        ("id", mirror.id.clone()),
        ("url", mirror.remote_url.clone()),
        ("token", token.to_string()),
        ("label", mirror.label.clone()),
        ("enabled", shown_on_off(mirror.enabled).to_string()),
        ("mode", mirror.mode.as_str().to_string()),
        ("epoch", mirror.filter_epoch.to_string()),
        ("publisher", publisher.unwrap_or_default()),
        ("filter", mirror.filter.mode.as_str().to_string()),
        ("include", mirror.filter.include.join("\n")),
        ("exclude", mirror.filter.exclude.join("\n")),
        (
            "exclude-submodules",
            shown_on_off(mirror.filter.exclude_submodules).to_string(),
        ),
        (
            "strip-empty-dirs",
            shown_on_off(mirror.filter.strip_empty_dirs).to_string(),
        ),
        ("branches", joined(&mirror.publish_branches)),
        ("tags", joined(&mirror.publish_tags)),
        ("identities", identities.join("\n")),
        ("unmapped", mirror.unmapped.as_str().to_string()),
        ("spdx", mirror.spdx.clone().unwrap_or_default()),
        ("secret-allowlist", allowed.join("\n")),
        ("last-error", one_line(log.last_error.as_deref())),
    ];
    let refs = log.ref_status.iter();
    lines.extend(refs.map(|(ref_name, status)| (ref_name.as_str(), ref_status(status))));
    lines.extend(log.runs.iter().map(|run| {
        let outcome = match run.outcome {
            RunOutcome::Published => "published",
            RunOutcome::Unchanged => "unchanged",
            RunOutcome::Blocked => "blocked",
            RunOutcome::Diverged => "diverged",
            RunOutcome::Failed => "failed",
        };
        ("run", format!("{} {outcome}", run.started_at))
    }));
    lines
        .into_iter()
        .map(|(name, value)| format!("{name}\t{}\n", value.replace('\n', "\n\t")))
        .collect()
}

fn gate(out: &mut String, report: &GateReport) -> std::fmt::Result {
    let verdict = if report.passed() { "pass" } else { "blocked" };
    writeln!(out, "  {}\t{verdict}", gate_label(report.gate, Locale::En))?;
    for finding in &report.findings {
        writeln!(out, "    {}", one_line(Some(&finding_text(finding, Locale::En))))?;
    }
    Ok(())
}

fn previewed(preview: &Preview) -> Result<String> {
    let mut out = String::new();
    let verdict = if preview.passed() {
        "would publish"
    } else {
        "would be blocked"
    };
    writeln!(out, "{verdict}, at epoch {}", preview.epoch)?;
    if preview.epoch_bump_needed {
        writeln!(
            out,
            "the filter changed since the last publish: needs 'edit --bump-epoch'"
        )?;
    }
    if preview.force_push {
        writeln!(out, "would replace the public history with a force push")?;
    }
    match &preview.public_side {
        PublicSide::NoToken => writeln!(out, "{}", t::preview_no_token(Locale::En))?,
        PublicSide::Unreachable(error) => {
            writeln!(out, "{}", one_line(Some(&t::preview_unreachable(Locale::En, error))))?;
        }
        PublicSide::NotAsked | PublicSide::Listed => {}
    }
    gate(&mut out, &preview.host)?;
    if preview.refs.is_empty() {
        writeln!(out, "no branch or tag matches")?;
    }
    for r in &preview.refs {
        writeln!(out, "{} {}", r.ref_name, r.private_head)?;
        if let Some(error) = &r.error {
            writeln!(out, "  error: {}", one_line(Some(error)))?;
            continue;
        }
        if r.skipped {
            writeln!(out, "  not published: a snapshot publishes no tags")?;
            continue;
        }
        if let Some(sha) = &r.foreign_head {
            writeln!(out, "  {}", t::preview_foreign(Locale::En, sha))?;
        }
        if let Some(sha) = &r.moved_tag {
            writeln!(out, "  {}", t::preview_moved_tag(Locale::En, sha))?;
        }
        if r.public_missing {
            writeln!(out, "  {}", t::preview_public_missing(Locale::En))?;
        }
        let public = r.public_head.as_deref().unwrap_or("nothing");
        let unchanged = if r.unchanged { " (already there)" } else { "" };
        writeln!(out, "  public head\t{public}{unchanged}")?;
        if r.history_truncated {
            writeln!(
                out,
                "  only its newest {} commits were looked at",
                publish::preview::MAX_PREVIEW_COMMITS
            )?;
        }
        write!(out, "  commits\t{} published", r.published_commits)?;
        if let Some(collapsed) = r.collapsed_commits {
            write!(out, ", {collapsed} left out")?;
        }
        writeln!(out)?;
        for report in &r.gates {
            gate(&mut out, report)?;
        }
        for (rule, count) in &r.excluded {
            writeln!(out, "  left out\t{count} by {}", rule_label(rule, Locale::En))?;
        }
        writeln!(out, "  paths\t{}", r.published_paths_total)?;
        for path in &r.published_paths {
            writeln!(out, "    {}", one_line(Some(path)))?;
        }
        if r.published_paths.len() < r.published_paths_total {
            writeln!(out, "    ...")?;
        }
    }
    Ok(out)
}

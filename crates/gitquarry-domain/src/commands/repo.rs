//! `gitquarry repo`: the settings tab of one repo, through the same
//! [`gitquarry_core::domain::repo`]. Deleting, restoring and purging are
//! `gitquarry repos`' (with `--name`), and the mirrors and webhooks of a repo
//! have commands of their own.

use super::args::{self, Args, Shape, cleared_if_empty, on_off, shown_on_off};
use super::operator;
use anyhow::{Context, Result, bail, ensure};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::domain::issue_fields::{self, IssueField};
use gitquarry_core::domain::repo::{self, ConfPatch};
use gitquarry_core::domain::workflow;
use gitquarry_core::storage::entities::{CloseIssuesOn, OwnerRef, RepoConfig, Visibility};
use gitquarry_core::storage::{Cas, audit};
use gitquarry_core::validate;
use gitquarry_i18n::Locale;

const USAGE: &str = "\
usage:
  gitquarry repo create OWNER/NAME [--description TEXT] [--visibility VISIBILITY]
  gitquarry repo create OWNER/NAME --template OWNER/NAME
  gitquarry repo show OWNER/NAME
  gitquarry repo set OWNER/NAME SETTING VALUE
  gitquarry repo permission list OWNER/NAME
  gitquarry repo permission set OWNER/NAME USER PERMISSION|none
  gitquarry repo move OWNER/NAME NEW-OWNER/NEW-NAME
Every one of them takes [--bucket NAME].

Creates a repo and changes the settings of one, as its settings tab does. OWNER
is an account or a group. 'gitquarry repos' works on many at once, and deletes,
restores and purges; 'gitquarry mirror', 'publish-mirror' and 'webhook' have a
repo's mirrors and webhooks.

A repo made from a template takes its files, description and visibility.

Settings, whose VALUE replaces the old one whole ('' clears it):
  description            text
  visibility             public, limited, unlisted or private
  archived, template     on or off
  default-branch         a branch
  protected-branches     branches, comma-separated
  protected-tags         tags, comma-separated
  signed-branches        branches that only take signed commits, comma-separated
  required-reviewers     accounts, comma-separated
  topics                 words, comma-separated
  labels                 name:#rrggbb, comma-separated
  close-issues-on        default_branch or any_branch
  lfs-max-blob-size      a size like 100M
  workflow-states        one 'id | name' or 'id | name | terminal' per line
  issue-priorities       one 'id | name' per line
  issue-kinds            one 'id | name' or 'id | name | level' per line
'show' prints them as 'set' takes them. The last three can't drop an entry an
issue uses; that asks the running gitquarry-tracker, and with none configured
every entry counts as used.

'move' renames a repo or gives it to another owner. Its old name leads to it
until another repo takes it. Renamed under the same OWNER it stays with the
account or group it was of; moved to the name it has, it goes to the one called
OWNER now, as for a repo left by a deleted account.";

fn shape(command: &str) -> Option<Shape> {
    const REPO: &str = "the repo, as OWNER/NAME";
    let (values, options): (&[_], &[_]) = match command {
        "create" => (&[REPO], &["--description", "--visibility", "--template"]),
        "show" | "permission list" => (&[REPO], &[]),
        "set" => (&[REPO, "the setting", "its value"], &[]),
        "permission set" => (&[REPO, "the account", "the permission, or none"], &[]),
        "move" => (&[REPO, "the new name, as OWNER/NAME"], &[]),
        _ => return None,
    };
    Some(Shape {
        values,
        options,
        ..Shape::default()
    })
}

/// Runs the command; `before_manifest_write` first, when it is one that writes
/// to the repo's refs.
///
/// # Errors
///
/// Bad arguments, a config or bucket that can't be opened, and whatever the
/// action itself is refused for.
pub async fn run(rest: &[String], before_manifest_write: impl AsyncFn(&mut AppContext, &ResolvedRepo)) -> Result<()> {
    if rest.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{USAGE}"); // stdout, not tracing, because --help output is the CLI's answer
        return Ok(());
    }
    let words = match rest.first().map(String::as_str) {
        None => bail!("missing subcommand\n\n{USAGE}"),
        Some("permission") => 2.min(rest.len()),
        Some(_) => 1,
    };
    let (command, rest) = rest.split_at(words);
    let command = command.join(" ");
    let shape = shape(&command).with_context(|| format!("unknown subcommand: {command}\n\n{USAGE}"))?;
    let mut args = Args::parse(rest, &shape, USAGE)?;
    let mut ctx = operator::instance(args.bucket()).await?;
    let name = validate::sanitize_path(&args.value()?)?;
    if command == "create" {
        return create(&ctx, &name, &mut args).await;
    }
    let resolved = operator::live_repo(&ctx, &name).await?;
    match command.as_str() {
        "show" => show(&resolved).await,
        "set" => {
            ctx.tracker = operator::tracker(&ctx)?;
            let (setting, value) = (args.value()?, args.value()?);
            if setting == "default-branch" {
                before_manifest_write(&mut ctx, &resolved).await;
            }
            set(&ctx, &resolved, &name, &setting, &value).await
        }
        "permission list" => permissions(&ctx, &resolved).await,
        "permission set" => {
            let (username, tier) = (args.value()?, args.value()?);
            let permission = args::permission_or_none(&tier)?;
            saved(repo::set_permission(&ctx, &resolved.uid, &username, permission, Locale::En).await?)?;
            audited(&ctx, "repo.set_perm", &name, Some(format!("{username}: {tier}"))).await;
            println!("'{name}': {username} has {tier}"); // stdout, not tracing, because the outcome is the CLI's answer
            Ok(())
        }
        _ => relocate(&ctx, &resolved, &name, &args.value()?).await,
    }
}

fn saved(cas: Cas) -> Result<()> {
    match cas {
        Cas::Ok => Ok(()),
        Cas::Conflict => bail!("the repo changed meanwhile, nothing was saved: run it again"),
    }
}

async fn audited(ctx: &AppContext, action: &str, name: &str, detail: Option<String>) {
    let actor = operator::actor();
    audit::record(ctx.backend().as_ref(), &ctx.cipher, &actor, action, name, detail).await;
}

async fn create(ctx: &AppContext, name: &str, args: &mut Args) -> Result<()> {
    let (namespace, local) = name
        .rsplit_once('/')
        .with_context(|| format!("'{name}' is not OWNER/NAME"))?;
    let owner = repo::resolve_owner_ref(ctx, namespace)
        .await?
        .with_context(|| format!("no account or group is called '{namespace}'"))?;
    let (display_name, full_name) = repo::new_repo_name(namespace, local, Locale::En)?;
    let description = args.option("--description");
    let visibility = args.option("--visibility");
    let created = match args.option("--template") {
        Some(template) => {
            ensure!(
                description.is_none() && visibility.is_none(),
                "a repo made from a template takes its description and visibility"
            );
            let source = operator::live_repo(ctx, &validate::sanitize_path(&template)?).await?;
            let actor = operator::actor();
            repo::create_from_template(ctx, &source, &full_name, Some(display_name), owner, &actor, Locale::En).await?
        }
        None => {
            let description = validate::validate_repo_description(description.as_deref().unwrap_or_default())?;
            let visibility = visibility
                .as_deref()
                .map_or(Ok(Visibility::Private), args::visibility)?;
            repo::create(
                ctx,
                &full_name,
                Some(display_name),
                Some(owner),
                description,
                visibility,
            )
            .await?
        }
    };
    ensure!(created.is_some(), "a repo is already called '{full_name}'");
    audited(ctx, "repo.create", &full_name, None).await;
    println!("'{full_name}' created"); // stdout, not tracing, because the outcome is the CLI's answer
    Ok(())
}

/// Changes one setting. Each arm audits what the settings tab does.
async fn set(ctx: &AppContext, resolved: &ResolvedRepo, name: &str, setting: &str, value: &str) -> Result<()> {
    let joined = |list: &std::collections::BTreeSet<String>| {
        cleared_if_empty(&list.iter().map(String::as_str).collect::<Vec<_>>().join(", "))
    };
    let (action, cas, detail) = match setting {
        "description" | "visibility" | "archived" | "template" => {
            return set_conf(ctx, resolved, name, setting, value).await;
        }
        "default-branch" => {
            let branch = value.trim();
            let cas = repo::set_default_branch(resolved, branch, Locale::En).await?;
            ("repo.set_default_branch", cas, Some(branch.to_string()))
        }
        "protected-branches" => {
            let (cas, branches) = repo::set_protected_branches(ctx, resolved, value, Locale::En).await?;
            ("repo.set_protected_branches", cas, joined(&branches))
        }
        "protected-tags" => {
            let (cas, tags) = repo::set_protected_tags(ctx, resolved, value, Locale::En).await?;
            ("repo.set_protected_tags", cas, joined(&tags))
        }
        "signed-branches" => {
            let (cas, branches) = repo::set_require_signed_commits(ctx, resolved, value, Locale::En).await?;
            ("repo.set_require_signed_commits", cas, joined(&branches))
        }
        "required-reviewers" => {
            let (cas, reviewers) = repo::set_required_reviewers(ctx, resolved, value, Locale::En).await?;
            ("repo.set_required_reviewers", cas, joined(&reviewers))
        }
        "topics" => {
            let (cas, topics) = repo::set_topics(ctx, resolved, value).await?;
            ("repo.set_topics", cas, joined(&topics))
        }
        "labels" => {
            let (cas, labels) = repo::set_labels(ctx, resolved, value).await?;
            let names: Vec<_> = labels.iter().map(|label| label.name.as_str()).collect();
            ("repo.set_labels", cas, Some(names.join(", ")))
        }
        "close-issues-on" => {
            let on = match value {
                "default_branch" => CloseIssuesOn::DefaultBranch,
                "any_branch" => CloseIssuesOn::AnyBranch,
                other => bail!("'{other}' is neither default_branch nor any_branch"),
            };
            let cas = repo::set_close_issues_on(ctx, resolved, on).await?;
            ("repo.set_close_issues_on", cas, Some(value.to_string()))
        }
        "lfs-max-blob-size" => {
            let (cas, size) = repo::set_lfs_max_blob_size(ctx, resolved, cleared_if_empty(value)).await?;
            ("repo.set_lfs_max_blob_size", cas, size)
        }
        "workflow-states" => {
            let (config, _etag) = resolved.remote.get_repo_config().await?;
            let in_use = workflow::states_in_use(ctx, resolved, &config).await?;
            let (cas, states) = workflow::set_states(ctx, resolved, value, &in_use, Locale::En).await?;
            let ids: Vec<_> = states.iter().map(|state| state.id.as_str()).collect();
            ("repo.set_workflow_states", cas, Some(ids.join(", ")))
        }
        "issue-priorities" => {
            let (cas, ids) = set_choices(ctx, resolved, IssueField::Priority, value).await?;
            ("repo.set_issue_priorities", cas, Some(ids))
        }
        "issue-kinds" => {
            let (cas, ids) = set_choices(ctx, resolved, IssueField::Kind, value).await?;
            ("repo.set_issue_kinds", cas, Some(ids))
        }
        other => bail!("unknown setting: {other}\n\n{USAGE}"),
    };
    saved(cas)?;
    audited(ctx, action, name, detail).await;
    println!("'{name}': {setting} saved"); // stdout, not tracing, because the outcome is the CLI's answer
    Ok(())
}

async fn set_choices(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    field: IssueField,
    value: &str,
) -> Result<(Cas, String)> {
    let (config, _etag) = resolved.remote.get_repo_config().await?;
    let in_use = issue_fields::choices_in_use(ctx, resolved, &config, field).await?;
    let (cas, choices) = issue_fields::set_choices(ctx, resolved, field, value, &in_use, Locale::En).await?;
    let ids: Vec<_> = choices.iter().map(|choice| choice.id.as_str()).collect();
    Ok((cas, ids.join(", ")))
}

/// One field of the settings tab's general form, the others as they are.
async fn set_conf(ctx: &AppContext, resolved: &ResolvedRepo, name: &str, setting: &str, value: &str) -> Result<()> {
    let (config, etag) = resolved.remote.get_repo_config().await?;
    let mut patch = ConfPatch {
        description: config.description.clone(),
        owner: config.owner.clone(),
        visibility: config.visibility,
        archived: config.archived,
        is_template: config.is_template,
    };
    match setting {
        "description" => patch.description = validate::validate_repo_description(value)?,
        "visibility" => patch.visibility = args::visibility(value)?,
        "archived" => patch.archived = on_off(value)?,
        _ => patch.is_template = on_off(value)?,
    }
    let (cas, detail) = repo::set_conf_over(ctx, resolved, config, etag.as_deref(), patch).await?;
    saved(cas)?;
    let said = match detail {
        Some(detail) => {
            audited(ctx, "repo.set_conf", name, Some(detail)).await;
            "saved"
        }
        None => "was already so",
    };
    println!("'{name}': {setting} {said}"); // stdout, not tracing, because the outcome is the CLI's answer
    Ok(())
}

async fn relocate(ctx: &AppContext, resolved: &ResolvedRepo, name: &str, destination: &str) -> Result<()> {
    let (namespace, local) = destination
        .rsplit_once('/')
        .with_context(|| format!("'{destination}' is not OWNER/NAME"))?;
    let holder = repo::resolve_owner_ref(ctx, namespace)
        .await?
        .with_context(|| format!("no account or group is called '{namespace}'"))?;
    let (display_name, new_name) = repo::new_repo_name(namespace, local, Locale::En)?;
    if new_name == name {
        return give(ctx, resolved, name, namespace, holder).await;
    }
    let owner = if name.rsplit_once('/').map(|(namespace, _)| namespace) == Some(namespace) {
        repo::owner_after_rename(ctx, None, &resolved.uid, namespace)
            .await?
            .unwrap_or(holder)
    } else {
        holder
    };
    let moved = repo::rename(ctx, resolved, name, &new_name, owner, Some(display_name), Locale::En).await;
    // A move whose names couldn't be settled is a move too.
    let detail = match &moved {
        Ok(moved) => moved.clone(),
        Err(e) => repo::MoveUnsettled::of(e).map(|unsettled| format!("{new_name}{}", unsettled.audit_note())),
    };
    if detail.is_some() {
        audited(ctx, "repo.move", name, detail).await;
    }
    let moved = moved?.with_context(|| format!("a repo is already called '{new_name}'"))?;
    println!("'{name}' is now '{moved}'"); // stdout, not tracing, because the outcome is the CLI's answer
    Ok(())
}

/// Makes `holder`, who is called `namespace`, the owner of a repo already there.
async fn give(ctx: &AppContext, resolved: &ResolvedRepo, name: &str, namespace: &str, holder: OwnerRef) -> Result<()> {
    let (config, etag) = resolved.remote.get_repo_config().await?;
    ensure!(
        config.owner.as_ref() != Some(&holder),
        "'{name}' already has that name and belongs to '{namespace}'"
    );
    saved(repo::give_over(ctx, resolved, config, etag.as_deref(), holder).await?)?;
    audited(ctx, "repo.set_owner", name, Some(namespace.to_string())).await;
    println!("'{name}' now belongs to '{namespace}'"); // stdout, not tracing, because the outcome is the CLI's answer
    Ok(())
}

async fn permissions(ctx: &AppContext, resolved: &ResolvedRepo) -> Result<()> {
    println!("ACCOUNT\tPERMISSION"); // stdout, not tracing, because the list is the CLI's answer
    let granted = access::list_repo_permissions(&ctx.backend(), &ctx.cipher, &resolved.uid).await?;
    for (user, permission) in granted.items {
        // stdout, not tracing, because the list is the CLI's answer
        println!("{}\t{}", user.username, args::permission_name(permission));
    }
    if granted.unreadable > 0 {
        bail!(
            "the list is incomplete: {} account(s) with a permission here can't be read, see the warnings above",
            granted.unreadable
        );
    }
    Ok(())
}

async fn show(resolved: &ResolvedRepo) -> Result<()> {
    let (config, _etag) = resolved.remote.get_repo_config().await?;
    let (manifest, _etag) = resolved.remote.get_manifest().await?;
    let head = manifest.head.as_deref().unwrap_or_default();
    for (setting, value) in shown(&config, head.strip_prefix("refs/heads/").unwrap_or(head)) {
        // stdout, not tracing, because the settings are the CLI's answer
        println!("{setting}\t{}", value.replace('\n', "\n\t"));
    }
    Ok(())
}

/// Each setting as `set` takes it.
fn shown(config: &RepoConfig, default_branch: &str) -> Vec<(&'static str, String)> {
    let joined = |list: &std::collections::BTreeSet<String>| list.iter().cloned().collect::<Vec<_>>().join(",");
    let labels: Vec<_> = config
        .labels
        .iter()
        .map(|label| format!("{}:{}", label.name, label.color))
        .collect();
    let close_issues_on = match config.close_issues_on {
        CloseIssuesOn::DefaultBranch => "default_branch",
        CloseIssuesOn::AnyBranch => "any_branch",
    };
    vec![
        ("name", config.full_name.clone()),
        ("uid", config.uid.to_string()),
        ("description", config.description.clone().unwrap_or_default()),
        ("visibility", config.visibility.to_string()),
        ("archived", shown_on_off(config.archived).to_string()),
        ("template", shown_on_off(config.is_template).to_string()),
        ("default-branch", default_branch.to_string()),
        ("protected-branches", joined(&config.protected_branches)),
        ("protected-tags", joined(&config.protected_tags)),
        ("signed-branches", joined(&config.require_signed_commits)),
        ("required-reviewers", joined(&config.required_reviewers)),
        ("topics", joined(&config.topics)),
        ("labels", labels.join(",")),
        ("close-issues-on", close_issues_on.to_string()),
        (
            "lfs-max-blob-size",
            config.lfs_max_blob_size.clone().unwrap_or_default(),
        ),
        (
            "workflow-states",
            workflow::format_states(&config.effective_workflow_states()),
        ),
        (
            "issue-priorities",
            issue_fields::format_choices(&config.effective_issue_priorities()),
        ),
        (
            "issue-kinds",
            issue_fields::format_choices(&config.effective_issue_kinds()),
        ),
    ]
}

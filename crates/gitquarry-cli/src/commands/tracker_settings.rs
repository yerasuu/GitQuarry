//! `gq tracker-settings`: the labels, states, priorities and kinds a repo's
//! issues can have. The board's columns are `gq board`'s.

use super::tracker::{nothing_to_change, version};
use super::{Ctx, insert};
use crate::cli::{IfMatchArgs, RepoArg, WriteArgs, outcome};
use crate::error::{Error, Result};
use crate::output;
use clap::{Args, Subcommand};
use reqwest::Method;
use serde_json::{Map, Value, json};

#[derive(Debug, Args)]
pub struct EditArgs {
    #[command(flatten)]
    repo: RepoArg,
    /// A label, as name:#rrggbb
    #[arg(long = "label", value_name = "NAME:COLOR")]
    labels: Option<Vec<String>>,
    /// A state, as "id | name", or "id | name | terminal" if an issue in it is closed
    #[arg(long = "state", value_name = "STATE")]
    states: Option<Vec<String>>,
    /// A priority, as "id | name", the highest first
    #[arg(long = "priority", value_name = "PRIORITY")]
    priorities: Option<Vec<String>>,
    /// A kind, as "id | name", or "id | name | level", 1 the highest level
    #[arg(long = "kind", value_name = "KIND")]
    kinds: Option<Vec<String>>,
    #[command(flatten)]
    if_match: IfMatchArgs,
    #[command(flatten)]
    write: WriteArgs,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Show what a repo's issues can be (needs tracker_settings:write)
    #[command(
        after_help = "Examples:\n  gq tracker-settings view -R team/api\n  gq tracker-settings view -R team/api --json"
    )]
    View {
        #[command(flatten)]
        repo: RepoArg,
    },
    /// Change what a repo's issues can be (needs tracker_settings:write)
    #[command(after_help = "\
Repeat an option for each entry. Together they replace the whole list, so name what is to stay
too, in order; what isn't given stays as it is. `view` shows the entries as this takes them.
\"\" alone empties the labels, and puts the priorities or the kinds back on the defaults.
An id is what the issues hold; a name is free to change. What some issue has isn't dropped.
--state, --priority and --kind also need issues:write and confidential_issues:write, as that
can tell of a confidential issue.

Examples:
  gq tracker-settings edit -R team/api --label bug:#d73a4a --label docs:#0075ca
  gq tracker-settings edit -R team/api --state \"open | Open\" --state \"review | To review\" --state \"closed | Closed | terminal\"
  gq tracker-settings edit -R team/api --kind \"epic | Epic | 1\" --kind \"task | Task | 2\" --dry-run
  gq tracker-settings edit -R team/api --priority \"\"")]
    Edit(EditArgs),
}

pub async fn run(command: Command, ctx: &Ctx) -> Result<()> {
    let client = ctx.client()?;
    match command {
        Command::View { repo } => {
            let url = client.repo_resource(&repo.repo, &["tracker", "settings"]).await?;
            let body = client.get_versioned(url).await?;
            ctx.out.show(&body, describe);
        }
        Command::Edit(args) => {
            let fields = changed(&args)?;
            if fields.is_empty() {
                return Err(nothing_to_change("--label, --state, --priority or --kind"));
            }
            let url = client.repo_resource(&args.repo.repo, &["tracker", "settings"]).await?;
            let body = client
                .write_matching(
                    Method::PATCH,
                    url,
                    Some(&Value::Object(fields)),
                    &args.write,
                    version(&args.if_match).as_deref(),
                )
                .await?;
            ctx.out.show(&body, |settings| {
                let done = outcome(&args.write, "Updated", "Would update");
                format!(
                    "{done} the tracker settings of {}\n\n{}",
                    args.repo.repo,
                    describe(settings)
                )
            });
        }
    }
    Ok(())
}

fn changed(args: &EditArgs) -> Result<Map<String, Value>> {
    let mut fields = Map::new();
    insert(&mut fields, "labels", entries(args.labels.as_deref(), label)?);
    insert(&mut fields, "states", entries(args.states.as_deref(), state)?);
    insert(
        &mut fields,
        "priorities",
        entries(args.priorities.as_deref(), priority)?,
    );
    insert(&mut fields, "kinds", entries(args.kinds.as_deref(), kind)?);
    Ok(fields)
}

/// The list the repeated option makes, `""` making none of its own.
fn entries(given: Option<&[String]>, entry: fn(&str) -> Option<Value>) -> Result<Option<Value>> {
    let Some(given) = given else {
        return Ok(None);
    };
    given
        .iter()
        .map(|raw| raw.trim())
        .filter(|raw| !raw.is_empty())
        .map(|raw| {
            entry(raw).ok_or_else(|| {
                Error::usage(format!("`{raw}` is not an entry of that list"))
                    .with_hint("`gq tracker-settings edit --help` shows how each is written")
            })
        })
        .collect::<Result<Value>>()
        .map(Some)
}

fn label(raw: &str) -> Option<Value> {
    // The last one: a name may have others.
    let (name, color) = raw.rsplit_once(':')?;
    Some(json!({ "name": name.trim(), "color": color.trim() }))
}

fn state(raw: &str) -> Option<Value> {
    let (id, name, kind) = columns(raw)?;
    let terminal = match kind {
        None => false,
        Some("terminal") => true,
        Some(_) => return None,
    };
    Some(json!({ "id": id, "name": name, "terminal": terminal }))
}

fn priority(raw: &str) -> Option<Value> {
    match columns(raw)? {
        (id, name, None) => Some(json!({ "id": id, "name": name })),
        (_, _, Some(_)) => None,
    }
}

fn kind(raw: &str) -> Option<Value> {
    let (id, name, level) = columns(raw)?;
    let level = level.map(str::parse::<u8>).transpose().ok()?;
    Some(json!({ "id": id, "name": name, "level": level }))
}

/// `id | name` and what comes after another `|`, if anything does.
fn columns(raw: &str) -> Option<(&str, &str, Option<&str>)> {
    let mut parts = raw.split('|').map(str::trim);
    let (id, name) = (parts.next()?, parts.next()?);
    let third = parts.next().filter(|part| !part.is_empty());
    parts.next().is_none().then_some((id, name, third))
}

fn describe(settings: &Value) -> String {
    let lines = |key: &str, line: fn(&Value) -> String| {
        let entries = settings[key].as_array().map_or(&[][..], Vec::as_slice);
        if entries.is_empty() {
            return "  -".to_string();
        }
        let lines: Vec<String> = entries.iter().map(|entry| format!("  {}", line(entry))).collect();
        lines.join("\n")
    };
    [
        (
            "Labels",
            lines("labels", |label| {
                format!("{}:{}", output::field(label, "name"), output::field(label, "color"))
            }),
        ),
        (
            "States",
            lines("states", |state| {
                let name = named(state);
                if state["terminal"] == true {
                    format!("{name} | terminal")
                } else {
                    name
                }
            }),
        ),
        ("Priorities", lines("priorities", named)),
        (
            "Kinds",
            lines("kinds", |kind| {
                let name = named(kind);
                if kind["level"].is_null() {
                    name
                } else {
                    format!("{name} | {}", output::field(kind, "level"))
                }
            }),
        ),
    ]
    .map(|(title, lines)| format!("{title}:\n{lines}"))
    .join("\n")
}

fn named(entry: &Value) -> String {
    format!("{} | {}", output::field(entry, "id"), output::field(entry, "name"))
}

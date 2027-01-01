use super::tracker::{Numbered, Status, clearable, nothing_to_change, version};
use super::{Ctx, duration, insert, read_body};
use crate::cli::{BodyArgs, IfMatchArgs, PageArgs, RepoArg, WriteArgs, outcome};
use crate::client::Client;
use crate::error::Result;
use crate::output;
use crate::paging;
use clap::{Args, Subcommand};
use reqwest::{Method, Url};
use serde_json::{Map, Value, json};

#[derive(Debug, Subcommand)]
pub enum Command {
    /// List milestones, soonest due first
    #[command(
        after_help = "Examples:\n  gq milestone list -R team/api\n  gq milestone list -R team/api --status all --json"
    )]
    List {
        #[command(flatten)]
        repo: RepoArg,
        /// Default: open
        #[arg(long, value_enum)]
        status: Option<Status>,
        #[command(flatten)]
        page: PageArgs,
    },
    /// Show a milestone with its issue counts and time totals
    #[command(after_help = "\
The answer's `etag` is the version `gq milestone edit --if-match` holds an edit to.

Example:
  gq milestone view -R team/api 3 --json")]
    View {
        #[command(flatten)]
        milestone: Numbered,
    },
    /// Open a milestone
    #[command(after_help = "\
Dates are YYYY-MM-DD; the start may not fall after the due date.

Example:
  gq milestone create -R team/api --title v1.0 --due-date 2027-03-01 --body \"First stable release\"")]
    Create {
        #[command(flatten)]
        repo: RepoArg,
        #[arg(long)]
        title: String,
        #[command(flatten)]
        body: BodyArgs,
        #[arg(long, value_name = "DATE")]
        due_date: Option<String>,
        #[arg(long, value_name = "DATE")]
        start_date: Option<String>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Change a milestone's title, description or dates
    #[command(after_help = "\
--due-date and --start-date take `none` to clear. Without --if-match the edit holds to the version
this command read; a change landing in between, or a stale --if-match, is exit 5 with code
edit_conflict, and nothing is written. Moving the issue counts doesn't change the version.

Examples:
  gq milestone edit -R team/api 3 --due-date 2027-04-01
  gq milestone edit -R team/api 3 --title v1.0-rc --start-date none --if-match MTc")]
    Edit {
        #[command(flatten)]
        milestone: Numbered,
        #[arg(long)]
        title: Option<String>,
        #[command(flatten)]
        body: BodyArgs,
        #[arg(long, value_name = "DATE|none")]
        due_date: Option<String>,
        #[arg(long, value_name = "DATE|none")]
        start_date: Option<String>,
        #[command(flatten)]
        if_match: IfMatchArgs,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Close an open milestone
    #[command(after_help = "Example:\n  gq milestone close -R team/api 3")]
    Close(StateArgs),
    /// Reopen a closed milestone
    #[command(after_help = "Example:\n  gq milestone reopen -R team/api 3")]
    Reopen(StateArgs),
}

/// An action that takes nothing but the milestone.
#[derive(Debug, Args)]
pub struct StateArgs {
    #[command(flatten)]
    milestone: Numbered,
    #[command(flatten)]
    write: WriteArgs,
}

async fn milestone_url(client: &Client, milestone: &Numbered, action: Option<&str>) -> Result<Url> {
    let number = milestone.number.to_string();
    let mut segments = vec!["milestones", number.as_str()];
    segments.extend(action);
    client.repo_resource(&milestone.repo.repo, &segments).await
}

pub async fn run(command: Command, ctx: &Ctx) -> Result<()> {
    let client = ctx.client()?;
    match command {
        Command::List { repo, status, page } => {
            let mut url = client.repo_resource(&repo.repo, &["milestones"]).await?;
            if let Some(status) = status {
                url.query_pairs_mut().append_pair("status", status.as_str());
            }
            let body = paging::list(&client, &url, &page, ctx.out).await?;
            ctx.out.show(&body, |body| {
                let rows: Vec<Vec<String>> = output::items(body)
                    .iter()
                    .map(|m| {
                        vec![
                            output::field(m, "number"),
                            output::field(m, "status"),
                            output::field(m, "due_date"),
                            progress(m),
                            output::field(m, "title"),
                        ]
                    })
                    .collect();
                output::table(&["NUMBER", "STATUS", "DUE", "ISSUES", "TITLE"], &rows)
            });
            ctx.out.more(&body);
        }
        Command::View { milestone } => {
            let mut url = milestone_url(&client, &milestone, None).await?;
            // The totals are added up only when asked for.
            url.query_pairs_mut().append_pair("time", "true");
            let body = client.get_versioned(url).await?;
            ctx.out.show(&body, describe);
        }
        Command::Create {
            repo,
            title,
            body,
            due_date,
            start_date,
            write,
        } => {
            let mut fields = Map::new();
            fields.insert("title".into(), json!(title));
            insert(&mut fields, "description", read_body(&body)?.map(Value::from));
            insert(&mut fields, "due_date", due_date.map(Value::from));
            insert(&mut fields, "start_date", start_date.map(Value::from));
            let url = client.repo_resource(&repo.repo, &["milestones"]).await?;
            let answer = client
                .write(Method::POST, url, Some(&Value::Object(fields)), &write)
                .await?;
            ctx.out.show(&answer, |m| done(&write, "Opened", "Would open", m));
        }
        Command::Edit {
            milestone,
            title,
            body,
            due_date,
            start_date,
            if_match,
            write,
        } => {
            let mut fields = Map::new();
            insert(&mut fields, "title", title.map(Value::from));
            insert(&mut fields, "description", read_body(&body)?.map(Value::from));
            insert(&mut fields, "due_date", clearable(due_date));
            insert(&mut fields, "start_date", clearable(start_date));
            if fields.is_empty() {
                return Err(nothing_to_change("--title, --body, --due-date or --start-date"));
            }
            let answer = client
                .write_matching(
                    Method::PATCH,
                    milestone_url(&client, &milestone, None).await?,
                    Some(&Value::Object(fields)),
                    &write,
                    version(&if_match).as_deref(),
                )
                .await?;
            ctx.out.show(&answer, |m| done(&write, "Updated", "Would update", m));
        }
        Command::Close(args) => change(ctx, &client, "close", ("Closed", "Would close"), args).await?,
        Command::Reopen(args) => change(ctx, &client, "reopen", ("Reopened", "Would reopen"), args).await?,
    }
    Ok(())
}

async fn change(ctx: &Ctx, client: &Client, op: &str, verbs: (&str, &str), args: StateArgs) -> Result<()> {
    let url = milestone_url(client, &args.milestone, Some(op)).await?;
    let answer = client.write(Method::POST, url, None, &args.write).await?;
    ctx.out.show(&answer, |m| done(&args.write, verbs.0, verbs.1, m));
    Ok(())
}

/// `closed/total` issues.
fn progress(milestone: &Value) -> String {
    let count = |key: &str| milestone[key].as_u64().unwrap_or(0);
    format!(
        "{}/{}",
        count("closed_issues"),
        count("closed_issues") + count("open_issues")
    )
}

fn headline(milestone: &Value) -> String {
    format!(
        "{} [{}]{}",
        output::field(milestone, "title"),
        output::field(milestone, "status"),
        match milestone.get("number").filter(|n| !n.is_null()) {
            Some(_) => format!(" (milestone {})", output::field(milestone, "number")),
            None => String::new(),
        }
    )
}

fn done(write: &WriteArgs, done: &str, would: &str, milestone: &Value) -> String {
    format!("{}:\n{}", outcome(write, done, would), headline(milestone))
}

fn describe(milestone: &Value) -> String {
    let mut out = vec![headline(milestone)];
    out.push(format!(
        "Start: {}   Due: {}   Overdue: {}   Issues closed: {}   Version: {}",
        output::field(milestone, "start_date"),
        output::field(milestone, "due_date"),
        output::field(milestone, "overdue"),
        progress(milestone),
        output::field(milestone, "etag")
    ));
    if let Some(spent) = milestone["time_spent"].as_u64() {
        let minutes = |key: &str| duration::show(milestone[key].as_u64().unwrap_or(0));
        out.push(format!(
            "Time spent: {}   Estimated: {}   Issues without an estimate: {}{}",
            duration::show(spent),
            minutes("time_estimate"),
            output::field(milestone, "issues_without_time_estimate"),
            if milestone["time_partial"] == true {
                "   (something damaged is missing from the totals)"
            } else {
                ""
            }
        ));
    }
    let description = milestone["description"].as_str().unwrap_or_default().trim();
    if !description.is_empty() {
        out.push(String::new());
        out.push(description.to_string());
    }
    out.join("\n")
}

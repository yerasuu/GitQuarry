mod questions;
mod subscription;
mod time;

use super::tracker::{self, Numbered, Status, clearable, nothing_to_change};
use super::{Ctx, duration, insert, names, read_body, read_text};
use crate::cli::{BodyArgs, ConfirmArgs, IfMatchArgs, PageArgs, RepoArg, WriteArgs, outcome};
use crate::client::Client;
use crate::error::{Error, Result};
use crate::output;
use crate::paging;
use clap::{Args, Subcommand};
use reqwest::{Method, Url};
use serde_json::{Map, Value, json};

/// The API takes at most this many operations in one batch.
const MAX_BATCH: usize = 100;

#[derive(Debug, Subcommand)]
pub enum Command {
    /// List issues, newest first unless the query sorts otherwise
    #[command(after_help = "\
--q takes the tracker's search syntax: is:open|closed, label:NAME, no:label, assignee:USER|me|none,
milestone:N|TITLE|none, author:USER|me, sort:created-desc|created-asc|updated-desc, and free words.
`is:open` or `is:closed` in --q overrides --status. `is:confidential` keeps the confidential
issues the token sees, and says nothing of the others.

Examples:
  gq issue list -R team/api
  gq issue list -R team/api --q is:confidential
  gq issue list -R team/api --q \"is:open label:bug assignee:me sort:updated-desc\" --json
  gq issue list -R team/api --status all --all")]
    List {
        #[command(flatten)]
        repo: RepoArg,
        /// Search query; at most 512 bytes
        #[arg(long, value_name = "QUERY")]
        q: Option<String>,
        /// Default: open
        #[arg(long, value_enum)]
        status: Option<Status>,
        #[command(flatten)]
        page: PageArgs,
    },
    /// Show an issue; --timeline adds its comments and events
    #[command(after_help = "\
The answer's `etag` is the version `gq issue edit --if-match` holds an edit to.
With --json, --timeline adds a `timeline` field: the timeline's own page, up to 1000 entries.
`time_spent` and `time_estimate` are in minutes.

Examples:
  gq issue view -R team/api 12
  gq issue view -R team/api 12 --timeline --json")]
    View {
        #[command(flatten)]
        issue: Numbered,
        /// Add its comments and events, oldest first
        #[arg(long)]
        timeline: bool,
    },
    /// List the kinds the repo's issues may have, with their levels
    #[command(after_help = "\
An issue may only sit under one whose kind has a higher level (a lower number); levels may be
skipped. A kind with no level, or an issue with no kind, nests anywhere.

Example:
  gq issue kinds -R team/api --json")]
    Kinds {
        #[command(flatten)]
        repo: RepoArg,
    },
    /// File an issue as the token's owner
    #[command(after_help = "\
Labels, assignees and the milestone are set with `gq issue edit` afterwards. With --parent the
issue is filed under that one in the same write; if the parent doesn't exist or its kind doesn't
have a higher level than the issue's (see `gq issue kinds`), nothing is filed.

A --confidential issue is seen only by the repo's developers, its author and its assignees. It
needs a token with confidential_issues:write; without it nothing is filed.

Examples:
  gq issue create -R team/api --title \"Login fails on Safari\" --body-file steps.md
  gq issue create -R team/api --title \"Flaky test\" --kind bug --priority high --dry-run
  gq issue create -R team/api --title \"Write the migration\" --kind subtask --parent 7
  gq issue create -R team/api --title \"Token leaks in logs\" --body-file report.md --confidential")]
    Create {
        #[command(flatten)]
        repo: RepoArg,
        #[arg(long)]
        title: String,
        #[command(flatten)]
        body: BodyArgs,
        /// One of the repo's priorities
        #[arg(long)]
        priority: Option<String>,
        /// One of the repo's issue kinds
        #[arg(long)]
        kind: Option<String>,
        /// The number of the issue to file it under
        #[arg(long, value_name = "NUMBER")]
        parent: Option<u64>,
        /// Hide it from all but the repo's developers, its author and its assignees
        #[arg(long)]
        confidential: bool,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Change title, body, labels, assignees, milestone, priority, kind, parent, time estimate or confidentiality
    #[command(after_help = "\
--label and --assignee (comma-separated or repeated) replace the whole list; pass \"\" to clear it.
--milestone, --priority, --kind, --parent and --time-estimate take `none` to clear. A parent's kind needs a higher
level than the issue's (see `gq issue kinds`). Without --if-match the edit holds to the version
this command read; a change landing in between, or a stale --if-match, is exit 5 with code
edit_conflict, and nothing is written: view the issue again.

--confidential and --public need a token with confidential_issues:write. --public shows everyone who
reads the repo's issues the whole history: former titles, comments, timeline and questions. It asks
first, and holds to the version read before asking, its thread included, so anything added since
is exit 5. With --yes, pass --if-match with the `etag` of the `view` you reviewed, or whatever was
added after it is published too.

Examples:
  gq issue edit -R team/api 12 --title \"Login fails on Safari 17\"
  gq issue edit -R team/api 12 --label bug,auth --assignee bob --milestone 3
  gq issue edit -R team/api 12 --kind subtask --parent 7 --dry-run
  gq issue edit -R team/api 12 --time-estimate 8h
  gq issue edit -R team/api 12 --body-file new.md --if-match MTc
  gq issue edit -R team/api 12 --confidential
  gq issue edit -R team/api 12 --public --if-match MTc --yes")]
    Edit {
        #[command(flatten)]
        issue: Numbered,
        #[arg(long)]
        title: Option<String>,
        #[command(flatten)]
        body: BodyArgs,
        /// Replaces the labels
        #[arg(long, value_delimiter = ',')]
        label: Option<Vec<String>>,
        /// Replaces the assignees (usernames)
        #[arg(long, value_delimiter = ',')]
        assignee: Option<Vec<String>>,
        /// A milestone number, or none
        #[arg(long, value_name = "NUMBER|none")]
        milestone: Option<String>,
        /// One of the repo's priorities, or none
        #[arg(long)]
        priority: Option<String>,
        /// One of the repo's issue kinds, or none; its level must fit between the parent's and the children's
        #[arg(long)]
        kind: Option<String>,
        /// The number of the issue to put it under, or none
        #[arg(long, value_name = "NUMBER|none")]
        parent: Option<String>,
        /// How long the work should take, as in 8h or 1h30m, or none
        #[arg(long, value_name = "DURATION|none", value_parser = duration::parse_or_none)]
        time_estimate: Option<Value>,
        /// Hide it from all but the repo's developers, its author and its assignees
        #[arg(long, conflicts_with = "public")]
        confidential: bool,
        /// Make a confidential issue public, with its whole history (asks first; --yes to skip)
        #[arg(long)]
        public: bool,
        /// With --public: don't ask; required when stdin is not a terminal
        #[arg(short = 'y', long, requires = "public")]
        yes: bool,
        #[command(flatten)]
        if_match: IfMatchArgs,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Close an open issue
    #[command(after_help = "Example:\n  gq issue close -R team/api 12")]
    Close(StateArgs),
    /// Reopen a closed issue
    #[command(after_help = "Example:\n  gq issue reopen -R team/api 12")]
    Reopen(StateArgs),
    /// List, add, edit and delete comments
    #[command(subcommand)]
    Comment(CommentCommand),
    /// Log, list, edit and delete time spent on an issue
    #[command(subcommand)]
    Time(time::Command),
    /// List, add and remove the issues related to one
    #[command(subcommand)]
    Related(RelatedCommand),
    /// Put a question on an issue to one person, who has to answer it
    #[command(after_help = "\
To ask two people, ask twice. Developers, the issue's author and its assignees may ask; the person
asked has a role on the repo or filed the issue. Asking gives nobody access to it.

Examples:
  gq issue ask -R team/api 12 --to bob \"Which browser version?\"
  gq issue ask -R team/api 12 --to bob - < question.md")]
    Ask(questions::AskArgs),
    /// Answer a question put to you
    #[command(after_help = "Example:\n  gq issue answer -R team/api 12 ID \"Safari 17\"")]
    Answer(questions::AnswerArgs),
    /// List the questions on an issue, or on every issue of the repo
    #[command(after_help = "\
On an issue they go oldest first, across the repo newest first. A page of the repo's may hold
fewer than --limit, or none, and still have a next cursor.

Examples:
  gq issue questions -R team/api --mine --state open
  gq issue questions -R team/api 12 --json")]
    Questions(questions::ListArgs),
    /// Be told of every new comment on an issue (`gq notifications list`)
    #[command(after_help = "\
For the token's owner alone; it gives access to nothing. Reading the issue is enough, with a token
that holds issues:write.

Example:
  gq issue subscribe -R team/api 12")]
    Subscribe(StateArgs),
    /// Go back to the default, from a subscription or a mute
    #[command(after_help = "\
You are still told if you are mentioned, assigned, asked or answered, and of comments if the issue
is yours or is assigned to you. Commenting on it, or being mentioned, subscribes you again; `mute`
doesn't.

Example:
  gq issue unsubscribe -R team/api 12")]
    Unsubscribe(StateArgs),
    /// Be told only if you are mentioned, assigned, asked or answered, even on your own issue
    #[command(after_help = "Example:\n  gq issue mute -R team/api 12")]
    Mute(StateArgs),
    /// Show whether you are subscribed to an issue or muted it
    #[command(after_help = "Example:\n  gq issue subscription -R team/api 12 --json")]
    Subscription {
        #[command(flatten)]
        issue: Numbered,
    },
    /// List the merge requests linked to an issue (`gq mr issue add` links one)
    #[command(after_help = "Example:\n  gq issue merges -R team/api 12 --json")]
    Merges {
        #[command(flatten)]
        issue: Numbered,
    },
    /// Run up to 100 creates, edits, closes, reopens and comments from a JSON file in one request
    #[command(after_help = "\
The input is `{\"operations\": [...]}` or the bare array. Each operation has `op` (create, edit,
close, reopen or comment), `number` (all but create), for an edit an optional `if_match`, and the
fields its own command takes; `confidential` is true or false. An edit with
`\"confidential\": false` publishes the issue's whole history, so it needs an `if_match` and gq
asks first (--yes to skip):

  [{\"op\": \"create\", \"title\": \"Docs: describe the batch\", \"kind\": \"subtask\", \"parent\": 7},
   {\"op\": \"edit\", \"number\": 12, \"if_match\": \"\\\"MTc\\\"\", \"labels\": [\"bug\"]},
   {\"op\": \"comment\", \"number\": 12, \"body\": \"Fixed in !40\"},
   {\"op\": \"close\", \"number\": 12}]

Not a transaction: operations run in order, one that fails (an edit_conflict, say) reports its error
in its result and the rest still run. gq exits 0 whenever the batch ran; read each result's
`status`. With --json the answer is the server's `{\"results\": [...]}`.

Examples:
  gq issue batch -R team/api --input ops.json --dry-run
  echo '[{\"op\": \"close\", \"number\": 12}]' | gq issue batch -R team/api --input -
  gq issue batch -R team/api --input publish.json --yes")]
    Batch {
        #[command(flatten)]
        repo: RepoArg,
        /// The operations, from a file or - for stdin
        #[arg(long, value_name = "FILE")]
        input: String,
        /// Don't ask before an edit that makes an issue public; required when stdin is not a terminal
        #[arg(short = 'y', long)]
        yes: bool,
        #[command(flatten)]
        write: WriteArgs,
    },
}

#[derive(Debug, Subcommand)]
pub enum CommentCommand {
    /// List an issue's comments, oldest first, with each one's id and version
    #[command(after_help = "Example:\n  gq issue comment list -R team/api 12 --json")]
    List {
        #[command(flatten)]
        issue: Numbered,
        #[command(flatten)]
        page: PageArgs,
    },
    /// Comment on an issue as the token's owner
    #[command(
        after_help = "Examples:\n  gq issue comment add -R team/api 12 --body \"Fixed in !40\"\n  gq issue comment add -R team/api 12 --body-file - < notes.md"
    )]
    Add {
        #[command(flatten)]
        issue: Numbered,
        #[command(flatten)]
        body: BodyArgs,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Edit your own comment
    #[command(after_help = "\
COMMENT is the id `comment list` or `view --timeline` shows; its `etag` is what --if-match takes.

Example:
  gq issue comment edit -R team/api 12 20261222T101500Z-ab12 --body \"Fixed in !41\"")]
    Edit {
        #[command(flatten)]
        issue: Numbered,
        /// The comment's id
        comment: String,
        #[command(flatten)]
        body: BodyArgs,
        #[command(flatten)]
        if_match: IfMatchArgs,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Delete your comment, or anyone's as a developer (asks first; --yes to skip)
    #[command(
        after_help = "Examples:\n  gq issue comment delete -R team/api 12 COMMENT --dry-run\n  gq issue comment delete -R team/api 12 COMMENT --yes"
    )]
    Delete {
        #[command(flatten)]
        issue: Numbered,
        /// The comment's id
        comment: String,
        #[command(flatten)]
        confirm: ConfirmArgs,
        #[command(flatten)]
        write: WriteArgs,
    },
}

#[derive(Debug, Subcommand)]
pub enum RelatedCommand {
    /// List the issues related to one
    #[command(after_help = "Example:\n  gq issue related list -R team/api 12 --json")]
    List {
        #[command(flatten)]
        issue: Numbered,
    },
    /// Relate an issue to others of its repo; a link both issues show, with no other effect
    #[command(after_help = "Example:\n  gq issue related add -R team/api 12 21 30")]
    Add(RelatedArgs),
    /// Take away the links between an issue and others
    #[command(after_help = "Example:\n  gq issue related remove -R team/api 12 21")]
    Remove(RelatedArgs),
}

#[derive(Debug, Args)]
pub struct RelatedArgs {
    #[command(flatten)]
    issue: Numbered,
    /// The other issues' numbers
    #[arg(required = true, value_name = "OTHER")]
    others: Vec<u64>,
    #[command(flatten)]
    write: WriteArgs,
}

/// An action that takes nothing but the issue.
#[derive(Debug, Args)]
pub struct StateArgs {
    #[command(flatten)]
    issue: Numbered,
    #[command(flatten)]
    write: WriteArgs,
}

async fn issue_url(client: &Client, issue: &Numbered, below: &[&str]) -> Result<Url> {
    let number = issue.number.to_string();
    let mut segments = vec!["issues", number.as_str()];
    segments.extend(below);
    client.repo_resource(&issue.repo.repo, &segments).await
}

fn text_of(body: &BodyArgs, what: &str) -> Result<String> {
    read_body(body)?.ok_or_else(|| Error::usage(format!("{what} needs --body or --body-file")))
}

pub async fn run(command: Command, ctx: &Ctx) -> Result<()> {
    let client = ctx.client()?;
    match command {
        Command::List { repo, q, status, page } => {
            let mut url = client.repo_resource(&repo.repo, &["issues"]).await?;
            if let Some(q) = &q {
                url.query_pairs_mut().append_pair("q", q);
            }
            if let Some(status) = status {
                url.query_pairs_mut().append_pair("status", status.as_str());
            }
            let body = paging::list(&client, &url, &page, ctx.out).await?;
            ctx.out.show(&body, |body| {
                let rows: Vec<Vec<String>> = output::items(body)
                    .iter()
                    .map(|issue| {
                        vec![
                            format!("#{}", output::field(issue, "number")),
                            status_of(issue),
                            output::list(issue, "labels"),
                            output::field(issue, "author"),
                            output::field(issue, "title"),
                        ]
                    })
                    .collect();
                output::table(&["NUMBER", "STATUS", "LABELS", "AUTHOR", "TITLE"], &rows)
            });
            ctx.out.more(&body);
        }
        Command::View { issue, timeline } => {
            let mut url = issue_url(&client, &issue, &[]).await?;
            // The totals are added up only when asked for.
            url.query_pairs_mut().append_pair("time", "true");
            let mut body = client.get_versioned(url).await?;
            if timeline {
                let url = issue_url(&client, &issue, &["timeline"]).await?;
                let page = PageArgs {
                    limit: None,
                    cursor: None,
                    all: true,
                };
                body["timeline"] = paging::list(&client, &url, &page, ctx.out).await?;
            }
            ctx.out.show(&body, describe);
        }
        Command::Kinds { repo } => {
            let url = client.repo_resource(&repo.repo, &["issues", "kinds"]).await?;
            let body = client.get(url).await?;
            ctx.out.show(&body, |body| {
                let rows: Vec<Vec<String>> = body["kinds"]
                    .as_array()
                    .map_or(&[][..], Vec::as_slice)
                    .iter()
                    .map(|kind| ["id", "name", "level"].map(|name| output::field(kind, name)).to_vec())
                    .collect();
                output::table(&["ID", "NAME", "LEVEL"], &rows)
            });
        }
        Command::Create {
            repo,
            title,
            body,
            priority,
            kind,
            parent,
            confidential,
            write,
        } => {
            let mut fields = Map::new();
            fields.insert("title".into(), json!(title));
            insert(&mut fields, "body", read_body(&body)?.map(Value::from));
            insert(&mut fields, "priority", priority.map(Value::from));
            insert(&mut fields, "kind", kind.map(Value::from));
            insert(&mut fields, "parent", parent.map(Value::from));
            insert(&mut fields, "confidential", confidential.then_some(Value::Bool(true)));
            let url = client.repo_resource(&repo.repo, &["issues"]).await?;
            let answer = client
                .write(Method::POST, url, Some(&Value::Object(fields)), &write)
                .await?;
            ctx.out
                .show(&answer, |issue| done(&write, "Opened", "Would open", issue));
        }
        Command::Edit {
            issue,
            title,
            body,
            label,
            assignee,
            milestone,
            priority,
            kind,
            parent,
            time_estimate,
            confidential,
            public,
            yes,
            if_match,
            write,
        } => {
            let mut fields = Map::new();
            insert(&mut fields, "title", title.map(Value::from));
            insert(&mut fields, "body", read_body(&body)?.map(Value::from));
            insert(&mut fields, "labels", names(label));
            insert(&mut fields, "assignees", names(assignee));
            insert(&mut fields, "milestone", number_field(milestone, "a milestone")?);
            insert(&mut fields, "priority", clearable(priority));
            insert(&mut fields, "kind", clearable(kind));
            insert(&mut fields, "parent", number_field(parent, "an issue")?);
            insert(&mut fields, "time_estimate", time_estimate);
            insert(
                &mut fields,
                "confidential",
                (confidential || public).then_some(Value::Bool(confidential)),
            );
            if fields.is_empty() {
                return Err(nothing_to_change(
                    "--title, --body, --label, --assignee, --milestone, --priority, --kind, --parent, --time-estimate, \
                     --confidential or --public",
                ));
            }
            let url = issue_url(&client, &issue, &[]).await?;
            let mut version = tracker::version(&if_match);
            if public {
                // Read before asking: what is added while the question waits
                // must make the server refuse, not get published.
                if version.is_none() {
                    version = client.get_versioned(url.clone()).await?["etag"]
                        .as_str()
                        .map(str::to_string);
                }
                if !yes && !write.dry_run {
                    output::confirm(&format!(
                        "Make #{} of {} public, with its whole history",
                        issue.number, issue.repo.repo
                    ))?;
                }
            }
            let answer = client
                .write_matching(
                    Method::PATCH,
                    url,
                    Some(&Value::Object(fields)),
                    &write,
                    version.as_deref(),
                )
                .await?;
            ctx.out
                .show(&answer, |issue| done(&write, "Updated", "Would update", issue));
        }
        Command::Close(args) => change(ctx, &client, "close", ("Closed", "Would close"), args).await?,
        Command::Reopen(args) => change(ctx, &client, "reopen", ("Reopened", "Would reopen"), args).await?,
        Command::Comment(command) => comment(command, ctx, &client).await?,
        Command::Time(command) => time::run(command, ctx, &client).await?,
        Command::Related(command) => related(command, ctx, &client).await?,
        Command::Ask(args) => questions::ask(args, ctx, &client).await?,
        Command::Answer(args) => questions::answer(args, ctx, &client).await?,
        Command::Questions(args) => questions::list(args, ctx, &client).await?,
        Command::Subscribe(args) => subscription::set("subscribed", args, ctx, &client).await?,
        Command::Unsubscribe(args) => subscription::set("default", args, ctx, &client).await?,
        Command::Mute(args) => subscription::set("muted", args, ctx, &client).await?,
        Command::Subscription { issue } => subscription::view(&issue, ctx, &client).await?,
        Command::Merges { issue } => {
            let body = client.get(issue_url(&client, &issue, &["merges"]).await?).await?;
            ctx.out.show(&body, merges_table);
            ctx.out.more(&body);
        }
        Command::Batch {
            repo,
            input,
            yes,
            write,
        } => {
            let operations = operations(&read_text(&input)?)?;
            let published = published(&operations);
            if !published.is_empty() && !yes && !write.dry_run {
                output::confirm(&format!(
                    "Make {} of {} public, with their whole history",
                    published.join(", "),
                    repo.repo
                ))?;
            }
            let url = client.repo_resource(&repo.repo, &["issues", "batch"]).await?;
            let answer = client
                .write(Method::POST, url, Some(&json!({ "operations": operations })), &write)
                .await?;
            ctx.out.show(&answer, |answer| batch_report(&write, answer));
        }
    }
    Ok(())
}

async fn comment(command: CommentCommand, ctx: &Ctx, client: &Client) -> Result<()> {
    match command {
        CommentCommand::List { issue, page } => {
            let url = issue_url(client, &issue, &["comments"]).await?;
            let body = paging::list(client, &url, &page, ctx.out).await?;
            ctx.out.show(&body, |body| {
                output::items(body)
                    .iter()
                    .map(comment_text)
                    .collect::<Vec<_>>()
                    .join("\n")
            });
            ctx.out.more(&body);
        }
        CommentCommand::Add { issue, body, write } => {
            let fields = json!({ "body": text_of(&body, "a comment")? });
            let url = issue_url(client, &issue, &["comments"]).await?;
            let answer = client.write(Method::POST, url, Some(&fields), &write).await?;
            ctx.out.show(&answer, |_| {
                outcome(
                    &write,
                    &format!("Commented on #{}", issue.number),
                    &format!("Would comment on #{}", issue.number),
                )
            });
        }
        CommentCommand::Edit {
            issue,
            comment,
            body,
            if_match,
            write,
        } => {
            let fields = json!({ "body": text_of(&body, "a comment")? });
            let url = issue_url(client, &issue, &["comments", &comment]).await?;
            let answer = client
                .write_matching(
                    Method::PATCH,
                    url,
                    Some(&fields),
                    &write,
                    tracker::version(&if_match).as_deref(),
                )
                .await?;
            ctx.out.show(&answer, |_| {
                outcome(
                    &write,
                    &format!("Edited comment {comment} on #{}", issue.number),
                    &format!("Would edit comment {comment} on #{}", issue.number),
                )
            });
        }
        CommentCommand::Delete {
            issue,
            comment,
            confirm,
            write,
        } => {
            if !confirm.yes && !write.dry_run {
                output::confirm(&format!(
                    "Delete comment {comment} on #{} of {}",
                    issue.number, issue.repo.repo
                ))?;
            }
            let url = issue_url(client, &issue, &["comments", &comment]).await?;
            let answer = client.write(Method::DELETE, url, None, &write).await?;
            ctx.out.show(&answer, |_| {
                outcome(
                    &write,
                    &format!("Deleted comment {comment} on #{}", issue.number),
                    &format!("Would delete comment {comment} on #{}", issue.number),
                )
            });
        }
    }
    Ok(())
}

async fn related(command: RelatedCommand, ctx: &Ctx, client: &Client) -> Result<()> {
    let (field, args) = match command {
        RelatedCommand::List { issue } => {
            let body = client.get(issue_url(client, &issue, &["related"]).await?).await?;
            ctx.out.show(&body, related_table);
            ctx.out.more(&body);
            return Ok(());
        }
        RelatedCommand::Add(args) => ("add", args),
        RelatedCommand::Remove(args) => ("remove", args),
    };
    let url = issue_url(client, &args.issue, &["related"]).await?;
    let fields = json!({ field: args.others });
    let answer = client.write(Method::POST, url, Some(&fields), &args.write).await?;
    ctx.out.show(&answer, |body| {
        let number = args.issue.number;
        let head = outcome(
            &args.write,
            &format!("Updated what #{number} is related to"),
            &format!("Would update what #{number} is related to"),
        );
        format!("{head}:\n{}", related_table(body))
    });
    Ok(())
}

fn related_table(body: &Value) -> String {
    let rows: Vec<Vec<String>> = output::items(body)
        .iter()
        .map(|issue| {
            vec![
                format!("#{}", output::field(issue, "number")),
                status_of(issue),
                output::field(issue, "kind"),
                output::field(issue, "title"),
            ]
        })
        .collect();
    output::table(&["NUMBER", "STATUS", "KIND", "TITLE"], &rows)
}

fn merges_table(body: &Value) -> String {
    let rows: Vec<Vec<String>> = output::items(body)
        .iter()
        .map(|mr| {
            vec![
                format!("!{}", output::field(mr, "number")),
                output::field(mr, "status"),
                if mr["closes"].as_bool() == Some(true) {
                    "yes"
                } else {
                    "no"
                }
                .to_string(),
                output::field(mr, "title"),
            ]
        })
        .collect();
    output::table(&["NUMBER", "STATUS", "CLOSES", "TITLE"], &rows)
}

async fn change(ctx: &Ctx, client: &Client, op: &str, verbs: (&str, &str), args: StateArgs) -> Result<()> {
    let url = issue_url(client, &args.issue, &[op]).await?;
    let answer = client.write(Method::POST, url, None, &args.write).await?;
    ctx.out
        .show(&answer, |issue| done(&args.write, verbs.0, verbs.1, issue));
    Ok(())
}

/// A `NUMBER|none` flag as the field it sets; `what` the number is of.
fn number_field(raw: Option<String>, what: &str) -> Result<Option<Value>> {
    let Some(raw) = raw else { return Ok(None) };
    if raw.eq_ignore_ascii_case("none") {
        return Ok(Some(Value::Null));
    }
    raw.trim()
        .parse::<u64>()
        .map(|number| Some(json!(number)))
        .map_err(|_| Error::usage(format!("`{raw}` is not {what} number")).with_hint("pass a number, or none"))
}

/// The operations in `text`: the `{"operations": [...]}` the API takes or
/// the bare array, checked against the API's cap so a long file is refused
/// before anything is sent.
fn operations(text: &str) -> Result<Vec<Value>> {
    let parsed: Value =
        serde_json::from_str(text).map_err(|e| Error::usage(format!("the batch input is not JSON: {e}")))?;
    let list = match parsed {
        Value::Array(list) => list,
        Value::Object(mut fields) => match fields.remove("operations") {
            Some(Value::Array(list)) => list,
            _ => return Err(Error::usage("the batch input has no `operations` array")),
        },
        _ => {
            return Err(Error::usage(
                "the batch input must be an array or {\"operations\": [...]}",
            ));
        }
    };
    if list.is_empty() || list.len() > MAX_BATCH {
        return Err(
            Error::usage(format!("a batch holds 1 to {MAX_BATCH} operations, not {}", list.len()))
                .with_hint("split a longer list across several batches"),
        );
    }
    Ok(list)
}

/// The issues the edits in `operations` make public, as `#N`.
fn published(operations: &[Value]) -> Vec<String> {
    operations
        .iter()
        .filter(|op| op["op"] == "edit" && op["confidential"] == false)
        .map(|op| {
            // Only a number reaches the prompt: any other text of the file
            // could carry terminal escapes.
            op["number"]
                .as_u64()
                .map_or_else(|| "an issue".to_string(), |number| format!("#{number}"))
        })
        .collect()
}

fn batch_report(write: &WriteArgs, answer: &Value) -> String {
    let rows: Vec<Vec<String>> = answer["results"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .map(|result| {
            let body = &result["body"];
            let detail = if let Some(code) = body.get("code").and_then(Value::as_str) {
                format!("{code}: {}", output::field(body, "message"))
            } else if body.get("number").is_some_and(|n| !n.is_null()) {
                format!("#{} {}", output::field(body, "number"), output::field(body, "title"))
            } else {
                String::new()
            };
            vec![output::field(result, "index"), output::field(result, "status"), detail]
        })
        .collect();
    let table = output::table(&["INDEX", "STATUS", "RESULT"], &rows);
    if write.dry_run {
        format!("Dry run, nothing changed.\n{table}")
    } else {
        table
    }
}

/// The status, with the confidential mark beside it, where no title or label
/// can forge it.
pub fn status_of(issue: &Value) -> String {
    let status = output::field(issue, "status");
    if issue["confidential"] == true {
        format!("{status}, confidential")
    } else {
        status
    }
}

fn headline(issue: &Value) -> String {
    let number = match issue.get("number").filter(|n| !n.is_null()) {
        Some(_) => format!("#{} ", output::field(issue, "number")),
        None => String::new(),
    };
    format!(
        "{number}{} [{}]\nby {}",
        output::field(issue, "title"),
        status_of(issue),
        output::field(issue, "author")
    )
}

fn done(write: &WriteArgs, done: &str, would: &str, issue: &Value) -> String {
    format!("{}:\n{}", outcome(write, done, would), headline(issue))
}

fn comment_text(comment: &Value) -> String {
    format!(
        "{} {} at {} (version {}):\n    {}",
        output::field(comment, "id"),
        output::field(comment, "author"),
        output::field(comment, "created_at"),
        output::field(comment, "etag"),
        output::field(comment, "body").replace('\n', "\n    ")
    )
}

fn describe(issue: &Value) -> String {
    let mut out = vec![headline(issue)];
    out.push(format!(
        "Labels: {}   Assignees: {}   Milestone: {}   Parent: {}",
        output::list(issue, "labels"),
        output::list(issue, "assignees"),
        output::field(issue, "milestone"),
        output::field(issue, "parent")
    ));
    out.push(format!(
        "Priority: {}   Kind: {}   State: {}   Version: {}",
        output::field(issue, "priority"),
        output::field(issue, "kind"),
        output::field(issue, "state"),
        output::field(issue, "etag")
    ));
    let spent = issue["time_spent"].as_u64().unwrap_or(0);
    let estimate = issue["time_estimate"].as_u64();
    let partial = issue["time_partial"] == true;
    if spent > 0 || estimate.is_some() || partial {
        out.push(format!(
            "Time spent: {}   Estimated: {}{}",
            duration::show(spent),
            estimate.map_or_else(|| "-".to_string(), duration::show),
            if partial {
                "   (damaged entries are missing from the total)"
            } else {
                ""
            }
        ));
    }
    let body = issue["body"].as_str().unwrap_or_default().trim();
    if !body.is_empty() {
        out.push(String::new());
        out.push(body.to_string());
    }
    let entries = output::items(&issue["timeline"]);
    let damaged = issue["timeline"]["unreadable"].as_u64().unwrap_or(0);
    if !entries.is_empty() || damaged > 0 {
        out.push(String::new());
        out.push("Timeline:".to_string());
        for entry in entries {
            out.push(timeline_line(entry));
        }
        if issue["timeline"]["partial"].as_bool() == Some(true) {
            out.push("  (the tracker left older events out)".to_string());
        }
        if damaged > 0 {
            out.push(format!(
                "  (the server left out {damaged} it can't read because the stored record is damaged; its log names them)"
            ));
        }
    }
    out.join("\n")
}

fn timeline_line(entry: &Value) -> String {
    let when = output::field(entry, "created_at");
    let actor = output::field(entry, "actor");
    if entry["kind"] == "comment" {
        format!(
            "  {when} {actor} commented ({}):\n    {}",
            output::field(entry, "id"),
            output::field(entry, "body").replace('\n', "\n    ")
        )
    } else {
        format!("  {when} {actor}: {}", output::field(entry, "type"))
    }
}

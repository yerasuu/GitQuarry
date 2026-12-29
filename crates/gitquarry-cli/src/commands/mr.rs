use super::{Ctx, insert, names, read_body};
use crate::cli::{BodyArgs, ConfirmArgs, PageArgs, RepoArg, WriteArgs, outcome};
use crate::client::{Client, RepoName, append_query};
use crate::error::{Error, Result};
use crate::output;
use crate::paging;
use clap::{ArgGroup, Args, Subcommand, ValueEnum};
use reqwest::{Method, Url};
use serde_json::{Map, Value, json};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Status {
    Open,
    /// Closed and merged ones
    Closed,
    All,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Strategy {
    Merge,
    Squash,
    Rebase,
    FastForward,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Side {
    Old,
    New,
}

/// A merge request of a repo.
#[derive(Debug, Args)]
pub struct Target {
    #[command(flatten)]
    repo: RepoArg,
    /// The merge request's number
    number: u64,
}

/// An action that takes nothing but the merge request.
#[derive(Debug, Args)]
pub struct StateArgs {
    #[command(flatten)]
    target: Target,
    #[command(flatten)]
    write: WriteArgs,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// List merge requests, newest first
    #[command(
        after_help = "Examples:\n  gq mr list -R team/api\n  gq mr list -R team/api --status all --search login --json"
    )]
    List {
        #[command(flatten)]
        repo: RepoArg,
        /// Default: open
        #[arg(long, value_enum)]
        status: Option<Status>,
        /// Only those whose title or description contains this (any case)
        #[arg(long, value_name = "TEXT")]
        search: Option<String>,
        #[command(flatten)]
        page: PageArgs,
    },
    /// Show a merge request with its reviews, comments, source head and mergeability
    #[command(after_help = "Examples:\n  gq mr view -R team/api 12\n  gq mr view -R team/api 12 --json")]
    View {
        #[command(flatten)]
        target: Target,
    },
    /// Show what a merge request changes, from the merge base, as a unified patch
    #[command(after_help = "Examples:\n  gq mr diff -R team/api 12\n  gq mr diff -R team/api 12 src/ --json")]
    Diff {
        #[command(flatten)]
        target: Target,
        /// Only this file or directory
        path: Option<String>,
    },
    /// Open a merge request from a branch (of this repo or a fork) into another
    #[command(after_help = "\
Title and description default to the source tip's commit subject and body.

Examples:
  gq mr create -R team/api --source fix-login --target main
  gq mr create -R team/api --source-repo alice/api --source fix --target main --title \"Fix\" --body-file notes.md")]
    Create {
        #[command(flatten)]
        repo: RepoArg,
        /// The branch with the changes
        #[arg(long, alias = "head", value_name = "BRANCH")]
        source: String,
        /// The branch to merge into
        #[arg(long, alias = "base", value_name = "BRANCH")]
        target: String,
        /// The fork the source branch lives on, as namespace/name (default: this repo)
        #[arg(long, value_name = "NAMESPACE/NAME")]
        source_repo: Option<RepoName>,
        #[arg(long)]
        title: Option<String>,
        #[command(flatten)]
        body: BodyArgs,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Comment on a merge request, or on one line of its diff
    #[command(
        after_help = "Examples:\n  gq mr comment -R team/api 12 --body \"Looks good\"\n  gq mr comment -R team/api 12 --path src/auth.rs --line 40 --body \"Off by one?\""
    )]
    Comment {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        body: BodyArgs,
        /// File of the diff line to comment on
        #[arg(long, requires = "line")]
        path: Option<String>,
        /// Line number in that file
        #[arg(long, requires = "path")]
        line: Option<u32>,
        /// Which side of the diff the line is on (default: new)
        #[arg(long, value_enum, requires = "line")]
        side: Option<Side>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Approve, request changes or comment, bound to the source head you reviewed
    #[command(
        group(ArgGroup::new("verdict").required(true).args(["approve", "request_changes", "comment"])),
        after_help = "\
The review names the source head it is of (--head, as `gq mr view` shows it); without
--head gq uses the head the server reports now. A review of a head that has since moved
is refused (exit 5, code stale_head): view the merge request again.

Examples:
  gq mr review -R team/api 12 --approve
  gq mr review -R team/api 12 --request-changes --body \"Needs a test\" --head 3f2c9e1"
    )]
    Review {
        #[command(flatten)]
        target: Target,
        #[arg(long)]
        approve: bool,
        #[arg(long)]
        request_changes: bool,
        #[arg(long)]
        comment: bool,
        #[command(flatten)]
        body: BodyArgs,
        /// The source head commit you reviewed
        #[arg(long, value_name = "SHA")]
        head: Option<String>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Change title, description, labels, assignees or reviewers
    #[command(after_help = "\
--labels, --assignees and --reviewers replace the whole list; pass \"\" to clear it.

Examples:
  gq mr edit -R team/api 12 --title \"Fix login redirect\"
  gq mr edit -R team/api 12 --labels bug,auth --reviewers bob")]
    Edit {
        #[command(flatten)]
        target: Target,
        #[arg(long)]
        title: Option<String>,
        #[command(flatten)]
        body: BodyArgs,
        /// Comma-separated; replaces the list
        #[arg(long, value_delimiter = ',')]
        labels: Option<Vec<String>>,
        /// Comma-separated usernames; replaces the list
        #[arg(long, value_delimiter = ',')]
        assignees: Option<Vec<String>>,
        /// Comma-separated usernames asked to review; replaces the list
        #[arg(long, value_delimiter = ',')]
        reviewers: Option<Vec<String>>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Close an open merge request
    #[command(after_help = "Example:\n  gq mr close -R team/api 12")]
    Close(StateArgs),
    /// Reopen a closed merge request
    #[command(after_help = "Example:\n  gq mr reopen -R team/api 12")]
    Reopen(StateArgs),
    /// Mark a draft ready for merging
    #[command(after_help = "Example:\n  gq mr ready -R team/api 12")]
    Ready(StateArgs),
    /// Turn an open merge request back into a draft
    #[command(after_help = "Example:\n  gq mr draft -R team/api 12")]
    Draft(StateArgs),
    /// Merge into the target branch (asks first; --yes to skip)
    #[command(after_help = "\
Needs a token with repo:merge or repo:admin; repo:write alone does not merge.
Without --yes, gq asks on the terminal, and refuses (exit 2) when there is none.
--dry-run runs every gate and the conflict check, merges nothing, and needs no --yes.

Examples:
  gq mr merge -R team/api 12 --dry-run
  gq mr merge -R team/api 12 --strategy squash --delete-branch --yes")]
    Merge {
        #[command(flatten)]
        target: Target,
        /// Default: merge
        #[arg(long, value_enum)]
        strategy: Option<Strategy>,
        /// Delete a same-repo source branch once merged
        #[arg(long)]
        delete_branch: bool,
        #[command(flatten)]
        confirm: ConfirmArgs,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// List, link and unlink the issues of a merge request, and choose which ones it closes
    #[command(subcommand)]
    Issue(IssueCommand),
}

#[derive(Debug, Subcommand)]
pub enum IssueCommand {
    /// List the issues linked to a merge request and those its text closes
    #[command(after_help = "Example:\n  gq mr issue list -R team/api 12 --json")]
    List {
        #[command(flatten)]
        target: Target,
    },
    /// Link issues to a merge request, or change whether merging it closes them
    #[command(after_help = "\
What a link says stands above the text: with --no-close, merging leaves the issue open even if the
description says `closes #15`. Without --close or --no-close a link there is stays as it is, and a new
one closes the issue unless it is an epic or a feature.

Examples:
  gq mr issue add -R team/api 12 15 16
  gq mr issue add -R team/api 12 15 --no-close")]
    Add {
        #[command(flatten)]
        issues: IssuesArgs,
        /// Merging closes them
        #[arg(long, conflicts_with = "no_close")]
        close: bool,
        /// Merging leaves them open
        #[arg(long)]
        no_close: bool,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Take away the links between a merge request and issues
    #[command(after_help = "\
An issue that the text closes with `closes #15` is closed on merge again once its link is gone.

Example:
  gq mr issue remove -R team/api 12 15")]
    Remove {
        #[command(flatten)]
        issues: IssuesArgs,
        #[command(flatten)]
        write: WriteArgs,
    },
}

#[derive(Debug, Args)]
pub struct IssuesArgs {
    #[command(flatten)]
    target: Target,
    /// The issues' numbers
    #[arg(required = true, value_name = "ISSUE")]
    issues: Vec<u64>,
}

/// `/repos/<uid>/merges/<number>`, followed by `action` when given.
async fn mr_url(client: &Client, target: &Target, action: Option<&str>) -> Result<Url> {
    let number = target.number.to_string();
    let mut segments = vec!["merges", number.as_str()];
    segments.extend(action);
    client.repo_resource(&target.repo.repo, &segments).await
}

pub async fn run(command: Command, ctx: &Ctx) -> Result<()> {
    let client = ctx.client()?;
    match command {
        Command::List {
            repo,
            status,
            search,
            page,
        } => {
            let mut url = client.repo_resource(&repo.repo, &["merges"]).await?;
            if let Some(status) = status {
                let status = match status {
                    Status::Open => "open",
                    Status::Closed => "closed",
                    Status::All => "all",
                };
                url.query_pairs_mut().append_pair("status", status);
            }
            if let Some(search) = &search {
                url.query_pairs_mut().append_pair("q", search);
            }
            let body = paging::list(&client, &url, &page, ctx.out).await?;
            ctx.out.show(&body, |body| {
                let rows: Vec<Vec<String>> = output::items(body)
                    .iter()
                    .map(|mr| {
                        vec![
                            format!("!{}", output::field(mr, "number")),
                            state(mr),
                            format!(
                                "{} -> {}",
                                output::field(mr, "source_branch"),
                                output::field(mr, "target_branch")
                            ),
                            output::field(mr, "author"),
                            output::field(mr, "title"),
                        ]
                    })
                    .collect();
                output::table(&["NUMBER", "STATUS", "BRANCHES", "AUTHOR", "TITLE"], &rows)
            });
            ctx.out.more(&body);
        }
        Command::View { target } => {
            let url = mr_url(&client, &target, None).await?;
            let mut body = client.get(url.clone()).await?;
            paging::whole_threads(&client, &url, &mut body).await?;
            ctx.out.show(&body, describe);
            ctx.out.more(&body);
        }
        Command::Diff { target, path } => {
            let mut url = mr_url(&client, &target, Some("diff")).await?;
            append_query(&mut url, &[("path", path.as_deref())]);
            ctx.out.diff(&client.get(url).await?)?;
        }
        Command::Create {
            repo,
            source,
            target,
            source_repo,
            title,
            body,
            write,
        } => {
            let mut fields = Map::new();
            fields.insert("source_branch".into(), json!(source));
            fields.insert("target_branch".into(), json!(target));
            if let Some(source_repo) = source_repo {
                fields.insert("source_repo".into(), json!(client.repo_uid(&source_repo).await?));
            }
            insert(&mut fields, "title", title.map(Value::from));
            insert(&mut fields, "description", read_body(&body)?.map(Value::from));
            let url = client.repo_resource(&repo.repo, &["merges"]).await?;
            let answer = client
                .write(Method::POST, url, Some(&Value::Object(fields)), &write)
                .await?;
            ctx.out.show(&answer, |mr| done(&write, "Opened", "Would open", mr));
        }
        Command::Comment {
            target,
            body,
            path,
            line,
            side,
            write,
        } => {
            let text = read_body(&body)?.ok_or_else(|| Error::usage("a comment needs --body or --body-file"))?;
            let mut fields = Map::new();
            fields.insert("body".into(), json!(text));
            if let (Some(path), Some(line)) = (path, line) {
                let side = match side {
                    Some(Side::Old) => "old",
                    Some(Side::New) | None => "new",
                };
                fields.insert("anchor".into(), json!({ "path": path, "line": line, "side": side }));
            }
            let answer = client
                .write(
                    Method::POST,
                    mr_url(&client, &target, Some("comments")).await?,
                    Some(&Value::Object(fields)),
                    &write,
                )
                .await?;
            ctx.out.show(&answer, |comment| {
                let prefix = if write.dry_run { "Would add" } else { "Added" };
                format!(
                    "{prefix} a comment by {} on !{}",
                    output::field(comment, "author"),
                    target.number
                )
            });
        }
        Command::Review {
            target,
            approve,
            request_changes,
            comment: _,
            body,
            head,
            write,
        } => {
            let verdict = if approve {
                "approved"
            } else if request_changes {
                "changes_requested"
            } else {
                "commented"
            };
            let mr = mr_url(&client, &target, None).await?;
            let head = match head {
                Some(head) => Value::from(head),
                None => client.get(mr.clone()).await?["head_sha"].clone(),
            };
            let mut fields = Map::new();
            fields.insert("verdict".into(), json!(verdict));
            fields.insert("head_sha".into(), head);
            insert(&mut fields, "body", read_body(&body)?.map(Value::from));
            let answer = client
                .write(
                    Method::POST,
                    paging::below(&mr, "reviews")?,
                    Some(&Value::Object(fields)),
                    &write,
                )
                .await?;
            ctx.out.show(&answer, |review| {
                let prefix = if write.dry_run { "Would record" } else { "Recorded" };
                format!(
                    "{prefix} review `{}` on !{} at {}",
                    output::field(review, "verdict"),
                    target.number,
                    output::short(review["head_sha"].as_str().unwrap_or("-"))
                )
            });
        }
        Command::Edit {
            target,
            title,
            body,
            labels,
            assignees,
            reviewers,
            write,
        } => {
            let mut fields = Map::new();
            insert(&mut fields, "title", title.map(Value::from));
            insert(&mut fields, "description", read_body(&body)?.map(Value::from));
            insert(&mut fields, "labels", names(labels));
            insert(&mut fields, "assignees", names(assignees));
            insert(&mut fields, "reviewers", names(reviewers));
            if fields.is_empty() {
                return Err(Error::usage("nothing to change")
                    .with_hint("pass --title, --body, --labels, --assignees or --reviewers"));
            }
            let answer = client
                .write(
                    Method::PATCH,
                    mr_url(&client, &target, None).await?,
                    Some(&Value::Object(fields)),
                    &write,
                )
                .await?;
            ctx.out.show(&answer, |mr| done(&write, "Updated", "Would update", mr));
        }
        Command::Close(args) => change(ctx, &client, "close", ("Closed", "Would close"), args).await?,
        Command::Reopen(args) => change(ctx, &client, "reopen", ("Reopened", "Would reopen"), args).await?,
        Command::Ready(args) => change(ctx, &client, "ready", ("Marked ready", "Would mark ready"), args).await?,
        Command::Draft(args) => change(ctx, &client, "draft", ("Marked draft", "Would mark draft"), args).await?,
        Command::Merge {
            target,
            strategy,
            delete_branch,
            confirm,
            write,
        } => {
            if !confirm.yes && !write.dry_run {
                output::confirm(&format!("Merge !{} of {}", target.number, target.repo.repo))?;
            }
            let mut fields = Map::new();
            if let Some(strategy) = strategy {
                let strategy = match strategy {
                    Strategy::Merge => "merge",
                    Strategy::Squash => "squash",
                    Strategy::Rebase => "rebase",
                    Strategy::FastForward => "fast_forward",
                };
                fields.insert("strategy".into(), json!(strategy));
            }
            if delete_branch {
                fields.insert("delete_source_branch".into(), json!(true));
            }
            let answer = client
                .write(
                    Method::POST,
                    mr_url(&client, &target, Some("merge")).await?,
                    Some(&Value::Object(fields)),
                    &write,
                )
                .await?;
            ctx.out.show(&answer, |merge| {
                if write.dry_run {
                    format!(
                        "Would merge !{} landing {}",
                        target.number,
                        output::field(merge, "head_sha")
                    )
                } else {
                    let deleted = if merge["source_branch_deleted"].as_bool() == Some(true) {
                        "; source branch deleted"
                    } else {
                        ""
                    };
                    format!(
                        "Merged !{}: target now at {}{deleted}",
                        target.number,
                        output::field(merge, "merge_commit_sha")
                    )
                }
            });
        }
        Command::Issue(command) => linked_issues(command, ctx, &client).await?,
    }
    Ok(())
}

async fn linked_issues(command: IssueCommand, ctx: &Ctx, client: &Client) -> Result<()> {
    let (args, write, fields) = match command {
        IssueCommand::List { target } => {
            let body = client.get(mr_url(client, &target, Some("issues")).await?).await?;
            ctx.out.show(&body, issues_table);
            ctx.out.more(&body);
            return Ok(());
        }
        IssueCommand::Add {
            issues,
            close,
            no_close,
            write,
        } => {
            let closes = (close || no_close).then_some(close);
            let add: Vec<Value> = issues
                .issues
                .iter()
                .map(|number| match closes {
                    Some(closes) => json!({ "number": number, "closes": closes }),
                    None => json!({ "number": number }),
                })
                .collect();
            (issues, write, json!({ "add": add }))
        }
        IssueCommand::Remove { issues, write } => {
            let fields = json!({ "remove": issues.issues });
            (issues, write, fields)
        }
    };
    let url = mr_url(client, &args.target, Some("issues")).await?;
    let answer = client.write(Method::POST, url, Some(&fields), &write).await?;
    ctx.out.show(&answer, |body| {
        let number = args.target.number;
        let head = outcome(
            &write,
            &format!("Updated the issues of !{number}"),
            &format!("Would update the issues of !{number}"),
        );
        format!("{head}:\n{}", issues_table(body))
    });
    Ok(())
}

fn issues_table(body: &Value) -> String {
    let rows: Vec<Vec<String>> = output::items(body)
        .iter()
        .map(|issue| {
            let by_keyword = issue["by_keyword"].as_bool() == Some(true);
            let origin = match (issue["linked"].as_bool() == Some(true), by_keyword) {
                (true, true) => "link, text",
                (true, false) => "link",
                (false, _) => "text",
            };
            vec![
                format!("#{}", output::field(issue, "number")),
                output::field(issue, "status"),
                origin.to_string(),
                if issue["closes"].as_bool() == Some(true) {
                    "yes"
                } else {
                    "no"
                }
                .to_string(),
                output::field(issue, "title"),
            ]
        })
        .collect();
    let mut out = output::table(&["NUMBER", "STATUS", "ORIGIN", "CLOSES", "TITLE"], &rows);
    if body["target_branch_closes"].as_bool() == Some(false) {
        out.push_str("Merging into this branch closes no issue.\n");
    }
    if body["partial"].as_bool() == Some(true) {
        out.push_str("The text closes more issues than are listed.\n");
    }
    out
}

async fn change(ctx: &Ctx, client: &Client, op: &str, verbs: (&str, &str), args: StateArgs) -> Result<()> {
    let answer = client
        .write(
            Method::POST,
            mr_url(client, &args.target, Some(op)).await?,
            None,
            &args.write,
        )
        .await?;
    ctx.out.show(&answer, |mr| done(&args.write, verbs.0, verbs.1, mr));
    Ok(())
}

fn state(mr: &Value) -> String {
    let status = output::field(mr, "status");
    if mr["draft"].as_bool() == Some(true) {
        format!("{status} (draft)")
    } else {
        status
    }
}

fn headline(mr: &Value) -> String {
    format!(
        "!{} {} [{}]\n{} wants to merge {} into {}",
        output::field(mr, "number"),
        output::field(mr, "title"),
        state(mr),
        output::field(mr, "author"),
        output::field(mr, "source_branch"),
        output::field(mr, "target_branch")
    )
}

fn done(write: &WriteArgs, done: &str, would: &str, mr: &Value) -> String {
    format!("{}:\n{}", outcome(write, done, would), headline(mr))
}

fn describe(mr: &Value) -> String {
    let mut out = vec![headline(mr)];
    out.push(format!(
        "Labels: {}   Assignees: {}   Reviewers: {}",
        output::list(mr, "labels"),
        output::list(mr, "assignees"),
        output::list(mr, "requested_reviewers")
    ));
    out.push(format!(
        "Source head: {}   Can merge: {}",
        output::field(mr, "head_sha"),
        output::field(mr, "can_merge")
    ));
    if let Some(m) = mr.get("mergeability").filter(|m| !m.is_null()) {
        let conflicts = output::list(m, "conflicts");
        out.push(format!(
            "Fast-forward: {}   Conflicts: {conflicts}",
            output::field(m, "fast_forwardable")
        ));
    }
    if mr["status"] == "merged" {
        out.push(format!(
            "Merged by {} at {} as {}",
            output::field(mr, "merged_by"),
            output::field(mr, "merged_at"),
            output::field(mr, "merge_commit_sha")
        ));
    }
    let description = mr["description"].as_str().unwrap_or_default().trim();
    if !description.is_empty() {
        out.push(String::new());
        out.push(description.to_string());
    }
    let reviews = &mr["reviews"];
    let items = output::items(reviews);
    if !items.is_empty() {
        out.push(String::new());
        out.push(format!(
            "Reviews (approved by: {}; changes requested by: {})",
            output::list(reviews, "approved_by"),
            output::list(reviews, "changes_requested_by")
        ));
        for review in items {
            out.push(format!(
                "  {} {} on {}{}: {}",
                output::field(review, "author"),
                output::field(review, "verdict"),
                output::short(review["head_sha"].as_str().unwrap_or("-")),
                if review["current"].as_bool() == Some(true) {
                    ""
                } else {
                    " (outdated)"
                },
                output::field(review, "body")
            ));
        }
    }
    if let Some(comments) = mr["comments"].as_array().filter(|c| !c.is_empty()) {
        out.push(String::new());
        out.push("Comments:".to_string());
        for comment in comments {
            let anchor = match comment.get("anchor").filter(|a| !a.is_null()) {
                Some(a) => format!(
                    " on {}:{} ({})",
                    output::field(a, "path"),
                    output::field(a, "line"),
                    output::field(a, "side")
                ),
                None => String::new(),
            };
            out.push(format!(
                "  {} at {}{anchor}:\n    {}",
                output::field(comment, "author"),
                output::field(comment, "created_at"),
                output::field(comment, "body").replace('\n', "\n    ")
            ));
        }
    }
    out.join("\n")
}

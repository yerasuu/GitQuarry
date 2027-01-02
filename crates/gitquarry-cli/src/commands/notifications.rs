//! `gq notifications`: what the token's owner was told of, in every repo.

use super::Ctx;
use crate::cli::{PageArgs, WriteArgs, outcome};
use crate::client::{Client, RepoName, append_query};
use crate::error::Result;
use crate::output;
use crate::paging;
use clap::Subcommand;
use reqwest::Method;
use serde_json::{Value, json};
use std::str::FromStr;

#[derive(Debug, Subcommand)]
pub enum Command {
    /// List them, the latest first
    #[command(after_help = "\
One for each issue that mentioned you, was assigned to you or got a comment while you followed it;
the server keeps the latest 200. Only of issues the token may read, and confidential ones only with
confidential_issues:read. `gq issue subscribe` and `gq issue mute` choose what an issue tells you.

Examples:
  gq notifications list --unread
  gq notifications list --all --json")]
    List {
        /// Leave out what was read
        #[arg(long)]
        unread: bool,
        #[command(flatten)]
        page: PageArgs,
    },
    /// Mark them as read
    #[command(after_help = "\
Something that happens to an issue while this runs stays unread. An issue with nothing unread to
mark isn't an error: read the count. A confidential issue's needs confidential_issues:write.

Examples:
  gq notifications read team/api#12 team/web#3
  gq notifications read --all")]
    Read {
        /// The issues they are about, as namespace/name#number
        #[arg(required_unless_present = "all", value_name = "ISSUE")]
        issues: Vec<IssueRef>,
        /// Every one the token may read
        #[arg(long, conflicts_with = "issues")]
        all: bool,
        #[command(flatten)]
        write: WriteArgs,
    },
}

#[derive(Debug, Clone)]
pub struct IssueRef {
    repo: String,
    number: u64,
}

impl FromStr for IssueRef {
    type Err = String;

    fn from_str(raw: &str) -> std::result::Result<IssueRef, String> {
        let named = raw.rsplit_once('#').and_then(|(repo, number)| {
            Some(IssueRef {
                repo: repo.parse::<RepoName>().ok()?.to_string(),
                number: number.parse().ok()?,
            })
        });
        named.ok_or_else(|| format!("`{raw}` is not an issue; write it as namespace/name#number"))
    }
}

pub async fn run(command: Command, ctx: &Ctx) -> Result<()> {
    let client = ctx.client()?;
    match command {
        Command::List { unread, page } => {
            let body = list(&client, ctx, unread, &page).await?;
            ctx.out.show(&body, table);
            ctx.out.more(&body);
        }
        Command::Read { issues, all, write } => {
            let every = PageArgs {
                limit: Some(100),
                cursor: None,
                all: true,
            };
            let unread = list(&client, ctx, true, &every).await?;
            let chosen: Vec<Value> = output::items(&unread)
                .iter()
                .filter(|item| all || issues.iter().any(|issue| issue.names(item)))
                .map(|item| json!({ "repo_uid": item["repo_uid"], "issue": item["issue"], "at": item["at"] }))
                .collect();
            let url = client.url(&["notifications", "read"])?;
            let fields = json!({ "notifications": chosen });
            let answer = client.write(Method::POST, url, Some(&fields), &write).await?;
            ctx.out.show(&answer, |answer| {
                let marked = output::field(answer, "marked");
                format!("{} {marked} as read", outcome(&write, "Marked", "Would mark"))
            });
        }
    }
    Ok(())
}

impl IssueRef {
    fn names(&self, item: &Value) -> bool {
        item["repo"] == self.repo.as_str() && item["issue"] == self.number
    }
}

async fn list(client: &Client, ctx: &Ctx, unread: bool, page: &PageArgs) -> Result<Value> {
    let mut url = client.url(&["notifications"])?;
    append_query(&mut url, &[("unread", unread.then_some("true"))]);
    paging::list(client, &url, page, ctx.out).await
}

fn table(body: &Value) -> String {
    let rows: Vec<Vec<String>> = output::items(body)
        .iter()
        .map(|item| {
            let mark = |key: &str, text: &str| if item[key] == true { text } else { "" }.to_string();
            vec![
                format!("{}#{}", output::field(item, "repo"), output::field(item, "issue")),
                output::field(item, "reason"),
                output::field(item, "at"),
                mark("read", "read"),
                format!(
                    "{}{}",
                    mark("confidential", "[confidential] "),
                    output::field(item, "title")
                ),
            ]
        })
        .collect();
    format!(
        "Unread: {}\n{}",
        output::field(body, "unread"),
        output::table(&["ISSUE", "REASON", "AT", "READ", "TITLE"], &rows)
    )
}

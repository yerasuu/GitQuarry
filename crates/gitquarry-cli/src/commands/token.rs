use super::Ctx;
use crate::cli::{PageArgs, WriteArgs};
use crate::client::{RepoName, append_query};
use crate::error::Result;
use crate::{output, paging};
use clap::{Subcommand, ValueEnum};
use reqwest::Method;
use serde_json::{Map, Value, json};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Tier {
    Reporter,
    Developer,
    Maintainer,
    Owner,
}

impl Tier {
    fn as_str(self) -> &'static str {
        match self {
            Tier::Reporter => "reporter",
            Tier::Developer => "developer",
            Tier::Maintainer => "maintainer",
            Tier::Owner => "owner",
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Name repos this token created or forked in its own scope (token with repo:admin)
    #[command(after_help = "\
Only repos this very token created or forked can be added; any other repo
answers not found. A repo the token already names is left as it is, so
repeating the command changes nothing. All or nothing, at most 32 repos per
call; a token names at most 256.

Examples:
  gq repo create scratch --json && gq token add-repo alice/scratch
  gq token add-repo alice/a alice/b --ceiling developer --dry-run --json")]
    AddRepo {
        /// The repos, as namespace/name
        #[arg(required = true, value_name = "NAMESPACE/NAME")]
        repos: Vec<RepoName>,
        /// Highest permission the token gets on them, capped by yours (default: owner)
        #[arg(long, value_enum, value_name = "TIER")]
        ceiling: Option<Tier>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// What this token did: its own audit events, newest first
    #[command(after_help = "\
Only the writes this very token made (repo.create, repo.fork, pat.add_repo,
merges, releases, ...) and only on repos it may still read.

Examples:
  gq token audit
  gq token audit --since 2026-01-31T00:00:00Z --action repo.create --all --json")]
    Audit {
        /// Only events at or after this RFC 3339 time
        #[arg(long, value_name = "TIME")]
        since: Option<String>,
        /// Only events of this action, such as repo.create
        #[arg(long, value_name = "ACTION")]
        action: Option<String>,
        #[command(flatten)]
        page: PageArgs,
    },
}

pub async fn run(command: Command, ctx: &Ctx) -> Result<()> {
    let client = ctx.client()?;
    match command {
        Command::AddRepo { repos, ceiling, write } => {
            let mut fields = Map::new();
            fields.insert("repos".into(), repos.iter().map(ToString::to_string).collect());
            if let Some(ceiling) = ceiling {
                fields.insert("ceiling".into(), json!(ceiling.as_str()));
            }
            let url = client.url(&["tokens", "self", "repos"])?;
            let body = client
                .write(Method::POST, url, Some(&Value::Object(fields)), &write)
                .await?;
            ctx.out.show(&body, |body| added(body, &write));
        }
        Command::Audit { since, action, page } => {
            let mut url = client.url(&["tokens", "self", "audit"])?;
            append_query(&mut url, &[("since", since.as_deref()), ("action", action.as_deref())]);
            let body = paging::list(&client, &url, &page, ctx.out).await?;
            ctx.out.show(&body, |body| {
                let rows: Vec<Vec<String>> = output::items(body)
                    .iter()
                    .map(|event| {
                        vec![
                            output::field(event, "at"),
                            output::field(event, "action"),
                            output::field(event, "repo"),
                            output::field(event, "request_id"),
                        ]
                    })
                    .collect();
                output::table(&["AT", "ACTION", "REPO", "REQUEST"], &rows)
            });
            ctx.out.more(&body);
        }
    }
    Ok(())
}

fn added(body: &Value, write: &WriteArgs) -> String {
    let prefix = if write.dry_run { "Would be: " } else { "" };
    let rows: Vec<Vec<String>> = body["repos"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .map(|repo| {
            let state = if repo["added"].as_bool() == Some(true) {
                "added"
            } else {
                "already named"
            };
            vec![
                output::field(repo, "repo"),
                output::field(repo, "ceiling"),
                state.into(),
            ]
        })
        .collect();
    format!(
        "{prefix}{} of {} repos named by the token\n\n{}",
        output::field(body, "named"),
        output::field(body, "max_named"),
        output::table(&["REPO", "CEILING", "STATE"], &rows)
    )
}

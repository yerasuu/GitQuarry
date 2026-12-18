use super::Ctx;
use crate::cli::{ConfirmArgs, PageArgs, WriteArgs};
use crate::client::{Client, RepoName, append_query};
use crate::error::{Error, Result};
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
answers not found. A repo is given by the uid `gq repo create` or `gq repo
fork` printed: until it is added, the token can't look it up by name. A
namespace/name is looked up first, so it only reaches a repo the token
already names. A repo the token already names is left as it is, so
repeating the command changes nothing. All or nothing, at most 32 repos per
call; a token names at most 256.

Examples:
  gq token add-repo \"$(gq repo create scratch --json | jq -r .uid)\"
  gq token add-repo <uid> <uid> --ceiling developer --dry-run --json")]
    AddRepo {
        /// The repos, by uid (or namespace/name for one the token names)
        #[arg(required = true, value_name = "UID")]
        repos: Vec<String>,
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
    /// Push this token's expiry to N days from now (default 90, or the server's maximum if lower)
    #[command(after_help = "\
Sets the expiry, it doesn't add to it: fewer days than the token has left
shorten it. The server refuses more days than its maximum lifetime, and never
renews past the token's creation plus that maximum. Scopes, repos and paths
never change. An expired token can't renew itself: mint a
new one on /_account/pat.

Examples:
  gq token renew
  gq token renew --days 30 --dry-run --json")]
    Renew {
        /// Days from now the token expires
        #[arg(long, value_name = "N")]
        days: Option<u32>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Revoke this token for good (asks first; --yes to skip)
    #[command(after_help = "\
Every later request with the token fails as an unknown token would, this
command included. The token stays in gq's config until `gq auth logout`.
--dry-run checks the token and revokes nothing, and needs no --yes.

Examples:
  gq token revoke --dry-run
  gq token revoke --yes && gq auth logout")]
    Revoke {
        #[command(flatten)]
        confirm: ConfirmArgs,
        #[command(flatten)]
        write: WriteArgs,
    },
}

pub async fn run(command: Command, ctx: &Ctx) -> Result<()> {
    let client = ctx.client()?;
    match command {
        Command::AddRepo { repos, ceiling, write } => {
            let mut uids = Vec::with_capacity(repos.len());
            for repo in &repos {
                uids.push(repo_uid(&client, repo).await?);
            }
            let mut fields = Map::new();
            fields.insert("repos".into(), json!(uids));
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
        Command::Renew { days, write } => {
            let mut fields = Map::new();
            if let Some(days) = days {
                fields.insert("days".into(), json!(days));
            }
            let url = client.url(&["tokens", "self", "renew"])?;
            let body = client
                .write(Method::POST, url, Some(&Value::Object(fields)), &write)
                .await?;
            ctx.out.show(&body, |body| {
                let previous = match &body["previous_expires_at"] {
                    Value::Null => "never".to_string(),
                    _ => output::field(body, "previous_expires_at"),
                };
                format!(
                    "{}Token {} expires at {} (was {previous})",
                    prefix(&write),
                    output::field(body, "token_uid"),
                    output::field(body, "expires_at")
                )
            });
        }
        Command::Revoke { confirm, write } => {
            if !confirm.yes && !write.dry_run {
                output::confirm("Revoke the token gq is using; nothing can use it again")?;
            }
            let url = client.url(&["tokens", "self"])?;
            let body = client.write(Method::DELETE, url, None, &write).await?;
            ctx.out.show(&body, |body| {
                format!(
                    "{}Revoked token {} ({})",
                    prefix(&write),
                    output::field(body, "token_uid"),
                    output::field(body, "label")
                )
            });
        }
    }
    Ok(())
}

/// `raw` as the uid the API takes: as given, unless it is a
/// `namespace/name`, which is looked up.
async fn repo_uid(client: &Client, raw: &str) -> Result<String> {
    if !raw.contains('/') {
        return Ok(raw.to_string());
    }
    let name: RepoName = raw.parse().map_err(Error::usage)?;
    client.repo_uid(&name).await.map_err(|e| {
        if e.is_not_found() {
            e.with_hint(
                "a repo the token doesn't name yet is found only by its uid: pass the `uid` \
                 `gq repo create` or `gq repo fork` answered",
            )
        } else {
            e
        }
    })
}

fn prefix(write: &WriteArgs) -> &'static str {
    if write.dry_run { "Would be: " } else { "" }
}

fn added(body: &Value, write: &WriteArgs) -> String {
    let prefix = prefix(write);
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

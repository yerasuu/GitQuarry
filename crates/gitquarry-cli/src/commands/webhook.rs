//! `gq webhook`: a repo's webhooks, which a token lists and deletes only.

use super::Ctx;
use crate::cli::{ConfirmArgs, PageArgs, RepoArg, WriteArgs, outcome};
use crate::error::Result;
use crate::{output, paging};
use clap::Subcommand;
use reqwest::Method;

#[derive(Debug, Subcommand)]
pub enum Command {
    /// List a repo's webhooks, oldest first (needs webhooks:read)
    #[command(after_help = "\
Of where a webhook goes only the host is shown, and never its secret. No
token creates or changes one: a maintainer does it in the repo's settings
on the web.

Examples:
  gq webhook list -R team/api
  gq webhook list -R team/api --all --json")]
    List {
        #[command(flatten)]
        repo: RepoArg,
        #[command(flatten)]
        page: PageArgs,
    },
    /// Delete a webhook and what waits to be sent to it (needs webhooks:write; asks first; --yes to skip)
    #[command(
        after_help = "Examples:\n  gq webhook delete -R team/api 0123456789abcdef --dry-run\n  gq webhook delete -R team/api 0123456789abcdef --yes"
    )]
    Delete {
        #[command(flatten)]
        repo: RepoArg,
        /// Its id, as `gq webhook list` shows it
        id: String,
        #[command(flatten)]
        confirm: ConfirmArgs,
        #[command(flatten)]
        write: WriteArgs,
    },
}

pub async fn run(command: Command, ctx: &Ctx) -> Result<()> {
    let client = ctx.client()?;
    match command {
        Command::List { repo, page } => {
            let url = client.repo_resource(&repo.repo, &["webhooks"]).await?;
            let body = paging::list(&client, &url, &page, ctx.out).await?;
            ctx.out.show(&body, |body| {
                let rows: Vec<Vec<String>> = output::items(body)
                    .iter()
                    .map(|hook| {
                        vec![
                            output::field(hook, "id"),
                            output::field(hook, "host"),
                            output::field(hook, "active"),
                            output::list(hook, "events"),
                        ]
                    })
                    .collect();
                output::table(&["ID", "HOST", "ACTIVE", "EVENTS"], &rows)
            });
            ctx.out.more(&body);
        }
        Command::Delete {
            repo,
            id,
            confirm,
            write,
        } => {
            if !confirm.yes && !write.dry_run {
                output::confirm(&format!("Delete webhook {id} of {}", repo.repo))?;
            }
            let url = client.repo_resource(&repo.repo, &["webhooks", &id]).await?;
            let body = client.write(Method::DELETE, url, None, &write).await?;
            ctx.out.show(&body, |gone| {
                format!(
                    "{} webhook {}, which went to {}",
                    outcome(&write, "Deleted", "Would delete"),
                    output::field(gone, "id"),
                    output::field(gone, "host")
                )
            });
        }
    }
    Ok(())
}

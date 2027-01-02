//! `gq repo member`: who was given access to a repo by itself.

use super::Ctx;
use super::group::Role;
use super::user::user_uid;
use crate::cli::{ConfirmArgs, PageArgs, RepoArg, WriteArgs, outcome};
use crate::error::Result;
use crate::{output, paging};
use clap::Subcommand;
use reqwest::Method;
use serde_json::{Value, json};

#[derive(Debug, Subcommand)]
pub enum Command {
    /// List who was given access to the repo, by username (needs members:read)
    #[command(after_help = "\
Whoever reaches the repo by its namespace, a group or their default
permission isn't listed.

Examples:
  gq repo member list -R team/api
  gq repo member list -R team/api --all --json")]
    List {
        #[command(flatten)]
        repo: RepoArg,
        #[command(flatten)]
        page: PageArgs,
    },
    /// Give a user access, or another role if they have it (needs members:write and profile:read)
    #[command(after_help = "\
No token gives a role above developer, nor changes whoever is a maintainer
or an owner of the repo: an owner does it in the repo's settings on the web.

Examples:
  gq repo member add -R team/api bob --role developer")]
    Add {
        #[command(flatten)]
        repo: RepoArg,
        username: String,
        #[arg(long, value_enum)]
        role: Role,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Change a member's role (needs members:write and profile:read)
    #[command(after_help = "\
No token gives a role above developer, nor changes whoever is a maintainer
or an owner of the repo: an owner does it in the repo's settings on the web.

Examples:
  gq repo member edit -R team/api bob --role reporter")]
    Edit {
        #[command(flatten)]
        repo: RepoArg,
        username: String,
        #[arg(long, value_enum)]
        role: Role,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Take away a member's access (needs members:write and profile:read; asks first; --yes to skip)
    #[command(after_help = "\
They keep what a group or their default permission gives them. No token
removes whoever is a maintainer or an owner of the repo, or would be one
then: an owner does it in the repo's settings on the web.

Examples:
  gq repo member remove -R team/api bob --yes")]
    Remove {
        #[command(flatten)]
        repo: RepoArg,
        username: String,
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
            let url = client.repo_resource(&repo.repo, &["members"]).await?;
            let body = paging::list(&client, &url, &page, ctx.out).await?;
            ctx.out.show(&body, |body| {
                let rows: Vec<Vec<String>> = output::items(body)
                    .iter()
                    .map(|member| {
                        vec![
                            output::field(member, "username"),
                            output::field(member, "role"),
                            output::field(member, "user_uid"),
                        ]
                    })
                    .collect();
                output::table(&["MEMBER", "ROLE", "UID"], &rows)
            });
            ctx.out.more(&body);
        }
        Command::Add {
            repo,
            username,
            role,
            write,
        } => {
            let user = user_uid(&client, &username).await?;
            let url = client.repo_resource(&repo.repo, &["members"]).await?;
            let fields = json!({ "user": user, "role": role.as_str() });
            let body = client.write(Method::POST, url, Some(&fields), &write).await?;
            ctx.out.show(&body, |member| given(member, &write));
        }
        Command::Edit {
            repo,
            username,
            role,
            write,
        } => {
            let user = user_uid(&client, &username).await?;
            let url = client.repo_resource(&repo.repo, &["members", &user]).await?;
            let fields = json!({ "role": role.as_str() });
            let body = client.write(Method::PATCH, url, Some(&fields), &write).await?;
            ctx.out.show(&body, |member| given(member, &write));
        }
        Command::Remove {
            repo,
            username,
            confirm,
            write,
        } => {
            let user = user_uid(&client, &username).await?;
            if !confirm.yes && !write.dry_run {
                output::confirm(&format!("Remove {username} from {}", repo.repo))?;
            }
            let url = client.repo_resource(&repo.repo, &["members", &user]).await?;
            let body = client.write(Method::DELETE, url, None, &write).await?;
            ctx.out.show(&body, |gone| {
                format!(
                    "{} {}, who was {}",
                    outcome(&write, "Removed", "Would remove"),
                    output::field(gone, "username"),
                    output::field(gone, "role")
                )
            });
        }
    }
    Ok(())
}

fn given(member: &Value, write: &WriteArgs) -> String {
    format!(
        "{} {} {}",
        outcome(write, "Made", "Would make"),
        output::field(member, "username"),
        output::field(member, "role")
    )
}

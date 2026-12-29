use super::Ctx;
use super::user::{quota, user_uid};
use crate::cli::{ConfirmArgs, PageArgs, WriteArgs, outcome};
use crate::client::Client;
use crate::error::{Error, Result};
use crate::{output, paging};
use clap::{Subcommand, ValueEnum};
use reqwest::Method;
use serde_json::{Map, Value, json};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Role {
    Guest,
    Reporter,
    Developer,
}

impl Role {
    fn as_str(self) -> &'static str {
        match self {
            Role::Guest => "guest",
            Role::Reporter => "reporter",
            Role::Developer => "developer",
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// List the groups you belong to (account:read), or every group for an admin (admin:read)
    #[command(after_help = "\
A member of a group sees it and its subgroups. --name looks one group up
by its path.

Examples:
  gq group list
  gq group list --name team/infra --json")]
    List {
        /// Only this group, by path (a page with it, or an empty one)
        #[arg(long)]
        name: Option<String>,
        #[command(flatten)]
        page: PageArgs,
    },
    /// Show a group: description, quota, your role and its members
    #[command(after_help = "Examples:\n  gq group view team\n  gq group view team/infra --json")]
    View {
        /// The group's path
        group: String,
    },
    /// Create a subgroup of a group you own (groups:write), or a top-level group as an admin (admin:write)
    #[command(after_help = "\
You become the new group's first owner.

Examples:
  gq group create infra --parent team --description \"Infrastructure\"
  gq group create team --dry-run --json")]
    Create {
        /// One path segment; under --parent, the group's path is the parent's plus this
        name: String,
        /// The parent group's path (default: a top-level group)
        #[arg(long, value_name = "GROUP")]
        parent: Option<String>,
        #[arg(long)]
        description: Option<String>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Change a group's description (its owners, groups:write) or storage quota (admins, admin:write)
    #[command(
        after_help = "Examples:\n  gq group edit team --description \"The team\"\n  gq group edit team --storage-quota none --dry-run --json"
    )]
    Edit {
        /// The group's path
        group: String,
        /// New description; \"\" clears it
        #[arg(long)]
        description: Option<String>,
        /// Bytes the group may store, or `none` for no limit
        #[arg(long, value_name = "BYTES|none", value_parser = quota)]
        storage_quota: Option<Value>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Delete a group for good (admins, admin:write; asks first; --yes to skip)
    #[command(after_help = "\
Its subgroups go first. Its repos are left where they are. --dry-run checks
everything and deletes nothing, and needs no --yes.

Examples:
  gq group delete team/old --dry-run
  gq group delete team/old --yes")]
    Delete {
        /// The group's path
        group: String,
        #[command(flatten)]
        confirm: ConfirmArgs,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Add, change or remove a group's members, up to developer (the group's owners, groups:write)
    #[command(subcommand)]
    Member(MemberCommand),
}

#[derive(Debug, Subcommand)]
pub enum MemberCommand {
    /// Add a user at a role, or set the role of one already a member
    #[command(after_help = "\
No token gives a role above developer: an owner of the group gives
maintainer or owner on /_groups. admin:write doesn't change members.

Examples:
  gq group member add team bob --role developer")]
    Add {
        /// The group's path
        group: String,
        username: String,
        #[arg(long, value_enum)]
        role: Role,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Change a member's role
    #[command(after_help = "\
No token gives a role above developer, nor changes a maintainer or an
owner: an owner of the group does it on /_groups.

Examples:
  gq group member edit team bob --role reporter")]
    Edit {
        /// The group's path
        group: String,
        username: String,
        #[arg(long, value_enum)]
        role: Role,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Remove a member (asks first; --yes to skip)
    #[command(after_help = "\
No token removes a maintainer or an owner, nor a user whose default
permission would then give them more than developer: an owner of the group
does it on /_groups.

Examples:
  gq group member remove team bob --yes")]
    Remove {
        /// The group's path
        group: String,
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
        Command::List { name, page } => {
            let mut url = client.url(&["groups"])?;
            if let Some(name) = &name {
                url.query_pairs_mut().append_pair("name", name);
            }
            let body = paging::list(&client, &url, &page, ctx.out).await?;
            ctx.out.show(&body, |body| {
                let rows: Vec<Vec<String>> = output::items(body)
                    .iter()
                    .map(|group| {
                        vec![
                            output::field(group, "name"),
                            output::field(group, "uid"),
                            output::field(group, "role"),
                            output::field(group, "description"),
                        ]
                    })
                    .collect();
                output::table(&["GROUP", "UID", "ROLE", "DESCRIPTION"], &rows)
            });
            ctx.out.more(&body);
        }
        Command::View { group } => {
            let uid = group_uid(&client, &group).await?;
            let body = client.get(client.url(&["groups", &uid])?).await?;
            ctx.out.show(&body, describe);
        }
        Command::Create {
            name,
            parent,
            description,
            write,
        } => {
            let mut fields = Map::new();
            fields.insert("name".into(), json!(name));
            if let Some(parent) = &parent {
                fields.insert("parent".into(), json!(group_uid(&client, parent).await?));
            }
            if let Some(description) = description {
                fields.insert("description".into(), json!(description));
            }
            let url = client.url(&["groups"])?;
            let body = client
                .write(Method::POST, url, Some(&Value::Object(fields)), &write)
                .await?;
            ctx.out
                .show(&body, |body| written(body, &write, ("Created", "Would create")));
        }
        Command::Edit {
            group,
            description,
            storage_quota,
            write,
        } => {
            let mut fields = Map::new();
            if let Some(description) = description {
                fields.insert("description".into(), json!(description));
            }
            if let Some(quota) = storage_quota {
                fields.insert("storage_quota_bytes".into(), quota);
            }
            if fields.is_empty() {
                return Err(Error::usage("nothing to change").with_hint("pass --description or --storage-quota"));
            }
            let uid = group_uid(&client, &group).await?;
            let url = client.url(&["groups", &uid])?;
            let body = client
                .write(Method::PATCH, url, Some(&Value::Object(fields)), &write)
                .await?;
            ctx.out
                .show(&body, |body| written(body, &write, ("Updated", "Would update")));
        }
        Command::Delete { group, confirm, write } => {
            let uid = group_uid(&client, &group).await?;
            if !confirm.yes && !write.dry_run {
                output::confirm(&format!("Delete the group {group} for good"))?;
            }
            let url = client.url(&["groups", &uid])?;
            let body = client.write(Method::DELETE, url, None, &write).await?;
            ctx.out
                .show(&body, |body| written(body, &write, ("Deleted", "Would delete")));
        }
        Command::Member(command) => member(command, &client, ctx).await?,
    }
    Ok(())
}

async fn member(command: MemberCommand, client: &Client, ctx: &Ctx) -> Result<()> {
    match command {
        MemberCommand::Add {
            group,
            username,
            role,
            write,
        } => {
            let group_uid = group_uid(client, &group).await?;
            let user = user_uid(client, &username).await?;
            let url = client.url(&["groups", &group_uid, "members"])?;
            let fields = json!({ "user": user, "role": role.as_str() });
            let body = client.write(Method::POST, url, Some(&fields), &write).await?;
            ctx.out
                .show(&body, |body| written(body, &write, ("Updated", "Would update")));
        }
        MemberCommand::Edit {
            group,
            username,
            role,
            write,
        } => {
            let group_uid = group_uid(client, &group).await?;
            let user = user_uid(client, &username).await?;
            let url = client.url(&["groups", &group_uid, "members", &user])?;
            let fields = json!({ "role": role.as_str() });
            let body = client.write(Method::PATCH, url, Some(&fields), &write).await?;
            ctx.out
                .show(&body, |body| written(body, &write, ("Updated", "Would update")));
        }
        MemberCommand::Remove {
            group,
            username,
            confirm,
            write,
        } => {
            let group_uid = group_uid(client, &group).await?;
            let user = user_uid(client, &username).await?;
            if !confirm.yes && !write.dry_run {
                output::confirm(&format!("Remove {username} from the group {group}"))?;
            }
            let url = client.url(&["groups", &group_uid, "members", &user])?;
            let body = client.write(Method::DELETE, url, None, &write).await?;
            ctx.out
                .show(&body, |body| written(body, &write, ("Updated", "Would update")));
        }
    }
    Ok(())
}

/// The uid of the group at `path`, looked up with `GET /groups?name=`.
async fn group_uid(client: &Client, path: &str) -> Result<String> {
    client.uid_by(&["groups"], "name", path).await?.ok_or_else(|| {
        Error::name_not_found(
            format!("no group {path} for this token"),
            "check the path; `gq group list` shows the groups the token sees",
        )
    })
}

fn written(body: &Value, write: &WriteArgs, (done, would): (&str, &str)) -> String {
    format!(
        "{} group {}\n\n{}",
        outcome(write, done, would),
        output::field(body, "name"),
        describe(body)
    )
}

fn describe(group: &Value) -> String {
    let rows: Vec<Vec<String>> = group["members"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .map(|member| {
            vec![
                output::field(member, "username"),
                output::field(member, "role"),
                output::field(member, "user_uid"),
            ]
        })
        .collect();
    [
        output::field(group, "name"),
        format!("Uid:            {}", output::field(group, "uid")),
        format!("Description:    {}", output::field(group, "description")),
        format!("Storage quota:  {}", output::field(group, "storage_quota_bytes")),
        format!("Your role:      {}", output::field(group, "role")),
        String::new(),
        output::table(&["MEMBER", "ROLE", "UID"], &rows),
    ]
    .join("\n")
}

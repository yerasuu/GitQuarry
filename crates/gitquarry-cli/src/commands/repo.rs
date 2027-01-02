use super::{Ctx, repo_member};
use crate::cli::{PageArgs, WriteArgs, outcome};
use crate::client::RepoName;
use crate::error::{Error, Result};
use crate::output;
use crate::paging;
use clap::{Subcommand, ValueEnum};
use reqwest::Method;
use serde_json::{Map, Value, json};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Visibility {
    Public,
    Limited,
    Private,
    Unlisted,
}

impl Visibility {
    fn as_str(self) -> &'static str {
        match self {
            Visibility::Public => "public",
            Visibility::Limited => "limited",
            Visibility::Private => "private",
            Visibility::Unlisted => "unlisted",
        }
    }
}

/// The repo `view`, `fork` and `edit` act on: the argument, else `-R` as on
/// every other command, else `GQ_REPO`. The variable is read by [`Self::name`]
/// and not by clap, which would count it as given and refuse it beside the
/// argument or `-R`.
#[derive(Debug, clap::Args)]
pub struct Target {
    /// The repo, as namespace/name (default: GQ_REPO)
    #[arg(value_name = "NAMESPACE/NAME", conflicts_with = "flag")]
    repo: Option<RepoName>,
    /// The repo, in place of the argument
    #[arg(short = 'R', long = "repo", value_name = "NAMESPACE/NAME")]
    flag: Option<RepoName>,
}

impl Target {
    fn name(self) -> Result<RepoName> {
        if let Some(repo) = self.repo.or(self.flag) {
            return Ok(repo);
        }
        match std::env::var("GQ_REPO") {
            Ok(raw) if !raw.is_empty() => raw.parse().map_err(Error::usage),
            _ => Err(Error::usage("no repo named").with_hint("pass namespace/name or -R, or set GQ_REPO")),
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// List the repos the token can read
    #[command(after_help = "Examples:\n  gq repo list\n  gq repo list --namespace team --all --json")]
    List {
        /// Only repos directly under this user or group
        #[arg(long)]
        namespace: Option<String>,
        #[command(flatten)]
        page: PageArgs,
    },
    /// Show one repo: description, visibility, default branch, your permission, clone URLs
    #[command(
        after_help = "Examples:\n  gq repo view team/api\n  gq repo view -R team/api\n  GQ_REPO=team/api gq repo view --json"
    )]
    View {
        #[command(flatten)]
        repo: Target,
    },
    /// Create an empty repo in your namespace or a group you own (token with repo:create)
    #[command(after_help = "\
A new repo is not added to the token that created it: before reading or writing
it with this token, name it with `gq token add-repo`, if the token may add what
it creates, or grant it on /_account/pat.

A token can be held to some of your namespaces; `gq api whoami` shows them
in create_in. With `instance` there, an instance admin creates in any
namespace, and nobody else in any.

Examples:
  gq repo create api --namespace team --description \"The API\"
  gq repo create scratch --visibility private --dry-run --json")]
    Create {
        /// The repo's name
        name: String,
        /// The user or group to create it under (default: your own username)
        #[arg(long)]
        namespace: Option<String>,
        #[arg(long)]
        description: Option<String>,
        /// Default: private
        #[arg(long, value_enum)]
        visibility: Option<Visibility>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Fork a repo into your namespace or a group you own (token with fork:write)
    #[command(
        after_help = "Examples:\n  gq repo fork team/api\n  gq repo fork team/api --namespace alice --name api-experiments"
    )]
    Fork {
        #[command(flatten)]
        repo: Target,
        /// Where the fork goes (default: your own username)
        #[arg(long)]
        namespace: Option<String>,
        /// The fork's name (default: the source's)
        #[arg(long)]
        name: Option<String>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// Change a repo's description, make it private or archive it (token with settings:write)
    ///
    /// No token opens a repo: another visibility, or taking it out of the
    /// archive, is done in its settings on the web, confirming who you are.
    #[command(
        after_help = "Examples:\n  gq repo edit team/api --description \"Internal API\" --visibility private\n  gq repo edit team/old --archived true"
    )]
    Edit {
        #[command(flatten)]
        repo: Target,
        /// New description; \"\" clears it
        #[arg(long)]
        description: Option<String>,
        /// private, or the one it already has
        #[arg(long, value_enum)]
        visibility: Option<Visibility>,
        /// true archives it; false is refused on an archived repo
        #[arg(long, value_name = "true|false")]
        archived: Option<bool>,
        #[command(flatten)]
        write: WriteArgs,
    },
    /// List, add, change or remove who was given access to a repo, up to developer
    #[command(subcommand)]
    Member(repo_member::Command),
}

pub async fn run(command: Command, ctx: &Ctx) -> Result<()> {
    let client = ctx.client()?;
    match command {
        Command::Member(command) => repo_member::run(command, ctx).await?,
        Command::List { namespace, page } => {
            let mut url = client.url(&["repos"])?;
            if let Some(namespace) = &namespace {
                url.query_pairs_mut().append_pair("namespace", namespace);
            }
            let body = paging::list(&client, &url, &page, ctx.out).await?;
            ctx.out.show(&body, |body| {
                let rows: Vec<Vec<String>> = output::items(body)
                    .iter()
                    .map(|repo| {
                        vec![
                            output::field(repo, "full_name"),
                            output::field(repo, "visibility"),
                            output::field(repo, "permission"),
                            output::field(repo, "description"),
                        ]
                    })
                    .collect();
                output::table(&["REPO", "VISIBILITY", "PERMISSION", "DESCRIPTION"], &rows)
            });
            ctx.out.more(&body);
        }
        Command::View { repo } => {
            let repo = repo.name()?;
            let body = client.get(client.repo_resource(&repo, &[]).await?).await?;
            ctx.out.show(&body, describe);
        }
        Command::Create {
            name,
            namespace,
            description,
            visibility,
            write,
        } => {
            let mut fields = Map::new();
            fields.insert("name".into(), json!(name));
            insert(&mut fields, "namespace", namespace.map(Value::from));
            insert(&mut fields, "description", description.map(Value::from));
            insert(&mut fields, "visibility", visibility.map(|v| json!(v.as_str())));
            let url = client.url(&["repos"])?;
            let body = client
                .write(Method::POST, url, Some(&Value::Object(fields)), &write)
                .await?;
            ctx.out
                .show(&body, |body| written(body, &write, ("Created", "Would create")));
            not_granted(ctx, &body, &write);
        }
        Command::Fork {
            repo,
            namespace,
            name,
            write,
        } => {
            let mut fields = Map::new();
            insert(&mut fields, "namespace", namespace.map(Value::from));
            insert(&mut fields, "name", name.map(Value::from));
            let url = client.repo_resource(&repo.name()?, &["forks"]).await?;
            let body = client
                .write(Method::POST, url, Some(&Value::Object(fields)), &write)
                .await?;
            ctx.out
                .show(&body, |body| written(body, &write, ("Forked into", "Would fork into")));
            not_granted(ctx, &body, &write);
        }
        Command::Edit {
            repo,
            description,
            visibility,
            archived,
            write,
        } => {
            let mut fields = Map::new();
            insert(&mut fields, "description", description.map(Value::from));
            insert(&mut fields, "visibility", visibility.map(|v| json!(v.as_str())));
            insert(&mut fields, "archived", archived.map(Value::from));
            if fields.is_empty() {
                return Err(
                    Error::usage("nothing to change").with_hint("pass --description, --visibility or --archived")
                );
            }
            let url = client.repo_resource(&repo.name()?, &[]).await?;
            let body = client
                .write(Method::PATCH, url, Some(&Value::Object(fields)), &write)
                .await?;
            ctx.out
                .show(&body, |body| written(body, &write, ("Updated", "Would update")));
        }
    }
    Ok(())
}

fn insert(fields: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    if let Some(value) = value {
        fields.insert(key.to_string(), value);
    }
}

/// A created or forked repo is not added to the token that made it; say
/// how to add it, by the uid only the answer gives.
fn not_granted(ctx: &Ctx, body: &Value, write: &WriteArgs) {
    if !write.dry_run {
        ctx.out.note(&format!(
            "note: the new repo is not granted to this token; run `gq token add-repo {}` to use it from here",
            output::field(body, "uid")
        ));
    }
}

fn written(body: &Value, write: &WriteArgs, (done, would): (&str, &str)) -> String {
    format!(
        "{} {}\n\n{}",
        outcome(write, done, would),
        output::field(body, "full_name"),
        describe(body)
    )
}

fn describe(repo: &Value) -> String {
    let urls = &repo["urls"];
    [
        output::field(repo, "full_name"),
        format!("Description:     {}", output::field(repo, "description")),
        format!("Visibility:      {}", output::field(repo, "visibility")),
        format!("Archived:        {}", output::field(repo, "archived")),
        format!("Default branch:  {}", output::field(repo, "default_branch")),
        format!("Your permission: {}", output::field(repo, "permission")),
        format!("Web:             {}", output::field(urls, "web")),
        format!("Clone (http):    {}", output::field(urls, "clone_http")),
        format!("Clone (ssh):     {}", output::field(urls, "clone_ssh")),
    ]
    .join("\n")
}
